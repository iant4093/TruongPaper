//! Smart Pause loop: every 250 ms (`POLICY_POLL_INTERVAL`) while the policy is
//! changing, backing off to once a second after a stable stretch, evaluate each monitor's
//! playback policy (fullscreen / maximized occlusion, battery, display sleep) and emit
//! `policy://state-changed` on transitions tracked by `truongpaper_platform::PolicyMonitor`.

use crate::host::WallpaperHost;
use crate::models::{PolicyStatePayload, EVENT_POLICY_STATE_CHANGED};
use parking_lot::Mutex;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};
use truongpaper_core::AppSettings;
use truongpaper_platform::{
    apply_system_policy, BatteryPolicy, MonitorPlaybackPolicy, OcclusionPrefs, PolicyMonitor,
    SystemPowerState, POLICY_POLL_INTERVAL,
};

/// Monitor list and battery state are refreshed every 2 s instead of every tick: both require
/// OS round-trips (the monitor list comes from the shared cache in `desktop_host`).
const SLOW_REFRESH: std::time::Duration = std::time::Duration::from_secs(2);
/// Ticks without any policy change after which polling backs off.
const STABLE_TICKS_BEFORE_BACKOFF: u32 = 8;
/// Poll interval once the policy has been stable (window list queries are the main cost).
const STABLE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Poll interval for the next tick: fast while things are changing, 1 Hz when stable.
pub fn next_poll_interval(stable_ticks: u32) -> std::time::Duration {
    if stable_ticks >= STABLE_TICKS_BEFORE_BACKOFF {
        STABLE_POLL_INTERVAL
    } else {
        POLICY_POLL_INTERVAL
    }
}

/// One evaluated tick: combines per-monitor occlusion with system state and returns the
/// transitions to publish (pure; unit tested).
pub fn evaluate_tick(
    pm: &mut PolicyMonitor,
    occlusion: &[(String, MonitorPlaybackPolicy)],
    system: SystemPowerState,
    battery: BatteryPolicy,
) -> Vec<PolicyStatePayload> {
    // An empty occlusion list is an incomplete enumeration, not "every
    // monitor unplugged": feeding it through would forget every tracked
    // policy below (`retain_monitors` with an empty set), and the next good
    // refresh would re-announce unchanged states as new transitions.
    // Preserve the prior tracked state and report no changes.
    if occlusion.is_empty() {
        return Vec::new();
    }
    let mut changes = Vec::new();
    for (id, occ) in occlusion {
        let decision = apply_system_policy(*occ, system, battery);
        if let Some(changed) = pm.update(id, decision) {
            changes.push(PolicyStatePayload {
                monitor_id: id.clone(),
                state: changed.as_str(),
            });
        }
    }
    pm.retain_monitors(occlusion.iter().map(|(id, _)| id.as_str()));
    changes
}

/// Splits one tick's transitions into the ones to announce to the frontend. Only while
/// `seed_new` (the launch pass) is a monitor's first sighting seeded silently — recorded in
/// `seeded` and applied to the host by the caller, but not emitted: the initial `Playing`
/// (or an already-paused state at launch) is not a transition, and there is no
/// frontend-ready event to replay it after. A monitor that (re)appears after launch is a
/// real transition (its display just changed), so its first policy is announced like any
/// other; the frontend's own re-seed on `monitors://changed` is a separate concern. Pure;
/// unit tested.
pub fn transitions_to_announce(
    seeded: &mut std::collections::HashSet<String>,
    changes: Vec<PolicyStatePayload>,
    live: impl IntoIterator<Item = String>,
    seed_new: bool,
) -> Vec<PolicyStatePayload> {
    let live: Vec<String> = live.into_iter().collect();
    // An empty live set is an incomplete enumeration (see `evaluate_tick`):
    // retaining against it would forget every seeded monitor, and its next
    // good sighting would re-announce as a fresh transition. Preserve the
    // seeded set; the changes pass through the seed filter below unchanged.
    if !live.is_empty() {
        let live: std::collections::HashSet<&str> = live.iter().map(|id| id.as_str()).collect();
        seeded.retain(|id| live.contains(id.as_str()));
    }
    changes
        .into_iter()
        .filter(|change| {
            if seeded.contains(&change.monitor_id) {
                true
            } else if seed_new {
                seeded.insert(change.monitor_id.clone());
                false
            } else {
                true
            }
        })
        .collect()
}

/// The tracked policy to re-apply to the host for one monitor, decided by
/// comparing the PolicyMonitor's tracked policy against the policy the host
/// entry currently holds (`None` = no host entry, whose effective policy is
/// the `MonitorRuntime::default` `Playing`). Host policy is otherwise only
/// applied on PolicyMonitor transitions (see the spawn loop): a transient
/// disconnect prunes the host entry and its recreation defaults to
/// `Playing`, while the tracked policy still says e.g. paused — with no
/// transition ever coming, the recreated entry would play forever. So a
/// mismatch reapplies immediately; a missing entry whose tracked policy is
/// the `Playing` default needs nothing (creating an entry just to record
/// the default would bump the host epoch for no state change). Pure; unit
/// tested.
fn host_policy_reapply(
    tracked: Option<MonitorPlaybackPolicy>,
    host: Option<MonitorPlaybackPolicy>,
) -> Option<MonitorPlaybackPolicy> {
    match (tracked, host) {
        (Some(tracked), Some(current)) if tracked != current => Some(tracked),
        (Some(MonitorPlaybackPolicy::Playing), None) => None,
        (Some(tracked), None) => Some(tracked),
        _ => None,
    }
}

