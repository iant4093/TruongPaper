//! Smart Pause, occlusion & battery policy monitor.
//!
//! The decision logic is split into pure functions over [`ScreenRect`]s
//! ([`decide_occlusion_win32`], [`decide_occlusion_by_coverage`], [`apply_system_policy`]) so it can
//! be unit tested headlessly. The OS wrappers ([`evaluate_monitor_occlusion_win32`],
//! [`evaluate_monitor_occlusion_macos`]) only gather window rects and call into them.
//!
//! macOS uses `CGWindowListCopyWindowInfo`, never `NSWindow.occlusionState` (pitfall #2: the
//! desktop window overrides `occlusionState` to always report visible).

use crate::geometry::ScreenRect;
use std::collections::HashMap;
use std::time::Duration;

/// How often the app should re-evaluate every monitor's policy.
pub const POLICY_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Windows: a normal window covering at least this share (percent) of the work area pauses.
pub const WIN32_MAXIMIZED_COVERAGE_PERCENT: f64 = 92.0;
/// macOS: share of the monitor a single window must cover to count as fullscreen.
pub const MACOS_FULLSCREEN_COVERAGE: f64 = 0.99;
/// macOS: share of the monitor a single window must cover to count as maximized.
pub const MACOS_MAXIMIZED_COVERAGE: f64 = 0.90;

/// Per-monitor playback state. Serialized names (`as_str`) are `snake_case` to match the IPC
/// contract; this crate has no serde dependency, so the doc's `serde::Serialize` derive is
/// replaced by [`MonitorPlaybackPolicy::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MonitorPlaybackPolicy {
    Playing,
    PausedFullscreen,
    PausedMaximized,
    PausedBattery,
    PausedDisplaySleep,
}

/// Name used by the task breakdown for the same type.
pub type PolicyDecision = MonitorPlaybackPolicy;

impl MonitorPlaybackPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Playing => "playing",
            Self::PausedFullscreen => "paused_fullscreen",
            Self::PausedMaximized => "paused_maximized",
            Self::PausedBattery => "paused_battery",
            Self::PausedDisplaySleep => "paused_display_sleep",
        }
    }

    pub fn is_paused(self) -> bool {
        self != Self::Playing
    }
}

/// `AppSettings.battery_policy` (`'continue_playing' | 'pause_animations' | 'switch_to_photo'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BatteryPolicy {
    Continue,
    #[default]
    PauseAnimations,
    /// The app swaps to a static photo; the live wallpaper itself is paused.
    SwitchToPhoto,
}

impl BatteryPolicy {
    /// Parses the settings string; unknown values fall back to the default (`pause_animations`).
    /// The canonical settings value is `continue_playing`; the legacy `continue` (which the
    /// settings sanitizer rewrites to `pause_animations`, so it must not be the only accepted
    /// spelling) is still accepted here for any unmigrated value.
    pub fn from_setting(value: &str) -> Self {
        match value {
            "continue_playing" | "continue" => Self::Continue,
            "switch_to_photo" => Self::SwitchToPhoto,
            _ => Self::PauseAnimations,
        }
    }

    pub fn pauses_on_battery(self) -> bool {
        !matches!(self, Self::Continue)
    }
}

/// User toggles from `AppSettings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OcclusionPrefs {
    pub pause_on_fullscreen: bool,
    pub pause_on_maximized: bool,
}

/// System-wide inputs that apply to every monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SystemPowerState {
    pub on_battery_or_low_power: bool,
    pub display_asleep: bool,
}

/// Pure Windows decision (spec 6, `evaluate_monitor_occlusion_win32`).
///
/// - `foreground`: rect of the foreground window, already excluding `Progman` / `WorkerW` /
///   `SHELLDLL_DefView`. Fullscreen when it covers the whole monitor.
/// - `normal_windows`: visible, non-minimized, non-tool, non-desktop top-level windows. Maximized
///   when one covers >= 92% of the monitor work area.
///
/// Precondition: rects alone cannot distinguish a zoomed (maximized) whole-monitor
/// foreground window from a borderless fullscreen one, so this wrapper assumes
/// the foreground rect passed in is *not* zoomed (the Win32 collector filters
/// zoomed foregrounds and [`WindowSnapshot::foreground_zoomed`] records the bit).
/// Callers that know the foreground zoomed bit must use
/// [`decide_occlusion_win32_with_foreground_zoomed`] instead — passing a zoomed
/// whole-monitor rect here would misclassify it as fullscreen.
pub fn decide_occlusion_win32(
    monitor_rect: ScreenRect,
    work_area_rect: ScreenRect,
    foreground: Option<ScreenRect>,
    normal_windows: &[ScreenRect],
    prefs: OcclusionPrefs,
) -> MonitorPlaybackPolicy {
    // Rects alone cannot distinguish a zoomed (maximized) whole-monitor window
    // from a borderless fullscreen one; treat them as unzoomed here and use
    // [`decide_occlusion_win32_with_foreground_zoomed`] /
    // [`decide_occlusion_snapshot`] where the zoomed bit is known (the
    // production snapshot path).
    let windows: Vec<SnapshotWindow> = normal_windows
        .iter()
        .map(|&rect| SnapshotWindow {
            rect,
            zoomed: false,
        })
        .collect();
    decide_occlusion_win32_with_foreground_zoomed(
        monitor_rect,
        work_area_rect,
        foreground,
        false,
        &windows,
        prefs,
    )
}

/// Like [`decide_occlusion_win32`], but each candidate window carries its zoomed
/// (maximized) bit. A zoomed window covering the whole monitor (possible with
/// an auto-hidden taskbar, where the work area is the whole monitor) counts as
/// maximized, not fullscreen — the fullscreen branch already excludes zoomed
/// windows, so without this it was classified as neither.
///
/// Precondition: `foreground` must be unzoomed (or `None`); a zoomed foreground
/// rect covering the monitor would be misclassified as fullscreen. Backward-
/// compat wrapper over [`decide_occlusion_win32_with_foreground_zoomed`], which
/// takes the foreground zoomed bit explicitly.
pub fn decide_occlusion_win32_zoomed(
    monitor_rect: ScreenRect,
    work_area_rect: ScreenRect,
    foreground: Option<ScreenRect>,
    normal_windows: &[SnapshotWindow],
    prefs: OcclusionPrefs,
) -> MonitorPlaybackPolicy {
    decide_occlusion_win32_with_foreground_zoomed(
        monitor_rect,
        work_area_rect,
        foreground,
        false,
        normal_windows,
        prefs,
    )
}

