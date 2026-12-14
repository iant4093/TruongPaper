//! Windows desktop integration (classic Win10/11 23H2 `WorkerW` AND Windows 11 24H2+ raised
//! layered desktop).
//!
//! Compiled as `crate::win_desktop` (Windows only).
//!
//! Windows 11 24H2 (build 26100+):
//! 1. `Progman` has `WS_EX_NOREDIRECTIONBITMAP`.
//! 2. `SHELLDLL_DefView` is a `WS_EX_LAYERED` direct child of `Progman`.
//! 3. `WorkerW` is ALSO a direct child of `Progman`.
//! 4. The render `HWND` must be `WS_CHILD` + `WS_EX_LAYERED` (alpha 255), parented to `Progman`,
//!    Z-ordered directly below `SHELLDLL_DefView` and above `WorkerW`.
//! 5. Never call `SystemParametersInfoW(SPI_SETDESKWALLPAPER, ...)`: it destroys the child `WorkerW`.

use std::sync::mpsc::Sender;
use std::sync::OnceLock;
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MapWindowPoints, HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Undocumented `Progman` message that spawns the wallpaper `WorkerW` behind the desktop icons.
const WM_SPAWN_WORKERW: u32 = 0x052C;

/// Generous cap for sibling z-order walks (`GW_HWNDNEXT` chains):
/// a sibling list is finite and `GetWindow` eventually returns `None`,
/// so the walk normally ends at the match or the end of the list long
/// before this bound. The old bound of 64 false-failed legs whose
/// target sat past 64 unrelated siblings (`Progman` children plus the
/// wallpaper windows accumulate well past that on multi-monitor
/// desktops); 10k siblings is far beyond any real desktop (and costs
/// only read-only queries), so reaching the cap means a pathological
/// cycle rather than a legitimate placement — the walk's only
/// remaining false-fail/read-guard.
pub(crate) const MAX_SIBLING_WALK: u32 = 10_000;

#[derive(Debug, Clone, Copy)]
pub struct DesktopHandles {
    pub progman: HWND,
    pub shell_dll_defview: HWND,
    pub worker_w: HWND,
    /// True on Windows 11 24H2+ where Progman has WS_EX_NOREDIRECTIONBITMAP
    pub is_raised_layered_desktop: bool,
}

#[derive(Debug, Clone)]
pub struct Win32MonitorDesc {
    /// GDI device name (`\\.\DISPLAY1`). Windows renumbers it as monitors reconnect.
    pub device_name: String,
    /// Stable TruongPaper monitor id (see [`crate::display_identity`]).
    pub monitor_id: String,
    pub monitor_rect: RECT,
    pub work_rect: RECT,
    pub is_primary: bool,
}

#[derive(Debug, Clone)]
pub enum DesktopLifecycleEvent {
    /// explorer.exe restarted; re-run setup_desktop_layer() and re-parent/recreate wallpaper HWNDs
    ExplorerRestarted,
    /// Monitor plugged/unplugged, resolution changed, or work area updated
    DisplayTopologyChanged(Vec<Win32MonitorDesc>),
}

/// Lists all monitors (virtual-screen rects and work areas).
///
/// # Safety
/// Calls raw Win32 APIs.
pub unsafe fn enumerate_monitors_win32() -> Vec<Win32MonitorDesc> {
    enumerate_monitors_win32_snapshot().0
}

/// Like [`enumerate_monitors_win32`], plus whether the enumeration was
/// *complete*: `EnumDisplayMonitors` itself succeeded, every per-monitor
/// `GetMonitorInfoW` succeeded (success count == reported/callback total),
/// AND the stable-identity query behind the monitor ids succeeded
/// (round-43: `display_identities_with_status` — a failed/incomplete
/// identity query leaves stale/empty fallback ids in the list, so the
/// snapshot must read incomplete even when the geometry legs all passed).
/// A partial list must never be treated as an authoritative topology (the
/// lifecycle watcher gates topology-change payloads and its baseline on
/// this flag).
///
/// # Safety
/// Calls raw Win32 APIs.
pub(crate) unsafe fn enumerate_monitors_win32_snapshot() -> (Vec<Win32MonitorDesc>, bool) {
    struct EnumCtx {
        list: Vec<Win32MonitorDesc>,
        failures: usize,
    }

    unsafe extern "system" fn monitor_enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _lprect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut EnumCtx);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmonitor, &mut mi.monitorInfo as *mut _ as *mut _).as_bool() {
            let len = mi
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(mi.szDevice.len());
            let device_name = String::from_utf16_lossy(&mi.szDevice[..len]);
            let is_primary = (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
            ctx.list.push(Win32MonitorDesc {
                monitor_id: device_name.clone(),
                device_name,
                monitor_rect: mi.monitorInfo.rcMonitor,
                work_rect: mi.monitorInfo.rcWork,
                is_primary,
            });
        } else {
            ctx.failures += 1;
        }
        BOOL(1)
    }

    // A failed enumeration / per-monitor info lookup must not silently return an
    // authoritative-looking partial list: retry the whole enumeration, and log at
    // error level if it is still incomplete after the last attempt. (The signature
    // returns a plain list for the app crate's existing callers, so an error cannot
    // be propagated in-band; the log is the loud signal.)
    let mut ctx = EnumCtx {
        list: Vec::new(),
        failures: 0,
    };
    let mut enum_failed = false;
    for attempt in 0..3 {
        ctx.list.clear();
        ctx.failures = 0;
        enum_failed = !EnumDisplayMonitors(
            None,
            None,
            Some(monitor_enum_proc),
            LPARAM(&mut ctx as *mut EnumCtx as isize),
        )
        .as_bool();
        if !enum_failed && ctx.failures == 0 {
            break;
        }
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    if enum_failed || ctx.failures > 0 {
        tracing::error!(
            "monitor enumeration incomplete: EnumDisplayMonitors failed={enum_failed}, \
             GetMonitorInfoW failures={} ({} monitor(s) returned)",
            ctx.failures,
            ctx.list.len()
        );
    }
    // Complete iff the enumeration call succeeded and every monitor the
    // callback was invoked for produced info (successes == reported total,
    // i.e. list.len() + failures attempts, with zero failures).
    let enumeration_complete = !enum_failed && ctx.failures == 0;
    let mut list = ctx.list;
    // Fold the stable-identity leg into completeness (round-43): the ids
    // assigned just below come from this very query, so gating on the
    // geometry legs alone would mark a snapshot complete while its
    // monitor ids are the stale/empty fallback of a failed query. Every
    // `monitor_topology_snapshot` consumer (the wndproc `WM_DISPLAYCHANGE`
    // payload, the watcher's initial baseline, and its poll seeding) is
    // gated on this flag, so folding it here keeps all three honest
    // without a second, racy re-query at each site.
    let (identities, identities_fresh) = crate::display_identity::display_identities_with_status();
    assign_monitor_ids(&mut list, &identities);
    (list, enumeration_complete && identities_fresh)
}

/// Assigns each monitor its stable id from `identities` (deterministic
/// per-GDI-name resolution, see
/// [`crate::display_identity::stable_id_for_gdi_name`]; the volatile GDI
/// device name when no identity matches).
fn assign_monitor_ids(
    monitors: &mut [Win32MonitorDesc],
    identities: &[crate::display_identity::DisplayIdentity],
) {
    for m in monitors.iter_mut() {
        m.monitor_id = crate::display_identity::stable_id_for_gdi_name(identities, &m.device_name)
            .map(str::to_string)
            .unwrap_or_else(|| m.device_name.clone());
    }
}

/// Invalidates the cached display identities and re-assigns monitor ids
/// from a fresh query. Used for poll payloads: they must not carry ids
/// resolved from the pre-change cache (the snapshot was enumerated before
/// the invalidation that used to follow it).
///
/// Returns whether the fresh identity query succeeded (round-42): on
/// failure `display_identities` falls back to the previous cache (here:
/// empty, since the cache was just invalidated — ids fall back to the
/// volatile GDI names), and the caller must not treat the refreshed list
/// as a complete fresh topology (its `enumeration_complete` flag predates
/// the refresh and says nothing about the identity leg).
fn refresh_monitor_ids(monitors: &mut [Win32MonitorDesc]) -> bool {
    crate::display_identity::invalidate_display_identities();
    let (identities, fresh) = crate::display_identity::display_identities_with_status();
    assign_monitor_ids(monitors, &identities);
    fresh
}

/// Finds `Progman` / `SHELLDLL_DefView` / `WorkerW` and detects the 24H2 raised layered desktop.
///
/// # Safety
/// Calls raw Win32 APIs; re-run after `ExplorerRestarted` since all handles become invalid.
pub unsafe fn setup_desktop_layer() -> Option<DesktopHandles> {
    // The lookup spans a window message and an enumeration during which Explorer can
    // restart: validate the assembled set (windows alive, class names, 24H2 parentage and
    // Progman style) and retry the whole lookup once on mismatch instead of returning a
    // mixed-generation handle set.
    for _attempt in 0..2 {
        // A `None` (handles not found this pass, e.g. Explorer mid-restart) gets the
        // same second attempt as a failed revalidation, instead of giving up at once.
        let Some(handles) = setup_desktop_layer_once() else {
            tracing::warn!("desktop handles not found; retrying the lookup");
            continue;
        };
        if desktop_handles_valid(&handles) {
            return Some(handles);
        }
        tracing::warn!("desktop handles failed revalidation; retrying the lookup");
    }
    None
}