/// Whether a freshly enumerated monitor list may replace the prior one.
/// An empty list never replaces a known one (incomplete enumeration), and a
/// list missing previously known monitors is only accepted once the *same*
/// list is enumerated twice in a row: a one-off partial enumeration (a
/// per-monitor query failing mid-enumeration) keeps the prior list, while a
/// genuine unplug is confirmed by the next refresh (2 s later) and accepted.
/// `pending` carries the first suspect list between refreshes. Pure.
///
/// The two enumerations must be *distinct*: `stamp` identifies the
/// enumeration `next` came from (the shared cache's store sequence on
/// macOS/other, a per-refresh counter where the probe enumerates fresh).
/// The monitor cache's TTL (5 s) outlives this loop's 2 s refresh cadence,
/// so two reads of one cached snapshot used to count as two confirmations
/// and accept a partial list with no fresh enumeration ever taken.
fn enumeration_acceptable(
    prior: &[String],
    next: &[String],
    pending: &mut Option<(Vec<String>, u64)>,
    stamp: u64,
) -> bool {
    if next.is_empty() {
        return prior.is_empty();
    }
    if prior.is_empty() {
        *pending = None;
        return true;
    }
    if prior.iter().all(|id| next.iter().any(|n| n == id)) {
        *pending = None;
        return true;
    }
    let mut sorted = next.to_vec();
    sorted.sort();
    match pending.as_ref() {
        Some((pending_list, pending_stamp))
            if *pending_list == sorted && *pending_stamp != stamp =>
        {
            *pending = None;
            true
        }
        Some((pending_list, _)) if *pending_list == sorted => {
            // Same list from the same enumeration (a cache hit): not a
            // second confirmation. Keep the original stamp so a later
            // fresh enumeration of the same list still confirms.
            false
        }
        _ => {
            *pending = Some((sorted, stamp));
            false
        }
    }
}

/// The monitor list for one Smart Pause refresh, with its enumeration stamp.
///
/// Normally the shared cache's stamped snapshot suffices (cache hits return
/// the same stamp, which [`enumeration_acceptable`] already refuses to count
/// as a second confirmation). But when a suspect partial list is pending and
/// this read is still that *same* cached enumeration (stamp unchanged), the
/// confirmation probe must be a fresh enumeration, never a cache hit: bypass
/// the cache (invalidate, then re-read stamped) so the confirming list comes
/// from a query made now, with a new store sequence. This closes any residual
/// stamp-collision path (e.g. another caller's store serving as the
/// "confirmation") — a partial list is only ever accepted after a fresh
/// enumeration returns it again.
#[cfg(not(target_os = "windows"))]
fn fresh_or_cached_monitors(
    app: &AppHandle,
    pending_enumeration: &Option<(Vec<String>, u64)>,
) -> (Vec<crate::commands::monitor::LiveMonitor>, u64) {
    let (cached, stamp) = crate::desktop_host::live_monitors_cached_stamped(app);
    let same_as_pending = pending_enumeration
        .as_ref()
        .is_some_and(|(_, pending_stamp)| *pending_stamp == stamp);
    if same_as_pending {
        crate::desktop_host::invalidate_live_monitors();
        return crate::desktop_host::live_monitors_cached_stamped(app);
    }
    (cached, stamp)
}

/// Raw occlusion evidence for one monitor, independent of prefs: whether a
/// fullscreen-class window covers it and whether a maximized-class window
/// covers it. Both booleans are stored (never a single prefs-filtered
/// label): storing only the derived label (fullscreen precedence) loses
/// the maximized evidence underneath a fullscreen window, so disabling
/// fullscreen pausing during an outage replayed `Playing` even though a
/// maximized window still covered the monitor with maximized pausing on.
/// The effective decision is re-derived from both booleans under the live
/// prefs ([`effective_decision_from_raw`]) — at store time and at replay.
#[allow(dead_code)] // Windows/macOS evaluate + tests use it; other targets store no raw decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct RawOcclusion {
    fullscreen_covering: bool,
    maximized_covering: bool,
}

/// Derives [`RawOcclusion`] from one window snapshot: the same
/// fullscreen/maximized classification as
/// `truongpaper_platform::decide_occlusion_snapshot`, but recording both
/// covering kinds instead of returning the first match under one prefs set.
#[allow(dead_code)] // Windows/macOS evaluate + tests use it; other targets store no raw decisions.
fn raw_occlusion_from_snapshot(
    monitor_rect: truongpaper_platform::ScreenRect,
    work_area_rect: truongpaper_platform::ScreenRect,
    snapshot: &truongpaper_platform::WindowSnapshot,
) -> RawOcclusion {
    let fullscreen_covering = (!snapshot.foreground_zoomed
        && snapshot
            .foreground
            .is_some_and(|fg| fg.covers(&monitor_rect)))
        || snapshot
            .windows
            .iter()
            .any(|w| !w.zoomed && w.rect.covers(&monitor_rect));
    let work_area = work_area_rect.area();
    // Same rule as `decide_occlusion_snapshot`: a zoomed foreground counts
    // at >=92% of the work area, and so does an *unzoomed* foreground that
    // covers >=92% without covering the whole monitor (a whole-monitor
    // unzoomed foreground is fullscreen-class, handled above). Requiring
    // the zoomed bit here dropped that evidence from the stored raw
    // decision, so an outage replay missed a maximized pause the live
    // policy would have reported.
    let foreground_maximized = snapshot.foreground.is_some_and(|fg| {
        (snapshot.foreground_zoomed || !fg.covers(&monitor_rect))
            && fg.intersection_area(&work_area_rect) * 100.0
                >= work_area * truongpaper_platform::policy::WIN32_MAXIMIZED_COVERAGE_PERCENT
    });
    let maximized_covering = work_area > 0.0
        && (foreground_maximized
            || snapshot.windows.iter().any(|w| {
                (w.zoomed && w.rect.covers(&monitor_rect))
                    || (!w.rect.covers(&monitor_rect)
                        && w.rect.intersection_area(&work_area_rect) * 100.0
                            >= work_area
                                * truongpaper_platform::policy::WIN32_MAXIMIZED_COVERAGE_PERCENT)
            }));
    RawOcclusion {
        fullscreen_covering,
        maximized_covering,
    }
}