/// [`decide_occlusion_win32_zoomed`] with the foreground window's zoomed bit
/// supplied explicitly: a zoomed foreground covering the whole monitor counts
/// as maximized (never fullscreen), matching the candidate-window rule.
pub fn decide_occlusion_win32_with_foreground_zoomed(
    monitor_rect: ScreenRect,
    work_area_rect: ScreenRect,
    foreground: Option<ScreenRect>,
    foreground_zoomed: bool,
    normal_windows: &[SnapshotWindow],
    prefs: OcclusionPrefs,
) -> MonitorPlaybackPolicy {
    // 1. Fullscreen app/game: an unzoomed foreground covering the whole
    // monitor, OR any non-zoomed window covering it (a borderless fullscreen
    // window on another monitor is rarely foreground). The two checks are
    // independent: a zoomed foreground must not suppress detection of a
    // separate non-zoomed whole-monitor window. A zoomed foreground itself
    // is maximized (step 2), never fullscreen.
    if prefs.pause_on_fullscreen {
        let foreground_fullscreen =
            !foreground_zoomed && foreground.is_some_and(|fg| fg.covers(&monitor_rect));
        let window_fullscreen = normal_windows
            .iter()
            .any(|w| !w.zoomed && w.rect.covers(&monitor_rect));
        if foreground_fullscreen || window_fullscreen {
            return MonitorPlaybackPolicy::PausedFullscreen;
        }
    }

    // 2. Any visible normal window covering >= 92% of the monitor work area.
    // Whole-monitor-covering windows are excluded (fullscreen-class, handled
    // above when that pref is on) — unless zoomed, in which case they are
    // maximized windows whose rect reaches the monitor edges.
    if prefs.pause_on_maximized {
        let work_area = work_area_rect.area();
        // The foreground uses the same >=92% work-area rule as normal
        // windows, even when its rect is not duplicated in `normal_windows`
        // (foreground-only callers): an unzoomed foreground covering >=92%
        // of the work area is maximized unless it covers the whole monitor
        // (fullscreen-class, excluded from maximized just like a normal
        // window). A zoomed foreground covering the monitor is maximized,
        // never fullscreen, so it counts here too. Without the unzoomed
        // arm, the same rect returned PausedMaximized when duplicated in
        // `normal_windows` but Playing when foreground-only.
        let foreground_maximized = foreground.is_some_and(|fg| {
            (foreground_zoomed || !fg.covers(&monitor_rect))
                && fg.intersection_area(&work_area_rect) * 100.0
                    >= work_area * WIN32_MAXIMIZED_COVERAGE_PERCENT
        });
        if work_area > 0.0
            && (foreground_maximized
                || normal_windows.iter().any(|w| {
                    (w.zoomed && w.rect.covers(&monitor_rect))
                        || (!w.rect.covers(&monitor_rect)
                            && w.rect.intersection_area(&work_area_rect) * 100.0
                                >= work_area * WIN32_MAXIMIZED_COVERAGE_PERCENT)
                }))
        {
            return MonitorPlaybackPolicy::PausedMaximized;
        }
    }

    MonitorPlaybackPolicy::Playing
}

/// Pure macOS decision (spec 6, `evaluate_monitor_occlusion_macos`). `monitor` and
/// `window_rects` are in Quartz top-left space. All windows are scanned so a later
/// fullscreen window wins over an earlier merely-maximized one (fullscreen
/// precedence, as on Windows); fullscreen-class windows (>= `MACOS_FULLSCREEN_COVERAGE`)
/// are excluded from the maximized classification.
pub fn decide_occlusion_by_coverage(
    monitor: ScreenRect,
    window_rects: &[ScreenRect],
    prefs: OcclusionPrefs,
) -> MonitorPlaybackPolicy {
    let monitor_area = monitor.area().max(1.0);
    let mut fullscreen = false;
    let mut maximized = false;
    for w in window_rects {
        let inter_area = monitor.intersection_area(w);
        if inter_area <= 0.0 {
            continue;
        }
        if inter_area >= monitor_area * MACOS_FULLSCREEN_COVERAGE {
            fullscreen = true;
        } else if inter_area >= monitor_area * MACOS_MAXIMIZED_COVERAGE {
            maximized = true;
        }
    }
    if prefs.pause_on_fullscreen && fullscreen {
        return MonitorPlaybackPolicy::PausedFullscreen;
    }
    if prefs.pause_on_maximized && maximized {
        return MonitorPlaybackPolicy::PausedMaximized;
    }
    MonitorPlaybackPolicy::Playing
}

/// Combines the per-monitor occlusion result with system state.
/// Precedence: display sleep > fullscreen/maximized occlusion > battery.
pub fn apply_system_policy(
    occlusion: MonitorPlaybackPolicy,
    system: SystemPowerState,
    battery_policy: BatteryPolicy,
) -> MonitorPlaybackPolicy {
    if system.display_asleep {
        return MonitorPlaybackPolicy::PausedDisplaySleep;
    }
    if occlusion.is_paused() {
        return occlusion;
    }
    if system.on_battery_or_low_power && battery_policy.pauses_on_battery() {
        return MonitorPlaybackPolicy::PausedBattery;
    }
    MonitorPlaybackPolicy::Playing
}

/// Tracks the last decision per monitor so callers only act on transitions
/// (spec 6.1: pause the compositor / video / web host, suspend the FFT thread when all paused).
#[derive(Debug, Default)]
pub struct PolicyMonitor {
    states: HashMap<String, MonitorPlaybackPolicy>,
}

