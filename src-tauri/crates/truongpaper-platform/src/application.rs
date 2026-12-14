//! Windows `Application` wallpaper host.
//!
//! `"type": "application"` Workshop items are native Windows executables. On macOS the UI flags
//! them `windowsOnly: true` and shows a "Windows Only" badge (see
//! [`application_wallpapers_supported`]); on Windows they are launched with window-bounds
//! arguments, their window is re-parented behind the desktop icons, and the whole process tree
//! is terminated when switching wallpapers or shutting down.

/// `true` when `"type": "application"` wallpapers can run on the current OS (Windows only).
pub const fn application_wallpapers_supported() -> bool {
    cfg!(target_os = "windows")
}

/// `true` when a Wallpaper Engine `project.json` `type` can be played on this OS.
/// Only `application` is OS-restricted; every other type is cross-platform.
pub fn is_wallpaper_type_supported_on_this_os(wallpaper_type: &str) -> bool {
    // Trim like `from_project_type` (the canonical classifier): an
    // untrimmed `" application "` must not slip past the OS restriction
    // on non-Windows hosts while the runtime kind resolves it as an
    // application.
    if wallpaper_type.trim().eq_ignore_ascii_case("application") {
        application_wallpapers_supported()
    } else {
        true
    }
}

/// Command-line arguments passed to Unity-style application wallpapers.
pub fn application_launch_args(width: i32, height: i32) -> Vec<String> {
    vec![
        "-popupwindow".into(),
        "-screen-fullscreen".into(),
        "0".into(),
        "-screen-width".into(),
        width.to_string(),
        "-screen-height".into(),
        height.to_string(),
    ]
}

/// One edge (`right`/`bottom`) of a monitor `RECT` built from an OS-reported
/// origin and size: `origin + size` saturating at the `i32` bounds instead of
/// the unchecked `i32` add, which panics in debug builds and wraps to a
/// bogus (possibly negative-size) rect in release builds when a foreign
/// monitor origin/size pair overflows. In-range values are unchanged.
pub(crate) fn monitor_rect_edge(origin: i32, size: i32) -> i32 {
    origin.saturating_add(size)
}

/// Area of a foreign window `RECT`, computed without `i32` subtraction: the
/// edges are widened to `i64` *before* subtracting (an extreme rect such as
/// `left == i32::MIN, right == i32::MAX` overflows `i32`, panicking in debug
/// inside the `EnumWindows` callback — an abort — and wrapping the area in
/// release), and the product is taken in `i128` (two maximal `i64` spans
/// overflow `i64` when multiplied). Ordering by this area is exact for every
/// representable rect.
pub(crate) fn window_rect_area(left: i32, right: i32, top: i32, bottom: i32) -> i128 {
    let width = i64::from(right) - i64::from(left);
    let height = i64::from(bottom) - i64::from(top);
    i128::from(width) * i128::from(height)
}

/// Minimum plausible size for a candidate application-wallpaper window:
/// a splash/helper/tool surface is routinely far below this (or 0-area,
/// or its rect query fails outright), while a real wallpaper window is
/// launched at monitor size. A candidate below this is never adopted.
pub(crate) const MIN_WINDOW_WIDTH: i64 = 100;
/// See [`MIN_WINDOW_WIDTH`].
pub(crate) const MIN_WINDOW_HEIGHT: i64 = 100;
/// See [`MIN_WINDOW_WIDTH`].
pub(crate) const MIN_WINDOW_AREA: i128 = MIN_WINDOW_WIDTH as i128 * MIN_WINDOW_HEIGHT as i128;

/// Whether a visible, unowned, job-owned top-level window's observed
/// geometry is plausible as the wallpaper window (round-34): the rect
/// query succeeded, it is not a tool window, it is not DWM-cloaked
/// (round-40: a cloaked window is not presented on this desktop, so
/// even the largest cloaked surface must never be adopted over the
/// real window), it meets the minimum
/// size above, and — per known target-screen dimension — it is not
/// absurdly larger than that screen (generous headroom: up to twice
/// the screen in each known dimension, so a startup window spanning more
/// than the target monitor still qualifies, while a garbage/extreme
/// foreign rect can no longer outrank the real window by area). A
/// failed rect query is implausible here; the Windows search ranks
/// such candidates last (see `find_window_candidate`) instead of
/// letting their default 0-area rect be selected.
pub(crate) fn window_candidate_plausible(
    rect_ok: bool,
    width: i64,
    height: i64,
    tool_window: bool,
    cloaked: bool,
    screen_width: i64,
    screen_height: i64,
) -> bool {
    if !rect_ok || tool_window || cloaked {
        return false;
    }
    if width < MIN_WINDOW_WIDTH || height < MIN_WINDOW_HEIGHT {
        return false;
    }
    let area = i128::from(width) * i128::from(height);
    if area < MIN_WINDOW_AREA {
        return false;
    }
    // Upper bound per known dimension independently (round-38): one
    // unknown (`0`) screen dimension must not waive the bound on the
    // dimension that IS known. The area bound needs both dimensions.
    if screen_width > 0 && width > screen_width.saturating_mul(2) {
        return false;
    }
    if screen_height > 0 && height > screen_height.saturating_mul(2) {
        return false;
    }
    if screen_width > 0 && screen_height > 0 {
        let screen_area = i128::from(screen_width) * i128::from(screen_height);
        if area > screen_area.saturating_mul(4) {
            return false;
        }
    }
    true
}

/// [`window_candidate_plausible`] for an already-stored window, with the
/// waivers a window *we already attached* earns (round-35):
///
/// * the tool-window bit is waived — `strip_window_chrome` sets
///   `WS_EX_TOOLWINDOW` on the window we attached, so it must not
///   disqualify our own window; and
/// * the upper-bound screen check is waived (by passing an unknown,
///   `0x0`, screen size) — a reattach that updates the target rect to a
///   smaller monitor must not make our still-attached window (sized for
///   the previous, larger rect) "implausible" and drop it: `EnumWindows`
///   cannot enumerate an attached `WS_CHILD`, so forgetting it would
///   lose the window permanently (black wallpaper). The window is kept
///   and the pending attach re-sizes/reparents it to the new rect.
///
/// The minimum-size, rect-query and (for windows we did not attach)
/// tool-window/upper-bound requirements are unchanged, so a
/// splash/helper adopted early is still not kept permanently. Cloaked
/// is never waived (round-40): we never cloak our own window, and a
/// cloaked window is not presented on this desktop — the stored
/// shortcut must not adopt it even when tracked; the tracked slot is
/// still preserved by `current_window` for a later uncloaked retry.
/// Owned is likewise never waived (round-48): the fresh search
/// requires an unowned window (`GW_OWNER` null — an owned dialog /
/// helper surface of the job's main window is not the wallpaper
/// window), and the stored shortcut must not keep such a window by
/// pid+visibility alone either, however it was first stored.
pub(crate) fn stored_window_candidate_plausible(
    rect_ok: bool,
    width: i64,
    height: i64,
    tool_window: bool,
    cloaked: bool,
    owned: bool,
    attached_by_us: bool,
    screen_width: i64,
    screen_height: i64,
) -> bool {
    if owned {
        return false;
    }
    let tool_window = tool_window && !attached_by_us;
    let (screen_width, screen_height) = if attached_by_us {
        (0, 0)
    } else {
        (screen_width, screen_height)
    };
    window_candidate_plausible(
        rect_ok,
        width,
        height,
        tool_window,
        cloaked,
        screen_width,
        screen_height,
    )
}

#[cfg(target_os = "windows")]
pub use imp::{ApplicationWallpaperProcess, MonitorRect, WINDOW_SEARCH_TIMEOUT};

#[cfg(target_os = "windows")]
mod imp {
    //! Process lifetime: every application wallpaper runs in its own Job Object with
    //! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. The process is created suspended, assigned to the
    //! job and only then resumed, so no child it spawns (e.g. `UnityCrashHandler64.exe`) can
    //! escape. Closing the job handle (stop, drop, or TruongPaper crashing) kills the tree.
    //!
    //! Window: a helper thread polls `EnumWindows` for the visible top-level window of any
    //! process in the job, strips its frame / taskbar styles and attaches it behind the desktop
    //! icons like the Web / Video wallpaper windows. All cross-process window calls run on
    //! helper threads: they send messages synchronously and a hung wallpaper must not stall
    //! the caller.
    //!
    //! Pause: `NtSuspendProcess` / `NtResumeProcess` (ntdll) on every process of the job.

