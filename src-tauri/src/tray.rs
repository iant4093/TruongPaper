// src-tauri/src/tray.rs
use std::sync::atomic::{AtomicU64, Ordering};
use tauri::{
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Listener, Manager, PhysicalPosition, PhysicalSize, Position, Rect, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder, WindowEvent,
};

const POPOVER_LABEL: &str = "tray-popover";
/// A hidden popover is closed after this long, so its web view does not hold memory while
/// nobody uses it. The next tray click builds it again.
const POPOVER_IDLE_CLOSE: std::time::Duration = std::time::Duration::from_secs(60);
/// Bumped every time the popover is shown; a pending close only runs if it did not change.
static POPOVER_SHOWN: AtomicU64 = AtomicU64::new(0);

/// When the popover last hid because it lost focus (see `toggle_tray_popover`).
static LAST_BLUR_HIDE: parking_lot::Mutex<Option<std::time::Instant>> =
    parking_lot::Mutex::new(None);

/// When the popover was last shown, and how often it has taken its focus back since.
static LAST_SHOW: parking_lot::Mutex<Option<(std::time::Instant, u32)>> =
    parking_lot::Mutex::new(None);

/// The last tray-icon press's button and time. A right-button press opens the
/// tray context menu, whose appearance blurs the popover: that blur must not
/// be "reclaimed" (see `blur_from_tray_context_menu`), however soon after the
/// popover showed it lands.
static LAST_TRAY_DOWN: parking_lot::Mutex<Option<(MouseButton, std::time::Instant)>> =
    parking_lot::Mutex::new(None);

/// On Windows, opening the popover from the hidden-icons flyout hands the focus back to the
/// taskbar as that flyout closes, a moment after the popover appeared. A focus loss this soon
/// after showing is that, not the user clicking away, so the popover takes the focus back.
const SHOW_FOCUS_GRACE: std::time::Duration = std::time::Duration::from_millis(700);
const SHOW_FOCUS_RETRIES: u32 = 3;

/// A left `Down` and its `Up` must land within this window to count as one tray click.
const CLICK_PAIR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Down/Up pairing for tray clicks: a release only toggles when it completes a press that
/// started on the icon, so dragging in from elsewhere and letting go over the tray (or a
/// stray release event) cannot open/close the popover. Platforms whose tray backend only
/// ever sends `Up` (Linux/ksni) have no `Down` to pair with: until the first `Down` has been
/// seen, a bare `Up` is accepted.
#[derive(Default)]
struct TrayClickPairing {
    pending: Option<(std::time::Instant, IRect)>,
    seen_down: bool,
    /// When the press behind the most recently completed click went down.
    last_completed_down: Option<std::time::Instant>,
}

impl TrayClickPairing {
    fn on_down(&mut self, now: std::time::Instant, rect: IRect) {
        self.pending = Some((now, rect));
        self.seen_down = true;
    }

    /// `true` when this `Up` completes the pending `Down` (consuming it either way).
    /// `up_cursor` is the release's cursor position, supplied only on macOS:
    /// there the backend reports the same icon rect for `Down` and `Up`
    /// regardless of where the cursor was released, so rect pairing alone
    /// pairs a press dragged off the icon and let go elsewhere. On macOS the
    /// cursor is therefore *required* and must lie inside the icon rect — a
    /// missing cursor fails closed there instead of pairing on rects alone;
    /// other platforms supply no cursor and keep rect pairing.
    fn on_up(
        &mut self,
        now: std::time::Instant,
        rect: IRect,
        up_cursor: Option<(f64, f64)>,
    ) -> bool {
        let Some((at, down_rect)) = self.pending.take() else {
            // Bare `Up` with no press ever seen: only Up-only backends (Linux/ksni)
            // produce those legitimately. On platforms whose backend sends `Down`
            // (macOS/Windows) a bare release is a drag-in/stray release — reject it.
            return cfg!(target_os = "linux") && !self.seen_down;
        };
        let cursor_inside = if cfg!(target_os = "macos") {
            up_cursor.is_some_and(|point| tray_point_inside_rect(point, rect))
        } else {
            up_cursor.is_none_or(|point| tray_point_inside_rect(point, rect))
        };
        let paired = now.duration_since(at) <= CLICK_PAIR_TIMEOUT
            && tray_rects_close(down_rect, rect)
            && cursor_inside;
        if paired {
            self.last_completed_down = Some(at);
        }
        paired
    }

    /// Press time of the click completed by the last paired `Up`, if any.
    fn paired_down_at(&self) -> Option<std::time::Instant> {
        self.last_completed_down
    }
}

/// Whether a blur-hide must suppress the toggle this click is about to perform. With a
/// paired press the blur only counts when it happened *after* that press went down (the
/// press blurred the popover, then its release arrives); a blur from an unrelated focus
/// loss just before the press must not swallow a genuine tray click. The paired case has
/// no recency-to-`Up` bound: a slow press (down, blur, a long hold, then up — also capped
/// by `CLICK_PAIR_TIMEOUT`) is still the press that caused the blur however late the
/// release lands. Without a paired press (Up-only backends) the fixed recency window is
/// all there is.
fn blur_suppresses_toggle(
    blur_at: std::time::Instant,
    paired_down: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    match paired_down {
        Some(down) => blur_at >= down,
        None => now.saturating_duration_since(blur_at) < std::time::Duration::from_millis(300),
    }
}

static CLICK_PAIRING: parking_lot::Mutex<TrayClickPairing> =
    parking_lot::Mutex::new(TrayClickPairing {
        pending: None,
        seen_down: false,
        last_completed_down: None,
    });

/// Whether a cursor point lies inside a tray-icon rect (left/top inclusive,
/// right/bottom exclusive, like [`PhysicalMonitor::contains`]). Pure; unit tested.
fn tray_point_inside_rect(point: (f64, f64), rect: IRect) -> bool {
    point.0 >= rect.x && point.0 < rect.right() && point.1 >= rect.y && point.1 < rect.bottom()
}

/// `true` when two tray-icon rects describe the same icon (overlap allowing a few px of
/// DPI rounding between the press and release reports).
fn tray_rects_close(a: IRect, b: IRect) -> bool {
    let slack = 4.0;
    a.x - slack <= b.right()
        && b.x - slack <= a.right()
        && a.y - slack <= b.bottom()
        && b.y - slack <= a.bottom()
}

/// Flips a tray rect's Y origin from top-left-origin space into CG space
/// (bottom-left origin, y up) on macOS: `main_height - origin_y - height`,
/// in whatever scaled units the rect and the main display height share.
/// Pure; unit tested.
fn macos_flip_tray_y(origin_y: f64, height: f64, main_height: f64) -> f64 {
    main_height - origin_y - height
}

/// Converts a macOS CG-space rect (tao's monitor `position`/`size`: bottom-left
/// origin, y up) into top-left space (y down from the primary display's top),
/// flipping Y by the primary display's height. `primary_height` must be in
/// the same units as the rect (physical pixels at the rect's own scale).
/// Pure; unit tested.
fn macos_cg_rect_to_top_left(rect: IRect, primary_height: f64) -> IRect {
    IRect::new(
        rect.x,
        macos_flip_tray_y(rect.y, rect.h, primary_height),
        rect.w,
        rect.h,
    )
}

/// Converts a macOS CG-space *work-area* rect to top-left space, accounting
/// for the wry insets: tauri-runtime-wry reports the work area's CG
/// `position.y` as the monitor's CG y plus the *top* inset (the screen-
/// frame top minus the visible-frame top — the menu-bar height), not as
/// the true visible frame's CG bottom, and the reported height excludes
/// *both* insets (`monitor_h - top_inset - bottom_inset`). In top-left
/// space the work top is therefore exactly the monitor's top-left top
/// plus the top inset — equivalently its bottom lands at the monitor's
/// top-left bottom minus the bottom inset. (Adding the top inset to a
/// plain flip of the reported y instead overshoots by the bottom inset
/// whenever a bottom Dock is present: the plain flip already lands the
/// top at monitor_top + bottom_inset, because the reported height
/// excludes the bottom inset the reported y never accounted for.)
/// Pure; unit tested.
fn macos_cg_work_rect_to_top_left(work: IRect, monitor_cg: IRect, primary_height: f64) -> IRect {
    let top_inset = work.y - monitor_cg.y;
    let monitor_top = macos_flip_tray_y(monitor_cg.y, monitor_cg.h, primary_height);
    IRect::new(work.x, monitor_top + top_inset, work.w, work.h)
}

/// The tray rect as raw numbers (physical or logical, whichever the platform reported).
/// Both halves of a click come from the same backend, so unit consistency within a pair is
/// all the pairing check needs.
fn tray_rect_raw(rect: &Rect) -> IRect {
    let (x, y) = match rect.position {
        Position::Physical(p) => (p.x as f64, p.y as f64),
        Position::Logical(l) => (l.x, l.y),
    };
    let (w, h) = match rect.size {
        tauri::Size::Physical(s) => (s.width as f64, s.height as f64),
        tauri::Size::Logical(l) => (l.width, l.height),
    };
    IRect::new(x, y, w, h)
}