impl PolicyMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records `decision` for `monitor_id`; returns `Some(decision)` only if it changed
    /// (a monitor seen for the first time always reports).
    pub fn update(
        &mut self,
        monitor_id: &str,
        decision: MonitorPlaybackPolicy,
    ) -> Option<MonitorPlaybackPolicy> {
        match self.states.insert(monitor_id.to_string(), decision) {
            Some(prev) if prev == decision => None,
            _ => Some(decision),
        }
    }

    pub fn get(&self, monitor_id: &str) -> Option<MonitorPlaybackPolicy> {
        self.states.get(monitor_id).copied()
    }

    /// Drops monitors that were unplugged.
    pub fn retain_monitors<'a>(&mut self, live_ids: impl IntoIterator<Item = &'a str>) {
        let live: std::collections::HashSet<&str> = live_ids.into_iter().collect();
        self.states.retain(|id, _| live.contains(id.as_str()));
    }

    /// `true` when at least one monitor is tracked and none are `Playing` (suspend audio FFT).
    pub fn all_paused(&self) -> bool {
        !self.states.is_empty() && self.states.values().all(|p| p.is_paused())
    }
}

/// Cross-platform check for whether the system is running on laptop battery or Low Power Mode.
pub fn is_on_battery_or_low_power() -> bool {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
        let mut status = SYSTEM_POWER_STATUS::default();
        if GetSystemPowerStatus(&mut status).is_ok() {
            // ACLineStatus == 0 means offline (on battery); SystemStatusFlag == 1 means Battery Saver on
            return status.ACLineStatus == 0 || status.SystemStatusFlag == 1;
        }
        false
    }

    #[cfg(target_os = "macos")]
    {
        // NSProcessInfo is thread-safe; isLowPowerModeEnabled may be queried off the main thread.
        mac_on_battery() || objc2_foundation::NSProcessInfo::processInfo().isLowPowerModeEnabled()
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        false
    }
}

/// Whether the Mac is running on battery (unplugged), via IOKit's power sources. Low Power Mode
/// alone missed the common case: unplugged with Low Power Mode off (the macOS default).
#[cfg(target_os = "macos")]
fn mac_on_battery() -> bool {
    use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
    use core_foundation::string::{CFString, CFStringRef};

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
        fn IOPSGetProvidingPowerSourceType(snapshot: CFTypeRef) -> CFStringRef;
    }

    // SAFETY: plain IOKit calls. The snapshot is owned (Copy rule) and released here; the
    // returned type string belongs to the snapshot (Get rule), so it is read before the release.
    unsafe {
        let info = IOPSCopyPowerSourcesInfo();
        if info.is_null() {
            return false;
        }
        let kind = IOPSGetProvidingPowerSourceType(info);
        let on_battery = !kind.is_null() && CFString::wrap_under_get_rule(kind) == "Battery Power";
        CFRelease(info);
        on_battery
    }
}

#[cfg(target_os = "windows")]
fn rect_from_win32(r: &windows::Win32::Foundation::RECT) -> ScreenRect {
    ScreenRect::from_ltrb(r.left as f64, r.top as f64, r.right as f64, r.bottom as f64)
}

/// Whether a layered-window attribute triple describes a fully transparent
/// window: `WS_EX_LAYERED` set (`0x00080000`), the `LWA_ALPHA` flag set
/// (`0x2`, so the saved alpha is the window's opacity and not a colorkey
/// window's unset byte), and alpha exactly 0. Values mirror the vendored
/// `windows` 0.62.2 `WS_EX_LAYERED` / `LWA_ALPHA` constants.
pub fn layered_window_fully_transparent(ex_style: u32, flags: u32, alpha: u8) -> bool {
    const WS_EX_LAYERED_VALUE: u32 = 0x0008_0000;
    const LWA_ALPHA_VALUE: u32 = 0x2;
    (ex_style & WS_EX_LAYERED_VALUE) != 0 && (flags & LWA_ALPHA_VALUE) != 0 && alpha == 0
}

/// `true` for windows that never hide the wallpaper: the desktop shell itself (also the
/// top-level `WorkerW` that hosts the icons, which is the foreground window after a click on
/// the desktop), tool windows, click-through overlays, and cloaked windows (suspended UWP apps,
/// other virtual desktops, "Windows Input Experience").
///
/// # Safety
/// Calls raw Win32 / DWM APIs.
#[cfg(target_os = "windows")]
unsafe fn is_ignored_desktop_window(
    hwnd: windows::Win32::Foundation::HWND,
    desktop: &crate::win_desktop::DesktopHandles,
) -> bool {
    use windows::core::{w, PCWSTR};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::UI::WindowsAndMessaging::*;

    // Cached-handle equality is trusted only with the expected class
    // still validating (round-28): a recycled HWND from a dead Explorer
    // generation compares equal to the stale cache but is an unrelated
    // window, and must not be permanently ignored as "desktop". On
    // class mismatch this falls through to the by-class checks below,
    // which recognize the genuine new desktop windows by class.
    if crate::win_desktop::cached_desktop_handle_matches(hwnd, desktop.progman, "Progman")
        || crate::win_desktop::cached_desktop_handle_matches(hwnd, desktop.worker_w, "WorkerW")
        || crate::win_desktop::cached_desktop_handle_matches(
            hwnd,
            desktop.shell_dll_defview,
            "SHELLDLL_DefView",
        )
    {
        return true;
    }
    let mut class = [0u16; 64];
    // Clamp both ends: a negative return is an error (not a huge length),
    // and a return above the buffer must never slice past it.
    let len = (GetClassNameW(hwnd, &mut class).max(0) as usize).min(class.len());
    let class = String::from_utf16_lossy(&class[..len]);
    if class == "Progman" || class == "WorkerW" {
        return true;
    }
    // A `SHELLDLL_DefView` child only marks the desktop when the host
    // itself is the desktop root (`Progman`/`WorkerW`, above): shell-view
    // hosts such as legacy dialogs embed a DefView too and are ordinary
    // windows, never desktop. (The class check above already returned for
    // a genuine root; this keeps the DefView test from ever firing for a
    // non-root host if that check changes.)
    // Same validated-cache rule as the early return above: a recycled
    // handle equal to the cached root must not unlock the DefView probe.
    let is_desktop_root =
        crate::win_desktop::cached_desktop_handle_matches(hwnd, desktop.progman, "Progman")
            || crate::win_desktop::cached_desktop_handle_matches(hwnd, desktop.worker_w, "WorkerW");
    if is_desktop_root {
        if let Ok(def_view) =
            FindWindowExW(Some(hwnd), None, w!("SHELLDLL_DefView"), PCWSTR::null())
        {
            if !def_view.0.is_null() {
                return true;
            }
        }
    }
    let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    if (ex_style & (WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0)) != 0 {
        return true;
    }
    // A fully transparent layered window (`WS_EX_LAYERED` + `LWA_ALPHA`
    // with alpha 0 — the Win32 twin of the macOS `kCGWindowAlpha == 0`
    // skip in `cursor.rs`) hides nothing, so it must not count toward
    // fullscreen/maximized occlusion; `WS_EX_TRANSPARENT` above is the
    // unrelated click-through bit, not window alpha.
    if (ex_style & WS_EX_LAYERED.0) != 0 {
        let mut alpha: u8 = 0;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();
        if GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).is_ok()
            && layered_window_fully_transparent(ex_style, flags.0, alpha)
        {
            return true;
        }
    }
    let mut cloaked: u32 = 0;
    DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        &mut cloaked as *mut u32 as *mut _,
        std::mem::size_of::<u32>() as u32,
    )
    .is_ok()
        && cloaked != 0
}