/// Derives the effective decision from raw occlusion evidence under the
/// *current* prefs (pure; unit tested): fullscreen evidence pauses only
/// while fullscreen pausing is on, else maximized evidence pauses only
/// while maximized pausing is on, else the monitor plays. A decision
/// recorded while pausing was enabled must not keep a monitor paused after
/// the user disables that pause kind during a snapshot outage; and raw
/// evidence recorded while pausing was *disabled* (effective `Playing`)
/// replays as the pause once the user enables it during the outage —
/// storing the prefs-filtered decision instead of both raw booleans lost
/// exactly that enable (and any maximized evidence under a fullscreen one).
#[allow(dead_code)] // Windows/macOS evaluate + tests use it; other targets store no raw decisions.
fn effective_decision_from_raw(raw: RawOcclusion, prefs: OcclusionPrefs) -> MonitorPlaybackPolicy {
    if raw.fullscreen_covering && prefs.pause_on_fullscreen {
        MonitorPlaybackPolicy::PausedFullscreen
    } else if raw.maximized_covering && prefs.pause_on_maximized {
        MonitorPlaybackPolicy::PausedMaximized
    } else {
        MonitorPlaybackPolicy::Playing
    }
}

fn prefs_from(settings: &AppSettings) -> (OcclusionPrefs, BatteryPolicy) {
    (
        OcclusionPrefs {
            pause_on_fullscreen: settings.pause_on_fullscreen,
            pause_on_maximized: settings.pause_on_maximized,
        },
        BatteryPolicy::from_setting(&settings.battery_policy),
    )
}

/// Derives [`RawOcclusion`] from macOS window bounds: the same
/// fullscreen/maximized coverage classification as
/// `truongpaper_platform::decide_occlusion_by_coverage` (a window is
/// fullscreen-class at >= `MACOS_FULLSCREEN_COVERAGE` of the monitor,
/// else maximized-class at >= `MACOS_MAXIMIZED_COVERAGE`), but recording
/// both covering kinds prefs-independently instead of returning the
/// first match under one prefs set.
#[cfg(target_os = "macos")]
fn raw_occlusion_by_coverage(
    monitor: truongpaper_platform::ScreenRect,
    windows: &[truongpaper_platform::ScreenRect],
) -> RawOcclusion {
    let monitor_area = monitor.area().max(1.0);
    let mut raw = RawOcclusion::default();
    for w in windows {
        let inter_area = monitor.intersection_area(w);
        if inter_area <= 0.0 {
            continue;
        }
        if inter_area >= monitor_area * truongpaper_platform::policy::MACOS_FULLSCREEN_COVERAGE {
            raw.fullscreen_covering = true;
        } else if inter_area
            >= monitor_area * truongpaper_platform::policy::MACOS_MAXIMIZED_COVERAGE
        {
            raw.maximized_covering = true;
        }
    }
    raw
}

/// macOS per-monitor decisions for one tick (pure apart from `last`):
/// a known window list (`Some`, however many windows the platform query
/// skipped while building it — that completeness is the platform side's
/// concern) derives the RAW evidence, records it, and reports the
/// effective decision under the current prefs; an UNKNOWN list (`None`,
/// round-38 — the CGWindowList query failed) re-derives each monitor's
/// decision from its last recorded raw evidence under the *current*
/// prefs instead of flapping to `Playing` (a monitor with no recorded
/// evidence keeps the `Playing` default). Replayed decisions are not
/// re-recorded, so the stored value remains the last REAL (known-list)
/// evidence — toggling a pause kind during the outage re-derives in both
/// directions, exactly like the Windows hold.
#[cfg(target_os = "macos")]
fn macos_occlusion_decisions(
    monitors: &[(String, truongpaper_platform::ScreenRect)],
    windows: Option<&[truongpaper_platform::ScreenRect]>,
    prefs: OcclusionPrefs,
    last: &mut std::collections::HashMap<String, RawOcclusion>,
) -> Vec<(String, MonitorPlaybackPolicy)> {
    match windows {
        Some(windows) => monitors
            .iter()
            .map(|(id, rect)| {
                let raw = raw_occlusion_by_coverage(*rect, windows);
                last.insert(id.clone(), raw);
                (id.clone(), effective_decision_from_raw(raw, prefs))
            })
            .collect(),
        None => monitors
            .iter()
            .map(|(id, _)| {
                let raw = last.get(id).copied().unwrap_or_default();
                (id.clone(), effective_decision_from_raw(raw, prefs))
            })
            .collect(),
    }
}

#[cfg(target_os = "macos")]
struct OcclusionProbe {
    monitors: Vec<(String, truongpaper_platform::ScreenRect)>,
    pending_enumeration: Option<(Vec<String>, u64)>,
    /// Last known-list *raw* occlusion evidence per monitor, held across
    /// an unknown window-list tick (round-38, see
    /// `macos_occlusion_decisions`): prefs-independent booleans, never a
    /// prefs-filtered decision label.
    last_real_decisions: std::collections::HashMap<String, RawOcclusion>,
}

#[cfg(target_os = "macos")]
impl OcclusionProbe {
    fn new() -> Self {
        Self {
            monitors: Vec::new(),
            pending_enumeration: None,
            last_real_decisions: std::collections::HashMap::new(),
        }
    }

    fn refresh_monitors(&mut self, app: &AppHandle) {
        let (cached, stamp) = fresh_or_cached_monitors(app, &mut self.pending_enumeration);
        let next: Vec<(String, truongpaper_platform::ScreenRect)> = cached
            .into_iter()
            .map(|m| {
                let (x, y, w, h) = m.logical_rect();
                (m.id, truongpaper_platform::ScreenRect::new(x, y, w, h))
            })
            .collect();
        let prior: Vec<String> = self.monitors.iter().map(|(id, _)| id.clone()).collect();
        let ids: Vec<String> = next.iter().map(|(id, _)| id.clone()).collect();
        if enumeration_acceptable(&prior, &ids, &mut self.pending_enumeration, stamp) {
            self.monitors = next;
        }
        // Forget held evidence for monitors no longer enumerated (a
        // replugged display starts from a fresh known-list decision).
        let current_ids: std::collections::HashSet<&str> =
            self.monitors.iter().map(|(id, _)| id.as_str()).collect();
        self.last_real_decisions
            .retain(|id, _| current_ids.contains(id.as_str()));
    }