pub(crate) fn window_class_is(hwnd: HWND, expected: &str) -> bool {
    if hwnd.0.is_null() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return false;
    }
    let mut buf = [0u16; 64];
    // `GetClassNameW` returns an `i32` char count (negative on failure):
    // clamp via `max(0)` before casting to `usize` (mixing the two types in
    // `len.min(buf.len())` does not compile, and an unchecked cast of a
    // negative would wrap to a huge index).
    let len = (unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize).min(buf.len());
    if len == 0 {
        return false;
    }
    let name = String::from_utf16_lossy(&buf[..len]);
    name == expected
}

/// Whether `hwnd` may be trusted as the *cached* desktop handle `cached`:
/// handle equality alone is never enough, because Explorer restarts recycle
/// HWND values — a recycled handle compares equal to a stale cached
/// `Progman`/`WorkerW`/`SHELLDLL_DefView` while its actual class is some
/// unrelated window, which equality-trusting callers would then treat as
/// the desktop forever. The cached handle's expected class must still
/// match (`GetClassNameW` via [`window_class_is`]); on mismatch the caller
/// falls through to its by-class recognition, which finds the genuine
/// (new) desktop windows by class instead of the stale handle set.
pub(crate) fn cached_desktop_handle_matches(
    hwnd: HWND,
    cached: HWND,
    expected_class: &str,
) -> bool {
    !cached.0.is_null() && hwnd == cached && window_class_is(hwnd, expected_class)
}

/// Whether every handle in `desktop` is still the live desktop window
/// it was captured as (round-42): each cached handle must still carry
/// its expected class via [`cached_desktop_handle_matches`], so a
/// handle recycled by a restarted Explorer (same HWND value, different
/// window) fails instead of being trusted as the desktop. Used to
/// re-verify a handle set before an attach reports success and before
/// [`keep_over_monitor`] forwards it.
fn desktop_handles_still_live(desktop: &DesktopHandles) -> bool {
    cached_desktop_handle_matches(desktop.progman, desktop.progman, "Progman")
        && cached_desktop_handle_matches(desktop.worker_w, desktop.worker_w, "WorkerW")
        && (!desktop.is_raised_layered_desktop
            || cached_desktop_handle_matches(
                desktop.shell_dll_defview,
                desktop.shell_dll_defview,
                "SHELLDLL_DefView",
            ))
}

/// One span (`right - left` / `bottom - top`) of a foreign `RECT`
/// without `i32` subtraction (round-42, mirroring `application.rs`'s
/// `i64` widening): an extreme rect (`left == i32::MIN`,
/// `right == i32::MAX`) overflows `i32`, panicking in debug builds and
/// wrapping to a bogus negative size in release. The span is computed
/// in `i64` and clamped to the `i32` range for the `SetWindowPos`
/// callers; in-range values (every real monitor/window rect) are
/// unchanged, and any genuinely positive span stays positive.
fn saturating_rect_span(start: i32, end: i32) -> i32 {
    (i64::from(end) - i64::from(start)).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn desktop_handles_valid(handles: &DesktopHandles) -> bool {
    if !window_class_is(handles.progman, "Progman") || !window_class_is(handles.worker_w, "WorkerW")
    {
        return false;
    }
    if handles.is_raised_layered_desktop {
        // A failed style read (0 + last-error) is not a zero style: treat it
        // as invalid rather than letting it fail/pass on the bit test alone.
        let Some(ex_style) = read_window_exstyle(handles.progman) else {
            return false;
        };
        if ex_style & WS_EX_NOREDIRECTIONBITMAP.0 == 0 {
            return false;
        }
        if !window_class_is(handles.shell_dll_defview, "SHELLDLL_DefView") {
            return false;
        }
        let parent_of = |h: HWND| unsafe { GetParent(h).ok() };
        return parent_of(handles.shell_dll_defview) == Some(handles.progman)
            && parent_of(handles.worker_w) == Some(handles.progman);
    }
    // Classic: recheck Progman's raised-desktop bit before this set can be
    // cached/returned as classic. A failed read (0 + last-error from a dying
    // handle) must not classify as classic, and neither must a Progman that
    // gained `WS_EX_NOREDIRECTIONBITMAP` since the lookup read its style:
    // both fail validation here so the caller retries and reclassifies.
    match read_window_exstyle(handles.progman) {
        Some(style) if style & WS_EX_NOREDIRECTIONBITMAP.0 == 0 => {}
        _ => return false,
    }
    // Classic pairing recheck: the WorkerW in this set must still be the
    // one paired with this DefView's host (the pairing the lookup's
    // enumeration constructed), not merely any live WorkerW/DefView
    // windows an Explorer restart may have recycled into the set since.
    classic_defview_workerw_pairing_ok(handles)
}

/// Whether the classic `WorkerW` is still paired with the `SHELLDLL_DefView`
/// in this handle set: DefView is a live window whose host (its parent) is
/// followed in top-level z-order by exactly this `WorkerW` — the same
/// `FindWindowExW(None, Some(host), "WorkerW", ..)` pairing the lookup
/// enumeration stops at. An absent DefView, a dead/recycled host, or a
/// WorkerW that is no longer the first WorkerW after that host fails
/// validation so the caller retries the whole lookup.
fn classic_defview_workerw_pairing_ok(handles: &DesktopHandles) -> bool {
    let def_view = handles.shell_dll_defview;
    let worker_w = handles.worker_w;
    if def_view.0.is_null() || worker_w.0.is_null() {
        return false;
    }
    if !window_class_is(def_view, "SHELLDLL_DefView") || !window_class_is(worker_w, "WorkerW") {
        return false;
    }
    // SAFETY: read-only queries accepting any handle value.
    let host = unsafe { GetParent(def_view).ok() };
    let Some(host) = host else {
        return false;
    };
    if host.0.is_null() || host == def_view || host == worker_w {
        return false;
    }
    // SAFETY: read-only lookup accepting any handle value.
    match unsafe { FindWindowExW(None, Some(host), w!("WorkerW"), PCWSTR::null()).ok() } {
        Some(paired) => paired == worker_w,
        None => false,
    }
}

unsafe fn setup_desktop_layer_once() -> Option<DesktopHandles> {
    let progman = FindWindowW(w!("Progman"), PCWSTR::null()).ok()?;
    if progman.0.is_null() {
        return None;
    }

    // A failed read (0 + last-error, e.g. Progman died after the lookup)
    // must not classify as classic: bail so the caller's retry re-reads
    // instead of assembling a classic handle set from a guessed style.
    let Some(ex_style) = read_window_exstyle(progman) else {
        return None;
    };
    let is_raised_layered_desktop = (ex_style & WS_EX_NOREDIRECTIONBITMAP.0) != 0;

    // Spawn WorkerW behind desktop icons. A hung Explorer answers at once instead of costing
    // the caller (sometimes the UI thread) the whole timeout.
    let mut result: usize = 0;
    let _ = SendMessageTimeoutW(
        progman,
        WM_SPAWN_WORKERW,
        WPARAM(0xD),
        LPARAM(0x1),
        SMTO_NORMAL | SMTO_ABORTIFHUNG,
        1000,
        Some(&mut result as *mut usize),
    );

    // The WorkerW immediately following Progman in top-level Z-order
    // (bounded walk): on some Explorer generations the icons DefView
    // is hosted by that following WorkerW rather than by Progman
    // itself. Either window may anchor the DefView search below; any
    // other top-level window hosting a `SHELLDLL_DefView` child must
    // not (round-37): the first DefView found by an unanchored
    // enumeration can belong to an unrelated top-level window, pairing
    // this desktop layer with the wrong window entirely.
    let following_worker_w = {
        let mut following = HWND::default();
        let mut cur = GetWindow(progman, GW_HWNDNEXT).ok();
        let mut hops = 0;
        while let Some(h) = cur {
            if h.0.is_null() || hops > MAX_SIBLING_WALK {
                break;
            }
            if window_class_is(h, "WorkerW") {
                following = h;
                break;
            }
            hops += 1;
            cur = GetWindow(h, GW_HWNDNEXT).ok();
        }
        following
    };

    struct FindCtx {
        shell_view: HWND,
        worker_w: HWND,
        progman: HWND,
        following_worker_w: HWND,
    }
    let mut ctx = FindCtx {
        shell_view: HWND::default(),
        worker_w: HWND::default(),
        progman,
        following_worker_w,
    };

    unsafe extern "system" fn enum_proc(top_hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut FindCtx);
        // Anchor the DefView host to Progman (or its following WorkerW)
        // specifically: skip every other top-level candidate window.
        if top_hwnd != ctx.progman && top_hwnd != ctx.following_worker_w {
            return BOOL(1);
        }
        if let Ok(def_view) =
            FindWindowExW(Some(top_hwnd), None, w!("SHELLDLL_DefView"), PCWSTR::null())
        {
            if !def_view.0.is_null() {
                // Reset per candidate and stop at the first *complete* pair: keeping the
                // last match (and a stale worker from an earlier candidate) could pair a
                // DefView host with another top-level window's WorkerW.
                ctx.shell_view = def_view;
                ctx.worker_w = HWND::default();
                if let Ok(next_worker) =
                    FindWindowExW(None, Some(top_hwnd), w!("WorkerW"), PCWSTR::null())
                {
                    if !next_worker.0.is_null() {
                        ctx.worker_w = next_worker;
                        return BOOL(0); // complete pair: stop enumerating
                    }
                }
            }
        }
        BOOL(1)
    }

    let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut FindCtx as isize));
    let mut shell_dll_defview = ctx.shell_view;
    let mut worker_w = ctx.worker_w;

    // Windows 11 24H2 override: WorkerW is a direct child of Progman below SHELLDLL_DefView
    if is_raised_layered_desktop {
        if let Ok(child_worker) = FindWindowExW(Some(progman), None, w!("WorkerW"), PCWSTR::null())
        {
            if !child_worker.0.is_null() {
                worker_w = child_worker;
            }
        }
        // On 24H2 SHELLDLL_DefView is also a direct child of Progman. Fetch it fresh
        // unconditionally (like WorkerW above): the enumeration above can leave a
        // stale DefView from a previous Explorer generation, which would then fail
        // revalidation forever and never be replaced.
        if let Ok(def_view) =
            FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null())
        {
            if !def_view.0.is_null() {
                shell_dll_defview = def_view;
            }
        }
    }

    if worker_w.0.is_null() {
        return None;
    }
    // On 24H2 the wallpaper is ordered below DefView; without it (Explorer still starting) the
    // window would land above the icons. Callers retry.
    if is_raised_layered_desktop && shell_dll_defview.0.is_null() {
        return None;
    }

    Some(DesktopHandles {
        progman,
        shell_dll_defview,
        worker_w,
        is_raised_layered_desktop,
    })
}

