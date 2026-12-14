//! Windows half of "Adjust Windows color": writes a wallpaper's scheme color as the user's
//! accent color and tells Explorer and running apps to pick it up.
//!
//! The accent lives in the per-user registry values Settings > Personalization > Colors writes
//! (`Explorer\Accent` and `DWM`); `WM_SETTINGCHANGE("ImmersiveColorSet")` makes Start, the
//! taskbar and UWP/WinUI apps reload it.
//! "Pick an accent color from my background automatically" is switched off so Windows does not
//! replace it with one taken from its own (hidden) wallpaper.

use crate::accent::{abgr, accent_palette, accent_palette_bytes, argb};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, SetLastError, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, HWND, LPARAM,
    RECT, WPARAM,
};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_BINARY, REG_DWORD,
    REG_VALUE_TYPE, RRF_NOEXPAND, RRF_RT_ANY,
};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};

/// Serializes the whole snapshot/write/rollback sequence: concurrent callers
/// must not interleave (one caller's rollback could restore over another
/// caller's fresh writes).
static SET_ACCENT_LOCK: parking_lot::Mutex<()> = parking_lot::const_mutex(());
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, SendMessageTimeoutW, GWL_EXSTYLE, GWL_STYLE,
    HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_GETTEXT, WM_SETTINGCHANGE,
};

const ACCENT_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent");
const DWM_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\DWM");
const DESKTOP_KEY: PCWSTR = w!(r"Control Panel\Desktop");

fn set_dword(key: PCWSTR, name: PCWSTR, value: u32) -> Result<(), String> {
    let bytes = value.to_le_bytes();
    // SAFETY: `bytes` outlives the call and its length is passed.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            REG_DWORD.0,
            Some(bytes.as_ptr().cast()),
            bytes.len() as u32,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("registry write failed ({})", status.0))
    }
}

fn set_binary(key: PCWSTR, name: PCWSTR, value: &[u8]) -> Result<(), String> {
    set_binary_typed(key, name, value, REG_BINARY.0)
}

fn set_binary_typed(key: PCWSTR, name: PCWSTR, value: &[u8], reg_type: u32) -> Result<(), String> {
    // SAFETY: `value` outlives the call and its length is passed.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            reg_type,
            Some(value.as_ptr().cast()),
            value.len() as u32,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("registry write failed ({})", status.0))
    }
}

/// Previous raw value of one registry entry, snapshotted before any write so a
/// failed `set_accent_color` can be rolled back best-effort. The registry type
/// is captured alongside the bytes so rollback restores the exact original
/// type (a 512-byte cap that silently truncated or retyped values could not).
enum PrevValue {
    Bytes { reg_type: u32, bytes: Vec<u8> },
    Missing,
    Unreadable,
}

/// Snapshot buffer size: accent values are a few dozen bytes; 4 KiB covers any
/// plausible multi-string a future value might hold without an unbounded read.
const SNAPSHOT_CAP: usize = 4096;

fn snapshot_value(key: PCWSTR, name: PCWSTR) -> PrevValue {
    let mut buf = vec![0u8; SNAPSHOT_CAP];
    let mut len = buf.len() as u32;
    let mut value_type = REG_VALUE_TYPE(0);
    // SAFETY: `buf`/`len`/`value_type` outlive the call; sizes are passed alongside.
    // `RRF_NOEXPAND` (round-44): read the RAW stored bytes — without it a
    // `REG_EXPAND_SZ` value is returned environment-expanded, and rollback
    // would write the expanded text back under the original expand type,
    // corrupting the value. The raw type from this query is stored in
    // `PrevValue::Bytes` and rollback writes that exact type/bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            RRF_RT_ANY | RRF_NOEXPAND,
            Some(&mut value_type),
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        )
    };
    if status == ERROR_SUCCESS {
        buf.truncate((len as usize).min(buf.len()));
        PrevValue::Bytes {
            reg_type: value_type.0,
            bytes: buf,
        }
    } else if status == ERROR_FILE_NOT_FOUND {
        PrevValue::Missing
    } else if status == ERROR_MORE_DATA {
        // Value larger than the snapshot cap: the previous value is unknown,
        // so it must not be overwritten unrestored.
        PrevValue::Unreadable
    } else {
        PrevValue::Unreadable
    }
}

enum NewValue {
    Dword(u32),
    Binary(Vec<u8>),
}