    fn evaluate(&mut self, prefs: OcclusionPrefs) -> Vec<(String, MonitorPlaybackPolicy)> {
        // Always query, even with both pause kinds off: the raw evidence
        // recorded for an outage replay must classify a covering window
        // present *now* (effective `Playing` while prefs are off), or
        // enabling pausing during a later outage would replay `Playing`
        // forever. Fabricating `Some(&[])` prefs-off stored exactly that
        // bogus evidence. `None` = unknown window list (round-38): hold
        // the previous evidence (no `Playing` flap).
        let windows_owned = truongpaper_platform::cursor::query_normal_window_bounds_macos();
        let windows = windows_owned.as_deref();
        macos_occlusion_decisions(
            &self.monitors,
            windows,
            prefs,
            &mut self.last_real_decisions,
        )
    }
}

#[cfg(target_os = "windows")]
struct OcclusionProbe {
    desktop: Option<truongpaper_platform::win_desktop::DesktopHandles>,
    monitors: Vec<truongpaper_platform::win_desktop::Win32MonitorDesc>,
    setup_attempts: u32,
    last_setup: Option<std::time::Instant>,
    pending_enumeration: Option<(Vec<String>, u64)>,
    enumeration_stamp: u64,
    /// Last *raw* occlusion evidence per monitor, replayed while the desktop
    /// snapshot is missing (below): a missing snapshot is not "nothing
    /// covering the wallpaper", so defaulting to `Playing` would spuriously
    /// unpause a fullscreen/maximized-paused monitor until handles return.
    /// The stored evidence is raw — both fullscreen-covering and
    /// maximized-covering booleans, independent of prefs (see
    /// [`RawOcclusion`]) — never a single prefs-filtered label: a snapshot
    /// taken while pausing was off stored `Playing` under a covering
    /// window, and enabling pausing during the outage then replayed
    /// `Playing` forever; and a fullscreen label hid any maximized
    /// evidence underneath it. Replayed (effective) decisions are likewise
    /// never stored here, so toggling a pause kind during an outage
    /// re-derives from the raw evidence in both directions.
    last_real_decisions: std::collections::HashMap<String, RawOcclusion>,
}

#[cfg(target_os = "windows")]
impl OcclusionProbe {
    fn new() -> Self {
        Self {
            desktop: None,
            monitors: Vec::new(),
            setup_attempts: 0,
            last_setup: None,
            pending_enumeration: None,
            enumeration_stamp: 0,
            last_real_decisions: std::collections::HashMap::new(),
        }
    }