/// Raised (24H2) sibling order under `Progman` must be
/// `SHELLDLL_DefView` -> ... -> `hwnd` -> ... -> `WorkerW`: both `hwnd` seen after
/// `DefView` *and* a `WorkerW` seen after `hwnd` are required (merely appearing
/// somewhere after `DefView` does not prove `WorkerW` stayed below it).
pub(crate) unsafe fn raised_order_ok(defview: HWND, hwnd: HWND, worker_w: HWND) -> bool {
    let mut seen_self = false;
    let mut cur = GetWindow(defview, GW_HWNDNEXT).ok();
    let mut hops = 0;
    while let Some(h) = cur {
        // Walk until the match or the end of the sibling list (the
        // generous cap above only guards a pathological cycle), so a
        // legitimate placement past 64 siblings is not false-failed
        // (round-49).
        if h.0.is_null() || hops > MAX_SIBLING_WALK {
            return false;
        }
        if h == hwnd {
            seen_self = true;
        } else if h == worker_w {
            return seen_self;
        }
        hops += 1;
        cur = GetWindow(h, GW_HWNDNEXT).ok();
    }
    false
}

fn find_progman_hwnd() -> Option<HWND> {
    // SAFETY: read-only window lookup accepting any handle value.
    unsafe {
        FindWindowW(w!("Progman"), PCWSTR::null())
            .ok()
            .filter(|p| !p.0.is_null())
    }
}

/// Reads a window's extended style, or `None` when the read itself failed
/// (a zero return is a legitimate style only when no error was set: the
/// last error is preset to `ERROR_SUCCESS` so a dying handle's failed read
/// is distinguishable from a real zero style).
fn read_window_exstyle(hwnd: HWND) -> Option<u32> {
    use windows::Win32::Foundation::{GetLastError, SetLastError, ERROR_SUCCESS};
    // SAFETY: plain last-error accessors.
    unsafe { SetLastError(ERROR_SUCCESS) };
    // SAFETY: read-only style query accepting any handle value.
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
    if style == 0 && unsafe { GetLastError() } != ERROR_SUCCESS {
        return None;
    }
    Some(style)
}

/// Whether Progman carries `WS_EX_NOREDIRECTIONBITMAP` (Windows 11 24H2+ raised
/// layered desktop), as `Option`: `Some(true/false)` only when detection
/// actually succeeded (Progman found, style read, handle revalidated);
/// `None` when detection failed/was inconclusive (Progman absent, dying
/// handle, failed style read). Callers must not read `None` as proven
/// classic (`Some(false)`): a failed detection is unknown, not evidence
/// the desktop is classic. An OS-level property, so a *successful*
/// detection is cached together with the HWND it was read from. The
/// cached handle is revalidated on every call by re-finding Progman and
/// comparing HWNDs (plus the class check) *and re-reading its style*
/// (with alive/class revalidated again after that read before the
/// verdict is cached/returned, round-49): an
/// Explorer restart can recycle HWND values (a new Progman at the same
/// HWND value must not inherit the old generation's bit), and a Progman
/// that died between the lookup and the style read yields a failed
/// (zero-with-error) read — caching that `false` (the old behaviour, and
/// a plain `OnceLock<bool>`'s early-miss latch) misclassified every later
/// WorkerW-parent check on a 24H2 system. A stale/absent handle, and a
/// failed style read, are never cached.
fn progman_is_raised_layered_proven() -> Option<bool> {
    // The HWND is stored as a raw address: windows' HWND is not `Sync`, so it
    // cannot live in a static directly.
    static RAISED: parking_lot::Mutex<Option<(usize, bool)>> = parking_lot::const_mutex(None);
    let mut cache = RAISED.lock();
    if let Some((hwnd_addr, raised)) = *cache {
        let hwnd = HWND(hwnd_addr as *mut std::ffi::c_void);
        // SAFETY: read-only queries accepting any handle value.
        if find_progman_hwnd() == Some(hwnd) && window_class_is(hwnd, "Progman") {
            match read_window_exstyle(hwnd) {
                Some(style) => {
                    let fresh = style & WS_EX_NOREDIRECTIONBITMAP.0 != 0;
                    // Revalidate the handle after the ex-style read
                    // before caching/returning the verdict (round-49,
                    // mirroring the fresh-detection leg's
                    // death-between-find-and-read guard below):
                    // Progman may have died (or its HWND been recycled
                    // by a restarted Explorer) between the find above
                    // and this read, and caching the bit read from the
                    // dying handle would misclassify the new generation.
                    // On failure drop the cache and fall through to
                    // redetect instead of returning the stale verdict.
                    if find_progman_hwnd() == Some(hwnd) && window_class_is(hwnd, "Progman") {
                        if fresh != raised {
                            *cache = Some((hwnd_addr, fresh));
                        }
                        return Some(fresh);
                    }
                    *cache = None;
                }
                // Dying handle (failed read): trust neither the cached bit
                // nor the zero read — drop and redetect below.
                None => *cache = None,
            }
        } else {
            // Stale handle (Explorer restarted/recycled it): drop and redetect.
            *cache = None;
        }
    }
    // SAFETY: read-only window lookup/style query accepting any handle value.
    let detected = find_progman_hwnd().and_then(|p| {
        read_window_exstyle(p).map(|style| (p, style & WS_EX_NOREDIRECTIONBITMAP.0 != 0))
    });
    match detected {
        Some((p, raised)) => {
            // Death-between-find-and-read guard: only cache (and only trust)
            // the result when the handle still is Progman's HWND afterwards.
            let still_progman = find_progman_hwnd() == Some(p) && window_class_is(p, "Progman");
            if still_progman {
                *cache = Some((p.0 as usize, raised));
                Some(raised)
            } else {
                // Died/recycled between find and read: unknown, not classic.
                None
            }
        }
        // Absent/failed lookup: unknown for this call only (`None`, never
        // proven classic) and retry on the next one instead of caching
        // the failure.
        None => None,
    }
}

/// The *true* parent of `hwnd`, or `None` when it is a top-level window.
/// `GetParent` (and `GWLP_HWNDPARENT`) return the *owner* for an owned
/// top-level `WS_POPUP` window, not a parent: only a `WS_CHILD` window has
/// a true parent (read back via `GWLP_HWNDPARENT`, falling back to
/// `GetParent`), while a top-level window's `GW_OWNER` is an owner, so it
/// has no parent to restore to or to map rects against. Treating the
/// owner as a parent stranded a rolled-back window as a child of its
/// owner and shifted rect mapping by the owner's origin.
///
/// # Safety
/// Read-only queries accepting any handle value.
pub(crate) unsafe fn true_window_parent(hwnd: HWND) -> Option<HWND> {
    if hwnd.0.is_null() {
        return None;
    }
    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
    if style & WS_CHILD.0 == 0 {
        // Top-level (owned or unowned): `GWLP_HWNDPARENT`/`GetParent`
        // would report the `GW_OWNER` owner here, which is not a parent.
        return None;
    }
    let parent_ptr = GetWindowLongPtrW(hwnd, GWLP_HWNDPARENT);
    if parent_ptr != 0 {
        return Some(HWND(parent_ptr as *mut std::ffi::c_void));
    }
    GetParent(hwnd).ok().filter(|p| !p.0.is_null())
}