/// The tray rect with the ksni zero-rect substitution applied: backends that report a
/// zero size (ksni may report a zero/default rect) anchor the rect at the event's own
/// position instead. Applied to both halves of a click so `Down`/`Up` pairing and the
/// popover anchor compare the same rect.
///
/// The event position from ksni's SNI `Activate` is in *logical* coordinates
/// (Qt/GDK report logical points), while every consumer below works in
/// physical pixels: convert it through the picked display's scale (Linux
/// only — other backends report physical positions already).
fn tray_rect_or_position(
    rect: &Rect,
    position: PhysicalPosition<f64>,
    monitors: &[PhysicalMonitor],
) -> Rect {
    let raw = tray_rect_raw(rect);
    if raw.w == 0.0 && raw.h == 0.0 {
        #[cfg(target_os = "linux")]
        let (px, py) = match logical_point_pick(position.x, position.y, monitors) {
            Some((point, _scale)) => (point.0.round() as i32, point.1.round() as i32),
            None => (position.x.round() as i32, position.y.round() as i32),
        };
        #[cfg(not(target_os = "linux"))]
        let (px, py) = (position.x.round() as i32, position.y.round() as i32);
        let _ = monitors;
        Rect {
            position: Position::Physical(PhysicalPosition::new(px, py)),
            size: rect.size,
        }
    } else {
        Rect {
            position: rect.position,
            size: rect.size,
        }
    }
}