/// One top-level window from a [`WindowSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SnapshotWindow {
    pub rect: ScreenRect,
    pub zoomed: bool,
}

/// One enumeration of the foreground + candidate windows, shared by every monitor's
/// decision in a tick (collecting per monitor re-enumerated all windows per monitor and
/// could see a different snapshot for each).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowSnapshot {
    pub foreground: Option<ScreenRect>,
    /// Whether the foreground window is zoomed (maximized). A bare rect cannot
    /// tell a zoomed whole-monitor window from a borderless fullscreen one;
    /// without this bit [`decide_occlusion_snapshot`] would misclassify a
    /// zoomed foreground as fullscreen. The Win32 collector sets it (it keeps
    /// zoomed foregrounds in `foreground` with this flag set).
    pub foreground_zoomed: bool,
    pub windows: Vec<SnapshotWindow>,
}

/// Snapshot decision: fullscreen counts the foreground window *and* any non-zoomed window
/// covering the whole monitor (a borderless fullscreen window on a secondary monitor is
/// rarely the foreground window); maximized uses the >=92% work-area rule as before.
pub fn decide_occlusion_snapshot(
    monitor_rect: ScreenRect,
    work_area_rect: ScreenRect,
    snapshot: &WindowSnapshot,
    prefs: OcclusionPrefs,
) -> MonitorPlaybackPolicy {
    // Independent checks: a zoomed foreground suppresses only *itself* as a
    // fullscreen candidate, never a separate non-zoomed whole-monitor window
    // (e.g. a fullscreen game on this monitor behind a maximized app that
    // currently has focus on another monitor).
    if prefs.pause_on_fullscreen {
        let foreground_fullscreen = !snapshot.foreground_zoomed
            && snapshot
                .foreground
                .is_some_and(|fg| fg.covers(&monitor_rect));
        let window_fullscreen = snapshot
            .windows
            .iter()
            .any(|w| !w.zoomed && w.rect.covers(&monitor_rect));
        if foreground_fullscreen || window_fullscreen {
            return MonitorPlaybackPolicy::PausedFullscreen;
        }
    }
    if prefs.pause_on_maximized {
        let work_area = work_area_rect.area();
        // Whole-monitor-covering windows are fullscreen-class (handled above), not
        // maximized — even when the fullscreen pref is off. Zoomed windows are the
        // exception: with an auto-hidden taskbar a maximized window covers the whole
        // monitor, and the fullscreen branch excludes it, so it must count here or
        // it is classified as neither.
        // Same >=92% work-area rule as normal windows, not whole-monitor
        // coverage (see `decide_occlusion_win32_with_foreground_zoomed`):
        // an unzoomed foreground covering >=92% of the work area is
        // maximized unless it covers the whole monitor (fullscreen-class),
        // even when its rect is not duplicated in `snapshot.windows` — the
        // snapshot collector may omit it (e.g. `collect_windows` off), and
        // the decision must not depend on that duplication. A zoomed
        // foreground covering the monitor counts as maximized too.
        let foreground_maximized = snapshot.foreground.is_some_and(|fg| {
            (snapshot.foreground_zoomed || !fg.covers(&monitor_rect))
                && fg.intersection_area(&work_area_rect) * 100.0
                    >= work_area * WIN32_MAXIMIZED_COVERAGE_PERCENT
        });
        if work_area > 0.0
            && (foreground_maximized
                || snapshot.windows.iter().any(|w| {
                    (w.zoomed && w.rect.covers(&monitor_rect))
                        || (!w.rect.covers(&monitor_rect)
                            && w.rect.intersection_area(&work_area_rect) * 100.0
                                >= work_area * WIN32_MAXIMIZED_COVERAGE_PERCENT)
                }))
        {
            return MonitorPlaybackPolicy::PausedMaximized;
        }
    }
    MonitorPlaybackPolicy::Playing
}

/// Gathers the foreground window and (optionally) all candidate top-level windows in one
/// enumeration.
///
/// # Safety
/// Calls raw Win32 APIs; call from a thread with a Win32 message context, passing handles
/// obtained from [`setup_desktop_layer`](crate::win_desktop::setup_desktop_layer).
#[cfg(target_os = "windows")]
pub unsafe fn collect_window_snapshot_win32(
    desktop: &crate::win_desktop::DesktopHandles,
    collect_windows: bool,
) -> WindowSnapshot {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::UI::WindowsAndMessaging::*;

    let mut foreground = None;
    let mut foreground_zoomed = false;
    let fg = GetForegroundWindow();
    // A maximized window is not fullscreen: with an auto-hidden taskbar its rect still covers
    // the monitor. Keep the rect but record the zoomed bit so the snapshot
    // decision classifies it as maximized (via `foreground_zoomed`), never
    // fullscreen — the rect alone cannot tell the two apart.
    if !fg.0.is_null() && !is_ignored_desktop_window(fg, desktop) {
        let mut fg_rect = RECT::default();
        if GetWindowRect(fg, &mut fg_rect).is_ok() {
            foreground_zoomed = IsZoomed(fg).as_bool();
            foreground = Some(rect_from_win32(&fg_rect));
        }
    }

    let mut windows: Vec<SnapshotWindow> = Vec::new();
    if collect_windows {
        struct OccCtx {
            desktop: crate::win_desktop::DesktopHandles,
            windows: Vec<SnapshotWindow>,
        }
        let mut ctx = OccCtx {
            desktop: *desktop,
            windows: Vec::new(),
        };

        unsafe extern "system" fn collect_win(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam.0 as *mut OccCtx);
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            if is_ignored_desktop_window(hwnd, &ctx.desktop) {
                return BOOL(1);
            }
            let mut w_rect = RECT::default();
            if GetWindowRect(hwnd, &mut w_rect).is_ok() {
                ctx.windows.push(SnapshotWindow {
                    rect: rect_from_win32(&w_rect),
                    zoomed: IsZoomed(hwnd).as_bool(),
                });
            }
            BOOL(1)
        }

        let _ = EnumWindows(Some(collect_win), LPARAM(&mut ctx as *mut OccCtx as isize));
        windows = ctx.windows;
    }

    WindowSnapshot {
        foreground,
        foreground_zoomed,
        windows,
    }
}