/// Read-only check used by fast paths: is `hwnd` a child of a desktop parent
/// (`Progman` on 24H2 with correct DefView/`WorkerW` sibling order, or a classic
/// `WorkerW`)? Any other parent (including an owner reached past a top-level
/// window) is not the desktop parent.
pub(crate) unsafe fn desktop_parent_order_ok(hwnd: HWND) -> bool {
    // True parent only: an owned top-level window's owner (returned by
    // `GetParent`) is not a desktop parent.
    let Some(parent) = true_window_parent(hwnd) else {
        return false;
    };
    if window_class_is(parent, "WorkerW") {
        // On 24H2+ (Progman raised/layered) the required desktop parent is
        // Progman itself and WorkerW is its child — a WorkerW parent there is
        // a grandchild placement, not the desktop parent. Only a PROVEN
        // classic detection (`Some(false)`) accepts a WorkerW parent: a
        // failed Progman detection is unknown (`None`), not classic
        // proven, so it takes the mismatch/retry path (`false`) instead of
        // accepting the placement on a guess.
        return progman_is_raised_layered_proven() == Some(false);
    }
    if !window_class_is(parent, "Progman") {
        return false;
    }
    // Progman children in z-order: DefView must precede hwnd, WorkerW must follow it.
    let mut seen_defview = false;
    let mut seen_self = false;
    let mut cur = GetWindow(parent, GW_CHILD).ok();
    let mut hops = 0;
    while let Some(h) = cur {
        // Walk until the match or the end of the sibling list (the
        // generous cap above only guards a pathological cycle), so a
        // `Progman` child past 64 siblings is not false-failed
        // (round-49, twin of `raised_order_ok`).
        if h.0.is_null() || hops > MAX_SIBLING_WALK {
            return false;
        }
        if h == hwnd {
            seen_self = true;
        } else if window_class_is(h, "SHELLDLL_DefView") && !seen_self {
            seen_defview = true;
        } else if window_class_is(h, "WorkerW") && seen_self {
            return seen_defview;
        }
        hops += 1;
        cur = GetWindow(h, GW_HWNDNEXT).ok();
    }
    false
}

/// Attaches a per-monitor wallpaper HWND behind the desktop icons for `monitor_bounds` (in virtual screen coords).
///
/// # Safety
/// `hwnd` must be a window owned by this process; `desktop` must come from a current
/// [`setup_desktop_layer`] call.
pub unsafe fn attach_hwnd_to_desktop(
    hwnd: HWND,
    desktop: &DesktopHandles,
    monitor_bounds: RECT,
) -> bool {
    if !IsWindow(Some(hwnd)).as_bool() {
        return false;
    }
    let width = saturating_rect_span(monitor_bounds.left, monitor_bounds.right);
    let height = saturating_rect_span(monitor_bounds.top, monitor_bounds.bottom);
    if width <= 0 || height <= 0 {
        return false;
    }
    // Snapshot the original placement so a failed attach restores it instead of leaving a
    // child-styled, unparented window believed attached.
    let orig_style = GetWindowLongPtrW(hwnd, GWL_STYLE);
    let orig_ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
    // True parent only: `GetParent` on an owned top-level `WS_POPUP`
    // returns its owner, and restoring that with `SetParent(owner)`
    // would strand the window as a child of its owner instead of
    // top-level (with the original top-level styles restored on top).
    let orig_parent = true_window_parent(hwnd);
    // The window preceding `hwnd` in its original parent's (or the top-level)
    // z-order, so rollback can restore the insert-after position, not just the
    // parent/styles/rect.
    let orig_prev_sibling = GetWindow(hwnd, GW_HWNDPREV).ok().filter(|h| !h.0.is_null());
    let mut orig_rect = RECT::default();
    let _ = GetWindowRect(hwnd, &mut orig_rect);
    let fail = |hwnd: HWND| -> bool {
        // Restore the original parent (or detach back to a top-level window when it
        // had none — leaving it parented to the desktop layer with top-level styles
        // restored would strand it invisibly), then the original styles and rect.
        // The restore is retried with backoff and verified by reading the
        // parent back (the windows crate maps a previous NULL parent to
        // `Err` even on success, so its result alone cannot prove failure):
        // a single failed `SetParent` must not strand the window under the
        // desktop layer. If every retry fails, the failure is logged loudly
        // and this attach still reports failure, so the caller's
        // re-attach/refresh path (which re-derives parentage from scratch)
        // is forced instead of the window being believed rolled back.
        let restore_parent = |target: Option<HWND>| -> bool {
            for attempt in 0..3u32 {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(u64::from(attempt) * 10));
                }
                let _ = SetParent(hwnd, target);
                // Restore the original styles BEFORE verifying the parent
                // (round-51): `true_window_parent` gates on `WS_CHILD`, so
                // verifying while the attach-time `WS_CHILD` style is still
                // installed misreads a successfully detached owned
                // top-level window (its `GWLP_HWNDPARENT`/`GetParent` now
                // reports its owner, i.e. `Some(owner) != None`) as a
                // failed restore and retries/logs spuriously. With the
                // original styles back, the `WS_CHILD` gate classifies a
                // top-level window as parentless again; the raw-pointer
                // check for the `None` target additionally catches a
                // failed detach hiding behind the restored top-level style
                // (still parented to the desktop layer, whose handle is
                // neither null nor the `GW_OWNER` owner).
                SetWindowLongPtrW(hwnd, GWL_STYLE, orig_style);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, orig_ex_style);
                // Verify against the true parent, not `GetParent`: a
                // detached owned top-level window reports its owner via
                // `GetParent`, which would never read back as `None`.
                if true_window_parent(hwnd) != target {
                    continue;
                }
                if target.is_none() {
                    // Raw parent pointer must be null (unowned top-level)
                    // or the owner (`GW_OWNER`): anything else is a real
                    // parent the failed detach left in place.
                    let raw_parent = GetWindowLongPtrW(hwnd, GWLP_HWNDPARENT);
                    let owner_ptr = GetWindow(hwnd, GW_OWNER)
                        .ok()
                        .filter(|h| !h.0.is_null())
                        .map_or(0, |h| h.0 as isize);
                    if raw_parent != 0 && raw_parent != owner_ptr {
                        continue;
                    }
                }
                return true;
            }
            // Styles were restored on every attempt above, including the
            // last, so a failed restore still leaves the original styles.
            false
        };
        let (pos_x, pos_y) = match orig_parent {
            Some(parent) => {
                if !restore_parent(Some(parent)) {
                    tracing::warn!(
                        "attach rollback: restoring parent failed after retries; \
                         window left with unexpected parent (attach reported failed)"
                    );
                }
                let mut pts = [POINT {
                    x: orig_rect.left,
                    y: orig_rect.top,
                }];
                let _ = MapWindowPoints(None, Some(parent), &mut pts);
                (pts[0].x, pts[0].y)
            }
            None => {
                if !restore_parent(None) {
                    tracing::warn!(
                        "attach rollback: detaching to top-level failed after \
                         retries; window left with unexpected parent (attach \
                         reported failed)"
                    );
                }
                (orig_rect.left, orig_rect.top)
            }
        };
        // Original styles are already restored (and the parent verified
        // against them) inside `restore_parent` above (round-51).
        let w = saturating_rect_span(orig_rect.left, orig_rect.right);
        let h = saturating_rect_span(orig_rect.top, orig_rect.bottom);
        if w > 0 && h > 0 {
            let insert_after = orig_prev_sibling.unwrap_or(HWND_TOP);
            let _ = SetWindowPos(
                hwnd,
                Some(insert_after),
                pos_x,
                pos_y,
                w,
                h,
                SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
        false
    };

    // Map the monitor rectangle (screen coordinates) straight into the parent's client space.
    // Reading the window rect back would be wrong for a window that is already a child: its
    // position is then parent-relative, and every re-attach shifted it by the parent's origin
    // (820 px up with a monitor above the primary).
    let target_parent = if desktop.is_raised_layered_desktop {
        desktop.progman
    } else {
        desktop.worker_w
    };
    let mut pts = [
        POINT {
            x: monitor_bounds.left,
            y: monitor_bounds.top,
        },
        POINT {
            x: monitor_bounds.right,
            y: monitor_bounds.bottom,
        },
    ];
    // `None` = screen coordinates.
    let _ = MapWindowPoints(None, Some(target_parent), &mut pts);

    // 3. Apply parent and Z-order depending on Win11 24H2 vs classic WorkerW
    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
    let new_style = (style & !WS_POPUP.0) | WS_CHILD.0 | WS_VISIBLE.0;
    SetWindowLongPtrW(hwnd, GWL_STYLE, new_style as isize);

    if desktop.is_raised_layered_desktop {
        // MUST add WS_EX_LAYERED with alpha=255 BEFORE SetParent on 24H2
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (ex_style | WS_EX_LAYERED.0) as isize);
        if SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA).is_err() {
            return fail(hwnd);
        }

        // `SetParent` returns the *previous* parent: for a top-level window that
        // is NULL, which the windows crate surfaces as `Err` even on success.
        // Parentage is verified explicitly below (`parent_ok`), so any real
        // failure is caught there (and by the order/pos checks) — do not treat
        // the raw `Err` as failure here.
        let _ = SetParent(hwnd, Some(desktop.progman));

        // Order hwnd directly beneath SHELLDLL_DefView
        if SetWindowPos(
            hwnd,
            Some(desktop.shell_dll_defview),
            pts[0].x,
            pts[0].y,
            width,
            height,
            SWP_NOACTIVATE,
        )
        .is_err()
        {
            return fail(hwnd);
        }

        // Ensure WorkerW stays at the very bottom of Progman's children. Explorer's window:
        // asynchronous, so a hung Explorer cannot block the calling (often the UI) thread.
        // NOTE: never SPI_SETDESKWALLPAPER here; on 24H2 it destroys the child WorkerW.
        // Verify the result actually took — parent, layered style, and (by querying the
        // sibling order after the moves) WorkerW actually below hwnd under Progman.
        // The bottom move is async, so retry it briefly before declaring failure.
        // Poll until a deadline (re-issuing the async bottom move each round),
        // then take one final reading: checking immediately after an async move
        // — and sleeping after the last failed check without rechecking — could
        // declare failure for an order that settled during the last sleep.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
        let mut order_ok = false;
        loop {
            let _ = SetWindowPos(
                desktop.worker_w,
                Some(HWND_BOTTOM),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            );
            order_ok = raised_order_ok(desktop.shell_dll_defview, hwnd, desktop.worker_w);
            if order_ok || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        order_ok = raised_order_ok(desktop.shell_dll_defview, hwnd, desktop.worker_w);
        let parent_ok = true_window_parent(hwnd) == Some(desktop.progman);
        let ex_ok = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0 != 0;
        // Success verify (round-42): the forwarded handle set must still
        // be the live desktop (Explorer may have restarted/recycled it
        // during the moves above) — reporting success against a dead or
        // recycled Progman/WorkerW/DefView would strand the window under
        // a stale generation believed attached.
        let handles_live = desktop_handles_still_live(desktop);
        if !parent_ok || !ex_ok || !order_ok || !handles_live {
            return fail(hwnd);
        }
    } else {
        // As on the raised branch: an `Err` here may only mean the previous
        // parent was NULL (top-level window). The true-parent verification
        // after the move below is the success criterion.
        let _ = SetParent(hwnd, Some(desktop.worker_w));
        // Top of WorkerW's children, so a re-attached webview sits above a recreated renderer
        // surface. No SPI_SETDESKWALLPAPER here: with a NULL path it reset the user's Windows
        // wallpaper on every attach.
        if SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            pts[0].x,
            pts[0].y,
            width,
            height,
            SWP_NOACTIVATE,
        )
        .is_err()
        {
            return fail(hwnd);
        }
        if true_window_parent(hwnd) != Some(desktop.worker_w) {
            return fail(hwnd);
        }
        // Success verify (round-42, classic leg): as on the raised
        // branch, the forwarded handles must still be the live desktop
        // at the moment success is reported.
        if !desktop_handles_still_live(desktop) {
            return fail(hwnd);
        }
    }

    true
}