/// Every connected display in physical pixels (see [`PhysicalMonitor`]).
fn collect_physical_monitors(app: &AppHandle) -> Vec<PhysicalMonitor> {
    app.available_monitors()
        .map(|list| {
            list.iter()
                .map(|m| {
                    let p = m.position();
                    let s = m.size();
                    PhysicalMonitor {
                        x: p.x as f64,
                        y: p.y as f64,
                        w: s.width as f64,
                        h: s.height as f64,
                        scale: m.scale_factor(),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One connected display in physical pixels, for locating the tray icon.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PhysicalMonitor {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    scale: f64,
}

impl PhysicalMonitor {
    fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// Converts a logical point into physical pixels by trying each display's scale and keeping
/// the conversion that lands inside that display. (Scaling by the popover's own factor — the
/// old fallback — picks the wrong point whenever the popover was last shown on a display
/// with a different scaling.)
#[allow(dead_code)] // exercised by tests; production uses `logical_point_pick`
fn logical_point_to_physical(lx: f64, ly: f64, monitors: &[PhysicalMonitor]) -> Option<(f64, f64)> {
    logical_point_pick(lx, ly, monitors).map(|(point, _)| point)
}

/// Like [`logical_point_to_physical`], also returning the picked display's
/// scale, so a caller converting a whole rect (origin + size + center) can
/// use one consistent scale from the single pick instead of re-picking (and
/// possibly disagreeing) per component.
fn logical_point_pick(lx: f64, ly: f64, monitors: &[PhysicalMonitor]) -> Option<((f64, f64), f64)> {
    // Scale-consistent pick, like `scale_consistent_monitor_for_point`: every
    // candidate whose scaled point lands inside it is scored by the logical
    // point's normalized distance to that candidate's logical center (then
    // smallest logical area), instead of first-match — a point scaled by a
    // smaller display's factor can land inside that display too, and list
    // order (primary-first) would keep the wrong conversion.
    let mut best: Option<((f64, f64), f64, f64, f64)> = None;
    for m in monitors {
        let scale = if m.scale > 0.0 { m.scale } else { 1.0 };
        let (x, y) = (lx * scale, ly * scale);
        if !m.contains(x, y) {
            continue;
        }
        let (bw, bh) = (m.w / scale, m.h / scale);
        let dx = (lx - (m.x / scale + bw / 2.0)) / (bw / 2.0).max(f64::MIN_POSITIVE);
        let dy = (ly - (m.y / scale + bh / 2.0)) / (bh / 2.0).max(f64::MIN_POSITIVE);
        let center_distance = (dx * dx + dy * dy).sqrt();
        let area = bw * bh;
        let better = match best {
            None => true,
            Some((_, best_distance, best_area, _)) => {
                center_distance < best_distance
                    || (center_distance == best_distance && area < best_area)
            }
        };
        if better {
            best = Some(((x, y), center_distance, area, scale));
        }
    }
    best.map(|(point, _, _, scale)| (point, scale))
}

/// The collected monitor a physical point sits on, scale-consistently where
/// rects are per-monitor-scaled and can overlap (non-Windows; see
/// [`scale_consistent_monitor_for_point`]). Windows compares physical rects
/// natively and they do not overlap, so first-match is exact there.
fn physical_monitor_for_point<'a>(
    monitors: &'a [PhysicalMonitor],
    x: f64,
    y: f64,
) -> Option<&'a PhysicalMonitor> {
    #[cfg(target_os = "windows")]
    {
        monitors.iter().find(|m| m.contains(x, y))
    }
    #[cfg(not(target_os = "windows"))]
    {
        scale_consistent_monitor_for_point(monitors, x, y)
    }
}

/// The collected monitor whose rect contains a physical point, scale-consistently
/// (macOS and Linux; Windows compares physical rects natively). Verified against the
/// vendored tao 0.37.2 impls: on macOS `size()` is
/// `PhysicalSize::from_logical(pixels_wide/pixels_high, scale)` and `position()` is
/// `PhysicalPosition::from_logical(CGDisplayBounds.origin, scale)`; on Linux both are
/// the GDK geometry converted with that display's scale. Either way the collected
/// rects are per-monitor-scaled and can overlap (a 1× display beside a 2× display
/// sits inside the 2× display's scaled rect), so first-match in physical space
/// picks the wrong scale whenever rects overlap.
///
/// Convert the center per candidate (divide by that candidate's scale) and require
/// the candidate's logical rect — its bounds divided by the same scale — to contain
/// that logical point. Note this containment alone algebraically reduces to physical
/// containment and can match a smaller adjacent display too: a point on the larger
/// display at logical x, scaled by the smaller display's factor, can land inside
/// the smaller one's logical rect. Tie-break among matches by the actual logical
/// containment distance — normalized distance from the logical point to the
/// candidate's logical center (so a spurious near-corner match on the smaller
/// display loses to a central match on the owning one) — then smallest logical
/// area; remaining ties keep list order, which is primary-first. Residual
/// ambiguity remains when a point sits near a corner in every candidate — no
/// per-candidate conversion of a single physical point can fully determine the
/// owning display in that case.
#[cfg(not(target_os = "windows"))]
fn scale_consistent_monitor_for_point<'a>(
    monitors: &'a [PhysicalMonitor],
    cx: f64,
    cy: f64,
) -> Option<&'a PhysicalMonitor> {
    let mut best: Option<(&PhysicalMonitor, f64, f64)> = None;
    for m in monitors {
        let scale = if m.scale > 0.0 { m.scale } else { 1.0 };
        let (lx, ly) = (cx / scale, cy / scale);
        let (bx, by, bw, bh) = (m.x / scale, m.y / scale, m.w / scale, m.h / scale);
        if !(lx >= bx && lx < bx + bw && ly >= by && ly < by + bh) {
            continue;
        }
        let dx = (lx - (bx + bw / 2.0)) / (bw / 2.0).max(f64::MIN_POSITIVE);
        let dy = (ly - (by + bh / 2.0)) / (bh / 2.0).max(f64::MIN_POSITIVE);
        let center_distance = (dx * dx + dy * dy).sqrt();
        let area = bw * bh;
        let better = match best {
            None => true,
            Some((_, best_distance, best_area)) => {
                center_distance < best_distance
                    || (center_distance == best_distance && area < best_area)
            }
        };
        if better {
            best = Some((m, center_distance, area));
        }
    }
    best.map(|(m, _, _)| m)
}

/// The tray icon display's scale, picked in CG space on macOS: for each
/// candidate display, assume its scale is the tray rect's own scale, flip
/// the icon center into CG (`main_height_points` at that scale) and keep
/// the candidate whose logical CG rect contains the flipped center —
/// scored like [`scale_consistent_monitor_for_point`] (normalized distance
/// to the logical center, then smallest logical area). Picking with the
/// unflipped top-left center instead compares a top-left Y against CG
/// rects and can return a vertically neighbouring display's scale on a
/// stacked mixed-scale setup, which then skews the flip height itself.
/// `center_x_at`/`height_at` give the icon center X / height in physical
/// units *at the candidate scale* (a logical tray size converts through
/// it; a physical size is scale-independent). Pure; unit tested.
#[allow(dead_code)] // exercised by tests; production calls it only on macOS
fn flipped_cg_icon_scale(
    monitors: &[PhysicalMonitor],
    center_x_at: impl Fn(f64) -> f64,
    icon_y: f64,
    height_at: impl Fn(f64) -> f64,
    main_height_points: f64,
) -> Option<f64> {
    let mut best: Option<(f64, f64, f64)> = None;
    for m in monitors {
        let scale = if m.scale > 0.0 { m.scale } else { 1.0 };
        let h = height_at(scale);
        let (lx, ly) = (
            center_x_at(scale) / scale,
            (macos_flip_tray_y(icon_y, h, main_height_points * scale) + h / 2.0) / scale,
        );
        let (bx, by, bw, bh) = (m.x / scale, m.y / scale, m.w / scale, m.h / scale);
        if !(lx >= bx && lx < bx + bw && ly >= by && ly < by + bh) {
            continue;
        }
        let dx = (lx - (bx + bw / 2.0)) / (bw / 2.0).max(f64::MIN_POSITIVE);
        let dy = (ly - (by + bh / 2.0)) / (bh / 2.0).max(f64::MIN_POSITIVE);
        let center_distance = (dx * dx + dy * dy).sqrt();
        let area = bw * bh;
        let better = match best {
            None => true,
            Some((best_distance, best_area, _)) => {
                center_distance < best_distance
                    || (center_distance == best_distance && area < best_area)
            }
        };
        if better {
            best = Some((center_distance, area, scale));
        }
    }
    best.map(|(_, _, scale)| scale)
}

/// Whether a focus loss right now should take the focus back instead of hiding the popover.
fn reclaim_focus_after_show() -> bool {
    if !cfg!(windows) {
        return false;
    }
    let mut last = LAST_SHOW.lock();
    match last.as_mut() {
        Some((at, retries)) => should_reclaim(at.elapsed(), retries),
        None => false,
    }
}

/// Whether a blur was caused by the tray context menu opening: the last
/// tray press was the right button (the menu-activating press on Windows)
/// and the blur followed it within the show-focus grace. Such a blur is the
/// user reaching for the menu, not the hidden-icons flyout handing focus
/// back, so the focus reclaim must be skipped for it. Pure; unit tested.
fn blur_from_tray_context_menu(
    down: Option<(MouseButton, std::time::Instant)>,
    blur_at: std::time::Instant,
) -> bool {
    down.is_some_and(|(button, at)| {
        button == MouseButton::Right
            && blur_at >= at
            && blur_at.saturating_duration_since(at) < SHOW_FOCUS_GRACE
    })
}

/// `true` (and counts the retry) while still inside [`SHOW_FOCUS_GRACE`] with retries left.
fn should_reclaim(since_show: std::time::Duration, retries: &mut u32) -> bool {
    if since_show < SHOW_FOCUS_GRACE && *retries < SHOW_FOCUS_RETRIES {
        *retries += 1;
        true
    } else {
        false
    }
}

const PAUSE_LABEL: &str = "Pause All Displays";
const RESUME_LABEL: &str = "Resume All Displays";

/// Label of the tray's pause item: resuming only when every connected display is paused (the
/// condition `controls::toggle_pause_now` uses).
pub fn pause_label(all_paused: bool) -> &'static str {
    if all_paused {
        RESUME_LABEL
    } else {
        PAUSE_LABEL
    }
}

/// Managed handle of the tray's pause item, so its label can follow the pause state.
struct PauseItem(MenuItem<tauri::Wry>);

/// Monotonic counter ordering pause-label refreshes: bumped by every
/// refresh request (direct or queued), so a refresh whose compute span a
/// newer request drops its `set_text` instead of overwriting the newer
/// label with a stale one (two refreshes racing on different threads
/// could otherwise land out of order).
static PAUSE_LABEL_GEN: AtomicU64 = AtomicU64::new(0);

fn refresh_pause_label(app: &AppHandle) {
    // A direct refresh supersedes any queued one.
    PAUSE_LABEL_GEN.fetch_add(1, Ordering::AcqRel);
    refresh_pause_label_inner(app);
}

/// Queues a label refresh on the main thread instead of running it inline
/// in the event listener. The pause-changed emitter holds the DB lock
/// across its `emit` (`toggle_pause_now` / `apply_user_pause`), and Tauri
/// listeners run on the emitting thread: refreshing inline made the
/// listener re-lock the DB on that same thread — a self-deadlock. Queued
/// on the main thread, the refresh only starts after the emit returns, so
/// the DB lock is free (and even if it were not, the emitter thread never
/// blocks in the listener: it releases the lock independently).
fn queue_pause_label_refresh(app: &AppHandle) {
    let gen = PAUSE_LABEL_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let queued_app = app.clone();
    let _ = app.run_on_main_thread(move || {
        // Coalesce: only the latest queued refresh runs; earlier ones were
        // superseded by a newer pause/monitor change before the main
        // thread got to them.
        if PAUSE_LABEL_GEN.load(Ordering::Acquire) == gen {
            refresh_pause_label_inner(&queued_app);
        }
    });
}

fn refresh_pause_label_inner(app: &AppHandle) {
    let gen = PAUSE_LABEL_GEN.load(Ordering::Acquire);
    let (Some(item), Some(state)) = (
        app.try_state::<PauseItem>(),
        app.try_state::<crate::AppState>(),
    ) else {
        return;
    };
    let monitors = crate::commands::monitor::live_monitors(app);
    // A monitors-changed refresh can land before per-monitor pause seeding
    // (the frontend's `monitors_list` / an apply seeding a recreated
    // generation-0 entry): reading only the host then computes the label
    // from unseeded defaults until the next pause event. For absent /
    // generation-0 entries, read the persisted pause the seed would land
    // (mirroring `monitors_list`'s reporting); installed entries keep
    // their in-memory value, which is newer than the persisted snapshot.
    // This merged persisted+host snapshot is the same decision input the
    // pause toggle decides from (all live displays paused), so the label
    // cannot disagree with what the toggle will do.
    let persisted = {
        let conn = state.db.lock();
        crate::controls::load_pause(&conn)
    };
    let paused_of = |monitor_id: &str| match state.host.monitor(monitor_id) {
        Some(rt) if rt.generation != 0 => rt.user_paused,
        _ => persisted
            .monitors
            .get(monitor_id)
            .copied()
            .unwrap_or(persisted.global),
    };
    let all_paused = if monitors.is_empty() {
        state.host.user_paused("")
    } else {
        monitors.iter().all(|m| paused_of(&m.id))
    };
    // Drop stale refreshes: a newer request landed while this one was
    // computing (its own queued/direct refresh will set the label).
    if PAUSE_LABEL_GEN.load(Ordering::Acquire) != gen {
        return;
    }
    let _ = item.0.set_text(pause_label(all_paused));
}

pub(crate) fn show_studio(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

pub fn setup_system_tray(app: &AppHandle) -> tauri::Result<()> {
    let open_studio = MenuItem::with_id(
        app,
        "open_studio",
        "Open TruongPaper Studio",
        true,
        None::<&str>,
    )?;
    let next_wallpaper =
        MenuItem::with_id(app, "next_wallpaper", "Next Wallpaper", true, None::<&str>)?;
    let toggle_pause = MenuItem::with_id(app, "toggle_pause", PAUSE_LABEL, true, None::<&str>)?;
    app.manage(PauseItem(toggle_pause.clone()));
    let sep = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "Quit TruongPaper", true, None::<&str>)?;

    let context_menu = Menu::with_items(
        app,
        &[&open_studio, &next_wallpaper, &toggle_pause, &sep, &quit],
    )?;

    let icon = if cfg!(target_os = "macos") {
        // Template images need a transparent mark, not an opaque application-icon tile.
        tauri::include_image!("icons/tray-icon.png").clone()
    } else {
        app.default_window_icon()
            .cloned()
            .unwrap_or_else(|| Image::new(&[], 0, 0))
    };

    TrayIconBuilder::with_id("truongpaper-tray")
        .icon(icon)
        .icon_as_template(cfg!(target_os = "macos"))
        .tooltip("TruongPaper")
        .menu(&context_menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open_studio" => {
                show_studio(app);
            }
            // Same Rust handlers as the global hotkeys; they work with Studio closed.
            "next_wallpaper" => crate::controls::next_wallpaper(app),
            "toggle_pause" => crate::controls::toggle_pause(app),
            "quit" => {
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click {
                button,
                button_state: MouseButtonState::Down,
                position,
                rect,
                ..
            } => {
                // Record the press's button for every button: a right-button
                // press is about to open the context menu, and the blur that
                // causes in the popover must be attributed to it (see
                // `blur_from_tray_context_menu`) instead of reclaiming focus.
                *LAST_TRAY_DOWN.lock() = Some((button, std::time::Instant::now()));
                // A press is when the menu/popover is about to be used: refresh the pause
                // label now so it cannot show a state stale by a missed event.
                // Residual (macOS): tray-icon can present the context menu
                // from a snapshot taken before this handler runs, so the
                // first open after a pause change can still show the prior
                // label there — no pre-menu refresh from this crate can
                // beat that snapshot. Mitigation: the popover show path and
                // every tick of the failed-show rebuild poll below also
                // refresh, so the label is current by the next open (and on
                // every non-macOS backend, where the menu reads live text).
                refresh_pause_label(tray.app_handle());
                if button == MouseButton::Left {
                    // Same zero-rect substitution as the `Up` handler, so the stored press
                    // rect pairs with the release rect on backends reporting a zero rect.
                    let rect = tray_rect_or_position(
                        &rect,
                        position,
                        &collect_physical_monitors(tray.app_handle()),
                    );
                    CLICK_PAIRING
                        .lock()
                        .on_down(std::time::Instant::now(), tray_rect_raw(&rect));
                }
            }
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                position,
                rect,
                ..
            } => {
                // ksni (Linux) may report a zero/default rect: anchor the popover at the
                // event's own position instead of the primary display's origin.
                let rect = tray_rect_or_position(
                    &rect,
                    position,
                    &collect_physical_monitors(tray.app_handle()),
                );
                // Only a release that pairs with a press on the icon toggles the popover.
                // macOS reports the same icon rect on `Up` wherever the cursor
                // is released, so it additionally requires the cursor inside
                // that rect (see `TrayClickPairing::on_up`).
                #[cfg(target_os = "macos")]
                let up_cursor = Some((position.x, position.y));
                #[cfg(not(target_os = "macos"))]
                let up_cursor: Option<(f64, f64)> = None;
                let (paired, down_at) = {
                    let mut pairing = CLICK_PAIRING.lock();
                    let paired =
                        pairing.on_up(std::time::Instant::now(), tray_rect_raw(&rect), up_cursor);
                    (paired, paired.then(|| pairing.paired_down_at()).flatten())
                };
                if paired {
                    toggle_tray_popover(tray.app_handle(), rect, down_at);
                }
            }
            _ => {}
        })
        .build(app)?;

    let handle = app.clone();
    app.listen(crate::models::EVENT_PLAYBACK_PAUSE_CHANGED, move |_| {
        // Never refresh inline here: the emitter holds the DB lock across
        // the emit, and this listener runs on its thread (see
        // `queue_pause_label_refresh`).
        queue_pause_label_refresh(&handle);
    });
    // The label depends on the set of live displays (all-paused is over that set), so a
    // hotplug must refresh it too, not just pause changes.
    let handle = app.clone();
    app.listen(crate::desktop_host::EVENT_MONITORS_CHANGED, move |_| {
        queue_pause_label_refresh(&handle);
    });
    refresh_pause_label(app);
    Ok(())
}