struct AccentEntry {
    key: PCWSTR,
    name: PCWSTR,
    value: NewValue,
}

impl AccentEntry {
    fn write_new(&self) -> Result<(), String> {
        match &self.value {
            NewValue::Dword(v) => set_dword(self.key, self.name, *v),
            NewValue::Binary(b) => set_binary(self.key, self.name, b),
        }
    }

    /// Best-effort restore of this entry's previous value (errors logged, not fatal).
    fn rollback(&self, prev: &PrevValue) {
        let result = match prev {
            PrevValue::Bytes { reg_type, bytes } => match &self.value {
                // OS-returned bytes: only a REG_DWORD of exactly 4 bytes is
                // restored as a DWORD (pattern-matched, no fallible
                // conversion on the registry value's length).
                NewValue::Dword(_) if *reg_type == REG_DWORD.0 => match bytes.as_slice() {
                    [b0, b1, b2, b3] => set_dword(
                        self.key,
                        self.name,
                        u32::from_le_bytes([*b0, *b1, *b2, *b3]),
                    ),
                    _ => set_binary_typed(self.key, self.name, bytes, *reg_type),
                },
                _ => set_binary_typed(self.key, self.name, bytes, *reg_type),
            },
            PrevValue::Missing => {
                // SAFETY: plain registry value deletion by key/name constants.
                let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, self.key, self.name) };
                if status == ERROR_SUCCESS {
                    Ok(())
                } else {
                    Err(format!("registry delete failed ({})", status.0))
                }
            }
            PrevValue::Unreadable => {
                tracing::warn!(
                    "accent rollback: previous value could not be read; leaving new value"
                );
                return;
            }
        };
        if let Err(err) = result {
            tracing::warn!("accent rollback failed for one registry value: {err}");
        }
    }
}

/// Total budget for one `WM_SETTINGCHANGE` broadcast in a
/// `set_accent_color` call (the apply broadcast; a rollback re-broadcast
/// gets a fresh window of the same size — reusing the apply deadline there
/// would usually already be exhausted, silently skipping the reload of the
/// restored accent). `SendMessageTimeoutW`'s timeout is per receiving
/// window, so a fixed 500 ms per broadcast stacked without bound across all
/// top-level windows. Passing each window only the time remaining in this
/// shared budget caps the caller-visible wait at ~1 s per broadcast instead
/// of 500 ms × windows.
const BROADCAST_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);
/// Per-broadcast timeout ceiling (a single recipient never waits longer).
const BROADCAST_PER_CALL_CAP_MS: u32 = 500;