/// Moves an attached wallpaper window back over `monitor_bounds` (virtual screen coordinates)
/// when it is no longer there. A child window moves with its parent, and Explorer can move
/// `Progman` / `WorkerW` after the window was attached (while it is still starting at sign-in,
/// or when a display above or left of the primary changes the virtual screen's origin) without
/// any display change: the wallpaper then sat shifted, with the Windows wallpaper showing in
/// the strip it left. Returns whether the window was moved.
///
/// # Safety
/// `hwnd` must be a window owned by this process. When `desktop` is
/// `Some`, it must come from a *current* [`setup_desktop_layer`] call
/// (the current Explorer generation): the handles are forwarded to
/// [`attach_hwnd_to_desktop`] on drift, and a stale set whose HWND
/// values Explorer has since recycled would re-attach the window under
/// an unrelated window. The forwarded handles are revalidated below
/// (round-42) before that forward; a set that no longer validates is
/// not forwarded (returns `false`, no move) so the caller re-runs
/// `setup_desktop_layer` and retries with the current generation.
pub unsafe fn keep_over_monitor(
    hwnd: HWND,
    desktop: Option<&DesktopHandles>,
    monitor_bounds: RECT,
) -> bool {
    // With handles, drift is repaired by a full re-attach (parent, layered style and —
    // on 24H2 — the insert-below-DefView ordering, which a rect-only move cannot fix when
    // Explorer recreates WorkerW above the wallpaper): rect match alone is not "fine".
    if let Some(desktop) = desktop {
        let target_parent = if desktop.is_raised_layered_desktop {
            desktop.progman
        } else {
            desktop.worker_w
        };
        let parent_ok = true_window_parent(hwnd) == Some(target_parent);
        let mut current = RECT::default();
        let rect_ok = GetWindowRect(hwnd, &mut current).is_ok() && current == monitor_bounds;
        let layered_ok = !desktop.is_raised_layered_desktop
            || GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0 != 0;
        let order_ok = if desktop.is_raised_layered_desktop {
            // Sibling order under Progman must be DefView -> hwnd -> WorkerW, with
            // WorkerW actually found below hwnd (not merely hwnd after DefView).
            raised_order_ok(desktop.shell_dll_defview, hwnd, desktop.worker_w)
        } else {
            true
        };
        if parent_ok && rect_ok && layered_ok && order_ok {
            return false;
        }
        // Revalidate the forwarded handles (round-42): Explorer may have
        // restarted since they were captured, recycling the HWND values
        // into unrelated windows. Forwarding a stale set would attach
        // under (or roll back against) the wrong generation; refuse the
        // move instead so the caller fetches a current set and retries.
        if !desktop_handles_valid(desktop) {
            tracing::warn!(
                "keep_over_monitor: forwarded desktop handles failed \
                 revalidation; not re-attaching (caller should refresh \
                 via setup_desktop_layer)"
            );
            return false;
        }
        return attach_hwnd_to_desktop(hwnd, desktop, monitor_bounds);
    }
    let mut current = RECT::default();
    if GetWindowRect(hwnd, &mut current).is_err() || current == monitor_bounds {
        return false;
    }
    // Map against the TRUE parent only: `GetParent` on an owned top-level
    // window returns its owner, and mapping screen rects against that
    // owner shifted the window by the owner's origin. A top-level window
    // has no parent, so its position is already in screen coordinates
    // (`MapWindowPoints` from `None` is a no-op) and the rect moves as-is.
    let true_parent = true_window_parent(hwnd);
    let mut pts = [
        POINT {
            x: monitor_bounds.left,
            y: monitor_bounds.top,
        },
        POINT {
            x: monitor_bounds.right,
            y: monitor_bounds.bottom,
        },
    ];
    if let Some(parent) = true_parent {
        let _ = MapWindowPoints(None, Some(parent), &mut pts);
    }
    // Zero/negative-size guard (round-50, inverted bounds round-51):
    // a degenerate (zero-width/zero-height, or inverted — a negative
    // `saturating_rect_span`, not 0) target bounds must never reach
    // `SetWindowPos` on this rect-only leg — it would collapse the
    // wallpaper window to a zero size. Refuse the move instead; the
    // caller retries once a real monitor rect is available.
    let width = saturating_rect_span(monitor_bounds.left, monitor_bounds.right);
    let height = saturating_rect_span(monitor_bounds.top, monitor_bounds.bottom);
    if width <= 0 || height <= 0 {
        return false;
    }
    SetWindowPos(
        hwnd,
        None,
        pts[0].x,
        pts[0].y,
        width,
        height,
        SWP_NOZORDER | SWP_NOACTIVATE,
    )
    .is_ok()
}

static TASKBAR_CREATED_MSG: OnceLock<u32> = OnceLock::new();
/// One installed lifecycle sender plus an identity token unique to the watcher
/// thread that installed it. The token lets an exiting watcher clear the slot
/// only when it still holds *its own* sender (`std::sync::Arc::ptr_eq`):
/// clearing unconditionally let a slow-exiting old watcher erase a newer
/// watcher's sender that had been installed in the meantime (the newer watcher
/// then ran with no receiver-side slot and its events went nowhere).
struct LifecycleSlot {
    tx: Sender<DesktopLifecycleEvent>,
    token: std::sync::Arc<()>,
}
/// Replaceable sender slot: only installed once the watcher thread has actually created its
/// window, and cleared if startup fails, so a later call can retry (the old OnceLock was
/// poisoned forever by one early failure).
static LIFECYCLE_TX: parking_lot::Mutex<Option<LifecycleSlot>> = parking_lot::const_mutex(None);