/// The popover window, built on first use (it is not created at launch).
fn popover_window(app: &AppHandle) -> Option<WebviewWindow> {
    if let Some(window) = app.get_webview_window(POPOVER_LABEL) {
        return Some(window);
    }
    let window = WebviewWindowBuilder::new(app, POPOVER_LABEL, WebviewUrl::App("tray.html".into()))
        .title("TruongPaper Quick Controls")
        .inner_size(POPOVER_WIDTH, POPOVER_HEIGHT)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .theme(Some(tauri::Theme::Dark))
        .build()
        .map_err(|err| tracing::warn!("tray popover: {err}"))
        .ok()?;
    let handle = window.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::Focused(false) = event {
            // A blur the tray context menu caused (right-button press) hides
            // the popover normally: reclaiming focus would fight the menu the
            // user just asked for. Checked before `reclaim_focus_after_show`
            // so the skipped reclaim does not consume a retry either.
            let context_menu_blur =
                blur_from_tray_context_menu(*LAST_TRAY_DOWN.lock(), std::time::Instant::now());
            if handle.is_visible().unwrap_or(false)
                && !context_menu_blur
                && reclaim_focus_after_show()
            {
                let _ = handle.set_focus();
                return;
            }
            if handle.is_visible().unwrap_or(false) {
                *LAST_BLUR_HIDE.lock() = Some(std::time::Instant::now());
            }
            hide_popover(&handle);
        }
    });
    Some(window)
}

/// Hides the popover and closes it once it has stayed hidden for [`POPOVER_IDLE_CLOSE`].
/// The close runs on the main thread (window teardown there, never from the timer task's
/// thread), and the shown/visible re-check happens again there: a show between the timer
/// firing and the main thread running must win.
fn hide_popover(popover: &WebviewWindow) {
    let _ = popover.hide();
    let shown = POPOVER_SHOWN.load(Ordering::Acquire);
    let popover = popover.clone();
    let app = popover.app_handle().clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(POPOVER_IDLE_CLOSE).await;
        if POPOVER_SHOWN.load(Ordering::Acquire) == shown && !popover.is_visible().unwrap_or(true) {
            let _ = app.run_on_main_thread(move || {
                if POPOVER_SHOWN.load(Ordering::Acquire) == shown
                    && !popover.is_visible().unwrap_or(true)
                {
                    let _ = popover.close();
                }
            });
        }
    });
}

