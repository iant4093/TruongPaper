//! Passive desktop cursor forwarding & click-through hit-testing.
//!
//! The wallpaper window sits behind the desktop icons and never takes focus, so the cursor is
//! polled and normalized to `[0, 1]` monitor-local coordinates (top-left origin) for
//! `g_PointerPosition`, SceneScript `cursorMove` / `cursorDown` and Web wallpapers.

use crate::geometry::ScreenRect;

/// Normalizes a point in a top-left-origin space (Win32 virtual screen / Quartz) to `[0, 1]`
/// coordinates local to `monitor`. Returns `None` when the point is outside the monitor
/// (half-open bounds, so adjacent monitors never both claim a point).
pub fn normalize_point_top_left(px: f64, py: f64, monitor: ScreenRect) -> Option<(f32, f32)> {
    if !monitor.contains_half_open(px, py) {
        return None;
    }
    let norm_x = ((px - monitor.x) / monitor.width.max(1.0)) as f32;
    let norm_y = ((py - monitor.y) / monitor.height.max(1.0)) as f32;
    Some((norm_x.clamp(0.0, 1.0), norm_y.clamp(0.0, 1.0)))
}

/// Normalizes a Cocoa global point (bottom-left origin, `NSEvent.mouseLocation`) against a Cocoa
/// `NSScreen.frame` and flips Y so the result is top-down `[0, 1]`.
pub fn normalize_cocoa_point(px: f64, py: f64, cocoa_frame: ScreenRect) -> Option<(f32, f32)> {
    if !cocoa_frame.contains_half_open(px, py) {
        return None;
    }
    let norm_x = ((px - cocoa_frame.x) / cocoa_frame.width.max(1.0)) as f32;
    // Cocoa Y is bottom-up; convert to top-down [0.0, 1.0]
    let norm_y = (1.0 - (py - cocoa_frame.y) / cocoa_frame.height.max(1.0)) as f32;
    Some((norm_x.clamp(0.0, 1.0), norm_y.clamp(0.0, 1.0)))
}

/// Converts a Cocoa global point to Quartz global coordinates ((0,0) = top-left of the primary
/// display). `primary_screen_height` is `NSScreen.screens[0].frame.size.height`.
pub fn cocoa_point_to_quartz(px: f64, py: f64, primary_screen_height: f64) -> (f64, f64) {
    (px, primary_screen_height - py)
}

/// Converts a Cocoa `NSScreen.frame` (bottom-left origin) into the equivalent Quartz rect, which
/// is the space `CGWindowListCopyWindowInfo` reports `kCGWindowBounds` in.
pub fn cocoa_rect_to_quartz(cocoa_frame: ScreenRect, primary_screen_height: f64) -> ScreenRect {
    ScreenRect::new(
        cocoa_frame.x,
        primary_screen_height - (cocoa_frame.y + cocoa_frame.height),
        cocoa_frame.width,
        cocoa_frame.height,
    )
}

/// `true` when any of `window_rects` covers the point (closed bounds, as in the spec).
pub fn is_point_covered_by_any(px: f64, py: f64, window_rects: &[ScreenRect]) -> bool {
    window_rects.iter().any(|r| r.contains_inclusive(px, py))
}

/// Whether `hwnd` is a fully transparent layered window (`WS_EX_LAYERED` +
/// `LWA_ALPHA` with alpha 0 — the Win32 twin of the macOS `kCGWindowAlpha
/// == 0` skip in [`query_normal_window_bounds_macos`] and of
/// `policy::is_ignored_desktop_window`'s exemption). `WindowFromPoint`
/// still returns such a window, so without this check a transparent
/// topmost overlay blocks cursor forwarding to the desktop beneath it.
///
/// # Safety
/// Calls raw Win32 APIs; `hwnd` may be any handle value.
#[cfg(target_os = "windows")]
unsafe fn window_is_fully_transparent_layered(hwnd: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetLayeredWindowAttributes, GetWindowLongPtrW, GWL_EXSTYLE,
        LAYERED_WINDOW_ATTRIBUTES_FLAGS, WS_EX_LAYERED,
    };
    if hwnd.0.is_null() {
        return false;
    }
    // SAFETY: read-only style/layered-attribute queries on `hwnd`.
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
    if ex_style & WS_EX_LAYERED.0 == 0 {
        return false;
    }
    let mut alpha: u8 = 0;
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();
    // SAFETY: `alpha`/`flags` outlive the call and are passed alongside.
    unsafe { GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)) }.is_ok()
        && crate::policy::layered_window_fully_transparent(ex_style, flags.0, alpha)
}