    fn refresh_monitors(&mut self, _app: &AppHandle) {
        // SAFETY: plain Win32 enumeration / window lookups on this dedicated thread.
        unsafe {
            // Explorer restarted: the cached handles are gone, look them up again.
            if self.desktop.is_some_and(|d| {
                !windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(d.progman)).as_bool()
            }) {
                self.desktop = None;
                self.setup_attempts = 0;
            }
            if self.desktop.is_none()
                && crate::desktop_host::desktop_lookup_due(
                    &mut self.setup_attempts,
                    &mut self.last_setup,
                )
            {
                self.desktop = truongpaper_platform::win_desktop::setup_desktop_layer();
            }
            // `enumerate_monitors_win32` discards the enumeration's
            // completeness flag (its snapshot sibling is crate-private to the
            // platform crate), so a partial/empty list is gated here: keep
            // the prior list until the same enumeration repeats (a genuine
            // unplug) instead of forgetting tracked monitors on a transient
            // per-monitor query failure.
            let next = truongpaper_platform::win_desktop::enumerate_monitors_win32();
            // Every call above enumerated fresh, so each refresh is its own
            // distinct stamp.
            self.enumeration_stamp = self.enumeration_stamp.wrapping_add(1);
            let stamp = self.enumeration_stamp;
            let prior: Vec<String> = self.monitors.iter().map(|m| m.monitor_id.clone()).collect();
            let ids: Vec<String> = next.iter().map(|m| m.monitor_id.clone()).collect();
            if enumeration_acceptable(&prior, &ids, &mut self.pending_enumeration, stamp) {
                self.monitors = next;
            }
            // Forget preserved decisions for monitors no longer enumerated:
            // a replugged display starts from a fresh decision, not the
            // occlusion state from before it was unplugged.
            let current_ids: std::collections::HashSet<&str> = self
                .monitors
                .iter()
                .map(|m| m.monitor_id.as_str())
                .collect();
            self.last_real_decisions
                .retain(|id, _| current_ids.contains(id.as_str()));
        }
    }

    fn evaluate(&mut self, prefs: OcclusionPrefs) -> Vec<(String, MonitorPlaybackPolicy)> {
        // One window enumeration per tick, shared by every monitor's decision (previously
        // EnumWindows ran once per monitor, at 4 Hz with fast polling).
        // SAFETY: handles come from setup_desktop_layer on this thread.
        // Always collect non-foreground windows, even while both pause kinds
        // are off: the raw decision stored for outage replay must classify
        // a covering non-foreground window that is present *now*, because a
        // later enable during an outage replays from it (a foreground-only
        // snapshot under prefs-off stored a bogus raw `Playing` for a
        // monitor actually covered). The enumeration cost is one EnumWindows
        // per tick, shared by every monitor.
        let snapshot = self.desktop.as_ref().map(|handles| unsafe {
            truongpaper_platform::policy::collect_window_snapshot_win32(handles, true)
        });
        let mut out = Vec::with_capacity(self.monitors.len());
        for m in &self.monitors {
            let decision = match &snapshot {
                Some(snapshot) => {
                    // Store the RAW evidence (both covering kinds,
                    // prefs-independent); the effective decision for this
                    // tick derives from it under the live prefs — the same
                    // derivation replay applies during an outage, so both
                    // directions (and both kinds) of a mid-outage toggle work.
                    let raw = raw_occlusion_from_snapshot(
                        truongpaper_platform::ScreenRect::from_ltrb(
                            f64::from(m.monitor_rect.left),
                            f64::from(m.monitor_rect.top),
                            f64::from(m.monitor_rect.right),
                            f64::from(m.monitor_rect.bottom),
                        ),
                        truongpaper_platform::ScreenRect::from_ltrb(
                            f64::from(m.work_rect.left),
                            f64::from(m.work_rect.top),
                            f64::from(m.work_rect.right),
                            f64::from(m.work_rect.bottom),
                        ),
                        snapshot,
                    );
                    self.last_real_decisions.insert(m.monitor_id.clone(), raw);
                    effective_decision_from_raw(raw, prefs)
                }
                // No desktop handles (Explorer restart / setup not yet due):
                // preserve the last real decision per monitor instead of
                // defaulting to `Playing`, which spuriously unpaused a
                // fullscreen/maximized-paused monitor for the gap. A monitor
                // with no prior decision yet keeps the `Playing` default.
                None => {
                    // Replay the last REAL decision, re-evaluated against
                    // the current prefs each tick: disabling
                    // fullscreen/maximized pausing during the outage must
                    // unpause now, not when the snapshot returns. The
                    // replayed effective decision is deliberately NOT stored
                    // over the real one: storing the prefs-downgraded
                    // `Playing` would make a later re-enable during the same
                    // outage stay `Playing`, because the replay would then
                    // start from the downgraded value instead of the real
                    // pause it came from.
                    let last_real = self
                        .last_real_decisions
                        .get(&m.monitor_id)
                        .copied()
                        .unwrap_or_default();
                    effective_decision_from_raw(last_real, prefs)
                }
            };
            out.push((m.monitor_id.clone(), decision));
        }
        out
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
struct OcclusionProbe {
    monitors: Vec<String>,
    pending_enumeration: Option<(Vec<String>, u64)>,
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl OcclusionProbe {
    fn new() -> Self {
        Self {
            monitors: Vec::new(),
            pending_enumeration: None,
        }
    }

    fn refresh_monitors(&mut self, app: &AppHandle) {
        let (cached, stamp) = fresh_or_cached_monitors(app, &mut self.pending_enumeration);
        let next: Vec<String> = cached.into_iter().map(|m| m.id).collect();
        if enumeration_acceptable(
            &self.monitors.clone(),
            &next,
            &mut self.pending_enumeration,
            stamp,
        ) {
            self.monitors = next;
        }
    }

    fn evaluate(&mut self, _prefs: OcclusionPrefs) -> Vec<(String, MonitorPlaybackPolicy)> {
        self.monitors
            .iter()
            .map(|id| (id.clone(), MonitorPlaybackPolicy::Playing))
            .collect()
    }
}

/// Spawns the dedicated Smart Pause thread for the lifetime of the process.
pub fn spawn(app: AppHandle, settings: Arc<Mutex<AppSettings>>, host: Arc<WallpaperHost>) {
    let spawned = std::thread::Builder::new()
        .name("truongpaper-smart-pause".into())
        .spawn(move || {
            let mut pm = PolicyMonitor::new();
            // Monitors whose initial policy was seeded silently (see `transitions_to_announce`).
            let mut seeded: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut probe = OcclusionProbe::new();
            let mut on_battery = false;
            let mut refresh_at = std::time::Instant::now();
            let mut first = true;
            // Only the first evaluated pass seeds silently (see `transitions_to_announce`).
            let mut seeding = true;
            let mut stable_ticks: u32 = 0;
            loop {
                if first || refresh_at.elapsed() >= SLOW_REFRESH {
                    first = false;
                    probe.refresh_monitors(&app);
                    on_battery = truongpaper_platform::is_on_battery_or_low_power();
                    refresh_at = std::time::Instant::now();
                }

                let (prefs, battery) = prefs_from(&settings.lock());
                let system = SystemPowerState {
                    on_battery_or_low_power: on_battery,
                    display_asleep: crate::power::rendering_suspended(),
                };
                let occlusion = probe.evaluate(prefs);
                // Empty evaluation = no complete enumeration yet (startup, or
                // every refresh so far came back empty): skip the tick entirely
                // so PolicyMonitor/seeded/host policies keep their prior state
                // instead of forgetting all monitors and re-announcing them as
                // new on the next good refresh.
                if occlusion.is_empty() {
                    // Count empty ticks toward the stable backoff: a headless
                    // run (no displays enumerated yet) otherwise polls at
                    // 250 ms forever, re-enumerating windows every tick,
                    // because `stable_ticks` only advanced on evaluated ticks.
                    stable_ticks = stable_ticks.saturating_add(1);
                    std::thread::sleep(next_poll_interval(stable_ticks));
                    continue;
                }
                let changes = evaluate_tick(&mut pm, &occlusion, system, battery);
                stable_ticks = if changes.is_empty() {
                    stable_ticks.saturating_add(1)
                } else {
                    0
                };
                // Apply every transition to the host (including silently seeded first
                // sightings); emit only the ones after a monitor's initial state.
                let announce = transitions_to_announce(
                    &mut seeded,
                    changes.clone(),
                    occlusion.iter().map(|(id, _)| id.clone()),
                    seeding,
                );
                // Keep seeding until a tick actually sees a monitor: a zero-monitor first
                // tick (displays not enumerated yet) must not end the launch pass, or the
                // first real sightings would be announced as transitions.
                if !occlusion.is_empty() {
                    seeding = false;
                }
                for change in &changes {
                    if let Some(policy) = pm.get(&change.monitor_id) {
                        host.set_policy(&change.monitor_id, policy);
                    }
                }
                // Re-apply the tracked policy to any host entry that no
                // transition covered: a transient disconnect can prune
                // and recreate the entry at the `Playing` default while
                // the tracked policy never changed, so the loop above
                // (transitions only) would never re-apply it. Checked
                // every tick against the host's recorded policy, so the
                // re-application happens on the first tick after the
                // recreation (and only then — a match is a no-op).
                for (monitor_id, _) in &occlusion {
                    if let Some(policy) =
                        host_policy_reapply(pm.get(monitor_id), host.policy(monitor_id))
                    {
                        host.set_policy(monitor_id, policy);
                    }
                }
                for change in announce {
                    let _ = app.emit(EVENT_POLICY_STATE_CHANGED, change);
                }
                std::thread::sleep(next_poll_interval(stable_ticks));
            }
        });
    if let Err(err) = spawned {
        tracing::error!("failed to start Smart Pause thread: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_emits_only_transitions_and_applies_system_state() {
        let mut pm = PolicyMonitor::new();
        let occ = vec![
            ("A".to_string(), MonitorPlaybackPolicy::Playing),
            ("B".to_string(), MonitorPlaybackPolicy::PausedFullscreen),
        ];
        let idle = SystemPowerState::default();
        let first = evaluate_tick(&mut pm, &occ, idle, BatteryPolicy::PauseAnimations);
        assert_eq!(first.len(), 2);
        assert_eq!(first[1].state, "paused_fullscreen");
        assert!(evaluate_tick(&mut pm, &occ, idle, BatteryPolicy::PauseAnimations).is_empty());

        let battery = SystemPowerState {
            on_battery_or_low_power: true,
            display_asleep: false,
        };
        let changes = evaluate_tick(&mut pm, &occ, battery, BatteryPolicy::PauseAnimations);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].monitor_id, "A");
        assert_eq!(changes[0].state, "paused_battery");

        let asleep = SystemPowerState {
            on_battery_or_low_power: false,
            display_asleep: true,
        };
        let changes = evaluate_tick(&mut pm, &occ[..1], asleep, BatteryPolicy::Continue);
        assert_eq!(changes[0].state, "paused_display_sleep");
        // Unplugged monitor B is forgotten and re-reported when it comes back.
        assert_eq!(pm.get("B"), None);
    }

    #[test]
    fn replayed_decision_is_reevaluated_against_current_prefs() {
        let both_off = OcclusionPrefs {
            pause_on_fullscreen: false,
            pause_on_maximized: false,
        };
        let fullscreen_only = OcclusionPrefs {
            pause_on_fullscreen: true,
            pause_on_maximized: false,
        };
        let fullscreen_only_evidence = RawOcclusion {
            fullscreen_covering: true,
            maximized_covering: false,
        };
        let maximized_only_evidence = RawOcclusion {
            fullscreen_covering: false,
            maximized_covering: true,
        };
        let both_evidence = RawOcclusion {
            fullscreen_covering: true,
            maximized_covering: true,
        };
        let maximized_only_prefs = OcclusionPrefs {
            pause_on_fullscreen: false,
            pause_on_maximized: true,
        };
        // Disabling the pause kind during an outage unpauses the replay...
        assert_eq!(
            effective_decision_from_raw(fullscreen_only_evidence, both_off),
            MonitorPlaybackPolicy::Playing
        );
        assert_eq!(
            effective_decision_from_raw(maximized_only_evidence, both_off),
            MonitorPlaybackPolicy::Playing
        );
        // ...while still-enabled kinds replay as-is.
        assert_eq!(
            effective_decision_from_raw(fullscreen_only_evidence, fullscreen_only),
            MonitorPlaybackPolicy::PausedFullscreen
        );
        assert_eq!(
            effective_decision_from_raw(maximized_only_evidence, fullscreen_only),
            MonitorPlaybackPolicy::Playing
        );
        assert_eq!(
            effective_decision_from_raw(RawOcclusion::default(), both_off),
            MonitorPlaybackPolicy::Playing
        );
        // Both kinds covering: fullscreen wins while its pref is on, and
        // the maximized evidence underneath it still pauses once the
        // fullscreen pref is disabled — a single stored fullscreen label
        // would have replayed `Playing` there.
        assert_eq!(
            effective_decision_from_raw(both_evidence, maximized_only_prefs),
            MonitorPlaybackPolicy::PausedMaximized
        );
        assert_eq!(
            effective_decision_from_raw(both_evidence, fullscreen_only),
            MonitorPlaybackPolicy::PausedFullscreen
        );
        // Replay is recomputed from the last REAL evidence each tick (the
        // Windows outage path never stores the replayed effective decision):
        // disabling unpauses, then re-enabling during the same outage pauses
        // again — storing the intermediate `Playing` would lose that.
        let last_real = fullscreen_only_evidence;
        assert_eq!(
            effective_decision_from_raw(last_real, both_off),
            MonitorPlaybackPolicy::Playing
        );
        assert_eq!(
            effective_decision_from_raw(last_real, fullscreen_only),
            MonitorPlaybackPolicy::PausedFullscreen
        );
    }

    #[test]
    fn raw_decision_recorded_under_prefs_off_replays_when_enabled() {
        // A non-foreground fullscreen window covers the monitor. The raw
        // (prefs-independent) decision is PausedFullscreen; the effective
        // decision while pausing is off is Playing — but what is *stored*
        // for replay is the raw one, so enabling fullscreen pausing during
        // a snapshot outage pauses from the stored raw decision instead of
        // staying Playing on the prefs-filtered value seen at store time.
        let monitor = truongpaper_platform::ScreenRect::from_ltrb(0.0, 0.0, 1000.0, 1000.0);
        let snapshot = truongpaper_platform::WindowSnapshot {
            foreground: None,
            foreground_zoomed: false,
            windows: vec![truongpaper_platform::SnapshotWindow {
                rect: monitor,
                zoomed: false,
            }],
        };
        let raw = raw_occlusion_from_snapshot(monitor, monitor, &snapshot);
        assert_eq!(
            raw,
            RawOcclusion {
                fullscreen_covering: true,
                maximized_covering: false,
            }
        );
        let both_off = OcclusionPrefs {
            pause_on_fullscreen: false,
            pause_on_maximized: false,
        };
        let fullscreen_only = OcclusionPrefs {
            pause_on_fullscreen: true,
            pause_on_maximized: false,
        };
        // Effective at store time (prefs off): Playing...
        assert_eq!(
            effective_decision_from_raw(raw, both_off),
            MonitorPlaybackPolicy::Playing
        );
        // ...but replaying the stored RAW evidence after a mid-outage
        // enable pauses, and disabling again unpauses (both directions).
        assert_eq!(
            effective_decision_from_raw(raw, fullscreen_only),
            MonitorPlaybackPolicy::PausedFullscreen
        );
    }

    #[test]
    fn unzoomed_foreground_over_92pct_is_maximized_evidence_in_the_raw_twin() {
        // The live policy (`decide_occlusion_snapshot`) counts an unzoomed
        // foreground covering >=92% of the work area — but not the whole
        // monitor — as maximized. The raw twin must store the same
        // evidence, or an outage replay stays `Playing` under maximized
        // pausing after a mid-outage enable.
        let monitor = truongpaper_platform::ScreenRect::from_ltrb(0.0, 0.0, 1000.0, 1000.0);
        let fg = truongpaper_platform::ScreenRect::from_ltrb(0.0, 0.0, 970.0, 980.0);
        let snapshot = truongpaper_platform::WindowSnapshot {
            foreground: Some(fg),
            foreground_zoomed: false,
            windows: Vec::new(),
        };
        let raw = raw_occlusion_from_snapshot(monitor, monitor, &snapshot);
        assert_eq!(
            raw,
            RawOcclusion {
                fullscreen_covering: false,
                maximized_covering: true,
            }
        );
        let maximized_only = OcclusionPrefs {
            pause_on_fullscreen: false,
            pause_on_maximized: true,
        };
        assert_eq!(
            effective_decision_from_raw(raw, maximized_only),
            MonitorPlaybackPolicy::PausedMaximized
        );
        // A whole-monitor unzoomed foreground stays fullscreen-class only:
        // it must not double-count as maximized evidence.
        let whole = truongpaper_platform::WindowSnapshot {
            foreground: Some(monitor),
            foreground_zoomed: false,
            windows: Vec::new(),
        };
        assert_eq!(
            raw_occlusion_from_snapshot(monitor, monitor, &whole),
            RawOcclusion {
                fullscreen_covering: true,
                maximized_covering: false,
            }
        );
    }

    #[test]
    fn first_sighting_is_seeded_silently_later_transitions_announce() {
        let change = |id: &str, state: &'static str| PolicyStatePayload {
            monitor_id: id.to_string(),
            state,
        };
        let mut seeded = std::collections::HashSet::new();
        // Launch-pass first sightings (initial Playing and already-paused alike) announce
        // nothing.
        let first = transitions_to_announce(
            &mut seeded,
            vec![change("A", "playing"), change("B", "paused_fullscreen")],
            ["A".to_string(), "B".to_string()],
            true,
        );
        assert!(first.is_empty());
        assert_eq!(seeded.len(), 2);
        // A later transition announces; a steady state announces nothing (no change passed).
        let second = transitions_to_announce(
            &mut seeded,
            vec![change("A", "paused_maximized")],
            ["A".to_string(), "B".to_string()],
            false,
        );
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].monitor_id, "A");
        assert_eq!(second[0].state, "paused_maximized");
        // B unplugged and replugged after launch: forgotten from `seeded`, but its next
        // first sighting is a real transition and announces (no launch seeding any more).
        let third = transitions_to_announce(
            &mut seeded,
            vec![change("A", "playing")],
            ["A".to_string()],
            false,
        );
        assert_eq!(third.len(), 1, "A stayed seeded");
        assert!(!seeded.contains("B"));
        let fourth = transitions_to_announce(
            &mut seeded,
            vec![change("B", "paused_battery")],
            ["A".to_string(), "B".to_string()],
            false,
        );
        assert_eq!(fourth.len(), 1, "reappeared monitor announces after launch");
        assert_eq!(fourth[0].monitor_id, "B");
    }

    #[test]
    fn recreated_host_entry_reapplies_tracked_policy() {
        use MonitorPlaybackPolicy as P;
        // A recreated entry (no host entry) under a tracked pause reapplies
        // immediately; under the tracked `Playing` default it needs nothing.
        assert_eq!(
            host_policy_reapply(Some(P::PausedFullscreen), None),
            Some(P::PausedFullscreen)
        );
        assert_eq!(host_policy_reapply(Some(P::Playing), None), None);
        // An entry recreated at the default while tracking a pause is a
        // mismatch and reapplies; matching entries are left alone.
        assert_eq!(
            host_policy_reapply(Some(P::PausedBattery), Some(P::Playing)),
            Some(P::PausedBattery)
        );
        assert_eq!(
            host_policy_reapply(Some(P::PausedMaximized), Some(P::PausedMaximized)),
            None
        );
        assert_eq!(
            host_policy_reapply(Some(P::Playing), Some(P::Playing)),
            None
        );
        // No tracked policy (monitor forgotten): nothing to apply.
        assert_eq!(host_policy_reapply(None, Some(P::Playing)), None);
        assert_eq!(host_policy_reapply(None, None), None);
    }

    #[test]
    fn empty_enumeration_preserves_tracked_and_seeded_state() {
        let mut pm = PolicyMonitor::new();
        let occ = vec![("A".to_string(), MonitorPlaybackPolicy::Playing)];
        let idle = SystemPowerState::default();
        assert_eq!(
            evaluate_tick(&mut pm, &occ, idle, BatteryPolicy::PauseAnimations).len(),
            1
        );
        // An empty (incomplete) enumeration forgets nothing and reports nothing.
        assert!(evaluate_tick(&mut pm, &[], idle, BatteryPolicy::PauseAnimations).is_empty());
        assert_eq!(pm.get("A"), Some(MonitorPlaybackPolicy::Playing));
        // The same state re-evaluated after the gap is not a new transition.
        assert!(evaluate_tick(&mut pm, &occ, idle, BatteryPolicy::PauseAnimations).is_empty());
        // Seeded state likewise survives an empty live set.
        let mut seeded: std::collections::HashSet<String> = ["A".to_string()].into_iter().collect();
        let changes = vec![PolicyStatePayload {
            monitor_id: "A".to_string(),
            state: "playing",
        }];
        let announced = transitions_to_announce(&mut seeded, changes, Vec::<String>::new(), false);
        assert_eq!(announced.len(), 1);
        assert!(
            seeded.contains("A"),
            "empty live set must not forget seeded monitors"
        );
    }

    #[test]
    fn partial_enumeration_needs_confirmation_before_replacing_prior_list() {
        let prior = vec!["A".to_string(), "B".to_string()];
        let mut pending = None;
        // Empty never replaces a known list.
        assert!(!enumeration_acceptable(&prior, &[], &mut pending, 1));
        // A superset/addition is accepted immediately.
        assert!(enumeration_acceptable(
            &prior,
            &["A".to_string(), "B".to_string(), "C".to_string()],
            &mut pending,
            1
        ));
        // A missing monitor is suspect once, confirmed on the identical
        // repeat *from a distinct enumeration* (new stamp).
        let partial = vec!["A".to_string()];
        assert!(!enumeration_acceptable(&prior, &partial, &mut pending, 2));
        assert!(
            !enumeration_acceptable(&prior, &partial, &mut pending, 2),
            "the same cached enumeration (same stamp) is not a confirmation"
        );
        assert!(enumeration_acceptable(&prior, &partial, &mut pending, 3));
        // A different partial list is suspect again (not carried over).
        let other = vec!["B".to_string()];
        assert!(!enumeration_acceptable(&prior, &other, &mut pending, 4));
        // A full list clears the suspicion.
        assert!(enumeration_acceptable(&prior, &prior, &mut pending, 4));
        assert_eq!(pending, None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unknown_window_list_holds_previous_decision() {
        let prefs = OcclusionPrefs {
            pause_on_fullscreen: true,
            pause_on_maximized: true,
        };
        let both_off = OcclusionPrefs {
            pause_on_fullscreen: false,
            pause_on_maximized: false,
        };
        let maximized_only = OcclusionPrefs {
            pause_on_fullscreen: false,
            pause_on_maximized: true,
        };
        let monitor = truongpaper_platform::ScreenRect::new(0.0, 0.0, 1000.0, 1000.0);
        let monitors = vec![("A".to_string(), monitor)];
        // A fullscreen-covering window plus a maximized-covering one
        // (95% of the monitor): both raw kinds of evidence.
        let covering = vec![
            monitor,
            truongpaper_platform::ScreenRect::new(0.0, 0.0, 1000.0, 950.0),
        ];
        let mut last = std::collections::HashMap::new();
        // Known list with covering windows: pause + record the RAW
        // evidence (both kinds), never the prefs-filtered label.
        let known = macos_occlusion_decisions(&monitors, Some(&covering), prefs, &mut last);
        assert_eq!(
            known,
            vec![("A".to_string(), MonitorPlaybackPolicy::PausedFullscreen)]
        );
        assert_eq!(
            last.get("A"),
            Some(&RawOcclusion {
                fullscreen_covering: true,
                maximized_covering: true,
            })
        );
        // Unknown list: hold the previous evidence, no Playing flap,
        // re-derived under the current prefs each tick...
        let held = macos_occlusion_decisions(&monitors, None, prefs, &mut last);
        assert_eq!(held, known);
        // ...so disabling fullscreen pausing during the outage drops to
        // the maximized evidence underneath it, and disabling both
        // unpauses — neither is stored over the raw evidence.
        assert_eq!(
            macos_occlusion_decisions(&monitors, None, maximized_only, &mut last),
            vec![("A".to_string(), MonitorPlaybackPolicy::PausedMaximized)]
        );
        assert_eq!(
            macos_occlusion_decisions(&monitors, None, both_off, &mut last),
            vec![("A".to_string(), MonitorPlaybackPolicy::Playing)]
        );
        assert_eq!(
            macos_occlusion_decisions(&monitors, None, prefs, &mut last),
            known,
            "re-enabling during the same outage pauses again from the raw evidence"
        );
        // Known list while prefs are off: effective Playing, but the raw
        // evidence is still recorded, so a later enable during an outage
        // replays the pause (no fabricated empty evidence).
        let off = macos_occlusion_decisions(&monitors, Some(&covering), both_off, &mut last);
        assert_eq!(off, vec![("A".to_string(), MonitorPlaybackPolicy::Playing)]);
        assert_eq!(
            macos_occlusion_decisions(&monitors, None, prefs, &mut last),
            known
        );
        // Known empty list: a real Playing, recorded over the hold.
        let playing = macos_occlusion_decisions(&monitors, Some(&[]), prefs, &mut last);
        assert_eq!(
            playing,
            vec![("A".to_string(), MonitorPlaybackPolicy::Playing)]
        );
        assert_eq!(last.get("A"), Some(&RawOcclusion::default()));
        // Unknown with no previous evidence: Playing default.
        let mut fresh = std::collections::HashMap::new();
        let defaulted = macos_occlusion_decisions(&monitors, None, prefs, &mut fresh);
        assert_eq!(defaulted, playing);
    }

    #[test]
    fn polling_backs_off_when_stable() {
        assert_eq!(next_poll_interval(0), POLICY_POLL_INTERVAL);
        assert_eq!(next_poll_interval(7), POLICY_POLL_INTERVAL);
        assert_eq!(next_poll_interval(8), STABLE_POLL_INTERVAL);
    }

    #[test]
    fn prefs_follow_settings() {
        let s = AppSettings {
            pause_on_fullscreen: false,
            pause_on_maximized: true,
            battery_policy: "continue".into(),
            ..AppSettings::default()
        };
        let (prefs, battery) = prefs_from(&s);
        assert!(!prefs.pause_on_fullscreen);
        assert!(prefs.pause_on_maximized);
        assert_eq!(battery, BatteryPolicy::Continue);
    }
}