    use super::{
        application_launch_args, monitor_rect_edge, stored_window_candidate_plausible,
        window_candidate_plausible, window_rect_area,
    };
    use parking_lot::Mutex;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::{Child, Command};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, Instant};
    use windows::core::{s, w, BOOL, PCSTR, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, NTSTATUS, RECT};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JobObjectBasicProcessIdList,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::Win32::System::Threading::{
        GetProcessId, GetProcessTimes, OpenProcess, WaitForSingleObject, CREATE_SUSPENDED,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SUSPEND_RESUME,
    };
    use windows::Win32::UI::WindowsAndMessaging::*;

    /// How long after launch the wallpaper's window is searched for.
    pub const WINDOW_SEARCH_TIMEOUT: Duration = Duration::from_secs(10);
    const WINDOW_POLL: Duration = Duration::from_millis(100);
    /// `stop()` never waits longer than this for the process to exit.
    const STOP_WAIT: Duration = Duration::from_secs(2);
    /// Process ids read from the job at most (Unity apps run 2-3 processes).
    const MAX_JOB_PIDS: usize = 256;

    /// A monitor rectangle in physical virtual-screen pixels.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MonitorRect {
        pub x: i32,
        pub y: i32,
        pub width: i32,
        pub height: i32,
    }

    impl MonitorRect {
        fn to_rect(self) -> RECT {
            RECT {
                left: self.x,
                top: self.y,
                right: monitor_rect_edge(self.x, self.width),
                bottom: monitor_rect_edge(self.y, self.height),
            }
        }
    }

    /// Owned Job Object handle.
    struct Job(HANDLE);
    // SAFETY: kernel handles are process-wide; the job APIs used here are thread-safe.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        fn new_kill_on_close() -> windows::core::Result<Self> {
            // SAFETY: plain Win32 calls; the handle is owned by `Job` from here on.
            unsafe {
                let job = Job(CreateJobObjectW(None, PCWSTR::null())?);
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )?;
                Ok(job)
            }
        }

        /// Ids of the processes currently in the job, or `Err` when the query
        /// failed or the job holds more than [`MAX_JOB_PIDS`] processes. An
        /// empty-on-failure list must never be treated as authoritative (it
        /// would make callers forget confirmed state for pids that are merely
        /// unreported); callers that retain/forget by membership use this.
        fn process_ids_result(&self) -> Result<Vec<u32>, String> {
            // Header (two u32) + the id array; `usize` keeps the array aligned.
            let mut buf = vec![0usize; MAX_JOB_PIDS + 2];
            let bytes = (buf.len() * std::mem::size_of::<usize>()) as u32;
            let list = buf.as_mut_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
            // SAFETY: `buf` is large enough for the header plus `MAX_JOB_PIDS` ids and is
            // suitably aligned; the kernel writes at most `bytes`.
            unsafe {
                QueryInformationJobObject(
                    Some(self.0),
                    JobObjectBasicProcessIdList,
                    list.cast(),
                    bytes,
                    None,
                )
                .map_err(|e| format!("QueryInformationJobObject failed: {e}"))?;
                let total = (*list).NumberOfProcessIdsInList as usize;
                if total > MAX_JOB_PIDS {
                    return Err(format!(
                        "job holds {total} processes, over the {MAX_JOB_PIDS} list cap"
                    ));
                }
                let ids = std::ptr::addr_of!((*list).ProcessIdList).cast::<usize>();
                Ok((0..total).map(|i| *ids.add(i) as u32).collect())
            }
        }

        /// Ids of the processes currently in the job (empty on query failure —
        /// for best-effort callers only; authoritative callers use
        /// [`Self::process_ids_result`]).
        fn process_ids(&self) -> Vec<u32> {
            self.process_ids_result().unwrap_or_default()
        }

        /// `(pid, creation time)` for every job process (creation time in
        /// 100ns units since 1601, 0 when unreadable). Pids are recycled, so
        /// suspend confirmation is keyed by this pair, not the pid alone.
        /// The creation time is read from a handle verified to be this pid
        /// and a job member, so a recycled pid belonging to an unrelated
        /// process (not in the job) yields 0 rather than a foreign identity.
        fn process_ids_with_creation(&self) -> Result<Vec<(u32, u64)>, String> {
            let ids = self.process_ids_result()?;
            Ok(ids
                .into_iter()
                .map(|pid| {
                    // SAFETY: the opened handle is closed before returning.
                    let created = unsafe {
                        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                            Ok(h) => {
                                let mut in_job = BOOL::default();
                                let verified = GetProcessId(h) == pid
                                    && IsProcessInJob(h, Some(self.0), &mut in_job).is_ok()
                                    && in_job.as_bool();
                                let created = if verified {
                                    process_creation_100ns(h).unwrap_or(0)
                                } else {
                                    0
                                };
                                let _ = CloseHandle(h);
                                created
                            }
                            Err(_) => 0,
                        }
                    };
                    (pid, created)
                })
                .collect())
        }

        fn terminate(&self) -> bool {
            // SAFETY: valid job handle.
            unsafe { TerminateJobObject(self.0, 1).is_ok() }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is owned; closing it kills what is left in the job.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    type NtProcessFn = unsafe extern "system" fn(HANDLE) -> NTSTATUS;

    fn ntdll_fn(name: PCSTR) -> Option<NtProcessFn> {
        // SAFETY: ntdll is always loaded; both exports have the `NTSTATUS (HANDLE)` signature.
        unsafe {
            let module = GetModuleHandleW(w!("ntdll.dll")).ok()?;
            let f = GetProcAddress(module, name)?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                NtProcessFn,
            >(f))
        }
    }

    fn nt_suspend_process() -> Option<NtProcessFn> {
        static F: OnceLock<Option<NtProcessFn>> = OnceLock::new();
        *F.get_or_init(|| ntdll_fn(s!("NtSuspendProcess")))
    }

    fn nt_resume_process() -> Option<NtProcessFn> {
        static F: OnceLock<Option<NtProcessFn>> = OnceLock::new();
        *F.get_or_init(|| ntdll_fn(s!("NtResumeProcess")))
    }

    /// Suspends / resumes every thread of `process` (a handle with `PROCESS_SUSPEND_RESUME`).
    fn suspend_handle(process: HANDLE, suspend: bool) -> bool {
        let f = if suspend {
            nt_suspend_process()
        } else {
            nt_resume_process()
        };
        // SAFETY: `process` is a valid process handle.
        f.is_some_and(|f| unsafe { f(process) }.is_ok())
    }

    /// Creation time of the process behind `process` (100ns since 1601).
    fn process_creation_100ns(process: HANDLE) -> Option<u64> {
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: all out-pointers valid for the call; `process` is a live handle.
        let ok =
            unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) };
        ok.ok()?;
        Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }

    /// Whether `confirmed` (keyed by `(pid, creation time)`) covers `pid`.
    /// Exact identity match only: an unknown (0) creation time on either
    /// side never matches — fail-closed, so a pid whose creation could not
    /// be read is re-verified (and, for suspend, re-suspended only through
    /// [`suspend_pid`]'s handle validation) rather than trusted on the pid
    /// alone, which a recycled pid could inherit.
    fn confirmed_contains(
        confirmed: &std::collections::HashSet<(u32, u64)>,
        pid: u32,
        created: u64,
    ) -> bool {
        created != 0 && confirmed.contains(&(pid, created))
    }

    /// Removes exactly the `(pid, created)` entry. No wildcard: removing
    /// by an unknown/other identity must never drop a different process's
    /// confirmed entry (callers pass the creation captured from the
    /// verified handle they just resumed).
    fn confirmed_remove(
        confirmed: &mut std::collections::HashSet<(u32, u64)>,
        pid: u32,
        created: u64,
    ) {
        confirmed.remove(&(pid, created));
    }

    /// Suspends/resumes `pid`, returning the creation time read from the
    /// *verified* opened handle on success, `None` on any failure (the
    /// process is then not touched at all). The handle's creation time must
    /// establish the caller's snapshot identity: when the caller knows the
    /// snapshot creation (`expected_created != 0`) the handle must report
    /// exactly it, and when the caller does not, the handle must at least
    /// yield a known creation time to key confirmation by. A mismatch (or
    /// an unreadable handle creation time) fails before any suspend/resume
    /// call — fail-closed as not-suspended / not-resumed, never acting on a
    /// pid recycled between the snapshot and the open.
    fn suspend_pid(job: &Job, pid: u32, suspend: bool, expected_created: u64) -> Option<u64> {
        // Identity check immediately before opening by pid: the pid must still
        // be a member of this job. Without it, a pid that exited and was
        // recycled by an unrelated process between snapshot and open would be
        // suspended/resumed by mistake (and then marked confirmed here).
        match job.process_ids_result() {
            Ok(ids) if ids.contains(&pid) => {}
            _ => return None,
        }
        // SAFETY: the opened handle is closed before returning.
        // `PROCESS_QUERY_LIMITED_INFORMATION` is required in addition to
        // `PROCESS_SUSPEND_RESUME`: `GetProcessId` and `IsProcessInJob` below
        // both need query access, and with suspend/resume alone they fail
        // (access denied), so verification would reject every pid.
        unsafe {
            let Ok(process) = OpenProcess(
                PROCESS_SUSPEND_RESUME | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                pid,
            ) else {
                return None;
            };
            // Verify-then-open still races: the member process can exit and
            // its pid be recycled between the membership query above and this
            // open, leaving us holding an unrelated process's handle. Verify
            // the *opened handle* before touching it: it must report the same
            // pid and still be a member of this job (`IsProcessInJob` is
            // handle-based, so a recycled pid that was never in the job fails
            // here). Only a verified handle is suspended/resumed — and only
            // then does the caller mark the pid confirmed (keyed by the
            // creation time read from this same verified handle).
            let mut in_job = BOOL::default();
            let verified = GetProcessId(process) == pid
                && IsProcessInJob(process, Some(job.0), &mut in_job).is_ok()
                && in_job.as_bool();
            let created = if verified {
                process_creation_100ns(process).unwrap_or(0)
            } else {
                0
            };
            // Identity validation against the caller's snapshot (see the
            // doc comment): a known snapshot creation must match the
            // handle's exactly, and an unknown one still requires a known
            // handle creation. Either way the creation is proven before
            // the process is touched.
            let identity_ok =
                verified && created != 0 && (expected_created == 0 || created == expected_created);
            let ok = identity_ok && suspend_handle(process, suspend);
            let _ = CloseHandle(process);
            ok.then_some(created)
        }
    }

    /// One window found by [`find_window_candidate`]: `plausible`
    /// candidates meet [`window_candidate_plausible`]; the only
    /// implausible candidate ever returned is the failed-rect fallback,
    /// which ranks last (below every plausible candidate) and which
    /// callers must not treat as a window to adopt yet — the spawn
    /// search keeps polling past it for a plausible window instead of
    /// attaching the first surface it sees (a splash adopted on the
    /// first attach would otherwise be resized/stripped into looking
    /// like the wallpaper window and kept permanently).
    struct WindowCandidate {
        hwnd: HWND,
        plausible: bool,
    }

    /// The largest plausible visible, unowned top-level window of any
    /// process in `pids` (screen size = the target monitor, for the
    /// sanity bound), or — only when no plausible candidate exists —
    /// the first visible window whose rect query failed, flagged
    /// `plausible: false`. Tool windows (`WS_EX_TOOLWINDOW`) and
    /// too-small / absurdly-large windows are excluded outright:
    /// they are splash/helper surfaces, not the wallpaper window.
    /// Visibility (`IsWindowVisible`, i.e. `WS_VISIBLE` unobscured by
    /// a hidden owner) and unowned (`GW_OWNER` null) are required of
    /// every candidate, plausible or fallback.
    fn find_window_candidate(
        pids: &[u32],
        screen_width: i64,
        screen_height: i64,
    ) -> Option<WindowCandidate> {
        struct Ctx<'a> {
            pids: &'a [u32],
            screen_width: i64,
            screen_height: i64,
            // `i128`: see `window_rect_area` — an extreme foreign rect's area
            // exceeds `i64` when its two maximal spans are multiplied.
            best: Option<(HWND, i128)>,
            // Failed-rect fallback, ranked last: first such window in
            // enumeration (z-)order, returned only with no plausible
            // candidate at all.
            fallback: Option<HWND>,
        }
        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam.0 as *mut Ctx);
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if !ctx.pids.contains(&pid) || !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            if GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.0.is_null()) {
                return BOOL(1);
            }
            let mut class = [0u16; 64];
            // Clamp both ends: a negative return is an error (not a huge
            // length), and a return above the buffer must never slice past it.
            let len = (GetClassNameW(hwnd, &mut class).max(0) as usize).min(class.len());
            if String::from_utf16_lossy(&class[..len]) == "ConsoleWindowClass" {
                return BOOL(1);
            }
            // Tool windows are auxiliary surfaces (splashes, tooltips,
            // helpers), never the wallpaper's main window: exclude them
            // outright rather than ranking them by area. (An already
            // attached window is a desktop child, not enumerated here,
            // and our own strip sets this bit only after adoption — see
            // `stored_window_plausible` for that path.)
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let tool_window = ex_style & WS_EX_TOOLWINDOW.0 != 0;
            if tool_window {
                return BOOL(1);
            }
            // DWM-cloaked windows are not presented on this desktop
            // (round-40): never adopt one as the largest plausible
            // candidate, and never rank one as the failed-rect fallback.
            let cloaked = window_is_cloaked(hwnd);
            let mut r = RECT::default();
            let rect_ok = GetWindowRect(hwnd, &mut r).is_ok();
            if !rect_ok {
                // Rank last: remember as fallback only, never let the
                // defaulted 0-area rect compete with (or, as the sole
                // candidate, end the spawn search like) a real rect.
                if ctx.fallback.is_none() && !cloaked {
                    ctx.fallback = Some(hwnd);
                }
                return BOOL(1);
            }
            let width = i64::from(r.right) - i64::from(r.left);
            let height = i64::from(r.bottom) - i64::from(r.top);
            if !window_candidate_plausible(
                true,
                width,
                height,
                tool_window,
                cloaked,
                ctx.screen_width,
                ctx.screen_height,
            ) {
                // Too small (below the minimum area) or absurdly large
                // for the target screen: not a plausible wallpaper
                // window, whatever its raw area would have ranked.
                return BOOL(1);
            }
            let area = window_rect_area(r.left, r.right, r.top, r.bottom);
            if ctx.best.is_none_or(|(_, a)| area > a) {
                ctx.best = Some((hwnd, area));
            }
            BOOL(1)
        }
        let mut ctx = Ctx {
            pids,
            screen_width,
            screen_height,
            best: None,
            fallback: None,
        };
        // SAFETY: `ctx` outlives the synchronous enumeration.
        unsafe {
            let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut Ctx as isize));
        }
        if let Some((hwnd, _)) = ctx.best {
            return Some(WindowCandidate {
                hwnd,
                plausible: true,
            });
        }
        ctx.fallback.map(|hwnd| WindowCandidate {
            hwnd,
            plausible: false,
        })
    }

    /// The largest *plausible* candidate from [`find_window_candidate`]
    /// (the failed-rect fallback is never adopted through here).
    fn find_window_of(pids: &[u32], screen_width: i64, screen_height: i64) -> Option<HWND> {
        find_window_candidate(pids, screen_width, screen_height)
            .and_then(|c| c.plausible.then_some(c.hwnd))
    }

    /// Whether `hwnd` is DWM-cloaked (`DWMWA_CLOAKED != 0`, round-40):
    /// not presented on this desktop (another virtual desktop /
    /// suspended), so it must never be adopted as the wallpaper
    /// window. A failed attribute query reads as not cloaked (the
    /// remaining candidate checks still apply).
    ///
    /// # Safety
    /// `hwnd` must be a window handle value; read-only query only.
    unsafe fn window_is_cloaked(hwnd: HWND) -> bool {
        use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
        let mut cloaked: u32 = 0;
        // SAFETY: `cloaked` outlives the call and is sized to the attribute.
        unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut _,
                std::mem::size_of::<u32>() as u32,
            )
        }
        .is_ok()
            && cloaked != 0
    }

    /// Whether `hwnd` already looks like a window *we* attached:
    /// a `WS_CHILD` of the desktop parent (`Progman`/`WorkerW`).
    ///
    /// # Safety
    /// `hwnd` must be a window handle (it may belong to another process);
    /// read-only queries only.
    unsafe fn window_looks_attached_by_us(hwnd: HWND) -> bool {
        if GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_CHILD.0 == 0 {
            return false;
        }
        match GetParent(hwnd) {
            Ok(parent) if !parent.0.is_null() => {
                crate::win_desktop::window_class_is(parent, "Progman")
                    || crate::win_desktop::window_class_is(parent, "WorkerW")
            }
            _ => false,
        }
    }

    /// Whether a stored window still passes candidate plausibility
    /// (round-34): the visible stored-window shortcut in
    /// `current_window` must not keep accepting any visible job window
    /// by pid+visibility alone, or a splash/helper adopted early would
    /// be kept permanently. Waivers only for a window verified attached
    /// by us (tracked HWND + still a `WS_CHILD` under Progman/WorkerW —
    /// see [`stored_window_candidate_plausible`]): `strip_window_chrome`
    /// sets `WS_EX_TOOLWINDOW` on the window *we* attached, so the tool
    /// bit alone does not disqualify it, and the upper-bound screen
    /// check is waived so a reattach to a smaller target rect cannot
    /// make our own still-attached window implausible (a fresh
    /// `EnumWindows` search cannot find an attached child, so dropping
    /// it would forget it permanently). Fresh candidates get no waiver
    /// (see `find_window_candidate`), which is what stops a splash
    /// from being adopted in the first place.
    ///
    /// # Safety
    /// `hwnd` must be a window handle; read-only queries only. Callers
    /// re-check existence, job ownership and visibility themselves.
    unsafe fn stored_window_plausible(
        hwnd: HWND,
        attached_by_us: bool,
        screen_width: i64,
        screen_height: i64,
    ) -> bool {
        let mut class = [0u16; 64];
        let len = (GetClassNameW(hwnd, &mut class).max(0) as usize).min(class.len());
        if String::from_utf16_lossy(&class[..len]) == "ConsoleWindowClass" {
            return false;
        }
        // `attached_by_us` is caller-verified (round-38/39): the tracked
        // attached HWND for this spawn AND still a `WS_CHILD` under a
        // Progman/WorkerW parent (see `Shared::stored_is_attached_by_us`),
        // or — callers passing the tracked waiver in the round-39
        // hidden+stripped rollback state — the tracked HWND rechecked
        // directly by stored-HWND existence/ownership. Merely looking
        // attached is not enough for the waivers — a window we never
        // attached gets none.
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let tool_window = ex_style & WS_EX_TOOLWINDOW.0 != 0;
        // Stored-shortcut recheck (round-40): a cloaked stored window
        // is not presented here and must not pass the shortcut (or
        // the attach eligibility recheck) even when tracked — at
        // most it is preserved untouched for a later retry.
        let cloaked = window_is_cloaked(hwnd);
        // Owned check (round-48), mirroring `find_window_candidate`:
        // the fresh search requires `GW_OWNER` null for every
        // candidate, so an owned stored window (a dialog/helper of
        // the job's main window — e.g. one that became owned after
        // it was first stored) must fail the stored shortcut here
        // too instead of being kept by pid+visibility alone. A
        // failed `GetWindow` reads as not owned, exactly as in the
        // enumeration path; the other checks still apply.
        let owned = GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.0.is_null());
        let mut r = RECT::default();
        let rect_ok = GetWindowRect(hwnd, &mut r).is_ok();
        let width = i64::from(r.right) - i64::from(r.left);
        let height = i64::from(r.bottom) - i64::from(r.top);
        stored_window_candidate_plausible(
            rect_ok,
            width,
            height,
            tool_window,
            cloaked,
            owned,
            attached_by_us,
            screen_width,
            screen_height,
        )
    }

    /// Strips the frame and taskbar presence of a foreign top-level window.
    ///
    /// # Safety
    /// `hwnd` must be a window handle (it may belong to another process).
    unsafe fn strip_window_chrome(hwnd: HWND) {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let strip =
            WS_CAPTION.0 | WS_THICKFRAME.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0;
        SetWindowLongPtrW(hwnd, GWL_STYLE, (style & !strip) as isize);
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let ex = (ex & !WS_EX_APPWINDOW.0) | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex as isize);
    }

    /// On the raised (24H2) desktop the parent is Progman and the window must
    /// also be `WS_EX_LAYERED` (alpha 255): parent/order alone would accept an
    /// unlayered window Explorer renders incorrectly there. Under any other
    /// parent (classic WorkerW) layered is not required.
    ///
    /// # Safety
    /// `hwnd` must be a window handle value; read-only queries only.
    unsafe fn layered_ok(hwnd: HWND) -> bool {
        match GetParent(hwnd) {
            Ok(parent)
                if !parent.0.is_null()
                    && crate::win_desktop::window_class_is(parent, "Progman") =>
            {
                GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0 != 0
            }
            _ => true,
        }
    }

    /// State shared with the window attach helper threads.
    struct Shared {
        job: Job,
        child_pid: u32,
        hwnd: Mutex<Option<isize>>,
        /// The HWND value this spawn actually attached successfully
        /// (round-38): the plausibility waivers and the implausible/
        /// hidden stored-window fallback in `current_window` apply only
        /// to this window AND only while it still looks attached
        /// (`WS_CHILD` under Progman/WorkerW) — a stored window we never
        /// attached (a splash/helper/hidden predecessor) earns neither,
        /// however desktop-like it looks.
        attached_hwnd: Mutex<Option<isize>>,
        rect: Mutex<MonitorRect>,
        stopped: AtomicBool,
        suspended: AtomicBool,
        /// Latest suspended state requested via `set_suspended`. Distinct from
        /// `suspended` (the confirmed/applied state): when the attach-lock
        /// timeout defers a request, the desired state is recorded here and
        /// applied on the next sync / attach completion instead of being lost
        /// (the host only re-syncs on its own state changes, so a dropped
        /// request would otherwise never be retried).
        requested_suspended: AtomicBool,
        /// Processes confirmed suspended, keyed by `(pid, creation time)` —
        /// not the pid alone, so a recycled pid never inherits a dead
        /// process's confirmed mark (NtSuspendProcess counts stackings: an
        /// entry already here is never suspended again, and a failed pid is
        /// retried on the next sync). Entries are only ever inserted with a
        /// known (nonzero) creation time read from the verified handle (see
        /// `suspend_pid` / `confirmed_contains`).
        suspended_pids: Mutex<std::collections::HashSet<(u32, u64)>>,
        /// A re-attach was requested while suspended (or Explorer was not ready); done on resume.
        reattach_pending: AtomicBool,
        /// Serializes attach passes.
        attach_lock: Mutex<()>,
    }

    impl Shared {
        fn pids(&self) -> Vec<u32> {
            // The job is the source of truth: its current members only. (The root
            // pid used to be reinserted unconditionally, which kept "owning" /
            // suspending a dead — possibly recycled — pid after the job exited.)
            self.job.process_ids()
        }

        /// Job pids with failure propagated (see
        /// [`Job::process_ids_result`]): `Err` on a failed query or when
        /// the job holds more processes than the list cap (overflow). An
        /// `Err` is *unknown* membership — never an authoritative empty
        /// list — so HWND ownership callers must not treat it as "no
        /// processes", which would clear a stored HWND that may still
        /// belong to the job.
        fn pids_result(&self) -> Result<Vec<u32>, String> {
            self.job.process_ids_result()
        }

        /// Job membership with creation times and failure propagated (see
        /// [`Job::process_ids_with_creation`]); authoritative callers
        /// (suspend sync) must use this so a failed query cannot forget
        /// confirmed pids, and so confirmation can key by (pid, creation).
        fn entries_result(&self) -> Result<Vec<(u32, u64)>, String> {
            self.job.process_ids_with_creation()
        }

        /// Target monitor size for window-candidate plausibility
        /// (see `window_candidate_plausible`): the rect the wallpaper
        /// window is launched/attached at.
        fn target_screen_size(&self) -> (i64, i64) {
            let rect = *self.rect.lock();
            (i64::from(rect.width), i64::from(rect.height))
        }

        /// Whether the confirmed set already matches the desired state for
        /// the *current* job snapshot: every current process confirmed
        /// suspended (for suspend), or none of them confirmed (for resume).
        /// A failed membership query is never complete. This — not the
        /// mirrored `suspended` flag, which is also true after a partial
        /// suspend — is the deferred-apply completion test.
        fn suspended_state_complete(&self, requested: bool) -> bool {
            match self.entries_result() {
                Ok(entries) => {
                    let confirmed = self.suspended_pids.lock();
                    entries.iter().all(|&(pid, created)| {
                        confirmed_contains(&confirmed, pid, created) == requested
                            // A resume is not complete while a known
                            // confirmed entry for this pid is still held
                            // back only by an unreadable snapshot creation
                            // time (its process is still suspended).
                            && (requested
                                || !(created == 0
                                    && confirmed
                                        .iter()
                                        .any(|&(p, c)| p == pid && c != 0)))
                    })
                }
                Err(_) => false,
            }
        }

        /// A deferred suspend/resume is outstanding: the requested state
        /// differs from the applied flag, or the confirmed set does not yet
        /// match the requested state for the current snapshot.
        fn deferred_suspend_pending(&self) -> bool {
            let requested = self.requested_suspended.load(Ordering::Acquire);
            requested != self.suspended.load(Ordering::Acquire)
                || !self.suspended_state_complete(requested)
        }

        /// Applies `suspend` to every job process. The caller must hold
        /// `attach_lock` (so no attach pass is touching the windows while this
        /// suspends/resumes their owner). Returns
        /// `(failed pid count, last snapshot, membership-stable)`. On a failed
        /// membership query the pass aborts without touching the confirmed set
        /// (no retain-forget), and the `suspended` flag is left mirroring the
        /// confirmed set so the next sync retries.
        fn apply_suspended_locked(&self, suspend: bool) -> (usize, Vec<u32>, bool) {
            let mut pids: Vec<u32> = Vec::new();
            // `(pid, creation)` snapshot of the last pass, for the stability
            // check: comparing pids alone would call a recycled pid (same
            // pid, new process) stable.
            let mut entries_snapshot: Vec<(u32, u64)> = Vec::new();
            let mut failed = 0usize;
            let mut stable = false;
            {
                let mut confirmed = self.suspended_pids.lock();
                // Re-snapshot until the job membership is stable (bounded): a child
                // spawned while earlier pids were being suspended would otherwise
                // escape unsuspended. Once its parents are suspended it can spawn
                // no more, so a few passes converge.
                for _pass in 0..8 {
                    let entries = match self.entries_result() {
                        Ok(entries) => entries,
                        Err(err) => {
                            tracing::warn!(
                                "application wallpaper: job membership query failed ({err}); \
                                 skipping suspend sync without forgetting confirmed pids"
                            );
                            failed += 1;
                            break;
                        }
                    };
                    pids = entries.iter().map(|&(pid, _)| pid).collect();
                    entries_snapshot = entries.clone();
                    // Forget processes that left the job (or exited): keyed by
                    // (pid, creation time), so a recycled pid never inherits a
                    // confirmed-suspended mark (or skips a needed resume).
                    // Only entries with a known creation are kept, and only
                    // while the snapshot still identifies the same process
                    // (an unreadable snapshot creation keeps a known entry
                    // for this pass — acting on it still requires an exact
                    // known match, and a later readable snapshot with a
                    // different creation drops it).
                    confirmed.retain(|&(pid, created)| {
                        created != 0
                            && entries
                                .iter()
                                .any(|&(ep, ec)| ep == pid && (ec == 0 || ec == created))
                    });
                    failed = 0;
                    if suspend {
                        for &(pid, created) in &entries {
                            if confirmed_contains(&confirmed, pid, created) {
                                continue;
                            }
                            if created == 0 && confirmed.iter().any(|&(p, c)| p == pid && c != 0) {
                                // Snapshot creation unreadable but this pid
                                // is already confirmed under a known
                                // creation: suspending again would stack
                                // (NtSuspendProcess counts), so leave it to
                                // a later sync with a readable snapshot.
                                continue;
                            }
                            match suspend_pid(&self.job, pid, true, created) {
                                Some(captured) => {
                                    confirmed.insert((pid, captured));
                                }
                                None => failed += 1,
                            }
                        }
                    } else {
                        for &(pid, created) in &entries {
                            if !confirmed_contains(&confirmed, pid, created) {
                                if created == 0
                                    && confirmed.iter().any(|&(p, c)| p == pid && c != 0)
                                {
                                    // Still confirmed suspended under a
                                    // known creation, but the snapshot
                                    // cannot verify this pid right now:
                                    // report failure so the flag keeps
                                    // mirroring reality and a later sync
                                    // (with a readable creation) resumes it.
                                    failed += 1;
                                }
                                continue;
                            }
                            match suspend_pid(&self.job, pid, false, created) {
                                Some(captured) => {
                                    confirmed_remove(&mut confirmed, pid, captured);
                                }
                                None => failed += 1,
                            }
                        }
                    }
                    match self.entries_result() {
                        Ok(now) => {
                            // Compare `(pid, creation)` pairs (order-free):
                            // a pid-only comparison would call a recycled
                            // pid stable even though it is a new process
                            // that this pass never suspended/resumed.
                            let mut now_pairs = now;
                            now_pairs.sort_unstable();
                            let mut then_pairs = entries_snapshot.clone();
                            then_pairs.sort_unstable();
                            if now_pairs == then_pairs {
                                stable = true;
                                break;
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                "application wallpaper: job membership query failed ({err}); \
                                 treating suspend sync as unstable"
                            );
                            failed += 1;
                            break;
                        }
                    }
                }
                if suspend && !stable && failed == 0 {
                    // Membership never settled: a newborn may have escaped this
                    // call; report failure so the flag is not marked clean and the
                    // next sync re-checks (and suspends it).
                    failed = 1;
                }
                if failed == 0 && (stable || !suspend) {
                    self.suspended.store(suspend, Ordering::Release);
                } else {
                    // Partial state: the flag must reflect reality — while any pid
                    // remains confirmed-suspended the wallpaper *is* suspended
                    // (attach passes defer instead of blocking on it), and the
                    // confirmed set lets the next sync retry exactly the rest.
                    self.suspended
                        .store(!confirmed.is_empty(), Ordering::Release);
                }
            }
            (failed, pids, stable)
        }

        /// Applies a deferred `requested_suspended` change (recorded by
        /// `set_suspended` when it could not take the attach lock). The caller
        /// must hold `attach_lock`. Re-reads the request after each apply
        /// until it is *complete* for the current snapshot (see
        /// `suspended_state_complete`) — a request can flip again *while* an
        /// apply is running (the requester only stores the atomic, then times
        /// out on the lock this pass holds), and the mirrored `suspended`
        /// flag alone is not completion: it is also true after a partial or
        /// membership-unstable suspend, which the old equality check treated
        /// as done and dropped the remaining pids. Bounded so a request
        /// flip-flopping under us cannot spin here forever; `requested_suspended`
        /// is only ever overwritten by a newer request (never cleared here),
        /// so anything still outstanding is retried by the next sync.
        /// Returns whether the (last-read) requested state is complete.
        fn apply_deferred_suspended_locked(&self) -> bool {
            for _ in 0..4 {
                let requested = self.requested_suspended.load(Ordering::Acquire);
                if self.suspended_state_complete(requested) {
                    // Flag mirrors confirmed reality once complete.
                    self.suspended.store(requested, Ordering::Release);
                    return true;
                }
                let _ = self.apply_suspended_locked(requested);
            }
            self.suspended_state_complete(self.requested_suspended.load(Ordering::Acquire))
        }

        /// Whether a deferred apply just completed a resume with a
        /// reattach still pending (round-50): `was_deferred_pending` is
        /// [`Self::deferred_suspend_pending`] captured immediately
        /// BEFORE `apply_deferred_suspended_locked` ran — the transition
        /// guard the `attach` early-return sites need (they discharge by
        /// re-running `attach` itself, whose own deferred apply would
        /// otherwise read the already-complete resumed state as a fresh
        /// completion and re-discharge forever). The remaining terms
        /// mirror the fixed completion hooks (`consume_deferred_*` /
        /// `keep_in_place` suspended leg / `set_suspended`): the latest
        /// request is a resume, that resume is complete for the current
        /// snapshot, and a reattach is pending.
        fn pending_attach_after_deferred_resume(&self, was_deferred_pending: bool) -> bool {
            was_deferred_pending
                && !self.requested_suspended.load(Ordering::Acquire)
                && self.suspended_state_complete(false)
                && self.reattach_pending.load(Ordering::Acquire)
        }

        /// Owning pid of `hwnd`, or `None` when the owner-pid read
        /// itself failed (round-41): `GetWindowThreadProcessId`
        /// returns a 0 thread id on failure — and a real window's
        /// owner is never pid 0 — so a 0 result is UNKNOWN ownership,
        /// not a proven-foreign pid. The old `u32` shape conflated
        /// the two, letting a transient read failure clear the
        // tracked/stored HWND (see `window_ownership` callers).
        fn window_owner_pid(hwnd: HWND) -> Option<u32> {
            let mut pid = 0u32;
            // SAFETY: `pid` outlives the call; the API accepts any handle value.
            let thread_id = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            if thread_id == 0 || pid == 0 {
                None
            } else {
                Some(pid)
            }
        }

        /// Ownership of `hwnd`: `Some(true)` when it exists and is owned
        /// by a process still in the job, `Some(false)` when it is provably
        /// not ours (gone, or a successfully read owner pid is not in a
        /// successfully queried job list), and `None` when ownership is
        /// *unknown* because the job pid query failed/overflowed OR the
        /// owner-pid read itself failed (round-41). `None` must never be
        /// treated as proven-not-ours: the fail-empty pid list — or a
        /// failed pid read — says nothing about the window, so callers
        /// keep the stored/tracked HWND and skip this pass instead of
        /// clearing it and losing a tool-bit window `EnumWindows`
        /// cannot re-find.
        fn window_ownership(&self, hwnd: HWND) -> Option<bool> {
            // SAFETY: `IsWindow` accepts any value.
            if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                return Some(false);
            }
            match self.pids_result() {
                Ok(pids) => match Self::window_owner_pid(hwnd) {
                    Some(pid) => Some(pids.contains(&pid)),
                    None => None,
                },
                Err(_) => None,
            }
        }

        /// `true` when `hwnd` exists and is owned by a process still in the job.
        /// Stored HWNDs must pass this before being stripped/attached: after a
        // setup gap a recycled HWND value could point at another process's window.
        /// Unknown ownership (failed/overflowing pid query) is not ours
        /// for acting purposes — fail-closed — but it is also not proven
        /// foreign: see [`Self::window_ownership`].
        fn window_is_ours(&self, hwnd: HWND) -> bool {
            self.window_ownership(hwnd) == Some(true)
        }

        /// `true` when `hwnd` is the HWND this spawn successfully attached
        /// (round-38 tracking flag, no window queries).
        fn is_tracked_attached(&self, hwnd: HWND) -> bool {
            *self.attached_hwnd.lock() == Some(hwnd.0 as isize)
        }

        /// `true` when `hwnd` is verified attached by us: it is the
        /// tracked attached HWND *and* still looks attached (a
        /// `WS_CHILD` under Progman/WorkerW). Both halves are required
        /// for the plausibility waivers and for returning a stored
        /// window as a fallback when no plausibility pass succeeds —
        /// a never-attached stored window earns neither, however
        /// desktop-like it currently looks.
        ///
        /// # Safety
        /// `hwnd` must be a window handle; read-only queries only.
        unsafe fn stored_is_attached_by_us(&self, hwnd: HWND) -> bool {
            self.is_tracked_attached(hwnd) && window_looks_attached_by_us(hwnd)
        }

        /// Record a successful attach of `hwnd` (round-38).
        fn mark_attached(&self, hwnd: HWND) {
            *self.attached_hwnd.lock() = Some(hwnd.0 as isize);
        }

        /// Forget the tracked attached HWND when it is `hwnd`. Callers
        /// use this only for proven-foreign/gone windows (round-40:
        /// `window_ownership == Some(false)`); a failed attach that
        /// merely no longer *looks* attached never clears it.
        fn clear_attached_if(&self, hwnd: HWND) {
            let mut slot = self.attached_hwnd.lock();
            if *slot == Some(hwnd.0 as isize) {
                *slot = None;
            }
        }

        /// Forget the tracked attached HWND unless it is `keep` (the
        /// newly stored window): adopting a fresh candidate or clearing
        /// the stored slot must not leave a stale tracked value that a
        /// later window recycling the same HWND value could inherit.
        fn clear_attached_unless(&self, keep: Option<HWND>) {
            let mut slot = self.attached_hwnd.lock();
            if slot.is_some_and(|v| keep.is_none_or(|h| h.0 as isize != v)) {
                *slot = None;
            }
        }

        /// The stored window if it still exists, still belongs to the job,
        /// is visible, *and* is still a plausible candidate (see
        /// `stored_window_plausible` — pid+visibility alone would keep a
        /// splash/helper adopted early forever; an implausible stored
        /// window falls through to a fresh search for a better
        /// candidate, exactly as a hidden one does — but, like the
        /// hidden branch, a stored HWND *verified attached by us*
        /// (round-38: tracked HWND + still a desktop `WS_CHILD`) is
        /// *never* cleared when that search finds nothing: it may be
        /// our own attached `WS_CHILD`, which `EnumWindows` cannot
        /// enumerate, so clearing it would forget a live attached window
        /// permanently. A never-attached implausible/hidden stored
        /// window is NOT adopted as a fallback: only a plausible fresh
        /// candidate may be stripped/attached, so the search simply
        /// keeps looking), else a fresh
        /// search (which filters by job pid and candidate plausibility
        /// the same way). A failed/
        /// overflowing pid query is unknown: keep the stored HWND untouched
        /// and skip the re-find entirely for this pass (returning `None`
        /// here, retrying next pass) rather than searching with a
        /// fail-empty list and overwriting the stored HWND with `None`.
        /// The second return value distinguishes that pid-query-failure
        /// `None` from a genuine no-window-found `None`; `attach` marks
        /// a reattach pending for either (`attach` failure on a
        /// forgotten window must retry like its ownership-unknown
        /// (`None`) branches — see there).
        fn current_window(&self) -> (Option<HWND>, bool) {
            let pids = match self.pids_result() {
                Ok(pids) => pids,
                Err(err) => {
                    tracing::warn!(
                        "application wallpaper: job pid query failed ({err}); \
                         keeping the stored window and skipping the re-find this pass"
                    );
                    return (None, true);
                }
            };
            let (screen_width, screen_height) = self.target_screen_size();
            let stored = *self.hwnd.lock();
            // A visible-but-implausible stored window to preserve if the
            // fresh search below finds nothing (round-35, see there).
            let mut implausible_stored: Option<HWND> = None;
            // A tracked stored window proven still ours (round-40,
            // transient implausibility): preserved below on top of
            // `implausible_stored` — see the chosen-slot comment there.
            let mut tracked_stored: Option<HWND> = None;
            if let Some(h) = stored {
                let hwnd = HWND(h as *mut _);
                // Unknown owner-pid read (round-41): the stored window
                // exists but its owner pid could not be read this pass.
                // That is unknown ownership, never proven-foreign —
                // preserve the stored slot (and the tracked slot with
                // it, whenever `attached_hwnd == stored`, regardless of
                // looks-attached or plausibility: the direct-HWND
                // recheck path) and skip the re-find entirely this
                // pass, mirroring the `pids_result` failure return at
                // the top. Clearing here on a transient read failure
                // would forget a tool-bit window `EnumWindows` cannot
                // re-find. A window that dies in the race is proven
                // dead next pass (`IsWindow` false below).
                // SAFETY: `IsWindow` accepts any value. The owner pid is
                // read ONCE (round-42) and reused by both checks below:
                // reading it a second time let a transient failure there
                // (after a successful first read proved this window ours)
                // fall past the ours-check and clear the tracked/stored
                // slots. A failure on the single read is unknown
                // ownership and takes the preserve return, exactly like
                // the `pids_result` failure path above.
                let is_window = unsafe { IsWindow(Some(hwnd)) }.as_bool();
                let owner_pid = is_window.then(|| Self::window_owner_pid(hwnd)).flatten();
                if is_window && owner_pid.is_none() {
                    return (None, true);
                }
                // SAFETY: `IsWindowVisible` accepts any value.
                if is_window && owner_pid.is_some_and(|pid| pids.contains(&pid)) {
                    // Verified attached-by-us (round-38): tracked HWND
                    // for this spawn and still a desktop `WS_CHILD`.
                    // Gates both the plausibility waivers and every
                    // fallback return below.
                    // SAFETY: read-only queries on a live window.
                    let attached_by_us = unsafe { self.stored_is_attached_by_us(hwnd) };
                    // Tracked attached (round-39): this spawn attached
                    // this HWND successfully before, even if it no
                    // longer looks attached — the hidden+stripped
                    // rollback state of a failed attach (hidden by our
                    // `SW_HIDE`, tool-window bit set by our strip, top-
                    // level again after rollback), which neither
                    // `EnumWindows` discovery (visible, non-tool only)
                    // nor the looks-attached waivers can re-find. The
                    // direct stored-HWND recheck above (`IsWindow` +
                    // job ownership) plus this tracked slot is what
                    // re-finds it, with visibility waived below.
                    let tracked_attached = self.is_tracked_attached(hwnd);
                    if tracked_attached {
                        tracked_stored = Some(hwnd);
                    }
                    if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                        // Visible shortcut, revalidated (round-34):
                        // only a *plausible* stored window is reused
                        // directly. An implausible one (tool window we
                        // did not attach, below the minimum area, a
                        // failed/absurd rect — a splash/helper) falls
                        // through to the fresh search below for a
                        // better candidate instead of being adopted
                        // permanently by pid+visibility alone.
                        // SAFETY: read-only queries on a live window.
                        // The tracked waiver (round-39) covers a tracked
                        // window left visible+tool-stripped by a failed
                        // attach's rollback: `EnumWindows` would exclude
                        // it as a tool window, but the tracked slot +
                        // the direct rechecks above re-find it here.
                        if unsafe {
                            stored_window_plausible(
                                hwnd,
                                attached_by_us || tracked_attached,
                                screen_width,
                                screen_height,
                            )
                        } {
                            return (Some(hwnd), false);
                        }
                        // Fallback preservation only for a window verified
                        // attached by us (round-38) or tracked-attached
                        // (round-40): a tracked window that no longer
                        // *looks* attached (tool bit retained by our
                        // strip, top-level after a failed-attach
                        // rollback) is unfindable by `EnumWindows`, so
                        // dropping it here would forget it permanently;
                        // the direct stored-HWND recheck above (still
                        // ours) already re-found it. A never-attached
                        // implausible stored window is not adopted — the
                        // fresh search below must find a plausible
                        // candidate before anything is stripped.
                        if attached_by_us || tracked_attached {
                            implausible_stored = Some(hwnd);
                        }
                    } else {
                        // The stored window still exists and is ours, but it
                        // is hidden: the app may have hidden the old window
                        // and shown a replacement. Reusing the hidden handle
                        // on existence+ownership alone would never adopt the
                        // replacement. If another *plausible* visible
                        // candidate exists (the search only returns visible
                        // plausible windows), adopt it; with none, a hidden
                        // window verified attached by us is kept/retried (it
                        // may simply be temporarily hidden, and EnumWindows
                        // cannot re-find an attached child), while a
                        // never-attached hidden stored window is NOT adopted
                        // (round-38): fall through to the search below and
                        // keep looking for a plausible candidate.
                        if let Some(found) = find_window_of(&pids, screen_width, screen_height) {
                            *self.hwnd.lock() = Some(found.0 as isize);
                            self.clear_attached_unless(Some(found));
                            return (Some(found), false);
                        }
                        if attached_by_us {
                            return (Some(hwnd), false);
                        }
                        // Tracked hidden+stripped rollback state
                        // (round-39): the tracked slot + the direct
                        // `IsWindow`/ownership rechecks above, with
                        // plausibility rechecked via the stored-window
                        // path (tool/upper waived for the tracked HWND,
                        // visibility waived by this branch) — accepted
                        // via the stored HWND directly, since fresh
                        // discovery requires a visible non-tool window
                        // and would clear the slot, forgetting a window
                        // we already attached successfully once.
                        // SAFETY: read-only queries on a live window.
                        if tracked_attached
                            && unsafe {
                                stored_window_plausible(hwnd, true, screen_width, screen_height)
                            }
                        {
                            return (Some(hwnd), false);
                        }
                    }
                }
            }
            // No stored window, a gone/foreign stored window, or a
            // visible-but-implausible stored window: search for a
            // plausible candidate. Only a plausible hit is adopted —
            // a failed-rect fallback ranks last and is never adopted
            // here, so the next pass (spawn search / keep-in-place
            // sync) keeps looking for a better candidate.
            let found = find_window_of(&pids, screen_width, screen_height);
            // Never clear a still-ours stored HWND verified attached by
            // us just because the fresh search found nothing (round-35,
            // narrowed round-38): such a window is a `WS_CHILD` under
            // Progman/WorkerW, which `EnumWindows` cannot enumerate, so
            // `found == None` says nothing about it — overwriting the
            // slot with `None` would forget a live attached window
            // permanently (black), with no way to ever find it again.
            // Like the hidden branch above, preserve it
            // (`found.or(implausible_stored)`, which is set only for a
            // verified attached window) and return it so `attach`
            // keeps polling/retrying it (re-sizing it to the current
            // target rect) instead of giving up. A never-attached
            // implausible/hidden stored window, a missing/gone/foreign
            // stored window may clear the slot: the window (if any)
            // stays enumerable top-level for a later plausible search.
            //
            // Round-40 (transient implausibility of a tracked window):
            // a tracked HWND proven still ours above (`IsWindow` +
            // job pid) is preserved in BOTH slots even when it fails
            // plausibility this pass (rect/small/tool/cloaked — any
            // of which may be transient mid-reparent). Clearing the
            // stored/tracked slots here for such a window would lose
            // the only handle `EnumWindows` cannot re-find (tool-bit
            // retained top-level, or an attached child); preserving
            // it lets the direct stored-HWND recheck above re-find
            // it next pass. A plausible fresh `found` still wins and
            // replaces it (a real replacement window); clearing only
            // happens then, or when the window is proven gone/foreign
            // (never entering this preservation) — never on
            // implausibility/"no longer looks attached" alone.
            let chosen = found.or(implausible_stored).or(tracked_stored);
            *self.hwnd.lock() = chosen.map(|h| h.0 as isize);
            self.clear_attached_unless(chosen);
            (chosen, false)
        }

        /// Puts the wallpaper window behind the desktop icons on its monitor. `false` when there
        /// is no window yet, the desktop layer is not ready, or the process is suspended.
        fn attach(&self) -> bool {
            // Named (round-50): the early-return legs below drop it
            // explicitly before re-running `attach` to discharge a
            // pending reattach after a deferred resume completes.
            let guard = self.attach_lock.lock();
            if self.stopped.load(Ordering::Acquire) {
                return false;
            }
            if self.suspended.load(Ordering::Acquire) {
                // A resume deferred by the attach-lock timeout is recorded in
                // `requested_suspended`: apply it here (under the lock this
                // pass already holds) and fall through to the attach once the
                // processes are actually resumed.
                self.apply_deferred_suspended_locked();
                if self.suspended.load(Ordering::Acquire) {
                    // Window calls on a suspended process would block until it resumes.
                    self.reattach_pending.store(true, Ordering::Release);
                    return false;
                }
            }
            let (current_window, _pid_query_failed) = self.current_window();
            let Some(hwnd) = current_window else {
                // No window to attach this pass — unknown ownership
                // (failed/overflowing pid query) or a forgotten/no
                // stored window the fresh search could not find. Either
                // way this attach failed, so mark a reattach pending
                // (round-35, like every other failure branch below):
                // the retry (next sync/resume, and the periodic
                // keep-in-place polling) must re-run this attach/search
                // instead of believing the window is still attached —
                // leaving the flag clear on a forgotten window would
                // strand it black with no retry ever spawned from a
                // resume. The stored HWND itself is untouched here
                // (`current_window` already preserves it on query
                // failure and for a visible implausible window).
                self.reattach_pending.store(true, Ordering::Release);
                // No window to attach, but this pass holds the attach lock:
                // consume any deferred suspend/resume request now instead of
                // bypassing the completion hook below via this early return.
                // Round-50: when that apply completes a deferred resume,
                // discharge the pending reattach it was waiting for by
                // re-running `attach` (after releasing this pass's lock,
                // mirroring the `consume_deferred_suspended_async` /
                // `keep_in_place` hooks) instead of leaving
                // `reattach_pending` set for a sync that may never come.
                // The pre-apply capture is the transition guard: the
                // retry's own apply sees an already-complete resume and
                // must not discharge again.
                let was_deferred_pending = self.deferred_suspend_pending();
                self.apply_deferred_suspended_locked();
                if self.pending_attach_after_deferred_resume(was_deferred_pending)
                    && !self.stopped.load(Ordering::Acquire)
                {
                    drop(guard);
                    let _ = self.attach();
                }
                return false;
            };
            // Re-verify ownership immediately before stripping/attaching: the stored
            // HWND was pid-checked by `current_window`, but never act on a window
            // whose owner is no longer in the job. Only a proven-not-ours
            // result clears the stored HWND: a failed/overflowing pid query
            // is unknown (`None`) — keep the stored HWND, skip acting this
            // pass, and retry next pass.
            match self.window_ownership(hwnd) {
                Some(true) => {}
                Some(false) => {
                    let mut slot = self.hwnd.lock();
                    if *slot == Some(hwnd.0 as isize) {
                        *slot = None;
                    }
                    drop(slot);
                    self.clear_attached_if(hwnd);
                    self.reattach_pending.store(true, Ordering::Release);
                    // Consume a deferred suspend/resume before leaving (see
                    // above), discharging the pending reattach if that
                    // completed a resume (round-50, as at the no-window leg).
                    let was_deferred_pending = self.deferred_suspend_pending();
                    self.apply_deferred_suspended_locked();
                    if self.pending_attach_after_deferred_resume(was_deferred_pending)
                        && !self.stopped.load(Ordering::Acquire)
                    {
                        drop(guard);
                        let _ = self.attach();
                    }
                    return false;
                }
                None => {
                    self.reattach_pending.store(true, Ordering::Release);
                    let was_deferred_pending = self.deferred_suspend_pending();
                    self.apply_deferred_suspended_locked();
                    if self.pending_attach_after_deferred_resume(was_deferred_pending)
                        && !self.stopped.load(Ordering::Acquire)
                    {
                        drop(guard);
                        let _ = self.attach();
                    }
                    return false;
                }
            }
            let rect = *self.rect.lock();
            // SAFETY: Win32 window calls on an existing window; may block while the target is
            // busy, which is why this runs on a helper thread.
            let attached = unsafe {
                let Some(desktop) = crate::win_desktop::setup_desktop_layer() else {
                    self.reattach_pending.store(true, Ordering::Release);
                    // Consume a deferred suspend/resume before leaving (see
                    // above), discharging the pending reattach if that
                    // completed a resume (round-50, as at the no-window leg).
                    let was_deferred_pending = self.deferred_suspend_pending();
                    self.apply_deferred_suspended_locked();
                    if self.pending_attach_after_deferred_resume(was_deferred_pending)
                        && !self.stopped.load(Ordering::Acquire)
                    {
                        drop(guard);
                        let _ = self.attach();
                    }
                    return false;
                };
                // The desktop lookup is slow (message + enumeration): re-verify
                // ownership after it, before hiding/stripping/reparenting, so a
                // window whose owner left the job meanwhile is never touched.
                // As above, only proven-not-ours clears the stored HWND; an
                // unknown (failed pid query) keeps it and skips this pass.
                match self.window_ownership(hwnd) {
                    Some(true) => {}
                    Some(false) => {
                        let mut slot = self.hwnd.lock();
                        if *slot == Some(hwnd.0 as isize) {
                            *slot = None;
                        }
                        drop(slot);
                        self.clear_attached_if(hwnd);
                        self.reattach_pending.store(true, Ordering::Release);
                        // Consume a deferred suspend/resume before leaving,
                        // discharging the pending reattach if that completed
                        // a resume (round-50, as at the no-window leg).
                        let was_deferred_pending = self.deferred_suspend_pending();
                        self.apply_deferred_suspended_locked();
                        if self.pending_attach_after_deferred_resume(was_deferred_pending)
                            && !self.stopped.load(Ordering::Acquire)
                        {
                            drop(guard);
                            let _ = self.attach();
                        }
                        return false;
                    }
                    None => {
                        self.reattach_pending.store(true, Ordering::Release);
                        let was_deferred_pending = self.deferred_suspend_pending();
                        self.apply_deferred_suspended_locked();
                        if self.pending_attach_after_deferred_resume(was_deferred_pending)
                            && !self.stopped.load(Ordering::Acquire)
                        {
                            drop(guard);
                            let _ = self.attach();
                        }
                        return false;
                    }
                }
                // Re-verify visibility + plausibility right before
                // stripping/reparenting (round-38): the desktop lookup
                // above is slow, and the window may have been hidden,
                // resized, or turned into a helper surface meanwhile —
                // never strip a window that no longer passes. The
                // attached-by-us waivers inside `stored_window_plausible`
                // apply only to a verified attached window. Failures
                // keep the stored HWND and retry next pass.
                let attached_by_us = self.stored_is_attached_by_us(hwnd);
                // Tracked waiver (round-39): a tracked window in the
                // hidden+stripped rollback state of a failed attach is
                // re-eligible via the stored HWND (ownership re-verified
                // above) even though it is currently hidden — requiring
                // visibility here would reject the very window
                // `current_window` re-found through the tracked path,
                // leaving it hidden forever with no retry able to act.
                let tracked_attached = self.is_tracked_attached(hwnd);
                let still_eligible = (IsWindowVisible(hwnd).as_bool() || tracked_attached)
                    && stored_window_plausible(
                        hwnd,
                        attached_by_us || tracked_attached,
                        i64::from(rect.width),
                        i64::from(rect.height),
                    );
                if !still_eligible {
                    self.reattach_pending.store(true, Ordering::Release);
                    // Consume a deferred suspend/resume before leaving,
                    // discharging the pending reattach if that completed a
                    // resume (round-50, as at the no-window leg).
                    let was_deferred_pending = self.deferred_suspend_pending();
                    self.apply_deferred_suspended_locked();
                    if self.pending_attach_after_deferred_resume(was_deferred_pending)
                        && !self.stopped.load(Ordering::Acquire)
                    {
                        drop(guard);
                        let _ = self.attach();
                    }
                    return false;
                }
                // Capture the pre-attach visibility/styles BEFORE hiding
                // and stripping (round-39): `attach_hwnd_to_desktop`'s
                // rollback snapshots styles only after our strip, so on
                // failure it restores the post-strip styles (tool-window
                // bit set). Restoring those plus our `SW_HIDE` left the
                // window hidden+tool — and discovery requires a visible
                // non-tool window, so a failed first attach made the
                // window unfindable forever. The failure leg below
                // restores THIS pre-attach state instead.
                let was_visible = IsWindowVisible(hwnd).as_bool();
                let pre_attach_style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                let pre_attach_ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                // Hidden while the styles change so the taskbar drops its button.
                let _ = ShowWindow(hwnd, SW_HIDE);
                strip_window_chrome(hwnd);
                let ok = crate::win_desktop::attach_hwnd_to_desktop(hwnd, &desktop, rect.to_rect());
                if !ok {
                    // Failure rollback (round-39): undo our strip —
                    // restore the pre-attach styles (removing the
                    // tool-window bit if THIS attach added it, and the
                    // chrome bits we stripped) so the window is
                    // discoverable again as the visible non-tool
                    // top-level window it was before the attempt. The
                    // desktop rollback above already restored the
                    // parent/rect.
                    SetWindowLongPtrW(hwnd, GWL_STYLE, pre_attach_style);
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, pre_attach_ex_style);
                }
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
                // Show on success, and on failure restore the ORIGINAL
                // visibility (round-39): the round-38 unconditional
                // re-hide on failure combined with the post-strip
                // rollback styles to strand the window hidden+tool.
                // A window that was visible pre-attach is re-shown
                // (now with its pre-attach styles restored above, so
                // discovery can find it again); only a window that was
                // already hidden (the tracked rollback state) stays
                // hidden, for the pending reattach via the tracked path.
                if ok || was_visible {
                    let _ = ShowWindow(hwnd, SW_SHOWNA);
                } else {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                ok
            };
            self.reattach_pending.store(!attached, Ordering::Release);
            // Track attached-by-us (round-38/40): every successful
            // attach records the tracked HWND, including one that no
            // longer *looks* attached — the tracked slot is what
            // earns the stored-plausibility waivers and the direct
            // stored-HWND recheck on the retry (re-pended below), so
            // a transient looks-detached result cannot strand a
            // tool-bit window `EnumWindows` cannot re-find. A failed
            // attach likewise NEVER clears the tracked HWND on
            // looks-detached alone (round-40): tracked + stored are
            // retained for rediscovery via that direct recheck, and
            // the tracked value is forgotten only when the window is
            // proven foreign/dead (`window_ownership == Some(false)`:
            // `IsWindow` false, or a successful job-pid query that
            // does not contain its owner). Unknown ownership (`None`:
            // failed/overflowing job-pid query, or a failed owner-pid
            // read — round-41) also retains it, tracked AND stored:
            // a still-ours failed attach keeps both slots for the
            // direct-HWND recheck retry.
            // SAFETY: read-only queries on `hwnd`.
            let looks_attached = unsafe { window_looks_attached_by_us(hwnd) };
            if attached {
                self.mark_attached(hwnd);
                if !looks_attached {
                    // Successful attach that no longer looks attached
                    // (round-39/40): `reattach_pending` was just cleared
                    // from `!attached`, yet `true` is returned, so no
                    // recovery would ever re-run. Re-pend here (the
                    // return stays `true`: the attach itself succeeded,
                    // but the pending flag drives the recovery pass
                    // that re-verifies/repairs placement) — and the
                    // mark above means that pass applies the tracked
                    // waivers + direct recheck to this HWND.
                    self.reattach_pending.store(true, Ordering::Release);
                }
                tracing::info!(
                    "application wallpaper window {:?} attached at {rect:?}",
                    hwnd.0
                );
            } else if self.window_ownership(hwnd) == Some(false) {
                self.clear_attached_if(hwnd);
            }
            // A suspend/resume requested while this attach pass held the lock
            // was deferred (recorded in `requested_suspended`); apply it now
            // that the attach is complete, still under the lock, instead of
            // waiting for a host sync that may never come. The helper loops
            // re-reading the request until stable (bounded).
            self.apply_deferred_suspended_locked();
            attached
        }
    }

    /// Runs `f` on a short-lived helper thread.
    fn on_helper_thread(shared: &Arc<Shared>, f: impl FnOnce(&Shared) + Send + 'static) {
        let shared = Arc::clone(shared);
        let spawned = std::thread::Builder::new()
            .name("truongpaper-app-window".into())
            .spawn(move || f(&shared));
        if let Err(e) = spawned {
            tracing::warn!("could not start the application window thread: {e}");
        }
    }

    /// Owns a running application wallpaper process tree; kills it on [`stop`](Self::stop) or
    /// drop.
    pub struct ApplicationWallpaperProcess {
        child: Option<Child>,
        shared: Arc<Shared>,
    }

    impl ApplicationWallpaperProcess {
        /// Launches the Application wallpaper `exe_path` sized for `monitor` and attaches its
        /// window behind the desktop icons once it appears.
        pub fn spawn(exe_path: &Path, monitor: MonitorRect) -> anyhow::Result<Self> {
            let mut cmd = Command::new(exe_path);
            // Bare filename (round-45): `parent()` is `Some("")`, and
            // `current_dir("")` fails the spawn — fall back to "." for
            // an empty parent exactly like the no-parent case.
            let cwd = exe_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            cmd.current_dir(cwd)
                .args(application_launch_args(monitor.width, monitor.height));
            Self::spawn_command(cmd, monitor)
        }

        /// Spawns `cmd` inside a kill-on-close Job Object and starts the window search.
        pub fn spawn_command(mut cmd: Command, monitor: MonitorRect) -> anyhow::Result<Self> {
            let job = Job::new_kill_on_close()
                .map_err(|e| anyhow::anyhow!("could not create a job object: {e}"))?;
            let mut child = cmd.creation_flags(CREATE_SUSPENDED.0).spawn()?;
            let process = HANDLE(child.as_raw_handle());
            // SAFETY: `process` is the live (suspended) child handle owned by `child`.
            let assigned = unsafe { AssignProcessToJobObject(job.0, process) };
            if let Err(e) = assigned {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("could not add the process to its job object: {e}");
            }
            if !suspend_handle(process, false) {
                drop(job); // kills the suspended child
                let _ = child.wait();
                anyhow::bail!("could not resume the process");
            }
            let shared = Arc::new(Shared {
                job,
                child_pid: child.id(),
                hwnd: Mutex::new(None),
                attached_hwnd: Mutex::new(None),
                rect: Mutex::new(monitor),
                stopped: AtomicBool::new(false),
                suspended: AtomicBool::new(false),
                requested_suspended: AtomicBool::new(false),
                suspended_pids: Mutex::new(std::collections::HashSet::new()),
                reattach_pending: AtomicBool::new(false),
                attach_lock: Mutex::new(()),
            });
            on_helper_thread(&shared, |s| {
                let deadline = Instant::now() + WINDOW_SEARCH_TIMEOUT;
                while !s.stopped.load(Ordering::Acquire) && Instant::now() < deadline {
                    if s.suspended.load(Ordering::Acquire) {
                        s.reattach_pending.store(true, Ordering::Release);
                        // Consume a deferred suspend/resume before leaving
                        // (this thread holds no lock, so take it briefly —
                        // the same apply `attach` would do under it):
                        // returning on the suspended flag alone would drop a
                        // deferred resume until some unrelated sync.
                        if s.deferred_suspend_pending() {
                            if let Some(_guard) = s.attach_lock.try_lock() {
                                s.apply_deferred_suspended_locked();
                            }
                        }
                        if s.suspended.load(Ordering::Acquire) {
                            // Still suspended (or the deferred apply could
                            // not take the lock): `reattach_pending` above
                            // retries on resume; abandoning the search now
                            // would lose a window that has not appeared yet.
                            return;
                        }
                        // Resumed by the deferred apply: do not abandon the
                        // search — continue polling for the window instead
                        // of returning on the suspended flag we entered with.
                        continue;
                    }
                    // Attach and end the search only on a *plausible*
                    // candidate (round-34): exiting on the first surface
                    // (a splash/helper adopted by the first attach, then
                    // resized/stripped to look like the wallpaper window)
                    // adopted it permanently. A failed-rect fallback
                    // ranks last and does not end the search either —
                    // keep polling for a plausible window, exactly as
                    // when no candidate has appeared yet.
                    let (screen_width, screen_height) = s.target_screen_size();
                    if let Some(candidate) =
                        find_window_candidate(&s.pids(), screen_width, screen_height)
                    {
                        if candidate.plausible {
                            s.attach();
                            return;
                        }
                    }
                    std::thread::sleep(WINDOW_POLL);
                }
                if !s.stopped.load(Ordering::Acquire) {
                    tracing::warn!(
                        "application wallpaper (pid {}) showed no window within {:?}",
                        s.child_pid,
                        WINDOW_SEARCH_TIMEOUT
                    );
                    s.reattach_pending.store(true, Ordering::Release);
                }
            });
            Ok(Self {
                child: Some(child),
                shared,
            })
        }

        pub fn id(&self) -> Option<u32> {
            self.child.as_ref().map(|c| c.id())
        }

        /// Ids of every process in the job (the wallpaper and anything it spawned).
        pub fn process_ids(&self) -> Vec<u32> {
            self.shared.job.process_ids()
        }

        /// The attached wallpaper window (raw `HWND`), once found.
        pub fn hwnd(&self) -> Option<isize> {
            *self.shared.hwnd.lock()
        }

        /// Blocks until the wallpaper window was found, or `timeout`.
        pub fn wait_for_window(&self, timeout: Duration) -> Option<isize> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(h) = self.hwnd() {
                    return Some(h);
                }
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(WINDOW_POLL);
            }
        }

        /// Attaches the window again (Explorer restart, display change), at `monitor` when
        /// given. Runs on a helper thread; deferred to the resume while suspended.
        pub fn reattach(&self, monitor: Option<MonitorRect>) {
            if let Some(rect) = monitor {
                *self.shared.rect.lock() = rect;
            }
            if self.shared.suspended.load(Ordering::Acquire) {
                self.shared.reattach_pending.store(true, Ordering::Release);
                // Consume a deferred suspend/resume before returning, as
                // the `keep_in_place` suspended fast path does: the flag
                // alone (e.g. a partial suspend with a deferred resume
                // outstanding) must not shortcut past the deferred apply.
                if self.shared.deferred_suspend_pending() {
                    self.consume_deferred_suspended_async();
                }
                return;
            }
            on_helper_thread(&self.shared, |s| {
                s.attach();
            });
        }

        pub fn is_suspended(&self) -> bool {
            self.shared.suspended.load(Ordering::Acquire)
        }

        /// Spawns a helper that applies any deferred suspend/resume under
        /// the attach lock (used by `keep_in_place` fast-path exits, which
        /// otherwise return without ever consuming the deferred request).
        fn consume_deferred_suspended_async(&self) {
            on_helper_thread(&self.shared, |s| {
                let mut should_attach = false;
                if let Some(_guard) = s.attach_lock.try_lock() {
                    if !s.stopped.load(Ordering::Acquire) {
                        s.apply_deferred_suspended_locked();
                        // A reattach requested while suspended (recorded in
                        // `reattach_pending` by `reattach`/`keep_in_place`)
                        // is discharged here: once the deferred resume is
                        // complete, spawn the attach it was waiting for
                        // instead of leaving the flag set for a sync that
                        // may never come (mirrors the `set_suspended`
                        // completion hook).
                        let requested_now = s.requested_suspended.load(Ordering::Acquire);
                        should_attach = !requested_now
                            && s.suspended_state_complete(false)
                            && s.reattach_pending.load(Ordering::Acquire);
                    }
                }
                // The attach lock is released by here, so `attach` can
                // retake it on this helper thread without deadlocking.
                if should_attach && !s.stopped.load(Ordering::Acquire) {
                    s.attach();
                }
            });
        }

        /// Checks that the window is still behind the desktop icons on its monitor (Explorer
        /// can move or drop its desktop window after sign-in or a restart) and fixes it on a
        /// helper thread when not. The check itself only reads window state, so it never
        /// blocks on the wallpaper's process.
        pub fn keep_in_place(&self) {
            let s = &self.shared;
            if s.stopped.load(Ordering::Acquire) {
                return;
            }
            if s.suspended.load(Ordering::Acquire) {
                // Suspended: no window work, but a deferred resume (or an
                // incomplete suspend) must still be consumed here — this
                // fast-path exit must not shortcut past the deferred apply.
                // Record the pending reattach first (as `reattach` does
                // while suspended), so the resume — consumed here, or by a
                // later `set_suspended(false)` — spawns the attach that
                // re-verifies placement instead of assuming it still holds.
                s.reattach_pending.store(true, Ordering::Release);
                if s.deferred_suspend_pending() {
                    self.consume_deferred_suspended_async();
                }
                return;
            }
            // No window yet (slow starter whose one-shot search timed out) or a stale HWND
            // (the app replaced its splash window): both are attach-needed, not terminal —
            // the helper thread below re-searches via `attach()` instead of giving up.
            // Fast path is strict: pid ownership, visibility, exact placement, and the
            // desktop parent (Progman/WorkerW) with correct sibling order — merely
            // having *a* live parent at the right rect is not "in place".
            let stored = *s.hwnd.lock();
            let rect = s.rect.lock().to_rect();
            // SAFETY: read-only queries; they accept any handle value.
            let in_place = match stored {
                Some(h) => {
                    let hwnd = HWND(h as *mut _);
                    unsafe {
                        let mut current = RECT::default();
                        // On the raised (24H2) desktop the parent is Progman and
                        // the window must also be WS_EX_LAYERED (alpha 255) —
                        // parent/order alone would accept an unlayered window
                        // Explorer renders incorrectly there.
                        let layered_ok = layered_ok(hwnd);
                        s.window_is_ours(hwnd)
                            && IsWindowVisible(hwnd).as_bool()
                            && GetWindowRect(hwnd, &mut current).is_ok()
                            && current == rect
                            && layered_ok
                            && crate::win_desktop::desktop_parent_order_ok(hwnd)
                    }
                }
                None => false,
            };
            if in_place {
                // Fast-path short-circuit: still consume any deferred
                // suspend/resume instead of returning past it (the window
                // being in place does not apply a pending request).
                if s.deferred_suspend_pending() {
                    self.consume_deferred_suspended_async();
                }
                return;
            }
            // Capture nothing stale: the helper re-reads the current HWND/rect under
            // the attach lock and aborts/re-searches if they changed meanwhile.
            on_helper_thread(&self.shared, move |s| {
                // An attach (or an earlier pass stuck on a hung window) is running: leave it
                // to that one rather than piling up threads.
                let Some(guard) = s.attach_lock.try_lock() else {
                    return;
                };
                if s.stopped.load(Ordering::Acquire) {
                    return;
                }
                if s.suspended.load(Ordering::Acquire) {
                    // Held lock + suspended flag: a deferred resume/incomplete
                    // suspend is exactly what this pass can consume now.
                    // This pass abandons its window work either way, so
                    // record a pending reattach first: if the deferred
                    // apply resumes, the next resume/attach hook retries
                    // the placement this pass never verified.
                    s.reattach_pending.store(true, Ordering::Release);
                    s.apply_deferred_suspended_locked();
                    // Mirror `consume_deferred_suspended_async` (round-49):
                    // when the deferred apply just completed a resume,
                    // discharge the pending reattach now by running the
                    // attach it was waiting for (after releasing this
                    // pass's lock, exactly as there) instead of leaving
                    // `reattach_pending` set for a sync that may never
                    // come. Still suspended/incomplete: keep the flag
                    // for the later resume hook.
                    let requested_now = s.requested_suspended.load(Ordering::Acquire);
                    let should_attach = !requested_now
                        && s.suspended_state_complete(false)
                        && s.reattach_pending.load(Ordering::Acquire);
                    if should_attach && !s.stopped.load(Ordering::Acquire) {
                        drop(guard);
                        s.attach();
                    }
                    return;
                }
                let current_stored = *s.hwnd.lock();
                let current_rect = s.rect.lock().to_rect();
                let Some(h) = current_stored else {
                    drop(guard);
                    s.attach();
                    return;
                };
                // Window handles are not `Send`: rebuild it from the raw value.
                let hwnd = HWND(h as *mut _);
                // Only proven-not-ours clears the stored HWND: a failed/
                // overflowing pid query is unknown, so keep it and let
                // `attach()` skip this pass (its `current_window` likewise
                // keeps the slot on query failure).
                match s.window_ownership(hwnd) {
                    Some(true) => {}
                    Some(false) => {
                        let mut slot = s.hwnd.lock();
                        if *slot == current_stored {
                            *slot = None;
                        }
                        drop(slot);
                        s.clear_attached_if(hwnd);
                        drop(guard);
                        s.attach();
                        return;
                    }
                    None => {
                        drop(guard);
                        s.attach();
                        return;
                    }
                }
                // Checked again under the lock: an attach may have finished meanwhile.
                // SAFETY: read-only queries.
                let (attached_now, placed_now) = unsafe {
                    let mut current = RECT::default();
                    (
                        IsWindowVisible(hwnd).as_bool()
                            // Same WS_EX_LAYERED recheck as the fast path above:
                            // without it this helper accepted an unlayered
                            // Progman child at the right rect as "in place" and
                            // skipped the drift repair entirely.
                            && layered_ok(hwnd)
                            && crate::win_desktop::desktop_parent_order_ok(hwnd),
                        GetWindowRect(hwnd, &mut current).is_ok() && current == current_rect,
                    )
                };
                if attached_now && placed_now {
                    // Consume a deferred request recorded while this pass
                    // held the lock before leaving (still under the lock).
                    s.apply_deferred_suspended_locked();
                    return;
                }
                if attached_now {
                    // SAFETY: a window of the wallpaper's process; may block, hence the
                    // helper thread (the lock keeps later passes from waiting behind it).
                    // Fresh handles: drift repair needs current parent/order state, and this
                    // only runs on the rare drift path.
                    let desktop = unsafe { crate::win_desktop::setup_desktop_layer() };
                    // No desktop handles: skip the repair this pass instead of
                    // falling back to the rect-only `keep_over_monitor(None)`
                    // move, which acts on the window's *current* parent with
                    // no ownership re-verification (blind repair). The next
                    // `keep_in_place` sync retries the repair once Explorer is
                    // back — but a suspend/resume deferred during the slow
                    // lookup is consumed now, still under the lock, instead
                    // of returning past it.
                    let Some(desktop) = desktop else {
                        // Repair abandoned this pass: mark reattach pending
                        // so the retry is not lost if a deferred resume is
                        // consumed before the next `keep_in_place` sync.
                        s.reattach_pending.store(true, Ordering::Release);
                        s.apply_deferred_suspended_locked();
                        // Mirror the suspended-leg hook above (round-50):
                        // when the deferred apply completed a resume with
                        // this pass's pending reattach outstanding, run
                        // the attach it was waiting for now (after
                        // releasing this pass's lock) instead of leaving
                        // `reattach_pending` set for a sync that may
                        // never come.
                        let requested_now = s.requested_suspended.load(Ordering::Acquire);
                        let should_attach = !requested_now
                            && s.suspended_state_complete(false)
                            && s.reattach_pending.load(Ordering::Acquire);
                        if should_attach && !s.stopped.load(Ordering::Acquire) {
                            drop(guard);
                            s.attach();
                        }
                        return;
                    };
                    // The lookup above is slow: re-verify ownership after it,
                    // before moving/reparenting the window. As above, only
                    // proven-not-ours clears the stored HWND; unknown
                    // ownership (failed pid query) keeps it for the next pass.
                    match s.window_ownership(hwnd) {
                        Some(true) => {}
                        Some(false) => {
                            let mut slot = s.hwnd.lock();
                            if *slot == current_stored {
                                *slot = None;
                            }
                            drop(slot);
                            s.clear_attached_if(hwnd);
                            drop(guard);
                            s.attach();
                            return;
                        }
                        None => {
                            drop(guard);
                            s.attach();
                            return;
                        }
                    }
                    let repaired = unsafe {
                        crate::win_desktop::keep_over_monitor(hwnd, Some(&desktop), current_rect)
                    };
                    if !repaired {
                        // Drift repair failed (or was not needed by the
                        // time it ran): mark reattach pending so a
                        // deferred resume consumed below still retries
                        // the placement instead of dropping this pass.
                        s.reattach_pending.store(true, Ordering::Release);
                    }
                    // This pass holds `attach_lock` across the repair, so a
                    // suspend/resume requested meanwhile was deferred into
                    // `requested_suspended`: consume it now, still under the
                    // lock, instead of leaving it for a host sync that may
                    // never come.
                    s.apply_deferred_suspended_locked();
                    // Mirror `consume_deferred_suspended_async` (round-50,
                    // beyond that helper's own round-49 discharge): when
                    // the deferred apply completed a resume with a
                    // reattach pending (this pass's failed repair just
                    // pended one), run the attach it was waiting for now
                    // (after releasing this pass's lock, exactly as
                    // there) instead of leaving `reattach_pending` set
                    // for a sync that may never come. `attach` (unlike
                    // this repair pass) cannot re-enter this leg, so the
                    // plain post-apply state check — the fixed pattern's
                    // own terms — is the discharge test here.
                    let requested_now = s.requested_suspended.load(Ordering::Acquire);
                    let should_attach = !requested_now
                        && s.suspended_state_complete(false)
                        && s.reattach_pending.load(Ordering::Acquire);
                    if should_attach && !s.stopped.load(Ordering::Acquire) {
                        drop(guard);
                        s.attach();
                    }
                } else {
                    drop(guard);
                    s.attach();
                }
            });
        }

        /// Suspends (`true`) or resumes every process of the job. Confirmed pids are tracked
        /// so suspend never stacks twice on one process; the job is re-snapshotted until
        /// membership is stable so newborns cannot escape, and on partial failure the
        /// state flag mirrors the confirmed set so the periodic sync retries the rest.
        pub fn set_suspended(&self, suspend: bool) {
            let s = &self.shared;
            if s.stopped.load(Ordering::Acquire) {
                return;
            }
            // Record the requested state first: if the lock below times out,
            // this is what the attach-completion hook in `Shared::attach`
            // (and the next sync) applies — the host only re-syncs on its own
            // state changes, so an unrecorded timeout deferral would be lost
            // forever once this call returns.
            s.requested_suspended.store(suspend, Ordering::Release);
            // Let a running attach pass finish first (its window calls would block on the
            // suspended process), but never stall the caller on a hung wallpaper window:
            // if the lock is not acquired in time, change nothing (flag and confirmed
            // set untouched; only the requested-state record above is updated).
            let Some(guard) = s.attach_lock.try_lock_for(Duration::from_millis(200)) else {
                tracing::warn!(
                    "application wallpaper: attach in progress; deferring {} to next sync",
                    if suspend { "suspend" } else { "resume" }
                );
                return;
            };
            let (failed, pids, _stable) = s.apply_suspended_locked(suspend);
            // Still under the lock: re-read the requested state — an opposite
            // request may have been recorded (and timed out returning) while
            // this apply ran. Consume it now (bounded, completeness-checked
            // by `apply_deferred_suspended_locked`) instead of dropping it
            // past this call's captured argument. `requested_suspended` is
            // never cleared on partial failure, so anything still incomplete
            // stays recorded for the next sync.
            let _ = s.apply_deferred_suspended_locked();
            drop(guard);
            let requested_now = s.requested_suspended.load(Ordering::Acquire);
            if failed > 0 && !s.suspended_state_complete(requested_now) {
                tracing::warn!(
                    "application wallpaper: {} {} process(es) failed to {} (will retry on next sync)",
                    failed,
                    pids.len(),
                    if suspend { "suspend" } else { "resume" }
                );
            }
            if !requested_now
                && s.suspended_state_complete(false)
                && s.reattach_pending.load(Ordering::Acquire)
            {
                on_helper_thread(s, |s| {
                    s.attach();
                });
            }
        }

        /// Terminates the whole process tree and waits (bounded) for the main process
        /// *and every remaining job member* to exit.
        pub fn stop(&mut self) {
            self.shared.stopped.store(true, Ordering::Release);
            let Some(mut child) = self.child.take() else {
                return;
            };
            if !self.shared.job.terminate() {
                tracing::warn!("TerminateJobObject failed; killing the main process only");
                let _ = child.kill();
            }
            // SAFETY: the child handle stays valid until `child` is dropped.
            let waited = unsafe {
                WaitForSingleObject(HANDLE(child.as_raw_handle()), STOP_WAIT.as_millis() as u32)
            };
            if waited != windows::Win32::Foundation::WAIT_OBJECT_0 {
                tracing::warn!(
                    "application wallpaper (pid {}) did not exit within {STOP_WAIT:?}",
                    child.id()
                );
            } else {
                let _ = child.try_wait();
            }
            // Wait for the job to drain, not just the main process: grandchildren
            // can outlive the root briefly after TerminateJobObject, and callers
            // (and the job-kill test) rely on `process_ids()` being empty on return.
            let deadline = Instant::now() + STOP_WAIT;
            loop {
                // A failed membership query is not "drained": keep waiting
                // until the deadline instead of reporting an empty job.
                let remaining = match self.shared.job.process_ids_result() {
                    Ok(ids) => ids,
                    Err(err) => {
                        if Instant::now() >= deadline {
                            tracing::warn!(
                                "application wallpaper job membership query failed ({err}) \
                                 after {STOP_WAIT:?}; cannot confirm the job drained"
                            );
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                };
                if remaining.is_empty() {
                    break;
                }
                if Instant::now() >= deadline {
                    tracing::warn!(
                        "application wallpaper job still has {} process(es) after {STOP_WAIT:?}: {remaining:?}",
                        remaining.len()
                    );
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for ApplicationWallpaperProcess {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_support_flag_matches_os() {
        assert_eq!(
            application_wallpapers_supported(),
            cfg!(target_os = "windows")
        );
        assert_eq!(
            is_wallpaper_type_supported_on_this_os("application"),
            cfg!(target_os = "windows")
        );
        assert_eq!(
            is_wallpaper_type_supported_on_this_os("Application"),
            cfg!(target_os = "windows")
        );
        for t in ["scene", "video", "web", "preset"] {
            assert!(is_wallpaper_type_supported_on_this_os(t), "{t}");
        }
    }

    #[test]
    fn launch_args_carry_bounds() {
        assert_eq!(
            application_launch_args(2560, 1440),
            [
                "-popupwindow",
                "-screen-fullscreen",
                "0",
                "-screen-width",
                "2560",
                "-screen-height",
                "1440"
            ]
        );
    }

    #[test]
    fn monitor_edges_saturate_and_window_area_widens_before_subtracting() {
        // In-range edges are unchanged.
        assert_eq!(monitor_rect_edge(0, 1920), 1920);
        assert_eq!(monitor_rect_edge(-1920, 1920), 0);
        // Overflow saturates instead of panicking (debug) / wrapping (release).
        assert_eq!(monitor_rect_edge(i32::MAX, 1), i32::MAX);
        assert_eq!(monitor_rect_edge(i32::MAX - 5, 100), i32::MAX);
        assert_eq!(monitor_rect_edge(i32::MIN, -1), i32::MIN);

        assert_eq!(window_rect_area(0, 10, 0, 10), 100);
        assert_eq!(window_rect_area(10, 0, 0, 10), -100);
        // Extreme foreign rect: the `i32` subtractions would overflow; the
        // widened spans and their `i128` product are exact.
        let span = i128::from(i64::from(i32::MAX) - i64::from(i32::MIN));
        assert_eq!(
            window_rect_area(i32::MIN, i32::MAX, i32::MIN, i32::MAX),
            span * span
        );
    }

    #[test]
    fn window_candidate_plausibility_requires_a_real_sized_non_tool_rect() {
        // A monitor-sized window on a known screen is plausible.
        assert!(window_candidate_plausible(
            true, 1920, 1080, false, false, 1920, 1080
        ));
        // Generous headroom over the target screen (a startup window
        // larger than its target monitor) still qualifies.
        assert!(window_candidate_plausible(
            true, 2560, 1440, false, false, 1920, 1080
        ));
        // Failed rect query: implausible (the search ranks it last as
        // a fallback instead of adopting its default 0-area rect).
        assert!(!window_candidate_plausible(
            false, 1920, 1080, false, false, 1920, 1080
        ));
        assert!(!window_candidate_plausible(
            false, 0, 0, false, false, 1920, 1080
        ));
        // Tool windows (splashes/helpers) are excluded outright.
        assert!(!window_candidate_plausible(
            true, 1920, 1080, true, false, 1920, 1080
        ));
        // DWM-cloaked windows (round-40) are excluded outright too,
        // however large/plausible their rect is.
        assert!(!window_candidate_plausible(
            true, 1920, 1080, false, true, 1920, 1080
        ));
        assert!(!window_candidate_plausible(
            true, 640, 480, true, false, 1920, 1080
        ));
        // Below the minimum size, zero/negative spans included.
        assert!(!window_candidate_plausible(
            true, 50, 50, false, false, 1920, 1080
        ));
        assert!(!window_candidate_plausible(
            true, 99, 1080, false, false, 1920, 1080
        ));
        assert!(!window_candidate_plausible(
            true, 1920, 99, false, false, 1920, 1080
        ));
        assert!(!window_candidate_plausible(
            true, 0, 1080, false, false, 1920, 1080
        ));
        assert!(!window_candidate_plausible(
            true, -1920, 1080, false, false, 1920, 1080
        ));
        // Absurdly larger than the target screen (an extreme foreign
        // rect) cannot outrank the real window by area.
        let span = i64::from(i32::MAX) - i64::from(i32::MIN);
        assert!(!window_candidate_plausible(
            true, span, span, false, false, 1920, 1080
        ));
        assert!(!window_candidate_plausible(
            true, 5120, 1080, false, false, 1920, 1080
        ));
        // One unknown (`0`) screen dimension does not waive the bound
        // on the known dimension (round-38): absurd width fails even
        // with screen_height unknown, and vice versa; sane sizes pass.
        assert!(!window_candidate_plausible(
            true, 8000, 1080, false, false, 1920, 0
        ));
        assert!(!window_candidate_plausible(
            true, 1920, 8000, false, false, 0, 1080
        ));
        assert!(window_candidate_plausible(
            true, 1920, 1080, false, false, 1920, 0
        ));
        assert!(window_candidate_plausible(
            true, 1920, 1080, false, false, 0, 1080
        ));
        // Unknown screen size: no upper bound, minimums still apply.
        assert!(window_candidate_plausible(
            true, 8000, 8000, false, false, 0, 0
        ));
        assert!(!window_candidate_plausible(
            true, 10, 10, false, false, 0, 0
        ));
    }

    #[test]
    fn stored_window_plausibility_waives_tool_and_upper_bound_only_for_our_attached_window() {
        // Our own attached window (tool bit set by our strip, still sized
        // for a previous/larger target rect after a reattach to a smaller
        // monitor): both waivers apply, so it is kept and re-attached
        // instead of being forgotten (EnumWindows cannot find a WS_CHILD).
        assert!(stored_window_candidate_plausible(
            true, 3840, 2160, true, false, false, true, 1920, 1080
        ));
        let span = i64::from(i32::MAX) - i64::from(i32::MIN);
        assert!(stored_window_candidate_plausible(
            true, span, span, true, false, false, true, 1920, 1080
        ));
        // The same window not attached by us gets no waiver: tool bit and
        // absurd size both remain disqualifying.
        assert!(!stored_window_candidate_plausible(
            true, 3840, 2160, true, false, false, false, 1920, 1080
        ));
        assert!(!stored_window_candidate_plausible(
            true, span, span, false, false, false, false, 1920, 1080
        ));
        // Waivers do not rescue a failed rect or a below-minimum window,
        // even for our own attached window.
        assert!(!stored_window_candidate_plausible(
            false, 1920, 1080, true, false, false, true, 1920, 1080
        ));
        assert!(!stored_window_candidate_plausible(
            true, 50, 50, true, false, false, true, 1920, 1080
        ));
        // Cloaked is never waived (round-40): even our attached
        // window fails the stored shortcut while cloaked (the
        // tracked slot itself is preserved in `current_window`).
        assert!(!stored_window_candidate_plausible(
            true, 1920, 1080, true, true, false, true, 1920, 1080
        ));
        assert!(!stored_window_candidate_plausible(
            true, 1920, 1080, false, true, false, false, 1920, 1080
        ));
        // Owned (`GW_OWNER` non-null) is never waived (round-48):
        // even our attached/tracked window fails the stored
        // shortcut while owned, mirroring the fresh search's
        // unowned requirement; unowned keeps the waivers above.
        assert!(!stored_window_candidate_plausible(
            true, 1920, 1080, true, false, true, true, 1920, 1080
        ));
        assert!(!stored_window_candidate_plausible(
            true, 1920, 1080, false, false, true, false, 1920, 1080
        ));
    }

    /// The job owns the whole process tree: a grandchild is in it and dies with it.
    #[cfg(target_os = "windows")]
    #[test]
    fn job_kills_the_process_tree_on_stop() {
        let mut cmd = std::process::Command::new("cmd.exe");
        cmd.args(["/c", "ping -n 30 127.0.0.1 >NUL"]);
        let rect = MonitorRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let mut p = ApplicationWallpaperProcess::spawn_command(cmd, rect).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while p.process_ids().len() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let pids = p.process_ids();
        assert!(pids.len() >= 2, "cmd + ping expected in the job: {pids:?}");
        p.set_suspended(true);
        assert!(p.is_suspended());
        p.set_suspended(false);
        let started = std::time::Instant::now();
        p.stop();
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        assert!(p.process_ids().is_empty());
    }

    /// Functional check on a real desktop: a WinForms window opened by a grandchild
    /// (`cmd` -> `powershell`) is found, loses its frame and becomes a child of the desktop
    /// layer; stopping the job destroys it. Briefly shows a 480x270 window on the desktop.
    /// Run with `cargo test -p truongpaper-platform -- --ignored application_window`.
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "opens a window on the interactive desktop"]
    fn application_window_is_attached_behind_the_desktop_icons() {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::*;

        let script = "Add-Type -AssemblyName System.Windows.Forms; \
                      $f = New-Object System.Windows.Forms.Form; $f.Text = 'tp-app-test'; \
                      [System.Windows.Forms.Application]::Run($f)";
        let mut cmd = std::process::Command::new("cmd.exe");
        cmd.args(["/c", "powershell", "-NoProfile", "-Command", script]);
        let rect = MonitorRect {
            x: 0,
            y: 0,
            width: 480,
            height: 270,
        };
        let mut p = ApplicationWallpaperProcess::spawn_command(cmd, rect).unwrap();
        let raw = p
            .wait_for_window(WINDOW_SEARCH_TIMEOUT + std::time::Duration::from_secs(2))
            .expect("window found");
        // Give the attach pass time to finish.
        std::thread::sleep(std::time::Duration::from_millis(500));
        let hwnd = HWND(raw as *mut _);
        unsafe {
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let parent = GetParent(hwnd).unwrap_or_default();
            let mut class = [0u16; 64];
            let len = (GetClassNameW(parent, &mut class).max(0) as usize).min(class.len());
            let parent_class = String::from_utf16_lossy(&class[..len]);
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            eprintln!(
                "hwnd={raw:#x} pid={pid} job={:?} style={style:#x} ex={ex:#x} parent={parent_class}",
                p.process_ids()
            );
            assert_ne!(Some(pid), p.id(), "the window belongs to the grandchild");
            assert!(p.process_ids().contains(&pid));
            assert_ne!(style & WS_CHILD.0, 0);
            assert_eq!(style & WS_CAPTION.0, 0);
            assert_eq!(style & WS_THICKFRAME.0, 0);
            assert_ne!(ex & WS_EX_TOOLWINDOW.0, 0);
            assert_ne!(ex & WS_EX_NOACTIVATE.0, 0);
            assert_eq!(ex & WS_EX_APPWINDOW.0, 0);
            assert!(parent_class == "Progman" || parent_class == "WorkerW");

            p.set_suspended(true);
            p.set_suspended(false);
            p.stop();
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(
                !IsWindow(Some(hwnd)).as_bool(),
                "window destroyed with the job"
            );
        }
    }
}