/// Pure cursor-skip predicate: an extended style carrying
/// `WS_EX_TRANSPARENT` (0x20, click-through) or a non-zero DWM cloaked
/// state means the window does not cover the point for cursor
/// purposes — the same non-covering treatment
/// `policy::is_ignored_desktop_window` gives those windows — as does a
/// fully transparent layered window. `WS_EX_TRANSPARENT` is the
/// unrelated click-through bit, not window alpha.
pub(crate) fn cursor_window_does_not_cover(
    ex_style: u32,
    cloaked: bool,
    fully_transparent_layered: bool,
) -> bool {
    const WS_EX_TRANSPARENT_VALUE: u32 = 0x0000_0020;
    fully_transparent_layered || (ex_style & WS_EX_TRANSPARENT_VALUE) != 0 || cloaked
}

/// Whether `hwnd` does not cover the cursor point for forwarding:
/// click-through (`WS_EX_TRANSPARENT`), DWM-cloaked, or a fully
/// transparent layered window (see [`cursor_window_does_not_cover`]).
///
/// # Safety
/// Calls raw Win32/DWM APIs; `hwnd` may be any handle value.
#[cfg(target_os = "windows")]
unsafe fn window_does_not_cover_cursor(hwnd: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWL_EXSTYLE};
    if hwnd.0.is_null() {
        return false;
    }
    // SAFETY: read-only style query on `hwnd`.
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
    let mut cloaked: u32 = 0;
    // SAFETY: `cloaked` outlives the call and is sized to the attribute.
    let is_cloaked = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
    }
    .is_ok()
        && cloaked != 0;
    cursor_window_does_not_cover(ex_style, is_cloaked, unsafe {
        window_is_fully_transparent_layered(hwnd)
    })
}

/// The top-level window the cursor effectively hovers: `hovered` itself,
/// unless its top-level root does not cover the point (a fully
/// transparent layered window, round-28; a click-through or DWM-cloaked
/// window, round-29 — the same non-covering windows
/// `policy::is_ignored_desktop_window` exempts), in which case the
/// first visible, covering window *below* it in z-order whose rect
/// contains `pt` — skipping any further transparent layered,
/// click-through, and cloaked windows the same way, so one between the
/// overlay and the desktop cannot block forwarding. A transparent
/// *child* inside an opaque root needs no skip: the ancestor walk
/// classifies by that root either way. Returns `hovered` unchanged
/// when nothing underneath qualifies, so the walk below then
/// (conservatively) reports not-desktop.
///
/// # Safety
/// Calls raw Win32 APIs; handles come from `WindowFromPoint` /
/// `GetWindow(GW_HWNDNEXT)` z-order queries.
#[cfg(target_os = "windows")]
unsafe fn effective_hovered_window(
    hovered: windows::Win32::Foundation::HWND,
    pt: windows::Win32::Foundation::POINT,
) -> windows::Win32::Foundation::HWND {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindow, GetWindowRect, IsWindowVisible, GW_HWNDNEXT,
    };
    if hovered.0.is_null() {
        return hovered;
    }
    // Top-level root of the hovered chain (true parents only, so an owned
    // popup's owner is never mistaken for its root).
    let mut root = hovered;
    for _ in 0..32 {
        match crate::win_desktop::true_window_parent(root) {
            Some(parent) if !parent.0.is_null() && parent != root => root = parent,
            _ => break,
        }
    }
    if !window_does_not_cover_cursor(root) {
        return hovered;
    }
    // Skip the non-covering root (and any transparent layered /
    // click-through / cloaked windows below it): walk the top-level
    // z-order downward from `root`.
    let mut cur = match GetWindow(root, GW_HWNDNEXT) {
        Ok(next) => next,
        Err(_) => return hovered,
    };
    // Sibling-walk magnitude (round-50): the top-level z-order chain is
    // a `GW_HWNDNEXT` sibling walk like the desktop-layer walks, so it
    // gets the same generous bound instead of stopping after 512
    // unrelated top-level windows on a busy desktop.
    for _ in 0..crate::win_desktop::MAX_SIBLING_WALK {
        if cur.0.is_null() {
            return hovered;
        }
        if !window_does_not_cover_cursor(cur) && IsWindowVisible(cur).as_bool() {
            let mut rect = RECT::default();
            if GetWindowRect(cur, &mut rect).is_ok()
                && pt.x >= rect.left
                && pt.x < rect.right
                && pt.y >= rect.top
                && pt.y < rect.bottom
            {
                return cur;
            }
        }
        match GetWindow(cur, GW_HWNDNEXT) {
            Ok(next) if !next.0.is_null() && next != cur => cur = next,
            _ => return hovered,
        }
    }
    hovered
}