/// Windows: gathers the foreground window and all candidate top-level windows, then decides
/// via [`decide_occlusion_snapshot`]. Prefer collecting one [`WindowSnapshot`] per tick and
/// calling [`decide_occlusion_snapshot`] per monitor over this per-monitor convenience.
///
/// # Safety
/// Calls raw Win32 APIs; call from a thread with a Win32 message context, passing handles
/// obtained from [`setup_desktop_layer`](crate::win_desktop::setup_desktop_layer).
#[cfg(target_os = "windows")]
pub unsafe fn evaluate_monitor_occlusion_win32(
    monitor_rect: windows::Win32::Foundation::RECT,
    work_area_rect: windows::Win32::Foundation::RECT,
    pause_on_fullscreen: bool,
    pause_on_maximized: bool,
    desktop: &crate::win_desktop::DesktopHandles,
) -> MonitorPlaybackPolicy {
    let prefs = OcclusionPrefs {
        pause_on_fullscreen,
        pause_on_maximized,
    };
    let snapshot =
        collect_window_snapshot_win32(desktop, pause_on_fullscreen || pause_on_maximized);
    decide_occlusion_snapshot(
        rect_from_win32(&monitor_rect),
        rect_from_win32(&work_area_rect),
        &snapshot,
        prefs,
    )
}