/// Computes the popover's placement and size for a tray click from the
/// tray rect and a fresh monitor enumeration. Factored out of
/// `toggle_tray_popover` so the failed-show rebuild recomputes placement
/// at show time instead of replaying the placement captured when the
/// first show failed (the click/item may have moved across displays
/// during the rebuild poll).
fn popover_placement(
    app: &AppHandle,
    popover: &WebviewWindow,
    tray_rect: &Rect,
) -> (i32, i32, f64, PhysicalSize<u32>) {
    // The hidden popover's own monitor and scale say nothing about where the tray is: locate
    // the icon in physical pixels (the space `monitor_from_point` and the monitors' bounds
    // use), converting a logical rect through the scale of the display it actually sits on —
    // never the popover's scale, which breaks on scaled multi-monitor setups.
    let monitors = collect_physical_monitors(app);
    let fallback_scale = app
        .primary_monitor()
        .ok()
        .flatten()
        .map(|m| m.scale_factor())
        .unwrap_or_else(|| popover.scale_factor().unwrap_or(1.0));
    // Primary height in pre-scale units (0 = unknown), computed before the
    // icon-scale picks below: on macOS the picks must flip the icon center
    // into CG space first (tao's monitor rects are CGDisplayBounds), so
    // the flip constant has to exist before the scale is selected — and it
    // is reused by the CG -> top-left monitor/work conversion at the
    // `place_popover` call below.
    #[cfg(target_os = "macos")]
    let main_height_points = app
        .primary_monitor()
        .ok()
        .flatten()
        .map(|m| {
            let primary_scale = if m.scale_factor() > 0.0 {
                m.scale_factor()
            } else {
                1.0
            };
            m.size().height as f64 / primary_scale
        })
        .unwrap_or(0.0);
    // Single scale-consistent pick for the whole rect conversion: the
    // origin, the size, the center lookup and the popover scale below all
    // use this one icon-display scale instead of re-picking per component
    // (the top-left pick, the center pick and the size pick could each land
    // on a different display for an icon straddling a boundary). On macOS
    // the pick matches the icon center in CG space (flipped), like the
    // monitor lookups below, so a vertically stacked icon picks its own
    // display's scale rather than the mirrored neighbour's.
    let logical_size = match tray_rect.size {
        tauri::Size::Logical(s) => (s.width, s.height),
        tauri::Size::Physical(_) => (0.0, 0.0),
    };
    let (icon_x, icon_y, icon_scale) = match &tray_rect.position {
        Position::Physical(p) => {
            // Pick by the physical *center* (like the logical branch below):
            // the top-left can sit on a neighbouring display when the icon
            // straddles a boundary. A logical size needs a provisional scale
            // for its physical center, so pick by the top-left first there.
            let (cx, cy) = match &tray_rect.size {
                tauri::Size::Physical(s) => (
                    p.x as f64 + s.width as f64 / 2.0,
                    p.y as f64 + s.height as f64 / 2.0,
                ),
                tauri::Size::Logical(_) => {
                    let provisional = physical_monitor_for_point(&monitors, p.x as f64, p.y as f64)
                        .map(|m| m.scale)
                        .unwrap_or(fallback_scale);
                    (
                        p.x as f64 + logical_size.0 * provisional / 2.0,
                        p.y as f64 + logical_size.1 * provisional / 2.0,
                    )
                }
            };
            // The icon display's scale from the physical center pick
            // (never the primary/popover fallback scale, which is wrong
            // on scaled multi-monitor setups when the icon sits on
            // another display). For a logical size the center itself was
            // computed with the provisional (top-left) scale: when the
            // center pick's scale differs, recompute the center with it
            // and re-pick once, so the scale used is the CENTER's, not
            // the top-left provisional's.
            let unflipped_scale = |monitors: &[PhysicalMonitor]| -> Option<f64> {
                let mut scale = physical_monitor_for_point(monitors, cx, cy).map(|m| m.scale);
                if matches!(tray_rect.size, tauri::Size::Logical(_)) {
                    if let Some(center_scale) = scale {
                        let (cx2, cy2) = (
                            p.x as f64 + logical_size.0 * center_scale / 2.0,
                            p.y as f64 + logical_size.1 * center_scale / 2.0,
                        );
                        if (cx2 - cx).abs() > 0.5 || (cy2 - cy).abs() > 0.5 {
                            scale = physical_monitor_for_point(monitors, cx2, cy2)
                                .map(|m| m.scale)
                                .or(scale);
                        }
                    }
                }
                scale
            };
            // macOS: pick with the flipped CG center instead — the
            // unflipped center above compares a top-left Y against CG
            // monitor rects and can return the mirrored neighbour's
            // scale on a vertically stacked setup, skewing the flip
            // height (and every conversion through `icon_scale`) below.
            // Each candidate flips at its own scale
            // (`flipped_cg_icon_scale`); the unflipped pick remains the
            // fallback when no main height (hence no flip) is known or
            // no candidate contains the flipped center.
            #[cfg(target_os = "macos")]
            let scale = if main_height_points > 0.0 {
                flipped_cg_icon_scale(
                    &monitors,
                    |s| match &tray_rect.size {
                        tauri::Size::Physical(sz) => p.x as f64 + sz.width as f64 / 2.0,
                        tauri::Size::Logical(_) => p.x as f64 + logical_size.0 * s / 2.0,
                    },
                    p.y as f64,
                    |s| match &tray_rect.size {
                        tauri::Size::Physical(sz) => sz.height as f64,
                        tauri::Size::Logical(_) => logical_size.1 * s,
                    },
                    main_height_points,
                )
                .or_else(|| unflipped_scale(&monitors))
            } else {
                unflipped_scale(&monitors)
            };
            #[cfg(not(target_os = "macos"))]
            let scale = unflipped_scale(&monitors);
            (p.x as f64, p.y as f64, scale)
        }
        Position::Logical(l) => {
            // Pick by the logical *center* (the top-left can sit on a
            // neighbouring display or off every display), then convert the
            // origin with that same pick's scale. On macOS the collected
            // rects are CG-space, so the pick center flips into CG first
            // (the origin conversion below stays top-left, like `icon_y`).
            let logical_center_y = l.y + logical_size.1 / 2.0;
            #[cfg(target_os = "macos")]
            let logical_center_y = if main_height_points > 0.0 {
                macos_flip_tray_y(l.y, logical_size.1, main_height_points) + logical_size.1 / 2.0
            } else {
                logical_center_y
            };
            match logical_point_pick(l.x + logical_size.0 / 2.0, logical_center_y, &monitors) {
                Some((_, scale)) => (l.x * scale, l.y * scale, Some(scale)),
                None => (l.x * fallback_scale, l.y * fallback_scale, None),
            }
        }
    };
    let (icon_w, icon_h) = match tray_rect.size {
        tauri::Size::Physical(s) => (s.width as f64, s.height as f64),
        // Same single pick as the origin above (icon display's scale), not a
        // separately picked center scale / primary fallback.
        tauri::Size::Logical(l) => {
            let scale = icon_scale.unwrap_or(fallback_scale);
            (l.width * scale, l.height * scale)
        }
    };
    // macOS: flip the tray rect's Y into CG space for the monitor/center
    // picks below ONLY (`pick_y`); `icon_y` keeps the original top-left
    // origin for `place_popover` and the Logical positioning derived from
    // it in `apply_popover_placement`, so the popover sits below the icon
    // instead of being placed from its CG-space mirror image. The tray
    // rect arrives flipped to a top-left origin
    // (tray-icon's `flip_window_screen_coordinates` against the main
    // display's pixel height, then scaled), while tao's monitor positions
    // are raw `CGDisplayBounds` origins — bottom-left origin, y up — and
    // `monitor_from_point` compares against those bounds directly. Without
    // the flip the picks compare a top-left Y against bottom-left rects
    // (wrong display for any vertically-stacked icon; the collected-monitor
    // fallback picks with the flipped center too). `place_popover` below
    // deliberately receives the ORIGINAL top-left *icon* rect: its result
    // feeds the Logical positioning in `apply_popover_placement`, which tao
    // converts from top-left logical space, so placing from the flipped
    // rect put the popover at the mirrored Y instead of below the icon.
    // The monitor/work rects it receives are converted the other way
    // (CG -> top-left, see the call site): `place_popover` must compare
    // rects in one space, and the picks above stay in CG.
    // The flip constant mirrors
    // tray-icon's: the main display's height in its pre-scale units (tao's
    // `size()` there is the display's pixel height times its scale, so
    // dividing by the primary scale recovers the pixel height), scaled by
    // the tray rect's own scale (the icon-display pick above, primary as
    // fallback). That pick already matches the flipped CG center on
    // macOS (see the Physical/Logical branches above), so the scale this
    // flip uses is the CG-picked tray scale itself, not a neighbouring
    // display's — the flipped center `monitor_from_point` and the
    // collected-monitor fallback below divide by is that same scale.
    #[cfg(target_os = "macos")]
    #[allow(unused_mut)] // flipped below only when a main height is known
    let mut pick_y = icon_y;
    #[cfg(target_os = "macos")]
    if main_height_points > 0.0 {
        let tray_scale = icon_scale.unwrap_or(fallback_scale);
        pick_y = macos_flip_tray_y(icon_y, icon_h, main_height_points * tray_scale);
    }
    #[cfg(not(target_os = "macos"))]
    let pick_y = icon_y;
    // `monitor_from_point` coordinate space per platform (verified in vendored tao
    // 0.37.2): Windows compares physical rects (physical input); macOS compares against
    // raw `CGDisplayBounds` and Linux/GTK against `gdk::Monitor::geometry()` — both in
    // logical points. Convert the physical center per platform through the scale of the
    // display it sits on.
    // Center picks use `pick_y` (the flipped CG Y on macOS, the original
    // elsewhere); `place_popover` below uses the original `icon_y`.
    let (point_x, point_y) = {
        #[cfg(target_os = "windows")]
        {
            (icon_x + icon_w / 2.0, pick_y + icon_h / 2.0)
        }
        #[cfg(not(target_os = "windows"))]
        {
            // The same single icon-display pick as above, not a re-pick at
            // the (possibly differently converted) center.
            let scale = icon_scale.unwrap_or(fallback_scale);
            (
                (icon_x + icon_w / 2.0) / scale,
                (pick_y + icon_h / 2.0) / scale,
            )
        }
    };
    let monitor = app
        .monitor_from_point(point_x, point_y)
        .ok()
        .flatten()
        .or_else(|| {
            physical_monitor_for_point(&monitors, icon_x + icon_w / 2.0, pick_y + icon_h / 2.0)
                .and_then(|target| {
                    app.available_monitors().ok().and_then(|list| {
                        list.into_iter().find(|m| {
                            let p = m.position();
                            let s = m.size();
                            p.x as f64 == target.x
                                && p.y as f64 == target.y
                                && s.width as f64 == target.w
                                && s.height as f64 == target.h
                        })
                    })
                })
        })
        .or_else(|| popover.current_monitor().ok().flatten());
    // The located monitor's scale factor is authoritative for the popover
    // size/placement below; the heuristic icon pick's scale is only a
    // fallback when no monitor was located at the icon.
    let scale = monitor
        .as_ref()
        .map(|m| m.scale_factor())
        .unwrap_or_else(|| icon_scale.unwrap_or(fallback_scale));
    let popover_size = PhysicalSize::new(
        (POPOVER_WIDTH * scale).round() as u32,
        (POPOVER_HEIGHT * scale).round() as u32,
    );
    let (target_x, target_y) = match &monitor {
        Some(m) => {
            let (mp, ms) = (m.position(), m.size());
            let wa = m.work_area();
            let monitor_cg =
                IRect::new(mp.x as f64, mp.y as f64, ms.width as f64, ms.height as f64);
            let work_cg = IRect::new(
                wa.position.x as f64,
                wa.position.y as f64,
                wa.size.width as f64,
                wa.size.height as f64,
            );
            // macOS: tao's monitor/work rects are CG-space (bottom-left, y
            // up) while the icon rect and `place_popover`'s result are
            // top-left, so convert monitor/work to top-left (flip Y by the
            // primary height in this display's physical units, accounting
            // the wry top inset on the work rect) before placing. The
            // monitor/center picks above stay in CG. An unknown primary
            // height leaves the rects unconverted (previous behavior)
            // rather than flipping by zero.
            #[cfg(target_os = "macos")]
            let (monitor_rect, work_rect) = if main_height_points > 0.0 {
                let primary_height = main_height_points * scale;
                (
                    macos_cg_rect_to_top_left(monitor_cg, primary_height),
                    macos_cg_work_rect_to_top_left(work_cg, monitor_cg, primary_height),
                )
            } else {
                (monitor_cg, work_cg)
            };
            #[cfg(not(target_os = "macos"))]
            let (monitor_rect, work_rect) = (monitor_cg, work_cg);
            place_popover(
                IRect::new(icon_x, icon_y, icon_w, icon_h),
                (popover_size.width as f64, popover_size.height as f64),
                monitor_rect,
                work_rect,
                6.0 * scale,
            )
        }
        None => (
            (icon_x + icon_w / 2.0 - popover_size.width as f64 / 2.0).round() as i32,
            (icon_y - popover_size.height as f64).round() as i32,
        ),
    };
    (target_x, target_y, scale, popover_size)
}