/// Windows: returns `(norm_x, norm_y, is_desktop_visible_under_cursor)` for the monitor that
/// contains the cursor, or `None` if the cursor is on another monitor.
///
/// # Safety
/// Calls raw Win32 APIs; call from a thread with a Win32 message context, passing handles
/// obtained from [`setup_desktop_layer`](crate::win_desktop::setup_desktop_layer).
#[cfg(target_os = "windows")]
pub unsafe fn poll_desktop_cursor_win32(
    monitor_bounds: windows::Win32::Foundation::RECT,
    desktop: &crate::win_desktop::DesktopHandles,
) -> Option<(f32, f32, bool)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, WindowFromPoint};

    let mut pt = POINT::default();
    GetCursorPos(&mut pt).ok()?;

    let monitor = ScreenRect::from_ltrb(
        monitor_bounds.left as f64,
        monitor_bounds.top as f64,
        monitor_bounds.right as f64,
        monitor_bounds.bottom as f64,
    );
    let (norm_x, norm_y) = normalize_point_top_left(pt.x as f64, pt.y as f64, monitor)?;

    // A fully transparent layered topmost window does not cover the
    // cursor (see `effective_hovered_window`): skip it to the window
    // beneath before classifying, so it cannot block desktop forwarding.
    let hovered_hwnd = effective_hovered_window(WindowFromPoint(pt), pt);
    // `WindowFromPoint` returns the deepest child: over the desktop that is the icon list view
    // (`SysListView32`) inside *that monitor's* `SHELLDLL_DefView` (each monitor has its own
    // under its WorkerW), or our wallpaper surface child. Walking ancestors and matching by
    // class (plus the cached handles) recognizes every monitor's desktop, not just the
    // primary's cached DefView.
    let is_desktop_visible_under_cursor = {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetParent, GetWindowLongPtrW, GWL_STYLE, WS_CHILD,
        };
        // Walk the whole WS_CHILD ancestor chain to its root, remembering
        // whether a desktop-class window was seen along the way. A bare
        // `SHELLDLL_DefView`/`WorkerW` anywhere in the chain is not enough:
        // shell-view hosts (legacy dialogs and other windows embedding a
        // DefView) would then count as the desktop. Only a chain rooted at
        // a desktop-owned `Progman`/`WorkerW` (by class or by the cached
        // handles) is the desktop. Stop at the root/top-level window:
        // `GetParent` past a top-level window returns its *owner*, and
        // continuing into the owner chain would make owned popups of
        // ordinary apps count as desktop-visible.
        let mut cur = hovered_hwnd;
        let mut saw_desktop_class = false;
        let mut root: Option<windows::Win32::Foundation::HWND> = None;
        for _ in 0..32 {
            if cur.0.is_null() {
                break;
            }
            // Cached-handle terms validate the expected class (round-28):
            // a recycled HWND equal to a stale cached handle is an
            // unrelated window, not the desktop — handle equality alone
            // must never mark `saw_desktop_class`. Genuine desktop
            // windows are still recognized by the by-class terms.
            if crate::win_desktop::cached_desktop_handle_matches(
                cur,
                desktop.shell_dll_defview,
                "SHELLDLL_DefView",
            ) || crate::win_desktop::cached_desktop_handle_matches(
                cur,
                desktop.worker_w,
                "WorkerW",
            ) || crate::win_desktop::cached_desktop_handle_matches(
                cur,
                desktop.progman,
                "Progman",
            ) || crate::win_desktop::window_class_is(cur, "SHELLDLL_DefView")
                || crate::win_desktop::window_class_is(cur, "WorkerW")
                || crate::win_desktop::window_class_is(cur, "Progman")
            {
                saw_desktop_class = true;
            }
            // SAFETY: read-only style query on a live handle from WindowFromPoint.
            let is_child = unsafe { GetWindowLongPtrW(cur, GWL_STYLE) as u32 & WS_CHILD.0 } != 0;
            if !is_child {
                root = Some(cur);
                break;
            }
            match GetParent(cur) {
                Ok(parent) if !parent.0.is_null() && parent != cur => cur = parent,
                _ => break,
            }
        }
        let root_is_desktop = root.is_some_and(|r| {
            // Validated cached terms, as in the ancestor walk above: a
            // recycled handle equal to the stale cache is not a desktop
            // root unless its class still says so.
            crate::win_desktop::cached_desktop_handle_matches(r, desktop.progman, "Progman")
                || crate::win_desktop::cached_desktop_handle_matches(r, desktop.worker_w, "WorkerW")
                || crate::win_desktop::window_class_is(r, "Progman")
                || crate::win_desktop::window_class_is(r, "WorkerW")
        });
        saw_desktop_class && root_is_desktop
    };

    Some((norm_x, norm_y, is_desktop_visible_under_cursor))
}