/// Clears the sender slot only if it still holds the sender installed under
/// `token` (see [`LifecycleSlot`]).
fn clear_lifecycle_slot_if_ours(token: &std::sync::Arc<()>) {
    let mut slot = LIFECYCLE_TX.lock();
    if slot
        .as_ref()
        .is_some_and(|s| std::sync::Arc::ptr_eq(&s.token, token))
    {
        *slot = None;
    }
}

/// RAII slot guard held by the watcher thread for its whole installed
/// lifetime: a panic anywhere in the watcher loop (poll, wndproc dispatch,
/// enumeration) unwinds through this guard and clears the slot, instead of
/// leaving a dead sender installed forever (which would make every later
/// spawn fail with `AlreadyExists`).
struct LifecycleSlotGuard {
    token: std::sync::Arc<()>,
}

impl Drop for LifecycleSlotGuard {
    fn drop(&mut self) {
        clear_lifecycle_slot_if_ours(&self.token);
    }
}

/// Last complete topology fingerprint reported (by the poll loop or the
/// wndproc), shared so a wndproc-reported change moves the poll baseline
/// instead of being re-reported as a change by the next poll. Per monitor:
/// `(device name, stable id, monitor rect l/t/r/b, work rect l/t/r/b,
/// is-primary, effective DPI)` — work rect (taskbar-driven work-area
/// changes), primary flag and stable id are all topology-visible, so all
/// are fingerprinted.
type TopologyFingerprint = Vec<(
    String,
    String,
    i32,
    i32,
    i32,
    i32,
    i32,
    i32,
    i32,
    i32,
    bool,
    u32,
)>;
static TOPOLOGY_BASELINE: parking_lot::Mutex<Option<TopologyFingerprint>> =
    parking_lot::const_mutex(None);

/// A fingerprint is only trustworthy when the enumeration was complete:
/// `EnumDisplayMonitors` succeeded, every per-monitor info query
/// succeeded, and the stable-identity query succeeded
/// (`enumeration_complete`, from [`enumerate_monitors_win32_snapshot`],
/// which folds in `identities_fresh` — round-43) — a non-empty list with non-zero
/// DPIs can still be missing a monitor whose info query failed — plus at
/// least one monitor and a non-zero effective DPI for every entry. An
/// incomplete fingerprint must not be treated as a topology change.
fn fingerprint_complete(fingerprint: &TopologyFingerprint, enumeration_complete: bool) -> bool {
    enumeration_complete && !fingerprint.is_empty() && fingerprint.iter().all(|e| e.11 != 0)
}

/// Sends one lifecycle event. On failure (receiver gone) the slot is cleared,
/// so no further sends are attempted into a dead channel and a later spawn can
/// install a fresh sender. Returns whether the event was delivered.
/// Returns `false` only when a live slot existed but its receiver is gone
/// (callers then exit the watcher loop). An empty slot — a broadcast reaching
/// the wndproc before the watcher finished installing its sender — is not
/// fatal and returns `true` (the event is dropped, as before, but the watcher
/// must not quit over a message that raced its own startup).
fn lifecycle_send(event: DesktopLifecycleEvent) -> bool {
    let (tx, token) = {
        let slot = LIFECYCLE_TX.lock();
        match slot.as_ref() {
            Some(s) => (s.tx.clone(), std::sync::Arc::clone(&s.token)),
            None => return true,
        }
    };
    match tx.send(event) {
        Ok(()) => true,
        Err(_) => {
            // Receiver gone: clear the slot (only if it still holds the sender
            // we just failed on — a newer watcher may have replaced it).
            clear_lifecycle_slot_if_ours(&token);
            false
        }
    }
}

unsafe extern "system" fn lifecycle_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = *TASKBAR_CREATED_MSG.get().unwrap_or(&0);
    // WM_DPICHANGED (0x02E0) covers per-monitor DPI changes that leave the work area
    // unchanged; consumers diff geometry, so reporting it is harmless when nothing changed.
    const WM_DPICHANGED: u32 = 0x02E0;
    if taskbar_msg != 0 && msg == taskbar_msg {
        // A failed send means the receiver is gone: quit the watcher loop
        // (WM_QUIT is picked up by its PeekMessage pump) instead of looping
        // forever dispatching into a dead channel.
        if !lifecycle_send(DesktopLifecycleEvent::ExplorerRestarted) {
            PostQuitMessage(0);
        }
    } else if msg == WM_DISPLAYCHANGE
        || msg == WM_DPICHANGED
        || (msg == WM_SETTINGCHANGE && wparam.0 == SPI_SETWORKAREA.0 as usize)
    {
        crate::display_identity::invalidate_display_identities();
        // Move the poll baseline to this (complete) fingerprint so the polling
        // loop does not re-report the same change as a fresh topology change.
        // Only a complete fingerprint (non-empty, every DPI queried) may be
        // sent as a topology change: a partial enumeration (transient query
        // failure) sending its truncated list would make consumers tear down
        // monitors that are still connected.
        // Snapshot once: the event payload is the SAME monitor list the
        // fingerprint was computed from (re-enumerating after moving the
        // baseline could send a different generation than the one whose
        // completeness was just verified).
        let (monitors, fingerprint, enumeration_complete) = monitor_topology_snapshot();
        if fingerprint_complete(&fingerprint, enumeration_complete) {
            *TOPOLOGY_BASELINE.lock() = Some(fingerprint);
            if !lifecycle_send(DesktopLifecycleEvent::DisplayTopologyChanged(monitors)) {
                PostQuitMessage(0);
            }
        }
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// One topology snapshot: the monitor list, its fingerprint (device and
/// stable id, monitor/work rects, primary flag, effective DPI) and whether
/// the underlying enumeration was complete.
/// The watcher window is 0x0 on the primary, so `WM_DPICHANGED` never
/// fires for DPI changes on other monitors; polling this fingerprint catches
/// them. Callers send `monitors` (not a re-enumeration) as the change
/// payload, so payload and fingerprint are the same generation.
fn monitor_topology_snapshot() -> (Vec<Win32MonitorDesc>, TopologyFingerprint, bool) {
    // SAFETY: read-only enumeration/query calls on current monitor rects.
    unsafe {
        let (monitors, enumeration_complete) = enumerate_monitors_win32_snapshot();
        let fingerprint = topology_fingerprint(&monitors);
        (monitors, fingerprint, enumeration_complete)
    }
}

/// The topology fingerprint of an already-enumerated monitor list (see
/// [`TopologyFingerprint`]). Recomputed from the same list after a stable-id
/// refresh so the stored baseline and the sent payload stay one generation.
///
/// # Safety
/// Calls read-only monitor/DPI queries on the monitors' rects.
unsafe fn topology_fingerprint(monitors: &[Win32MonitorDesc]) -> TopologyFingerprint {
    use windows::Win32::Graphics::Gdi::{MonitorFromRect, MONITOR_DEFAULTTONULL};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    // SAFETY: read-only queries on current monitor rects (see doc comment).
    unsafe {
        monitors
            .iter()
            .map(|m| {
                let r = m.monitor_rect;
                let w = m.work_rect;
                let hmon = MonitorFromRect(&r, MONITOR_DEFAULTTONULL);
                let dpi = if hmon.0.is_null() {
                    0
                } else {
                    let (mut dx, mut dy) = (0u32, 0u32);
                    GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy)
                        .map(|_| dx)
                        .unwrap_or(0)
                };
                (
                    m.device_name.clone(),
                    m.monitor_id.clone(),
                    r.left,
                    r.top,
                    r.right,
                    r.bottom,
                    w.left,
                    w.top,
                    w.right,
                    w.bottom,
                    m.is_primary,
                    dpi,
                )
            })
            .collect()
    }
}

/// Owner handle for a lifecycle watcher started with
/// [`spawn_desktop_lifecycle_watcher_owned`]: the watcher thread holds only
/// a `Weak` to this token and checks it on every poll wake, so dropping the
/// owner (e.g. the desktop surface that owns the receiver) stops the watcher
/// promptly even when the display topology is perfectly stable — previously
/// a dropped receiver was only discovered on the next event send, leaking
/// the watcher thread/window (and its slot) indefinitely.
pub struct DesktopLifecycleWatcher {
    /// Held (never read) purely for its `Weak` liveness check in the watcher.
    #[allow(dead_code)]
    owner_token: std::sync::Arc<()>,
}

/// Spawns a dedicated Win32 message listener that catches `TaskbarCreated` (explorer.exe crash/restart)
/// and `WM_DISPLAYCHANGE` / `SPI_SETWORKAREA` (monitor hotplug, resolution, or DPI scaling changes).
///
/// The caller-supplied sender is installed into the slot by the watcher thread
/// *before* it signals ready, so no broadcast arriving between window creation and
/// the caller's handshake return can be dispatched into an empty slot and lost. A
/// spawn/window failure — or an already-running watcher, or a startup timeout — is
/// returned as an error (never a false `Ok` with the sender silently dropped), and
/// the watcher thread exits without creating/keeping a window if the handshake was
/// abandoned, so a later call can retry cleanly. The thread also periodically
/// re-queries per-monitor geometry/DPI (the 0x0 watcher window never receives
/// `WM_DPICHANGED` for other monitors).