fn toggle_tray_popover(app: &AppHandle, tray_rect: Rect, paired_down: Option<std::time::Instant>) {
    if app
        .get_webview_window(POPOVER_LABEL)
        .is_some_and(|p| p.is_visible().unwrap_or(false))
    {
        if let Some(popover) = app.get_webview_window(POPOVER_LABEL) {
            hide_popover(&popover);
        }
        return;
    }
    // On Windows a click on the tray icon first blurs the popover (which hides it), then
    // arrives here: without this the click meant to close it would open it again. The blur
    // only suppresses when this click's own press caused it (see `blur_suppresses_toggle`).
    if LAST_BLUR_HIDE
        .lock()
        .is_some_and(|at| blur_suppresses_toggle(at, paired_down, std::time::Instant::now()))
    {
        // Consume the blur-hide: one blur suppresses at most one toggle.
        // Left in place, a stale unpaired-path blur (fixed 300 ms recency)
        // would swallow the next genuine click too.
        *LAST_BLUR_HIDE.lock() = None;
        return;
    }
    // Show path refresh (see the Down handler's macOS residual note): the
    // popover opening is a tray interaction tick at which the context
    // menu's pause label is re-read, so a label missed at press time (menu
    // built/snapshotted late) is corrected here for the next menu open.
    refresh_pause_label(app);
    let Some(popover) = popover_window(app) else {
        return;
    };
    // Reserve this show BEFORE the enumeration/placement below: a pending
    // idle-close recheck that fires during the computation compares against
    // the counter snapshot taken when the popover hid, and with the counter
    // only bumped at the final `show()` it would see "unchanged + still
    // hidden" and close the very handle this toggle is about to show.
    POPOVER_SHOWN.fetch_add(1, Ordering::AcqRel);

    let (target_x, target_y, scale, popover_size) = popover_placement(app, &popover, &tray_rect);

    // macOS and Linux convert a Physical size/position through the scale of the screen
    // the (hidden) popover currently sits on, so a Physical size computed for the target
    // display (and a Physical position on Linux, where tao's window sizing converts by
    // the *current* monitor's scale) would land scaled by the wrong factor when the
    // popover last sat on a differently-scaled display. Logical values pass through that
    // conversion untouched: size in points, position = target physical / target scale
    // (the scale `monitor_from_point` above resolved logically). Elsewhere (Windows)
    // Physical is exact in virtual-screen pixels.
    apply_popover_placement(&popover, target_x, target_y, scale, popover_size);
    match popover.show() {
        Ok(()) => {
            *LAST_SHOW.lock() = Some((std::time::Instant::now(), 0));
            let _ = popover.set_focus();
        }
        Err(err) => {
            // A failed show must not be a silent no-op click: log it, tear
            // the (presumably broken) window down and rebuild + place +
            // show once more before giving up. `close()` only *queues* the
            // destruction (it runs on a later main-thread turn), so an
            // immediate `popover_window` returns the same closing window by
            // label and showing it races the queued close: the window is
            // destroyed right after the show and the click looks like a
            // no-op (the next click works). Defer the rebuild instead:
            // poll on a timer task until the closing window has actually
            // left the registry, then build + place + show a fresh window
            // on the main thread. If the label is still present when the
            // poll budget runs out, give up (the next click retries)
            // rather than ever showing the closing handle.
            tracing::warn!("tray popover: show failed ({err}); rebuilding once");
            let _ = popover.close();
            // Reserve this rebuild like a show: any newer show/toggle during
            // the poll below bumps the counter past this reservation, which
            // is how the rebuild knows its click was superseded (including a
            // toggle-close: a click that closed a meanwhile-shown popover —
            // or opened one itself — must not be overridden by this stale
            // rebuild finally showing).
            let rebuild_gen = POPOVER_SHOWN.fetch_add(1, Ordering::AcqRel) + 1;
            let tray_rect = tray_rect.clone();
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                for _ in 0..100 {
                    // Refresh the pause label on every poll tick (see the
                    // Down handler's macOS residual note): this poll is a
                    // tray interaction window during which no other refresh
                    // path runs, and the queued refresh coalesces to the
                    // latest generation on the main thread.
                    queue_pause_label_refresh(&app);
                    if POPOVER_SHOWN.load(Ordering::Acquire) != rebuild_gen {
                        return;
                    }
                    if app.get_webview_window(POPOVER_LABEL).is_none() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                let main_app = app.clone();
                let _ = app.run_on_main_thread(move || {
                    let app = &main_app;
                    if POPOVER_SHOWN.load(Ordering::Acquire) != rebuild_gen {
                        return;
                    }
                    // Visibility recheck: a popover shown by a newer click
                    // during the poll is already up — never show over it.
                    if app
                        .get_webview_window(POPOVER_LABEL)
                        .is_some_and(|p| p.is_visible().unwrap_or(false))
                    {
                        return;
                    }
                    if app.get_webview_window(POPOVER_LABEL).is_some() {
                        tracing::warn!(
                            "tray popover: closing window still present; \
                             not showing its handle, next click retries"
                        );
                        return;
                    }
                    // The rebuilt show is a show path like the first attempt
                    // (see the refresh in `toggle_tray_popover`).
                    refresh_pause_label(app);
                    if let Some(fresh) = popover_window(app) {
                        // Recompute placement from scratch instead of
                        // replaying the failed attempt's: the tray icon /
                        // display topology may have moved during the poll.
                        let (target_x, target_y, scale, popover_size) =
                            popover_placement(app, &fresh, &tray_rect);
                        apply_popover_placement(&fresh, target_x, target_y, scale, popover_size);
                        match fresh.show() {
                            Ok(()) => {
                                *LAST_SHOW.lock() = Some((std::time::Instant::now(), 0));
                                let _ = fresh.set_focus();
                            }
                            Err(err) => {
                                tracing::warn!("tray popover: rebuilt show also failed: {err}");
                                // Double-failure teardown (like the first
                                // failed show): a window whose show failed
                                // twice is presumably broken — close it so
                                // the next click rebuilds a fresh one
                                // instead of retrying this handle.
                                let _ = fresh.close();
                            }
                        }
                    }
                });
            });
        }
    }
}

/// Places `window` at the computed tray-popover position/size. macOS and Linux take
/// Logical values (see the call site in `toggle_tray_popover`); elsewhere Physical is
/// exact in virtual-screen pixels.
#[allow(unused_variables)]
fn apply_popover_placement(
    window: &WebviewWindow,
    target_x: i32,
    target_y: i32,
    scale: f64,
    popover_size: PhysicalSize<u32>,
) {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let _ = window.set_size(tauri::Size::Logical(tauri::LogicalSize::new(
            POPOVER_WIDTH,
            POPOVER_HEIGHT,
        )));
        let _ = window.set_position(Position::Logical(tauri::LogicalPosition::new(
            f64::from(target_x) / scale,
            f64::from(target_y) / scale,
        )));
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = window.set_size(tauri::Size::Physical(popover_size));
        let _ = window.set_position(Position::Physical(PhysicalPosition::new(
            target_x, target_y,
        )));
    }
}

/// Popover size in logical points.
const POPOVER_WIDTH: f64 = 360.0;
const POPOVER_HEIGHT: f64 = 480.0;

/// A physical-pixel rectangle.
#[derive(Debug, Clone, Copy, PartialEq)]
struct IRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl IRect {
    fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }
    fn right(&self) -> f64 {
        self.x + self.w
    }
    fn bottom(&self) -> f64 {
        self.y + self.h
    }
}

/// Top-left of the popover: next to the tray icon on the inner side of the taskbar, which may
/// be at the bottom, top, left or right (found by comparing the work area with the monitor),
/// kept inside the work area so it never covers the taskbar. The macOS menu bar is a top bar.
fn place_popover(
    icon: IRect,
    size: (f64, f64),
    monitor: IRect,
    work: IRect,
    margin: f64,
) -> (i32, i32) {
    let (w, h) = size;
    let (cx, cy) = (icon.x + icon.w / 2.0, icon.y + icon.h / 2.0);
    // The edge the taskbar takes room from; with an auto-hidden taskbar (work area equals the
    // monitor) the nearest monitor edge to the icon.
    #[derive(PartialEq)]
    enum Edge {
        Top,
        Bottom,
        Left,
        Right,
    }
    let edge = if work.y > monitor.y {
        Edge::Top
    } else if work.bottom() < monitor.bottom() {
        Edge::Bottom
    } else if work.x > monitor.x {
        Edge::Left
    } else if work.right() < monitor.right() {
        Edge::Right
    } else {
        let d = [
            (cy - monitor.y, 0),
            (monitor.bottom() - cy, 1),
            (cx - monitor.x, 2),
            (monitor.right() - cx, 3),
        ];
        match d.iter().min_by(|a, b| a.0.total_cmp(&b.0)).map(|d| d.1) {
            Some(0) => Edge::Top,
            Some(2) => Edge::Left,
            Some(3) => Edge::Right,
            _ => Edge::Bottom,
        }
    };
    let (x, y) = match edge {
        Edge::Bottom => (cx - w / 2.0, work.bottom().min(icon.y) - h - margin),
        Edge::Top => (cx - w / 2.0, work.y.max(icon.bottom()) + margin),
        Edge::Left => (work.x.max(icon.right()) + margin, cy - h / 2.0),
        Edge::Right => (work.right().min(icon.x) - w - margin, cy - h / 2.0),
    };
    let clamp = |v: f64, lo: f64, hi: f64| v.max(lo).min(hi.max(lo));
    (
        clamp(x, work.x + margin, work.right() - w - margin).round() as i32,
        clamp(y, work.y + margin, work.bottom() - h - margin).round() as i32,
    )
}