/// macOS desktop left-button certainty (round-38): `Some(true)` only
/// when the button is held AND no normal app window covers the point;
/// `Some(false)` when the button is not held (certain regardless of
/// coverage); `None` (unknown sample) when the button is held but
/// coverage is `Some(true)` or unknown (`None`) — a covered/unknown
/// held button must never be reported as a release, which the consumer
/// would turn into Up+Click crossing into the covering app. Returning
/// `None` makes the consumer emit Up only (Windows parity).
#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_desktop_left_pressed(pressed: bool, covered: Option<bool>) -> Option<bool> {
    if !pressed {
        return Some(false);
    }
    match covered {
        Some(false) => Some(true),
        // Covered, or coverage itself unknown: button state for
        // desktop-forwarding purposes is not certain.
        _ => None,
    }
}

/// macOS: returns `(norm_x, norm_y, left_pressed)` for `screen_frame` (Cocoa coordinates), where
/// `left_pressed` is reported only when no normal app window
/// (`kCGWindowLayer == 0`) covers (the cursor point), so clicks in
/// other apps never reach the wallpaper. A covered (or
/// coverage-unknown) held button yields `None` (unknown sample) rather
/// than a conflated release — see [`macos_desktop_left_pressed`].
#[cfg(target_os = "macos")]
pub fn poll_desktop_cursor_macos(
    screen_frame: objc2_foundation::NSRect,
    primary_screen_height: f64,
) -> Option<(f32, f32, bool)> {
    use objc2_app_kit::NSEvent;

    let mouse_cocoa = NSEvent::mouseLocation();
    let frame = ScreenRect::new(
        screen_frame.origin.x,
        screen_frame.origin.y,
        screen_frame.size.width,
        screen_frame.size.height,
    );
    let (norm_x, norm_y) = normalize_cocoa_point(mouse_cocoa.x, mouse_cocoa.y, frame)?;

    let (quartz_x, quartz_y) =
        cocoa_point_to_quartz(mouse_cocoa.x, mouse_cocoa.y, primary_screen_height);

    let pressed_buttons = NSEvent::pressedMouseButtons();
    let pressed = (pressed_buttons & 1) != 0;

    // Only a held button needs the coverage query: report
    // left_pressed = true only if no normal application window
    // (kCGWindowLayer == 0) covers (quartz_x, quartz_y). Covered or
    // unknown coverage with a held button returns `None` (unknown
    // sample) via the helper — never a conflated `false` release.
    let covered = pressed.then(|| is_point_covered_by_normal_window_macos(quartz_x, quartz_y));
    let left_pressed = macos_desktop_left_pressed(pressed, covered.flatten())?;

    Some((norm_x, norm_y, left_pressed))
}

/// Sanity bound for a macOS normal-window bounds component
/// (round-49): finite but absurd magnitudes (a corrupt/hostile
/// `CFNumber` reading back `1e308`, say) are beyond any plausible
/// display geometry — a virtual desktop is at most tens of thousands
/// of points across — so a component past this generous cap is
/// rejected as an incomplete-list case (counted unknown) instead of
/// admitting a rect that covers (or misses) everything.
#[cfg(any(target_os = "macos", test))]
const MACOS_WINDOW_BOUNDS_MAX_MAGNITUDE: f64 = 1_000_000.0;

/// Whether one macOS normal-window bounds reading is plausible:
/// finite, non-degenerate (`w`/`h > 1`, as before), and every
/// component within [`MACOS_WINDOW_BOUNDS_MAX_MAGNITUDE`]. Pure so
/// the magnitude cap is testable off macOS.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_normal_window_bounds_plausible(x: f64, y: f64, w: f64, h: f64) -> bool {
    w > 1.0
        && h > 1.0
        && x.is_finite()
        && y.is_finite()
        && w.is_finite()
        && h.is_finite()
        && x.abs() <= MACOS_WINDOW_BOUNDS_MAX_MAGNITUDE
        && y.abs() <= MACOS_WINDOW_BOUNDS_MAX_MAGNITUDE
        && w <= MACOS_WINDOW_BOUNDS_MAX_MAGNITUDE
        && h <= MACOS_WINDOW_BOUNDS_MAX_MAGNITUDE
}