/// Spawns the lifecycle watcher and returns an owner token (see
/// [`DesktopLifecycleWatcher`]): dropping the returned handle stops the
/// watcher on its next poll wake.
pub fn spawn_desktop_lifecycle_watcher_owned(
    tx: Sender<DesktopLifecycleEvent>,
) -> std::io::Result<DesktopLifecycleWatcher> {
    let owner_token = std::sync::Arc::new(());
    let weak = std::sync::Arc::downgrade(&owner_token);
    spawn_desktop_lifecycle_watcher_impl(tx, Some(weak))?;
    Ok(DesktopLifecycleWatcher { owner_token })
}

/// Legacy spawn without an owner handle (kept for existing callers): the
/// owner token is retained for the process lifetime, preserving the previous
/// semantics (watcher lives until a send fails / process exit). New callers
/// should prefer [`spawn_desktop_lifecycle_watcher_owned`] and store the
/// returned [`DesktopLifecycleWatcher`] next to the receiver.
pub fn spawn_desktop_lifecycle_watcher(tx: Sender<DesktopLifecycleEvent>) -> std::io::Result<()> {
    static LEGACY_OWNER: parking_lot::Mutex<Option<std::sync::Arc<()>>> =
        parking_lot::const_mutex(None);
    let owner_token = std::sync::Arc::new(());
    let weak = std::sync::Arc::downgrade(&owner_token);
    let result = spawn_desktop_lifecycle_watcher_impl(tx, Some(weak));
    // Retain the token only on success: replacing a live watcher's token on
    // a failed (already-running) spawn would drop the old strength and stop
    // the healthy watcher via its Weak check.
    if result.is_ok() {
        *LEGACY_OWNER.lock() = Some(owner_token);
    }
    result
}

fn spawn_desktop_lifecycle_watcher_impl(
    tx: Sender<DesktopLifecycleEvent>,
    owner_token: Option<std::sync::Weak<()>>,
) -> std::io::Result<()> {
    if LIFECYCLE_TX.lock().is_some() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "desktop lifecycle watcher is already running",
        ));
    }
    let abandoned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_abandoned = std::sync::Arc::clone(&abandoned);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<std::io::Result<()>>();
    std::thread::Builder::new()
        .name("truongpaper-lifecycle".into())
        .spawn(move || unsafe {
            let fail = |msg: &str| {
                let _ = ready_tx.send(Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    msg.to_string(),
                )));
            };
            let msg_id = RegisterWindowMessageW(w!("TaskbarCreated"));
            if msg_id == 0 {
                // Registration failed (0): do not cache it in TASKBAR_CREATED_MSG
                // (the wndproc treats 0 as "never registered" and Explorer
                // restarts would be missed forever); fail this spawn so a later
                // call retries the registration.
                fail("RegisterWindowMessageW(\"TaskbarCreated\") failed");
                return;
            }
            if TASKBAR_CREATED_MSG.set(msg_id).is_err()
                && TASKBAR_CREATED_MSG.get() != Some(&msg_id)
            {
                fail("TaskbarCreated message registration was already taken by another id");
                return;
            }

            let hinstance = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
            let class_name = w!("TruongPaperLifecycleWatcher");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(lifecycle_wndproc),
                hInstance: hinstance.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            let atom = RegisterClassExW(&wc);
            if atom == 0 {
                use windows::Win32::Foundation::GetLastError;
                // ERROR_CLASS_ALREADY_EXISTS (1410): a previous watcher in this process.
                if GetLastError().0 != 1410 {
                    fail("RegisterClassExW failed for the lifecycle watcher window");
                    return;
                }
            }

            // Must be a top-level WS_POPUP window (NOT HWND_MESSAGE) to receive TaskbarCreated and WM_DISPLAYCHANGE broadcasts
            match CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            ) {
                Ok(hwnd) => {
                    use std::sync::atomic::Ordering;
                    // Handshake abandoned by the caller (timeout): exit without
                    // installing the sender or keeping a duplicate watcher window.
                    if thread_abandoned.load(Ordering::Acquire) {
                        let _ = DestroyWindow(hwnd);
                        let _ = ready_tx.send(Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "lifecycle watcher startup was abandoned",
                        )));
                        return;
                    }
                    // Install the sender BEFORE signalling ready, so a broadcast
                    // dispatched right after window creation cannot hit an empty
                    // slot and be lost. If another watcher won the slot meanwhile,
                    // tear this window down instead of running a duplicate.
                    let token = std::sync::Arc::new(());
                    let installed = {
                        let mut slot = LIFECYCLE_TX.lock();
                        if slot.is_none() {
                            *slot = Some(LifecycleSlot {
                                tx,
                                token: std::sync::Arc::clone(&token),
                            });
                            true
                        } else {
                            false
                        }
                    };
                    if !installed {
                        let _ = DestroyWindow(hwnd);
                        let _ = ready_tx.send(Err(std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            "desktop lifecycle watcher is already running",
                        )));
                        return;
                    }
                    // RAII: any panic from here on unwinds through this guard
                    // and clears our slot instead of leaking it forever.
                    let _slot_guard = LifecycleSlotGuard {
                        token: std::sync::Arc::clone(&token),
                    };
                    if thread_abandoned.load(Ordering::Acquire) {
                        // Abandoned while installing: uninstall our sender, tear
                        // the window down and exit rather than looping as a
                        // watcher the caller has already reported as failed.
                        clear_lifecycle_slot_if_ours(&token);
                        let _ = DestroyWindow(hwnd);
                        let _ = ready_tx.send(Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "lifecycle watcher startup was abandoned",
                        )));
                        return;
                    }
                    let _ = ready_tx.send(Ok(()));
                    // The caller may have timed out between the pre-send check
                    // and this send (already reporting failure): recheck before
                    // entering the loop, and if abandoned uninstall the sender
                    // and tear the window down instead of looping as a watcher
                    // the caller believes never started.
                    if thread_abandoned.load(Ordering::Acquire) {
                        clear_lifecycle_slot_if_ours(&token);
                        let _ = DestroyWindow(hwnd);
                        return;
                    }
                    // Pump with a timeout: periodically re-query per-monitor
                    // geometry/DPI, since WM_DPICHANGED on this 0x0 primary window
                    // never fires for other monitors' DPI changes.
                    let (_initial_monitors, initial_fingerprint, initial_complete) =
                        monitor_topology_snapshot();
                    let initial_is_complete =
                        fingerprint_complete(&initial_fingerprint, initial_complete);
                    let mut last_fingerprint = if initial_is_complete {
                        *TOPOLOGY_BASELINE.lock() = Some(initial_fingerprint.clone());
                        initial_fingerprint
                    } else {
                        Vec::new()
                    };
                    // An incomplete initial snapshot leaves no baseline to
                    // compare the first complete poll against: the first
                    // complete fingerprint then seeds the baseline silently
                    // instead of emitting a spurious topology change at
                    // startup (a shared baseline installed by the wndproc
                    // before that poll counts as seeded — see the poll).
                    let mut baseline_seeded = initial_is_complete;
                    let mut last_check = std::time::Instant::now();
                    loop {
                        // Recheck abandonment every iteration (the pump wakes
                        // every ~25ms / fingerprint poll every 500ms), not just
                        // before entering the loop: a caller that timed the
                        // handshake out after we started must still be able to
                        // stop this watcher instead of leaving a duplicate
                        // looping behind its back.
                        if thread_abandoned.load(Ordering::Acquire) {
                            break;
                        }
                        // Owner dropped (owned spawn): stop even when the
                        // topology is stable and no event send would ever
                        // discover the dead receiver.
                        if owner_token
                            .as_ref()
                            .is_some_and(|weak| weak.upgrade().is_none())
                        {
                            break;
                        }
                        let mut msg = MSG::default();
                        let mut quit = false;
                        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            if msg.message == WM_QUIT {
                                quit = true;
                                break;
                            }
                            let _ = TranslateMessage(&msg);
                            let _ = DispatchMessageW(&msg);
                        }
                        if quit {
                            break;
                        }
                        if last_check.elapsed() >= std::time::Duration::from_millis(500) {
                            last_check = std::time::Instant::now();
                            // Snapshot once: payload and fingerprint are the
                            // same enumeration generation (see wndproc).
                            let (monitors, fingerprint, enumeration_complete) =
                                monitor_topology_snapshot();
                            // Incomplete enumerations (transient query failures)
                            // keep the last good baseline instead of reporting a
                            // spurious topology change; wndproc-reported changes
                            // move the shared baseline, which this loop mirrors.
                            // (A baseline only ever holds complete fingerprints;
                            // the shared entry carries no flag of its own.)
                            let shared_baseline = TOPOLOGY_BASELINE.lock().clone();
                            if let Some(shared) = &shared_baseline {
                                if *shared != last_fingerprint && fingerprint_complete(shared, true)
                                {
                                    last_fingerprint = shared.clone();
                                    baseline_seeded = true;
                                }
                            }
                            if fingerprint_complete(&fingerprint, enumeration_complete)
                                && !baseline_seeded
                            {
                                // Seed silently (see `baseline_seeded`): store
                                // this first complete fingerprint as the
                                // baseline without emitting, so an unchanged
                                // topology is not reported as a change.
                                last_fingerprint = fingerprint.clone();
                                *TOPOLOGY_BASELINE.lock() = Some(fingerprint);
                                baseline_seeded = true;
                            } else if fingerprint_complete(&fingerprint, enumeration_complete)
                                && fingerprint != last_fingerprint
                            {
                                // Refresh stable ids *before* they are
                                // assigned into the payload: the snapshot
                                // above resolved them from the cached
                                // identities, and invalidating only after
                                // the snapshot (the old order) sent those
                                // stale ids. Recompute the fingerprint from
                                // the refreshed list so the baseline and
                                // the payload are the same generation.
                                let mut monitors = monitors;
                                let identities_fresh = refresh_monitor_ids(&mut monitors);
                                // Fresh enumeration result for the
                                // post-refresh completeness recheck
                                // (round-42): the pre-refresh
                                // `enumeration_complete` predates the
                                // identity refresh above, so gating on it
                                // alone treated a failed identity query
                                // (stale/empty fallback ids) as complete.
                                // Re-enumerate now (its ids resolve from
                                // the cache the refresh just populated)
                                // and require BOTH fresh legs: the new
                                // enumeration complete AND the identity
                                // query itself successful.
                                let (monitors, fingerprint, fresh_complete) =
                                    monitor_topology_snapshot();
                                // Recheck completeness/inequality on the
                                // recomputed fingerprint before storing or
                                // sending: the refresh/recompute above is a
                                // new generation (a monitor may have vanished
                                // or its DPI read may now fail), and it must
                                // never store/send a fingerprint that is
                                // incomplete or no longer differs from the
                                // baseline. A failed recheck simply leaves
                                // the baseline untouched for the next poll.
                                if fingerprint_complete(
                                    &fingerprint,
                                    fresh_complete && identities_fresh,
                                ) && fingerprint != last_fingerprint
                                {
                                    last_fingerprint = fingerprint.clone();
                                    *TOPOLOGY_BASELINE.lock() = Some(fingerprint);
                                    if !lifecycle_send(
                                        DesktopLifecycleEvent::DisplayTopologyChanged(monitors),
                                    ) {
                                        break; // receiver gone/slot cleared: exit watcher
                                    }
                                }
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    // Quit (or dead receiver / abandoned): clear the slot so a
                    // later spawn can install a fresh sender — but only our own
                    // sender: a newer watcher may already hold the slot.
                    clear_lifecycle_slot_if_ours(&token);
                    let _ = DestroyWindow(hwnd);
                }
                Err(err) => {
                    // The ready channel carries `io::Result<()>`; a
                    // `windows_core::Error` does not convert into it (that
                    // mismatch kept this file from compiling on Windows).
                    // Map it, preserving the source error text.
                    let _ = ready_tx.send(Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("CreateWindowExW failed for the lifecycle watcher: {err}"),
                    )));
                }
            }
        })?;
    match ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
        // The sender was installed by the watcher thread before it signalled ready.
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(err),
        Err(_) => {
            // Abandon the handshake: the thread checks this before installing the
            // sender/looping, so it exits instead of becoming a duplicate watcher
            // whose sender this call has already dropped/reported as failed.
            abandoned.store(true, std::sync::atomic::Ordering::Release);
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "lifecycle watcher did not start in time",
            ))
        }
    }
}