#[cfg(test)]
mod placement_tests {
    use super::*;

    const SIZE: (f64, f64) = (360.0, 480.0);
    const MON: IRect = IRect {
        x: 0.0,
        y: 0.0,
        w: 2560.0,
        h: 1440.0,
    };

    #[test]
    fn bottom_taskbar_opens_above_the_icon() {
        let work = IRect::new(0.0, 0.0, 2560.0, 1392.0);
        let icon = IRect::new(2300.0, 1400.0, 24.0, 24.0);
        let (x, y) = place_popover(icon, SIZE, MON, work, 6.0);
        assert_eq!(y, 1392 - 480 - 6);
        assert_eq!(x, 2312 - 180);
    }

    #[test]
    fn top_taskbar_opens_below_the_icon() {
        let work = IRect::new(0.0, 48.0, 2560.0, 1392.0);
        let icon = IRect::new(2300.0, 12.0, 24.0, 24.0);
        assert_eq!(place_popover(icon, SIZE, MON, work, 6.0).1, 54);
    }

    #[test]
    fn macos_menu_bar_icon_opens_below_it_from_converted_cg_rects() {
        // CG-space rects as tao/tauri report them on a 2560x1440 primary
        // (bottom-left origin, y up): the monitor at CG (0, 0), and the
        // wry work area at CG y = monitor y + top inset (48 menu bar),
        // height 1440 - 48. `popover_placement` converts these to top-left
        // (flip by the primary height, wry top inset accounted) before
        // `place_popover`; the icon rect stays the ORIGINAL top-left tray
        // rect (the CG-flipped rect is only for monitor/center picks). A
        // menu-bar icon at top-left y=0 then opens at the work-area top
        // (below the menu bar) plus the margin — never at a Y derived from
        // unconverted CG rects.
        let monitor_cg = IRect::new(0.0, 0.0, 2560.0, 1440.0);
        let work_cg = IRect::new(0.0, 48.0, 2560.0, 1392.0);
        let monitor = macos_cg_rect_to_top_left(monitor_cg, 1440.0);
        let work = macos_cg_work_rect_to_top_left(work_cg, monitor_cg, 1440.0);
        assert_eq!(monitor, IRect::new(0.0, 0.0, 2560.0, 1440.0));
        assert_eq!(work, IRect::new(0.0, 48.0, 2560.0, 1392.0));
        let icon = IRect::new(2300.0, 0.0, 24.0, 24.0);
        assert_eq!(place_popover(icon, SIZE, monitor, work, 6.0).1, 48 + 6);
    }

    #[test]
    fn macos_work_area_with_bottom_inset_lands_bottom_above_the_dock() {
        // 2560x1440 primary CG monitor, 48 menu bar (top inset) and a 48
        // bottom Dock (bottom inset): wry reports the work area at CG
        // y = monitor y + top inset with height 1440 - 48 - 48. Converted,
        // the top must sit below the menu bar (48) AND the bottom must
        // stop above the Dock (1440 - 48 = 1392) — adding the top inset
        // to a plain flip of the reported y overshot both by the bottom
        // inset (top 96, bottom flush with the monitor bottom).
        let monitor_cg = IRect::new(0.0, 0.0, 2560.0, 1440.0);
        let work_cg = IRect::new(0.0, 48.0, 2560.0, 1440.0 - 48.0 - 48.0);
        let monitor = macos_cg_rect_to_top_left(monitor_cg, 1440.0);
        let work = macos_cg_work_rect_to_top_left(work_cg, monitor_cg, 1440.0);
        assert_eq!(monitor, IRect::new(0.0, 0.0, 2560.0, 1440.0));
        assert_eq!(work, IRect::new(0.0, 48.0, 2560.0, 1344.0));
        assert_eq!(
            work.bottom(),
            monitor.bottom() - 48.0,
            "converted bottom is the monitor bottom minus the bottom inset"
        );
        // A menu-bar icon still opens below the menu bar, not below the
        // (overshot) work top the old flip produced.
        let icon = IRect::new(2300.0, 0.0, 24.0, 24.0);
        assert_eq!(place_popover(icon, SIZE, monitor, work, 6.0).1, 48 + 6);
    }

    #[test]
    fn side_taskbars_open_beside_the_icon() {
        let left = IRect::new(62.0, 0.0, 2498.0, 1440.0);
        let icon = IRect::new(20.0, 1300.0, 24.0, 24.0);
        let (x, y) = place_popover(icon, SIZE, MON, left, 6.0);
        assert_eq!(x, 68);
        assert_eq!(y, 1440 - 480 - 6);
        let right = IRect::new(0.0, 0.0, 2498.0, 1440.0);
        let icon = IRect::new(2516.0, 700.0, 24.0, 24.0);
        assert_eq!(place_popover(icon, SIZE, MON, right, 6.0).0, 2498 - 360 - 6);
    }