/// The collected bounds are `Some` (known) only when no window was
/// skipped for a missing/unreadable `kCGWindowLayer` or missing
/// bounds (round-39; layer, round-44): such a window could be an
/// on-screen layer-0 cover, so an incomplete list is UNKNOWN
/// (`None`) — consumers hold their previous decision/sample (Smart
/// Pause holds) instead of reporting "nothing covers" from a
/// partial list.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_window_list_or_unknown(
    rects: Vec<ScreenRect>,
    skipped_incomplete: usize,
) -> Option<Vec<ScreenRect>> {
    if skipped_incomplete > 0 {
        None
    } else {
        Some(rects)
    }
}

/// Bounds (Quartz, top-left origin) of every on-screen normal window (`kCGWindowLayer == 0`).
/// Uses `CGWindowListCopyWindowInfo`, never `NSWindow.occlusionState`.
///
/// `None` is UNKNOWN: a NULL return from `CGWindowListCopyWindowInfo`
/// (round-38) must never be conflated with an empty window list —
/// consumers hold their previous decision/sample instead of flapping
/// to "nothing covers" (Playing / unpressed). Likewise (round-39) a
/// list that skipped an on-screen layer-0 opaque window for missing
/// bounds is incomplete and returns `None`, as is (round-44) a list
/// that skipped a window whose `kCGWindowLayer` was missing or
/// unreadable — its layer is unknown, so it may be a layer-0 cover.
/// Likewise (round-45) a non-dictionary element, an unreadable layer
/// value, or an unreadable `kCGWindowIsOnscreen`/`kCGWindowAlpha`
/// value on a layer-0 window makes the list incomplete.
#[cfg(target_os = "macos")]
pub fn query_normal_window_bounds_macos() -> Option<Vec<ScreenRect>> {
    use core_foundation::array::CFArray;
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;
    use core_graphics::window::{
        kCGNullWindowID, kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly,
        CGWindowListCopyWindowInfo,
    };

    let mut rects = Vec::new();
    // Windows skipped because their layer was missing/unreadable
    // (round-44) or their bounds were missing/unreadable (round-39):
    // any such window makes the whole list incomplete (unknown),
    // never "known, nothing covers".
    let mut skipped_incomplete = 0usize;
    let arr_ptr = unsafe {
        CGWindowListCopyWindowInfo(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID,
        )
    };
    if arr_ptr.is_null() {
        return None;
    }
    // Element type is the untyped `CFType` (round-45): the list is
    // typed `CFDictionary` only per element below, after an
    // `instance_of` check — blindly typing the whole array as
    // dictionaries would cast any non-dict element to `CFDictionary`
    // (UB on access).
    let arr: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(arr_ptr as _) };
    let k_layer = CFString::from_static_string("kCGWindowLayer");
    let k_onscreen = CFString::from_static_string("kCGWindowIsOnscreen");
    let k_alpha = CFString::from_static_string("kCGWindowAlpha");
    let k_bounds = CFString::from_static_string("kCGWindowBounds");
    let k_x = CFString::from_static_string("X");
    let k_y = CFString::from_static_string("Y");
    let k_w = CFString::from_static_string("Width");
    let k_h = CFString::from_static_string("Height");

    for element in arr.iter() {
        // Element type-check (round-45): a non-dictionary element
        // blindly cast to `CFDictionary` would be UB on access. Its
        // layer/bounds are unknown, so it may be a layer-0 cover:
        // count it incomplete (the whole list reads unknown) instead
        // of skipping it as if known to be a non-normal window.
        // (`instance_of` type-id check — same shape as the bounds
        // check below.)
        if !element.instance_of::<CFDictionary<CFString, CFType>>() {
            skipped_incomplete += 1;
            continue;
        }
        let dict: CFDictionary<CFString, CFType> =
            unsafe { CFDictionary::wrap_under_get_rule(element.as_CFTypeRef() as _) };
        // Missing/unreadable layer (round-44): the window's layer is
        // UNKNOWN, so it may be an on-screen layer-0 cover — count it
        // incomplete (the list reads `None`) instead of silently
        // skipping it as if known to be a non-normal window.
        let Some(layer_ref) = dict.find(&k_layer) else {
            skipped_incomplete += 1;
            continue;
        };
        let Some(layer_num) = layer_ref.downcast::<CFNumber>() else {
            skipped_incomplete += 1;
            continue;
        };
        // Layer value unreadable as `i32` (round-45): `None` is NOT a
        // known non-zero layer — the layer is unknown, so it may be
        // layer 0. Only a successfully read non-zero value is a known
        // non-normal window to skip.
        match layer_num.to_i32() {
            Some(0) => {}
            Some(_) => continue,
            None => {
                skipped_incomplete += 1;
                continue;
            }
        }
        // Only windows actually ordered on screen count as covers: a
        // minimized window or one on another Space keeps stale bounds
        // in the list, and counting it would stick Smart Pause on and
        // suppress click forwarding at a point nothing is covering.
        // `kCGWindowListOptionOnScreenOnly` alone does not exclude
        // those. Per CGWindow.h the key is a CFBoolean and "if the key
        // is not present, then the window is not ordered on screen",
        // so an absent key filters out too; a numeric 0 is accepted
        // as false for the same value from number-typed listings.
        match dict.find(&k_onscreen) {
            None => continue,
            Some(onscreen_ref) => {
                if let Some(onscreen) = onscreen_ref.downcast::<CFBoolean>() {
                    if !bool::from(onscreen) {
                        continue;
                    }
                } else if let Some(onscreen) = onscreen_ref.downcast::<CFNumber>() {
                    // Unreadable numeric value (round-45): `to_i64()`
                    // `None` is unknown on-screen state, not "on
                    // screen" — incomplete like the other unreadable
                    // fields, instead of falling through as a cover.
                    match onscreen.to_i64() {
                        Some(0) => continue,
                        Some(_) => {}
                        None => {
                            skipped_incomplete += 1;
                            continue;
                        }
                    }
                } else {
                    // Present but neither boolean nor number
                    // (round-45): on-screen state is unreadable, so
                    // this layer-0 window may or may not cover —
                    // incomplete instead of silently counting it.
                    skipped_incomplete += 1;
                    continue;
                }
            }
        }
        // Fully transparent windows (alpha 0 overlays) must not count as occluding covers.
        if let Some(alpha_ref) = dict.find(&k_alpha) {
            // Unreadable/out-of-domain alpha (round-45 + round-50): a
            // present alpha that is not a readable number (non-number,
            // `to_f64()` `None`, or NaN) is unknown transparency — it
            // may be a fully transparent overlay or an opaque cover, so
            // incomplete instead of silently counting it as opaque. The
            // readable value must also lie in the alpha domain
            // (finite and `0.0..=1.0`, round-50): a negative, >1, or
            // infinite reading is likewise unknown transparency (the
            // old `!is_nan` filter counted >1/inf as opaque covers and
            // negatives as transparent skips), so the list reads
            // unknown here too.
            match alpha_ref
                .downcast::<CFNumber>()
                .and_then(|n| n.to_f64())
                .filter(|alpha| alpha.is_finite() && (0.0..=1.0).contains(alpha))
            {
                Some(alpha) if alpha <= 0.0 => continue,
                Some(_) => {}
                None => {
                    skipped_incomplete += 1;
                    continue;
                }
            }
        }
        let Some(bounds_ref) = dict.find(&k_bounds) else {
            // Reached only for an on-screen, layer-0, opaque window (the
            // filters above already passed): skipping it silently would
            // report a known list that may miss the covering window.
            skipped_incomplete += 1;
            continue;
        };
        // Type-check before treating the value as a dictionary
        // (round-44): a non-dictionary bounds value (string/number/
        // array) blindly cast to `CFDictionary` would be UB. A
        // non-dict bounds is the missing-bounds case: incomplete.
        // (`instance_of` type-id check — `CFDictionary<_, _>` has no
        // `ConcreteCFType` impl outside the untyped instantiation, so
        // `downcast` cannot name the typed dictionary directly.)
        if !bounds_ref.instance_of::<CFDictionary<CFString, CFType>>() {
            skipped_incomplete += 1;
            continue;
        }
        let bounds_dict: CFDictionary<CFString, CFType> =
            unsafe { CFDictionary::wrap_under_get_rule(bounds_ref.as_CFTypeRef() as _) };
        let get_f64 = |key: &CFString| -> Option<f64> {
            bounds_dict.find(key)?.downcast::<CFNumber>()?.to_f64()
        };
        if let (Some(x), Some(y), Some(w), Some(h)) =
            (get_f64(&k_x), get_f64(&k_y), get_f64(&k_w), get_f64(&k_h))
        {
            // Finite, plausible-magnitude bounds only (round-43, cap
            // round-49): a non-finite or absurd-magnitude finite
            // component, or a degenerate `w`/`h <= 1`, is the same
            // incomplete-list case as a missing bounds entry — counted
            // below so the list reads unknown (`None`) instead of
            // silently dropping a possible cover (or pushing an
            // infinite/absurd rect `w > 1.0` would admit).
            if macos_normal_window_bounds_plausible(x, y, w, h) {
                rects.push(ScreenRect::new(x, y, w, h));
            } else {
                skipped_incomplete += 1;
            }
        } else {
            // Bounds present but a component is missing/non-numeric:
            // the same incomplete-list case as a missing bounds entry.
            skipped_incomplete += 1;
        }
    }
    macos_window_list_or_unknown(rects, skipped_incomplete)
}