/// Names of the GPUs that have displays connected (DXGI adapters with outputs attached to
/// the desktop), the one with the most displays first; ties keep DXGI's order, which lists
/// the primary display's GPU first. Drawing on another GPU costs a copy across the PCIe bus
/// every frame. Only `DXGI_ERROR_NOT_FOUND` ends enumeration normally; a transient
/// enumeration error stops it and returns the names collected so far (logged), and a
/// per-adapter description failure skips only that adapter (round-49), and a
/// factory-creation failure returns no names (logged, round-52).
pub fn display_gpu_names() -> Vec<String> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    // SAFETY: plain DXGI enumeration; every interface is released when dropped.
    unsafe {
        let factory = match CreateDXGIFactory1::<IDXGIFactory1>() {
            Ok(factory) => factory,
            Err(err) => {
                // Factory creation failure (round-52): warn like the
                // enumeration/description failures below instead of
                // silently returning no GPU names — an empty result here
                // is indistinguishable from "no display GPUs" otherwise.
                tracing::warn!(
                    "DXGI factory creation failed ({err}, {:#010x}); \
                     returning no display GPU names",
                    err.code().0 as u32
                );
                return Vec::new();
            }
        };
        let mut found: Vec<(String, u32)> = Vec::new();
        let mut i = 0;
        // `DXGI_ERROR_NOT_FOUND` (0x887A0002) is the ONLY error that
        // ends adapter enumeration normally (index past the last
        // adapter). Any other error (device removed/unstable driver
        // mid-enumeration, …) also stops the loop — retrying the same
        // index could spin forever — but it must not silently truncate
        // the list: log it loudly and return the names already
        // collected (round-49). This API has no completeness flag to
        // report the truncation through, so the warn log is the signal;
        // a per-adapter `GetDesc1` failure below likewise only skips
        // that adapter instead of ending all enumeration.
        const DXGI_ERROR_NOT_FOUND: u32 = 0x887A_0002;
        loop {
            let adapter = match factory.EnumAdapters1(i) {
                Ok(adapter) => adapter,
                Err(err) => {
                    if err.code().0 as u32 != DXGI_ERROR_NOT_FOUND {
                        tracing::warn!(
                            "DXGI adapter enumeration stopped on transient error \
                             {:#010x}; returning {} GPU name(s) collected so far",
                            err.code().0 as u32,
                            found.len()
                        );
                    }
                    break;
                }
            };
            i += 1;
            // Count only outputs attached to the desktop: an adapter whose
            // connectors are all disconnected (or disabled) has no displays
            // and must not be named as a display GPU.
            let mut outputs = 0u32;
            let mut index = 0u32;
            // `DXGI_ERROR_NOT_FOUND` is the ONLY normal end of the outputs
            // loop too (index past the last output, round-50): any other
            // `EnumOutputs` error is transient (device removed/unstable
            // driver mid-enumeration) — stop this adapter's output count
            // there and warn loudly instead of silently treating the
            // partial count as complete, mirroring the adapter loop
            // above. Retrying the same index could spin forever.
            loop {
                let output = match adapter.EnumOutputs(index) {
                    Ok(output) => output,
                    Err(err) if err.code().0 as u32 == DXGI_ERROR_NOT_FOUND => break,
                    Err(err) => {
                        tracing::warn!(
                            "DXGI output enumeration for adapter {} stopped on transient \
                             error {:#010x} at output {}; using {} attached output(s) \
                             collected so far",
                            i - 1,
                            err.code().0 as u32,
                            index,
                            outputs
                        );
                        break;
                    }
                };
                index += 1;
                // A `GetDesc` failure is UNKNOWN attachment, not a known
                // detached output (round-50): warn and skip only that
                // output (not counted, enumeration continues) instead of
                // silently folding it into the detached count.
                match output.GetDesc() {
                    Ok(desc) if desc.AttachedToDesktop.as_bool() => {
                        outputs += 1;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!(
                            "DXGI output {} description read failed ({err}) for adapter {}; \
                             skipping that output (attachment unknown, not counted as detached)",
                            index - 1,
                            i - 1
                        );
                    }
                }
            }
            if outputs == 0 {
                continue;
            }
            // A `GetDesc1` failure skips only this adapter (round-49):
            // its outputs were counted, but without a description it
            // cannot be named, and dropping every later adapter too
            // would truncate the list for one bad read.
            let desc = match adapter.GetDesc1() {
                Ok(desc) => desc,
                Err(err) => {
                    tracing::warn!(
                        "DXGI adapter {} description read failed ({err}); \
                         skipping that adapter",
                        i - 1
                    );
                    continue;
                }
            };
            let len = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..len])
                .trim()
                .to_string();
            if !name.is_empty() {
                // Merge counts per name: two adapters reporting the same
                // description (e.g. identical GPUs) must rank by their
                // combined attached-display count, not the first one's.
                if let Some(entry) = found
                    .iter_mut()
                    .find(|(n, _)| n.eq_ignore_ascii_case(&name))
                {
                    entry.1 = entry.1.saturating_add(outputs);
                } else {
                    found.push((name, outputs));
                }
            }
        }
        // Stable: equal counts keep DXGI's order.
        found.sort_by(|a, b| b.1.cmp(&a.1));
        found.into_iter().map(|(name, _)| name).collect()
    }
}