    #[test]
    fn auto_hidden_taskbar_uses_the_nearest_edge_and_stays_on_the_monitor() {
        // Second monitor above-right of the primary (negative y), taskbar auto-hidden.
        let mon = IRect::new(2560.0, -820.0, 1440.0, 2560.0);
        let icon = IRect::new(3900.0, 1700.0, 24.0, 24.0);
        let (x, y) = place_popover(icon, SIZE, mon, mon, 6.0);
        assert!((-820..1700).contains(&y), "{y}");
        assert!((2560..=4000 - 360).contains(&x), "{x}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_lost_right_after_showing_is_taken_back_a_few_times() {
        use std::time::Duration;
        let mut retries = 0;
        for _ in 0..SHOW_FOCUS_RETRIES {
            assert!(should_reclaim(Duration::from_millis(50), &mut retries));
        }
        // Out of retries: the popover hides as usual.
        assert!(!should_reclaim(Duration::from_millis(60), &mut retries));
        // A click away after the grace period always hides it.
        let mut retries = 0;
        assert!(!should_reclaim(SHOW_FOCUS_GRACE, &mut retries));
        assert_eq!(retries, 0);
    }

    #[test]
    fn macos_tray_y_flips_into_cg_space() {
        // Menu-bar icon at the very top in top-left space (y=0, 30 high) on a
        // 900-high main display lands at the top in CG space (y up from the
        // bottom): 900 - 0 - 30.
        assert_eq!(macos_flip_tray_y(0.0, 30.0, 900.0), 870.0);
        // Center stays centered under the flip.
        let flipped_center = macos_flip_tray_y(100.0, 24.0, 900.0) + 12.0;
        assert_eq!(flipped_center, 900.0 - 112.0);
        // An icon below the main display's top-left origin (negative y in
        // global top-left space) flips above the main height in CG space.
        assert_eq!(macos_flip_tray_y(-50.0, 24.0, 900.0), 926.0);
    }

    #[test]
    fn flipped_cg_icon_scale_picks_the_stacked_display_in_cg_space() {
        // Primary 1000x800pt at 2x below, secondary 1000x800pt at 1x stacked
        // above it in CG space (y up): collected rects are the per-monitor
        // scaled physical CG rects tao reports.
        let monitors = [
            PhysicalMonitor {
                x: 0.0,
                y: 0.0,
                w: 2000.0,
                h: 1600.0,
                scale: 2.0,
            },
            PhysicalMonitor {
                x: 0.0,
                y: 800.0,
                w: 1000.0,
                h: 800.0,
                scale: 1.0,
            },
        ];
        // Icon centered on the secondary (top-left center y = -400pt), a
        // 20pt icon at 1x physical: the unflipped center sits on no rect,
        // the flipped CG center sits on the secondary — scale 1, not the
        // primary fallback's 2.
        let scale = flipped_cg_icon_scale(&monitors, |_| 500.0, -410.0, |_| 20.0, 800.0);
        assert_eq!(scale, Some(1.0));
        // Icon centered on the primary (top-left center y = 400pt) at 2x
        // physical flips onto the primary — scale 2.
        let scale = flipped_cg_icon_scale(&monitors, |_| 1000.0, 780.0, |_| 40.0, 800.0);
        assert_eq!(scale, Some(2.0));
        // Logical icon size converts through each candidate's scale: the
        // same secondary icon (origin at 1x physical x=490, y=-410) still
        // picks the secondary.
        let scale = flipped_cg_icon_scale(
            &monitors,
            |s| 490.0 + 20.0 * s / 2.0,
            -410.0,
            |s| 20.0 * s,
            800.0,
        );
        assert_eq!(scale, Some(1.0));
    }

    #[test]
    fn blur_after_right_button_press_is_the_context_menu_not_a_reclaim() {
        use std::time::Duration;
        let down = std::time::Instant::now() - Duration::from_millis(100);
        // Right press, then blur within the grace: the menu opening.
        assert!(blur_from_tray_context_menu(
            Some((MouseButton::Right, down)),
            down + Duration::from_millis(50),
        ));
        // Left press: an ordinary click-away, reclaim logic still applies.
        assert!(!blur_from_tray_context_menu(
            Some((MouseButton::Left, down)),
            down + Duration::from_millis(50),
        ));
        // No press recorded: not attributable to the menu.
        assert!(!blur_from_tray_context_menu(
            None,
            std::time::Instant::now()
        ));
        // Blur *before* the right press (an earlier focus loss): not the menu.
        assert!(!blur_from_tray_context_menu(
            Some((MouseButton::Right, down)),
            down - Duration::from_millis(10),
        ));
        // Right press long before the blur: outside the grace, not the menu.
        assert!(!blur_from_tray_context_menu(
            Some((MouseButton::Right, down)),
            down + SHOW_FOCUS_GRACE + Duration::from_millis(1),
        ));
    }

    #[test]
    fn pause_item_says_all_displays() {
        assert_eq!(pause_label(false), "Pause All Displays");
        assert_eq!(pause_label(true), "Resume All Displays");
    }

    #[test]
    fn tray_release_only_toggles_with_its_press() {
        let rect = IRect::new(100.0, 200.0, 24.0, 24.0);
        let now = std::time::Instant::now();
        let mut pairing = TrayClickPairing::default();
        // No press ever seen: accepted only on Up-only backends (Linux/ksni); on
        // Down-sending platforms (macOS/Windows) a bare release is rejected.
        assert_eq!(pairing.on_up(now, rect, None), cfg!(target_os = "linux"));
        pairing.on_down(now, rect);
        // Paired release (cursor inside the icon, as every backend reports
        // for a genuine release): toggles, and consumes the press.
        assert!(pairing.on_up(
            now + std::time::Duration::from_millis(120),
            rect,
            Some((112.0, 212.0))
        ));
        // A second stray release after a real press was seen: ignored.
        assert!(!pairing.on_up(now + std::time::Duration::from_millis(200), rect, None));
        // A release far from the press (dragged away and back off-icon): ignored.
        pairing.on_down(now, rect);
        assert!(!pairing.on_up(
            now + std::time::Duration::from_millis(50),
            IRect::new(900.0, 200.0, 24.0, 24.0),
            None
        ));
        // An expired press does not pair with a much later release.
        pairing.on_down(now, rect);
        assert!(!pairing.on_up(
            now + CLICK_PAIR_TIMEOUT + std::time::Duration::from_secs(1),
            rect,
            None
        ));
        // A few px of rounding between press/release reports still pair.
        pairing.on_down(now, rect);
        assert!(pairing.on_up(
            now + std::time::Duration::from_millis(80),
            IRect::new(102.0, 198.0, 24.0, 24.0),
            Some((112.0, 212.0))
        ));
    }

    #[test]
    fn macos_pairing_requires_up_cursor_inside_icon_rect() {
        // macOS reports the identical icon rect on `Up` even when the
        // cursor was dragged off the icon, so rect pairing alone would
        // toggle on release anywhere: the supplied cursor must be inside.
        let rect = IRect::new(100.0, 200.0, 24.0, 24.0);
        let now = std::time::Instant::now();
        let mut pairing = TrayClickPairing::default();
        // Cursor inside the icon at release: pairs.
        pairing.on_down(now, rect);
        assert!(pairing.on_up(
            now + std::time::Duration::from_millis(50),
            rect,
            Some((112.0, 212.0))
        ));
        // Same rects, cursor dragged off the icon: does not pair.
        pairing.on_down(now, rect);
        assert!(!pairing.on_up(
            now + std::time::Duration::from_millis(50),
            rect,
            Some((300.0, 212.0))
        ));
        // Just past the right/bottom edges is outside too.
        pairing.on_down(now, rect);
        assert!(!pairing.on_up(
            now + std::time::Duration::from_millis(50),
            rect,
            Some((124.0, 212.0))
        ));
        pairing.on_down(now, rect);
        assert!(!pairing.on_up(
            now + std::time::Duration::from_millis(50),
            rect,
            Some((112.0, 199.0))
        ));
        // No cursor supplied: on macOS pairing fails closed (the cursor is
        // required there); elsewhere rect pairing stands.
        pairing.on_down(now, rect);
        assert_eq!(
            pairing.on_up(now + std::time::Duration::from_millis(50), rect, None),
            !cfg!(target_os = "macos")
        );
    }

    #[test]
    fn blur_only_suppresses_the_toggle_its_own_press_caused() {
        use std::time::Duration;
        let down = std::time::Instant::now() - Duration::from_millis(120);
        // Blur after the press, just before the release: this click's own blur hides.
        assert!(blur_suppresses_toggle(
            down + Duration::from_millis(60),
            Some(down),
            std::time::Instant::now(),
        ));
        // Blur from an unrelated focus loss right before the press: must not swallow it.
        assert!(!blur_suppresses_toggle(
            down - Duration::from_millis(10),
            Some(down),
            std::time::Instant::now(),
        ));
        // No paired press: the fixed recency window applies.
        assert!(blur_suppresses_toggle(
            std::time::Instant::now() - Duration::from_millis(100),
            None,
            std::time::Instant::now(),
        ));
        assert!(!blur_suppresses_toggle(
            std::time::Instant::now() - Duration::from_secs(2),
            None,
            std::time::Instant::now(),
        ));
    }

    #[test]
    fn logical_tray_points_convert_through_the_owning_display() {
        // 1x primary 1920x1080 physical, 2x secondary at physical x=1920, 3840x2160.
        let monitors = [
            PhysicalMonitor {
                x: 0.0,
                y: 0.0,
                w: 1920.0,
                h: 1080.0,
                scale: 1.0,
            },
            PhysicalMonitor {
                x: 1920.0,
                y: 0.0,
                w: 3840.0,
                h: 2160.0,
                scale: 2.0,
            },
        ];
        // Logical point on the 1x display stays put.
        assert_eq!(
            logical_point_to_physical(100.0, 50.0, &monitors),
            Some((100.0, 50.0))
        );
        // Logical point that only lands on the 2x display at its scale converts with 2x
        // (scaling by the first/primary display would put it at x=2500, mid-first-display…).
        assert_eq!(
            logical_point_to_physical(2500.0, 100.0, &monitors),
            Some((5000.0, 200.0))
        );
        assert_eq!(logical_point_to_physical(9000.0, 9000.0, &monitors), None);
        assert!(monitors[1].contains(5000.0, 200.0));
        assert!(!monitors[0].contains(5000.0, 200.0));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn center_pick_prefers_the_deepest_logical_containment() {
        // tao's per-monitor-scaled rects overlap: the 1x display's physical rect
        // (x=1920, 960x540) sits inside the 2x display's (3840x2160 at the origin),
        // so physical first-match would report the 2x display for a point on the 1x,
        // and smallest-area would report the 1x for a point on the 2x whose scaled
        // logical point (1000, 50) also lands inside the 1x rect near its edge.
        let monitors = [
            PhysicalMonitor {
                x: 0.0,
                y: 0.0,
                w: 3840.0,
                h: 2160.0,
                scale: 2.0,
            },
            PhysicalMonitor {
                x: 1920.0,
                y: 0.0,
                w: 960.0,
                h: 540.0,
                scale: 1.0,
            },
        ];
        // (2000, 100): on the 1x it is 80pt from the left edge (margin 80/960);
        // on the 2x its logical point (1000, 50) is deeper (top margin 50/1080 is
        // still larger normalized than on the 1x's left edge) — the deep match wins.
        let picked = scale_consistent_monitor_for_point(&monitors, 2000.0, 100.0).unwrap();
        assert_eq!(picked.scale, 2.0);
        // A point deep inside the 1x display (its center) picks the 1x.
        let picked = scale_consistent_monitor_for_point(&monitors, 2400.0, 270.0).unwrap();
        assert_eq!(picked.scale, 1.0);
        // A point only the 2x display logically owns still picks it.
        let picked = scale_consistent_monitor_for_point(&monitors, 100.0, 100.0).unwrap();
        assert_eq!(picked.scale, 2.0);
    }
}