/// `Some(covered)` when the window list is known, `None` when it is
/// unknown (see [`query_normal_window_bounds_macos`] round-38).
#[cfg(target_os = "macos")]
fn is_point_covered_by_normal_window_macos(quartz_x: f64, quartz_y: f64) -> Option<bool> {
    query_normal_window_bounds_macos()
        .map(|rects| is_point_covered_by_any(quartz_x, quartz_y, &rects))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_style_normalization_is_monitor_local() {
        // Secondary monitor to the right of a 1920x1080 primary.
        let m = ScreenRect::from_ltrb(1920.0, 0.0, 4480.0, 1440.0);
        assert_eq!(normalize_point_top_left(1920.0, 0.0, m), Some((0.0, 0.0)));
        assert_eq!(normalize_point_top_left(3200.0, 720.0, m), Some((0.5, 0.5)));
        assert_eq!(normalize_point_top_left(1919.0, 10.0, m), None);
        // Right/bottom edges are exclusive.
        assert_eq!(normalize_point_top_left(4480.0, 10.0, m), None);
        assert_eq!(normalize_point_top_left(10.0, 1440.0, m), None);
        // Monitors left of / above the primary have negative origins.
        let left = ScreenRect::from_ltrb(-1280.0, -200.0, 0.0, 824.0);
        assert_eq!(
            normalize_point_top_left(-640.0, 312.0, left),
            Some((0.5, 0.5))
        );
    }

    #[test]
    fn cocoa_bottom_left_is_flipped_to_top_down() {
        let frame = ScreenRect::new(0.0, 0.0, 1000.0, 500.0);
        // Cocoa y=0 is the bottom edge -> normalized y = 1.0 (bottom).
        assert_eq!(normalize_cocoa_point(0.0, 0.0, frame), Some((0.0, 1.0)));
        assert_eq!(
            normalize_cocoa_point(250.0, 375.0, frame),
            Some((0.25, 0.25))
        );
        assert_eq!(normalize_cocoa_point(1000.0, 10.0, frame), None);

        // Secondary display stacked above the primary (Cocoa y grows upward).
        let above = ScreenRect::new(0.0, 500.0, 800.0, 400.0);
        assert_eq!(
            normalize_cocoa_point(400.0, 800.0, above),
            Some((0.5, 0.25))
        );
        assert_eq!(normalize_cocoa_point(400.0, 499.0, above), None);
    }

    #[test]
    fn cocoa_to_quartz_conversion() {
        assert_eq!(cocoa_point_to_quartz(100.0, 0.0, 1080.0), (100.0, 1080.0));
        assert_eq!(cocoa_point_to_quartz(100.0, 1080.0, 1080.0), (100.0, 0.0));

        // Primary 1920x1080; secondary 1280x1024 above it in Cocoa space.
        let secondary = ScreenRect::new(0.0, 1080.0, 1280.0, 1024.0);
        assert_eq!(
            cocoa_rect_to_quartz(secondary, 1080.0),
            ScreenRect::new(0.0, -1024.0, 1280.0, 1024.0)
        );
        let primary = ScreenRect::new(0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(cocoa_rect_to_quartz(primary, 1080.0), primary);
    }

    #[test]
    fn cursor_skip_covers_click_through_and_cloaked_windows() {
        // Opaque, visible, uncloaked: covers the point.
        assert!(!cursor_window_does_not_cover(0, false, false));
        // Fully transparent layered (alpha 0): does not cover.
        assert!(cursor_window_does_not_cover(0, false, true));
        // WS_EX_TRANSPARENT (0x20) click-through: does not cover, even
        // with other extended-style bits set.
        assert!(cursor_window_does_not_cover(0x20, false, false));
        assert!(cursor_window_does_not_cover(0x80000 | 0x20, false, false));
        // DWM-cloaked (suspended/other-desktop): does not cover.
        assert!(cursor_window_does_not_cover(0, true, false));
        // WS_EX_LAYERED alone (0x80000) is not transparency.
        assert!(!cursor_window_does_not_cover(0x80000, false, false));
    }

    #[test]
    fn macos_held_button_is_unknown_when_covered_or_coverage_unknown() {
        // Held + uncovered: certain press.
        assert_eq!(macos_desktop_left_pressed(true, Some(false)), Some(true));
        // Held + covered: unknown sample, never a conflated release
        // (round-38) — the consumer emits Up only, no spurious Click.
        assert_eq!(macos_desktop_left_pressed(true, Some(true)), None);
        // Held + unknown window list: likewise unknown.
        assert_eq!(macos_desktop_left_pressed(true, None), None);
        // Not held: certain release whatever coverage says.
        assert_eq!(macos_desktop_left_pressed(false, Some(true)), Some(false));
        assert_eq!(macos_desktop_left_pressed(false, Some(false)), Some(false));
        assert_eq!(macos_desktop_left_pressed(false, None), Some(false));
    }

    #[test]
    fn macos_window_list_with_skipped_missing_bounds_is_unknown() {
        let rects = vec![ScreenRect::new(0.0, 0.0, 100.0, 100.0)];
        // Complete list: known, rects handed through unchanged.
        assert_eq!(macos_window_list_or_unknown(rects.clone(), 0), Some(rects));
        assert_eq!(macos_window_list_or_unknown(vec![], 0), Some(vec![]));
        // Any on-screen layer-0 opaque window skipped for missing
        // bounds: the list is incomplete — unknown, never "nothing
        // covers" (round-39), even when other rects were collected.
        assert_eq!(macos_window_list_or_unknown(vec![], 1), None);
        let some_rects = vec![ScreenRect::new(0.0, 0.0, 100.0, 100.0)];
        assert_eq!(macos_window_list_or_unknown(some_rects, 2), None);
    }

    #[test]
    fn macos_normal_window_bounds_reject_absurd_magnitudes() {
        // Ordinary and generously large window geometry passes.
        assert!(macos_normal_window_bounds_plausible(
            0.0, 0.0, 1920.0, 1080.0
        ));
        assert!(macos_normal_window_bounds_plausible(
            -20_000.0, -10_000.0, 30_000.0, 20_000.0
        ));
        assert!(macos_normal_window_bounds_plausible(
            1_000_000.0,
            -1_000_000.0,
            1_000_000.0,
            1_000_000.0
        ));
        // Absurd finite magnitudes (round-49) are rejected in every
        // component, however finite they are.
        assert!(!macos_normal_window_bounds_plausible(
            1e308, 0.0, 100.0, 100.0
        ));
        assert!(!macos_normal_window_bounds_plausible(
            0.0, -1e12, 100.0, 100.0
        ));
        assert!(!macos_normal_window_bounds_plausible(
            0.0,
            0.0,
            2_000_000.0,
            100.0
        ));
        assert!(!macos_normal_window_bounds_plausible(
            0.0,
            0.0,
            100.0,
            1_000_001.0
        ));
        // Non-finite and degenerate readings stay rejected (round-43).
        assert!(!macos_normal_window_bounds_plausible(
            f64::NAN,
            0.0,
            100.0,
            100.0
        ));
        assert!(!macos_normal_window_bounds_plausible(
            0.0,
            0.0,
            f64::INFINITY,
            100.0
        ));
        assert!(!macos_normal_window_bounds_plausible(0.0, 0.0, 1.0, 100.0));
        assert!(!macos_normal_window_bounds_plausible(0.0, 0.0, 100.0, 0.0));
    }

    #[test]
    fn covered_point_detection() {
        let rects = [
            ScreenRect::new(0.0, 0.0, 100.0, 100.0),
            ScreenRect::new(500.0, 500.0, 50.0, 50.0),
        ];
        assert!(is_point_covered_by_any(100.0, 100.0, &rects));
        assert!(is_point_covered_by_any(525.0, 525.0, &rects));
        assert!(!is_point_covered_by_any(300.0, 300.0, &rects));
        assert!(!is_point_covered_by_any(1.0, 1.0, &[]));
    }
}