/// macOS: `monitor_quartz_rect` is `(x, y, width, height)` in Quartz top-left space
/// (see [`crate::cursor::cocoa_rect_to_quartz`]). `None` is UNKNOWN
/// (round-38): the window-list query failed, so callers must hold
/// their previous decision instead of flapping to `Playing`.
#[cfg(target_os = "macos")]
pub fn evaluate_monitor_occlusion_macos(
    monitor_quartz_rect: (f64, f64, f64, f64),
    pause_on_fullscreen: bool,
    pause_on_maximized: bool,
) -> Option<MonitorPlaybackPolicy> {
    let (mx, my, mw, mh) = monitor_quartz_rect;
    let windows = crate::cursor::query_normal_window_bounds_macos()?;
    Some(decide_occlusion_by_coverage(
        ScreenRect::new(mx, my, mw, mh),
        &windows,
        OcclusionPrefs {
            pause_on_fullscreen,
            pause_on_maximized,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOTH: OcclusionPrefs = OcclusionPrefs {
        pause_on_fullscreen: true,
        pause_on_maximized: true,
    };
    const FS_ONLY: OcclusionPrefs = OcclusionPrefs {
        pause_on_fullscreen: true,
        pause_on_maximized: false,
    };
    const NONE: OcclusionPrefs = OcclusionPrefs {
        pause_on_fullscreen: false,
        pause_on_maximized: false,
    };

    fn primary() -> ScreenRect {
        ScreenRect::from_ltrb(0.0, 0.0, 1920.0, 1080.0)
    }
    fn primary_work() -> ScreenRect {
        ScreenRect::from_ltrb(0.0, 0.0, 1920.0, 1040.0)
    }
    fn secondary() -> ScreenRect {
        ScreenRect::from_ltrb(1920.0, 0.0, 4480.0, 1440.0)
    }

    #[test]
    fn win32_fullscreen_foreground_on_monitor_pauses() {
        let d = decide_occlusion_win32(primary(), primary_work(), Some(primary()), &[], BOTH);
        assert_eq!(d, MonitorPlaybackPolicy::PausedFullscreen);
        // Borderless games often overshoot by a few pixels.
        let over = ScreenRect::from_ltrb(-8.0, -8.0, 1928.0, 1088.0);
        assert_eq!(
            decide_occlusion_win32(primary(), primary_work(), Some(over), &[], FS_ONLY),
            MonitorPlaybackPolicy::PausedFullscreen
        );
    }

    #[test]
    fn win32_fullscreen_on_other_monitor_does_not_pause() {
        let d = decide_occlusion_win32(secondary(), secondary(), Some(primary()), &[], BOTH);
        assert_eq!(d, MonitorPlaybackPolicy::Playing);
    }

    #[test]
    fn win32_maximized_window_pauses_only_when_enabled() {
        let maximized = ScreenRect::from_ltrb(-8.0, -8.0, 1928.0, 1048.0);
        assert_eq!(
            decide_occlusion_win32(primary(), primary_work(), None, &[maximized], BOTH),
            MonitorPlaybackPolicy::PausedMaximized
        );
        assert_eq!(
            decide_occlusion_win32(primary(), primary_work(), None, &[maximized], FS_ONLY),
            MonitorPlaybackPolicy::Playing
        );
        // A maximized (not fullscreen) foreground window does not count as fullscreen.
        assert_eq!(
            decide_occlusion_win32(primary(), primary_work(), Some(maximized), &[], FS_ONLY),
            MonitorPlaybackPolicy::Playing
        );
    }

    #[test]
    fn win32_coverage_threshold_is_92_percent() {
        let work = primary_work(); // 1920 x 1040
        let w91 = ScreenRect::new(0.0, 0.0, 1920.0 * 0.91, 1040.0);
        let w92 = ScreenRect::new(0.0, 0.0, 1920.0 * 0.92, 1040.0);
        assert_eq!(
            decide_occlusion_win32(primary(), work, None, &[w91], BOTH),
            MonitorPlaybackPolicy::Playing
        );
        assert_eq!(
            decide_occlusion_win32(primary(), work, None, &[w92], BOTH),
            MonitorPlaybackPolicy::PausedMaximized
        );
        // Two half windows never combine into occlusion: each is checked on its own.
        let left = ScreenRect::new(0.0, 0.0, 960.0, 1040.0);
        let right = ScreenRect::new(960.0, 0.0, 960.0, 1040.0);
        assert_eq!(
            decide_occlusion_win32(primary(), work, None, &[left, right], BOTH),
            MonitorPlaybackPolicy::Playing
        );
    }

    #[test]
    fn no_windows_means_playing() {
        assert_eq!(
            decide_occlusion_win32(primary(), primary_work(), None, &[], BOTH),
            MonitorPlaybackPolicy::Playing
        );
        assert_eq!(
            decide_occlusion_by_coverage(primary(), &[], BOTH),
            MonitorPlaybackPolicy::Playing
        );
        let full = primary();
        assert_eq!(
            decide_occlusion_win32(primary(), primary_work(), Some(full), &[full], NONE),
            MonitorPlaybackPolicy::Playing
        );
    }

    #[test]
    fn macos_coverage_thresholds() {
        let m = primary();
        let full = primary();
        // Zoomed window below the 24pt menu bar and above a 70pt Dock: ~91% coverage.
        let zoomed = ScreenRect::new(0.0, 25.0, 1920.0, 1080.0 - 25.0 - 70.0);
        let small = ScreenRect::new(100.0, 100.0, 800.0, 600.0);

        assert_eq!(
            decide_occlusion_by_coverage(m, &[small, full], BOTH),
            MonitorPlaybackPolicy::PausedFullscreen
        );
        assert_eq!(
            decide_occlusion_by_coverage(m, &[zoomed], BOTH),
            MonitorPlaybackPolicy::PausedMaximized
        );
        assert_eq!(
            decide_occlusion_by_coverage(m, &[zoomed], FS_ONLY),
            MonitorPlaybackPolicy::Playing
        );
        assert_eq!(
            decide_occlusion_by_coverage(m, &[small], BOTH),
            MonitorPlaybackPolicy::Playing
        );
        // Fullscreen window on the other display (Quartz: secondary above primary, negative y).
        let other = ScreenRect::new(0.0, -1024.0, 1280.0, 1024.0);
        assert_eq!(
            decide_occlusion_by_coverage(m, &[other], BOTH),
            MonitorPlaybackPolicy::Playing
        );
        assert_eq!(
            decide_occlusion_by_coverage(other, &[other], BOTH),
            MonitorPlaybackPolicy::PausedFullscreen
        );
    }

    #[test]
    fn whole_monitor_windows_are_not_maximized_and_macos_scans_all() {
        const MAX_ONLY: OcclusionPrefs = OcclusionPrefs {
            pause_on_fullscreen: false,
            pause_on_maximized: true,
        };
        let m = primary();
        let full = primary();
        let zoomed = ScreenRect::new(0.0, 25.0, 1920.0, 1080.0 - 25.0 - 70.0);
        // macOS: earlier maximized + later fullscreen -> fullscreen wins.
        assert_eq!(
            decide_occlusion_by_coverage(m, &[zoomed, full], BOTH),
            MonitorPlaybackPolicy::PausedFullscreen
        );
        // macOS: a fullscreen-class window alone is not "maximized".
        assert_eq!(
            decide_occlusion_by_coverage(m, &[full], MAX_ONLY),
            MonitorPlaybackPolicy::Playing
        );
        assert_eq!(
            decide_occlusion_by_coverage(m, &[zoomed], MAX_ONLY),
            MonitorPlaybackPolicy::PausedMaximized
        );
        // Windows (pure + snapshot): whole-monitor windows excluded from maximized.
        assert_eq!(
            decide_occlusion_win32(m, primary_work(), None, &[full], MAX_ONLY),
            MonitorPlaybackPolicy::Playing
        );
        let snapshot = WindowSnapshot {
            foreground: None,
            foreground_zoomed: false,
            windows: vec![SnapshotWindow {
                rect: full,
                zoomed: false,
            }],
        };
        assert_eq!(
            decide_occlusion_snapshot(m, primary_work(), &snapshot, MAX_ONLY),
            MonitorPlaybackPolicy::Playing
        );
        // ...but with both prefs on they still classify as fullscreen via snapshot.
        assert_eq!(
            decide_occlusion_snapshot(m, primary_work(), &snapshot, BOTH),
            MonitorPlaybackPolicy::PausedFullscreen
        );
        // A zoomed whole-monitor window (auto-hidden taskbar) is maximized, in
        // both the snapshot and the zoom-aware pure decision — never fullscreen.
        let zoomed_full = WindowSnapshot {
            foreground: None,
            foreground_zoomed: false,
            windows: vec![SnapshotWindow {
                rect: full,
                zoomed: true,
            }],
        };
        assert_eq!(
            decide_occlusion_snapshot(m, primary_work(), &zoomed_full, MAX_ONLY),
            MonitorPlaybackPolicy::PausedMaximized
        );
        assert_eq!(
            decide_occlusion_snapshot(m, primary_work(), &zoomed_full, BOTH),
            MonitorPlaybackPolicy::PausedMaximized
        );
        assert_eq!(
            decide_occlusion_win32_zoomed(m, primary_work(), None, &zoomed_full.windows, MAX_ONLY),
            MonitorPlaybackPolicy::PausedMaximized
        );
    }

    #[test]
    fn zoomed_foreground_covering_monitor_is_maximized_not_fullscreen() {
        const MAX_ONLY: OcclusionPrefs = OcclusionPrefs {
            pause_on_fullscreen: false,
            pause_on_maximized: true,
        };
        let m = primary();
        let full = primary();
        // Snapshot: a zoomed foreground covering the monitor (auto-hidden
        // taskbar) is maximized under both prefs, and merely Playing when
        // only the fullscreen pref is on — never fullscreen.
        let snapshot = WindowSnapshot {
            foreground: Some(full),
            foreground_zoomed: true,
            windows: Vec::new(),
        };
        assert_eq!(
            decide_occlusion_snapshot(m, primary_work(), &snapshot, BOTH),
            MonitorPlaybackPolicy::PausedMaximized
        );
        assert_eq!(
            decide_occlusion_snapshot(m, primary_work(), &snapshot, MAX_ONLY),
            MonitorPlaybackPolicy::PausedMaximized
        );
        assert_eq!(
            decide_occlusion_snapshot(m, primary_work(), &snapshot, FS_ONLY),
            MonitorPlaybackPolicy::Playing
        );
        // The zoom-aware pure decision agrees; the unzoomed backward-compat
        // wrapper keeps its documented precondition (unzoomed foreground).
        assert_eq!(
            decide_occlusion_win32_with_foreground_zoomed(
                m,
                primary_work(),
                Some(full),
                true,
                &[],
                BOTH
            ),
            MonitorPlaybackPolicy::PausedMaximized
        );
        assert_eq!(
            decide_occlusion_win32_with_foreground_zoomed(
                m,
                primary_work(),
                Some(full),
                true,
                &[],
                FS_ONLY
            ),
            MonitorPlaybackPolicy::Playing
        );
        assert_eq!(
            decide_occlusion_win32_with_foreground_zoomed(
                m,
                primary_work(),
                Some(full),
                false,
                &[],
                BOTH
            ),
            MonitorPlaybackPolicy::PausedFullscreen
        );
    }

    #[test]
    fn zoomed_foreground_does_not_suppress_separate_fullscreen_window() {
        let m = primary();
        let full = primary();
        // Snapshot: zoomed foreground (maximized, focus elsewhere) + a separate
        // non-zoomed whole-monitor window on this monitor -> fullscreen wins.
        let snapshot = WindowSnapshot {
            foreground: Some(full),
            foreground_zoomed: true,
            windows: vec![SnapshotWindow {
                rect: full,
                zoomed: false,
            }],
        };
        assert_eq!(
            decide_occlusion_snapshot(m, primary_work(), &snapshot, BOTH),
            MonitorPlaybackPolicy::PausedFullscreen
        );
        // Zoom-aware pure decision: same independence for the window scan.
        assert_eq!(
            decide_occlusion_win32_with_foreground_zoomed(
                m,
                primary_work(),
                Some(full),
                true,
                &snapshot.windows,
                BOTH
            ),
            MonitorPlaybackPolicy::PausedFullscreen
        );
        // And a non-zoomed whole-monitor window alone (no foreground) counts
        // in the pure zoom-aware decision too, not only in the snapshot one.
        assert_eq!(
            decide_occlusion_win32_with_foreground_zoomed(
                m,
                primary_work(),
                None,
                false,
                &snapshot.windows,
                BOTH
            ),
            MonitorPlaybackPolicy::PausedFullscreen
        );
    }

    #[test]
    fn zoomed_foreground_maximized_uses_work_area_coverage_not_monitor_cover() {
        let m = primary();
        let work = primary_work();
        // Maximized rect stopping 32px short of the monitor's bottom edge
        // (taskbar partially showing): covers >=92% of the work area but does
        // NOT cover the whole monitor.
        let maximized = ScreenRect::from_ltrb(-8.0, -8.0, 1928.0, 1048.0);
        assert!(!maximized.covers(&m));
        let snapshot = WindowSnapshot {
            foreground: Some(maximized),
            foreground_zoomed: true,
            windows: Vec::new(),
        };
        assert_eq!(
            decide_occlusion_snapshot(m, work, &snapshot, BOTH),
            MonitorPlaybackPolicy::PausedMaximized
        );
        assert_eq!(
            decide_occlusion_win32_with_foreground_zoomed(
                m,
                work,
                Some(maximized),
                true,
                &[],
                BOTH
            ),
            MonitorPlaybackPolicy::PausedMaximized
        );
        // Below the 92% work-area threshold a zoomed foreground is neither.
        let small_zoomed = ScreenRect::new(0.0, 0.0, 960.0, 1040.0);
        let snapshot = WindowSnapshot {
            foreground: Some(small_zoomed),
            foreground_zoomed: true,
            windows: Vec::new(),
        };
        assert_eq!(
            decide_occlusion_snapshot(m, work, &snapshot, BOTH),
            MonitorPlaybackPolicy::Playing
        );
    }

    #[test]
    fn unzoomed_foreground_maximized_matches_duplicated_window() {
        const MAX_ONLY: OcclusionPrefs = OcclusionPrefs {
            pause_on_fullscreen: false,
            pause_on_maximized: true,
        };
        let m = primary();
        let work = primary_work();
        // >=92% of the work area but NOT covering the whole monitor (the
        // rect stops 32px short of the bottom edge, taskbar showing).
        let maximized = ScreenRect::from_ltrb(-8.0, -8.0, 1928.0, 1048.0);
        assert!(!maximized.covers(&m));
        // Foreground-only (rect absent from the windows list) must agree
        // with the same rect duplicated in the windows list, in the pure
        // (unzoomed-wrapper) and snapshot decisions alike.
        assert_eq!(
            decide_occlusion_win32(m, work, Some(maximized), &[], BOTH),
            MonitorPlaybackPolicy::PausedMaximized
        );
        assert_eq!(
            decide_occlusion_win32(m, work, Some(maximized), &[maximized], BOTH),
            MonitorPlaybackPolicy::PausedMaximized
        );
        assert_eq!(
            decide_occlusion_win32_with_foreground_zoomed(
                m,
                work,
                Some(maximized),
                false,
                &[],
                BOTH
            ),
            MonitorPlaybackPolicy::PausedMaximized
        );
        let snapshot = WindowSnapshot {
            foreground: Some(maximized),
            foreground_zoomed: false,
            windows: Vec::new(),
        };
        assert_eq!(
            decide_occlusion_snapshot(m, work, &snapshot, BOTH),
            MonitorPlaybackPolicy::PausedMaximized
        );
        assert_eq!(
            decide_occlusion_snapshot(m, work, &snapshot, MAX_ONLY),
            MonitorPlaybackPolicy::PausedMaximized
        );
        // The maximized pref still gates it, and the 92% threshold still
        // applies to a foreground-only rect.
        assert_eq!(
            decide_occlusion_win32(m, work, Some(maximized), &[], FS_ONLY),
            MonitorPlaybackPolicy::Playing
        );
        let w91 = ScreenRect::new(0.0, 0.0, 1920.0 * 0.91, 1040.0);
        assert_eq!(
            decide_occlusion_win32(m, work, Some(w91), &[], BOTH),
            MonitorPlaybackPolicy::Playing
        );
        // A maximized rect on another monitor does not pause this one.
        assert_eq!(
            decide_occlusion_win32(secondary(), secondary(), Some(maximized), &[], BOTH),
            MonitorPlaybackPolicy::Playing
        );
        // An unzoomed foreground covering the whole monitor stays
        // fullscreen-class: fullscreen under BOTH, neither (not maximized)
        // under MAX_ONLY — same exclusion as a normal window.
        let full = primary();
        assert_eq!(
            decide_occlusion_win32(m, work, Some(full), &[], BOTH),
            MonitorPlaybackPolicy::PausedFullscreen
        );
        assert_eq!(
            decide_occlusion_win32(m, work, Some(full), &[], MAX_ONLY),
            MonitorPlaybackPolicy::Playing
        );
        let snapshot = WindowSnapshot {
            foreground: Some(full),
            foreground_zoomed: false,
            windows: Vec::new(),
        };
        assert_eq!(
            decide_occlusion_snapshot(m, work, &snapshot, MAX_ONLY),
            MonitorPlaybackPolicy::Playing
        );
    }

    #[test]
    fn fully_transparent_layered_windows_are_ignored() {
        const LAYERED: u32 = 0x0008_0000; // WS_EX_LAYERED
        const LWA_ALPHA: u32 = 0x2;
        const LWA_COLORKEY: u32 = 0x1;
        // Fully transparent layered window: ignored, like a macOS
        // alpha-0 window.
        assert!(layered_window_fully_transparent(LAYERED, LWA_ALPHA, 0));
        assert!(layered_window_fully_transparent(
            LAYERED,
            LWA_COLORKEY | LWA_ALPHA,
            0
        ));
        // Any visible alpha, a colorkey-only layered window (alpha byte
        // is not opacity), or a non-layered window does not count.
        assert!(!layered_window_fully_transparent(LAYERED, LWA_ALPHA, 1));
        assert!(!layered_window_fully_transparent(LAYERED, LWA_ALPHA, 255));
        assert!(!layered_window_fully_transparent(LAYERED, LWA_COLORKEY, 0));
        assert!(!layered_window_fully_transparent(0, LWA_ALPHA, 0));
        assert!(!layered_window_fully_transparent(LAYERED, 0, 0));
    }

    #[test]
    fn battery_policy_and_display_sleep() {
        let on_battery = SystemPowerState {
            on_battery_or_low_power: true,
            display_asleep: false,
        };
        let asleep = SystemPowerState {
            on_battery_or_low_power: false,
            display_asleep: true,
        };
        let idle = SystemPowerState::default();
        let p = MonitorPlaybackPolicy::Playing;

        assert_eq!(
            apply_system_policy(p, on_battery, BatteryPolicy::PauseAnimations),
            MonitorPlaybackPolicy::PausedBattery
        );
        assert_eq!(
            apply_system_policy(p, on_battery, BatteryPolicy::SwitchToPhoto),
            MonitorPlaybackPolicy::PausedBattery
        );
        assert_eq!(
            apply_system_policy(p, on_battery, BatteryPolicy::Continue),
            MonitorPlaybackPolicy::Playing
        );
        assert_eq!(
            apply_system_policy(p, idle, BatteryPolicy::PauseAnimations),
            MonitorPlaybackPolicy::Playing
        );
        assert_eq!(
            apply_system_policy(
                MonitorPlaybackPolicy::PausedFullscreen,
                on_battery,
                BatteryPolicy::PauseAnimations
            ),
            MonitorPlaybackPolicy::PausedFullscreen
        );
        assert_eq!(
            apply_system_policy(
                MonitorPlaybackPolicy::PausedMaximized,
                asleep,
                BatteryPolicy::Continue
            ),
            MonitorPlaybackPolicy::PausedDisplaySleep
        );
    }

    #[test]
    fn battery_policy_parsing_and_names() {
        assert_eq!(
            BatteryPolicy::from_setting("continue_playing"),
            BatteryPolicy::Continue
        );
        // Legacy spelling kept for unmigrated values.
        assert_eq!(
            BatteryPolicy::from_setting("continue"),
            BatteryPolicy::Continue
        );
        assert_eq!(
            BatteryPolicy::from_setting("switch_to_photo"),
            BatteryPolicy::SwitchToPhoto
        );
        assert_eq!(
            BatteryPolicy::from_setting("pause_animations"),
            BatteryPolicy::PauseAnimations
        );
        assert_eq!(
            BatteryPolicy::from_setting("bogus"),
            BatteryPolicy::PauseAnimations
        );
        assert_eq!(MonitorPlaybackPolicy::Playing.as_str(), "playing");
        assert_eq!(
            MonitorPlaybackPolicy::PausedDisplaySleep.as_str(),
            "paused_display_sleep"
        );
    }

    #[test]
    fn policy_monitor_reports_transitions_only() {
        let mut pm = PolicyMonitor::new();
        assert!(!pm.all_paused());
        assert_eq!(
            pm.update("A", MonitorPlaybackPolicy::Playing),
            Some(MonitorPlaybackPolicy::Playing)
        );
        assert_eq!(pm.update("A", MonitorPlaybackPolicy::Playing), None);
        assert_eq!(
            pm.update("A", MonitorPlaybackPolicy::PausedMaximized),
            Some(MonitorPlaybackPolicy::PausedMaximized)
        );
        pm.update("B", MonitorPlaybackPolicy::Playing);
        assert!(!pm.all_paused());
        pm.update("B", MonitorPlaybackPolicy::PausedFullscreen);
        assert!(pm.all_paused());
        pm.retain_monitors(["A"]);
        assert_eq!(pm.get("B"), None);
        assert_eq!(pm.get("A"), Some(MonitorPlaybackPolicy::PausedMaximized));
    }
}