/// Sends `WM_SETTINGCHANGE("ImmersiveColorSet")` to one window with its own
/// timeout. `SetLastError(ERROR_SUCCESS)` precedes the call so a zero return
/// is reported with *this* call's error, not a stale thread error.
fn send_setting_change(hwnd: HWND, timeout_ms: u32) -> Result<(), String> {
    let topic = w!("ImmersiveColorSet");
    let mut result: usize = 0;
    // SAFETY: static NUL-terminated string; hung windows are skipped.
    let ret = unsafe {
        SetLastError(ERROR_SUCCESS);
        SendMessageTimeoutW(
            hwnd,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(topic.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            timeout_ms,
            Some(&mut result as *mut usize),
        )
    };
    if ret.0 == 0 {
        // SAFETY: reads the error set by the failed call above.
        let error = unsafe { GetLastError() }.0;
        Err(format!(
            "WM_SETTINGCHANGE to {hwnd:?} failed (result {result}, GetLastError {error})"
        ))
    } else {
        Ok(())
    }
}

/// One enumerated top-level window plus the identity captured when it
/// was enumerated, for broadcast dedupe (round-45): the dedupe key is
/// `(HWND, pid, tid, class)`, not the `HWND` alone. Handles are
/// recycled — a window destroyed mid-broadcast can have its `HWND`
/// reused by a brand-new window in another process/thread/class, and
/// deduping on the handle alone would mistake that new window for an
/// already-attempted one and never deliver to it. The full key only
/// matches the same window enumerated again.
///
/// Round-46: even that key can collide for a recycled handle reused by
/// a new window of the same pid/tid/class (e.g. a same-process
/// successor window). Win32 has no window-creation-time API
/// (`GetWindowThreadProcessId` returns only pid/tid, and
/// `GetWindowInfo` reports rect/borders/status — no creation stamp),
/// so the key adds the two best available creation discriminators
/// captured at enumeration: a hash of the window title text and its
/// window rect. A genuinely new window reusing the handle will differ
/// in at least one of them in all but contrived cases (same
/// process/class, same title, same rect, created and enumerated
/// within the same broadcast); a title/rect change on the *same*
/// window between enumerations merely risks one duplicate idempotent
/// `WM_SETTINGCHANGE` to it, and the shared broadcast deadline still
/// bounds the loop.
///
/// Round-47: the key is extended with the window's `style` and
/// `exstyle` (`GWL_STYLE`/`GWL_EXSTYLE` at enumeration), giving
/// `(hwnd, pid, tid, class, title, rect, style, exstyle)`. That is
/// the creation discriminator available from Win32: no creation-time
/// or handle-generation query exists, and a snapshot-diff generation
/// cannot distinguish a successor recreated between enumerations
/// from the original. Residual (accepted, indistinguishable): a
/// same-thread/same-class successor reusing the handle with the same
/// title, rect, style and exstyle within one broadcast still matches
/// the attempted key and is skipped — every Win32-visible identity
/// field agrees, so no dedupe key can separate it.
#[derive(Clone, PartialEq)]
struct BroadcastWindow {
    hwnd: HWND,
    pid: u32,
    tid: u32,
    class: String,
    /// FNV-1a hash (with the copied length mixed in) of the window
    /// title's UTF-16 units at enumeration; see the type doc.
    title_hash: u64,
    /// `(left, top, right, bottom)` from `GetWindowRect` at
    /// enumeration (all zero when the query fails).
    rect: (i32, i32, i32, i32),
    /// `GWL_STYLE` bits at enumeration (round-47 dedupe discriminator).
    style: u32,
    /// `GWL_EXSTYLE` bits at enumeration (round-47 dedupe discriminator).
    exstyle: u32,
}

/// Per-read timeout for an own-process title read (round-51): the
/// broadcast enumeration reads every top-level window's title, and a
/// plain `GetWindowTextW` on one of *our own* windows sends
/// `WM_GETTEXT` to a thread of this process — if that thread is itself
/// blocked waiting on this broadcast (e.g. waiting for the accent
/// lock this caller holds), the unbounded read deadlocks the two
/// threads of the same process against each other. The
/// `SendMessageTimeoutW` leg below bounds each such read instead; a
/// timeout falls back to the empty-title hash.
const TITLE_READ_TIMEOUT_MS: u32 = 50;

/// Hashes `hwnd`'s title text (round-46 dedupe discriminator): reads
/// a bounded prefix of the title (the reported length clamped to the
/// buffer, mirroring the class-name read) and FNV-1a hashes its
/// UTF-16 units plus the copied length. An unreadable/empty title
/// hashes to the hash of an empty input — indistinguishable from a
/// genuinely empty title, which is fine: the other key fields (and
/// the rect) still discriminate.
///
/// Own-process windows on another thread (round-51, `pid`/`tid` from
/// the enumeration at the call site) are read via `WM_GETTEXT` through
/// `SendMessageTimeoutW` with [`TITLE_READ_TIMEOUT_MS`] instead of the
/// plain `GetWindowTextW` pair, so a blocked UI thread cannot deadlock
/// the enumeration (see the constant's note); a timed-out read hashes
/// as empty. A window on the calling thread itself keeps the plain
/// read — same-thread `SendMessageTimeoutW` would dispatch directly
/// anyway (the timeout never applies), and the plain read is the same
/// direct call with no inter-thread send to bound.
fn window_title_hash(hwnd: HWND, pid: u32, tid: u32) -> u64 {
    let mut buf = [0u16; 512];
    // SAFETY: `pid`/`tid` are obtained by the caller from
    // `GetWindowThreadProcessId` on `hwnd` just before this call; the
    // own-process comparison is read-only.
    let own_pid = unsafe { GetCurrentProcessId() };
    // SAFETY: read-only own-thread query.
    let own_tid = unsafe { GetCurrentThreadId() };
    let copied = if pid == own_pid && tid != own_tid {
        let mut result: usize = 0;
        // SAFETY: static `WM_GETTEXT` shape — `buf` outlives the call,
        // `wParam` is its full capacity (including the terminating
        // NUL), `lParam` its writable buffer; `SMTO_ABORTIFHUNG` plus
        // the timeout bounds a thread that never processes the message.
        // `SetLastError(ERROR_SUCCESS)` precedes the call (mirroring
        // `send_setting_change`) so a zero return is this call's result.
        let ret = unsafe {
            SetLastError(ERROR_SUCCESS);
            SendMessageTimeoutW(
                hwnd,
                WM_GETTEXT,
                WPARAM(buf.len()),
                LPARAM(buf.as_mut_ptr() as isize),
                SMTO_ABORTIFHUNG,
                TITLE_READ_TIMEOUT_MS,
                Some(&mut result as *mut usize),
            )
        };
        if ret.0 == 0 {
            // Timed out / hung / failed: hash as an empty title (the
            // other key fields still discriminate; a later enumeration
            // that reads the title successfully merely risks one
            // duplicate idempotent broadcast, as for any title change).
            0
        } else {
            // `WM_GETTEXT` returns the copied character count excluding
            // the terminating NUL.
            (ret.0.max(0) as usize).min(buf.len())
        }
    } else {
        // SAFETY: read-only length query on `hwnd`; a negative return is
        // an error (length 0).
        let reported = (unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize).min(512);
        // SAFETY: `buf` is a writable UTF-16 buffer of its length.
        (unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize)
            .min(reported)
            .min(buf.len())
    };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &unit in &buf[..copied] {
        hash ^= u64::from(unit);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // Mix the length so a trailing-NUL/zero-unit difference still
    // discriminates titles of different lengths sharing a prefix.
    hash ^= copied as u64;
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    hash
}

impl BroadcastWindow {
    fn new(hwnd: HWND) -> Self {
        let mut pid = 0u32;
        // SAFETY: `pid` outlives the call; the API accepts any handle value.
        let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        let mut class_buf = [0u16; 256];
        // Clamp both ends (mirroring the other window-class reads): a
        // negative return is an error (length 0), and a return at or
        // above the buffer must never slice past it.
        // SAFETY: `class_buf` is a writable UTF-16 buffer of its length.
        let len =
            (unsafe { GetClassNameW(hwnd, &mut class_buf) }.max(0) as usize).min(class_buf.len());
        let title_hash = window_title_hash(hwnd, pid, tid);
        let mut rect = RECT::default();
        // SAFETY: `rect` outlives the call and is sized for it; a
        // failed query leaves the zero rect.
        let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
        // SAFETY: read-only style queries on `hwnd`; a failed query
        // returns 0 (the zero discriminator, like the zero rect) and
        // the other key fields still discriminate.
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 };
        let exstyle = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
        Self {
            hwnd,
            pid,
            tid,
            class: String::from_utf16_lossy(&class_buf[..len]),
            title_hash,
            rect: (rect.left, rect.top, rect.right, rect.bottom),
            style,
            exstyle,
        }
    }
}

/// Broadcasts `WM_SETTINGCHANGE("ImmersiveColorSet")` within `deadline`.
///
/// `SendMessageTimeoutW`'s timeout applies per receiving window, so a single
/// `HWND_BROADCAST` call can stack `timeout × windows`. Instead, enumerate
/// the top-level windows and send per window, recomputing the remaining
/// budget before *each* window: the total is capped by the shared deadline
/// (≈1s), never by a fixed per-window timeout times the window count.
/// Windows created after the first enumeration are caught by
/// re-enumerating and sending only to not-yet-attempted windows
/// (round-38), still within the same shared deadline.
/// Partial success counts as success: once any window has accepted, budget
/// exhaustion (or later per-window failures) is reported as success with
/// the accepted count logged — every live window reads the same registry
/// values, so a broadcast some windows accepted has applied the change,
/// and failing here would roll back a successfully applied accent.
fn broadcast_setting_change(deadline: std::time::Instant) -> Result<(), String> {
    fn remaining_ms(deadline: std::time::Instant) -> Result<u32, String> {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err("WM_SETTINGCHANGE broadcast budget exhausted".to_string());
        }
        Ok((remaining.as_millis() as u32).clamp(1, BROADCAST_PER_CALL_CAP_MS))
    }

    fn enumerate_windows() -> Result<Vec<BroadcastWindow>, String> {
        struct EnumCtx {
            windows: Vec<BroadcastWindow>,
        }
        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam.0 as *mut EnumCtx);
            ctx.windows.push(BroadcastWindow::new(hwnd));
            BOOL(1)
        }
        let mut ctx = EnumCtx {
            windows: Vec::new(),
        };
        // SAFETY: `ctx` outlives the synchronous enumeration. Enumeration
        // failure is a failure, not an empty desktop: the `HWND_BROADCAST`
        // fallback's per-window timeouts are applied by the system inside
        // that one call and stack without bound across windows, defeating
        // the shared budget — so a failed enumeration must not fall back
        // to it. (A successful enumeration that found no windows keeps
        // the fallback, with its timeout clamped to the remaining budget
        // at the call site below.)
        unsafe { SetLastError(ERROR_SUCCESS) };
        if let Err(err) =
            unsafe { EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut EnumCtx as isize)) }
        {
            // SAFETY: reads the error set by the failed call above.
            let error = unsafe { GetLastError() }.0;
            return Err(format!(
                "EnumWindows failed ({err}; GetLastError {error}); \
                 refusing HWND_BROADCAST fallback"
            ));
        }
        Ok(ctx.windows)
    }

    let first_windows = enumerate_windows()?;
    if first_windows.is_empty() {
        // Successful enumeration found no top-level windows: fall back to
        // one broadcast call with whatever budget remains.
        return send_setting_change(HWND_BROADCAST, remaining_ms(deadline)?);
    }

    // Send per window, then re-enumerate for windows created during the
    // sends (round-38): a single pre-send snapshot misses every window
    // that appears after it. Already-attempted windows are never sent
    // twice; the loop ends when a re-enumeration finds no new window,
    // and the shared deadline bounds it regardless (the per-window
    // `remaining_ms` check below returns once it passes).
    let mut attempted: Vec<BroadcastWindow> = Vec::new();
    let mut first_error: Option<String> = None;
    let mut accepted = 0usize;
    let mut pending = first_windows;
    loop {
        for window in pending {
            attempted.push(window.clone());
            // Recompute the remaining shared budget per window.
            let timeout_ms = match remaining_ms(deadline) {
                Ok(ms) => ms,
                Err(err) => {
                    if accepted > 0 {
                        // Partial success counts as success (see doc
                        // comment): windows that already accepted have
                        // the new values.
                        tracing::warn!(
                            "accent broadcast: budget exhausted after {accepted}/{} \
                             windows accepted; treating partial delivery as success",
                            attempted.len()
                        );
                        return Ok(());
                    }
                    return Err(err);
                }
            };
            match send_setting_change(window.hwnd, timeout_ms) {
                Ok(()) => accepted += 1,
                Err(err) => {
                    tracing::debug!("accent broadcast: {err}");
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }
        let now_windows = match enumerate_windows() {
            Ok(windows) => windows,
            Err(err) => {
                // A failed re-enumeration after some windows accepted
                // does not undo the delivery (partial success, above);
                // with none accepted it is the broadcast failure.
                if accepted > 0 {
                    tracing::warn!(
                        "accent broadcast: re-enumeration failed after {accepted} \
                         window(s) accepted ({err}); treating partial delivery as success"
                    );
                    break;
                }
                return Err(err);
            }
        };
        // Dedupe on the full `(HWND, pid, tid, class, title_hash,
        // rect, style, exstyle)` key (round-45, extended round-46/47):
        // a reused `HWND` belonging to a new window is fresh and must
        // be sent to, while the same window re-enumerated matches its
        // key. Residual: a successor identical in every key field is
        // indistinguishable (see `BroadcastWindow`).
        let fresh: Vec<BroadcastWindow> = now_windows
            .into_iter()
            .filter(|window| !attempted.contains(window))
            .collect();
        if fresh.is_empty() {
            break;
        }
        pending = fresh;
    }
    let total = attempted.len();
    if accepted > 0 {
        if accepted < total {
            tracing::warn!(
                "accent broadcast: {accepted}/{total} windows accepted; \
                 treating partial delivery as success"
            );
        }
        Ok(())
    } else {
        Err(first_error.unwrap_or_else(|| "no window accepted WM_SETTINGCHANGE".to_string()))
    }
}

/// Makes `rgb` the Windows accent color. Blocks for up to about a second while windows
/// handle the broadcast; call it off the UI thread.
///
/// All previous registry values are snapshotted first; if any write (or the
/// broadcast) fails, the touched values are rolled back best-effort before the
/// error is returned, so the user's accent is never left half-updated.
pub fn set_accent_color(rgb: [u8; 3]) -> Result<(), String> {
    // Serialize snapshot/write/rollback as one unit (see SET_ACCENT_LOCK).
    let _guard = SET_ACCENT_LOCK.lock();
    let palette = accent_palette(rgb);
    // Disable "pick accent from my background automatically" FIRST and propagate failure:
    // if it stays on, Windows may overwrite the accent below from its own wallpaper, so a
    // partial color write would be a lie about what is pinned.
    let entries = vec![
        AccentEntry {
            key: DESKTOP_KEY,
            name: w!("AutoColorization"),
            value: NewValue::Dword(0),
        },
        AccentEntry {
            key: ACCENT_KEY,
            name: w!("AccentPalette"),
            value: NewValue::Binary(accent_palette_bytes(rgb).to_vec()),
        },
        AccentEntry {
            key: ACCENT_KEY,
            name: w!("AccentColorMenu"),
            value: NewValue::Dword(abgr(rgb)),
        },
        AccentEntry {
            key: ACCENT_KEY,
            name: w!("StartColorMenu"),
            value: NewValue::Dword(abgr(palette[4])),
        },
        AccentEntry {
            key: DWM_KEY,
            name: w!("AccentColor"),
            value: NewValue::Dword(abgr(rgb)),
        },
        AccentEntry {
            key: DWM_KEY,
            name: w!("ColorizationColor"),
            value: NewValue::Dword(argb(rgb, 0xC4)),
        },
        AccentEntry {
            key: DWM_KEY,
            name: w!("ColorizationAfterglow"),
            value: NewValue::Dword(argb(rgb, 0xC4)),
        },
    ];
    let previous: Vec<PrevValue> = entries
        .iter()
        .map(|e| snapshot_value(e.key, e.name))
        .collect();
    // An unreadable previous value (including one larger than the snapshot
    // cap) could not be restored on rollback, so fail before any write
    // instead of overwriting it unrestored.
    if previous.iter().any(|p| matches!(p, PrevValue::Unreadable)) {
        return Err(
            "could not snapshot a current accent value; refusing to overwrite it".to_string(),
        );
    }
    // Track the touched prefix: an entry is touched only once its write
    // succeeds (round-28). Rolling back the whole snapshot would issue a
    // spurious, failing `RegDeleteKeyValueW` for never-written `Missing`
    // values and clobber interim external changes to values this call
    // never wrote — the doc contract above promises only touched values
    // are rolled back.
    let mut touched_count: usize = 0;
    let mut attempt: Result<(), String> = Ok(());
    for entry in &entries {
        match entry.write_new() {
            Ok(()) => touched_count += 1,
            Err(err) => {
                attempt = Err(err);
                break;
            }
        }
    }
    if attempt.is_ok() {
        // One shared deadline across every window of the apply broadcast (see
        // BROADCAST_BUDGET), created only now — after the registry writes —
        // so write latency cannot consume the per-broadcast budget and
        // spuriously fail the broadcast (zero accepted, then rollback) on
        // slow-but-successful writes. A rollback re-broadcast gets a fresh
        // budget window below: this deadline may already be exhausted, and
        // reusing it would skip reloading the restored accent.
        let broadcast_deadline = std::time::Instant::now() + BROADCAST_BUDGET;
        attempt = broadcast_setting_change(broadcast_deadline);
    }
    if let Err(err) = attempt {
        for (entry, prev) in entries[..touched_count]
            .iter()
            .zip(previous[..touched_count].iter())
        {
            entry.rollback(prev);
        }
        // Rollback changed the values back: tell Explorer/apps to reload the
        // restored accent (best-effort; the original error is returned). The
        // re-broadcast gets a fresh budget window: the apply deadline may
        // already be exhausted (often why the attempt failed), and reusing
        // it would silently skip the reload. Only when this call actually
        // touched a value (round-42): with `touched_count == 0` nothing was
        // written, rollback restored nothing, and a re-broadcast would be a
        // spurious Explorer reload for a no-op failure.
        if touched_count > 0 {
            let rollback_deadline = std::time::Instant::now() + BROADCAST_BUDGET;
            if let Err(rb_err) = broadcast_setting_change(rollback_deadline) {
                tracing::warn!("accent rollback rebroadcast failed: {rb_err}");
            }
        }
        return Err(err);
    }
    Ok(())
}
