//! Unified Playlist & Rotation Scheduler (rotation interval and triggers).
//!
//! - Pure part: [`next_due`], [`next_playlist_index`], [`monitor_interval_secs`],
//!   [`build_monitor_ticks`] and the [`RotationScheduler`] state machine decide which monitor
//!   rotates and why ([`RotationTrigger`]).
//! - Runtime part: [`spawn`] polls every [`TICK_INTERVAL`] and runs the planned actions through the
//!   same helpers the IPC commands use (`commands::monitor::{apply_source, show_photo,
//!   show_playlist_item}`, `commands::photo::rotate_photo_next`). No IPC commands are added.
//!
//! Intervals: Photo API monitors use `AppSettings::rotation_interval_seconds` (at least
//! [`crate::state::MIN_PHOTO_ROTATION_INTERVAL_SECONDS`]), playlist monitors use
//! `Playlist::interval_seconds`, single Workshop monitors never rotate. `0` means
//! "Never (Manual Only)": no timer, launch or wake rotation (launch still restores the persisted
//! wallpaper). Paused monitors (`WallpaperHost::monitor_should_render() == false`, or the desktop
//! asleep/locked) do not rotate; an overdue timer or a pending wake rotation fires once they are
//! visible again. Every display keeps its own position and timer; positions are persisted in
//! the `playlist_positions` table and restored at launch. The runtime loop does cheap atomic
//! checks each second and only reads the database when something is due or changed.

#[cfg(test)]
use crate::commands::monitor::first_playlist_index;
use crate::commands::monitor::{
    apply_source, live_monitors, lock_monitor_apply, show_photo, show_playlist_item,
};
use crate::commands::photo::{rotate_photo_for_locked_monitor, PhotoServiceState};
use crate::models::{Playlist, PlaylistItem, PlaylistMode, WallpaperSource};
use crate::state::{AppState, SETTING_MULTI_MONITOR_MODE};
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

/// Scheduler poll period.
pub const TICK_INTERVAL: Duration = Duration::from_secs(1);
/// Delay before the first tick ("Rotate on App Launch") so the event loop and windows are up.
pub const LAUNCH_DELAY: Duration = Duration::from_secs(2);
/// The live monitor list needs a main-thread round trip; refresh it every N ticks.
const LIVE_MONITOR_REFRESH_TICKS: u32 = 5;
/// A paused / hidden monitor is re-checked this often for becoming visible again.
const NOT_RENDERABLE_RECHECK: Duration = Duration::from_secs(10);
/// Safety net: a full tick (database read) at least this often, to notice external changes.
const MAX_IDLE_BETWEEN_FULL_TICKS: Duration = Duration::from_secs(30);
/// Bound for queued manual notes when no scheduler is draining them (tests, early startup).
const MAX_PENDING_MANUAL_NOTES: usize = 256;
/// The tick waits at most this long for one rotation (apply, including the macOS web ready
/// wait) so a slow display does not hold up the others. The rotation itself is never cancelled.
const PLAN_TIMEOUT: Duration = Duration::from_secs(30);
/// Most detached (timed-out but still running) plans tracked per monitor in
/// `detached_in_flight`. Entries are removed individually as each plan's real
/// outcome arrives, so this only bounds plans that never report back (each
/// such plan keeps running detached for the process lifetime); when a
/// further timeout would exceed it, the smallest-`seq` (oldest) entry is
/// evicted — the maximal-`seq` leader the suppression/supersede logic reads
/// always survives.
const MAX_DETACHED_TRACKED_PER_MONITOR: usize = 8;
/// How long a rotation waits for the per-monitor apply lock (a long manual apply holds it).
/// Kept short: the tick joins every plan, so a long wait would hold up the rotation of the other
/// monitors. A busy monitor is retried like a failed rotation.
const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
/// A failed or timed-out rotation is planned again after this delay.
const RETRY_DELAY: Duration = Duration::from_secs(45);
/// Retries of one rotation before the scheduler waits for the next interval.
const MAX_RETRIES: u8 = 3;
/// Failed playlist-position database writes re-queued by
/// `persist_position_changes_with_origins` before the entry is dropped
/// (see `RotationScheduler::queue_position_persist_retry`): a permanently
/// failing write (locked/corrupt database) must not retry on every tick
/// forever. After the cap the entry is dropped and only a fresh position
/// change (the next trigger) surfaces a new persist attempt.
const MAX_POSITION_PERSIST_ATTEMPTS: u32 = 5;
/// First re-queue delay for a failed position write; doubles per failed
/// attempt up to `POSITION_PERSIST_RETRY_MAX`.
const POSITION_PERSIST_RETRY_BASE: Duration = Duration::from_secs(2);
/// Longest re-queue delay for a failed position write.
const POSITION_PERSIST_RETRY_MAX: Duration = Duration::from_secs(60);

/// Delay before a position entry whose `attempt`-th persist failed (1-based)
/// is drained again: exponential from `POSITION_PERSIST_RETRY_BASE`, capped
/// at `POSITION_PERSIST_RETRY_MAX`. Pure; unit tested.
fn position_persist_retry_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(16);
    POSITION_PERSIST_RETRY_BASE
        .saturating_mul(1u32 << shift)
        .min(POSITION_PERSIST_RETRY_MAX)
}
/// Pause before the supervisor restarts a scheduler loop that panicked.
const RESTART_DELAY: Duration = Duration::from_secs(5);
/// How long a forced Next for a currently-absent monitor is kept queued for it to
/// reappear; older presses are dropped instead of advancing a monitor that reconnects
/// much later.
const MAX_FORCED_NEXT_AGE: Duration = Duration::from_secs(120);

/// Whether a forced-Next press stamped `pressed_at` is still inside its
/// [`MAX_FORCED_NEXT_AGE`] bound at `now`. The one aging rule for queued
/// presses, applied on every path that can hold them — including the
/// pre-launch early return in `plan_inner`, where no tick ever examines
/// them: without it, presses queued before the first tick aged unchecked
/// and burst-applied (multiple advances) once monitors appeared.
fn forced_press_is_fresh(pressed_at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(pressed_at) <= MAX_FORCED_NEXT_AGE
}
/// How long an Application wallpaper's playability verdict (which hashes its
/// executable) is reused, keyed by the executable's `(path, size, mtime)` identity.
/// Bounds trust-change staleness when the executable itself is unchanged.
const APPLICATION_PLAYABLE_TTL: Duration = Duration::from_secs(60);

/// Why a monitor rotates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RotationTrigger {
    /// The monitor's interval elapsed.
    Timer,
    /// First scheduler tick after the app started (also used the first time a hot-plugged
    /// monitor is seen, which is always a restore).
    AppLaunch,
    /// The desktop became visible again (wake from sleep, display wake, unlock).
    DisplayWake,
    /// The user rotated or applied a wallpaper; only restarts the monitor's timer.
    Manual,
}

/// Next instant (never earlier than `now`) at which a monitor rotated at `last_rotation` is due,
/// or `None` when `interval_secs == 0` ("Never (Manual Only)").
pub fn next_due(now: Instant, last_rotation: Instant, interval_secs: u64) -> Option<Instant> {
    if interval_secs == 0 {
        return None;
    }
    let due = last_rotation.checked_add(Duration::from_secs(interval_secs))?;
    Some(due.max(now))
}

/// `true` when [`next_due`] is `now` or earlier.
pub fn is_due(now: Instant, last_rotation: Instant, interval_secs: u64) -> bool {
    next_due(now, last_rotation, interval_secs).is_some_and(|due| due <= now)
}

/// Whether `mode` plays `item`: `PhotosOnly` skips Workshop items, `WorkshopOnly` skips Photo API
/// draws, `Mixed` plays everything.
pub fn playlist_item_allowed(mode: PlaylistMode, item: &PlaylistItem) -> bool {
    !matches!(
        (mode, item),
        (PlaylistMode::PhotosOnly, PlaylistItem::Workshop { .. })
            | (PlaylistMode::WorkshopOnly, PlaylistItem::PhotoApiDraw)
    )
}

/// Index after `current`, cycling through `playlist.items` and skipping items the mode does not
/// allow. Empty playlists give `0`; when no item is allowed `current` (wrapped) is returned, so
/// callers must still check [`playlist_item_allowed`].
pub fn next_playlist_index(playlist: &Playlist, current: usize) -> usize {
    let len = playlist.items.len();
    if len == 0 {
        return 0;
    }
    let current = current % len;
    (1..=len)
        .map(|step| (current + step) % len)
        .find(|&idx| playlist_item_allowed(playlist.mode, &playlist.items[idx]))
        .unwrap_or(current)
}

/// Rotation interval for a monitor showing `source` (`0` = never).
pub fn monitor_interval_secs(
    source: &WallpaperSource,
    settings_interval_secs: u64,
    playlist: Option<&Playlist>,
) -> u64 {
    match source {
        // Never shorter than the Photo API minimum, whatever reached the settings.
        WallpaperSource::PhotoApi if settings_interval_secs > 0 => {
            settings_interval_secs.max(crate::state::MIN_PHOTO_ROTATION_INTERVAL_SECONDS)
        }
        WallpaperSource::PhotoApi => 0,
        WallpaperSource::Playlist { .. } => playlist.map_or(0, |p| p.interval_seconds),
        WallpaperSource::Workshop { .. } | WallpaperSource::None => 0,
    }
}

/// Snapshot of one monitor for [`RotationScheduler::plan`].
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorTick {
    pub monitor_id: String,
    pub source: WallpaperSource,
    /// Result of [`monitor_interval_secs`].
    pub interval_secs: u64,
    /// `WallpaperHost::monitor_should_render` and the desktop is not asleep/locked.
    pub renderable: bool,
    /// The playlist behind a `Playlist` source (`None` when deleted).
    pub playlist: Option<Playlist>,
}

/// Builds the per-monitor snapshot for every live monitor (unassigned ones show the Photo API,
/// as in `photo_rotate_next`), sorted by id. Assigned monitors that are not connected are left
/// out: nothing is restored into a window on another screen and no photo is marked shown for
/// a display nobody sees. Their current playlist item is restored once they are connected again.
pub fn build_monitor_ticks(
    live: &[String],
    assigned: &HashMap<String, WallpaperSource>,
    playlists: &[Playlist],
    settings_interval_secs: u64,
    renderable: impl Fn(&str) -> bool,
) -> Vec<MonitorTick> {
    let ids: BTreeSet<&String> = live.iter().collect();
    ids.into_iter()
        .map(|id| {
            let source = assigned.get(id).cloned().unwrap_or_default();
            let playlist = match &source {
                WallpaperSource::Playlist { playlist_id } => playlists
                    .iter()
                    .find(|p| &p.playlist_id == playlist_id)
                    .cloned(),
                _ => None,
            };
            MonitorTick {
                monitor_id: id.clone(),
                interval_secs: monitor_interval_secs(
                    &source,
                    settings_interval_secs,
                    playlist.as_ref(),
                ),
                renderable: renderable(id),
                source,
                playlist,
            }
        })
        .collect()
}

/// What to do for a monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RotationAction {
    /// Show the persisted source again without drawing anything new (launch with "Never",
    /// paused monitors at launch, single Workshop items, hot-plugged monitors).
    Restore,
    /// Draw the next Photo API photo.
    NextPhoto,
    /// Show playlist item `index`.
    ShowPlaylistItem {
        playlist_id: String,
        index: usize,
        item: PlaylistItem,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedRotation {
    pub monitor_id: String,
    pub source: WallpaperSource,
    pub trigger: RotationTrigger,
    pub action: RotationAction,
    /// The action resumes the already-displayed item (reconnect / hotplug / launch
    /// restore) instead of advancing: a Photo API draw must show the persisted photo
    /// again rather than consuming a new draw.
    pub resumed: bool,
    /// Reconnect re-emission of a pending Photo API draw retry (see `plan`):
    /// like a `Restore`, it runs despite suspension — the pending retry was
    /// already consumed at plan time, so a suspended drop at execute time
    /// would lose the draw forever (interval 0 has no later rotation).
    pub photo_draw_retry: bool,
    /// Generation stamp assigned by [`RotationScheduler::plan`] at emission
    /// (per-scheduler sequence, `0` until stamped). A detached outcome carrying an
    /// older stamp than the latest plan for its monitor is stale and dropped, so a
    /// late failure/success cannot retry or clear bookkeeping for a rotation that
    /// a newer plan has already superseded.
    pub seq: u64,
    /// Manual-rotation generation for this monitor (see [`note_manual_rotation`]),
    /// stamped by [`RotationScheduler::plan`] at emission (`0` until stamped). A
    /// manual rotation/apply after emission bumps it even when it re-applies the
    /// *same* persisted source, so [`execute_plan`] can drop the now-superseded
    /// rotation instead of overwriting the user's action.
    pub manual_generation: u64,
    /// Global manual-rotation generation (notes with no specific monitor, i.e.
    /// `photo_rotate_next` for every Photo API monitor), stamped likewise.
    pub manual_global_generation: u64,
    /// Manual generations of every monitor sharing this plan's routed (span)
    /// entry at emission — the routed span source and the siblings spanned
    /// onto it — stamped by `run_tick` from the same drain snapshot as
    /// `manual_generation` (empty until stamped). A manual action on the
    /// routed source or a sibling bumps only that monitor's own generation
    /// (e.g. `monitor_apply_wallpaper`), yet replaces the runtime this plan
    /// would show through the shared entry, so [`manual_generation_current`]
    /// must match these too, not only the plan monitor's own generation.
    pub manual_routed_generations: Vec<(String, u64)>,
    /// Playlist edit revision (see `PLAYLIST_REVISION`) stamped at emission for
    /// playlist-source plans (`ShowPlaylistItem`, and `Restore` of a playlist)
    /// from the tick's playlist snapshot (`0` = unstamped or not a
    /// playlist-source plan). `execute_plan` drops the plan when the
    /// revision has moved since emission: the playlist was edited after the
    /// snapshot this plan was derived from, so its index/item may no longer be
    /// the slot the user now has configured.
    pub playlist_revision: u64,
}

#[derive(Debug, Clone)]
struct MonitorSchedule {
    source: WallpaperSource,
    last_rotation: Instant,
    playlist_index: usize,
    wake_pending: bool,
    restore_pending: bool,
    /// A playlist show for this monitor was dropped pause-superseded before
    /// it executed (see `discard_superseded_advance`): the item it would
    /// have shown has not been shown yet, so the pending wake must re-emit
    /// it (a restore) instead of letting `rotation_action` swallow the wake
    /// as an unchanged sole Workshop item. Bookkeeping only — an emitted
    /// show counts as shown until a pause-superseded discard marks it, and
    /// the mark clears when a show for this monitor is next emitted (or a
    /// manual/source change shows one).
    unshown_show: bool,
    /// A manual apply restarted this monitor's playlist at its first item while
    /// the monitor was absent from a tick, so the restart could not be applied
    /// then; the next tick that sees it resets `playlist_index` to the first
    /// allowed+playable item before any branch reads it.
    restart_playlist_pending: bool,
}

/// A manual rotation reported by an IPC command (see [`note_manual_rotation`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualNote {
    /// `None` = every Photo API monitor (`photo_rotate_next` without `monitorId`).
    pub monitor_id: Option<String>,
    /// `monitor_apply_wallpaper` showed the playlist's first item.
    pub restart_playlist: bool,
}

/// Per-monitor rotation state machine (pure; driven by [`spawn`]).
#[derive(Debug)]
pub struct RotationScheduler {
    monitors: HashMap<String, MonitorSchedule>,
    launched: bool,
    wake_generation: u64,
    manual: Vec<ManualNote>,
    /// Monitors whose next playlist item was requested by the user (hotkey / tray),
    /// with when the press was noted (for the absent-monitor staleness bound).
    forced: Vec<(String, Instant)>,
    /// Last known persisted `monitor -> (playlist, index)`; seeds new monitors at launch.
    positions: HashMap<String, (String, usize)>,
    /// Positions that changed since [`Self::take_position_changes`].
    position_changes: Vec<(String, String, usize)>,
    /// Consecutive failed persist attempts per queued position entry
    /// (see [`MAX_POSITION_PERSIST_ATTEMPTS`]): incremented by
    /// `queue_position_persist_retry` on each failed database write,
    /// cleared on a successful write or by a fresh queue of the same
    /// entry (the next trigger surfaces a new attempt).
    position_persist_attempts: HashMap<(String, String, usize), u32>,
    /// Earliest instant a failed entry may be drained for its next
    /// persist attempt (exponential backoff, see
    /// [`position_persist_retry_delay`]): the drains hold the entry
    /// queued until then, and `next_wake` surfaces the earliest time so
    /// the loop runs a full tick when it comes due instead of spinning
    /// on every `request_replan`.
    position_persist_retry_at: HashMap<(String, String, usize), Instant>,
    /// Monitors whose pending `position_changes` belong to a
    /// revision-stamped playlist plan that has not executed successfully
    /// yet. Their changes stay queued (unpersisted) until a success outcome
    /// is recorded — persisting an advanced index for a plan the playlist
    /// edit then drops would point the persisted position at whatever the
    /// edited playlist now has in that slot. Cleared on recorded success,
    /// on retry-exhaustion rollback (the queued pre-advance change then
    /// persists ahead of the rollback change, in order), and when a
    /// manual/source takeover discards the deferred entries.
    revision_deferred_positions: std::collections::BTreeSet<String>,
    /// Revision-deferred position changes tagged with the `seq` of the plan
    /// whose advance queued them (`0` = untagged legacy requeue). The tag is
    /// the release key: an executed success releases only its own plan's
    /// tagged entries (see `take_deferred_position_changes`) — releasing
    /// every queued entry for the monitor let an unrelated success (a
    /// `Restore`, or a newer advance) persist a rollback-released unshown
    /// advance over the rollback index. Free (manual/source-change/
    /// rollback) entries are absent here.
    deferred_tags: HashMap<(String, String, usize), u64>,
    /// Originating plan `seq` per queued position entry: recorded when the
    /// entry is tagged with its owning plan's seq, and preserved across a
    /// failed-persist re-queue — which retags the *release* key in
    /// `deferred_tags` to `0` (the owning plan already succeeded, so no
    /// later success matches its seq) while the entry's age for ordering
    /// against newer persisted positions is still its origin seq.
    position_entry_seqs: HashMap<(String, String, usize), u64>,
    /// Highest origin `seq` successfully persisted per `(monitor, playlist)`
    /// (see `persist_position_changes_with_origins`): a queued entry whose
    /// origin seq is older must never persist over the newer position —
    /// the drains drop it instead (see `position_persist_is_stale`).
    last_persisted_position_seq: HashMap<(String, String), u64>,
    /// Playlist position before the latest unconfirmed advance, per monitor. Restored (in memory
    /// and in the DB) when the rotation that advanced it exhausts its retries, so the persisted
    /// position never permanently desyncs from the displayed item.
    position_prev: HashMap<String, (String, usize)>,
    /// Detached (still-running) plans per monitor: a small bounded log of
    /// `(seq, target index)` entries, recorded by `note_outcome` when a plan
    /// outlives `PLAN_TIMEOUT`, each removed individually when its own real
    /// outcome arrives (in any order). A second timeout must not replace the
    /// first plan's entry: when the first (now stale) task then completes
    /// successfully, its recorded target is what lets `note_outcome` rebase
    /// `position_prev` to the index it actually displayed (see
    /// `rebase_position_prev_to_shown`) instead of dropping it target-less.
    /// The [`plan`] position loop must not overwrite an existing
    /// `position_prev` while an entry stands (see there): an in-flight
    /// advance's intermediate index was never shown, so basing a newer
    /// advance's rollback on it would restore an unshown item on retry
    /// exhaustion while the persisted position desyncs from the display.
    /// The target index (an advancing `ShowPlaylistItem`'s slot, else
    /// `None`) lets the loop still seed a *missing* rollback base from a
    /// position a later shown advance moved to, instead of leaving the
    /// newer advance base-less. Bounded by
    /// [`MAX_DETACHED_TRACKED_PER_MONITOR`] per monitor.
    detached_in_flight: HashMap<String, Vec<(u64, Option<usize>)>>,
    /// Earliest instant at which [`Self::plan`] could have work again (`None` = nothing timed).
    next_wake: Option<Instant>,
    /// Workshop ids that can actually be shown right now (installed, readable, OS-supported,
    /// trusted when Application). `None` until the runtime loop supplies it (unit tests then
    /// treat every mode-allowed item as playable).
    playable_workshop_ids: Option<std::collections::HashSet<String>>,
    /// Rotations that failed or timed out, planned again once due.
    retries: Vec<(PlannedRotation, Instant)>,
    /// Consecutive failures per monitor.
    failures: HashMap<String, u8>,
    /// Latest stamped generation per monitor; older outcomes are stale.
    latest_seq: HashMap<String, u64>,
    /// Value of the process-lifetime plan sequence at this scheduler's
    /// creation. Plans stamped by an earlier scheduler instance (e.g. in
    /// detached outcomes surviving a panic restart) carry `seq <= seq_floor`
    /// and are stale even when this scheduler has no `latest_seq` entry for
    /// their monitor yet (detached outcomes are drained before the first
    /// `plan`, so the entry does not exist then).
    seq_floor: u64,
    /// Playlist restarts deferred for monitors with no schedule entry yet
    /// (a manual apply while the monitor was absent from every tick so far).
    /// Consumed when the entry is seeded in [`Self::plan`]: the seed starts
    /// at the first item instead of the persisted position.
    pending_playlist_restarts: std::collections::BTreeSet<String>,
}

impl RotationScheduler {
    /// `wake_generation` is the current `power::wake_generation()`.
    pub fn new(wake_generation: u64) -> Self {
        Self {
            monitors: HashMap::new(),
            launched: false,
            wake_generation,
            manual: Vec::new(),
            forced: Vec::new(),
            positions: HashMap::new(),
            position_changes: Vec::new(),
            position_persist_attempts: HashMap::new(),
            position_persist_retry_at: HashMap::new(),
            revision_deferred_positions: std::collections::BTreeSet::new(),
            deferred_tags: HashMap::new(),
            position_entry_seqs: HashMap::new(),
            last_persisted_position_seq: HashMap::new(),
            position_prev: HashMap::new(),
            detached_in_flight: HashMap::new(),
            next_wake: None,
            playable_workshop_ids: None,
            retries: Vec::new(),
            failures: HashMap::new(),
            latest_seq: HashMap::new(),
            seq_floor: NEXT_PLAN_SEQ.load(Ordering::Relaxed),
            pending_playlist_restarts: std::collections::BTreeSet::new(),
        }
    }

    /// Whether `plan` was superseded by a newer plan for the same monitor.
    /// Unstamped plans (`seq == 0`, e.g. hand-built in tests) are never stale.
    /// A stamped plan from before this scheduler existed (`seq <= seq_floor`)
    /// is stale too: its outcome was drained after a restart, before this
    /// scheduler stamped anything for its monitor.
    fn is_stale(&self, plan: &PlannedRotation) -> bool {
        plan.seq != 0
            && (plan.seq <= self.seq_floor
                || self
                    .latest_seq
                    .get(&plan.monitor_id)
                    .is_some_and(|&latest| plan.seq < latest))
    }

    /// Records a plan that outlived `PLAN_TIMEOUT` as still running-detached
    /// for its monitor. A second detached plan for the same monitor is
    /// *added*, not substituted for the first: the first task can complete
    /// (stale) after the second timed out, and its recorded target is what
    /// its stale-drop rebase needs. The log stays bounded (see
    /// [`MAX_DETACHED_TRACKED_PER_MONITOR`]): eviction removes the
    /// smallest-`seq` entry, so the maximal leader survives even when
    /// parallel plans time out out of order.
    fn record_detached_plan(&mut self, monitor_id: &str, seq: u64, target: Option<usize>) {
        let entries = self
            .detached_in_flight
            .entry(monitor_id.to_string())
            .or_default();
        if let Some(existing) = entries.iter_mut().find(|(tracked, _)| *tracked == seq) {
            existing.1 = target;
            return;
        }
        entries.push((seq, target));
        while entries.len() > MAX_DETACHED_TRACKED_PER_MONITOR {
            let oldest = entries
                .iter()
                .enumerate()
                .min_by_key(|(_, (tracked, _))| *tracked)
                .map(|(pos, _)| pos)
                .expect("a just-pushed entry exists");
            entries.remove(oldest);
        }
    }

    /// Removes and returns the tracked target of one detached plan (`Some`
    /// outer when tracked, the inner `Option` being its target slot). Only
    /// that plan's entry goes: a newer (or older) detached plan for the same
    /// monitor stays tracked, and the monitor key drops once its last
    /// detached plan reports.
    fn take_detached_target(&mut self, monitor_id: &str, seq: u64) -> Option<Option<usize>> {
        let (target, empty) = {
            let entries = self.detached_in_flight.get_mut(monitor_id)?;
            let pos = entries.iter().position(|(tracked, _)| *tracked == seq)?;
            let (_, target) = entries.remove(pos);
            let empty = entries.is_empty();
            (target, empty)
        };
        if empty {
            self.detached_in_flight.remove(monitor_id);
        }
        Some(target)
    }

    /// The tracked target of one detached plan, without removing it.
    fn detached_target(&self, monitor_id: &str, seq: u64) -> Option<Option<usize>> {
        self.detached_in_flight
            .get(monitor_id)?
            .iter()
            .find(|(tracked, _)| *tracked == seq)
            .map(|(_, target)| *target)
    }

    /// `seq`s of every detached plan still tracked for a monitor, in
    /// tracking order. A fresh emission supersedes all of them (its stamp
    /// kills every older `seq`), so its deferred-entry discard captures
    /// all, not just the maximal leader's. Takes the map itself (rather
    /// than `&self`) so callers inside the `plan` loop — where a schedule
    /// entry is already mutably borrowed from `self.monitors` — keep the
    /// disjoint field borrow the original direct field access had.
    fn detached_seqs_in(
        detached: &HashMap<String, Vec<(u64, Option<usize>)>>,
        monitor_id: &str,
    ) -> Vec<u64> {
        detached
            .get(monitor_id)
            .map(|entries| entries.iter().map(|(seq, _)| *seq).collect())
            .unwrap_or_default()
    }

    /// Seqs a fresh emission for `monitor_id` supersedes: every detached
    /// plan of the monitor, plus the latest stamped seq when no rollback
    /// base stands and that seq is not already captured detached. The
    /// latest-seq arm covers a completed-exhausted advance: exhaustion
    /// removes the rollback base and the failure count, and its deferred
    /// entry stays queued retagged to the exhausted plan's seq — a tag no
    /// later success releases once this emission's stamp lands. That arm
    /// must also fire when an older detached plan is still tracked (the
    /// detached list being non-empty does not mean the latest seq is
    /// among them), but only for the exhausted shape — no failure count
    /// standing and a deferred entry actually retagged to the latest seq
    /// — so a still-pending retry's seq is not captured here (its own
    /// retry capture owns it). Takes the maps themselves for the same
    /// disjoint-field-borrow reason as [`Self::detached_seqs_in`].
    fn superseded_seqs_in(
        detached: &HashMap<String, Vec<(u64, Option<usize>)>>,
        position_prev: &HashMap<String, (String, usize)>,
        latest_seq: &HashMap<String, u64>,
        deferred_tags: &HashMap<(String, String, usize), u64>,
        failures: &HashMap<String, u8>,
        monitor_id: &str,
    ) -> Vec<u64> {
        let mut seqs = Self::detached_seqs_in(detached, monitor_id);
        if position_prev.contains_key(monitor_id) {
            return seqs;
        }
        let detached_empty = seqs.is_empty();
        if let Some(&latest) = latest_seq.get(monitor_id) {
            if seqs.contains(&latest) {
                return seqs;
            }
            let retagged = deferred_tags
                .iter()
                .any(|(change, tag)| change.0 == monitor_id && *tag == latest);
            if detached_empty || (!failures.contains_key(monitor_id) && retagged) {
                seqs.push(latest);
            }
        }
        seqs
    }

    /// A planned rotation failed or timed out: plan the same rotation again after
    /// [`RETRY_DELAY`] (at most [`MAX_RETRIES`] times in a row).
    pub fn note_failed(&mut self, plan: PlannedRotation, now: Instant) {
        self.note_failed_with_delay(plan, now, RETRY_DELAY);
    }

    /// [`Self::note_failed`] with an explicit retry delay. A revision-dropped
    /// plan passes zero: its replacement must be replanned from the edited
    /// playlist on the next tick, not after [`RETRY_DELAY`] (45 s) with the
    /// stale item left on screen meanwhile.
    fn note_failed_with_delay(&mut self, plan: PlannedRotation, now: Instant, delay: Duration) {
        if self.is_stale(&plan) {
            tracing::debug!(
                "rotation scheduler: dropping stale failed outcome for {} (seq {})",
                plan.monitor_id,
                plan.seq
            );
            return;
        }
        let count = self.failures.entry(plan.monitor_id.clone()).or_insert(0);
        *count += 1;
        self.retries
            .retain(|(p, _)| p.monitor_id != plan.monitor_id);
        if *count > MAX_RETRIES {
            self.failures.remove(&plan.monitor_id);
            // The rotation that advanced this monitor's playlist position never landed:
            // roll the in-memory and persisted positions back to the pre-advance item.
            if let Some(prev) = self.position_prev.remove(&plan.monitor_id) {
                // The mirror updates below land in a single hold (schedules
                // -> position-prev, the snapshot's lock order): removing
                // the prev mirror here and the rolled-back index under a
                // second lock let a concurrent snapshot read the cleared
                // prev paired with the stale advanced index.
                let still_on_playlist = self.monitors.get(&plan.monitor_id).is_some_and(|s| {
                    matches!(
                        &s.source,
                        WallpaperSource::Playlist { playlist_id }
                        if *playlist_id == prev.0
                    )
                });
                if still_on_playlist {
                    // Only now, once the rollback base resolved and its change
                    // is queued below (after the deferred ones, so the
                    // pre-advance position still wins in order), may the
                    // deferred mark go. Removing it before this check let
                    // the queued unshown advance persist on the next tick
                    // whenever the rollback did not apply (source changed
                    // or monitor gone); keeping it holds those entries
                    // until a manual/source takeover discards them.
                    // The queued advances being released keep their
                    // deferred tag per entry, re-tagged to the exhausted
                    // plan's `seq`: while queued, no later success releases
                    // them — that seq never succeeds again, which is what
                    // keeps the unshown advance from persisting over the
                    // rollback index. (A failed persist re-queues via
                    // `persist_position_changes_with_origins`, which retags
                    // untagged; the rollback change queued below it in the
                    // same drain then wins the write order.)
                    // The rollback change queued below stays free.
                    if self.revision_deferred_positions.contains(&plan.monitor_id) {
                        let deferred: Vec<(String, String, usize)> = self
                            .position_changes
                            .iter()
                            .filter(|change| change.0 == plan.monitor_id)
                            .cloned()
                            .collect();
                        for change in deferred {
                            self.record_position_entry_seq(&change, plan.seq);
                            self.deferred_tags.insert(change, plan.seq);
                        }
                    }
                    self.revision_deferred_positions.remove(&plan.monitor_id);
                    if let Some(s) = self.monitors.get_mut(&plan.monitor_id) {
                        s.playlist_index = prev.1;
                    }
                    {
                        let mut live = LIVE_SCHEDULES.lock();
                        let mut live_prev = LIVE_POSITION_PREV.lock();
                        live_prev.remove(&plan.monitor_id);
                        match live.get_mut(&plan.monitor_id) {
                            Some(mirror) => mirror.playlist_index = prev.1,
                            None => {
                                if let Some(s) = self.monitors.get(&plan.monitor_id) {
                                    live.insert(
                                        plan.monitor_id.clone(),
                                        LiveScheduleMirror {
                                            playlist_index: prev.1,
                                            source: s.source.clone(),
                                            restart_playlist_pending: s.restart_playlist_pending,
                                            restore_pending: s.restore_pending,
                                        },
                                    );
                                }
                            }
                        }
                    }
                    self.positions.insert(plan.monitor_id.clone(), prev.clone());
                    // Fresh-change queue (see `queue_position_change_tagged`):
                    // clears any failed-persist backoff for this entry and
                    // dedupes against an already-queued identical change,
                    // instead of pushing a duplicate that inherits a stale
                    // backoff. Untagged: the rollback change stays freely
                    // persistable (see the deferred-tagging above) and
                    // receives its origin seq at enqueue.
                    self.queue_position_change_tagged(
                        (plan.monitor_id.clone(), prev.0, prev.1),
                        None,
                    );
                    request_replan();
                } else {
                    // No rollback applies, but the scheduler's rollback base
                    // is gone, so its mirror goes too — under the schedules
                    // lock first (snapshot order), so a snapshot never pairs
                    // the cleared prev with a schedules read from before
                    // this outcome.
                    let _live = LIVE_SCHEDULES.lock();
                    LIVE_POSITION_PREV.lock().remove(&plan.monitor_id);
                }
            }
            return;
        }
        let due = now + delay;
        self.retries.push((plan, due));
        self.next_wake = Some(self.next_wake.map_or(due, |n| n.min(due)));
        if delay.is_zero() {
            // Expedited replacement (revision drop): make the next loop
            // iteration run a full tick instead of waiting out the idle
            // safety interval; `next_wake` above already marks it due.
            request_replan();
        }
    }

    /// A rotation went through: clears its failure count. A stale (superseded)
    /// plan's late success must not clear the newer plan's bookkeeping.
    pub fn note_succeeded(&mut self, plan: &PlannedRotation) {
        if self.is_stale(plan) {
            // A completable detached advance dropped as stale still showed
            // its item: rebase the rollback base to that shown index before
            // dropping it (see `rebase_position_prev_to_shown`), without
            // touching the newer plan's failure/retry/deferred bookkeeping
            // below.
            if let RotationAction::ShowPlaylistItem {
                playlist_id, index, ..
            } = &plan.action
            {
                // Any tracked detached entry for this plan counts, not just
                // the maximal one: an older detached advance completing
                // after a newer one timed out is still the tracked plan
                // whose shown index the rebase below needs.
                let tracked =
                    self.detached_target(&plan.monitor_id, plan.seq) == Some(Some(*index));
                if tracked {
                    self.rebase_position_prev_to_shown(
                        &plan.monitor_id,
                        (playlist_id.clone(), *index),
                    );
                }
            }
            tracing::debug!(
                "rotation scheduler: dropping stale success outcome for {} (seq {})",
                plan.monitor_id,
                plan.seq
            );
            return;
        }
        self.failures.remove(&plan.monitor_id);
        if let Some(s) = self.monitors.get_mut(&plan.monitor_id) {
            s.unshown_show = false;
        }
        // The advance that produced the current position has been shown; it is no longer
        // eligible for rollback on a later, unrelated failure.
        self.position_prev.remove(&plan.monitor_id);
        // Single hold in snapshot order (schedules -> position-prev): the
        // schedules guard is taken even though this outcome does not change
        // it, so a concurrent snapshot (which reads schedules first) either
        // sees both registries pre-outcome or both post-outcome, never the
        // cleared prev paired with a stale schedules read.
        {
            let _live = LIVE_SCHEDULES.lock();
            LIVE_POSITION_PREV.lock().remove(&plan.monitor_id);
        }
        // Executed success releases this plan's own deferred revision-stamped
        // position changes for persistence (`run_tick` drains them right
        // after via `take_deferred_position_changes`). The monitor mark goes
        // only when no *other* plan's tagged entries remain queued: a
        // `Restore` success (which releases none) or a success whose plan
        // does not own the queued entries must leave the mark standing, or
        // the next tick's persistable drain would free-persist an unshown
        // advance over a rollback index.
        let restore = plan.action == RotationAction::Restore;
        let blocked = self.deferred_tags.iter().any(|(change, tag)| {
            change.0 == plan.monitor_id && (restore || (*tag != 0 && *tag != plan.seq))
        });
        if blocked {
            self.revision_deferred_positions
                .insert(plan.monitor_id.clone());
        } else {
            self.revision_deferred_positions.remove(&plan.monitor_id);
        }
    }

    /// Rebases the rollback base (`position_prev`) to `shown` — the index a
    /// completable detached advance actually displayed — for a stale-drop.
    ///
    /// While the detached advance was in flight, a superseding advance's
    /// `plan` deliberately did not overwrite the pre-detached base (the
    /// detached target was unshown then). When the detached task then
    /// completes successfully, its item *is* displayed, but its outcome is
    /// stale (the superseding plan carries a newer `seq`), so it is dropped
    /// without confirming anything. Leaving the pre-detached base standing
    /// made the superseding advance's retry-exhaustion rollback restore —
    /// and persist — that pre-detached index while the detached item shows.
    /// Rebasing to the shown index (display truth) before the drop fixes
    /// the rollback target. Only an existing base is rebased: with none
    /// standing, a later shown advance already cleared it and the next
    /// `plan` seeds its own base (see the `detached_suppress` exception
    /// there), so resurrecting the detached index could only go stale.
    /// The mirror updates under the schedules lock first (snapshot order,
    /// as in `note_succeeded`).
    fn rebase_position_prev_to_shown(&mut self, monitor_id: &str, shown: (String, usize)) {
        if !self.position_prev.contains_key(monitor_id) {
            return;
        }
        self.position_prev
            .insert(monitor_id.to_string(), shown.clone());
        let _live = LIVE_SCHEDULES.lock();
        LIVE_POSITION_PREV
            .lock()
            .insert(monitor_id.to_string(), shown);
    }

    /// Cleans a superseded plan's advance bookkeeping for its own monitor:
    /// clears any pending retry/failure count, discards its deferred
    /// (unpersisted) position change, and reverts the in-memory position to
    /// the actually-displayed rollback base. Run at outcome time (see
    /// `note_outcome`): when the superseding manual action was on the routed
    /// span source or a sibling, the next tick's manual handling matches
    /// only that monitor's own id and would never clean this monitor.
    ///
    /// A pause/suspend supersede (`pause_superseded`) additionally re-marks
    /// the monitor overdue via `wake_pending`: `plan` already consumed the
    /// timer when it emitted the plan (`last_rotation = now`), so without
    /// this the monitor would wait a full fresh interval after unpausing —
    /// unlike the paused-suppressed path, where `plan` never consumed the
    /// timer and the overdue rotation fires on the next visible tick. The
    /// wake-pending mark is preserved while the monitor stays unrenderable
    /// (the timer branch skips unrenderable monitors before consuming it)
    /// and fires as a wake rotation once it renders again; a manual/source
    /// supersede instead clears it when that note is drained, as before.
    fn discard_superseded_advance(&mut self, plan: &PlannedRotation, pause_superseded: bool) {
        if self.is_stale(plan) {
            return;
        }
        let monitor_id = &plan.monitor_id;
        self.retries.retain(|(p, _)| &p.monitor_id != monitor_id);
        self.failures.remove(monitor_id);
        self.discard_deferred_position(monitor_id);
        // The mirror updates land in one combined hold at the end (schedules
        // -> position-prev, the snapshot's lock order): removing the prev
        // mirror up front and the reverted index under a second lock let a
        // concurrent snapshot read the cleared prev paired with the stale
        // advanced index.
        let prev = self.position_prev.remove(monitor_id);
        let still_on_playlist = prev.as_ref().is_some_and(|prev| {
            self.monitors.get(monitor_id).is_some_and(|s| {
                matches!(
                    &s.source,
                    WallpaperSource::Playlist { playlist_id } if playlist_id == &prev.0
                )
            })
        });
        if still_on_playlist {
            let prev = prev.as_ref().expect("still-on-playlist implies a prev");
            if let Some(s) = self.monitors.get_mut(monitor_id) {
                s.playlist_index = prev.1;
            }
        }
        {
            let mut live = LIVE_SCHEDULES.lock();
            let mut live_prev = LIVE_POSITION_PREV.lock();
            live_prev.remove(monitor_id);
            if still_on_playlist {
                let prev = prev.as_ref().expect("still-on-playlist implies a prev");
                match live.get_mut(monitor_id) {
                    Some(mirror) => mirror.playlist_index = prev.1,
                    None => {
                        if let Some(s) = self.monitors.get(monitor_id) {
                            live.insert(
                                monitor_id.clone(),
                                LiveScheduleMirror {
                                    playlist_index: prev.1,
                                    source: s.source.clone(),
                                    restart_playlist_pending: s.restart_playlist_pending,
                                    restore_pending: s.restore_pending,
                                },
                            );
                        }
                    }
                }
            }
        }
        if still_on_playlist {
            let prev = prev.expect("still-on-playlist implies a prev");
            self.positions.insert(monitor_id.clone(), prev);
        }
        if pause_superseded {
            // Re-mark overdue (see the doc comment): the consumed timer is
            // restored as a pending wake rotation, fired on the next tick
            // that sees the monitor renderable instead of a full interval
            // after the dropped plan. Prompt the next tick so the mark is
            // re-evaluated (and parked) promptly rather than at the idle
            // safety tick; while still paused it simply stays pending.
            if let Some(s) = self.monitors.get_mut(monitor_id) {
                s.wake_pending = true;
                // The dropped show never reached the display. When it
                // targeted the (reverted) current item — a sole Workshop
                // item at launch is the sharp case — the wake's
                // `rotation_action` would return `None` (unchanged) and
                // swallow the wake with nothing shown, so mark the item
                // not-yet-shown: the wake branch re-emits it as a restore
                // instead of consuming the wake for nothing.
                if matches!(plan.action, RotationAction::ShowPlaylistItem { .. })
                    || (plan.action == RotationAction::Restore
                        && matches!(plan.source, WallpaperSource::Playlist { .. }))
                {
                    s.unshown_show = true;
                }
            }
            request_replan();
        } else if let Some(s) = self.monitors.get_mut(monitor_id) {
            // A manual/source supersede showed its own item in place of the
            // dropped plan, so no show is owed for the dropped slot.
            s.unshown_show = false;
        }
    }

    /// Re-queues a position change whose database write failed, so the next tick retries it
    /// instead of silently dropping it. This form is for a change drained
    /// from the deferred queue (see [`Self::take_deferred_position_changes`]),
    /// so it restores the deferred mark that drain cleared; see
    /// [`Self::queue_position_change_with_origin`].
    pub fn queue_position_change(&mut self, monitor_id: String, playlist_id: String, index: usize) {
        self.queue_position_change_with_origin(monitor_id, playlist_id, index, true);
    }

    /// [`Self::queue_position_change`] with the change's origin made
    /// explicit. Only a revision-deferred change (drained after a recorded
    /// success, its persist failed) must restore the deferred mark: the
    /// re-queued entry must not be treated as freely persistable by the
    /// next tick's `take_persistable_position_changes` (which would persist
    /// it ahead of a not-yet-confirmed revision-stamped advance), and a
    /// recorded success releases it again via
    /// [`Self::take_deferred_position_changes`]. A manual/source-change
    /// position, drained as freely persistable *before* execution, was
    /// never revision-deferred: restoring the mark for it would strand it
    /// queued indefinitely (no revision success will ever release it), so
    /// it stays releasable on the next tick. A deferred advance released
    /// by a rollback (its monitor mark is gone, but its per-entry tag in
    /// `deferred_tags` survives) is revision-deferred for this purpose: it
    /// re-queues with the mark and its tag, while the rollback change
    /// itself stays freely persistable. The boolean form tags untagged
    /// entries `0`; the persist paths use
    /// [`Self::queue_position_change_tagged`] to keep the owning plan's seq.
    fn queue_position_change_with_origin(
        &mut self,
        monitor_id: String,
        playlist_id: String,
        index: usize,
        revision_deferred: bool,
    ) {
        let entry = (monitor_id.clone(), playlist_id, index);
        let tag = if revision_deferred {
            Some(self.deferred_tags.get(&entry).copied().unwrap_or(0))
        } else {
            None
        };
        self.queue_position_change_tagged(entry, tag);
    }

    /// [`Self::queue_position_change_with_origin`] with the entry's deferred
    /// tag explicit: `Some(seq)` re-queues it as that plan's deferred change
    /// (mark restored), `None` as a freely persistable change (any tag
    /// dropped). An untagged free entry receives a fresh origin seq at
    /// enqueue (from the shared plan-seq counter): without one it had no
    /// ordering against newer persisted positions, so a failed-persist
    /// backoff requeue of the older entry could later overwrite the newer
    /// displayed position. This is the fresh-change path: it clears any
    /// failed-persist backoff for the entry, so a new trigger surfaces a
    /// persist attempt immediately instead of inheriting the previous
    /// entry's backoff (the persist-failure path uses
    /// `queue_position_persist_retry` instead, which must not reset its
    /// own counters).
    fn queue_position_change_tagged(&mut self, entry: (String, String, usize), tag: Option<u64>) {
        self.clear_position_persist_state(&entry);
        let monitor_id = entry.0.clone();
        match tag {
            Some(seq) => {
                self.deferred_tags.insert(entry.clone(), seq);
                self.record_position_entry_seq(&entry, seq);
                self.revision_deferred_positions.insert(monitor_id);
            }
            None => {
                self.deferred_tags.remove(&entry);
                let origin_seq = next_plan_seq();
                self.record_position_entry_seq(&entry, origin_seq);
            }
        }
        // Dedupe moves an already-queued entry to the back: a fresh queue of
        // the same entry is the latest word on it, so it must drain after
        // entries queued in between, not at its first-queued position.
        if let Some(existing) = self.position_changes.iter().position(|e| e == &entry) {
            self.position_changes.remove(existing);
        }
        self.position_changes.push(entry);
        request_replan();
    }

    /// Clears a position entry's failed-persist attempt count, backoff
    /// timestamp and recorded origin seq (a successful write, a superseded
    /// drop, or a fresh queue — see the callers; a fresh queue re-records
    /// its origin seq right after this clear via its tag, or a fresh
    /// enqueue allocation for an untagged free entry).
    fn clear_position_persist_state(&mut self, entry: &(String, String, usize)) {
        self.position_persist_attempts.remove(entry);
        self.position_persist_retry_at.remove(entry);
        self.position_entry_seqs.remove(entry);
    }

    /// Records `entry`'s originating plan seq (when nonzero) for the
    /// stale-persist guard: kept across release-tag retags so an older
    /// backoff entry stays recognizably older than a newer persisted one.
    fn record_position_entry_seq(&mut self, entry: &(String, String, usize), seq: u64) {
        if seq != 0 {
            self.position_entry_seqs.insert(entry.clone(), seq);
        }
    }

    /// The originating plan seq of a queued entry: its recorded origin, or
    /// its (nonzero) deferred tag when none was recorded. Freely
    /// persistable entries receive one at enqueue (see
    /// `queue_position_change_tagged`/`queue_position_persist_retry`), so
    /// the stale-persist guard can order them against newer persisted
    /// positions; `None` remains only for entries queued outside those
    /// paths (direct test pushes).
    fn position_entry_origin_seq(
        &self,
        entry: &(String, String, usize),
        tag: Option<u64>,
    ) -> Option<u64> {
        self.position_entry_seqs
            .get(entry)
            .copied()
            .or_else(|| tag.filter(|seq| *seq != 0))
    }

    /// Recomputes `monitor_id`'s revision-deferred mark from the tags
    /// actually remaining queued for it: stale-drop sites that remove a
    /// monitor's last deferred tag must clear the mark (or the next
    /// persistable drain keeps holding its free entries as
    /// revision-pending forever), and a monitor with tags left keeps it.
    fn recompute_revision_deferred_position(&mut self, monitor_id: &str) {
        if self
            .deferred_tags
            .keys()
            .any(|change| change.0 == monitor_id)
        {
            self.revision_deferred_positions
                .insert(monitor_id.to_string());
        } else {
            self.revision_deferred_positions.remove(monitor_id);
        }
    }

    /// Whether a queued entry must be dropped rather than persisted: its
    /// originating plan is older than the newest position already
    /// persisted for the same monitor+playlist, so persisting it would
    /// overwrite the newer displayed position (the older-backoff-entry
    /// case: it failed its write, backed off, and came due after a newer
    /// advance landed).
    fn position_persist_is_stale(&self, entry: &(String, String, usize), tag: Option<u64>) -> bool {
        match (
            self.position_entry_origin_seq(entry, tag),
            self.last_persisted_position_seq
                .get(&(entry.0.clone(), entry.1.clone())),
        ) {
            (Some(seq), Some(&last)) => seq < last,
            _ => false,
        }
    }

    /// Records a successful persist of `entry` under its deferred `tag`:
    /// the per-(monitor, playlist) high-water mark of persisted origin
    /// seqs the stale guard above compares against.
    fn note_position_persisted(&mut self, entry: &(String, String, usize), tag: Option<u64>) {
        if let Some(seq) = self.position_entry_origin_seq(entry, tag) {
            let key = (entry.0.clone(), entry.1.clone());
            let last = self.last_persisted_position_seq.entry(key).or_insert(0);
            *last = (*last).max(seq);
        }
    }

    /// Whether a queued entry's persist backoff has elapsed at `now` (no
    /// timestamp recorded = due now).
    fn position_persist_due(&self, entry: &(String, String, usize), now: Instant) -> bool {
        self.position_persist_retry_at
            .get(entry)
            .is_none_or(|at| *at <= now)
    }

    /// Re-queues a position entry whose database write just failed, with
    /// bounded exponential backoff: the attempt count grows, the entry is
    /// held by the drains until `now + position_persist_retry_delay(attempt)`
    /// (`next_wake` surfaces that time), and once the count reaches
    /// [`MAX_POSITION_PERSIST_ATTEMPTS`] the entry is dropped instead —
    /// its tag and backoff state are cleared, so only a fresh position
    /// change (the next trigger) surfaces a new persist attempt for it.
    /// Returns whether the entry was re-queued. Unlike
    /// `queue_position_change_tagged` this never clears the entry's own
    /// attempt count and does not `request_replan` (the backoff timestamp,
    /// surfaced via `next_wake`, paces the retry tick). The entry's origin
    /// seq is preserved across the requeue (a `Some(0)` release retag
    /// records nothing over it; an untagged entry with no recorded origin
    /// yet receives one now, at this enqueue, and keeps it thereafter).
    fn queue_position_persist_retry(
        &mut self,
        entry: (String, String, usize),
        tag: Option<u64>,
        now: Instant,
    ) -> bool {
        let attempts = self
            .position_persist_attempts
            .entry(entry.clone())
            .or_insert(0);
        *attempts = attempts.saturating_add(1);
        let attempts = *attempts;
        if attempts >= MAX_POSITION_PERSIST_ATTEMPTS {
            self.clear_position_persist_state(&entry);
            self.deferred_tags.remove(&entry);
            let monitor_id = entry.0.clone();
            if !self
                .deferred_tags
                .keys()
                .any(|change| change.0 == monitor_id)
            {
                self.revision_deferred_positions.remove(&monitor_id);
            }
            return false;
        }
        self.position_persist_retry_at
            .insert(entry.clone(), now + position_persist_retry_delay(attempts));
        let monitor_id = entry.0.clone();
        match tag {
            Some(seq) => {
                self.deferred_tags.insert(entry.clone(), seq);
                self.record_position_entry_seq(&entry, seq);
                self.revision_deferred_positions.insert(monitor_id);
            }
            None => {
                self.deferred_tags.remove(&entry);
                if !self.position_entry_seqs.contains_key(&entry) {
                    let origin_seq = next_plan_seq();
                    self.record_position_entry_seq(&entry, origin_seq);
                }
            }
        }
        if !self.position_changes.contains(&entry) {
            self.position_changes.push(entry);
        }
        true
    }

    /// Loads persisted per-display playlist positions (call before the first [`Self::plan`]).
    pub fn restore_positions(&mut self, positions: HashMap<String, (String, usize)>) {
        self.positions = positions;
    }

    /// Workshop ids shippable right now; rotation resolution skips playlist items outside
    /// this set (deleted, unreadable, OS-unsupported or untrusted Application wallpapers).
    pub fn set_playable_workshop_ids(&mut self, ids: std::collections::HashSet<String>) {
        self.playable_workshop_ids = Some(ids);
    }

    fn item_playable(&self, item: &PlaylistItem) -> bool {
        match item {
            PlaylistItem::PhotoApiDraw => true,
            PlaylistItem::Workshop { wallpaper_id } => self
                .playable_workshop_ids
                .as_ref()
                .is_none_or(|set| set.contains(wallpaper_id)),
        }
    }

    /// Positions to persist: `(monitor_id, playlist_id, index)`.
    pub fn take_position_changes(&mut self) -> Vec<(String, String, usize)> {
        self.deferred_tags.clear();
        let taken = std::mem::take(&mut self.position_changes);
        for entry in &taken {
            self.clear_position_persist_state(entry);
        }
        taken
    }

    /// Drains the `position_changes` `run_tick` may persist *before*
    /// executing this tick's plans. Changes belonging to a revision-stamped
    /// plan of this tick (or to a revision-stamped pending retry, or already
    /// deferred waiting for an outcome) stay queued in
    /// `position_changes` and are marked deferred: they persist only after
    /// an executed success is recorded (see
    /// [`Self::take_deferred_position_changes`]).
    #[cfg(test)]
    fn take_persistable_position_changes(
        &mut self,
        plans: &[PlannedRotation],
    ) -> Vec<(String, String, usize)> {
        self.take_persistable_position_changes_with_origins(plans)
            .into_iter()
            .map(|(change, _)| change)
            .collect()
    }

    /// The `take_persistable_position_changes` drain keeping each drained
    /// change's deferred tag: `Some(seq)` for a revision-deferred advance
    /// (including one released by a rollback, whose monitor mark is already
    /// gone — its tag is the exhausted plan's seq), `None` for a freely
    /// persistable change. `run_tick` forwards the tag to the persist
    /// re-queue so a failed rollback-released advance regains the deferred
    /// mark *and* its tag instead of becoming freely persistable ahead of
    /// the rollback. Held entries are tagged with their owning plan's seq:
    /// the advancing plan of this tick (or pending retry) whose
    /// `ShowPlaylistItem` slot is the queued entry, when it can be named;
    /// a named owning plan supersedes an already-tagged entry's stale tag
    /// (a retry emission's fresh seq replaces its predecessor's), and an
    /// entry no plan can be named for keeps its existing tag.
    fn take_persistable_position_changes_with_origins(
        &mut self,
        plans: &[PlannedRotation],
    ) -> Vec<((String, String, usize), Option<u64>)> {
        // The plan (this tick's or a pending retry's) whose advance queued
        // `change`: a revision-stamped `ShowPlaylistItem` for the same
        // monitor/playlist at the same index.
        let owning_seq = |change: &(String, String, usize),
                          retries: &[(PlannedRotation, Instant)]| {
            let advancing = |p: &PlannedRotation| {
                p.monitor_id == change.0
                    && p.playlist_revision != 0
                    && matches!(
                        &p.action,
                        RotationAction::ShowPlaylistItem { playlist_id, index, .. }
                            if *playlist_id == change.1 && *index == change.2
                    )
            };
            plans
                .iter()
                .find(|p| advancing(p))
                .map(|p| p.seq)
                .or_else(|| {
                    retries
                        .iter()
                        .find(|(p, _)| advancing(p))
                        .map(|(p, _)| p.seq)
                })
        };
        let mut persist = Vec::new();
        let mut held = Vec::new();
        let mut stale_monitors: Vec<String> = Vec::new();
        for change in std::mem::take(&mut self.position_changes) {
            // Stale-persist guard: an entry whose originating plan is older
            // than the newest position already persisted for this
            // monitor+playlist must be dropped, never drained — persisting
            // it would overwrite the newer displayed position (an older
            // entry that failed its write, backed off, and came due after
            // a newer advance landed). A named owning plan for this exact
            // slot adopts the entry first (its fresh seq supersedes the
            // stale origin, as the held path below retags it).
            if let Some(owning) = owning_seq(&change, &self.retries).filter(|seq| *seq != 0) {
                self.record_position_entry_seq(&change, owning);
            }
            if self.position_persist_is_stale(&change, self.deferred_tags.get(&change).copied()) {
                self.deferred_tags.remove(&change);
                self.clear_position_persist_state(&change);
                if !stale_monitors.contains(&change.0) {
                    stale_monitors.push(change.0.clone());
                }
                continue;
            }
            // A failed-persist backoff that has not elapsed yet holds the
            // entry queued as-is (tag and mark untouched): draining it
            // now would retry the failing write on this tick instead of
            // at its paced due time. A due entry's timestamp is consumed
            // here (its attempt count survives for the cap in
            // `queue_position_persist_retry` if this attempt also fails).
            if !self.position_persist_due(&change, Instant::now()) {
                held.push(change);
                continue;
            }
            self.position_persist_retry_at.remove(&change);
            let monitor_id = &change.0;
            let revision_pending = plans
                .iter()
                .any(|p| &p.monitor_id == monitor_id && p.playlist_revision != 0)
                || self
                    .retries
                    .iter()
                    .any(|(p, _)| &p.monitor_id == monitor_id && p.playlist_revision != 0)
                || self.revision_deferred_positions.contains(monitor_id);
            if revision_pending {
                self.revision_deferred_positions.insert(monitor_id.clone());
                // A named owning plan (this tick's advancing plan or a
                // pending retry for this exact slot) supersedes a stale
                // tag: retry emissions retag at stamp time in `plan`, and
                // this preference covers a retry plan reaching the drain
                // without that retag — either way the succeeding plan's
                // seq, not its failed predecessor's, must release the
                // entry. An unstamped owning plan (seq 0) never downgrades
                // an existing scoped tag to untagged.
                let owning = owning_seq(&change, &self.retries).filter(|seq| *seq != 0);
                let tag = owning
                    .or_else(|| self.deferred_tags.get(&change).copied())
                    .unwrap_or(0);
                self.record_position_entry_seq(&change, tag);
                self.deferred_tags.insert(change.clone(), tag);
                held.push(change);
            } else {
                let tag = self.deferred_tags.remove(&change);
                persist.push((change, tag));
            }
        }
        self.position_changes = held;
        // A stale drop may have removed a monitor's last deferred tag:
        // recompute its mark from the tags now remaining (held entries
        // for it re-inserted theirs above) instead of stranding it set.
        for monitor_id in &stale_monitors {
            self.recompute_revision_deferred_position(monitor_id);
        }
        persist
    }

    /// Removes and returns the deferred position changes of `monitor_id`
    /// belonging to the successfully executed plan identified by
    /// (`succeeded_seq`, `restore`) — tagged `0` (untagged legacy) or with
    /// that plan's `seq`. A `Restore` success releases none. Releasing by
    /// monitor alone let any later success persist a rollback-released
    /// unshown advance (re-queued after a split persist failure) over the
    /// rollback index. The caller persists the returned `(change, tag)`
    /// pairs; a failed persist re-queues retagged untagged (see
    /// `persist_position_changes_with_origins`), since the succeeding
    /// plan's seq will never succeed again. The monitor mark is cleared
    /// only when no tagged entries for it remain queued.
    fn take_deferred_position_changes(
        &mut self,
        monitor_id: &str,
        succeeded_seq: u64,
        restore: bool,
    ) -> Vec<((String, String, usize), u64)> {
        let mut taken = Vec::new();
        let mut kept = Vec::new();
        let mut stale_monitors: Vec<String> = Vec::new();
        for change in std::mem::take(&mut self.position_changes) {
            let tag = self.deferred_tags.get(&change).copied();
            // Stale-persist guard (see `position_persist_is_stale`): an
            // older backoff entry whose origin seq predates the newest
            // persisted position for its playlist is discarded outright,
            // even when this success would otherwise release it —
            // releasing it would persist the older index over the newer
            // one. Its tag and backoff state go with it.
            if self.position_persist_is_stale(&change, tag) {
                self.deferred_tags.remove(&change);
                self.clear_position_persist_state(&change);
                if !stale_monitors.contains(&change.0) {
                    stale_monitors.push(change.0.clone());
                }
                continue;
            }
            // A failed-persist backoff not yet elapsed keeps the entry
            // queued (tag intact) even for a releasing success: the
            // write is retried at its paced due time, not on this tick.
            let due = self.position_persist_due(&change, Instant::now());
            let releasable = !restore
                && due
                && change.0 == monitor_id
                && tag.is_some_and(|t| t == 0 || t == succeeded_seq);
            if releasable {
                // The tag transfers to the caller's persist re-queue.
                self.deferred_tags.remove(&change);
                self.position_persist_retry_at.remove(&change);
                taken.push((change, tag.unwrap_or(0)));
            } else {
                kept.push(change);
            }
        }
        self.position_changes = kept;
        // Stale drops above may have touched monitors other than the
        // releasing one (this drain scans every queued entry): recompute
        // each such monitor's mark from its remaining tags, then the
        // releasing monitor's as before.
        for stale_monitor_id in &stale_monitors {
            self.recompute_revision_deferred_position(stale_monitor_id);
        }
        self.recompute_revision_deferred_position(monitor_id);
        taken
    }

    /// Drops a monitor's deferred position changes and their mark. Used
    /// when a manual/source takeover supersedes the deferred advance: the
    /// manual action's own position handling supersedes the queued entry,
    /// which must never persist afterwards.
    fn discard_deferred_position(&mut self, monitor_id: &str) {
        self.revision_deferred_positions.remove(monitor_id);
        self.deferred_tags.retain(|(id, _, _), _| id != monitor_id);
        self.position_changes.retain(|(id, _, _)| id != monitor_id);
        self.position_persist_attempts
            .retain(|(id, _, _), _| id != monitor_id);
        self.position_persist_retry_at
            .retain(|(id, _, _), _| id != monitor_id);
        self.position_entry_seqs
            .retain(|(id, _, _), _| id != monitor_id);
    }

    /// Discards `monitor_id`'s deferred position entries tagged with a
    /// superseded plan's `seq` that do not name `keep_slot` (the slot the
    /// superseding emission actually shows): the superseded advance never
    /// reached the display, and its dead-seq tag can never be released by a
    /// later success — `note_succeeded` stays blocked by it and the entry
    /// strands queued forever. Scoped by seq+slot, like the no-fallback
    /// retry discard ([`Self::discard_deferred_position`] drops the whole
    /// monitor): entries owned by other plans, and the entry for the slot
    /// being shown, are untouched. `keep_slot == None` keeps every entry
    /// (a non-playlist emission retags all of the predecessor's entries).
    fn discard_superseded_deferred_slot(
        &mut self,
        monitor_id: &str,
        superseded_seq: u64,
        keep_slot: Option<(&str, usize)>,
    ) {
        if superseded_seq == 0 {
            return;
        }
        let stale: Vec<(String, String, usize)> = self
            .deferred_tags
            .iter()
            .filter(|(change, tag)| {
                change.0 == monitor_id
                    && **tag == superseded_seq
                    && keep_slot.is_some_and(|(playlist_id, index)| {
                        change.1 != playlist_id || change.2 != index
                    })
            })
            .map(|(change, _)| change.clone())
            .collect();
        if stale.is_empty() {
            return;
        }
        for change in &stale {
            self.deferred_tags.remove(change);
            self.clear_position_persist_state(change);
        }
        self.position_changes
            .retain(|change| !stale.contains(change));
        if !self
            .deferred_tags
            .keys()
            .any(|change| change.0 == monitor_id)
        {
            self.revision_deferred_positions.remove(monitor_id);
        }
    }

    /// Discards a superseded plan's deferred entries when a *fresh* plan
    /// supersedes it: a fresh emission carries no predecessor `seq`, so the
    /// stamp loop's slot-scoped retag never runs for it and an entry tagged
    /// with the superseded seq keeps a dead tag no later success releases.
    /// The entry for the slot the fresh plan shows (`keep_slot`) is kept —
    /// the persistable drain retags it to the fresh plan's seq via its
    /// owning-plan match — and every other entry for the seq is discarded;
    /// a fresh plan naming no slot adopts no entry, so all of the seq's
    /// entries go.
    fn discard_superseded_deferred_on_fresh_emission(
        &mut self,
        monitor_id: &str,
        superseded_seq: u64,
        keep_slot: Option<(String, usize)>,
    ) {
        if superseded_seq == 0 {
            return;
        }
        if let Some((playlist_id, index)) = &keep_slot {
            self.discard_superseded_deferred_slot(
                monitor_id,
                superseded_seq,
                Some((playlist_id.as_str(), *index)),
            );
            return;
        }
        let stale: Vec<(String, String, usize)> = self
            .deferred_tags
            .iter()
            .filter(|(change, tag)| change.0 == monitor_id && **tag == superseded_seq)
            .map(|(change, _)| change.clone())
            .collect();
        if stale.is_empty() {
            return;
        }
        for change in &stale {
            self.deferred_tags.remove(change);
            self.clear_position_persist_state(change);
        }
        self.position_changes
            .retain(|change| !stale.contains(change));
        if !self
            .deferred_tags
            .keys()
            .any(|change| change.0 == monitor_id)
        {
            self.revision_deferred_positions.remove(monitor_id);
        }
    }

    /// When the next timed rotation (or a visibility re-check) is due after the last plan,
    /// or when the earliest failed-persist backoff comes due — whichever is sooner, so
    /// the loop runs a full tick for the paced position retry instead of waiting for a
    /// rotation or the idle safety net.
    pub fn next_wake(&self) -> Option<Instant> {
        let persist_retry = self.position_persist_retry_at.values().min().copied();
        match (self.next_wake, persist_retry) {
            (Some(due), Some(retry)) => Some(due.min(retry)),
            (Some(due), None) => Some(due),
            (None, Some(retry)) => Some(retry),
            (None, None) => None,
        }
    }

    /// The user asked for the next item of `monitor_id` now; applied by the next [`Self::plan`].
    pub fn note_force_next(&mut self, monitor_id: &str) {
        self.note_force_next_at(monitor_id, Instant::now());
    }

    /// Like [`Self::note_force_next`], keeping the press time from
    /// [`request_next`]: the absent-monitor staleness bound ages the press, not
    /// the tick that happened to drain it.
    pub(crate) fn note_force_next_at(&mut self, monitor_id: &str, pressed_at: Instant) {
        self.forced.push((monitor_id.to_string(), pressed_at));
    }

    /// Records a manual rotation; applied by the next [`Self::plan`].
    pub fn note_manual(&mut self, note: ManualNote) {
        self.manual.push(note);
    }

    /// Preserve playlist position while disconnected, but restore the closed window on replug.
    pub fn mark_disconnected(&mut self, monitor_id: &str) {
        if let Some(schedule) = self.monitors.get_mut(monitor_id) {
            schedule.restore_pending = true;
            // Mirror immediately: `controls::forced_next_can_advance` must
            // see the pending restore before the next `plan` re-mirrors.
            mirror_live_schedule(monitor_id, schedule);
        }
    }

    /// Current playlist position of a monitor.
    pub fn playlist_index(&self, monitor_id: &str) -> Option<usize> {
        self.monitors.get(monitor_id).map(|s| s.playlist_index)
    }

    /// Decides this tick's rotations and marks them as done at `now` (failures are not retried
    /// before the next interval, so a missing wallpaper is not re-applied every second).
    pub fn plan(
        &mut self,
        now: Instant,
        monitors: &[MonitorTick],
        wake_generation: u64,
        clone_photos: bool,
    ) -> Vec<PlannedRotation> {
        self.plan_inner(
            now,
            monitors,
            wake_generation,
            clone_photos,
            None,
            None,
            None,
        )
    }

    /// [`Self::plan`] with the tick's drain-time stamps: `manual_snapshot` is
    /// taken atomically with the `MANUAL_NOTES` drain in `run_tick` (before the
    /// notes reach `self.manual`), and `playlist_revision` is the revision of
    /// the playlist snapshot `monitors` was built from. `routed_groups` maps
    /// each tick monitor to the ids sharing its routed (span) entry at drain
    /// time, so a manual note for the span source or a sibling also cleans
    /// this monitor's retry/deferred/rollback bookkeeping (its own id alone
    /// would never match that note). Direct `plan` callers (tests) pass
    /// `None` and get the live generations / current revision sampled at the
    /// batch take below. See [`take_manual_notes_with_snapshot`].
    fn plan_inner(
        &mut self,
        now: Instant,
        monitors: &[MonitorTick],
        wake_generation: u64,
        clone_photos: bool,
        manual_snapshot: Option<ManualGenerationsSnapshot>,
        playlist_revision: Option<u64>,
        routed_groups: Option<&HashMap<String, Vec<(String, u64)>>>,
    ) -> Vec<PlannedRotation> {
        if !self.launched && monitors.is_empty() {
            // The monitor list is not known yet: keep "Rotate on App Launch" for the first
            // tick that sees a display. Forced presses queued meanwhile still
            // age out here: no tick examines them on this path, so without
            // the bound a press from long before launch burst-applied
            // (with every other queued press) on the first tick that sees
            // a display.
            self.forced
                .retain(|(_, pressed_at)| forced_press_is_fresh(*pressed_at, now));
            return Vec::new();
        }
        let launch = !std::mem::replace(&mut self.launched, true);
        let woke = std::mem::replace(&mut self.wake_generation, wake_generation) != wake_generation;
        let manual = std::mem::take(&mut self.manual);
        let forced = std::mem::take(&mut self.forced);
        // Generation snapshot for this tick's plan stamps — not sampled live
        // here in production: `run_tick` passes the snapshot taken atomically
        // with its `MANUAL_NOTES` drain (`take_manual_notes_with_snapshot`),
        // before draining. A manual rotation landing after that drain (or
        // during this long `plan`) bumps the live generations after the
        // snapshot, so plans emitted here keep the pre-manual stamp and
        // `execute_plan` drops them as superseded. Sampling the live
        // generations at the batch take below (the `None` fallback for direct
        // callers) would fold a bump that landed after the drain — whose note
        // is not in this tick's batch — into the stamp and let the plan
        // overwrite the manual action. Notes in the drained batch already
        // bumped before the snapshot, so their stamp is correctly post-manual.
        let manual_generations_snapshot =
            manual_snapshot.unwrap_or_else(current_manual_generations_snapshot);
        // Playlist revision stamped onto `ShowPlaylistItem` plans: the tick
        // passes the revision of the snapshot `monitors` was built from, so an
        // edit landing after that snapshot (including during the playable-hash
        // awaits before `plan`) moves the live counter and `execute_plan`
        // drops the stale plan. The fallback samples the live counter for
        // direct callers.
        let stamped_playlist_revision = playlist_revision.unwrap_or_else(current_playlist_revision);
        for (id, schedule) in &mut self.monitors {
            if !monitors.iter().any(|m| &m.monitor_id == id) {
                schedule.restore_pending = true;
            }
        }
        // Manual notes for monitors absent from this tick cannot be applied by
        // the present-monitor loop below (it filters by tick monitor), so apply
        // them here instead of dropping them with the taken list: supersede any
        // pending retry/failure/rollback bookkeeping (keyed independently of the
        // schedule entry, so this works even with no entry) and restart the
        // absent monitor's timer. A playlist restart is deferred to the next
        // tick that sees the monitor (first-item index needs its playlist).
        {
            let present: std::collections::BTreeSet<&str> =
                monitors.iter().map(|m| m.monitor_id.as_str()).collect();
            for note in &manual {
                let targets: Vec<String> = match &note.monitor_id {
                    Some(id) => {
                        // The noted monitor itself when absent, plus every
                        // absent sibling sharing its drain-time routed
                        // group: the present-monitor loop below only cleans
                        // monitors in this tick, so an absent (disconnected)
                        // sibling's retry/deferred/position_prev would
                        // linger past the manual action that superseded its
                        // shared runtime. The group snapshot includes
                        // disconnected siblings via the route decision (see
                        // `take_manual_notes_with_snapshot_and_routed_groups`).
                        let mut targets: Vec<String> = Vec::new();
                        if !present.contains(id.as_str()) {
                            targets.push(id.clone());
                        }
                        if let Some(groups) = routed_groups {
                            for group in groups.values() {
                                if group.iter().any(|(gid, _)| gid == id) {
                                    for (gid, _) in group {
                                        if !present.contains(gid.as_str()) && !targets.contains(gid)
                                        {
                                            targets.push(gid.clone());
                                        }
                                    }
                                }
                            }
                        }
                        targets
                    }
                    None => {
                        let mut ids: Vec<String> = self
                            .monitors
                            .iter()
                            .filter(|(id, s)| {
                                !present.contains(id.as_str())
                                    && s.source == WallpaperSource::PhotoApi
                            })
                            .map(|(id, _)| id.clone())
                            .collect();
                        // Entry-less pending retries for absent Photo API monitors
                        // are superseded by a global note too.
                        for (retry, _) in &self.retries {
                            if !present.contains(retry.monitor_id.as_str())
                                && retry.source == WallpaperSource::PhotoApi
                                && !ids.contains(&retry.monitor_id)
                            {
                                ids.push(retry.monitor_id.clone());
                            }
                        }
                        ids
                    }
                };
                for id in targets {
                    self.retries.retain(|(p, _)| p.monitor_id != id);
                    self.failures.remove(&id);
                    // Consume the rollback base to revert the in-memory
                    // index to the displayed item (present-monitor manual
                    // handling does the same): the reconnect restore must
                    // resume what is on screen, not the superseded advance.
                    let position_prev = self.position_prev.remove(&id);
                    self.discard_deferred_position(&id);
                    if let Some(prev) = &position_prev {
                        let prev = prev.clone();
                        if let Some(s) = self.monitors.get_mut(&id) {
                            if matches!(
                                &s.source,
                                WallpaperSource::Playlist { playlist_id } if playlist_id == &prev.0
                            ) {
                                s.playlist_index = prev.1;
                                self.positions.insert(id.clone(), prev);
                            }
                        }
                    }
                    // The playlist-restart flag applies only to the noted
                    // monitor (or to every direct target of a global note):
                    // absent routed siblings above already reverted their
                    // index to the displayed item via `position_prev`, like
                    // the present-monitor sibling path — a restart note for
                    // the span source must not also reset them to item 0.
                    let restart_target = note.monitor_id.is_none()
                        || note.monitor_id.as_deref() == Some(id.as_str());
                    if let Some(s) = self.monitors.get_mut(&id) {
                        s.last_rotation = now;
                        s.wake_pending = false;
                        s.restore_pending = true;
                        if note.restart_playlist && restart_target {
                            s.restart_playlist_pending = true;
                        }
                    } else if note.restart_playlist && restart_target {
                        // No schedule entry yet (the monitor was absent from
                        // every tick so far): record the restart itself so
                        // seeding on its first appearance starts at the
                        // first item instead of the persisted position.
                        self.pending_playlist_restarts.insert(id);
                    }
                }
            }
        }

        let mut out = Vec::new();
        // Forced presses whose monitor took an early branch (source change / manual
        // note / launch-restore) this tick: restored into `self.forced` below so the
        // press is applied next tick instead of being silently consumed. Presses for
        // monitors absent this tick are likewise requeued (bounded by
        // [`MAX_FORCED_NEXT_AGE`]) instead of being dropped with the taken list.
        let mut requeue_forced: Vec<(String, Instant)> = Vec::new();
        // Monitors whose pending retry a forced press cleared this tick: the failed
        // advance never reached the display, so the position loop below must not
        // overwrite `position_prev` (the actually-displayed rollback base) with the
        // failed plan's unshown index.
        let mut forced_suppress_position_prev: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        // Monitors seeded this tick (a fresh schedule entry, or an existing
        // entry whose source change re-seeded its index below): only they
        // may use the position loop's seed fallback as a rollback base —
        // an existing entry's displayed item is what it is, even when that
        // item became inapplicable, and the first playable item was never
        // shown for it (see the position loop).
        let mut seeded_this_tick: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        for m in monitors {
            let first_index = m
                .playlist
                .as_ref()
                .and_then(|p| {
                    p.items.iter().position(|item| {
                        playlist_item_allowed(p.mode, item) && self.item_playable(item)
                    })
                })
                .unwrap_or(0);
            let is_new = !self.monitors.contains_key(&m.monitor_id);
            if is_new {
                seeded_this_tick.insert(m.monitor_id.clone());
            }
            let saved_index = match (&m.source, &m.playlist, self.positions.get(&m.monitor_id)) {
                (
                    WallpaperSource::Playlist { playlist_id },
                    Some(playlist),
                    Some((saved_id, idx)),
                ) if saved_id == playlist_id
                    && playlist.items.get(*idx).is_some_and(|i| {
                        playlist_item_allowed(playlist.mode, i) && self.item_playable(i)
                    }) =>
                {
                    Some(*idx)
                }
                _ => None,
            };
            let seeded = is_new && saved_index.is_some();
            let notes: Vec<&ManualNote> = manual
                .iter()
                .filter(|n| match &n.monitor_id {
                    Some(id) => id == &m.monitor_id,
                    None => m.source == WallpaperSource::PhotoApi,
                })
                .collect();
            // A manual note for the routed span source or a sibling sharing
            // this monitor's routed entry supersedes this monitor's shared
            // runtime just as its own note would, but never matches the
            // own-id filter above: clean this monitor at note time too.
            let sibling_manual = routed_groups.is_some_and(|groups| {
                groups.get(&m.monitor_id).is_some_and(|group| {
                    manual.iter().any(|n| {
                        matches!(&n.monitor_id, Some(id)
                            if group.iter().any(|(gid, _)| gid == id))
                    })
                })
            });
            // A manual rotation/apply supersedes any queued retry for this monitor: the retry
            // was planned against the pre-manual state and would overwrite the user's action
            // when it fires (its source re-check passes whenever the source is unchanged).
            let source_changed = self
                .monitors
                .get(&m.monitor_id)
                .is_some_and(|s| s.source != m.source);
            if source_changed || !notes.is_empty() || sibling_manual {
                let id = &m.monitor_id;
                self.retries.retain(|(p, _)| &p.monitor_id != id);
                self.failures.remove(id);
                // The pre-advance position a dropped retry would roll back to is stale
                // once the user/manual path took over this display; keeping it would
                // let a later unrelated failure "roll back" to an item that was never
                // superseded by the failed rotation. Consume it instead to revert
                // the in-memory index to the actually-displayed item: a
                // restart=false manual (photo rotation on the current item)
                // discards the deferred advance below AND reverts the index
                // like the restart path resets it, so the next advance starts
                // from what is on screen rather than skipping from the
                // unshown advanced slot (whose `positions` entry would
                // otherwise also keep the deferred change looking persisted).
                // A restart note resets to the first item at 831 and a source
                // change does the same at 812, overwriting this revert.
                if let Some(prev) = self.position_prev.remove(id) {
                    let still_on_playlist = matches!(
                        &m.source,
                        WallpaperSource::Playlist { playlist_id } if playlist_id == &prev.0
                    );
                    if still_on_playlist {
                        if let Some(s) = self.monitors.get_mut(id) {
                            s.playlist_index = prev.1;
                        }
                        self.positions.insert(id.clone(), prev);
                    }
                }
                // Likewise, deferred (unpersisted) revision-stamped changes
                // of the superseded advance must not persist later: the
                // manual/source path owns this display's position now.
                self.discard_deferred_position(id);
            }
            // A disconnect/reconnect restore (below) must not silently drop a pending
            // retry: capture it before the schedule entry is borrowed, and take it
            // out of `retries` (its failure count is kept) so the restore branch can
            // re-emit a still-valid draw instead of a resumed restore. The retry loop
            // at the end of `plan` would otherwise drop it against the restore plan
            // while clearing the failure count.
            let restore_queued = launch
                || is_new
                || self
                    .monitors
                    .get(&m.monitor_id)
                    .is_some_and(|s| s.restore_pending);
            let pending_retry = if restore_queued {
                let found = self
                    .retries
                    .iter()
                    .find(|(p, _)| p.monitor_id == m.monitor_id)
                    .map(|(p, _)| p.clone());
                if found.is_some() {
                    self.retries.retain(|(p, _)| p.monitor_id != m.monitor_id);
                }
                found
            } else {
                None
            };
            let playable_ids = self.playable_workshop_ids.as_ref();
            // A restart recorded while this monitor had no entry yet (see the
            // absent-manual handling above) is consumed here, at seed time:
            // the fresh entry starts at the first item, not the persisted
            // position the manual apply already superseded.
            let pending_restart = is_new && self.pending_playlist_restarts.remove(&m.monitor_id);
            let s = self
                .monitors
                .entry(m.monitor_id.clone())
                .or_insert_with(|| MonitorSchedule {
                    source: m.source.clone(),
                    last_rotation: now,
                    playlist_index: if pending_restart {
                        first_index
                    } else {
                        saved_index.unwrap_or(first_index)
                    },
                    wake_pending: false,
                    restore_pending: false,
                    unshown_show: false,
                    restart_playlist_pending: false,
                });
            if s.source != m.source {
                // Someone (monitor_apply_wallpaper) already showed the new source.
                seeded_this_tick.insert(m.monitor_id.clone());
                s.source = m.source.clone();
                s.last_rotation = now;
                s.playlist_index = first_index;
                s.wake_pending = false;
                s.unshown_show = false;
                s.restart_playlist_pending = false;
                if !s.restore_pending {
                    // Forced presses were already taken for this tick; requeue them
                    // so the explicit next is not consumed by this early branch.
                    for entry in forced.iter().filter(|(id, _)| id == &m.monitor_id) {
                        requeue_forced.push(entry.clone());
                    }
                    continue;
                }
            }
            if !notes.is_empty() || sibling_manual {
                s.last_rotation = now;
                s.wake_pending = false;
                s.unshown_show = false;
                if notes.iter().any(|n| n.restart_playlist) || s.restart_playlist_pending {
                    s.playlist_index = first_index;
                    s.restart_playlist_pending = false;
                }
                if !s.restore_pending {
                    for entry in forced.iter().filter(|(id, _)| id == &m.monitor_id) {
                        requeue_forced.push(entry.clone());
                    }
                    continue;
                }
            }
            // A playlist restart deferred from an absent-monitor manual note
            // (applied above on an earlier tick): reset to the first item now
            // that this tick can see the monitor, before any branch reads it.
            if notes.is_empty() && s.restart_playlist_pending {
                s.playlist_index = first_index;
                s.restart_playlist_pending = false;
            }
            if woke && m.interval_secs > 0 {
                s.wake_pending = true;
            }

            if launch || is_new || s.restore_pending {
                // Seed every restore from this tick's playlist/playable snapshot
                // (`restored_playlist_action` on the just-seeded index), including
                // an unseeded new monitor whose index came from `first_index`
                // above using that same snapshot's playable set. Delegating to the
                // generic Restore would recompute the first playable item fresh at
                // execute time, where an Application verdict cached from the tick
                // may have changed — displayed item and persisted index would
                // diverge and the next advance would skip the shown item.
                let restore = if s.restore_pending || seeded || is_new {
                    restored_playlist_action(s, m, playable_ids).unwrap_or(RotationAction::Restore)
                } else {
                    RotationAction::Restore
                };
                s.restore_pending = false;
                let rotate = launch && m.interval_secs > 0 && m.renderable;
                let rotated = rotate
                    .then(|| rotation_action(s, m, true, playable_ids))
                    .flatten();
                let no_rotation = rotated.is_none();
                let mut resumed = no_rotation;
                let mut photo_draw_retry = false;
                let mut action = rotated.unwrap_or(restore);
                // Disconnect/reconnect during a pending Photo API draw retry: the
                // retry was for a slot that was never drawn, so re-emit that draw
                // (resumed=false) instead of resuming the advanced slot, which
                // would re-show the previous photo and drop the retry. Still-valid
                // check via `revalidated_retry`; NextPhoto retries pass it trivially.
                if no_rotation {
                    if let Some(retry) = &pending_retry {
                        let is_draw_retry = match &retry.action {
                            RotationAction::NextPhoto => retry.source == WallpaperSource::PhotoApi,
                            RotationAction::ShowPlaylistItem { item, .. } => {
                                matches!(item, PlaylistItem::PhotoApiDraw)
                            }
                            RotationAction::Restore => false,
                        };
                        if is_draw_retry {
                            if let Some(plan) = revalidated_retry(retry, m, playable_ids) {
                                if let RotationAction::ShowPlaylistItem { index, .. } = &plan.action
                                {
                                    s.playlist_index = *index;
                                }
                                action = plan.action;
                                resumed = false;
                                photo_draw_retry = true;
                            }
                        }
                    }
                }
                // The pending retry captured above was consumed from
                // `retries` even when it is not re-emitted here as a draw
                // (not a draw retry, no longer revalidatable, or a launch
                // rotation superseded it): its deferred entry stays tagged
                // with the retry's seq, which this fresh plan's stamp kills
                // — a restore success releases none and no other success
                // matches that seq, so the entry would strand behind the
                // deferred mark. Discard it slot-scoped against the slot
                // actually emitted; a re-emitted draw retry keeps its entry
                // (same slot, adopted by the persistable drain's retag).
                let superseded_retry_seq = if photo_draw_retry {
                    None
                } else {
                    pending_retry.as_ref().map(|retry| retry.seq)
                };
                let keep_slot = match &action {
                    RotationAction::ShowPlaylistItem {
                        playlist_id, index, ..
                    } => Some((playlist_id.clone(), *index)),
                    _ => None,
                };
                s.last_rotation = now;
                s.wake_pending = false;
                s.unshown_show = false;
                out.push(PlannedRotation {
                    monitor_id: m.monitor_id.clone(),
                    source: m.source.clone(),
                    trigger: RotationTrigger::AppLaunch,
                    action,
                    resumed,
                    photo_draw_retry,
                    seq: 0,
                    manual_generation: 0,
                    manual_global_generation: 0,
                    manual_routed_generations: Vec::new(),
                    playlist_revision: 0,
                });
                if let Some(seq) = superseded_retry_seq {
                    self.discard_superseded_deferred_on_fresh_emission(
                        &m.monitor_id,
                        seq,
                        keep_slot.clone(),
                    );
                }
                // A prior advance still running detached (or one that
                // exhausted its retries with no rollback base standing) owns
                // a deferred entry tagged with its seq, which this fresh
                // restore plan's stamp kills: no later success releases it
                // (the next timer's latest-capture sees this restore's seq,
                // not the prior one), so it would strand behind the deferred
                // mark. Capture it like the timer branch and discard it
                // slot-scoped against the slot actually emitted.
                let superseded_seqs = Self::superseded_seqs_in(
                    &self.detached_in_flight,
                    &self.position_prev,
                    &self.latest_seq,
                    &self.deferred_tags,
                    &self.failures,
                    &m.monitor_id,
                );
                for seq in &superseded_seqs {
                    self.discard_superseded_deferred_on_fresh_emission(
                        &m.monitor_id,
                        *seq,
                        keep_slot.clone(),
                    );
                }
                if forced.iter().any(|(id, _)| id == &m.monitor_id) {
                    for entry in forced.iter().filter(|(id, _)| id == &m.monitor_id) {
                        requeue_forced.push(entry.clone());
                    }
                }
                continue;
            }
            if forced.iter().any(|(id, _)| id == &m.monitor_id) {
                // An explicit user "next" supersedes any pending retry for this monitor:
                // the retry was planned against the pre-press state and must not fire
                // afterwards (the retry loop would also drop it against this plan, losing
                // the rollback bookkeeping).
                let superseded_retry_seqs: Vec<u64> = self
                    .retries
                    .iter()
                    .filter(|(p, _)| p.monitor_id == m.monitor_id)
                    .map(|(p, _)| p.seq)
                    .collect();
                let cleared_retry = !superseded_retry_seqs.is_empty();
                if cleared_retry {
                    forced_suppress_position_prev.insert(m.monitor_id.clone());
                }
                self.retries.retain(|(p, _)| p.monitor_id != m.monitor_id);
                self.failures.remove(&m.monitor_id);
                // A prior advance still running detached (or one that
                // exhausted its retries with no rollback base standing) owns
                // a deferred entry tagged with its seq, which this forced
                // plan's stamp kills — the next timer's latest-capture would
                // see the forced seq instead. Capture it like the timer
                // branch and discard it slot-scoped at emission below.
                let superseded_detached_seqs = Self::superseded_seqs_in(
                    &self.detached_in_flight,
                    &self.position_prev,
                    &self.latest_seq,
                    &self.deferred_tags,
                    &self.failures,
                    &m.monitor_id,
                );
                // User-requested "next": advance now, even while paused or set to "Never".
                // Repeated presses within one tick each count: advance that many steps and
                // show the final item (the Photo API branch draws once per request).
                s.last_rotation = now;
                s.wake_pending = false;
                let presses = forced.iter().filter(|(id, _)| id == &m.monitor_id).count();
                let mut action = None;
                for _ in 0..presses {
                    match rotation_action(s, m, false, playable_ids) {
                        Some(next) => action = Some(next),
                        None => break,
                    }
                }
                if let Some(action) = action {
                    let keep_slot = match &action {
                        RotationAction::ShowPlaylistItem {
                            playlist_id, index, ..
                        } => Some((playlist_id.clone(), *index)),
                        _ => None,
                    };
                    s.unshown_show = false;
                    out.push(PlannedRotation {
                        monitor_id: m.monitor_id.clone(),
                        source: m.source.clone(),
                        trigger: RotationTrigger::Manual,
                        action,
                        resumed: false,
                        photo_draw_retry: false,
                        seq: 0,
                        manual_generation: 0,
                        manual_global_generation: 0,
                        manual_routed_generations: Vec::new(),
                        playlist_revision: 0,
                    });
                    // The cleared retry's advance (and any detached /
                    // post-exhaustion prior advance captured above) never
                    // reached the display and its deferred entry is tagged
                    // with a now-dead seq: the fresh forced plan's stamp
                    // kills that seq, so no later success releases the entry
                    // and it would strand queued, blocking the deferred
                    // mark. Discard it slot-scoped like the retry-fallback
                    // discard — the entry for the slot this press actually
                    // shows is kept and adopted by the persistable drain's
                    // retag.
                    for seq in superseded_retry_seqs
                        .iter()
                        .chain(&superseded_detached_seqs)
                    {
                        self.discard_superseded_deferred_on_fresh_emission(
                            &m.monitor_id,
                            *seq,
                            keep_slot.clone(),
                        );
                    }
                } else if cleared_retry {
                    // The press cleared the retry but has nothing to show
                    // (the playlist emptied or every item is now
                    // disallowed/unplayable): the cleared advance never
                    // reached the display, so discard its deferred changes
                    // with their mark and revert the in-memory/persisted
                    // position to the displayed rollback base — the same
                    // discard+revert the retry loop performs when a stored
                    // retry no longer fits. Without it the unshown index
                    // stays queued (and in `positions`) as if shown.
                    if let Some(prev) = self.position_prev.remove(&m.monitor_id) {
                        let still_on_playlist = matches!(
                            &m.source,
                            WallpaperSource::Playlist { playlist_id } if playlist_id == &prev.0
                        );
                        if still_on_playlist {
                            s.playlist_index = prev.1;
                            self.positions.insert(m.monitor_id.clone(), prev);
                        }
                    }
                    // Last, once `s`/`playable_ids` borrows are dead: the
                    // helper (mark + per-entry origins + queued changes).
                    self.discard_deferred_position(&m.monitor_id);
                }
                continue;
            }
            if m.interval_secs == 0 {
                s.wake_pending = false;
                continue;
            }
            if !m.renderable {
                continue;
            }
            // While a retry of this monitor's last rotation is pending, do not plan the
            // next automatic rotation. With an interval shorter than `RETRY_DELAY` the
            // timer would otherwise advance the playlist again (and overwrite
            // `position_prev`), so the pending retry is dropped at its due tick against
            // the newer plan and the rollback base desyncs from what is displayed. The
            // retry loop below emits the retry when due and restarts the timer there.
            if self
                .retries
                .iter()
                .any(|(p, _)| p.monitor_id == m.monitor_id)
            {
                continue;
            }
            let trigger = if s.wake_pending {
                RotationTrigger::DisplayWake
            } else if is_due(now, s.last_rotation, m.interval_secs) {
                RotationTrigger::Timer
            } else {
                continue;
            };
            // A prior advance that is still running detached (or one that
            // exhausted its retries with no rollback base standing) owns a
            // deferred entry tagged with its seq; this fresh timer/wake
            // plan's stamp kills that seq, so the entry could never be
            // released by the new plan's success and would strand behind
            // the deferred mark. Capture the superseded seqs now (the
            // detached track, plus the latest stamped seq while no
            // rollback base stands — including a completed-exhausted
            // latest seq whose retagged entry sits behind a still-tracked
            // older detached plan) and discard their entries slot-scoped
            // at emission below.
            let superseded_seqs = Self::superseded_seqs_in(
                &self.detached_in_flight,
                &self.position_prev,
                &self.latest_seq,
                &self.deferred_tags,
                &self.failures,
                &m.monitor_id,
            );
            // Decide the action before consuming the wake/timer.
            // `rotation_action` returns `None` for an unchanged sole
            // Workshop item, which is only correct when that item was
            // actually shown: a show dropped pause-superseded before it
            // executed (`unshown_show`, e.g. the launch rotation of a
            // single-item playlist) was never shown, so consuming the
            // wake there lost the item for good. Re-emit the current item
            // as a restore instead; when nothing displayable can be
            // restored yet, leave the wake (and the mark) unconsumed for
            // the next recheck rather than swallowing them.
            let mut action = rotation_action(s, m, false, playable_ids);
            if action.is_none() && s.unshown_show {
                match restored_playlist_action(s, m, playable_ids) {
                    Some(restored) => action = Some(restored),
                    None => {
                        s.wake_pending = true;
                        continue;
                    }
                }
            }
            s.last_rotation = now;
            s.wake_pending = false;
            if let Some(action) = action {
                s.unshown_show = false;
                let keep_slot = match &action {
                    RotationAction::ShowPlaylistItem {
                        playlist_id, index, ..
                    } => Some((playlist_id.clone(), *index)),
                    _ => None,
                };
                out.push(PlannedRotation {
                    monitor_id: m.monitor_id.clone(),
                    source: m.source.clone(),
                    trigger,
                    action,
                    resumed: false,
                    photo_draw_retry: false,
                    seq: 0,
                    manual_generation: 0,
                    manual_global_generation: 0,
                    manual_routed_generations: Vec::new(),
                    playlist_revision: 0,
                });
                for seq in &superseded_seqs {
                    self.discard_superseded_deferred_on_fresh_emission(
                        &m.monitor_id,
                        *seq,
                        keep_slot.clone(),
                    );
                }
            }
        }

        // Forced presses consumed by an early branch above fire on the next tick.
        // Presses for monitors absent this tick were never examined by the loop
        // above: keep them queued (with their original press time) until the
        // monitor appears or they age out, instead of dropping them with the
        // taken list. Present-monitor requeues prompt an immediate next tick;
        // absent-only requeues rely on the monitor-list change detection (or the
        // idle safety tick) rather than spinning full ticks every second.
        let prompt_replan = requeue_forced
            .iter()
            .any(|(id, _)| monitors.iter().any(|m| &m.monitor_id == id));
        for (id, at) in &forced {
            if !monitors.iter().any(|m| &m.monitor_id == id) && forced_press_is_fresh(*at, now) {
                requeue_forced.push((id.clone(), *at));
            }
        }
        if !requeue_forced.is_empty() {
            self.forced.extend(requeue_forced);
            if prompt_replan {
                request_replan();
            }
        }

        // Failed rotations whose retry is due. A newer plan or a changed source supersedes them.
        // `playable_ids` is re-borrowed per retry below (not held across the
        // loop) so the no-fallback discard can call the `&mut self` helper.
        let mut waiting = Vec::new();
        for (retry, due) in std::mem::take(&mut self.retries) {
            let Some(m) = monitors.iter().find(|m| m.monitor_id == retry.monitor_id) else {
                // Disconnected: keep the retry (and its failure count) waiting for
                // the reconnect restore, which re-emits a still-valid draw. Dropping
                // it here would lose the pending rotation on the first absent tick.
                waiting.push((retry, now + NOT_RENDERABLE_RECHECK));
                continue;
            };
            if m.source != retry.source || out.iter().any(|p| p.monitor_id == retry.monitor_id) {
                self.failures.remove(&retry.monitor_id);
                continue;
            }
            if due <= now {
                // "Never" (interval 0) suppresses a due retry like the
                // timer branch above: a retry left pending from before the
                // user set Never must not execute once on the next tick.
                // The retry stays queued (rechecked like a non-renderable
                // monitor) in case an interval is set again; retries that
                // run despite suspension (forced presses, restores, photo
                // draw retries) are user/launcher intent rather than timer
                // rotations and still fire, exactly as the timer guard
                // sits after the restore/forced branches in `plan`.
                // The renderable gate gets the same exception: a
                // despite-suspended retry (forced press, restore, photo
                // draw retry) was already consumed at plan time, so
                // holding it for renderability would strand it behind a
                // suspension its fresh emission ignored — and
                // `execute_plan`'s recheck exempts these plans from the
                // suspended/unrenderable drop, so emitting is safe.
                let runs_despite_suspended = plan_runs_despite_suspended(&retry);
                if (m.renderable || runs_despite_suspended)
                    && (m.interval_secs != 0 || runs_despite_suspended)
                {
                    let playable_ids = self.playable_workshop_ids.as_ref();
                    // The retry was planned against an older snapshot: revalidate it
                    // against the current playlist (mode + playability + item identity)
                    // and fall through to the current playable item when it no longer
                    // fits, instead of executing the stored plan blindly.
                    let plan = match revalidated_retry(&retry, m, playable_ids) {
                        Some(plan) => plan,
                        None => {
                            let restored = {
                                let Some(schedule) = self.monitors.get_mut(&retry.monitor_id)
                                else {
                                    self.failures.remove(&retry.monitor_id);
                                    continue;
                                };
                                restored_playlist_action(schedule, m, playable_ids)
                            };
                            let Some(action) = restored else {
                                // Nothing displayable to fall back to and the
                                // stored retry no longer fits the edited
                                // playlist: the advance it carried never
                                // reached the display. Drop its deferred
                                // position changes with their mark (releasing
                                // the mark alone would let the queued unshown
                                // index persist on a later tick), forget the
                                // rollback base, and put the in-memory
                                // position back to the displayed item it
                                // records — the persisted position still
                                // holds it because the deferred change never
                                // landed, so no replacement change is queued.
                                // The end-of-plan mirror refresh republishes
                                // the reverted index.
                                self.failures.remove(&retry.monitor_id);
                                self.discard_deferred_position(&retry.monitor_id);
                                if let Some(prev) = self.position_prev.remove(&retry.monitor_id) {
                                    let still_on_playlist =
                                        self.monitors.get(&retry.monitor_id).is_some_and(|s| {
                                            matches!(
                                                &s.source,
                                                WallpaperSource::Playlist { playlist_id }
                                                if *playlist_id == prev.0
                                            )
                                        });
                                    if still_on_playlist {
                                        if let Some(s) = self.monitors.get_mut(&retry.monitor_id) {
                                            s.playlist_index = prev.1;
                                        }
                                        self.positions.insert(retry.monitor_id.clone(), prev);
                                    }
                                }
                                continue;
                            };
                            // Fallback to a different slot than the failed
                            // advance showed: that advance's deferred entry
                            // (tagged with the retry's seq) names a slot
                            // nobody will show, and no later success can
                            // release it (the stamp-time retag below is
                            // slot-scoped too) — discard it now, scoped by
                            // the superseded seq+slot, like the no-fallback
                            // discard above. A fallback to the same slot
                            // keeps (and retags) its entry.
                            let keep_slot = match &action {
                                RotationAction::ShowPlaylistItem {
                                    playlist_id, index, ..
                                } => Some((playlist_id.as_str(), *index)),
                                _ => None,
                            };
                            self.discard_superseded_deferred_slot(
                                &retry.monitor_id,
                                retry.seq,
                                keep_slot,
                            );
                            PlannedRotation {
                                action,
                                resumed: true,
                                ..retry.clone()
                            }
                        }
                    };
                    if let Some(s) = self.monitors.get_mut(&plan.monitor_id) {
                        // Reset the in-memory position to the retry plan's index
                        // before it is emitted: the stored plan is the authority,
                        // and a diverged `playlist_index` would otherwise be what
                        // the position loop below persists / the next advance reads.
                        if let RotationAction::ShowPlaylistItem { index, .. } = &plan.action {
                            s.playlist_index = *index;
                        }
                        // The retry is this rotation's execution: restart the timer here
                        // so a short interval does not fire again immediately after it.
                        s.last_rotation = now;
                        s.wake_pending = false;
                        s.unshown_show = false;
                    }
                    out.push(plan);
                } else {
                    waiting.push((retry, now + NOT_RENDERABLE_RECHECK));
                }
            } else {
                waiting.push((retry, due));
            }
        }
        let mut next: Option<Instant> = waiting.iter().map(|(_, due)| *due).min();
        self.retries = waiting;
        // Clone mode: the draw in `execute` is per planned monitor, so only the
        // monitors with a cloned plan this tick (fresh or retry) have their
        // timers restarted here. Computed *after* the retry loop above: a
        // retry-only draw (no fresh plan this tick) is still covered.
        let cloned_draw = clone_photos
            && out.iter().any(|p| {
                p.action == RotationAction::NextPhoto && p.source == WallpaperSource::PhotoApi
            });
        if cloned_draw {
            for p in out.iter().filter(|p| {
                p.action == RotationAction::NextPhoto && p.source == WallpaperSource::PhotoApi
            }) {
                if let Some(s) = self.monitors.get_mut(&p.monitor_id) {
                    s.last_rotation = now;
                    s.wake_pending = false;
                }
            }
        }
        let playable_ids = self.playable_workshop_ids.as_ref();
        // Fresh position changes collected during the loop and queued
        // through `queue_position_change_tagged` once it ends: `playable_ids`
        // borrows `self` across the loop, so an `&mut self` queue call inside
        // it would not compile (the old in-loop `position_changes.push`
        // only borrowed the one field).
        let mut fresh_position_changes: Vec<(String, String, usize)> = Vec::new();
        for m in monitors {
            let Some(s) = self.monitors.get(&m.monitor_id) else {
                continue;
            };
            if let WallpaperSource::Playlist { playlist_id } = &m.source {
                let current = (playlist_id.clone(), s.playlist_index);
                if m.playlist.is_some() && self.positions.get(&m.monitor_id) != Some(&current) {
                    // Rollback base only from an actually-displayed previous item:
                    // an advancing (non-resumed) plan for this same index in this
                    // tick, on the same playlist, whose previous persisted item is
                    // still allowed+playable. Fallback restores, reconnect resumes
                    // and manual/source-change restarts change the persisted index
                    // without an advance — their previous persisted item was not
                    // what this tick's display came from, so rolling back to it on
                    // a later failure would desync position from display.
                    // First-ever advance (no persisted position yet): the
                    // rollback base is the displayed/seed index the advance
                    // started from — entries seed at the first allowed+
                    // playable item when no saved position applies — not
                    // "no base", which left the deferred unshown index to
                    // persist (and the in-memory index stuck) on exhaustion.
                    // The same seed fallback applies when a saved position
                    // exists but is inapplicable (playlist mismatch, out of
                    // range, mode-disallowed or unplayable) — but only for
                    // an entry seeded this tick (no displayed entry before
                    // it): that entry still seeded from the first
                    // allowed+playable item, so that seed — not the
                    // inapplicable saved slot — is the base. For an
                    // existing entry whose displayed item became
                    // inapplicable, the first playable item was never
                    // shown, so seeding it as the rollback base would
                    // desync position from display on rollback; the
                    // inapplicable saved slot stands instead and fails
                    // the displayable check below (no base).
                    let saved_position = self.positions.get(&m.monitor_id).cloned();
                    let prev = saved_position
                        .clone()
                        .filter(|saved| {
                            saved.0 == current.0
                                && m.playlist.as_ref().is_some_and(|playlist| {
                                    playlist.items.get(saved.1).is_some_and(|item| {
                                        playlist_item_allowed(playlist.mode, item)
                                            && item_playable_in(item, playable_ids)
                                    })
                                })
                        })
                        .unwrap_or_else(|| {
                            if seeded_this_tick.contains(&m.monitor_id) {
                                let seed_index = m
                                    .playlist
                                    .as_ref()
                                    .and_then(|playlist| {
                                        playlist.items.iter().position(|item| {
                                            playlist_item_allowed(playlist.mode, item)
                                                && item_playable_in(item, playable_ids)
                                        })
                                    })
                                    .unwrap_or(0);
                                (current.0.clone(), seed_index)
                            } else if let Some(saved) = saved_position {
                                saved
                            } else {
                                (String::new(), usize::MAX)
                            }
                        });
                    {
                        let advanced = out.iter().any(|p| {
                            p.monitor_id == m.monitor_id
                                && !p.resumed
                                && matches!(&p.action, RotationAction::ShowPlaylistItem { index, .. } if *index == current.1)
                        });
                        let prev_displayable = m
                            .playlist
                            .as_ref()
                            .and_then(|playlist| playlist.items.get(prev.1))
                            .is_some_and(|item| {
                                playlist_item_allowed(m.playlist.as_ref().unwrap().mode, item)
                                    && item_playable_in(item, playable_ids)
                            });
                        // A forced press that cleared a pending retry this tick must
                        // not re-base rollback on the failed advance's unshown index:
                        // keep the originally-displayed `position_prev` (if any).
                        // The same holds while a previous advance is still running
                        // detached (`detached_in_flight`): `prev` here is the
                        // persisted position the in-flight advance moved to, which
                        // has not been shown yet — overwriting the rollback base
                        // with it would restore that unshown intermediate on this
                        // advance's retry exhaustion (the in-flight plan's own
                        // late outcome is stale by then and dropped), desyncing
                        // the persisted position from the displayed item. The one
                        // exception: no base stands at all because a later advance
                        // already *showed* its item and cleared the base on
                        // success, while the detached plan is still tracked (its
                        // real outcome not yet drained). Then `prev` is that shown
                        // advance's index — it differs from the detached plan's
                        // target slot — and seeding it is the only rollback base
                        // this advance can have; suppressing it unconditionally
                        // would leave the advance base-less, so its exhaustion
                        // could not roll back and its deferred index would stick.
                        // Any tracked detached plan counts here: `prev`
                        // naming *any* in-flight advance's unshown target
                        // suppresses seeding, not only the newest one's.
                        let detached_suppress = self
                            .detached_in_flight
                            .get(&m.monitor_id)
                            .is_some_and(|entries| {
                                !entries.is_empty()
                                    && (self.position_prev.contains_key(&m.monitor_id)
                                        || entries
                                            .iter()
                                            .any(|(_, target)| *target == Some(prev.1)))
                            });
                        if prev.0 == current.0
                            && advanced
                            && prev_displayable
                            && !forced_suppress_position_prev.contains(&m.monitor_id)
                            && !detached_suppress
                        {
                            self.position_prev.insert(m.monitor_id.clone(), prev);
                        }
                    }
                    // Fresh-change queue (applied after the loop via
                    // `queue_position_change_tagged`): this pass only
                    // reaches here on a genuinely changed position
                    // (`positions != current` above), so the queued entry
                    // clears any failed-persist backoff and dedupes against
                    // an already-queued identical change instead of pushing
                    // a duplicate. Untagged (receiving an origin seq at
                    // enqueue): the persistable drain tags
                    // revision-stamped advances by owning plan over it.
                    fresh_position_changes.push((
                        m.monitor_id.clone(),
                        current.0.clone(),
                        current.1,
                    ));
                    self.positions.insert(m.monitor_id.clone(), current);
                }
            }
            if m.interval_secs == 0 || matches!(m.source, WallpaperSource::Workshop { .. }) {
                continue;
            }
            // A pending retry owns this monitor's wake: with an interval shorter
            // than RETRY_DELAY the interval due (`last_rotation + interval`) is
            // already past, which would spin full ticks every second until the
            // retry fires. Wake at the retry due instead (also the `next` seed
            // above; the explicit branch keeps a renderable recheck from
            // shortening it).
            let due = if let Some((_, retry_due)) = self
                .retries
                .iter()
                .find(|(p, _)| p.monitor_id == m.monitor_id)
            {
                *retry_due
            } else if !m.renderable || s.wake_pending {
                now + NOT_RENDERABLE_RECHECK
            } else {
                // A huge interval must never panic here (the supervisor would restart into the
                // same panic): overflow simply means "not due within any useful horizon", and
                // the idle safety tick still runs.
                s.last_rotation
                    .checked_add(Duration::from_secs(m.interval_secs))
                    .unwrap_or(now + NOT_RENDERABLE_RECHECK)
            };
            next = Some(next.map_or(due, |n| n.min(due)));
        }
        // Queue this tick's fresh position changes through the tagged
        // fresh-change path (see the collection site above): backoff state
        // for a genuinely fresh entry is cleared and identical already-queued
        // entries are deduped, in tick order.
        for entry in fresh_position_changes {
            self.queue_position_change_tagged(entry, None);
        }
        self.next_wake = next;
        // Stamp every emitted plan with the next generation for its monitor
        // (retry emissions get a fresh stamp too, superseding the failed attempt).
        // The sequence comes from a process-lifetime static, not per-scheduler
        // state: a supervisor restart builds a fresh scheduler, and resetting to
        // 0 there would make surviving detached outcomes (stamped before the
        // restart) compare as newer than the restarted scheduler's plans instead
        // of stale. Also stamp the manual-rotation generations so `execute_plan`
        // can drop a plan a manual action superseded (even a same-source one).
        // The stamp comes from the batch-take snapshot above, not the live
        // generations: a bump landing during this `plan` must supersede the
        // plans emitted here, not be folded into their stamp.
        for i in 0..out.len() {
            let seq = next_plan_seq();
            let predecessor_seq = out[i].seq;
            let monitor_id = out[i].monitor_id.clone();
            let (manual_generation, manual_global_generation) = (
                manual_generations_snapshot
                    .per_monitor
                    .get(&monitor_id)
                    .copied()
                    .unwrap_or(0),
                manual_generations_snapshot.global,
            );
            out[i].seq = seq;
            // A retry emission supersedes its failed attempt: retag the
            // deferred entries owned by the predecessor seq to this
            // emission's fresh seq, or a retry success would never release
            // them (`take_deferred_position_changes` keys on the succeeding
            // plan's seq) and the retried rotation would never persist.
            // Fresh plans carry seq 0 before stamping and retag nothing.
            // Retagging is slot-scoped for an advancing plan: a fallback
            // resume to a different slot must not adopt the failed
            // advance's unshown entry.
            if predecessor_seq != 0 && predecessor_seq != seq {
                let slot = match &out[i].action {
                    RotationAction::ShowPlaylistItem {
                        playlist_id, index, ..
                    } => Some((playlist_id.clone(), *index)),
                    _ => None,
                };
                let mut retagged: Vec<(String, String, usize)> = Vec::new();
                for (change, tag) in self.deferred_tags.iter_mut() {
                    if change.0 != monitor_id || *tag != predecessor_seq {
                        continue;
                    }
                    let matches_slot = match &slot {
                        Some((playlist_id, index)) => {
                            change.1 == *playlist_id && change.2 == *index
                        }
                        None => true,
                    };
                    if matches_slot {
                        *tag = seq;
                        retagged.push(change.clone());
                    }
                }
                // The adopted entries now belong to the fresh plan: their
                // origin seq follows the retag (see `position_entry_seqs`).
                for change in &retagged {
                    self.record_position_entry_seq(change, seq);
                }
                // Predecessor-tagged entries the slot-scoped retag above
                // did not adopt (a fallback to a different slot) carry a
                // dead seq: no success will ever release them and they
                // block `note_succeeded`'s mark release. Discard them
                // (already done at the fallback emission site; this keeps
                // the invariant for any other slot-changing re-emission).
                self.discard_superseded_deferred_slot(
                    &monitor_id,
                    predecessor_seq,
                    slot.as_ref()
                        .map(|(playlist_id, index)| (playlist_id.as_str(), *index)),
                );
            }
            out[i].manual_generation = manual_generation;
            out[i].manual_global_generation = manual_global_generation;
            // Stamp the playlist snapshot revision on every playlist-source
            // plan (fresh and revalidated retries alike — both were derived
            // from this tick's snapshot, so the tick's revision is theirs).
            // That covers `Restore` plans for playlist sources too, not only
            // `ShowPlaylistItem`: a restore re-shows the snapshot's item, so
            // an edit landing after the snapshot must drop it like any other
            // playlist plan instead of re-applying the stale slot.
            out[i].playlist_revision =
                if matches!(out[i].action, RotationAction::ShowPlaylistItem { .. })
                    || (matches!(out[i].action, RotationAction::Restore)
                        && matches!(out[i].source, WallpaperSource::Playlist { .. }))
                {
                    stamped_playlist_revision
                } else {
                    0
                };
            self.latest_seq.insert(monitor_id, seq);
        }
        // Mirror the live schedules for `controls::forced_next_can_advance`,
        // which must reproduce `rotation_action`'s raw-index semantics for a
        // monitor whose entry already exists (see `live_playlist_index`) and
        // account for pending resets (source change / playlist restart /
        // restore) that re-seed the index before a forced Next is applied
        // (see `live_schedule_state`).
        {
            // All three registries (plus the drained-note set) update under
            // one simultaneous hold, in the exact order `live_reset_snapshot`
            // reads them (schedules -> pending restarts -> position prev ->
            // drained notes; `MANUAL_NOTES` is never taken here). Updating
            // them under separate sequential locks let a snapshot acquire
            // the schedules after the first update but read the pending /
            // position registries before their updates — a torn mix the
            // snapshot presents as one instant. Holding every lock across
            // every write makes the refresh atomic to any snapshot.
            let mut live = LIVE_SCHEDULES.lock();
            let mut pending_restarts = LIVE_PENDING_PLAYLIST_RESTARTS.lock();
            let mut position_prev = LIVE_POSITION_PREV.lock();
            let mut drained_notes = LIVE_DRAINED_MANUAL_NOTES.lock();
            for (id, s) in &self.monitors {
                mirror_live_schedule_locked(&mut live, id, s);
            }
            *pending_restarts = self.pending_playlist_restarts.clone();
            *position_prev = self
                .position_prev
                .iter()
                .map(|(id, prev)| (id.clone(), prev.clone()))
                .collect();
            // This tick's drained notes have now been applied by `plan` and
            // their effects are in the registries above: clear the window
            // mirror so it cannot outlive the authoritative state.
            drained_notes.clear();
        }
        out
    }
}

/// Whether a playlist item can be shown (`playable_ids = None` = not configured, all allowed).
fn item_playable_in(
    item: &PlaylistItem,
    playable_ids: Option<&std::collections::HashSet<String>>,
) -> bool {
    match item {
        PlaylistItem::PhotoApiDraw => true,
        PlaylistItem::Workshop { wallpaper_id } => {
            playable_ids.is_none_or(|set| set.contains(wallpaper_id.as_str()))
        }
    }
}

/// Revalidates a stored retry plan against the playlist snapshot of the tick that is
/// about to execute it. The playlist may have been edited (mode changed, item removed or
/// replaced, wallpaper deleted/untrusted) during the retry delay; executing the stored
/// item blindly would show a disallowed/unplayable wallpaper or the wrong slot.
/// Non-playlist actions only rely on the source check the caller already did.
fn revalidated_retry(
    retry: &PlannedRotation,
    m: &MonitorTick,
    playable_ids: Option<&std::collections::HashSet<String>>,
) -> Option<PlannedRotation> {
    match &retry.action {
        RotationAction::ShowPlaylistItem {
            playlist_id,
            index,
            item,
        } => {
            let playlist = m.playlist.as_ref()?;
            if playlist.playlist_id != *playlist_id {
                return None;
            }
            let current = playlist.items.get(*index)?;
            if current != item
                || !playlist_item_allowed(playlist.mode, current)
                || !item_playable_in(current, playable_ids)
            {
                return None;
            }
            Some(retry.clone())
        }
        _ => Some(retry.clone()),
    }
}

/// Reconnects resume the current playlist item without consuming another draw/position.
fn restored_playlist_action(
    s: &mut MonitorSchedule,
    m: &MonitorTick,
    playable_ids: Option<&std::collections::HashSet<String>>,
) -> Option<RotationAction> {
    let WallpaperSource::Playlist { playlist_id } = &m.source else {
        return None;
    };
    let playlist = m.playlist.as_ref()?;
    let index = if playlist.items.get(s.playlist_index).is_some_and(|item| {
        playlist_item_allowed(playlist.mode, item) && item_playable_in(item, playable_ids)
    }) {
        s.playlist_index
    } else {
        playlist.items.iter().position(|item| {
            playlist_item_allowed(playlist.mode, item) && item_playable_in(item, playable_ids)
        })?
    };
    // Persist the fallback in memory too: the position loop at the end of `plan` only
    // writes `s.playlist_index`, so leaving the stale index here would re-save the
    // (possibly deleted/disallowed) item as the display's position.
    s.playlist_index = index;
    Some(RotationAction::ShowPlaylistItem {
        playlist_id: playlist_id.clone(),
        index,
        item: playlist.items[index].clone(),
    })
}

/// Next action for a rotating monitor; advances its playlist position.
fn rotation_action(
    s: &mut MonitorSchedule,
    m: &MonitorTick,
    launch: bool,
    playable_ids: Option<&std::collections::HashSet<String>>,
) -> Option<RotationAction> {
    match &m.source {
        WallpaperSource::PhotoApi => Some(RotationAction::NextPhoto),
        WallpaperSource::Workshop { .. } | WallpaperSource::None => None,
        WallpaperSource::Playlist { playlist_id } => {
            let playlist = m.playlist.as_ref()?;
            // Next mode-allowed *and playable* item, wrapping; falls back to current.
            let len = playlist.items.len();
            if len == 0 {
                return None;
            }
            let current = s.playlist_index % len;
            let index = (1..=len)
                .map(|step| (current + step) % len)
                .find(|&idx| {
                    let item = &playlist.items[idx];
                    playlist_item_allowed(playlist.mode, item)
                        && item_playable_in(item, playable_ids)
                })
                .unwrap_or(current);
            let item = playlist.items.get(index)?;
            if !playlist_item_allowed(playlist.mode, item) || !item_playable_in(item, playable_ids)
            {
                return None;
            }
            let unchanged = index == s.playlist_index;
            s.playlist_index = index;
            // A single Workshop item has nothing new to show (launch still shows it).
            if unchanged && !launch && matches!(item, PlaylistItem::Workshop { .. }) {
                return None;
            }
            Some(RotationAction::ShowPlaylistItem {
                playlist_id: playlist_id.clone(),
                index,
                item: item.clone(),
            })
        }
    }
}

/// Process-lifetime plan generation counter (see the stamping loop in
/// [`RotationScheduler::plan`]). `0` stays the unstamped sentinel.
static NEXT_PLAN_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_plan_seq() -> u64 {
    loop {
        let seq = NEXT_PLAN_SEQ
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        if seq != 0 {
            return seq;
        }
    }
}

/// Mirror of every live schedule entry, updated at the end of each `plan`
/// (and on failure rollback / disconnect marking). `controls::forced_next_can_advance`
/// consults it: a monitor whose entry already exists keeps its raw index in
/// `rotation_action` (wrapping and unchanged-vs-raw), while a fresh entry is
/// seeded from the persisted position — the persisted index alone cannot tell
/// those apart when it is invalid. The source/flags ride along so controls
/// can also see a pending reset (source change, playlist restart, restore)
/// that re-seeds the index before a forced Next reaches `rotation_action`.
/// Cleared when a scheduler (re)starts, before its first `plan` creates
/// entries. Entries are never removed within an instance, mirroring
/// `RotationScheduler::monitors`.
#[derive(Debug, Clone)]
struct LiveScheduleMirror {
    playlist_index: usize,
    source: WallpaperSource,
    restart_playlist_pending: bool,
    restore_pending: bool,
}

static LIVE_SCHEDULES: Mutex<std::collections::BTreeMap<String, LiveScheduleMirror>> =
    parking_lot::const_mutex(std::collections::BTreeMap::new());

/// Entry-less monitors with a deferred playlist restart
/// (`RotationScheduler::pending_playlist_restarts`, mirrored at the end of
/// each `plan`).
static LIVE_PENDING_PLAYLIST_RESTARTS: Mutex<std::collections::BTreeSet<String>> =
    parking_lot::const_mutex(std::collections::BTreeSet::new());

/// Mirrored `position_prev` rollback bases (displayed index before the
/// latest unconfirmed advance), for `controls`' forced-Next simulation: a
/// queued non-restart manual note reverts the entry to this index when the
/// next tick drains it, so the simulation must start from it rather than
/// the mirror's advanced (unshown) index. Re-mirrored wholesale at the end
/// of every `plan` and cleared by the outcome-time consumers that drop the
/// scheduler's own `position_prev` outside `plan` (recorded success,
/// superseded discard, retry-exhaustion rollback).
static LIVE_POSITION_PREV: Mutex<std::collections::BTreeMap<String, (String, usize)>> =
    parking_lot::const_mutex(std::collections::BTreeMap::new());

/// Manual notes drained from `MANUAL_NOTES` during the current tick (as
/// `(monitor_id, restart_playlist)`), mirrored by
/// [`mirror_drained_manual_notes_locked`] so `live_reset_snapshot` keeps seeing a
/// drained note's index effect (`manual_revert_index`) between the drain and
/// the end-of-`plan` mirror refresh, which clears the set authoritatively
/// under the same lock order the snapshot reads (see the plan-end mirror).
/// Without it, a drained non-restart note vanishes from `MANUAL_NOTES` with
/// no mirror left behind and controls' forced-Next simulation loses the
/// pending revert. `None` (global) notes are not recorded: they match
/// PhotoApi monitors only in `plan` and carry no playlist revert here.
/// Lock order (with the other live mirrors): `LIVE_SCHEDULES` ->
/// `LIVE_PENDING_PLAYLIST_RESTARTS` -> `MANUAL_NOTES` -> `LIVE_POSITION_PREV`
/// -> this set (writers hold only a subsequence, in this order).
static LIVE_DRAINED_MANUAL_NOTES: Mutex<std::collections::BTreeSet<(String, bool)>> =
    parking_lot::const_mutex(std::collections::BTreeSet::new());

fn mirror_live_schedule_locked(
    live: &mut std::collections::BTreeMap<String, LiveScheduleMirror>,
    monitor_id: &str,
    s: &MonitorSchedule,
) {
    live.insert(
        monitor_id.to_string(),
        LiveScheduleMirror {
            playlist_index: s.playlist_index,
            source: s.source.clone(),
            restart_playlist_pending: s.restart_playlist_pending,
            restore_pending: s.restore_pending,
        },
    );
}

fn mirror_live_schedule(monitor_id: &str, s: &MonitorSchedule) {
    mirror_live_schedule_locked(&mut LIVE_SCHEDULES.lock(), monitor_id, s);
}

/// Updates the queued-restart mirrors for the notes a tick drains — at
/// drain time inside the take (see
/// `take_manual_notes_with_snapshot_and_routed_groups`), not only at the
/// end of `plan`. Draining removes a note from `MANUAL_NOTES`, so between
/// the drain and the end-of-plan mirror refresh `controls` would see
/// neither the queued note (`queued_playlist_restart_pending` reads
/// `MANUAL_NOTES`) nor the deferred restart in the live mirror, and its
/// forced-Next simulation would miss the pending first-item reset. A
/// drained *non-restart* note is mirrored the same way
/// (`LIVE_DRAINED_MANUAL_NOTES`): between the drain and the plan-end
/// mirror its revert effect (`manual_revert_index`) would otherwise
/// vanish entirely. A `None` (global Photo API) note is not mirrored (it
/// never carries a playlist restart or revert); `plan` re-mirrors
/// authoritatively afterwards (consuming the entry for monitors it applies
/// the note to this tick, and clearing the drained set).
/// Mirrors drained notes into the live registries against guards the
/// caller already holds (in `live_reset_snapshot` order: schedules ->
/// pending restarts -> drained notes; the production drain also holds
/// `MANUAL_NOTES` between pending restarts and drained notes, see
/// `take_manual_notes_with_snapshot_and_routed_groups`). Recording every
/// drained note covers the snapshot window (see
/// `LIVE_DRAINED_MANUAL_NOTES`): restart notes additionally set the
/// restart flags, but a non-restart note's only snapshot-visible effect —
/// the `manual_revert_index` revert — would otherwise vanish with the
/// note until the end-of-`plan` mirror.
fn mirror_drained_manual_notes_locked(
    notes: &[ManualNote],
    live: &mut std::collections::BTreeMap<String, LiveScheduleMirror>,
    pending_restarts: &mut std::collections::BTreeSet<String>,
    drained_notes: &mut std::collections::BTreeSet<(String, bool)>,
) {
    for note in notes {
        let Some(monitor_id) = &note.monitor_id else {
            continue;
        };
        drained_notes.insert((monitor_id.clone(), note.restart_playlist));
        if !note.restart_playlist {
            continue;
        }
        pending_restarts.insert(monitor_id.clone());
        if let Some(mirror) = live.get_mut(monitor_id) {
            mirror.restart_playlist_pending = true;
        }
    }
}

/// Single-note form of [`mirror_drained_manual_notes_locked`] for callers
/// outside the drain's combined hold (tests replaying `run_tick`'s
/// per-note mirror). The production drain mirrors inside the take, under
/// the same hold as the `MANUAL_NOTES` drain itself.
#[cfg(test)]
fn mirror_drained_manual_note(note: &ManualNote) {
    if note.monitor_id.is_none() {
        return;
    }
    // One simultaneous hold in the snapshot's lock order (schedules ->
    // pending restarts -> drained notes): a snapshot either sees the whole
    // drained-note mirror or none of it, never a mix.
    let mut live = LIVE_SCHEDULES.lock();
    let mut pending_restarts = LIVE_PENDING_PLAYLIST_RESTARTS.lock();
    let mut drained_notes = LIVE_DRAINED_MANUAL_NOTES.lock();
    mirror_drained_manual_notes_locked(
        std::slice::from_ref(note),
        &mut live,
        &mut pending_restarts,
        &mut drained_notes,
    );
}

/// The live schedule entry's raw playlist index for `monitor_id`, if one exists.
pub fn live_playlist_index(monitor_id: &str) -> Option<usize> {
    LIVE_SCHEDULES
        .lock()
        .get(monitor_id)
        .map(|mirror| mirror.playlist_index)
}

/// Pending-reset state of a live schedule entry, for
/// `controls::forced_next_can_advance`: `source_changed` compares the
/// entry's source (as of the last `plan`) against the source persisted
/// right now, and the two flags are the entry's deferred restart/restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveScheduleState {
    pub playlist_index: usize,
    pub source_changed: bool,
    pub restart_playlist_pending: bool,
    pub restore_pending: bool,
}

/// Snapshot of `monitor_id`'s live schedule entry, if one exists.
pub fn live_schedule_state(
    monitor_id: &str,
    current_source: &WallpaperSource,
) -> Option<LiveScheduleState> {
    LIVE_SCHEDULES
        .lock()
        .get(monitor_id)
        .map(|mirror| LiveScheduleState {
            playlist_index: mirror.playlist_index,
            source_changed: mirror.source != *current_source,
            restart_playlist_pending: mirror.restart_playlist_pending,
            restore_pending: mirror.restore_pending,
        })
}

/// One atomic read of everything `controls::forced_next_can_advance` needs
/// to decide a pending reset: the live mirror entry plus both deferred
/// playlist-restart flags (the entry-less deferred-restart set mirrored at
/// the end of `plan`, and a restart note still queued in [`MANUAL_NOTES`]).
/// The three statics are locked together and held for the whole read, so a
/// tick draining a note into the mirrors cannot hand controls a torn mix
/// (e.g. the queued note gone but neither mirror flag set yet). Lock order
/// `LIVE_SCHEDULES` -> `LIVE_PENDING_PLAYLIST_RESTARTS` -> `MANUAL_NOTES`
/// follows the end-of-plan mirror refresh; no path locks `MANUAL_NOTES`
/// and then a live-mirror lock while holding it.
pub(crate) struct LiveResetSnapshot {
    pub live: Option<LiveScheduleState>,
    /// A restart recorded before the monitor's first schedule entry was
    /// seeded (`pending_playlist_restarts`, mirrored by `plan`).
    pub entryless_playlist_restart_pending: bool,
    /// A restart note still queued in `MANUAL_NOTES`, not yet drained.
    pub queued_playlist_restart_pending: bool,
    /// A restart note for this monitor drained earlier this tick and still
    /// in the drained window (`LIVE_DRAINED_MANUAL_NOTES`): its first-item
    /// reset is pending even where neither mirror flag carries it (no live
    /// mirror was updated and the entry-less set was overwritten), the same
    /// lifecycle stage the queued flag covers before the drain.
    pub drained_playlist_restart_pending: bool,
    /// Index a queued manual note will revert this entry to when drained
    /// (`position_prev`, the displayed rollback base): a non-restart note
    /// for this monitor, or any note for a routed sibling sharing its
    /// entry (a sibling restart resets only the noted monitor, so for this
    /// monitor the note's only index effect is the revert — mirroring
    /// `plan`'s manual handling). `None` when no such note is queued or no
    /// rollback base exists for the current playlist.
    pub manual_revert_index: Option<usize>,
}

/// `monitor_id`'s routed (span) group from ONE atomic host snapshot
/// ([`crate::host::WallpaperHost::routed_group_entries`]): sampling each
/// candidate with separate `routed_entry_for_group` calls let a span
/// publish land mid-batch and mix pre-/post-publish routing into a hybrid
/// group that could coincidentally equal the previous group, returning a
/// stale `manual_revert_index` decision from it. Candidates are every
/// host-entry id plus `extra_ids` (and `monitor_id` itself).
fn routed_group_for(
    host: &crate::host::WallpaperHost,
    monitor_id: &str,
    extra_ids: &[String],
) -> Vec<String> {
    routed_group_with_entry_for(host, monitor_id, extra_ids).1
}

/// [`routed_group_for`] plus the installed routed entry for `monitor_id`,
/// both from ONE atomic host snapshot
/// ([`crate::host::WallpaperHost::routed_entry_and_group_entries`]):
/// sampling the entry and the group as two reads let a span publish land
/// between them, pairing the pre-move entry with the post-move group
/// (whose late joiner then compared gen-0 and never superseded).
fn routed_group_with_entry_for(
    host: &crate::host::WallpaperHost,
    monitor_id: &str,
    extra_ids: &[String],
) -> (String, Vec<String>) {
    let (installed, routed_of) = host.routed_entry_and_group_entries(monitor_id, extra_ids);
    let routed_now = routed_of
        .get(monitor_id)
        .cloned()
        .unwrap_or_else(|| monitor_id.to_string());
    let mut group = vec![monitor_id.to_string(), routed_now.clone()];
    let mut candidates: Vec<String> = routed_of.keys().cloned().collect();
    candidates.sort();
    for id in candidates {
        if routed_of.get(&id) == Some(&routed_now) && !group.contains(&id) {
            group.push(id);
        }
    }
    (installed, group)
}

/// Snapshot of `monitor_id`'s pending-reset state (see [`LiveResetSnapshot`]).
pub(crate) fn live_reset_snapshot(
    host: &crate::host::WallpaperHost,
    monitor_id: &str,
    current_source: &WallpaperSource,
) -> LiveResetSnapshot {
    // The routed group must be computed from the *final* simultaneous
    // hold's queued + drained note ids: computing it from an earlier
    // candidate read missed a pruned sibling whose note arrived and
    // drained between that read and the final hold (the drained-revert
    // decision keys on the final sets, but the group did not, so
    // `manual_revert_index` came back `None` and `controls` simulated an
    // unshown index). The group is first computed between holds and the
    // hold is re-taken: the decision below only runs when the re-read
    // queued + drained ids are exactly the ones the group was computed
    // from. A note arriving/draining between the reads changes the id
    // set and the loop recomputes the group from the new final read.
    // The id set alone is not enough, though: host routing can move
    // between the between-holds computation and the final hold with the
    // note ids unchanged (a span publish re-routes the monitor or a
    // sibling while no note arrives), so the routed target/group is
    // additionally revalidated under the final hold before deciding —
    // a mismatch swaps in the fresh group and loops to revalidate it.
    // That nests host reads inside the scheduler statics (the same
    // scheduler -> host order `take_manual_notes_with_snapshot_and_routed_groups`
    // uses for `MANUAL_GENERATIONS`); no host path takes a scheduler
    // static, so the order cannot invert.
    let mut routed_group: Vec<String> = Vec::new();
    let mut grouped_ids: Option<Vec<String>> = None;
    loop {
        let live = LIVE_SCHEDULES.lock();
        let entryless = LIVE_PENDING_PLAYLIST_RESTARTS.lock();
        let queued = MANUAL_NOTES.lock();
        let position_prev = LIVE_POSITION_PREV.lock();
        let drained_notes = LIVE_DRAINED_MANUAL_NOTES.lock();
        let live_state = live.get(monitor_id).map(|mirror| LiveScheduleState {
            playlist_index: mirror.playlist_index,
            source_changed: mirror.source != *current_source,
            restart_playlist_pending: mirror.restart_playlist_pending,
            restore_pending: mirror.restore_pending,
        });
        let entryless_playlist_restart_pending = entryless.contains(monitor_id);
        let queued_playlist_restart_pending = queued
            .iter()
            .any(|note| note.restart_playlist && note.monitor_id.as_deref() == Some(monitor_id));
        let drained_playlist_restart_pending = drained_notes
            .iter()
            .any(|(id, restart)| *restart && id == monitor_id);
        // Final-read note ids (queued + drained-this-tick), sorted for a
        // stable comparison against the ids the group was computed from.
        let mut ids: Vec<String> = queued
            .iter()
            .filter_map(|note| note.monitor_id.clone())
            .collect();
        for (id, _) in drained_notes.iter() {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids.sort();
        ids.dedup();
        if grouped_ids.as_deref() == Some(ids.as_slice()) {
            // Revalidate the routed group under this final hold: host
            // routing may have moved since the between-holds computation
            // even though the note ids are unchanged.
            // Atomic routed snapshot (one host hold for the whole batch):
            // per-candidate sampling could mix routing from before/after a
            // span publish into a hybrid group equal to the previous one.
            let fresh_group = routed_group_for(host, monitor_id, &ids);
            let mut sorted_fresh = fresh_group.clone();
            sorted_fresh.sort();
            sorted_fresh.dedup();
            let mut sorted_group = routed_group.clone();
            sorted_group.sort();
            sorted_group.dedup();
            if sorted_fresh == sorted_group {
                let revert_note_queued = queued.iter().any(|note| match &note.monitor_id {
                    // Own non-restart note: reverts (an own restart note resets to the
                    // first item instead, handled by the caller via the restart flags).
                    Some(id) if id == monitor_id => !note.restart_playlist,
                    // Routed sibling note: reverts this monitor too (its restart
                    // applies only to the noted monitor).
                    Some(id) => routed_group.iter().any(|member| member == id),
                    // Global notes match Photo API monitors only in `plan`.
                    None => false,
                }) || drained_notes.iter().any(|(id, restart)| {
                    // A note drained earlier this tick (already out of `MANUAL_NOTES`)
                    // counts exactly like its queued form above until the plan-end
                    // mirror clears the drained window.
                    if id == monitor_id {
                        !restart
                    } else {
                        routed_group.iter().any(|member| member == id)
                    }
                });
                let manual_revert_index = revert_note_queued.then(|| {
                    position_prev
                        .get(monitor_id)
                        .and_then(|(playlist_id, index)| match current_source {
                            WallpaperSource::Playlist {
                                playlist_id: current,
                            } if current == playlist_id => Some(*index),
                            _ => None,
                        })
                });
                let manual_revert_index = manual_revert_index.flatten();
                return LiveResetSnapshot {
                    live: live_state,
                    entryless_playlist_restart_pending,
                    queued_playlist_restart_pending,
                    drained_playlist_restart_pending,
                    manual_revert_index,
                };
            }
            // Routed target/group moved under the final hold: keep the
            // fresh group and loop to revalidate it under a new hold.
            routed_group = fresh_group;
        }
        // Drop every scheduler static before the host reads below, then
        // (only when the note-id set changed) compute the group from this
        // final read's ids plus the host entries, and loop to re-take the
        // hold and confirm the id set is unchanged. A routed-group-only
        // mismatch above already swapped in the fresh group, so the next
        // iteration goes straight to its under-hold revalidation.
        drop(drained_notes);
        drop(position_prev);
        drop(queued);
        drop(entryless);
        drop(live);
        if grouped_ids.as_deref() != Some(ids.as_slice()) {
            routed_group = routed_group_for(host, monitor_id, &ids);
            grouped_ids = Some(ids);
        }
    }
}

/// Whether a playlist restart is deferred for `monitor_id` before its first
/// schedule entry exists (consumed at seed time by `RotationScheduler::plan`).
pub fn live_playlist_restart_pending(monitor_id: &str) -> bool {
    LIVE_PENDING_PLAYLIST_RESTARTS.lock().contains(monitor_id)
}

/// Union of every playlist restart deferred in the previous scheduler
/// instance: the entry-less set plus the entry-ful per-entry deferred
/// restarts mirrored in `LIVE_SCHEDULES`. A supervisor restart builds a
/// fresh scheduler with no entries, so both kinds seed through its
/// entry-less set (consumed at first seed in `plan`) — copying only the
/// entry-less set lost restarts deferred on monitors that already had a
/// schedule entry. The union is also written *back* into
/// `LIVE_PENDING_PLAYLIST_RESTARTS` before the mirrors are cleared:
/// otherwise entry-ful restarts exist only in the fresh scheduler's
/// in-memory seed between the clear and its first `plan` — controls
/// reading the statics are blind to them, and a second panic before that
/// first plan loses them permanently (the mirrors being their only other
/// record are already gone). Lock order `LIVE_SCHEDULES` ->
/// `LIVE_PENDING_PLAYLIST_RESTARTS`, matching [`live_reset_snapshot`];
/// callers read this *before* [`clear_live_playlist_indices`].
fn supervisor_pending_playlist_restarts() -> std::collections::BTreeSet<String> {
    let live = LIVE_SCHEDULES.lock();
    let mut pending = LIVE_PENDING_PLAYLIST_RESTARTS.lock();
    for (monitor_id, mirror) in live.iter() {
        if mirror.restart_playlist_pending {
            pending.insert(monitor_id.clone());
        }
    }
    pending.clone()
}

fn clear_live_playlist_indices() {
    // One hold in the snapshot's lock order, so a concurrent snapshot never
    // sees one registry cleared and the next still populated.
    let mut _live = LIVE_SCHEDULES.lock();
    let mut _position_prev = LIVE_POSITION_PREV.lock();
    let mut drained_notes = LIVE_DRAINED_MANUAL_NOTES.lock();
    _live.clear();
    _position_prev.clear();
    drained_notes.clear();
    // `LIVE_PENDING_PLAYLIST_RESTARTS` is deliberately preserved across a
    // supervisor restart: the new scheduler seeds its deferred restarts
    // from it (see `run_loop`), and clearing it would lose restarts the
    // previous instance already drained from `MANUAL_NOTES` (no queued
    // note remains to re-derive them from). The first `plan` re-mirrors
    // the set authoritatively.
}

/// Per-monitor manual-rotation generations, bumped by [`note_manual_rotation`]
/// (after the manual action completes). Plans stamp the current pair at emission;
/// `execute_plan` drops a plan whose pair changed meanwhile — including a manual
/// re-apply of the *same* persisted source, which the source recheck cannot see.
/// The global half is checked only for PhotoApi-source plans (see
/// [`manual_generation_current`]).
/// Both halves under one lock so a plan's stamped pair is sampled atomically:
/// a manual bump of either kind happens under the same lock, so the pair a
/// plan stamps always coexisted at some instant (a bump landing after the
/// sample then mismatches both halves at check time instead of being folded
/// into the stamp).
struct ManualGenerations {
    per_monitor: std::collections::BTreeMap<String, u64>,
    global: u64,
}

static MANUAL_GENERATIONS: Mutex<ManualGenerations> = parking_lot::const_mutex(ManualGenerations {
    per_monitor: std::collections::BTreeMap::new(),
    global: 0,
});

/// Advances a manual generation monotonically (wrap-safe, skipping the `0`
/// "no entry" sentinel a stamped plan compares against). Generations are
/// only ever compared for equality against values stamped at emission, so
/// they must never go backwards or revisit a stamped value — reuse would
/// resurrect a stale plan as current (see the eviction path in
/// [`note_manual_rotation`]).
fn bump_manual_generation(generation: &mut u64) {
    *generation = generation.wrapping_add(1);
    if *generation == 0 {
        *generation = 1;
    }
}

/// Point-in-time copy of [`MANUAL_GENERATIONS`], stamped onto a tick's plans.
/// Taken atomically with the tick's manual-note drain (see
/// [`take_manual_notes_with_snapshot`]): every bump included in the snapshot has
/// its note in the drained batch, and every note in the batch has its bump in
/// the snapshot (the one exception is a cap-eviction advance, whose note was
/// dropped — generations only ever advance, so it supersedes stale plans
/// without being reusable). A bump landing after the snapshot is in neither, so the plans
/// stamped from it keep the pre-manual generation and `execute_plan` (and the
/// cloned draw) drop them as superseded instead of overwriting the manual
/// action whose note drained a tick later.
#[derive(Debug, Clone)]
struct ManualGenerationsSnapshot {
    per_monitor: std::collections::BTreeMap<String, u64>,
    global: u64,
}

fn manual_generations_snapshot(generations: &ManualGenerations) -> ManualGenerationsSnapshot {
    ManualGenerationsSnapshot {
        per_monitor: generations.per_monitor.clone(),
        global: generations.global,
    }
}

fn current_manual_generations_snapshot() -> ManualGenerationsSnapshot {
    manual_generations_snapshot(&MANUAL_GENERATIONS.lock())
}

#[cfg(test)]
fn manual_generations_for(monitor_id: &str) -> (u64, u64) {
    let generations = MANUAL_GENERATIONS.lock();
    (
        generations
            .per_monitor
            .get(monitor_id)
            .copied()
            .unwrap_or(0),
        generations.global,
    )
}

#[cfg(test)]
fn manual_generation_current(plan: &PlannedRotation) -> bool {
    manual_generation_current_routed(plan, None)
}

/// [`manual_generation_current`] with the plan monitor's *current* routed
/// (span) entry id, when the caller has a host at hand (`execute_plan`, the
/// cloned draw): a plan whose routed entry has moved since emission (the
/// span source was replaced/pinned by a manual apply) is superseded even if
/// no stamped generation happens to differ. The stamped routed-group
/// generations are always checked (see [`PlannedRotation::manual_routed_generations`]).
/// This form knows only the current routed *entry*, not the current group
/// membership; production rechecks use
/// [`manual_generation_current_for_host`], which also compares every
/// current group member (a sibling that joined the group after the stamp
/// has no stamped generation to compare against here).
fn manual_generation_current_routed(plan: &PlannedRotation, current_routed: Option<&str>) -> bool {
    manual_generation_current_routed_group(plan, current_routed, &[])
}

/// [`manual_generation_current_routed`] additionally rechecked against the
/// plan monitor's *current* routed group: every current member's live
/// generation must still equal its stamped generation. A member absent
/// from the stamped set joined the group after the snapshot (it has no
/// stamped generation — treated as `0`, except the plan monitor itself,
/// whose stamp is `manual_generation`): a manual bump on such a late
/// joiner (its generation is now nonzero) supersedes the plan, where
/// comparing only the stamped set missed it entirely.
fn manual_generation_current_routed_group(
    plan: &PlannedRotation,
    current_routed: Option<&str>,
    current_group: &[String],
) -> bool {
    let generations = MANUAL_GENERATIONS.lock();
    if generations
        .per_monitor
        .get(&plan.monitor_id)
        .copied()
        .unwrap_or(0)
        != plan.manual_generation
    {
        return false;
    }
    // The global generation is bumped only by `photo_rotate_next(None)`, which
    // targets PhotoApi-source monitors: it supersedes PhotoApi plans, and
    // every multi-monitor routed-group plan (a plan stamped with its
    // shared routed entry's group reaches monitors whose own source is a
    // playlist or a single Workshop item while drawing the PhotoApi span
    // source's entry, so the global manual photo action supersedes those
    // too). A singleton stamp is not a routed group — production stamps
    // only groups of at least two (`take_manual_notes_with_snapshot_and_routed_groups`)
    // — so a non-routed playlist or single-Workshop plan is never
    // superseded by it merely for carrying its own id.
    let routed_group_plan = plan.manual_routed_generations.len() >= 2;
    if (plan.source == WallpaperSource::PhotoApi || routed_group_plan)
        && generations.global != plan.manual_global_generation
    {
        return false;
    }
    // An empty stamp is a singleton at emission (production stamps
    // singleton groups empty): its implicit stamped entry is the plan
    // monitor itself, so the routed-entry check applies unchanged, and
    // the current-group recheck below must run anyway — the monitor may
    // have joined a routed group since emission, with a sibling bumped
    // meanwhile. Skipping both on the empty stamp let such a plan
    // execute over the sibling's manual action.
    if let Some(routed) = current_routed {
        let entry_current = if plan.manual_routed_generations.is_empty() {
            routed == plan.monitor_id
        } else {
            plan.manual_routed_generations
                .iter()
                .any(|(id, _)| id == routed)
        };
        if !entry_current {
            return false;
        }
    }
    for (id, generation) in &plan.manual_routed_generations {
        if generations.per_monitor.get(id).copied().unwrap_or(0) != *generation {
            return false;
        }
    }
    // Current-group recheck (see the doc comment): a member that
    // joined after the snapshot is absent from the stamped set, so
    // compare its live generation against the `0` a never-bumped
    // member would have — any manual bump on it (nonzero now)
    // supersedes this plan through the shared routed entry. Runs for
    // empty stamps too (see above): every current member absent from
    // the (empty) stamp compares against `0` / the plan monitor's own
    // stamp.
    for id in current_group {
        let stamped_generation = plan
            .manual_routed_generations
            .iter()
            .find(|(stamped_id, _)| stamped_id == id)
            .map(|(_, generation)| *generation)
            .unwrap_or(if id == &plan.monitor_id {
                plan.manual_generation
            } else {
                0
            });
        if generations.per_monitor.get(id).copied().unwrap_or(0) != stamped_generation {
            return false;
        }
    }
    true
}

/// [`manual_generation_current_routed_group`] against the plan monitor's
/// group as it stands *now* in `host` (one atomic routed snapshot over the
/// host entries plus the stamped ids, via [`routed_group_for`]): the
/// production execute-time rechecks (`execute_plan`, the cloned draw, the
/// outcome confirmations in `run_tick`) use this so a sibling joining the
/// routed group after the stamp — and bumping its manual generation — is
/// seen as superseding, not missed because it was never stamped.
fn manual_generation_current_for_host(
    plan: &PlannedRotation,
    host: &crate::host::WallpaperHost,
) -> bool {
    let stamped_ids: Vec<String> = plan
        .manual_routed_generations
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    // Entry + group from ONE atomic host snapshot: two reads let a span
    // move land between them (pre-move entry with the post-move group,
    // whose late joiner compared gen-0 and missed the supersede).
    let (current_routed, current_group) =
        routed_group_with_entry_for(host, &plan.monitor_id, &stamped_ids);
    manual_generation_current_routed_group(plan, Some(&current_routed), &current_group)
}

/// `(path, size, mtime)` fingerprint-input identity of an Application executable.
type ApplicationExeIdentity = (std::path::PathBuf, u64, std::time::SystemTime);

#[derive(Debug, Clone)]
struct ApplicationPlayableEntry {
    playable: bool,
    identity: ApplicationExeIdentity,
    checked_at: Instant,
}

/// Last playability verdict per Application wallpaper, keyed by executable identity
/// and bounded by [`APPLICATION_PLAYABLE_TTL`]. Process-lifetime like
/// `PLAYLIST_CACHE`, so a supervisor restart does not immediately re-hash either.
static APPLICATION_PLAYABLE_CACHE: Mutex<
    std::collections::BTreeMap<String, ApplicationPlayableEntry>,
> = parking_lot::const_mutex(std::collections::BTreeMap::new());

fn application_playable_cache_hit(
    entry: &ApplicationPlayableEntry,
    identity: &ApplicationExeIdentity,
    now: Instant,
) -> Option<bool> {
    (entry.identity == *identity
        && now.saturating_duration_since(entry.checked_at) <= APPLICATION_PLAYABLE_TTL)
        .then_some(entry.playable)
}

/// Cached playability verdict for an Application workshop item, when the
/// scheduler's 60 s cache ([`APPLICATION_PLAYABLE_CACHE`]) has a fresh entry
/// for the executable's current identity. `None` = no usable verdict (not an
/// Application wallpaper, no resolvable executable identity, cache miss or
/// expired): callers fall back to the fresh (hashing) check, exactly like a
/// scheduler tick does on a miss. Lets `controls` reuse the verdict a tick
/// already computed instead of re-hashing the executable for its Next
/// simulation.
pub(crate) fn cached_workshop_playable(state: &AppState, wallpaper_id: &str) -> Option<bool> {
    let identity = application_identity_for(state, wallpaper_id)?;
    let cache = APPLICATION_PLAYABLE_CACHE.lock();
    cache
        .get(wallpaper_id)
        .and_then(|entry| application_playable_cache_hit(entry, &identity, Instant::now()))
}

/// Executable identity for an Application workshop item (`None` for every
/// other wallpaper type or an unresolvable executable — i.e. "do not cache").
fn application_identity_for(
    state: &AppState,
    wallpaper_id: &str,
) -> Option<ApplicationExeIdentity> {
    let (wallpaper_type, install_dir) = {
        let conn = state.db.lock();
        crate::db::get_wallpaper(&conn, wallpaper_id)
            .ok()
            .flatten()
            .map(|r| (r.wallpaper_type, r.install_dir))?
    };
    if wallpaper_type != "application" {
        return None;
    }
    application_exe_identity(&install_dir)
}

/// Maximum entries kept in [`APPLICATION_PLAYABLE_CACHE`] before eviction.
const APPLICATION_PLAYABLE_CACHE_MAX: usize = 512;

/// Evicts the oldest half of the cache (by check stamp) once it reaches
/// [`APPLICATION_PLAYABLE_CACHE_MAX`]: a full clear would throw away every
/// fresh verdict and send the next tick back to re-hashing hundreds of
/// executables at once, while the half being kept is still within its TTL.
fn evict_oldest_half_application_playable(
    cache: &mut std::collections::BTreeMap<String, ApplicationPlayableEntry>,
) {
    if cache.len() < APPLICATION_PLAYABLE_CACHE_MAX {
        return;
    }
    let evict = cache.len() / 2;
    let mut oldest_first: Vec<(Instant, String)> = cache
        .iter()
        .map(|(id, entry)| (entry.checked_at, id.clone()))
        .collect();
    oldest_first.sort();
    for (_, id) in oldest_first.into_iter().take(evict) {
        cache.remove(&id);
    }
}

/// Stores a fresh (hashing) verdict in [`APPLICATION_PLAYABLE_CACHE`], bounded
/// like the tick's own inserts, stamped at insert time.
fn store_application_playable_verdict(
    wallpaper_id: &str,
    identity: ApplicationExeIdentity,
    playable: bool,
) {
    let mut cache = APPLICATION_PLAYABLE_CACHE.lock();
    evict_oldest_half_application_playable(&mut cache);
    cache.insert(
        wallpaper_id.to_string(),
        ApplicationPlayableEntry {
            playable,
            identity,
            checked_at: Instant::now(),
        },
    );
}

/// Playability verdict for a workshop item for callers outside the tick
/// (`controls` Next simulation): a fresh cache entry is reused; on a miss the
/// (hashing) check runs once and its verdict is stored back into
/// [`APPLICATION_PLAYABLE_CACHE`] — under the identity resolved *before* the
/// check, so an executable replaced mid-check cannot inherit the verdict — so
/// the following simulation step and the next tick do not re-hash the same
/// executable within the TTL.
pub(crate) async fn workshop_playable_verdict(state: &AppState, wallpaper_id: &str) -> bool {
    if let Some(verdict) = cached_workshop_playable(state, wallpaper_id) {
        return verdict;
    }
    let identity = application_identity_for(state, wallpaper_id);
    let verdict = crate::commands::monitor::workshop_playable_async(state, wallpaper_id).await;
    if let Some(identity) = identity {
        store_application_playable_verdict(wallpaper_id, identity, verdict);
    }
    verdict
}

/// Identity of the executable an Application wallpaper would run, from its library
/// row's `install_dir` + `project.json` `file` entry. `None` (not an Application
/// wallpaper, unreadable project, missing/escaping executable, unstatable file)
/// means "do not cache this verdict".
fn application_exe_identity(install_dir: &str) -> Option<ApplicationExeIdentity> {
    let install_dir = std::path::PathBuf::from(install_dir);
    let project = crate::db::read_project_json(&install_dir)?;
    let file = project
        .get("file")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let exe = crate::commands::monitor::application_exe_path(&install_dir, file).ok()?;
    let meta = std::fs::metadata(&exe).ok()?;
    Some((exe, meta.len(), meta.modified().ok()?))
}

/// Distinct Workshop ids in `playlists` that can actually be shown right now.
/// Non-Application items are checked directly (no hashing); Application items go
/// through [`APPLICATION_PLAYABLE_CACHE`] so a full tick does not re-hash every
/// executable every time — a changed executable (identity mismatch) or an expired
/// TTL (which also bounds trust-record staleness) re-checks. Cache misses run the
/// (hashing) check via `workshop_playable_async`, off the async runtime.
async fn playable_workshop_ids(
    state: &AppState,
    playlists: &[Playlist],
) -> std::collections::HashSet<String> {
    let ids: std::collections::BTreeSet<String> = playlists
        .iter()
        .flat_map(|p| p.items.iter())
        .filter_map(|item| match item {
            PlaylistItem::Workshop { wallpaper_id } => Some(wallpaper_id.clone()),
            PlaylistItem::PhotoApiDraw => None,
        })
        .collect();
    // One lock scope for every row read: type (Application?) + install dir.
    let rows: HashMap<String, Option<(String, String)>> = {
        let conn = state.db.lock();
        ids.iter()
            .map(|id| {
                let row = crate::db::get_wallpaper(&conn, id)
                    .ok()
                    .flatten()
                    .map(|r| (r.wallpaper_type, r.install_dir));
                (id.clone(), row)
            })
            .collect()
    };
    let mut playable = std::collections::HashSet::new();
    for id in &ids {
        // Hashing every Application executable can take a while; an updater
        // shutdown landing mid-loop must not keep this tick going.
        if stopped() {
            return playable;
        }
        let application_identity = rows
            .get(id)
            .cloned()
            .flatten()
            .filter(|(wallpaper_type, _)| wallpaper_type == "application")
            .and_then(|(_, install_dir)| application_exe_identity(&install_dir));
        let verdict = match &application_identity {
            Some(identity) => {
                let cached = {
                    let cache = APPLICATION_PLAYABLE_CACHE.lock();
                    cache.get(id).and_then(|entry| {
                        // Check-time now, per entry: hashing earlier entries in
                        // this loop can take seconds, and a hit judged against
                        // the loop-start instant would reuse a verdict whose
                        // TTL expired while those checks ran.
                        application_playable_cache_hit(entry, identity, Instant::now())
                    })
                };
                match cached {
                    Some(verdict) => verdict,
                    None => {
                        let verdict =
                            crate::commands::monitor::workshop_playable_async(state, id).await;
                        // Stamp at insert (inside the helper): the hashing
                        // check above may have taken seconds, and backdating
                        // would shorten this entry's TTL.
                        store_application_playable_verdict(id, identity.clone(), verdict);
                        verdict
                    }
                }
            }
            None => crate::commands::monitor::workshop_playable_async(state, id).await,
        };
        if verdict {
            playable.insert(id.clone());
        }
    }
    playable
}

static REPLAN: AtomicBool = AtomicBool::new(true);
static PLAYLIST_CACHE: Mutex<Option<Arc<Vec<Playlist>>>> = parking_lot::const_mutex(None);
/// Monotonic playlist-edit counter, bumped by [`invalidate_playlist_cache`]
/// (under the `PLAYLIST_CACHE` lock, before the cache is cleared) on every write
/// to the `playlists` table. `1`-based so `0` stays the unstamped sentinel on
/// [`PlannedRotation::playlist_revision`]. A tick reads the revision under the
/// cache lock together with the cached snapshot it plans from
/// ([`cached_playlists_and_revision`]), so the stamped pair always coexisted:
/// an edit invalidating after the read bumps the counter and a plan stamped
/// from the older snapshot is dropped at execute instead of showing an item
/// the edited playlist no longer has at that index.
static PLAYLIST_REVISION: AtomicU64 = AtomicU64::new(1);

fn current_playlist_revision() -> u64 {
    PLAYLIST_REVISION.load(Ordering::Relaxed)
}

fn playlist_revision_current(plan: &PlannedRotation) -> bool {
    let playlist_plan = matches!(plan.action, RotationAction::ShowPlaylistItem { .. })
        || (matches!(plan.action, RotationAction::Restore)
            && matches!(plan.source, WallpaperSource::Playlist { .. }));
    !playlist_plan
        || plan.playlist_revision == 0
        || plan.playlist_revision == current_playlist_revision()
}
/// Set by [`stop`] (updater shutdown): the loop exits on its next tick and the
/// supervisor treats that clean return as final (no restart), so no timer-driven
/// rotation can respawn wallpaper hosts while the installer overwrites the binary.
/// A tick already in flight re-checks this flag before applying each plan (and
/// before the cloned draw) and returns early; a rotation whose apply has already
/// started may still finish, and the updater's host shutdown clears it.
static STOPPED: AtomicBool = AtomicBool::new(false);

/// Stops the rotation scheduler for good (process-lifetime; used before an app update
/// replaces the binary). Idempotent.
pub fn stop() {
    STOPPED.store(true, Ordering::Relaxed);
    REPLAN.store(true, Ordering::Relaxed);
}

/// Whether the updater shutdown has stopped the scheduler: also checked inside an
/// in-flight tick (before executing each plan and before the cloned draw), not
/// only at the loop top, so a tick already running cannot keep applying wallpaper
/// hosts after the updater starts tearing them down.
fn stopped() -> bool {
    STOPPED.load(Ordering::Relaxed)
}

/// Asks the runtime loop for a full tick on its next second.
pub fn request_replan() {
    REPLAN.store(true, Ordering::Relaxed);
}

/// Drops the cached playlists; call after any write to the `playlists` table.
/// Bumps [`PLAYLIST_REVISION`] under the cache lock *before* clearing it, so a
/// tick that already took the old snapshot+revision pair observes the bump and
/// drops its now-stale plans at execute (see [`playlist_revision_current`]).
pub fn invalidate_playlist_cache() {
    {
        let mut cache = PLAYLIST_CACHE.lock();
        // Skip the `0` sentinel on wrap, like `next_plan_seq`.
        loop {
            let next = PLAYLIST_REVISION
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
            if next != 0 {
                break;
            }
        }
        *cache = None;
    }
    request_replan();
}

/// Playlists parsed once and kept until [`invalidate_playlist_cache`].
pub(crate) fn cached_playlists(conn: &rusqlite::Connection) -> Result<Arc<Vec<Playlist>>, String> {
    Ok(cached_playlists_and_revision(conn)?.0)
}

/// [`cached_playlists`] plus the [`PLAYLIST_REVISION`] that snapshot belongs to,
/// read under the cache lock so the pair coexisted (invalidations bump under
/// the same lock): plans stamped with the returned revision are exactly the
/// ones derived from the returned playlists.
pub(crate) fn cached_playlists_and_revision(
    conn: &rusqlite::Connection,
) -> Result<(Arc<Vec<Playlist>>, u64), String> {
    // Hold the cache lock across the refill read: an invalidation landing
    // between the DB read and the store would otherwise pair the stale
    // snapshot with the post-edit revision and defeat the execute-time check.
    // Callers already hold the DB lock, matching the lock order everywhere
    // (writers invalidate only after releasing it).
    let mut cache = PLAYLIST_CACHE.lock();
    if let Some(cached) = cache.as_ref() {
        return Ok((cached.clone(), current_playlist_revision()));
    }
    let fresh = Arc::new(crate::db::list_playlists(conn)?);
    *cache = Some(fresh.clone());
    Ok((fresh, current_playlist_revision()))
}

static MANUAL_NOTES: parking_lot::Mutex<Vec<ManualNote>> = parking_lot::const_mutex(Vec::new());

/// Called by IPC commands after a user-initiated rotation / apply so the scheduler restarts the
/// monitor's timer instead of rotating again right away.
///
/// Caller lock contract: call while holding the monitor's apply lock
/// (`commands::monitor::lock_monitor_apply`; for a global `None` note, the apply
/// locks of every targeted Photo API monitor, as `rotate_photo_next` holds them)
/// and *before* releasing it. The generation bump below must happen under that
/// lock: scheduled draws/plans recheck the generation under the same lock, so a
/// bump that lands only after the lock is released races a draw that acquires
/// the lock, rechecks (still pre-bump), and overwrites the manual action.
///
/// The bump and the queue push are atomic with respect to the tick's drain
/// snapshot (lock order `MANUAL_GENERATIONS` -> `MANUAL_NOTES`, used here and
/// in [`take_manual_notes_with_snapshot`]): a tick either drains both the bump
/// and its note (plans stamped post-manual, note applied that tick) or neither
/// (plans keep the pre-manual stamp and are dropped at execute when the bump
/// lands). No path may lock `MANUAL_NOTES` and then `MANUAL_GENERATIONS`.
pub fn note_manual_rotation(monitor_id: Option<&str>, restart_playlist: bool) {
    let mut generations = MANUAL_GENERATIONS.lock();
    match monitor_id {
        Some(id) => {
            bump_manual_generation(generations.per_monitor.entry(id.to_string()).or_insert(0));
        }
        None => {
            bump_manual_generation(&mut generations.global);
        }
    }
    let mut notes = MANUAL_NOTES.lock();
    if notes.len() >= MAX_PENDING_MANUAL_NOTES {
        // Evicting an un-drained note drops its restart/timer effect (the
        // cap-overflow tradeoff), but its generation bump must never be
        // reverted by decrementing: the pre-eviction value is exactly what
        // an in-flight tick may have stamped onto its plans, so decrementing
        // back to it would make that stale emitted plan pass
        // `manual_generation_current_routed` again and overwrite the manual
        // action (or a post-install confirm) it predates. Instead the
        // evicted monitor's generation advances monotonically, so every
        // previously stamped value stays superseded and only plans emitted
        // after the eviction can be current. Both locks are held here, so
        // the bump is atomic against the tick's drain.
        // Never evict a note relevant to the incoming one — same monitor,
        // or either side global (a global note overlaps every monitor):
        // dropping that bump while the incoming bump only replaces it
        // for its own target would silently drop the evicted note's
        // restart/timer effect for the monitors the incoming note does
        // not cover the same way. Evict the oldest *other*-monitor note
        // instead, or let the queue grow past the cap when none exists.
        let evict_at = notes.iter().position(|note| {
            matches!(
                (&note.monitor_id, monitor_id),
                (Some(note_id), Some(incoming_id)) if note_id != incoming_id
            )
        });
        if let Some(at) = evict_at {
            let evicted = notes.remove(at);
            match &evicted.monitor_id {
                Some(id) => {
                    if let Some(g) = generations.per_monitor.get_mut(id) {
                        bump_manual_generation(g);
                    }
                }
                None => {
                    bump_manual_generation(&mut generations.global);
                }
            }
        }
    }
    notes.push(ManualNote {
        monitor_id: monitor_id.map(str::to_string),
        restart_playlist,
    });
    drop(notes);
    drop(generations);
    request_replan();
}

/// Whether a playlist-restarting manual note for `monitor_id` is queued in
/// [`MANUAL_NOTES`] but not yet drained by a tick. `controls` consults this so
/// its forced-Next simulation applies the pending reset to the first item even
/// before the tick (and its live mirror) has consumed the note.
pub fn queued_playlist_restart_pending(monitor_id: &str) -> bool {
    MANUAL_NOTES
        .lock()
        .iter()
        .any(|note| note.restart_playlist && note.monitor_id.as_deref() == Some(monitor_id))
}

/// Queued forced-Next presses with the instant each was requested, so the
/// absent-monitor age bound measures from the press, not the draining tick.
static FORCED_NEXT: parking_lot::Mutex<Vec<(String, Instant)>> =
    parking_lot::const_mutex(Vec::new());

/// Advances the playlist of `monitor_id` on the next scheduler tick (global hotkey / tray Next).
pub fn request_next(monitor_id: &str) {
    let mut ids = FORCED_NEXT.lock();
    if ids.len() >= MAX_PENDING_MANUAL_NOTES {
        ids.remove(0);
    }
    ids.push((monitor_id.to_string(), Instant::now()));
    request_replan();
}

fn take_forced_next() -> Vec<(String, Instant)> {
    std::mem::take(&mut *FORCED_NEXT.lock())
}

#[cfg(test)]
fn take_manual_notes() -> Vec<ManualNote> {
    std::mem::take(&mut *MANUAL_NOTES.lock())
}

/// Atomically drains [`MANUAL_NOTES`] together with the
/// [`ManualGenerationsSnapshot`] stamped onto this tick's plans (lock order
/// `MANUAL_GENERATIONS` -> `MANUAL_NOTES`, matching [`note_manual_rotation`]).
/// The tick must stamp from this snapshot, taken *before* the drain hands the
/// notes to the scheduler — never from the live generations sampled later in
/// `plan`: a manual bump landing after the drain is absent from both the
/// snapshot and the batch, so this tick's plans keep the pre-manual stamp and
/// are dropped at execute; sampling live generations at emission would fold
/// that bump into the stamp and let the plans overwrite the manual action
/// whose note only drains next tick.
#[cfg(test)]
fn take_manual_notes_with_snapshot() -> (Vec<ManualNote>, ManualGenerationsSnapshot) {
    let generations = MANUAL_GENERATIONS.lock();
    let snapshot = manual_generations_snapshot(&generations);
    let notes = std::mem::take(&mut *MANUAL_NOTES.lock());
    drop(generations);
    (notes, snapshot)
}

/// The routed (span) entry a monitor belongs to for group sampling: the
/// *installed* entry (`routed_entry_id`) when an apply actually landed on
/// another monitor's entry, else the entry a span-eligible (`true`) apply
/// *would* route to (`route_apply`). Installed-only grouping missed every
/// sibling when no span-eligible runtime was installed yet (both displays
/// still entry-less/`None`): `routed_entry_id` then falls back to each
/// display itself, so no sibling shared a group — yet the next GPU apply
/// would route them all onto the span source, and a manual bump on any of
/// them must supersede the others' plans through that shared entry.
/// Grouping follows where an incoming GPU apply would LAND
/// (`route_apply` semantics), not the installed runtime: `route_apply`
/// deliberately ignores the target's *current* pinned runtime (it keys on
/// the incoming runtime), so a Web/Video/Application-pinned target still
/// groups with the span source its next GPU apply would land on.
fn routed_entry_for_group(host: &crate::host::WallpaperHost, monitor_id: &str) -> String {
    let installed = host.routed_entry_id(monitor_id);
    if installed != monitor_id {
        return installed;
    }
    host.route_apply(monitor_id, true)
}

/// [`take_manual_notes_with_snapshot`] plus, per tick monitor, the manual
/// generations of every monitor sharing its routed (span) entry — sampled
/// from the same snapshot held under the lock, so a manual bump landing
/// afterwards is absent from both the snapshot and the groups and drops the
/// plan at execute via [`manual_generation_current_routed`]. Candidates are
/// the caller's ids (tick + live monitors) plus every host-entry id, every
/// noted monitor id, and every id peeked from the not-yet-drained
/// disconnected list — the same set the photo manual-note expansion
/// locks/bumps, extended so a disconnected/pruned sibling (no host entry,
/// not in the tick) still lands in its span source's group. Group keys are
/// the tick monitors, the noted ids, and every routed source id, so an
/// absent source's group exists even when no tick monitor names it. The routed reads
/// happen while `MANUAL_GENERATIONS` is held (lock order generations ->
/// host stash/monitors): manual bumps land under that lock after their
/// install writes have released the host locks, so no path holds them in
/// the opposite order across a bump. The drain is also mirrored to the
/// live registries before `MANUAL_NOTES` is released (lock order
/// generations -> schedules -> pending restarts -> `MANUAL_NOTES` ->
/// drained notes — the snapshot's subsequence), so a concurrent
/// `live_reset_snapshot` sees each note queued or mirrored, never in
/// neither place.
fn take_manual_notes_with_snapshot_and_routed_groups(
    host: Option<&crate::host::WallpaperHost>,
    candidate_ids: &[String],
    tick_monitor_ids: &[String],
) -> (
    Vec<ManualNote>,
    ManualGenerationsSnapshot,
    HashMap<String, Vec<(String, u64)>>,
) {
    // Peek (do not drain: `run_tick` drains right after this call) the
    // disconnected ids so a sibling pruned from the host snapshot is still
    // a group candidate. Peeked before the generations lock so no new
    // lock nesting is introduced.
    let disconnected_peek = DISCONNECTED.lock().clone();
    let generations = MANUAL_GENERATIONS.lock();
    let snapshot = manual_generations_snapshot(&generations);
    // Drain + mirror under one combined hold, in `live_reset_snapshot`'s
    // lock order after the generations lock (schedules -> pending restarts
    // -> `MANUAL_NOTES` -> drained notes): the snapshot reads queued and
    // drained notes under a simultaneous hold of those statics, so it
    // either still sees the note queued or already sees it mirrored —
    // never neither (mirroring after this take returned let a snapshot
    // land in the window and mis-simulate the forced Next). No path takes
    // the generations lock while holding a live mirror, so prefixing the
    // snapshot subsequence with it cannot invert.
    let notes = {
        let mut live = LIVE_SCHEDULES.lock();
        let mut pending_restarts = LIVE_PENDING_PLAYLIST_RESTARTS.lock();
        let mut queued_notes = MANUAL_NOTES.lock();
        let mut drained_notes = LIVE_DRAINED_MANUAL_NOTES.lock();
        let notes = std::mem::take(&mut *queued_notes);
        mirror_drained_manual_notes_locked(
            &notes,
            &mut live,
            &mut pending_restarts,
            &mut drained_notes,
        );
        notes
    };
    let mut groups: HashMap<String, Vec<(String, u64)>> = HashMap::new();
    if let Some(host) = host {
        let mut candidates: Vec<String> = candidate_ids.to_vec();
        let push_candidate = |id: String, candidates: &mut Vec<String>| {
            if !candidates.contains(&id) {
                candidates.push(id);
            }
        };
        for (id, _) in host.monitors_snapshot() {
            push_candidate(id, &mut candidates);
        }
        for note in &notes {
            if let Some(id) = &note.monitor_id {
                push_candidate(id.clone(), &mut candidates);
            }
        }
        for id in disconnected_peek {
            push_candidate(id, &mut candidates);
        }
        // One atomic routed snapshot for the whole drain batch: sampling
        // per candidate let a span publish mid-batch partition siblings
        // inconsistently (an omitted sibling's manual apply could then be
        // overwritten by the rotation planned for the group it was sampled
        // out of). `routed_group_entries` copies the span source / connected
        // set / monitors under a single lock hold and partitions from it.
        let routed_of: HashMap<String, String> = host.routed_group_entries(&candidates);
        // Keys: tick monitors, noted ids, and routed source ids — so a
        // group keyed by an absent span source exists for the absent-note
        // handling in `plan_inner` (which scans every group), even when
        // the source is neither in this tick nor itself noted.
        let mut group_keys: Vec<String> = tick_monitor_ids.to_vec();
        for note in &notes {
            if let Some(id) = &note.monitor_id {
                if !group_keys.contains(id) {
                    group_keys.push(id.clone());
                }
            }
        }
        for routed in routed_of.values() {
            if !group_keys.contains(routed) {
                group_keys.push(routed.clone());
            }
        }
        for monitor_id in &group_keys {
            let routed = routed_of
                .get(monitor_id)
                .cloned()
                .unwrap_or_else(|| monitor_id.clone());
            let mut ids: Vec<String> = candidates
                .iter()
                .filter(|candidate| routed_of.get(*candidate) == Some(&routed))
                .cloned()
                .collect();
            for id in [monitor_id.clone(), routed] {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            ids.sort();
            ids.dedup();
            // Stamp only multi-monitor groups onto plans: a singleton
            // group (this monitor alone on its routed entry) stamped as
            // `[(self, gen)]` made every such plan a "routed-group plan"
            // at the global-generation check, so a global PhotoApi manual
            // action superseded unrelated single Workshop/playlist plans.
            // Singleton groups are stamped empty (the plan's own
            // per-monitor generation already covers its own manual bump).
            let stamped = if ids.len() >= 2 {
                ids.iter()
                    .map(|id| {
                        (
                            id.clone(),
                            snapshot.per_monitor.get(id).copied().unwrap_or(0),
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };
            groups.insert(monitor_id.clone(), stamped);
        }
    }
    drop(generations);
    (notes, snapshot, groups)
}

static DISCONNECTED: parking_lot::Mutex<Vec<String>> = parking_lot::const_mutex(Vec::new());

/// Called when a monitor's wallpaper window was closed because the monitor disconnected, so the
/// scheduler restores it on reconnect (see [`RotationScheduler::mark_disconnected`]).
pub fn note_monitor_disconnected(monitor_id: &str) {
    let mut ids = DISCONNECTED.lock();
    if ids.len() >= MAX_PENDING_MANUAL_NOTES {
        ids.remove(0);
    }
    ids.push(monitor_id.to_string());
    request_replan();
}

fn take_disconnected() -> Vec<String> {
    std::mem::take(&mut *DISCONNECTED.lock())
}

static DETACHED_OUTCOMES: parking_lot::Mutex<Vec<(PlannedRotation, PlanOutcome)>> =
    parking_lot::const_mutex(Vec::new());

/// Records the eventual outcome of a rotation that outlived [`PLAN_TIMEOUT`] and kept
/// running detached, so the scheduler can retry/fail it instead of dropping its result.
/// The next tick drains it (see `run_tick`); [`request_replan`] makes that tick prompt.
fn queue_detached_outcome(plan: PlannedRotation, outcome: PlanOutcome) {
    let mut outcomes = DETACHED_OUTCOMES.lock();
    if outcomes.len() >= MAX_PENDING_MANUAL_NOTES {
        outcomes.remove(0);
    }
    outcomes.push((plan, outcome));
    drop(outcomes);
    request_replan();
}

fn take_detached_outcomes() -> Vec<(PlannedRotation, PlanOutcome)> {
    std::mem::take(&mut *DETACHED_OUTCOMES.lock())
}

/// Whether the source persisted for a monitor right now (`None` = unassigned = Photo API) is
/// still the one a rotation was planned for.
pub fn planned_source_is_current(
    persisted: Option<&WallpaperSource>,
    planned: &WallpaperSource,
) -> bool {
    persisted.cloned().unwrap_or_default() == *planned
}

/// Starts the scheduler task (called once from `setup_app`).
///
/// The loop wakes every [`TICK_INTERVAL`] but only touches the database (a "full tick") when
/// something needs it: the first run, a note / replan request, a wake from sleep, a changed
/// rotation setting or monitor list, the planned next due time, or the idle safety net.
pub fn spawn(app: AppHandle) {
    // Supervisor: a panic inside a tick ends the inner task, not rotation for the session.
    // The launched flag is carried across restarts so a recovered scheduler restores instead
    // of replaying the launch rotation (and advancing playlist positions) a second time.
    tauri::async_runtime::spawn(async move {
        let mut first = true;
        let launched = std::sync::Arc::new(AtomicBool::new(false));
        loop {
            let handle =
                tauri::async_runtime::spawn(run_loop(app.clone(), first, launched.clone()));
            first = false;
            match handle.await {
                Ok(()) => break,
                Err(err) => {
                    tracing::error!("rotation scheduler stopped ({err}); restarting");
                    REPLAN.store(true, Ordering::Relaxed);
                    tokio::time::sleep(RESTART_DELAY).await;
                }
            }
        }
    });
}

async fn run_loop(app: AppHandle, first_start: bool, launched: std::sync::Arc<AtomicBool>) {
    {
        if first_start {
            tokio::time::sleep(LAUNCH_DELAY).await;
        }
        let mut scheduler = RotationScheduler::new(crate::power::wake_generation());
        // Seed the fresh scheduler from the previous instance's mirrored
        // pending playlist restarts *before* clearing mirrors: both the
        // entry-less deferred set and the entry-ful per-entry deferred
        // restarts (`restart_playlist_pending` on mirrored schedules) —
        // those restarts were already drained from `MANUAL_NOTES`, so
        // clearing first would lose them and the monitor would seed from
        // its persisted position instead of the manual first item. The
        // fresh scheduler has no entries yet, so entry-ful restarts seed
        // through its entry-less set (consumed at first seed in `plan`).
        scheduler.pending_playlist_restarts = supervisor_pending_playlist_restarts();
        // A fresh scheduler has no schedule entries yet; drop the previous
        // instance's mirrored indexes until its first `plan` recreates them.
        clear_live_playlist_indices();
        if launched.load(Ordering::Relaxed) {
            scheduler.launched = true;
        }
        if let Some(state) = app.try_state::<AppState>() {
            match crate::db::load_playlist_positions(&state.db.lock()) {
                Ok(p) => scheduler.restore_positions(p),
                Err(err) => tracing::warn!("rotation scheduler: cannot load positions: {err}"),
            }
        }
        let mut live: Vec<String> = Vec::new();
        let mut refresh_in: u32 = 0;
        let mut last_full = Instant::now();
        let mut last_gen = crate::power::wake_generation();
        let mut last_suspended = crate::power::rendering_suspended();
        let mut last_interval: Option<u64> = None;
        let mut interval = tokio::time::interval(TICK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if STOPPED.load(Ordering::Relaxed) {
                return;
            }
            let mut needed = false;
            if refresh_in == 0 {
                let fresh: Vec<String> = live_monitors(&app).into_iter().map(|m| m.id).collect();
                needed |= fresh != live;
                live = fresh;
                refresh_in = LIVE_MONITOR_REFRESH_TICKS;
            }
            refresh_in -= 1;
            let now = Instant::now();
            let generation = crate::power::wake_generation();
            let suspended = crate::power::rendering_suspended();
            let settings_interval = app
                .try_state::<AppState>()
                .map(|s| s.settings.lock().rotation_interval_seconds);
            needed |= REPLAN.swap(false, Ordering::Relaxed)
                || generation != last_gen
                || suspended != last_suspended
                || settings_interval != last_interval
                || scheduler.next_wake().is_some_and(|due| due <= now)
                || now.duration_since(last_full) >= MAX_IDLE_BETWEEN_FULL_TICKS;
            if !needed {
                continue;
            }
            last_gen = generation;
            last_suspended = suspended;
            last_interval = settings_interval;
            last_full = now;
            run_tick(&app, &mut scheduler, &live, &launched).await;
            // The launch flag itself is stored inside `run_tick` before `execute`
            // (see there); this post-tick store is a harmless belt-and-braces repeat.
            if scheduler.launched {
                launched.store(true, Ordering::Relaxed);
            }
        }
    }
}

async fn run_tick(
    app: &AppHandle,
    scheduler: &mut RotationScheduler,
    live: &[String],
    launched: &AtomicBool,
) {
    if stopped() {
        return;
    }
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let snapshot = {
        let conn = state.db.lock();
        crate::db::monitor_sources(&conn).and_then(|assigned| {
            // Snapshot + its playlist revision, read together under the cache
            // lock: plans derived from `playlists` stamp this revision, so an
            // edit invalidating after this read drops them at execute.
            let (playlists, playlist_revision) = cached_playlists_and_revision(&conn)?;
            let clone = truongpaper_core::get_setting::<String>(&conn, SETTING_MULTI_MONITOR_MODE)
                .ok()
                .flatten()
                .is_some_and(|m| m == "clone");
            Ok((assigned, playlists, playlist_revision, clone))
        })
    };
    let (assigned, playlists, playlist_revision, clone_photos) = match snapshot {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!("rotation scheduler: cannot read monitor sources: {err}");
            return;
        }
    };
    // Playable Workshop items for playlist resolution: installed, readable, OS-supported and
    // (for Application wallpapers) trusted. Unplayable items are skipped, never shown.
    // Application verdicts are cached by executable identity (see
    // `playable_workshop_ids`): checking one hashes the whole executable, and a
    // full tick used to re-hash every Application item in every playlist.
    let playable = playable_workshop_ids(&state, &playlists).await;
    if stopped() {
        return;
    }
    // Sampled *after* the playable-ids await (which hashes executables):
    // a lock/sleep landing during that hashing must not leave this tick
    // planning for a monitor that is now suspended (`execute_plan`
    // rechecks again at execution time for suspends landing later still).
    let suspended = crate::power::rendering_suspended();
    // The rotation interval likewise: sampled here, not at tick entry, so
    // an interval change landing during the hashing await plans this tick
    // at the new interval instead of the pre-await one (the outer loop's
    // change gate would only replan on the *next* tick, after this tick's
    // plans already executed at the stale interval).
    let settings_interval = state.settings.lock().rotation_interval_seconds;
    scheduler.set_playable_workshop_ids(playable);
    let monitors = build_monitor_ticks(live, &assigned, &playlists, settings_interval, |id| {
        !suspended && state.host.monitor_should_render(id)
    });
    // Drain + generation snapshot atomically, *before* handing the notes to
    // the scheduler: plans stamp from this snapshot, so a manual bump landing
    // after the drain is excluded from both (see
    // `take_manual_notes_with_snapshot`) instead of being folded into the
    // stamp at plan emission. The routed-entry groups are sampled in the
    // same atomic take, so a manual bump on a span source/sibling landing
    // after it supersedes this tick's plans for every monitor sharing that
    // entry (see `manual_generation_current_routed`).
    let tick_monitor_ids: Vec<String> = monitors.iter().map(|m| m.monitor_id.clone()).collect();
    let mut routed_candidates = tick_monitor_ids.clone();
    routed_candidates.extend(live.iter().cloned());
    // Absent/pruned ids the scheduler still holds state for (schedule
    // entries, pending retries, rollback bases, failure counts, deferred
    // marks, entry-less restarts) must be group candidates too: a manual
    // note for their span source cleans that state in `plan_inner`, but
    // only if the drain-time group still names them.
    for id in scheduler
        .monitors
        .keys()
        .chain(scheduler.positions.keys())
        .chain(scheduler.position_prev.keys())
        .chain(scheduler.failures.keys())
        .chain(scheduler.revision_deferred_positions.iter())
        .chain(scheduler.pending_playlist_restarts.iter())
        .chain(scheduler.retries.iter().map(|(plan, _)| &plan.monitor_id))
    {
        if !routed_candidates.contains(id) {
            routed_candidates.push(id.clone());
        }
    }
    let (manual_notes, manual_snapshot, routed_groups) =
        take_manual_notes_with_snapshot_and_routed_groups(
            Some(&state.host),
            &routed_candidates,
            &tick_monitor_ids,
        );
    for note in manual_notes {
        // The take already mirrored each drained note into the live
        // registries under the same hold as the `MANUAL_NOTES` drain, so
        // `controls` never sees the note in neither place; only the
        // in-memory scheduler application remains here.
        scheduler.note_manual(note);
    }
    for id in take_disconnected() {
        scheduler.mark_disconnected(&id);
    }
    for (id, pressed_at) in take_forced_next() {
        scheduler.note_force_next_at(&id, pressed_at);
    }
    for (plan, outcome) in take_detached_outcomes() {
        // Persist a detached success's deferred position right away, like
        // the inline success below: merely clearing the deferred mark in
        // `note_succeeded` left persistence to `take_persistable_position_changes`,
        // which re-defers the change whenever this tick emits a fresh
        // revision-stamped plan (or retry) for the same monitor — and a
        // manual/source takeover in that tick's `plan` then discards the
        // queued change wholesale, losing the confirmed advance from the
        // database while its item is on screen.
        // Confirmation checks the plan's *current* routed group (like
        // `execute_plan`'s post-install check), not only the stamped group
        // generations: a routed move outside the stamped group (or a late
        // joiner bumping its generation) after the post-install check must
        // not confirm (clear `position_prev`, persist the deferred advance)
        // a plan whose span entry has moved.
        let manual_current = manual_generation_current_for_host(&plan, &state.host);
        let release_key = (
            plan.monitor_id.clone(),
            plan.seq,
            plan.action == RotationAction::Restore,
        );
        // Persist only when `note_outcome` accepted the success: computing
        // success before it let a playlist edit landing between the two
        // take the revision-dropped failure path inside `note_outcome`
        // while this drain still persisted the deferred advance into the
        // edited playlist's slot.
        let accepted = note_outcome(scheduler, plan, outcome, Instant::now(), manual_current);
        if accepted {
            let deferred = scheduler.take_deferred_position_changes(
                &release_key.0,
                release_key.1,
                release_key.2,
            );
            persist_position_changes(&state, scheduler, deferred);
        }
    }
    let mut plans = scheduler.plan_inner(
        Instant::now(),
        &monitors,
        crate::power::wake_generation(),
        clone_photos,
        Some(manual_snapshot),
        Some(playlist_revision),
        Some(&routed_groups),
    );
    // Stamp the routed-entry generation groups sampled at drain time (see
    // above): the pure `plan` cannot read host routing, so the runtime
    // stamps them here, before any plan executes.
    for plan in plans.iter_mut() {
        if let Some(group) = routed_groups.get(&plan.monitor_id) {
            plan.manual_routed_generations = group.clone();
        }
    }
    // The launch rotation is committed once its plans are chosen, *before* positions
    // are persisted and plans executed: storing the flag only after the tick meant a
    // panic during `execute` restarted with `launched` false while the advanced
    // positions were already persisted, replaying (and double-advancing) the launch
    // rotation. A tick that saw no monitors leaves `scheduler.launched` false.
    if scheduler.launched {
        launched.store(true, Ordering::Relaxed);
    }
    if stopped() {
        return;
    }
    // Persist only the non-revision changes before executing: a
    // revision-stamped plan's advanced index must not reach the database
    // until the plan actually executed successfully — if a playlist edit
    // drops it (or it fails/still runs), the persisted index would point
    // at whatever the edited playlist now holds in that slot. Deferred
    // changes stay queued in the scheduler and are persisted below, only
    // on an executed, non-stale success outcome.
    let changes = scheduler.take_persistable_position_changes_with_origins(&plans);
    // Per-entry origins: freely persistable (manual/source-change and
    // rollback) changes re-queue without the deferred mark so the next
    // tick retries them as persistable, while a rollback-released
    // deferred advance re-queues *with* the mark (see
    // `take_persistable_position_changes_with_origins`).
    persist_position_changes_with_origins(&state, scheduler, changes);
    if stopped() {
        return;
    }
    for (plan, outcome) in execute(app, plans, clone_photos).await {
        // Current routed group, as in the detached-outcome confirmation
        // above (and `execute_plan`'s post-install check): a routed move
        // outside the stamped group (or a late joiner bumping its
        // generation) landing after that check must count superseded.
        let manual_current = manual_generation_current_for_host(&plan, &state.host);
        let release_key = (
            plan.monitor_id.clone(),
            plan.seq,
            plan.action == RotationAction::Restore,
        );
        // Persist only when `note_outcome` accepted the success: computing
        // success before it let a playlist edit landing between the two
        // take the revision-dropped failure path inside `note_outcome`
        // while this drain still persisted the deferred advance into the
        // edited playlist's slot.
        let accepted = note_outcome(scheduler, plan, outcome, Instant::now(), manual_current);
        if accepted {
            let deferred = scheduler.take_deferred_position_changes(
                &release_key.0,
                release_key.1,
                release_key.2,
            );
            persist_position_changes(&state, scheduler, deferred);
        }
    }
}

/// Persists scheduler position changes drained from the deferred queue
/// (each with its owning plan's tag), re-queueing any whose database write
/// fails so the next tick retries it instead of dropping it.
fn persist_position_changes(
    state: &AppState,
    scheduler: &mut RotationScheduler,
    changes: Vec<((String, String, usize), u64)>,
) {
    persist_position_changes_with_origins(
        state,
        scheduler,
        changes
            .into_iter()
            .map(|(change, tag)| (change, Some(tag)))
            .collect(),
    );
}

/// [`persist_position_changes`] with each change's own deferred tag: a
/// failed write re-queues with the deferred mark for deferred entries
/// (post-success drains and rollback-released deferred advances), not for
/// freely persistable ones — but retagged untagged (`0`): the tagged seq
/// belonged to a plan that already succeeded (or exhausted), so it will
/// never succeed again and a scoped tag would strand the entry queued
/// forever; untagged, the next executed success releases it (any rollback
/// entry for the same monitor is queued after it and wins in drain order).
/// A failure superseded by a later successful write for the same
/// monitor+playlist in the same drain (the rollback case: the unshown
/// advance failed, the rollback index after it landed) is dropped instead
/// of re-queued — re-queueing it would let a later drain persist it over
/// the rollback index. A successful write also raises the drain's
/// per-(monitor, playlist) persisted-seq high-water mark
/// (`note_position_persisted`), and each change's origin seq is recorded
/// before the writes so a failed entry's backoff re-queue (release tag
/// retagged `0`) stays recognizably older than that mark: the drains
/// drop such an entry instead of letting it persist over the newer
/// position when its backoff comes due.
fn persist_position_changes_with_origins(
    state: &AppState,
    scheduler: &mut RotationScheduler,
    changes: Vec<((String, String, usize), Option<u64>)>,
) {
    if changes.is_empty() {
        return;
    }
    for (change, tag) in &changes {
        if let Some(seq) = tag {
            scheduler.record_position_entry_seq(change, *seq);
        }
    }
    let mut succeeded: Vec<bool> = Vec::with_capacity(changes.len());
    {
        let conn = state.db.lock();
        for ((monitor, playlist, index), _) in &changes {
            let ok = crate::db::save_playlist_position(&conn, monitor, playlist, *index)
                .map_err(|err| {
                    tracing::warn!("rotation scheduler: cannot save position of {monitor}: {err}")
                })
                .is_ok();
            succeeded.push(ok);
        }
    }
    for i in 0..changes.len() {
        if succeeded[i] {
            scheduler.note_position_persisted(&changes[i].0, changes[i].1);
            scheduler.clear_position_persist_state(&changes[i].0);
            continue;
        }
        let (change, tag) = changes[i].clone();
        let superseded = (i + 1..changes.len())
            .any(|j| succeeded[j] && changes[j].0 .0 == change.0 && changes[j].0 .1 == change.1);
        if superseded {
            scheduler.clear_position_persist_state(&change);
        } else {
            // Retag to untagged legacy (0): the original tag is an
            // already-succeeded (or exhausted) plan's seq that no future
            // success will ever match, which would strand this entry
            // permanently behind the deferred mark. The re-queue goes
            // through the bounded backoff (never the fresh-queue path,
            // which would reset the attempt count): retries pace
            // exponentially and stop after
            // `MAX_POSITION_PERSIST_ATTEMPTS`, after which only a fresh
            // position change surfaces a new attempt.
            if !scheduler.queue_position_persist_retry(
                change.clone(),
                tag.map(|_| 0),
                Instant::now(),
            ) {
                tracing::warn!(
                    "rotation scheduler: giving up persisting position of {} after \
                     {MAX_POSITION_PERSIST_ATTEMPTS} attempts; the next position change \
                     will retry it",
                    change.0
                );
            }
        }
    }
}

/// Whether an executed plan may be confirmed as a success at outcome time:
/// it ran to completion, was not superseded/revision-dropped/stale, no manual
/// generation moved since it was planned, AND its playlist revision is still
/// current. The revision is rechecked here (not only at execute's post-install
/// check) because an edit landing after that check but before this
/// confirmation must not confirm the advance (clear `position_prev`, release
/// the deferred index for persistence into the edited playlist's slot);
/// `note_outcome` replan-handles that mismatch instead. `note_outcome`
/// evaluates this as its final success gate and returns the verdict, so
/// callers persist a deferred advance only when `note_outcome` accepted it
/// — never from a success computed before `note_outcome` ran.
fn executed_success(
    scheduler: &RotationScheduler,
    plan: &PlannedRotation,
    outcome: &PlanOutcome,
    manual_current: bool,
) -> bool {
    !outcome.failed
        && !outcome.still_running
        && !outcome.revision_dropped
        && !outcome.superseded
        && !scheduler.is_stale(plan)
        && manual_current
        && playlist_revision_current(plan)
}

/// Feeds one plan's outcome back to the scheduler. A rotation that is still running after its
/// time limit is neither a failure nor a success yet: it is not retried now (the retry would
/// rotate again as soon as the first one finishes), but its detached task reports the real
/// outcome later via [`queue_detached_outcome`], which is then fed through here and retried
/// on failure like any other.
///
/// Returns whether the outcome was accepted as an executed success (the
/// final branch below, with [`executed_success`] holding at that instant):
/// `run_tick` persists the plan's deferred position changes on exactly
/// this verdict, so they are never persisted for an outcome `note_outcome`
/// instead recorded as a failure/discard (notably a playlist edit landing
/// after an earlier success computation).
fn note_outcome(
    scheduler: &mut RotationScheduler,
    plan: PlannedRotation,
    outcome: PlanOutcome,
    now: Instant,
    manual_current: bool,
) -> bool {
    if outcome.still_running {
        // Record the in-flight detached plan alongside any already tracked
        // for this monitor (a second timeout must not lose the first
        // plan's target — see `record_detached_plan`): while entries stand,
        // `plan` must not overwrite `position_prev` with an advance's
        // not-yet-shown intermediate index (see the position loop in
        // `plan`). Each entry is cleared below by its own plan's real
        // outcome, in any arrival order; an outcome for one `seq` never
        // clears another plan's entry.
        let target = match &plan.action {
            RotationAction::ShowPlaylistItem { index, .. } => Some(*index),
            _ => None,
        };
        scheduler.record_detached_plan(&plan.monitor_id, plan.seq, target);
        return false;
    }
    // This plan's tracked detached target, captured as its entry is removed
    // (only its own entry — other detached plans for the monitor stay
    // tracked): the stale-drop rebase at the final gate needs to know this
    // outcome belongs to a tracked in-flight advance (and which index it
    // showed) after the entry is gone. Finding the entry by *this* plan's
    // `seq` is what lets an older detached advance completing after a
    // newer one timed out still rebase.
    let detached_shown_index = scheduler
        .take_detached_target(&plan.monitor_id, plan.seq)
        .and_then(|target| target);
    if outcome.revision_dropped && manual_current {
        // The playlist was edited after this plan's snapshot, so the plan
        // never executed. Record it like a failure (retry with the edited
        // playlist, `position_prev` kept as the rollback base instead of
        // being cleared as on success) rather than as a success: the
        // advanced index was never shown and must not be confirmed. The
        // retry is due immediately — the stale item must be replaced on
        // the next tick, not after `RETRY_DELAY`.
        // A revision drop with `manual_current` false is the post-install
        // manual-supersede case (see `execute_plan`): it falls into the
        // discard branch below instead — queueing its immediate retry
        // would re-stamp it post-manual and overwrite the manual wallpaper.
        scheduler.note_failed_with_delay(plan, now, Duration::ZERO);
        return false;
    } else if outcome.superseded || !manual_current {
        // Dropped without executing because a manual/source change (or
        // shutdown) superseded it — or it executed, but the manual_current
        // verdict `run_tick` passed in says a manual action superseded it
        // meanwhile. Either way,
        // neither confirm the advance (success would clear
        // `position_prev` as shown and release deferred positions for
        // persistence) nor retry it. Clean its bookkeeping now, at
        // outcome time: when the superseding note names the routed span
        // source or a sibling, the next tick's own-monitor manual
        // handling never matches this monitor, so its
        // retry/deferred/`position_prev` would linger.
        scheduler.discard_superseded_advance(&plan, outcome.pause_superseded);
        return false;
    } else if outcome.failed {
        scheduler.note_failed(plan, now);
        return false;
    } else if !playlist_revision_current(&plan) {
        // The playlist was edited after execute's post-install revision check
        // but before this outcome was confirmed: confirming as success would
        // clear `position_prev` and persist the deferred index into whatever
        // the edited playlist now holds in that slot. Take the
        // revision-dropped path instead (immediate retry replans from the
        // edited playlist with the rollback base kept).
        scheduler.note_failed_with_delay(plan, now, Duration::ZERO);
        return false;
    }
    // Final success gate, evaluated here (not by the caller before this
    // call): only an accepted success is confirmed and reported, so the
    // caller's deferred persist keys on `note_outcome`'s own verdict.
    let accepted = executed_success(scheduler, &plan, &outcome, manual_current);
    if accepted {
        scheduler.note_succeeded(&plan);
    } else if scheduler.is_stale(&plan)
        && !outcome.failed
        && !outcome.still_running
        && !outcome.revision_dropped
        && !outcome.superseded
        && manual_current
        && playlist_revision_current(&plan)
    {
        // Stale-drop of a completable detached advance: every
        // `executed_success` condition except staleness holds, so the
        // detached task ran to completion and its item is displayed —
        // but a newer plan superseded its `seq`, so nothing is confirmed.
        // Rebase the rollback base to the shown index (display truth)
        // before dropping it, or the superseding advance's exhaustion
        // rollback restores and persists the pre-detached index. Failed,
        // revision-dropped and superseded outcomes never reach this gate
        // (handled above) and never showed their item, so they do not
        // rebase.
        if let (
            RotationAction::ShowPlaylistItem {
                playlist_id, index, ..
            },
            Some(shown),
        ) = (&plan.action, detached_shown_index)
        {
            if shown == *index {
                scheduler
                    .rebase_position_prev_to_shown(&plan.monitor_id, (playlist_id.clone(), *index));
            }
        }
    }
    accepted
}

/// What one planned rotation did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PlanOutcome {
    /// The plan asks for a cloned-photo draw (executed per monitor in `execute`).
    cloned_draw: bool,
    /// The rotation failed or could not start; the scheduler retries it.
    failed: bool,
    /// The rotation outlived [`PLAN_TIMEOUT`] and keeps running in its own task. Not retried.
    still_running: bool,
    /// Dropped because the playlist was edited after this plan's snapshot
    /// (revision mismatch), or — post-install only — because a manual
    /// generation (own, routed group, or global) moved while installing.
    /// Never confirmed. With the manual generation still current it is the
    /// playlist-edit case: retried immediately against the edited playlist,
    /// with `position_prev` kept and deferred positions unpersisted. When a
    /// manual action superseded it, `note_outcome` discards it instead (no
    /// retry that could overwrite the manual wallpaper — see there).
    revision_dropped: bool,
    /// Dropped without executing because a manual rotation, a source
    /// change, or shutdown superseded it. Neither a success (the advance
    /// was never shown) nor a retry.
    superseded: bool,
    /// Dropped without executing because the monitor became suspended or
    /// unrenderable after emission (`execute_plan`'s recheck): the plan's
    /// timer was already consumed at emission, so its discard must
    /// re-mark the monitor overdue instead of waiting a full interval
    /// after unpause (see `discard_superseded_advance`).
    pause_superseded: bool,
}

const PLAN_FAILED: PlanOutcome = PlanOutcome {
    cloned_draw: false,
    failed: true,
    still_running: false,
    revision_dropped: false,
    superseded: false,
    pause_superseded: false,
};

const PLAN_STILL_RUNNING: PlanOutcome = PlanOutcome {
    cloned_draw: false,
    failed: false,
    still_running: true,
    revision_dropped: false,
    superseded: false,
    pause_superseded: false,
};

const PLAN_REVISION_DROPPED: PlanOutcome = PlanOutcome {
    cloned_draw: false,
    failed: false,
    still_running: false,
    revision_dropped: true,
    superseded: false,
    pause_superseded: false,
};

const PLAN_SUPERSEDED: PlanOutcome = PlanOutcome {
    cloned_draw: false,
    failed: false,
    still_running: false,
    revision_dropped: false,
    superseded: true,
    pause_superseded: false,
};

const PLAN_PAUSE_SUPERSEDED: PlanOutcome = PlanOutcome {
    cloned_draw: false,
    failed: false,
    still_running: false,
    revision_dropped: false,
    superseded: true,
    pause_superseded: true,
};

/// Outcome of one detached cloned-photo draw task: drawn, or skipped —
/// superseded outright, or pause-superseded (the suspended/renderable
/// recheck under the apply lock, like `execute_plan`'s), which the caller
/// maps to [`PLAN_PAUSE_SUPERSEDED`] so the discard re-marks the monitor
/// overdue instead of waiting a full interval after unpause — or failed,
/// which the caller maps to a failed outcome so the plan retries (its
/// timer is not consumed as a success).
enum ClonedDrawOutcome {
    Drawn,
    Superseded,
    PauseSuperseded,
    /// The per-monitor apply lock stayed busy past `LOCK_WAIT_TIMEOUT`
    /// before the draw could even recheck. Not a supersede: nobody took
    /// this monitor over, so the caller maps it to a failed (retry)
    /// outcome like the non-clone lock timeout in `run_plan_with_timeout`
    /// — a forced Next / timer must not be lost as superseded.
    LockTimedOut,
}

/// The failed outcome a locked-out cloned draw maps to (retry, timer not
/// consumed as a success).
const CLONED_DRAW_FAILED: PlanOutcome = PlanOutcome {
    cloned_draw: true,
    failed: true,
    still_running: false,
    revision_dropped: false,
    superseded: false,
    pause_superseded: false,
};

/// Runs the planned rotations of different monitors in parallel. Each plan's wait is bounded so
/// a slow display does not delay the others; the rotation itself keeps running in its own task.
async fn execute(
    app: &AppHandle,
    plans: Vec<PlannedRotation>,
    clone_photos: bool,
) -> Vec<(PlannedRotation, PlanOutcome)> {
    if stopped() {
        return Vec::new();
    }
    // Spawn every plan first (they run in parallel), keeping a clone of each plan
    // beside its handle: if a task panics or is cancelled, the `JoinError` carries
    // no plan, so without the clone the rotation would be logged and lost instead
    // of being recorded as a failure for retry/rollback like any other failure.
    let mut handles: Vec<(
        PlannedRotation,
        tokio::task::JoinHandle<(PlannedRotation, PlanOutcome)>,
    )> = Vec::new();
    for plan in plans {
        let app = app.clone();
        let task_plan = plan.clone();
        let handle = tokio::spawn(async move {
            let outcome = run_plan_with_timeout(&app, &task_plan, clone_photos).await;
            (task_plan, outcome)
        });
        handles.push((plan, handle));
    }
    let mut results = Vec::new();
    let mut cloned_photo_draw = false;
    for (fallback_plan, handle) in handles {
        match handle.await {
            Ok((plan, outcome)) => {
                cloned_photo_draw |= outcome.cloned_draw;
                results.push((plan, outcome));
            }
            Err(err) => {
                tracing::warn!(
                    "rotation scheduler: rotation task of {} failed ({err}); recording it as failed for retry",
                    fallback_plan.monitor_id
                );
                results.push((fallback_plan, PLAN_FAILED));
            }
        }
    }
    if cloned_photo_draw && stopped() {
        // Updater shutdown won the race: do not start the cloned draws. The clone
        // plans are reported still-running (neither success nor retry) — the loop
        // is exiting on its next tick anyway.
        for (_, outcome) in &mut results {
            if outcome.cloned_draw {
                outcome.still_running = true;
            }
        }
        return results;
    }
    if cloned_photo_draw {
        // Draw per planned monitor instead of one shared draw: a shared
        // `rotate_photo_next(None)` targets every live Photo API monitor, so
        // a manual rotation of a monitor with no plan this tick would be
        // overwritten, and one plan's manual supersede would cancel the draw
        // for the others after `plan` already reset their timers. Per-monitor
        // draws touch only the planned monitors; each stale plan is skipped
        // individually (superseded outcome, like `execute_plan`'s generation
        // drop) and the others still draw.
        let mut draw_tasks = Vec::new();
        for (index, (plan, outcome)) in results.iter_mut().enumerate() {
            if !outcome.cloned_draw {
                continue;
            }
            // Fail closed when no state is reachable: passing `None` would
            // skip the routed-membership check entirely.
            let Some(manual_current) = app
                .try_state::<AppState>()
                .map(|s| manual_generation_current_for_host(plan, &s.host))
            else {
                *outcome = PLAN_SUPERSEDED;
                continue;
            };
            if !manual_current {
                tracing::debug!(
                    "rotation scheduler: manual rotation superseded the planned cloned photo draw for {}; draw skipped for this monitor",
                    plan.monitor_id
                );
                *outcome = PLAN_SUPERSEDED;
                continue;
            }
            let app2 = app.clone();
            let monitor_id = plan.monitor_id.clone();
            let draw_plan = plan.clone();
            let handle = tokio::spawn(async move {
                let Some(photo) = app2.try_state::<PhotoServiceState>() else {
                    return Err("photo service unavailable".to_string());
                };
                // Recheck under the apply lock, at the point closest to the
                // draw (mirroring `run_plan_with_timeout`/`execute_plan`):
                // the pre-spawn check above cannot see a manual rotation
                // that lands while this task waits for the lock — the manual
                // action itself takes the same lock and (per
                // `note_manual_rotation`'s caller contract) bumps its
                // generation before releasing it, so holding the target lock
                // here means no manual action *on this monitor* can slip
                // between the recheck and the draw. A manual action on the
                // routed span source/sibling takes that entry's lock (taken
                // inside `rotate_photo_for_locked_monitor`, after this
                // recheck), so it can still land in between; the post-draw
                // recheck below catches that case and reports superseded
                // instead of recording a success (mirroring `execute_plan`'s
                // post-install recheck). The wait is bounded like plan execution
                // (`lock_within`, [`LOCK_WAIT_TIMEOUT`]): a monitor stuck in
                // a long manual apply must not park this draw task forever
                // (the detached watcher would wait with it). Timeout =
                // failed outcome (retry), like the non-clone lock timeout
                // in `run_plan_with_timeout`: a busy lock is not a
                // supersede — nobody took this monitor over — so
                // reporting `Superseded` would discard the plan and lose
                // a forced Next / consume its timer as if dropped.
                // `Superseded` = skipped as superseded; the suspended
                // recheck below reports `PauseSuperseded`.
                let Some(_apply) = lock_within(&monitor_id, LOCK_WAIT_TIMEOUT).await else {
                    tracing::warn!(
                        "rotation scheduler: {} stayed busy for {LOCK_WAIT_TIMEOUT:?}; cloned draw will be retried",
                        draw_plan.monitor_id
                    );
                    return Ok(ClonedDrawOutcome::LockTimedOut);
                };
                let Some(manual_current) = app2
                    .try_state::<AppState>()
                    .map(|s| manual_generation_current_for_host(&draw_plan, &s.host))
                else {
                    return Ok(ClonedDrawOutcome::Superseded);
                };
                if !manual_current {
                    tracing::debug!(
                        "rotation scheduler: manual rotation superseded the planned cloned photo draw for {}; draw skipped for this monitor",
                        draw_plan.monitor_id
                    );
                    return Ok(ClonedDrawOutcome::Superseded);
                }
                // Suspended/renderable recheck under the apply lock, like
                // `execute_plan`: a sleep/lock (or pause) landing while
                // this draw waited must not rotate a hidden monitor. A
                // forced user "next" (`Manual`) is exempt for the same
                // reason as in `execute_plan`: `plan` emitted it while
                // paused on purpose and dropping it here would lose a
                // press `controls` already accepted.
                let not_renderable = app2
                    .try_state::<AppState>()
                    .is_some_and(|s| !s.host.monitor_should_render(&monitor_id));
                if !plan_runs_despite_suspended(&draw_plan)
                    && (crate::power::rendering_suspended() || not_renderable)
                {
                    tracing::debug!(
                        "rotation scheduler: {} became suspended or unrenderable; cloned draw skipped for this monitor",
                        draw_plan.monitor_id
                    );
                    // Pause-superseded, not a plain supersede (like
                    // `execute_plan`'s suspended recheck): `plan` consumed
                    // this rotation's timer at emission, so the discard at
                    // outcome time re-marks the monitor overdue instead of
                    // waiting a full interval after unpause.
                    return Ok(ClonedDrawOutcome::PauseSuperseded);
                }
                if stopped() {
                    return Ok(ClonedDrawOutcome::Superseded);
                }
                let current = {
                    let conn = photo.db.lock();
                    crate::db::monitor_sources(&conn).map(|mut s| s.remove(&monitor_id))
                };
                match current {
                    Ok(current)
                        if planned_source_is_current(current.as_ref(), &draw_plan.source) => {}
                    Ok(_) => {
                        tracing::debug!(
                            "rotation scheduler: {} changed source; cloned draw dropped",
                            draw_plan.monitor_id
                        );
                        return Ok(ClonedDrawOutcome::Superseded);
                    }
                    Err(err) => return Err(err.to_string()),
                }
                // `rotate_photo_for_locked_monitor` acquires the routed
                // entry's apply lock itself, after the recheck above: a
                // manual rotation on the routed source/sibling can complete
                // in that window (its generation bump is then visible here).
                // Recheck after the draw, still under this monitor's apply
                // lock, and report superseded rather than a success the
                // caller would record — the brief stale show itself cannot
                // be unwound from here (see `execute_plan`).
                // `mix_favorites = true`, like the non-clone NextPhoto path
                // (`show_photo(..., true)` in `execute_plan`, which this
                // cloned branch replaces): a cloned draw must mix
                // favorites at the same rate, not draw favorites-free.
                match rotate_photo_for_locked_monitor(&app2, &photo, &monitor_id, true).await {
                    Ok(_item) => {
                        let Some(manual_current) = app2
                            .try_state::<AppState>()
                            .map(|s| manual_generation_current_for_host(&draw_plan, &s.host))
                        else {
                            return Ok(ClonedDrawOutcome::Superseded);
                        };
                        if !manual_current {
                            tracing::debug!(
                                "rotation scheduler: manual rotation superseded the planned cloned photo draw for {} while it was drawing; draw reported superseded, not success",
                                draw_plan.monitor_id
                            );
                            return Ok(ClonedDrawOutcome::Superseded);
                        }
                        Ok(ClonedDrawOutcome::Drawn)
                    }
                    Err(err) => Err(err),
                }
            });
            draw_tasks.push((index, plan.clone(), handle));
        }
        // Each draw runs as a detached task on timeout (never cancelled
        // mid-draw, like every per-monitor plan); its failure is fed back to
        // its own plan so that monitor retries instead of being recorded as
        // a success with its timer already reset. The waits share one
        // deadline from the batch spawn: the tasks run in parallel, so
        // giving each sequential await a fresh `PLAN_TIMEOUT` would let
        // later draws run up to N× the budget measured from spawn.
        let deadline = Instant::now() + PLAN_TIMEOUT;
        for (index, plan, mut task) in draw_tasks {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let outcome = match tokio::time::timeout(remaining, &mut task).await {
                Ok(Ok(Ok(ClonedDrawOutcome::Drawn))) => PlanOutcome {
                    cloned_draw: true,
                    failed: false,
                    still_running: false,
                    revision_dropped: false,
                    superseded: false,
                    pause_superseded: false,
                },
                Ok(Ok(Ok(ClonedDrawOutcome::Superseded))) => PLAN_SUPERSEDED,
                Ok(Ok(Ok(ClonedDrawOutcome::PauseSuperseded))) => PLAN_PAUSE_SUPERSEDED,
                // Apply-lock timeout: a retry (failed), not a supersede —
                // see the draw task's lock arm.
                Ok(Ok(Ok(ClonedDrawOutcome::LockTimedOut))) => CLONED_DRAW_FAILED,
                Ok(Ok(Err(err))) => {
                    tracing::warn!(
                        "rotation scheduler: cloned photo rotation for {} failed: {err}",
                        plan.monitor_id
                    );
                    PlanOutcome {
                        cloned_draw: true,
                        failed: true,
                        still_running: false,
                        revision_dropped: false,
                        superseded: false,
                        pause_superseded: false,
                    }
                }
                Ok(Err(err)) => {
                    tracing::warn!(
                        "rotation scheduler: cloned photo rotation for {} failed: {err}",
                        plan.monitor_id
                    );
                    PlanOutcome {
                        cloned_draw: true,
                        failed: true,
                        still_running: false,
                        revision_dropped: false,
                        superseded: false,
                        pause_superseded: false,
                    }
                }
                Err(_) => {
                    tracing::warn!(
                        "rotation scheduler: cloned photo rotation for {} still running after {PLAN_TIMEOUT:?}; its outcome is recorded when it finishes",
                        plan.monitor_id
                    );
                    // Watcher (as in `run_plan_with_timeout`): report the draw's
                    // real outcome to its plan, so a detached failure is retried
                    // instead of dropped.
                    let watcher_plan = plan.clone();
                    tokio::spawn(async move {
                        let outcome = match task.await {
                            Ok(Ok(ClonedDrawOutcome::Drawn)) => PlanOutcome {
                                cloned_draw: true,
                                failed: false,
                                still_running: false,
                                revision_dropped: false,
                                superseded: false,
                                pause_superseded: false,
                            },
                            // Skipped under the apply lock as superseded:
                            // same superseded outcome as the pre-spawn skip;
                            // a suspended skip is pause-superseded, like the
                            // inline arm above.
                            Ok(Ok(ClonedDrawOutcome::Superseded)) => PLAN_SUPERSEDED,
                            Ok(Ok(ClonedDrawOutcome::PauseSuperseded)) => PLAN_PAUSE_SUPERSEDED,
                            Ok(Ok(ClonedDrawOutcome::LockTimedOut)) => CLONED_DRAW_FAILED,
                            Ok(Err(err)) => {
                                tracing::warn!(
                                    "rotation scheduler: detached cloned photo rotation for {} failed: {err}",
                                    watcher_plan.monitor_id
                                );
                                PlanOutcome {
                                    cloned_draw: true,
                                    failed: true,
                                    still_running: false,
                                    revision_dropped: false,
                                    superseded: false,
                                    pause_superseded: false,
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "rotation scheduler: detached cloned photo rotation for {} failed: {err}",
                                    watcher_plan.monitor_id
                                );
                                PlanOutcome {
                                    cloned_draw: true,
                                    failed: true,
                                    still_running: false,
                                    revision_dropped: false,
                                    superseded: false,
                                    pause_superseded: false,
                                }
                            }
                        };
                        queue_detached_outcome(watcher_plan, outcome);
                    });
                    PlanOutcome {
                        cloned_draw: true,
                        failed: false,
                        still_running: true,
                        revision_dropped: false,
                        superseded: false,
                        pause_superseded: false,
                    }
                }
            };
            results[index].1 = outcome;
        }
    }
    results
}

/// Takes the monitor's apply lock (waiting is not part of the rotation's time limit), then runs
/// the rotation in its own task and waits for it at most [`PLAN_TIMEOUT`].
async fn run_plan_with_timeout(
    app: &AppHandle,
    plan: &PlannedRotation,
    clone_photos: bool,
) -> PlanOutcome {
    let id = plan.monitor_id.clone();
    let Some(guard) = lock_within(&id, LOCK_WAIT_TIMEOUT).await else {
        tracing::warn!("rotation scheduler: {id} stayed busy for {LOCK_WAIT_TIMEOUT:?}");
        return PLAN_FAILED;
    };
    if stopped() {
        return PLAN_SUPERSEDED;
    }
    let (app, task_plan) = (app.clone(), plan.clone());
    let watcher_plan = plan.clone();
    let mut task = tokio::spawn(async move {
        let outcome = execute_plan(&app, task_plan, clone_photos).await;
        drop(guard);
        outcome
    });
    // A cloned-photo `NextPhoto` (see `execute_plan`) does no drawing in this
    // task: it only defers the draw to `execute`'s cloned-draw phase. If the
    // pre-checks above outlive the timeout, the timeout outcome must still
    // carry `cloned_draw` so `execute` enters that phase and draws the clone;
    // otherwise the watcher would later queue the deferred cloned outcome as
    // a detached *success* without any draw ever happening (the rotation is
    // silently lost while `position_prev`/timers record it shown). The
    // detached watcher's own outcome is then not queued at all (below):
    // the cloned-draw phase's outcome is the single authoritative recording.
    let cloned_photo = clone_photos
        && plan.action == RotationAction::NextPhoto
        && plan.source == WallpaperSource::PhotoApi;
    match tokio::time::timeout(PLAN_TIMEOUT, &mut task).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(err)) => {
            tracing::warn!("rotation scheduler: rotation of {id} failed: {err}");
            PLAN_FAILED
        }
        Err(_) => {
            tracing::warn!(
                "rotation scheduler: rotation of {id} still running after {PLAN_TIMEOUT:?}; it keeps going and its outcome is recorded when it finishes"
            );
            // Watcher: the rotation is never cancelled, and its eventual result is fed
            // back to the scheduler (retry on failure) instead of being dropped with
            // the JoinHandle. For a cloned-photo plan the drawn outcome is
            // recorded by `execute`'s cloned-draw phase (entered via the
            // `cloned_draw` timeout outcome below), so the watcher's deferred
            // outcome is suppressed as still-running instead of recording a
            // second (hollow success) outcome for the same rotation.
            tokio::spawn(async move {
                let outcome = match task.await {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        tracing::warn!(
                            "rotation scheduler: detached rotation of {} failed: {err}",
                            watcher_plan.monitor_id
                        );
                        PLAN_FAILED
                    }
                };
                // A cloned-photo plan's detached outcome is not queued at
                // all: `execute`'s cloned-draw phase records the single
                // authoritative outcome for it (entered via the
                // `cloned_draw` still-running outcome above). Queueing the
                // suppressed still-running outcome used to be a no-op in
                // `note_outcome`, but it would now re-arm the detached
                // in-flight tracking the draw phase's real outcome already
                // cleared.
                if !cloned_photo {
                    queue_detached_outcome(watcher_plan, outcome);
                }
            });
            if cloned_photo {
                PlanOutcome {
                    cloned_draw: true,
                    still_running: true,
                    ..PlanOutcome::default()
                }
            } else {
                PLAN_STILL_RUNNING
            }
        }
    }
}

/// Takes the monitor's apply lock, giving up after `limit`.
async fn lock_within(id: &str, limit: Duration) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    tokio::time::timeout(limit, lock_monitor_apply(id))
        .await
        .ok()
}

/// How a bounded wait for a spawned rotation ended. (Test-only now: production waits
/// inline so a timeout can hand the task to a detached-outcome watcher.)
#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
enum Bounded<T> {
    Done(T),
    /// The task panicked or was cancelled.
    Failed,
    /// The limit passed; the task keeps running.
    StillRunning,
}

/// Waits for a spawned rotation at most `limit`. On timeout the task is left running (never
/// cancelled midway) and [`Bounded::StillRunning`] is returned.
#[cfg(test)]
async fn wait_bounded<T>(
    id: &str,
    limit: Duration,
    mut task: tokio::task::JoinHandle<T>,
) -> Bounded<T> {
    match tokio::time::timeout(limit, &mut task).await {
        Ok(Ok(value)) => Bounded::Done(value),
        Ok(Err(err)) => {
            tracing::warn!("rotation scheduler: rotation of {id} failed: {err}");
            Bounded::Failed
        }
        Err(_) => {
            tracing::warn!(
                "rotation scheduler: rotation of {id} still running after {limit:?}; it keeps going"
            );
            Bounded::StillRunning
        }
    }
}

/// Whether `plan` executes despite the monitor having become
/// suspended/unrenderable since emission: forced user "next" presses
/// (`RotationTrigger::Manual`, including their retries), launch /
/// reconnect restores (a `Restore` action, or a resumed launch plan),
/// and reconnect re-emissions of a pending photo-draw retry
/// (`photo_draw_retry`): that retry was consumed from `retries` at plan
/// time, so a suspended drop would discard its failure bookkeeping and
/// lose the draw forever — at interval 0 nothing replans it.
/// Their pending flags/retries were cleared at plan time, so the
/// execute-time/suspended rechecks must not drop them (see
/// `execute_plan`). Normal timer/wake advances return `false` and defer.
fn plan_runs_despite_suspended(plan: &PlannedRotation) -> bool {
    plan.trigger == RotationTrigger::Manual
        || plan.action == RotationAction::Restore
        || plan.photo_draw_retry
        || (plan.trigger == RotationTrigger::AppLaunch && plan.resumed)
}

/// Runs one rotation; the caller holds the monitor's apply lock.
async fn execute_plan(app: &AppHandle, p: PlannedRotation, clone_photos: bool) -> PlanOutcome {
    if stopped() {
        return PLAN_SUPERSEDED;
    }
    let (Some(state), Some(photo)) = (
        app.try_state::<AppState>(),
        app.try_state::<PhotoServiceState>(),
    ) else {
        return PLAN_FAILED;
    };
    let (state, photo) = (&*state, &*photo);
    tracing::debug!(
        "rotation scheduler: {} {:?} -> {:?}",
        p.monitor_id,
        p.trigger,
        p.action
    );
    let id = p.monitor_id.as_str();
    // A rotation planned from an older snapshot is dropped if the user changed the monitor's
    // source in the meantime.
    let current = {
        let conn = state.db.lock();
        crate::db::monitor_sources(&conn).map(|mut s| s.remove(id))
    };
    match current {
        Ok(current) if planned_source_is_current(current.as_ref(), &p.source) => {}
        Ok(_) => {
            tracing::debug!("rotation scheduler: {id} changed source; rotation dropped");
            return PLAN_SUPERSEDED;
        }
        Err(err) => {
            tracing::warn!("rotation scheduler: cannot re-read the source of {id}: {err}");
            return PLAN_FAILED;
        }
    }
    // Same-source manual re-apply: the persisted source is unchanged, so the check
    // above passes, but a manual rotation/apply landed after this plan was emitted
    // (its generation bumped) and this rotation would overwrite the user's action.
    // The routed-entry comparison also catches a manual bump on the span
    // source/sibling this plan would show through, whose own generation the
    // plan monitor's stamp cannot see.
    if !manual_generation_current_for_host(&p, &state.host) {
        tracing::debug!(
            "rotation scheduler: {id} was manually rotated since this rotation was planned; rotation dropped"
        );
        return PLAN_SUPERSEDED;
    }
    // The playlist was edited after this plan's snapshot (its revision moved):
    // the planned index/item may no longer be the slot the edited playlist has
    // there, and the source/generation checks above cannot see the edit (the
    // source still names the same playlist). Drop it as revision-dropped:
    // the retry replans from the edited playlist with `position_prev`
    // kept, and the deferred advanced index is never persisted (see
    // `note_outcome` / `take_persistable_position_changes`).
    if !playlist_revision_current(&p) {
        tracing::debug!(
            "rotation scheduler: playlist edited since {id}'s rotation was planned; rotation dropped"
        );
        return PLAN_REVISION_DROPPED;
    }
    // Suspended/renderable recheck at execution time: plans are emitted
    // only for renderable, unsuspended monitors, but a sleep/lock (or a
    // user pause) landing between the tick snapshot, the playable-ids
    // hashing and this plan's apply-lock wait must not let the rotation
    // execute against a hidden/paused monitor. Dropped as superseded
    // (advance discarded, replanned from the displayed base on resume),
    // never confirmed or retried as a failure.
    //
    // Restore and forced-Next plans are exempt: `plan` emits them while
    // paused/suspended on purpose (a paused-at-launch restore, a "next"
    // press accepted by `controls`), and their pending flags were already
    // cleared at plan time (`restore_pending`/`wake_pending`), so dropping
    // them here would lose them for good — a paused-at-launch monitor
    // would never install on unpause (blank until the next due rotation,
    // forever at interval 0), and a forced Next pressed while paused
    // would vanish after `controls` accepted it. They are user/launcher
    // intent, so they execute despite the suspension; only normal timer /
    // wake rotations defer.
    if !plan_runs_despite_suspended(&p)
        && (crate::power::rendering_suspended() || !state.host.monitor_should_render(id))
    {
        tracing::debug!(
            "rotation scheduler: {id} became suspended or unrenderable since this rotation was planned; rotation dropped"
        );
        // Pause-superseded, not a plain supersede: `plan` consumed this
        // rotation's timer at emission, so the discard at outcome time
        // re-marks the monitor overdue (see `discard_superseded_advance`)
        // instead of waiting a full interval after unpause.
        return PLAN_PAUSE_SUPERSEDED;
    }
    if stopped() {
        return PLAN_SUPERSEDED;
    }
    let mut cloned_photo_draw = false;
    let res = match &p.action {
        RotationAction::Restore => match &p.source {
            // Unassigned monitors stay unassigned (no DB write).
            WallpaperSource::PhotoApi => show_photo(app, state, photo, id, false).await,
            other => apply_source(app, state, photo, id, other).await,
        },
        RotationAction::NextPhoto if clone_photos && p.source == WallpaperSource::PhotoApi => {
            cloned_photo_draw = true;
            Ok(())
        }
        RotationAction::NextPhoto => show_photo(app, state, photo, id, true).await,
        RotationAction::ShowPlaylistItem {
            playlist_id, item, ..
        } => {
            // A resumed item (reconnect/hotplug/launch restore) re-shows the persisted
            // photo; only an advancing rotation draws a new one.
            show_playlist_item(app, state, photo, id, playlist_id, item, !p.resumed).await
        }
    };
    let failed = res.is_err();
    if let Err(err) = &res {
        tracing::warn!(
            "rotation scheduler: {:?} rotation of {id} failed: {err}",
            p.trigger
        );
    }
    // Revalidate after the show, still under the apply lock: a playlist
    // edit (`playlist_save`, a wallpaper scrub) takes only the DB lock, and
    // a manual action on a routed sibling takes that sibling's apply lock
    // (not this monitor's), so either can land between the pre-show checks
    // above and the install completing. Reporting success then would
    // confirm (clear `position_prev`, persist deferred) an index the edited
    // playlist may no longer hold that item at, or overwrite a manual
    // action that superseded this plan during the install. Report
    // revision-dropped for both instead: the (immediate) retry replans with
    // the rollback base kept and the deferred index unpersisted — and the
    // next tick's manual handling clears that retry when the superseding
    // note is for this monitor, its routed source, or a sibling. (The
    // brief stale show itself cannot be unwound from here; the retry /
    // manual state immediately replaces it.)
    if !failed && !manual_generation_current_for_host(&p, &state.host) {
        tracing::debug!(
            "rotation scheduler: manual rotation superseded {id}'s rotation while it was installing; reported revision-dropped for replan"
        );
        return PLAN_REVISION_DROPPED;
    }
    if !failed && !playlist_revision_current(&p) {
        tracing::debug!(
            "rotation scheduler: playlist edited while {id}'s rotation was installing; reported revision-dropped for replan"
        );
        return PLAN_REVISION_DROPPED;
    }
    PlanOutcome {
        cloned_draw: cloned_photo_draw,
        failed,
        still_running: false,
        revision_dropped: false,
        superseded: false,
        pause_superseded: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes the tests that share the global `MANUAL_NOTES` /
    /// generation / live-restart / playlist-revision statics: each of them
    /// drains the queue or re-mirrors those statics, so two running in
    /// parallel would steal each other's notes or stale each other's
    /// stamped plans. Taken by every synchronous test that calls `plan`.
    static MANUAL_NOTES_TEST_LOCK: Mutex<()> = parking_lot::const_mutex(());

    #[tokio::test]
    async fn a_stuck_plan_times_out_without_blocking_the_others() {
        let stuck = wait_bounded(
            "a",
            Duration::from_millis(20),
            tokio::spawn(std::future::pending::<bool>()),
        );
        let quick = wait_bounded("b", Duration::from_secs(5), tokio::spawn(async { true }));
        let (stuck, quick) = tokio::join!(stuck, quick);
        assert_eq!(stuck, Bounded::StillRunning);
        assert_eq!(quick, Bounded::Done(true));
    }

    #[test]
    fn a_rotation_still_running_is_not_retried() {
        let t0 = Instant::now();
        let mut s = RotationScheduler::new(0);
        note_outcome(&mut s, photo_plan("m"), PLAN_STILL_RUNNING, t0, true);
        assert!(s.retries.is_empty());
        assert!(s.failures.is_empty());
        note_outcome(&mut s, photo_plan("m"), PLAN_FAILED, t0, true);
        assert_eq!(s.retries.len(), 1);
    }

    #[tokio::test]
    async fn a_busy_monitor_is_given_up_after_the_lock_wait_only() {
        let held = lock_monitor_apply("LOCKWAIT-A").await;
        let started = Instant::now();
        assert!(lock_within("LOCKWAIT-A", Duration::from_millis(30))
            .await
            .is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(lock_within("LOCKWAIT-B", Duration::from_millis(30))
            .await
            .is_some());
        drop(held);
        assert!(lock_within("LOCKWAIT-A", Duration::from_millis(30))
            .await
            .is_some());
        assert!(LOCK_WAIT_TIMEOUT <= Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_timed_out_rotation_is_not_cancelled() {
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&done);
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            flag.store(true, Ordering::SeqCst);
        });
        assert_eq!(
            wait_bounded("a", Duration::from_millis(10), task).await,
            Bounded::StillRunning
        );
        assert!(!done.load(Ordering::SeqCst));
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(done.load(Ordering::SeqCst), "the rotation ran to the end");
    }

    fn retry_tick(id: &str) -> MonitorTick {
        MonitorTick {
            monitor_id: id.into(),
            source: WallpaperSource::PhotoApi,
            interval_secs: 0,
            renderable: true,
            playlist: None,
        }
    }

    fn photo_plan(id: &str) -> PlannedRotation {
        PlannedRotation {
            monitor_id: id.into(),
            source: WallpaperSource::PhotoApi,
            trigger: RotationTrigger::Timer,
            action: RotationAction::NextPhoto,
            resumed: false,
            photo_draw_retry: false,
            seq: 0,
            manual_generation: 0,
            manual_global_generation: 0,
            manual_routed_generations: Vec::new(),
            playlist_revision: 0,
        }
    }

    #[test]
    fn a_failed_rotation_is_planned_again_after_the_delay() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let mut s = RotationScheduler::new(0);
        // Nonzero interval: a due timer retry under "Never" (0) is skipped
        // instead (see `due_retry_is_skipped_when_interval_turns_never`).
        let mut tick = retry_tick("m");
        tick.interval_secs = 60;
        let monitors = [tick];
        assert_eq!(s.plan(t0, &monitors, 0, false).len(), 1, "launch restore");
        s.note_failed(photo_plan("m"), t0);
        assert_eq!(s.next_wake(), Some(t0 + RETRY_DELAY));
        assert!(s
            .plan(t0 + Duration::from_secs(1), &monitors, 0, false)
            .is_empty());
        let retried = s.plan(t0 + RETRY_DELAY, &monitors, 0, false);
        assert_eq!(retried.len(), 1);
        assert_eq!(retried[0].monitor_id, "m");
        assert_eq!(retried[0].action, RotationAction::NextPhoto);
        assert!(retried[0].seq > 0, "retry emission is generation-stamped");
        assert!(s.plan(t0 + RETRY_DELAY * 2, &monitors, 0, false).is_empty());
    }

    #[test]
    fn retries_stop_after_the_limit_and_when_the_source_changes() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let mut s = RotationScheduler::new(0);
        for _ in 0..=MAX_RETRIES {
            s.note_failed(photo_plan("m"), t0);
        }
        assert!(s.retries.is_empty(), "gave up after {MAX_RETRIES} retries");

        s.note_failed(photo_plan("m"), t0);
        let other = MonitorTick {
            source: WallpaperSource::Workshop {
                wallpaper_id: "1".into(),
            },
            ..retry_tick("m")
        };
        s.plan(t0, std::slice::from_ref(&other), 0, false);
        assert!(s
            .plan(t0 + RETRY_DELAY, std::slice::from_ref(&other), 0, false)
            .is_empty());
        assert!(s.retries.is_empty());
    }

    fn ws(id: &str) -> PlaylistItem {
        PlaylistItem::Workshop {
            wallpaper_id: id.into(),
        }
    }

    fn playlist(mode: PlaylistMode, items: Vec<PlaylistItem>) -> Playlist {
        Playlist {
            playlist_id: "p1".into(),
            name: "P".into(),
            mode,
            interval_seconds: 60,
            items,
            transition: None,
        }
    }

    fn photo_tick(id: &str, interval: u64) -> MonitorTick {
        MonitorTick {
            monitor_id: id.into(),
            source: WallpaperSource::PhotoApi,
            interval_secs: interval,
            renderable: true,
            playlist: None,
        }
    }

    fn playlist_tick(id: &str, p: &Playlist) -> MonitorTick {
        MonitorTick {
            monitor_id: id.into(),
            source: WallpaperSource::Playlist {
                playlist_id: p.playlist_id.clone(),
            },
            interval_secs: p.interval_seconds,
            renderable: true,
            playlist: Some(p.clone()),
        }
    }

    fn secs(t0: Instant, s: u64) -> Instant {
        t0 + Duration::from_secs(s)
    }

    fn summary(plans: &[PlannedRotation]) -> Vec<(String, RotationTrigger, RotationAction)> {
        plans
            .iter()
            .map(|p| (p.monitor_id.clone(), p.trigger, p.action.clone()))
            .collect()
    }

    #[test]
    fn next_due_treats_zero_as_never() {
        let t0 = Instant::now();
        assert_eq!(next_due(t0, t0, 0), None);
        assert!(!is_due(secs(t0, 1_000_000), t0, 0));
        assert_eq!(next_due(t0, t0, 60), Some(secs(t0, 60)));
        assert!(!is_due(secs(t0, 59), t0, 60));
        assert!(is_due(secs(t0, 60), t0, 60));
        // Overdue (e.g. after sleep) is due "now", not in the past.
        assert_eq!(next_due(secs(t0, 500), t0, 60), Some(secs(t0, 500)));
        assert_eq!(next_due(t0, t0, u64::MAX), None, "overflow never fires");
    }

    #[test]
    fn playlist_cycling_per_mode() {
        let items = vec![
            PlaylistItem::PhotoApiDraw,
            ws("a"),
            PlaylistItem::PhotoApiDraw,
            ws("b"),
        ];
        let mixed = playlist(PlaylistMode::Mixed, items.clone());
        assert_eq!(next_playlist_index(&mixed, 0), 1);
        assert_eq!(next_playlist_index(&mixed, 3), 0);
        assert_eq!(next_playlist_index(&mixed, 9), 2, "stale index wraps");

        let photos = playlist(PlaylistMode::PhotosOnly, items.clone());
        assert_eq!(next_playlist_index(&photos, 0), 2);
        assert_eq!(next_playlist_index(&photos, 2), 0);

        let workshop = playlist(PlaylistMode::WorkshopOnly, items);
        assert_eq!(next_playlist_index(&workshop, 0), 1);
        assert_eq!(next_playlist_index(&workshop, 1), 3);
        assert_eq!(next_playlist_index(&workshop, 3), 1);
        assert_eq!(first_playlist_index(&workshop), Some(1));
        assert_eq!(first_playlist_index(&photos), Some(0));
    }

    #[test]
    fn playlist_cycling_empty_single_and_nothing_allowed() {
        let empty = playlist(PlaylistMode::Mixed, vec![]);
        assert_eq!(next_playlist_index(&empty, 0), 0);
        assert_eq!(next_playlist_index(&empty, 5), 0);
        assert_eq!(first_playlist_index(&empty), None);

        let single = playlist(PlaylistMode::Mixed, vec![ws("a")]);
        assert_eq!(next_playlist_index(&single, 0), 0);

        let none_allowed = playlist(PlaylistMode::PhotosOnly, vec![ws("a"), ws("b")]);
        assert_eq!(next_playlist_index(&none_allowed, 1), 1);
        assert!(!playlist_item_allowed(
            none_allowed.mode,
            &none_allowed.items[1]
        ));
        assert_eq!(first_playlist_index(&none_allowed), None);
    }

    #[test]
    fn per_monitor_interval_selection() {
        let p = playlist(PlaylistMode::Mixed, vec![ws("a")]);
        assert_eq!(
            monitor_interval_secs(&WallpaperSource::PhotoApi, 300, None),
            300
        );
        assert_eq!(
            monitor_interval_secs(&WallpaperSource::PhotoApi, 0, None),
            0
        );
        // Photo API displays never rotate faster than every 5 minutes...
        assert_eq!(
            monitor_interval_secs(&WallpaperSource::PhotoApi, 10, None),
            300
        );
        let pl = WallpaperSource::Playlist {
            playlist_id: "p1".into(),
        };
        assert_eq!(monitor_interval_secs(&pl, 300, Some(&p)), 60);
        // ...while playlists keep their own (10 s minimum) timer.
        let mut fast = p.clone();
        fast.interval_seconds = 10;
        assert_eq!(monitor_interval_secs(&pl, 300, Some(&fast)), 10);
        assert_eq!(monitor_interval_secs(&pl, 300, None), 0, "deleted playlist");
        let w = WallpaperSource::Workshop {
            wallpaper_id: "w".into(),
        };
        assert_eq!(monitor_interval_secs(&w, 300, None), 0);

        let mut assigned = HashMap::new();
        assigned.insert("B".to_string(), pl.clone());
        assigned.insert("C".to_string(), w);
        let ticks = build_monitor_ticks(
            &["A".to_string(), "B".to_string()],
            &assigned,
            std::slice::from_ref(&p),
            300,
            |id| id != "B",
        );
        let view: Vec<(&str, u64, bool, bool)> = ticks
            .iter()
            .map(|t| {
                (
                    t.monitor_id.as_str(),
                    t.interval_secs,
                    t.renderable,
                    t.playlist.is_some(),
                )
            })
            .collect();
        assert_eq!(
            view,
            [("A", 300, true, false), ("B", 60, false, true)],
            "C is assigned but not connected"
        );
        assert_eq!(
            ticks[0].source,
            WallpaperSource::PhotoApi,
            "unassigned = photo"
        );
    }

    #[test]
    fn disconnected_monitors_are_skipped_and_restored_on_reconnect() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let mut assigned = HashMap::new();
        assigned.insert(
            "EXT".to_string(),
            WallpaperSource::Workshop {
                wallpaper_id: "web".into(),
            },
        );
        assigned.insert("LAPTOP".to_string(), WallpaperSource::PhotoApi);
        let ticks = |live: &[&str]| {
            let live: Vec<String> = live.iter().map(|s| s.to_string()).collect();
            build_monitor_ticks(&live, &assigned, &[], 60, |_| true)
        };
        let mut s = RotationScheduler::new(0);

        // The monitor list is not known on the first tick: launch rotation is kept.
        assert!(s.plan(t0, &ticks(&[]), 0, false).is_empty());
        // Launch with the external display unplugged: only the laptop rotates.
        let plans = s.plan(secs(t0, 1), &ticks(&["LAPTOP"]), 0, false);
        assert_eq!(
            summary(&plans),
            vec![(
                "LAPTOP".into(),
                RotationTrigger::AppLaunch,
                RotationAction::NextPhoto
            )]
        );
        // Plugging it in restores its Web wallpaper.
        let plans = s.plan(secs(t0, 2), &ticks(&["EXT", "LAPTOP"]), 0, false);
        assert_eq!(
            summary(&plans),
            vec![(
                "EXT".into(),
                RotationTrigger::AppLaunch,
                RotationAction::Restore
            )]
        );
        // Unplugged again: nothing is planned for it, and the photo monitor keeps its timer.
        assert!(s
            .plan(secs(t0, 30), &ticks(&["LAPTOP"]), 0, false)
            .is_empty());
        // Non-empty leg (an `.all()` over empty plans passes vacuously):
        // the photo timer (settings 60 s floored to the 300 s photo
        // minimum, armed by the t+1 launch rotation) fires exactly once
        // across the t+301/t+302 boundary probes.
        let plans301 = s.plan(secs(t0, 301), &ticks(&["LAPTOP"]), 0, false);
        let plans302 = s.plan(secs(t0, 302), &ticks(&["LAPTOP"]), 0, false);
        assert_eq!(
            plans301.len() + plans302.len(),
            1,
            "LAPTOP timer must plan exactly one rotation"
        );
        let plans: Vec<_> = plans301.iter().chain(plans302.iter()).collect();
        assert!(plans.iter().any(|p| p.monitor_id == "LAPTOP"));
        assert!(plans.iter().all(|p| p.monitor_id == "LAPTOP"));

        // Quick replug between two monitor refreshes: the bridge closed the window and asked
        // the scheduler to forget the monitor, so it is restored even though it never left
        // the scheduler's live list.
        s.plan(secs(t0, 303), &ticks(&["EXT", "LAPTOP"]), 0, false);
        assert!(s
            .plan(secs(t0, 304), &ticks(&["EXT", "LAPTOP"]), 0, false)
            .is_empty());
        s.mark_disconnected("EXT");
        let plans = s.plan(secs(t0, 305), &ticks(&["EXT", "LAPTOP"]), 0, false);
        assert_eq!(
            summary(&plans),
            vec![(
                "EXT".into(),
                RotationTrigger::AppLaunch,
                RotationAction::Restore
            )]
        );
        note_monitor_disconnected("EXT");
        assert!(take_disconnected().contains(&"EXT".to_string()));
    }

    #[test]
    fn reconnect_resumes_playlist_position_instead_of_starting_over() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("EXT", &p)];
        let mut scheduler = RotationScheduler::new(0);
        scheduler.plan(t0, &ticks, 0, false);
        scheduler.plan(secs(t0, 60), &ticks, 0, false);
        assert_eq!(scheduler.playlist_index("EXT"), Some(2));
        scheduler.plan(secs(t0, 61), &[], 0, false);
        let plans = scheduler.plan(secs(t0, 120), &ticks, 0, false);
        assert!(
            matches!(&plans[0].action, RotationAction::ShowPlaylistItem { index: 2, item, .. } if item == &ws("c"))
        );
        assert!(scheduler.plan(secs(t0, 121), &ticks, 0, false).is_empty());
        scheduler.mark_disconnected("EXT");
        assert!(matches!(
            scheduler.plan(secs(t0, 122), &ticks, 0, false)[0].action,
            RotationAction::ShowPlaylistItem { index: 2, .. }
        ));
    }

    #[test]
    fn launch_rotates_rotating_monitors_and_restores_the_rest() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(
            PlaylistMode::Mixed,
            vec![ws("a"), PlaylistItem::PhotoApiDraw],
        );
        let mut paused = photo_tick("D", 60);
        paused.renderable = false;
        let monitors = vec![
            photo_tick("A", 60),
            playlist_tick("B", &p),
            MonitorTick {
                monitor_id: "C".into(),
                source: WallpaperSource::Workshop {
                    wallpaper_id: "w".into(),
                },
                interval_secs: 0,
                renderable: true,
                playlist: None,
            },
            paused,
            photo_tick("E", 0),
        ];
        let mut s = RotationScheduler::new(0);
        let plans = s.plan(t0, &monitors, 0, false);
        assert!(plans
            .iter()
            .all(|p| p.trigger == RotationTrigger::AppLaunch));
        assert_eq!(
            plans.iter().map(|p| p.action.clone()).collect::<Vec<_>>(),
            vec![
                RotationAction::NextPhoto,
                RotationAction::ShowPlaylistItem {
                    playlist_id: "p1".into(),
                    index: 1,
                    item: PlaylistItem::PhotoApiDraw
                },
                RotationAction::Restore,
                RotationAction::Restore,
                RotationAction::Restore,
            ]
        );
        assert_eq!(s.playlist_index("B"), Some(1));
        // Nothing else happens until an interval elapses.
        assert!(s.plan(secs(t0, 1), &monitors, 0, false).is_empty());
    }

    #[test]
    fn timer_rotation_skips_paused_monitors_until_visible() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(
            PlaylistMode::WorkshopOnly,
            vec![ws("a"), PlaylistItem::PhotoApiDraw, ws("b")],
        );
        let mut monitors = vec![photo_tick("A", 30), playlist_tick("B", &p)];
        let mut s = RotationScheduler::new(0);
        s.plan(t0, &monitors, 0, false);
        assert_eq!(s.playlist_index("B"), Some(2), "launch advanced 0 -> 2");

        assert!(s.plan(secs(t0, 29), &monitors, 0, false).is_empty());
        let plans = s.plan(secs(t0, 30), &monitors, 0, false);
        assert_eq!(
            summary(&plans),
            vec![(
                "A".into(),
                RotationTrigger::Timer,
                RotationAction::NextPhoto
            )]
        );

        // B's 60 s interval elapses while it is paused: no rotation...
        monitors[1].renderable = false;
        assert!(s
            .plan(secs(t0, 61), &monitors, 0, false)
            .iter()
            .all(|p| p.monitor_id != "B"));
        // ...until it renders again; WorkshopOnly skips the photo draw.
        monitors[1].renderable = true;
        let plans = s.plan(secs(t0, 62), &monitors, 0, false);
        assert_eq!(
            summary(&plans),
            vec![(
                "B".into(),
                RotationTrigger::Timer,
                RotationAction::ShowPlaylistItem {
                    playlist_id: "p1".into(),
                    index: 0,
                    item: ws("a")
                }
            )]
        );
    }

    #[test]
    fn wake_rotates_once_when_visible_and_never_with_interval_zero() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let mut monitors = vec![photo_tick("A", 3600), photo_tick("B", 0)];
        let mut s = RotationScheduler::new(7);
        s.plan(t0, &monitors, 7, false);

        // Wake is seen while A is still reported paused (Smart Pause lags 250 ms).
        monitors[0].renderable = false;
        assert!(s.plan(secs(t0, 5), &monitors, 8, false).is_empty());
        monitors[0].renderable = true;
        let plans = s.plan(secs(t0, 6), &monitors, 8, false);
        assert_eq!(
            summary(&plans),
            vec![(
                "A".into(),
                RotationTrigger::DisplayWake,
                RotationAction::NextPhoto
            )]
        );
        assert!(s.plan(secs(t0, 7), &monitors, 8, false).is_empty());
    }

    #[test]
    fn manual_rotation_and_source_changes_restart_timers() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let mut monitors = vec![photo_tick("A", 60), playlist_tick("B", &p)];
        let mut s = RotationScheduler::new(0);
        s.plan(t0, &monitors, 0, false);
        assert_eq!(s.playlist_index("B"), Some(1));

        // photo_rotate_next without monitorId at t0+50 resets only photo monitors.
        s.note_manual(ManualNote {
            monitor_id: None,
            restart_playlist: false,
        });
        assert!(s.plan(secs(t0, 50), &monitors, 0, false).is_empty());
        let plans = s.plan(secs(t0, 60), &monitors, 0, false);
        assert_eq!(
            summary(&plans),
            vec![(
                "B".into(),
                RotationTrigger::Timer,
                RotationAction::ShowPlaylistItem {
                    playlist_id: "p1".into(),
                    index: 2,
                    item: ws("c")
                }
            )]
        );
        assert!(s.plan(secs(t0, 109), &monitors, 0, false).is_empty());

        // Re-applying the same playlist restarts its position.
        s.note_manual(ManualNote {
            monitor_id: Some("B".into()),
            restart_playlist: true,
        });
        s.plan(secs(t0, 110), &monitors, 0, false);
        assert_eq!(s.playlist_index("B"), Some(0));

        // Switching A to a single Workshop wallpaper: shown by the command, never rotated.
        monitors[0] = MonitorTick {
            monitor_id: "A".into(),
            source: WallpaperSource::Workshop {
                wallpaper_id: "w".into(),
            },
            interval_secs: 0,
            renderable: true,
            playlist: None,
        };
        assert!(s.plan(secs(t0, 111), &monitors, 0, false).is_empty());
        // Existential, not vacuous: B's long-elapsed timer must actually
        // produce a plan at t+100000, and A (single workshop wallpaper,
        // shown by the command) must never be among them.
        let plans = s.plan(secs(t0, 100_000), &monitors, 1, false);
        assert!(!plans.is_empty(), "B's elapsed timer must plan at t+100000");
        assert!(
            plans.iter().any(|p| p.monitor_id == "B"),
            "expected a plan for B at t+100000, got {plans:?}"
        );
        assert!(plans.iter().all(|p| p.monitor_id != "A"));
    }

    #[test]
    fn single_item_and_hotplug_behaviour() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let single = playlist(PlaylistMode::Mixed, vec![ws("only")]);
        let photo_single = Playlist {
            playlist_id: "p2".into(),
            ..playlist(PlaylistMode::Mixed, vec![PlaylistItem::PhotoApiDraw])
        };
        let mut monitors = vec![
            playlist_tick("A", &single),
            playlist_tick("B", &photo_single),
        ];
        let mut s = RotationScheduler::new(0);
        let launch = s.plan(t0, &monitors, 0, false);
        assert_eq!(launch.len(), 2, "launch always shows something");
        // Timer: the single Workshop item has nothing new; a single photo draw draws again.
        let plans = s.plan(secs(t0, 60), &monitors, 0, false);
        assert_eq!(
            summary(&plans),
            vec![(
                "B".into(),
                RotationTrigger::Timer,
                RotationAction::ShowPlaylistItem {
                    playlist_id: "p2".into(),
                    index: 0,
                    item: PlaylistItem::PhotoApiDraw
                }
            )]
        );

        // A monitor plugged in later is restored, not rotated.
        monitors.push(photo_tick("C", 60));
        let plans = s.plan(secs(t0, 61), &monitors, 0, false);
        assert_eq!(
            summary(&plans),
            vec![(
                "C".into(),
                RotationTrigger::AppLaunch,
                RotationAction::Restore
            )]
        );
    }

    #[test]
    fn clone_mode_restarts_only_planned_photo_timers() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let monitors = vec![photo_tick("A", 60), photo_tick("B", 60)];
        let mut s = RotationScheduler::new(0);
        s.plan(t0, &monitors, 0, true);
        s.note_manual(ManualNote {
            monitor_id: Some("B".into()),
            restart_playlist: false,
        });
        s.plan(secs(t0, 30), &monitors, 0, true);
        // A is due at 60; B (manually rotated at 30) has no plan at 60, and the
        // per-monitor cloned draw only touches planned monitors, so B's timer
        // is not restarted by A's draw.
        let plans = s.plan(secs(t0, 60), &monitors, 0, true);
        assert_eq!(
            summary(&plans),
            vec![(
                "A".into(),
                RotationTrigger::Timer,
                RotationAction::NextPhoto
            )]
        );
        // B therefore still fires at its own due time (+90), restarting only itself.
        let plans = s.plan(secs(t0, 90), &monitors, 0, true);
        assert_eq!(
            summary(&plans),
            vec![(
                "B".into(),
                RotationTrigger::Timer,
                RotationAction::NextPhoto
            )]
        );
        assert_eq!(s.plan(secs(t0, 120), &monitors, 0, true).len(), 1);
    }

    #[test]
    fn planned_rotations_need_the_same_persisted_source() {
        let pl = WallpaperSource::Playlist {
            playlist_id: "p1".into(),
        };
        let ws = WallpaperSource::Workshop {
            wallpaper_id: "w".into(),
        };
        assert!(planned_source_is_current(Some(&pl), &pl));
        assert!(planned_source_is_current(None, &WallpaperSource::PhotoApi));
        // The user applied a Workshop wallpaper while a playlist rotation was in flight.
        assert!(!planned_source_is_current(Some(&ws), &pl));
        assert!(!planned_source_is_current(None, &pl));
    }

    #[tokio::test]
    async fn multi_monitor_applies_lock_unique_ids_in_stable_order() {
        use crate::commands::monitor::lock_monitor_applies;
        let guards = lock_monitor_applies(["CLONE-B", "CLONE-A", "CLONE-B"]).await;
        assert_eq!(guards.len(), 2);
        let pending = tokio::spawn(async { lock_monitor_applies(["CLONE-A", "CLONE-B"]).await });
        tokio::task::yield_now().await;
        assert!(!pending.is_finished());
        drop(guards);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), pending)
                .await
                .unwrap()
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn monitor_applies_are_serialized_per_monitor() {
        let a = lock_monitor_apply("SERIAL-A").await;
        // Another monitor is independent.
        let b =
            tokio::time::timeout(Duration::from_millis(200), lock_monitor_apply("SERIAL-B")).await;
        assert!(b.is_ok());
        // The same monitor waits until the first apply finished.
        let blocked =
            tokio::time::timeout(Duration::from_millis(50), lock_monitor_apply("SERIAL-A")).await;
        assert!(blocked.is_err());
        drop(a);
        let again =
            tokio::time::timeout(Duration::from_millis(200), lock_monitor_apply("SERIAL-A")).await;
        assert!(again.is_ok());
    }

    #[test]
    fn manual_notes_are_bounded() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let _ = take_manual_notes();
        // Distinct monitors: each incoming note evicts the oldest
        // *other*-monitor note, keeping the queue bounded. (A flood for
        // one monitor instead grows past the cap — same-monitor and
        // global-relevant notes are never evicted; see
        // `manual_note_eviction_reverts_the_evicted_generation_bump`.)
        for i in 0..(MAX_PENDING_MANUAL_NOTES + 10) {
            note_manual_rotation(Some(&format!("BOUND-X-{i}")), false);
        }
        assert_eq!(take_manual_notes().len(), MAX_PENDING_MANUAL_NOTES);
    }

    #[test]
    fn requested_next_advances_a_playlist_even_when_paused_or_manual_only() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let mut tick = playlist_tick("A", &p);
        let t0 = Instant::now();
        let mut s = RotationScheduler::new(0);
        // The launch tick rotates to item 1.
        s.plan(t0, std::slice::from_ref(&tick), 0, false);
        tick.interval_secs = 0;
        tick.renderable = false;
        assert!(s
            .plan(secs(t0, 5), std::slice::from_ref(&tick), 0, false)
            .is_empty());
        s.note_force_next("A");
        let plans = s.plan(secs(t0, 6), std::slice::from_ref(&tick), 0, false);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].trigger, RotationTrigger::Manual);
        assert!(matches!(
            plans[0].action,
            RotationAction::ShowPlaylistItem { index: 2, .. }
        ));
        assert!(s
            .plan(secs(t0, 7), std::slice::from_ref(&tick), 0, false)
            .is_empty());
    }

    #[test]
    fn forced_next_requests_are_bounded() {
        // Under the shared manual-notes lock (like the other draining
        // tests) with a pre-drain, so no concurrent tick drain can
        // shrink the queue between the flood and the exact-cap assert.
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let _ = take_forced_next();
        for _ in 0..(MAX_PENDING_MANUAL_NOTES + 10) {
            request_next("X");
        }
        assert_eq!(take_forced_next().len(), MAX_PENDING_MANUAL_NOTES);
    }

    #[test]
    fn displays_on_one_playlist_rotate_independently() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let t0 = Instant::now();
        let mut sch = RotationScheduler::new(0);
        let ticks = [playlist_tick("A", &p), playlist_tick("B", &p)];
        sch.plan(t0, &ticks, 0, false); // launch rotation moves both to item 1
        assert_eq!(sch.playlist_index("A"), Some(1));
        assert_eq!(sch.playlist_index("B"), Some(1));
        // Only A is advanced by the user.
        sch.note_force_next("A");
        sch.plan(secs(t0, 5), &ticks, 0, false);
        assert_eq!(sch.playlist_index("A"), Some(2));
        assert_eq!(sch.playlist_index("B"), Some(1));
        // B's own timer (from t0) fires at 60s; A's was restarted at 5s so it is not due yet.
        let plans = sch.plan(secs(t0, 61), &ticks, 0, false);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].monitor_id, "B");
        assert_eq!(sch.playlist_index("A"), Some(2));
        assert_eq!(sch.playlist_index("B"), Some(2));
        assert_eq!(sch.next_wake(), Some(secs(t0, 65)));
    }

    #[test]
    fn positions_are_reported_and_restored_after_restart() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let t0 = Instant::now();
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        sch.plan(t0, &ticks, 0, false);
        sch.note_force_next("A");
        sch.plan(secs(t0, 1), &ticks, 0, false);
        let changes = sch.take_position_changes();
        assert_eq!(changes.last().unwrap(), &("A".into(), "p1".into(), 2));
        assert!(sch.take_position_changes().is_empty());

        // New process: the saved index seeds the monitor and launch continues from it.
        let mut again = RotationScheduler::new(0);
        again.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 1))]));
        let plans = again.plan(t0, &ticks, 0, false);
        assert_eq!(plans.len(), 1);
        assert!(matches!(
            plans[0].action,
            RotationAction::ShowPlaylistItem { index: 2, .. }
        ));
        // A position saved for another playlist is ignored.
        let mut other = RotationScheduler::new(0);
        other.restore_positions(HashMap::from([("A".to_string(), ("zzz".to_string(), 2))]));
        other.plan(t0, &ticks, 0, false);
        assert_eq!(other.playlist_index("A"), Some(1));
    }

    #[test]
    fn position_persist_retry_delay_doubles_and_caps() {
        assert_eq!(position_persist_retry_delay(1), Duration::from_secs(2));
        assert_eq!(position_persist_retry_delay(2), Duration::from_secs(4));
        assert_eq!(position_persist_retry_delay(3), Duration::from_secs(8));
        assert_eq!(position_persist_retry_delay(4), Duration::from_secs(16));
        assert_eq!(position_persist_retry_delay(5), Duration::from_secs(32));
        assert_eq!(position_persist_retry_delay(6), Duration::from_secs(60));
        assert_eq!(position_persist_retry_delay(100), Duration::from_secs(60));
    }

    #[test]
    fn failed_position_persist_backs_off_holds_then_drops_after_cap() {
        let mut sch = RotationScheduler::new(0);
        let entry = ("A".to_string(), "p1".to_string(), 2);
        let t0 = Instant::now();
        // First failure: re-queued, held until its backoff due time, and
        // `next_wake` surfaces that due time.
        // A freely persistable entry (no deferred tag): the persistable
        // drain is what releases it once due.
        assert!(sch.queue_position_persist_retry(entry.clone(), None, t0));
        assert_eq!(sch.position_changes, vec![entry.clone()]);
        assert_eq!(
            sch.position_persist_retry_at.get(&entry).copied(),
            Some(t0 + Duration::from_secs(2))
        );
        assert_eq!(sch.next_wake(), Some(t0 + Duration::from_secs(2)));
        // The persistable drain holds a not-yet-due entry instead of
        // retrying the failing write this tick.
        assert!(sch.take_persistable_position_changes(&[]).is_empty());
        assert_eq!(sch.position_changes, vec![entry.clone()]);
        // Once due, the drain releases it (consuming the timestamp but
        // keeping the attempt count for the cap).
        sch.position_persist_retry_at
            .insert(entry.clone(), Instant::now());
        assert_eq!(
            sch.take_persistable_position_changes(&[]),
            vec![entry.clone()]
        );
        assert!(!sch.position_persist_retry_at.contains_key(&entry));
        assert_eq!(sch.position_persist_attempts.get(&entry).copied(), Some(1));
        // Attempts 2..MAX-1 re-queue with growing delays; the MAX-th
        // failure drops the entry and clears its state.
        for attempt in 2..MAX_POSITION_PERSIST_ATTEMPTS {
            assert!(sch.queue_position_persist_retry(entry.clone(), None, t0));
            assert_eq!(
                sch.position_persist_retry_at.get(&entry).copied(),
                Some(t0 + position_persist_retry_delay(attempt))
            );
            // Consume the drain between attempts (due immediately).
            sch.position_persist_retry_at
                .insert(entry.clone(), Instant::now());
            assert_eq!(
                sch.take_persistable_position_changes(&[]),
                vec![entry.clone()]
            );
        }
        assert!(!sch.queue_position_persist_retry(entry.clone(), None, t0));
        assert!(sch.position_changes.is_empty());
        assert!(!sch.position_persist_attempts.contains_key(&entry));
        assert!(!sch.position_persist_retry_at.contains_key(&entry));
        assert_eq!(sch.next_wake(), None);
        // A fresh queue (the next trigger) starts a new attempt cycle:
        // it clears any backoff and drains immediately.
        sch.queue_position_change_tagged(entry.clone(), None);
        assert!(sch.position_persist_attempts.is_empty());
        assert!(sch.position_persist_retry_at.is_empty());
        assert_eq!(
            sch.take_persistable_position_changes(&[]),
            vec![entry.clone()]
        );
    }

    #[test]
    fn older_backoff_entry_does_not_overwrite_newer_persisted_position() {
        let mut sch = RotationScheduler::new(0);
        let older = ("A".to_string(), "p1".to_string(), 2);
        let newer = ("A".to_string(), "p1".to_string(), 3);
        // The newer position (origin seq 7) persisted successfully: the
        // high-water mark records it and never regresses.
        sch.record_position_entry_seq(&newer, 7);
        sch.note_position_persisted(&newer, Some(7));
        sch.note_position_persisted(&newer, Some(3));
        assert_eq!(
            sch.last_persisted_position_seq
                .get(&("A".to_string(), "p1".to_string())),
            Some(&7)
        );
        // The older entry (origin seq 5) failed its write and sits in
        // backoff retagged untagged (0) like a failed-persist re-queue:
        // its recorded origin still marks it stale against seq 7.
        let t0 = Instant::now();
        sch.record_position_entry_seq(&older, 5);
        assert!(sch.queue_position_persist_retry(older.clone(), Some(0), t0));
        sch.position_persist_retry_at
            .insert(older.clone(), Instant::now());
        assert!(sch.position_persist_is_stale(&older, Some(0)));
        // A releasing success must drop it instead of returning it for
        // persistence over the newer index.
        assert!(sch
            .take_deferred_position_changes("A", 42, false)
            .is_empty());
        assert!(sch.position_changes.is_empty());
        assert!(!sch.deferred_tags.contains_key(&older));
        assert!(!sch.position_entry_seqs.contains_key(&older));
        // The persistable drain drops it the same way (never held, never
        // drained for writing).
        sch.record_position_entry_seq(&older, 5);
        assert!(sch.queue_position_persist_retry(older.clone(), None, t0));
        sch.position_persist_retry_at
            .insert(older.clone(), Instant::now());
        assert!(sch.take_persistable_position_changes(&[]).is_empty());
        assert!(sch.position_changes.is_empty());
        assert!(!sch.position_entry_seqs.contains_key(&older));
        // An entry at the high-water mark itself is not stale and drains.
        sch.record_position_entry_seq(&newer, 7);
        assert!(sch.queue_position_persist_retry(newer.clone(), None, t0));
        sch.position_persist_retry_at
            .insert(newer.clone(), Instant::now());
        assert_eq!(sch.take_persistable_position_changes(&[]), vec![newer]);
    }

    #[test]
    fn untagged_entry_origin_seq_orders_its_backoff_against_a_newer_persist() {
        // End to end through the queue/drain paths (no synthetic seqs):
        // an untagged free entry receives a fresh origin seq at enqueue;
        // its failed persist re-queues it in backoff with the origin
        // preserved; a newer untagged entry then persists and raises the
        // high-water mark; when the older entry's backoff comes due the
        // persistable drain drops it as stale instead of overwriting the
        // newer displayed position.
        let mut sch = RotationScheduler::new(0);
        let older = ("A".to_string(), "p1".to_string(), 2);
        let newer = ("A".to_string(), "p1".to_string(), 3);
        let t0 = Instant::now();
        sch.queue_position_change_tagged(older.clone(), None);
        let older_seq = sch
            .position_entry_seqs
            .get(&older)
            .copied()
            .expect("untagged enqueue allocates an origin seq");
        assert_ne!(older_seq, 0);
        // Drained for persistence untagged, write fails, backoff re-queue:
        // the origin seq survives the retry.
        assert_eq!(
            sch.take_persistable_position_changes_with_origins(&[]),
            vec![(older.clone(), None)]
        );
        assert!(sch.queue_position_persist_retry(older.clone(), None, t0));
        assert_eq!(
            sch.position_entry_seqs.get(&older).copied(),
            Some(older_seq),
            "the retry preserves the untagged entry's origin seq"
        );
        // A newer untagged entry queues (fresh origin, necessarily
        // greater) and persists while the older sits in backoff.
        sch.queue_position_change_tagged(newer.clone(), None);
        let newer_seq = sch
            .position_entry_seqs
            .get(&newer)
            .copied()
            .expect("untagged enqueue allocates an origin seq");
        assert!(newer_seq > older_seq);
        assert_eq!(
            sch.take_persistable_position_changes_with_origins(&[]),
            vec![(newer.clone(), None)],
            "the backed-off older entry is held, the newer drains"
        );
        sch.note_position_persisted(&newer, None);
        sch.clear_position_persist_state(&newer);
        assert_eq!(
            sch.last_persisted_position_seq
                .get(&("A".to_string(), "p1".to_string())),
            Some(&newer_seq)
        );
        // Backoff due: the older entry is stale against the high-water
        // mark and the drain drops it without returning it for writing.
        sch.position_persist_retry_at
            .insert(older.clone(), Instant::now());
        assert!(sch.position_persist_is_stale(&older, None));
        assert!(sch
            .take_persistable_position_changes_with_origins(&[])
            .is_empty());
        assert!(sch.position_changes.is_empty());
        assert!(!sch.position_entry_seqs.contains_key(&older));
        assert_eq!(
            sch.last_persisted_position_seq
                .get(&("A".to_string(), "p1".to_string())),
            Some(&newer_seq),
            "the stale drop never regresses the high-water mark"
        );
    }

    #[test]
    fn queue_position_change_tagged_dedupe_moves_the_entry_to_the_back() {
        let mut sch = RotationScheduler::new(0);
        let first = ("A".to_string(), "p1".to_string(), 0);
        let second = ("B".to_string(), "p1".to_string(), 1);
        sch.queue_position_change_tagged(first.clone(), None);
        sch.queue_position_change_tagged(second.clone(), None);
        assert_eq!(sch.position_changes, vec![first.clone(), second.clone()]);
        // Re-queuing the first entry dedupes it to the back (no duplicate,
        // and it drains after the entry queued in between).
        sch.queue_position_change_tagged(first.clone(), None);
        assert_eq!(sch.position_changes, vec![second, first]);
    }

    #[test]
    fn deferred_position_releases_only_after_persist_backoff_due() {
        let mut sch = RotationScheduler::new(0);
        let entry = ("A".to_string(), "p1".to_string(), 2);
        let t0 = Instant::now();
        assert!(sch.queue_position_persist_retry(entry.clone(), Some(0), t0));
        // A releasing success does not drain the entry while its failed
        // persist backoff is still pending.
        assert!(sch
            .take_deferred_position_changes("A", 999, false)
            .is_empty());
        assert_eq!(sch.position_changes, vec![entry.clone()]);
        // Once due, the untagged (0) re-queue releases like any other.
        sch.position_persist_retry_at
            .insert(entry.clone(), Instant::now());
        assert_eq!(
            sch.take_deferred_position_changes("A", 999, false),
            vec![(entry.clone(), 0)]
        );
        assert!(!sch.position_persist_retry_at.contains_key(&entry));
    }

    #[test]
    fn next_wake_is_the_earliest_due_time() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let mut sch = RotationScheduler::new(0);
        sch.plan(t0, &[photo_tick("A", 30), photo_tick("B", 90)], 0, false);
        assert_eq!(sch.next_wake(), Some(secs(t0, 30)));
        let mut never = RotationScheduler::new(0);
        never.plan(t0, &[photo_tick("A", 0)], 0, false);
        assert_eq!(never.next_wake(), None);
    }

    #[test]
    fn reconnect_fallback_updates_persisted_playlist_index() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("EXT", &p)];
        let mut sch = RotationScheduler::new(0);
        sch.plan(t0, &ticks, 0, false);
        sch.plan(secs(t0, 60), &ticks, 0, false);
        assert_eq!(sch.playlist_index("EXT"), Some(2));
        sch.take_position_changes();
        sch.plan(secs(t0, 61), &[], 0, false);
        // "c" was removed while disconnected: restore falls back to the first playable
        // item, and the in-memory (hence persisted) index must move with it.
        let edited = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b")]);
        let plans = sch.plan(secs(t0, 120), &[playlist_tick("EXT", &edited)], 0, false);
        assert!(
            matches!(&plans[0].action, RotationAction::ShowPlaylistItem { index: 0, item, .. } if item == &ws("a")),
            "{plans:?}"
        );
        assert!(plans[0].resumed, "a reconnect restore resumes, never draws");
        assert_eq!(sch.playlist_index("EXT"), Some(0));
        assert!(sch
            .take_position_changes()
            .contains(&("EXT".into(), "p1".into(), 0)));
    }

    #[test]
    fn short_interval_does_not_rotate_past_a_pending_retry() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let mut p = playlist(
            PlaylistMode::Mixed,
            vec![ws("a"), ws("b"), ws("c"), ws("d"), ws("e"), ws("f")],
        );
        p.interval_seconds = 10;
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        let launch = sch.plan(t0, &ticks, 0, false);
        assert_eq!(sch.playlist_index("A"), Some(1));
        sch.note_failed(launch[0].clone(), t0);
        // Timer fires every 10 s, but the retry (due at +45 s) owns this monitor until then.
        for at in [10, 20, 30, 40] {
            assert!(
                sch.plan(secs(t0, at), &ticks, 0, false).is_empty(),
                "no rotation while retry pending at +{at}s"
            );
            assert_eq!(sch.playlist_index("A"), Some(1));
            // The 10 s interval due is already past at +10 s; the wake must be
            // the retry due, not a past-due interval that spins full ticks.
            assert_eq!(
                sch.next_wake(),
                Some(t0 + RETRY_DELAY),
                "next wake is the retry due at +{at}s"
            );
        }
        let retried = sch.plan(secs(t0, 45), &ticks, 0, false);
        assert_eq!(retried.len(), 1);
        assert!(matches!(
            &retried[0].action,
            RotationAction::ShowPlaylistItem { index: 1, .. }
        ));
        // The retry restarted the timer: nothing at +50 s, next advance at +55 s.
        assert!(sch.plan(secs(t0, 50), &ticks, 0, false).is_empty());
        let plans = sch.plan(secs(t0, 55), &ticks, 0, false);
        assert_eq!(plans.len(), 1);
        assert_eq!(sch.playlist_index("A"), Some(2));
    }

    #[test]
    fn due_retry_is_revalidated_against_the_edited_playlist() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        // Stored retry shows "b"; the playlist was edited to remove it during the delay.
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let mut sch = RotationScheduler::new(0);
        let launch = sch.plan(t0, &[playlist_tick("A", &p)], 0, false);
        sch.note_failed(launch[0].clone(), t0);
        let edited = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("c")]);
        let plans = sch.plan(secs(t0, 45), &[playlist_tick("A", &edited)], 0, false);
        assert_eq!(plans.len(), 1);
        assert!(plans[0].resumed);
        assert!(
            matches!(&plans[0].action, RotationAction::ShowPlaylistItem { index: 1, item, .. } if item == &ws("c")),
            "{plans:?}"
        );

        // Mode edited so the stored item is now disallowed: fall through to the first
        // item the new mode allows.
        let p = playlist(
            PlaylistMode::Mixed,
            vec![PlaylistItem::PhotoApiDraw, ws("a")],
        );
        let mut sch = RotationScheduler::new(0);
        let launch = sch.plan(t0, &[playlist_tick("A", &p)], 0, false);
        sch.note_failed(launch[0].clone(), t0);
        let edited = playlist(
            PlaylistMode::PhotosOnly,
            vec![PlaylistItem::PhotoApiDraw, ws("a")],
        );
        let plans = sch.plan(secs(t0, 45), &[playlist_tick("A", &edited)], 0, false);
        assert_eq!(plans.len(), 1);
        assert!(matches!(
            &plans[0].action,
            RotationAction::ShowPlaylistItem {
                index: 0,
                item: PlaylistItem::PhotoApiDraw,
                ..
            }
        ));
        assert_eq!(sch.playlist_index("A"), Some(0));
    }

    #[test]
    fn a_detached_rotations_late_failure_is_recorded_and_retried() {
        let t0 = Instant::now();
        let mut sch = RotationScheduler::new(0);
        // The initial still-running outcome is (correctly) not retried yet...
        note_outcome(&mut sch, photo_plan("m"), PLAN_STILL_RUNNING, t0, true);
        assert!(sch.retries.is_empty());
        // ...but when the detached task finishes failing, that outcome is recorded.
        queue_detached_outcome(photo_plan("m"), PLAN_FAILED);
        let drained = take_detached_outcomes();
        assert_eq!(drained.len(), 1);
        for (plan, outcome) in drained {
            note_outcome(&mut sch, plan, outcome, t0, true);
        }
        assert_eq!(sch.retries.len(), 1);
        assert_eq!(sch.next_wake(), Some(t0 + RETRY_DELAY));
    }

    #[test]
    fn stale_detached_outcomes_are_dropped_by_generation() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let mut s = RotationScheduler::new(0);
        let monitors = [photo_tick("m", 60)];
        let launch = s.plan(t0, &monitors, 0, false);
        assert_eq!(launch.len(), 1);
        assert!(launch[0].seq > 0);
        note_outcome(&mut s, launch[0].clone(), PLAN_STILL_RUNNING, t0, true);
        assert!(s.retries.is_empty());
        // A newer plan supersedes the still-running launch rotation.
        let newer = s.plan(secs(t0, 60), &monitors, 0, false);
        assert_eq!(newer.len(), 1);
        assert!(newer[0].seq > launch[0].seq);
        // The launch rotation's late detached failure is stale: no retry.
        note_outcome(&mut s, launch[0].clone(), PLAN_FAILED, secs(t0, 60), true);
        assert!(s.retries.is_empty());
        assert!(s.failures.is_empty());
        // The newer plan's failure is recorded...
        note_outcome(&mut s, newer[0].clone(), PLAN_FAILED, secs(t0, 60), true);
        assert_eq!(s.retries.len(), 1);
        // ...and the stale plan's late success must not clear that bookkeeping.
        note_outcome(
            &mut s,
            launch[0].clone(),
            PlanOutcome::default(),
            secs(t0, 60),
            true,
        );
        assert_eq!(s.retries.len(), 1);
        assert!(s.failures.contains_key("m"));
    }

    #[test]
    fn a_detached_in_flight_advance_does_not_overwrite_position_prev() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false);
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 0)));
        // The launch advance outlives the timeout and keeps running detached.
        note_outcome(&mut s, launch[0].clone(), PLAN_STILL_RUNNING, t0, true);
        assert!(s.detached_in_flight.contains_key("A"));
        // The next timer advance is emitted while the first is in flight: its
        // rollback base must stay the originally displayed item (index 0),
        // not the in-flight advance's unshown intermediate (index 1).
        let second = s.plan(secs(t0, 60), &ticks, 0, false);
        assert_eq!(second.len(), 1);
        assert_eq!(
            s.position_prev.get("A"),
            Some(&("p1".into(), 0)),
            "unshown detached intermediate must not become the rollback base"
        );
        // The detached outcome arriving clears the in-flight tracking (its
        // stale failure is dropped by generation as before).
        note_outcome(&mut s, launch[0].clone(), PLAN_FAILED, secs(t0, 60), true);
        assert!(!s.detached_in_flight.contains_key("A"));
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 0)));
    }

    #[test]
    fn a_stale_completable_detached_success_rebases_position_prev_to_its_shown_index() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false);
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 0)));
        // The launch advance (to index 1) outlives the timeout detached; the
        // superseding advance (to index 2) is emitted while it is in flight,
        // so the rollback base stays the pre-detached index 0 for now.
        note_outcome(&mut s, launch[0].clone(), PLAN_STILL_RUNNING, t0, true);
        let second = s.plan(secs(t0, 60), &ticks, 0, false);
        assert_eq!(second.len(), 1);
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 0)));
        // The detached task completes successfully — its item (index 1) is
        // displayed — but its outcome is stale (the superseding plan has a
        // newer seq), so it confirms nothing and records no retry. It must
        // still rebase the rollback base to its shown index.
        let accepted = note_outcome(
            &mut s,
            launch[0].clone(),
            PlanOutcome::default(),
            secs(t0, 60),
            true,
        );
        assert!(!accepted, "a stale outcome is never an accepted success");
        assert!(s.retries.is_empty());
        assert!(s.failures.is_empty());
        assert_eq!(
            s.position_prev.get("A"),
            Some(&("p1".into(), 1)),
            "stale completable detached advance rebases to its shown index"
        );
        // The superseding advance exhausting its retries therefore rolls
        // back to the displayed detached item (1), not the pre-detached 0.
        for _ in 0..=MAX_RETRIES {
            s.note_failed(second[0].clone(), t0);
        }
        assert_eq!(s.playlist_index("A"), Some(1));
        assert_eq!(s.positions.get("A"), Some(&("p1".to_string(), 1)));
        assert!(!s.position_prev.contains_key("A"));
    }

    #[test]
    fn a_first_of_two_detached_advances_still_rebases_when_it_completes_stale() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false);
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 0)));
        // The launch advance (to index 1) outlives its timeout detached, and
        // the superseding advance (to index 2) is emitted while it is in
        // flight — then the *second* advance also outlives its timeout.
        // The second timeout must not replace the first plan's tracked
        // target: both detached plans stay tracked per monitor.
        note_outcome(&mut s, launch[0].clone(), PLAN_STILL_RUNNING, t0, true);
        let second = s.plan(secs(t0, 60), &ticks, 0, false);
        assert_eq!(second.len(), 1);
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 0)));
        note_outcome(
            &mut s,
            second[0].clone(),
            PLAN_STILL_RUNNING,
            secs(t0, 60),
            true,
        );
        assert_eq!(
            s.detached_in_flight.get("A").map(Vec::len),
            Some(2),
            "both detached advances are tracked, not just the maximal seq"
        );
        // The first detached task completes successfully — its item (index
        // 1) is displayed — but its outcome is stale (the second plan has a
        // newer seq). It must still find its recorded target and rebase the
        // rollback base to its shown index, and must not untrack the second
        // plan's entry.
        let accepted = note_outcome(
            &mut s,
            launch[0].clone(),
            PlanOutcome::default(),
            secs(t0, 120),
            true,
        );
        assert!(!accepted, "a stale outcome is never an accepted success");
        assert!(s.retries.is_empty());
        assert!(s.failures.is_empty());
        assert_eq!(
            s.position_prev.get("A"),
            Some(&("p1".into(), 1)),
            "the first of two detached advances rebases to its shown index"
        );
        assert_eq!(
            s.detached_in_flight.get("A").map(Vec::len),
            Some(1),
            "only the completing plan's entry is removed"
        );
        // The second detached task then completes as the latest plan: an
        // accepted success confirming its item and clearing the base.
        let accepted = note_outcome(
            &mut s,
            second[0].clone(),
            PlanOutcome::default(),
            secs(t0, 180),
            true,
        );
        assert!(accepted, "the latest detached success is confirmed");
        assert!(!s.detached_in_flight.contains_key("A"));
        assert!(!s.position_prev.contains_key("A"));
    }

    #[test]
    fn restore_and_forced_next_plans_run_despite_suspension() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        // A paused-at-launch restore: emitted while suspended, its pending
        // flags already cleared at plan time.
        let mut s = RotationScheduler::new(0);
        let paused = MonitorTick {
            renderable: false,
            ..photo_tick("m", 0)
        };
        let launch = s.plan(t0, &[paused], 0, false);
        assert_eq!(launch.len(), 1);
        assert!(plan_runs_despite_suspended(&launch[0]));
        // A forced user "next" while paused is likewise exempt.
        let mut s = RotationScheduler::new(0);
        let monitors = [photo_tick("m", 0)];
        s.plan(t0, &monitors, 0, false);
        s.note_force_next("m");
        let forced = s.plan(secs(t0, 1), &monitors, 0, false);
        assert_eq!(forced.len(), 1);
        assert_eq!(forced[0].trigger, RotationTrigger::Manual);
        assert!(plan_runs_despite_suspended(&forced[0]));
        // A normal timer advance is not exempt: it defers while suspended.
        let mut s = RotationScheduler::new(0);
        let monitors = [photo_tick("m", 60)];
        s.plan(t0, &monitors, 0, false);
        let timer = s.plan(secs(t0, 60), &monitors, 0, false);
        assert_eq!(timer.len(), 1);
        assert!(!plan_runs_despite_suspended(&timer[0]));
    }

    #[test]
    fn forced_next_is_requeued_when_a_manual_note_consumes_the_tick() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.plan(t0, &ticks, 0, false);
        assert_eq!(s.playlist_index("A"), Some(1));
        s.note_manual(ManualNote {
            monitor_id: Some("A".into()),
            restart_playlist: false,
        });
        s.note_force_next("A");
        // The manual-note branch owns this tick; the forced press is requeued, not lost.
        assert!(s.plan(secs(t0, 5), &ticks, 0, false).is_empty());
        // The launch advance above was never confirmed (no outcome fed), so
        // the restart=false manual note reverts the index to the displayed
        // seed item (0) and discards its deferred change; the requeued
        // forced press then advances 0 -> 1.
        let plans = s.plan(secs(t0, 6), &ticks, 0, false);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].trigger, RotationTrigger::Manual);
        assert!(matches!(
            plans[0].action,
            RotationAction::ShowPlaylistItem { index: 1, .. }
        ));
    }

    #[test]
    fn first_advance_without_a_saved_position_records_the_seed_as_rollback_base() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        // No persisted position: the entry seeds at the first item (0) and
        // the launch advance moves to 1. The rollback base must be that
        // displayed seed, recorded before the deferred change is queued.
        let launch = s.plan(t0, &ticks, 0, false);
        assert_eq!(s.playlist_index("A"), Some(1));
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 0)));
        // Exhausting the advance's retries rolls back to the seed.
        for _ in 0..=MAX_RETRIES {
            s.note_failed(launch[0].clone(), t0);
        }
        assert_eq!(s.playlist_index("A"), Some(0));
        assert!(!s.position_prev.contains_key("A"));
    }

    #[test]
    fn a_restart_false_manual_note_reverts_an_unconfirmed_advance() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false);
        s.note_succeeded(&launch[0]);
        let advanced = s.plan(secs(t0, 60), &ticks, 0, false);
        assert_eq!(s.playlist_index("A"), Some(2));
        s.note_failed(advanced[0].clone(), t0);
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 1)));
        // A photo manual (restart=false) on the displayed item supersedes
        // the failed advance: discard its deferred change and revert the
        // index to the displayed item, like the restart path resets it.
        s.note_manual(ManualNote {
            monitor_id: Some("A".into()),
            restart_playlist: false,
        });
        assert!(s.plan(secs(t0, 61), &ticks, 0, false).is_empty());
        assert_eq!(s.playlist_index("A"), Some(1));
        assert_eq!(s.positions.get("A"), Some(&("p1".into(), 1)));
        assert!(!s.position_prev.contains_key("A"));
        assert!(
            s.position_changes.iter().all(|(id, _, _)| id != "A"),
            "deferred advance must be discarded, got {:?}",
            s.position_changes
        );
    }

    #[test]
    fn forced_next_with_nothing_to_show_discards_the_cleared_retry_advance() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false);
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 0)));
        s.note_failed(launch[0].clone(), t0);
        assert_eq!(s.retries.len(), 1);
        // The playlist is edited so nothing is allowed any more; the forced
        // press clears the retry but yields no plan.
        let edited = playlist(PlaylistMode::PhotosOnly, vec![ws("a"), ws("b"), ws("c")]);
        let edited_ticks = [playlist_tick("A", &edited)];
        s.note_force_next("A");
        assert!(s.plan(secs(t0, 1), &edited_ticks, 0, false).is_empty());
        assert!(s.retries.is_empty());
        assert!(!s.position_prev.contains_key("A"));
        assert!(!s.revision_deferred_positions.contains("A"));
        assert_eq!(s.playlist_index("A"), Some(0));
        assert_eq!(s.positions.get("A"), Some(&("p1".into(), 0)));
        assert!(
            s.position_changes.iter().all(|(id, _, _)| id != "A"),
            "deferred advance must be discarded, got {:?}",
            s.position_changes
        );
    }

    #[test]
    fn clone_timer_reset_includes_a_retry_only_draw() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let monitors = vec![photo_tick("A", 60), photo_tick("B", 60)];
        let mut s = RotationScheduler::new(0);
        let launch = s.plan(t0, &monitors, 0, true);
        assert_eq!(launch.len(), 2);
        s.note_failed(launch[0].clone(), t0);
        // At +45 only A's retry draws (B is not due until +60); the clone reset
        // computed after the retry loop restarts A's timer (the only monitor
        // the per-monitor draw touches), so B still fires at +60 and A is due
        // again at +105 while B (reset at +60) is not.
        let retried = s.plan(secs(t0, 45), &monitors, 0, true);
        assert_eq!(retried.len(), 1);
        assert_eq!(retried[0].monitor_id, "A");
        let plans = s.plan(secs(t0, 60), &monitors, 0, true);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].monitor_id, "B");
        assert_eq!(s.plan(secs(t0, 105), &monitors, 0, true).len(), 1);
    }

    #[test]
    fn position_prev_is_only_set_for_advances_from_a_displayed_item() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];

        // A real advance records the displayed previous item as rollback base...
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false);
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 0)));
        s.note_succeeded(&launch[0]);
        // ...but a manual restart (new item already shown by the command, no
        // scheduler advance) must not resurrect the pre-restart item as the base.
        s.note_manual(ManualNote {
            monitor_id: Some("A".into()),
            restart_playlist: true,
        });
        assert!(s.plan(secs(t0, 1), &ticks, 0, false).is_empty());
        assert_eq!(s.playlist_index("A"), Some(0));
        assert!(!s.position_prev.contains_key("A"));

        // A reconnect fallback (current item removed while disconnected) likewise.
        let mut s = RotationScheduler::new(0);
        let launch = s.plan(t0, &ticks, 0, false);
        s.note_succeeded(&launch[0]);
        let advanced = s.plan(secs(t0, 60), &ticks, 0, false);
        s.note_succeeded(&advanced[0]);
        s.plan(secs(t0, 61), &[], 0, false);
        let edited = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b")]);
        let plans = s.plan(secs(t0, 120), &[playlist_tick("A", &edited)], 0, false);
        assert!(plans[0].resumed);
        assert!(!s.position_prev.contains_key("A"));
    }

    #[test]
    fn inapplicable_saved_position_seeds_the_rollback_base_at_the_first_item() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];

        // Saved index out of range: the entry seeds at the first item and
        // the launch advance must record that seed (not the inapplicable
        // saved slot) as its rollback base.
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 99))]));
        let launch = s.plan(t0, &ticks, 0, false);
        assert_eq!(launch.len(), 1);
        assert_eq!(
            s.position_prev.get("A"),
            Some(&("p1".into(), 0)),
            "seed fallback also applies when the saved position is inapplicable"
        );

        // Playlist mismatch: same seed fallback.
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("other".to_string(), 2))]));
        let launch = s.plan(t0, &ticks, 0, false);
        assert_eq!(launch.len(), 1);
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 0)));
    }

    #[test]
    fn sibling_manual_note_cleans_the_sibling_bookkeeping_at_note_time() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = vec![playlist_tick("SRC", &p), playlist_tick("SIB", &p)];
        let mut sch = RotationScheduler::new(0);
        let launch = sch.plan(t0, &ticks, 0, false); // both advance 0 -> 1
        assert!(
            sch.take_persistable_position_changes(&launch).is_empty(),
            "both advances are revision-deferred"
        );
        assert!(sch.revision_deferred_positions.contains("SIB"));
        let sib_plan = launch
            .iter()
            .find(|plan| plan.monitor_id == "SIB")
            .unwrap()
            .clone();
        sch.note_failed(sib_plan, t0); // SIB: retry + failure count pending
        assert_eq!(sch.retries.len(), 1);
        assert!(sch.failures.contains_key("SIB"));

        // A manual note for the span source SRC (never SIB's own id) must
        // clean SIB's retry/deferred/position_prev in the same tick.
        let groups: HashMap<String, Vec<(String, u64)>> = ["SRC", "SIB"]
            .iter()
            .map(|id| {
                (
                    (*id).to_string(),
                    vec![("SRC".to_string(), 0), ("SIB".to_string(), 0)],
                )
            })
            .collect();
        sch.note_manual(ManualNote {
            monitor_id: Some("SRC".into()),
            restart_playlist: false,
        });
        let plans = sch.plan_inner(secs(t0, 1), &ticks, 0, false, None, None, Some(&groups));
        assert!(
            plans.is_empty(),
            "neither monitor rotates on the manual tick"
        );
        assert!(
            sch.retries.iter().all(|(plan, _)| plan.monitor_id != "SIB"),
            "sibling retry cleared at note time"
        );
        assert!(!sch.failures.contains_key("SIB"));
        assert!(!sch.position_prev.contains_key("SIB"));
        assert!(!sch.revision_deferred_positions.contains("SIB"));
        assert!(
            sch.position_changes.iter().all(|(id, _, _)| id != "SIB"),
            "sibling deferred advance discarded"
        );
        assert_eq!(
            sch.playlist_index("SIB"),
            Some(0),
            "index reverted to displayed"
        );
        assert_eq!(sch.positions.get("SIB"), Some(&("p1".to_string(), 0)));
    }

    #[test]
    fn superseded_outcome_cleans_its_advance_bookkeeping() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        let launch = sch.plan(t0, &ticks, 0, false); // advance 0 -> 1
        assert!(sch.take_persistable_position_changes(&launch).is_empty());
        assert!(sch.revision_deferred_positions.contains("A"));
        note_outcome(
            &mut sch,
            launch[0].clone(),
            PLAN_SUPERSEDED,
            secs(t0, 1),
            true,
        );
        assert!(sch.retries.is_empty());
        assert!(!sch.failures.contains_key("A"));
        assert!(!sch.position_prev.contains_key("A"));
        assert!(!sch.revision_deferred_positions.contains("A"));
        assert!(
            sch.position_changes.iter().all(|(id, _, _)| id != "A"),
            "superseded deferred advance must not persist later"
        );
        assert_eq!(sch.playlist_index("A"), Some(0));
        assert_eq!(sch.positions.get("A"), Some(&("p1".to_string(), 0)));
    }

    #[test]
    fn manual_superseded_success_outcome_discards_instead_of_confirming() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        let launch = sch.plan(t0, &ticks, 0, false); // advance 0 -> 1
        assert!(sch.take_persistable_position_changes(&launch).is_empty());
        assert!(sch.revision_deferred_positions.contains("A"));
        assert_eq!(sch.position_prev.get("A"), Some(&("p1".to_string(), 0)));
        // The plan executed, but the manual-generation verdict `run_tick`
        // computed for `executed_success` is false: the outcome must be
        // treated as superseded (advance discarded + position reverted),
        // not as a success confirming the unshown advance.
        note_outcome(
            &mut sch,
            launch[0].clone(),
            PlanOutcome::default(),
            secs(t0, 1),
            false,
        );
        assert!(sch.retries.is_empty());
        assert!(!sch.failures.contains_key("A"));
        assert!(!sch.position_prev.contains_key("A"));
        assert!(!sch.revision_deferred_positions.contains("A"));
        assert!(
            sch.position_changes.iter().all(|(id, _, _)| id != "A"),
            "superseded deferred advance must not persist later"
        );
        assert_eq!(sch.playlist_index("A"), Some(0));
        assert_eq!(sch.positions.get("A"), Some(&("p1".to_string(), 0)));
    }

    #[test]
    fn failed_persist_requeue_restores_the_deferred_mark() {
        let mut sch = RotationScheduler::new(0);
        sch.queue_position_change("A".into(), "p1".into(), 2);
        assert!(sch.revision_deferred_positions.contains("A"));
        assert!(
            sch.take_persistable_position_changes(&[]).is_empty(),
            "re-queued change stays deferred until a recorded success"
        );
        assert_eq!(
            sch.position_changes,
            vec![("A".to_string(), "p1".to_string(), 2)]
        );

        // A manual/source-change position (never revision-deferred) that
        // fails to persist re-queues *without* the deferred mark, so the
        // next tick drains it as persistable instead of stranding it.
        let mut sch = RotationScheduler::new(0);
        sch.queue_position_change_with_origin("B".into(), "p1".into(), 1, false);
        assert!(!sch.revision_deferred_positions.contains("B"));
        assert_eq!(
            sch.take_persistable_position_changes(&[]),
            vec![("B".to_string(), "p1".to_string(), 1)],
            "non-deferred requeue stays releasable on the next tick"
        );
    }

    #[test]
    fn absent_sibling_is_cleaned_by_a_manual_note_for_its_routed_source() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = vec![playlist_tick("SRC", &p), playlist_tick("SIB", &p)];
        let mut sch = RotationScheduler::new(0);
        let launch = sch.plan(t0, &ticks, 0, false); // both advance 0 -> 1
        assert!(sch.take_persistable_position_changes(&launch).is_empty());
        let sib_plan = launch
            .iter()
            .find(|plan| plan.monitor_id == "SIB")
            .unwrap()
            .clone();
        sch.note_failed(sib_plan, t0); // SIB: retry + failure count pending
        assert_eq!(sch.retries.len(), 1);
        assert!(sch.position_prev.contains_key("SIB"));

        // SIB is absent (disconnected) from the next tick; a manual note
        // for its present routed source SRC must still clean SIB's
        // retry/deferred/position_prev via the drain-time routed group.
        let groups: HashMap<String, Vec<(String, u64)>> = [(
            "SRC".to_string(),
            vec![("SRC".to_string(), 0), ("SIB".to_string(), 0)],
        )]
        .into_iter()
        .collect();
        sch.note_manual(ManualNote {
            monitor_id: Some("SRC".into()),
            restart_playlist: false,
        });
        let plans = sch.plan_inner(
            secs(t0, 1),
            &[playlist_tick("SRC", &p)],
            0,
            false,
            None,
            None,
            Some(&groups),
        );
        assert!(plans.iter().all(|plan| plan.monitor_id != "SIB"));
        assert!(
            sch.retries.iter().all(|(plan, _)| plan.monitor_id != "SIB"),
            "absent sibling retry cleared by the source's manual note"
        );
        assert!(!sch.failures.contains_key("SIB"));
        assert!(!sch.position_prev.contains_key("SIB"));
        assert!(!sch.revision_deferred_positions.contains("SIB"));
        assert!(
            sch.position_changes.iter().all(|(id, _, _)| id != "SIB"),
            "absent sibling deferred advance discarded"
        );
    }

    #[test]
    fn retry_exhaustion_keeps_the_deferred_mark_when_rollback_no_longer_applies() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        let launch = sch.plan(t0, &ticks, 0, false); // advance 0 -> 1, deferred
        assert!(sch.take_persistable_position_changes(&launch).is_empty());
        assert!(sch.revision_deferred_positions.contains("A"));
        // The monitor left the playlist before its retries exhaust, so no
        // rollback change is queued: the deferred mark must be kept, or
        // the queued unshown advance would persist on the next tick.
        sch.monitors.get_mut("A").unwrap().source = WallpaperSource::Workshop {
            wallpaper_id: "w".into(),
        };
        for _ in 0..=MAX_RETRIES {
            sch.note_failed(launch[0].clone(), t0);
        }
        assert!(sch.retries.is_empty());
        assert!(
            sch.revision_deferred_positions.contains("A"),
            "mark kept until the rollback-base check resolves against still-on-playlist"
        );
        assert!(
            sch.take_persistable_position_changes(&[]).is_empty(),
            "unshown advance stays held, not persistable"
        );
    }

    #[test]
    fn routed_group_entry_uses_the_route_decision_without_an_installed_runtime() {
        let host = crate::host::WallpaperHost::new();
        host.set_span_source(Some("SRC".into()));
        // No runtime installed anywhere yet: installed-only routing would
        // leave SIB on itself, but a GPU apply would route it to SRC.
        assert_eq!(host.routed_entry_id("SIB"), "SIB");
        assert_eq!(routed_entry_for_group(&host, "SIB"), "SRC");
        assert_eq!(routed_entry_for_group(&host, "SRC"), "SRC");
    }

    #[test]
    fn routed_group_entry_follows_route_apply_for_a_pinned_target() {
        let host = crate::host::WallpaperHost::new();
        host.set_span_source(Some("SRC".into()));
        // SIB draws its own pinned Web runtime per-display (installed
        // attribution stays on SIB), but grouping follows where an
        // incoming GPU apply would LAND: `route_apply` keys on the
        // incoming runtime and ignores the target's current pin, so a
        // GPU apply to SIB routes to the span source and SIB groups
        // with it.
        host.set_runtime(
            "SIB",
            crate::host::ActiveRuntime::Webview {
                kind: crate::host::WebviewKind::Web,
                label: "SIB".into(),
                preview_path: None,
            },
            crate::models::UniversalAdjustments::default(),
            false,
        );
        assert_eq!(host.routed_entry_id("SIB"), "SIB");
        assert_eq!(host.route_apply("SIB", true), "SRC");
        assert_eq!(routed_entry_for_group(&host, "SIB"), "SRC");
        assert_eq!(routed_entry_for_group(&host, "SRC"), "SRC");
    }

    #[test]
    fn routed_group_entries_partitions_a_batch_from_one_snapshot() {
        let host = crate::host::WallpaperHost::new();
        host.set_span_source(Some("SRC-BATCH".into()));
        let routed = host.routed_group_entries(&["SRC-BATCH".to_string(), "SIB-BATCH".to_string()]);
        assert_eq!(
            routed.get("SRC-BATCH").map(String::as_str),
            Some("SRC-BATCH")
        );
        assert_eq!(
            routed.get("SIB-BATCH").map(String::as_str),
            Some("SRC-BATCH")
        );
        // A pinned target still groups by where its next GPU apply lands.
        host.set_runtime(
            "SIB-BATCH",
            crate::host::ActiveRuntime::Webview {
                kind: crate::host::WebviewKind::Web,
                label: "SIB-BATCH".into(),
                preview_path: None,
            },
            crate::models::UniversalAdjustments::default(),
            false,
        );
        let routed = host.routed_group_entries(&["SRC-BATCH".to_string(), "SIB-BATCH".to_string()]);
        assert_eq!(
            routed.get("SIB-BATCH").map(String::as_str),
            Some("SRC-BATCH")
        );
    }

    #[test]
    fn routed_groups_include_a_disconnected_sibling_from_the_drain_snapshot() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        // Drain leftovers from any earlier test under the same lock.
        let _ = take_manual_notes_with_snapshot();
        let _ = take_disconnected();
        let host = crate::host::WallpaperHost::new();
        host.set_span_source(Some("SRC-DISC".into()));
        // SIB is disconnected/pruned: no host entry, not a tick monitor,
        // not a caller candidate. Its id is only in the not-yet-drained
        // disconnected list and the scheduler's known ids.
        note_monitor_disconnected("SIB-DISC");
        note_manual_rotation(Some("SRC-DISC"), false);
        // Not a caller candidate: only the disconnected peek can add it.
        let candidates = vec!["SRC-DISC".to_string()];
        let tick = vec!["SRC-DISC".to_string()];
        let (notes, _snapshot, groups) =
            take_manual_notes_with_snapshot_and_routed_groups(Some(&host), &candidates, &tick);
        assert!(
            notes
                .iter()
                .any(|note| note.monitor_id.as_deref() == Some("SRC-DISC")),
            "the noted source drained with the snapshot: {notes:?}"
        );
        let _ = take_disconnected();
        let group = groups
            .get("SRC-DISC")
            .expect("span source group keyed at drain time");
        assert!(
            group.iter().any(|(id, _)| id == "SIB-DISC"),
            "disconnected sibling retained in the source group: {group:?}"
        );
        assert!(
            group.iter().any(|(id, _)| id == "SRC-DISC"),
            "span source itself in its group: {group:?}"
        );
    }

    #[test]
    fn drain_take_mirrors_notes_before_returning_so_no_snapshot_window_loses_them() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let host = crate::host::WallpaperHost::new();

        // Restart note: the production take drains AND mirrors under one
        // hold, so by the time it returns the queued note is gone from
        // `MANUAL_NOTES` and the entry-less restart flag already carries
        // its effect — no window where `live_reset_snapshot` sees neither.
        let restart_id = "TAKE-MIRROR-RESTART";
        note_manual_rotation(Some(restart_id), true);
        assert!(queued_playlist_restart_pending(restart_id));
        let (notes, _snapshot, _groups) = take_manual_notes_with_snapshot_and_routed_groups(
            None,
            std::slice::from_ref(&restart_id.to_string()),
            std::slice::from_ref(&restart_id.to_string()),
        );
        assert!(notes.iter().any(|note| {
            note.monitor_id.as_deref() == Some(restart_id) && note.restart_playlist
        }));
        assert!(!queued_playlist_restart_pending(restart_id));
        assert!(
            live_playlist_restart_pending(restart_id),
            "the drained restart is mirrored by the take itself"
        );
        let snap = live_reset_snapshot(&host, restart_id, &WallpaperSource::PhotoApi);
        assert!(snap.entryless_playlist_restart_pending);
        assert!(!snap.queued_playlist_restart_pending);
        LIVE_PENDING_PLAYLIST_RESTARTS.lock().remove(restart_id);
        LIVE_DRAINED_MANUAL_NOTES
            .lock()
            .remove(&(restart_id.to_string(), true));

        // Non-restart note: its revert effect is likewise mirrored by the
        // take (the drained set), so the snapshot still reports the
        // rollback base after the note leaves `MANUAL_NOTES`.
        let revert_id = "TAKE-MIRROR-REVERT";
        let source = WallpaperSource::Playlist {
            playlist_id: "p1".to_string(),
        };
        LIVE_POSITION_PREV
            .lock()
            .insert(revert_id.to_string(), ("p1".to_string(), 1));
        note_manual_rotation(Some(revert_id), false);
        let (notes, _snapshot, _groups) = take_manual_notes_with_snapshot_and_routed_groups(
            None,
            std::slice::from_ref(&revert_id.to_string()),
            std::slice::from_ref(&revert_id.to_string()),
        );
        assert!(notes.iter().any(|note| {
            note.monitor_id.as_deref() == Some(revert_id) && !note.restart_playlist
        }));
        let snap = live_reset_snapshot(&host, revert_id, &source);
        assert_eq!(
            snap.manual_revert_index,
            Some(1),
            "the drained non-restart note still reverts in the snapshot window"
        );
        LIVE_POSITION_PREV.lock().remove(revert_id);
        LIVE_DRAINED_MANUAL_NOTES
            .lock()
            .remove(&(revert_id.to_string(), false));
    }

    #[test]
    fn absent_sibling_does_not_get_the_noted_monitors_playlist_restart() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = vec![playlist_tick("SRC", &p), playlist_tick("SIB", &p)];
        let mut sch = RotationScheduler::new(0);
        sch.restore_positions(HashMap::from([
            ("SRC".to_string(), ("p1".to_string(), 0)),
            ("SIB".to_string(), ("p1".to_string(), 1)),
        ]));
        let launch = sch.plan(t0, &ticks, 0, false); // SRC 0->1, SIB 1->2
        assert_eq!(sch.playlist_index("SIB"), Some(2));
        assert!(launch.iter().any(|plan| plan.monitor_id == "SIB"));
        let groups: HashMap<String, Vec<(String, u64)>> = [(
            "SRC".to_string(),
            vec![("SRC".to_string(), 0), ("SIB".to_string(), 0)],
        )]
        .into_iter()
        .collect();
        sch.note_manual(ManualNote {
            monitor_id: Some("SRC".into()),
            restart_playlist: true,
        });
        let _plans = sch.plan_inner(
            secs(t0, 1),
            &[playlist_tick("SRC", &p)],
            0,
            false,
            None,
            None,
            Some(&groups),
        );
        // SRC (noted, present) restarts at the first item; absent SIB only
        // reverts to its displayed item (1) — no restart flag, no reset to 0.
        assert_eq!(sch.playlist_index("SRC"), Some(0));
        assert_eq!(sch.playlist_index("SIB"), Some(1));
        assert!(
            !sch.monitors.get("SIB").unwrap().restart_playlist_pending,
            "sibling must not inherit the restart flag"
        );
    }

    #[test]
    fn rollback_released_deferred_advance_requeues_with_the_deferred_mark() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        let launch = sch.plan(t0, &ticks, 0, false); // advance 0 -> 1, deferred
        assert!(sch.take_persistable_position_changes(&launch).is_empty());
        assert!(sch.revision_deferred_positions.contains("A"));
        for _ in 0..=MAX_RETRIES {
            sch.note_failed(launch[0].clone(), t0);
        }
        // Rollback released the mark; the queued pre-advance keeps its
        // deferred tag (the exhausted plan's seq) while the rollback
        // change itself is free.
        assert!(!sch.revision_deferred_positions.contains("A"));
        let drained = sch.take_persistable_position_changes_with_origins(&[]);
        assert_eq!(
            drained,
            vec![
                (("A".to_string(), "p1".to_string(), 1), Some(launch[0].seq)),
                (("A".to_string(), "p1".to_string(), 0), None),
            ]
        );
        // A failed persist of the deferred advance restores the mark, so
        // it is held (not freely persistable) on the next tick.
        sch.queue_position_change_with_origin("A".into(), "p1".into(), 1, true);
        assert!(sch.revision_deferred_positions.contains("A"));
        assert!(
            sch.take_persistable_position_changes(&[]).is_empty(),
            "re-queued deferred advance stays held"
        );
    }

    #[test]
    fn supervisor_seed_unions_entry_ful_and_entry_less_restarts() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        {
            let mut live = LIVE_SCHEDULES.lock();
            live.insert(
                "SUP-FULL".to_string(),
                LiveScheduleMirror {
                    playlist_index: 0,
                    source: WallpaperSource::PhotoApi,
                    restart_playlist_pending: true,
                    restore_pending: false,
                },
            );
            live.insert(
                "SUP-NONE".to_string(),
                LiveScheduleMirror {
                    playlist_index: 0,
                    source: WallpaperSource::PhotoApi,
                    restart_playlist_pending: false,
                    restore_pending: false,
                },
            );
        }
        LIVE_PENDING_PLAYLIST_RESTARTS
            .lock()
            .insert("SUP-EMPTY".to_string());
        let pending = supervisor_pending_playlist_restarts();
        assert!(
            pending.contains("SUP-FULL"),
            "entry-ful deferred restart kept"
        );
        assert!(
            pending.contains("SUP-EMPTY"),
            "entry-less deferred restart kept"
        );
        assert!(!pending.contains("SUP-NONE"));
        // The union is written back before the mirrors clear, so the
        // entry-ful restart stays visible to controls (and survives a
        // second panic before the fresh scheduler's first plan).
        LIVE_SCHEDULES.lock().remove("SUP-FULL");
        LIVE_SCHEDULES.lock().remove("SUP-NONE");
        LIVE_PENDING_PLAYLIST_RESTARTS.lock().remove("SUP-EMPTY");
        assert!(
            live_playlist_restart_pending("SUP-FULL"),
            "entry-ful restart written back to the entry-less set"
        );
        clear_live_playlist_indices();
        assert!(
            live_playlist_restart_pending("SUP-FULL"),
            "restart survives the mirror clear"
        );
        LIVE_PENDING_PLAYLIST_RESTARTS.lock().remove("SUP-FULL");
    }

    #[test]
    fn reconnect_requeues_a_pending_photo_draw_retry() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(
            PlaylistMode::Mixed,
            vec![ws("a"), PlaylistItem::PhotoApiDraw, ws("c")],
        );
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        let launch = s.plan(t0, &ticks, 0, false);
        assert!(matches!(
            &launch[0].action,
            RotationAction::ShowPlaylistItem {
                index: 1,
                item: PlaylistItem::PhotoApiDraw,
                ..
            }
        ));
        s.note_failed(launch[0].clone(), t0);
        assert_eq!(s.retries.len(), 1);
        // A full tick while disconnected must not drop the pending retry...
        assert!(s.plan(secs(t0, 1), &[], 0, false).is_empty());
        assert_eq!(s.retries.len(), 1, "retry survives the disconnected tick");
        // ...and the reconnect restore (bridge note) before the retry is due must
        // re-emit the draw, not resume the advanced slot.
        s.mark_disconnected("A");
        let plans = s.plan(secs(t0, 10), &ticks, 0, false);
        assert_eq!(plans.len(), 1);
        assert!(!plans[0].resumed, "pending draw is requeued, not resumed");
        assert!(
            plan_runs_despite_suspended(&plans[0]),
            "the re-emitted draw runs despite suspension like a Restore: its \
             retry was already consumed at plan time, so a suspended drop \
             would lose it forever"
        );
        assert!(!plan_runs_despite_suspended(&launch[0]));
        assert!(matches!(
            &plans[0].action,
            RotationAction::ShowPlaylistItem {
                index: 1,
                item: PlaylistItem::PhotoApiDraw,
                ..
            }
        ));
        assert!(s.retries.is_empty(), "retry consumed by the re-emission");
        assert_eq!(s.playlist_index("A"), Some(1));
    }

    #[test]
    fn retry_emission_resets_playlist_index_to_the_retry_plan() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        let launch = s.plan(t0, &ticks, 0, false);
        s.take_position_changes();
        s.note_failed(launch[0].clone(), t0);
        // Diverge the in-memory position from the stored retry plan's index.
        s.monitors.get_mut("A").unwrap().playlist_index = 0;
        let plans = s.plan(secs(t0, 45), &ticks, 0, false);
        assert_eq!(plans.len(), 1);
        assert!(matches!(
            plans[0].action,
            RotationAction::ShowPlaylistItem { index: 1, .. }
        ));
        assert_eq!(s.playlist_index("A"), Some(1));
    }

    #[test]
    fn plan_sequence_survives_a_supervisor_restart() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let monitors = [photo_tick("SEQ-MON", 60)];
        let mut before = RotationScheduler::new(0);
        let launch = before.plan(t0, &monitors, 0, false);
        assert_eq!(launch.len(), 1);
        // Supervisor restart: a fresh scheduler must not restart the sequence,
        // or the surviving detached outcome below would not read as stale.
        let mut after = RotationScheduler::new(0);
        after.launched = true;
        let newer = after.plan(secs(t0, 60), &monitors, 0, false);
        assert_eq!(newer.len(), 1);
        assert!(
            newer[0].seq > launch[0].seq,
            "sequence is process-lifetime: {} > {}",
            newer[0].seq,
            launch[0].seq
        );
        note_outcome(
            &mut after,
            launch[0].clone(),
            PLAN_FAILED,
            secs(t0, 60),
            true,
        );
        assert!(after.retries.is_empty(), "pre-restart outcome is stale");
        note_outcome(
            &mut after,
            newer[0].clone(),
            PLAN_FAILED,
            secs(t0, 60),
            true,
        );
        assert_eq!(after.retries.len(), 1);
    }

    #[test]
    fn forced_next_for_an_absent_monitor_is_requeued_until_it_appears() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let mut s = RotationScheduler::new(0);
        s.plan(t0, &[photo_tick("A", 60)], 0, false);
        s.note_force_next("ABSENT");
        // Absent this tick: the press is kept, not dropped with the taken list.
        assert!(s
            .plan(secs(t0, 1), &[photo_tick("A", 60)], 0, false)
            .is_empty());
        assert!(s.forced.iter().any(|(id, _)| id == "ABSENT"));
        // It appears: the restore branch owns this tick and requeues the press...
        let ticks = [photo_tick("A", 60), playlist_tick("ABSENT", &p)];
        let plans = s.plan(secs(t0, 2), &ticks, 0, false);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].monitor_id, "ABSENT");
        // ...and the next tick advances it.
        let plans = s.plan(secs(t0, 3), &ticks, 0, false);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].monitor_id, "ABSENT");
        assert_eq!(plans[0].trigger, RotationTrigger::Manual);
        // The restore showed item 0; the forced press advances from there.
        assert!(matches!(
            plans[0].action,
            RotationAction::ShowPlaylistItem { index: 1, .. }
        ));
    }

    #[test]
    fn stale_forced_next_for_an_absent_monitor_is_dropped() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let mut s = RotationScheduler::new(0);
        s.plan(t0, &[photo_tick("A", 60)], 0, false);
        // Press stamped at request time (as `request_next` queues it), not at
        // the draining tick: aged out by the bound below.
        s.note_force_next_at("GONE", t0);
        s.plan(
            t0 + MAX_FORCED_NEXT_AGE + Duration::from_secs(1),
            &[photo_tick("A", 60)],
            0,
            false,
        );
        assert!(
            s.forced.iter().all(|(id, _)| id != "GONE"),
            "press older than the bound is dropped: {:?}",
            s.forced
        );
    }

    #[test]
    fn pre_launch_forced_presses_age_out_on_the_empty_monitors_early_return() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let mut s = RotationScheduler::new(0);
        s.note_force_next_at("A", t0);
        let fresh_at = t0 + MAX_FORCED_NEXT_AGE - Duration::from_secs(10);
        s.note_force_next_at("A", fresh_at);
        // Pre-launch ticks with no monitors known yet: the stale press ages
        // out on the early return instead of waiting for a tick that
        // examines it (which would burst-apply both presses at launch).
        let now = t0 + MAX_FORCED_NEXT_AGE + Duration::from_secs(1);
        assert!(s.plan(now, &[], 0, false).is_empty());
        assert_eq!(
            s.forced,
            vec![("A".to_string(), fresh_at)],
            "only the fresh press survives the pre-launch aging: {:?}",
            s.forced
        );
        // The launch rotation owns the first tick that sees the display
        // (advancing the seed to index 1) and requeues the press; the next
        // tick advances exactly once more.
        let ticks = [playlist_tick("A", &p)];
        let launch = s.plan(now + Duration::from_secs(1), &ticks, 0, false);
        assert_eq!(launch.len(), 1);
        let manual = s.plan(now + Duration::from_secs(2), &ticks, 0, false);
        assert_eq!(manual.len(), 1);
        assert_eq!(manual[0].trigger, RotationTrigger::Manual);
        assert!(matches!(
            manual[0].action,
            RotationAction::ShowPlaylistItem { index: 2, .. }
        ));
        assert!(
            s.plan(now + Duration::from_secs(3), &ticks, 0, false)
                .is_empty(),
            "the aged-out press must not burst-apply a second advance"
        );
    }

    #[test]
    fn fresh_position_push_dedupes_and_clears_persist_backoff() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        s.plan(t0, &ticks, 0, false);
        let entry = ("A".to_string(), "p1".to_string(), 1);
        assert_eq!(s.position_changes, vec![entry.clone()]);
        // A failed-persist backoff stands for the queued entry, and the
        // recorded position diverges again (a later advance to the same
        // slot re-queues through the fresh-change path).
        s.position_persist_attempts.insert(entry.clone(), 2);
        s.position_persist_retry_at
            .insert(entry.clone(), t0 + Duration::from_secs(600));
        s.deferred_tags.insert(entry.clone(), 4242);
        s.positions.insert("A".to_string(), ("p1".to_string(), 0));
        s.plan(secs(t0, 1), &ticks, 0, false);
        assert_eq!(
            s.position_changes,
            vec![entry.clone()],
            "the fresh push dedupes instead of queueing a duplicate"
        );
        assert!(
            !s.position_persist_attempts.contains_key(&entry)
                && !s.position_persist_retry_at.contains_key(&entry),
            "a truly fresh change clears the failed-persist backoff"
        );
        assert!(
            !s.deferred_tags.contains_key(&entry),
            "the fresh queue is untagged (the drain re-tags by owning plan)"
        );
    }

    #[test]
    fn forced_next_clearing_a_retry_keeps_the_displayed_rollback_base() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false);
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 0)));
        // The launch advance (to unshown index 1) fails; a forced Next clears its
        // retry and advances again. The rollback base must stay the displayed
        // index 0, not be overwritten with the failed plan's unshown index 1.
        s.note_failed(launch[0].clone(), t0);
        s.note_force_next("A");
        let plans = s.plan(secs(t0, 1), &ticks, 0, false);
        assert_eq!(plans.len(), 1);
        assert!(matches!(
            plans[0].action,
            RotationAction::ShowPlaylistItem { index: 2, .. }
        ));
        assert_eq!(
            s.position_prev.get("A"),
            Some(&("p1".into(), 0)),
            "failed advance's unshown index must not become the rollback base"
        );
    }

    #[test]
    fn forced_next_discards_the_cleared_retry_deferred_entry() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false); // advance 0 -> 1, deferred
        assert!(s.take_persistable_position_changes(&launch).is_empty());
        assert_eq!(
            s.deferred_tags.get(&("A".to_string(), "p1".to_string(), 1)),
            Some(&launch[0].seq)
        );
        s.note_failed(launch[0].clone(), t0);
        // Forced Next clears the retry and advances 1 -> 2: the cleared
        // retry's deferred entry (dead seq once the forced plan stamps)
        // must be discarded slot-scoped at emission, or it strands queued
        // and blocks the deferred mark past the forced success.
        s.note_force_next("A");
        let plans = s.plan(secs(t0, 1), &ticks, 0, false);
        assert_eq!(plans.len(), 1);
        assert!(matches!(
            plans[0].action,
            RotationAction::ShowPlaylistItem { index: 2, .. }
        ));
        assert!(
            !s.deferred_tags
                .contains_key(&("A".to_string(), "p1".to_string(), 1)),
            "cleared retry's deferred entry must be discarded at forced emission"
        );
        assert_eq!(
            s.position_changes,
            vec![("A".to_string(), "p1".to_string(), 2)]
        );
        assert!(s.take_persistable_position_changes(&plans).is_empty());
        s.note_succeeded(&plans[0]);
        assert!(
            !s.revision_deferred_positions.contains("A"),
            "forced success must not stay blocked by the dead-tagged entry"
        );
        assert_eq!(
            s.take_deferred_position_changes("A", plans[0].seq, false),
            vec![(("A".to_string(), "p1".to_string(), 2), plans[0].seq)]
        );
    }

    #[test]
    fn restore_falling_back_to_a_different_slot_discards_the_retry_entry() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false); // advance 0 -> 1
        assert!(s.take_persistable_position_changes(&launch).is_empty());
        s.note_succeeded(&launch[0]);
        assert_eq!(
            s.take_deferred_position_changes("A", launch[0].seq, false)
                .len(),
            1
        );
        let advanced = s.plan(secs(t0, 60), &ticks, 0, false); // advance 1 -> 2
        assert!(s.take_persistable_position_changes(&advanced).is_empty());
        let retry_seq = advanced[0].seq;
        assert_eq!(
            s.deferred_tags.get(&("A".to_string(), "p1".to_string(), 2)),
            Some(&retry_seq)
        );
        s.note_failed(advanced[0].clone(), secs(t0, 60));
        assert_eq!(s.retries.len(), 1);
        // Disconnect, then reconnect after the retry's slot was edited
        // away: the restore consumes the pending retry but falls back to
        // index 0 instead of re-emitting the (non-draw) retry. Its
        // deferred entry, tagged with the retry's dead seq, must be
        // discarded or it strands past the restore success.
        s.mark_disconnected("A");
        let edited = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b")]);
        let plans = s.plan(secs(t0, 120), &[playlist_tick("A", &edited)], 0, false);
        assert_eq!(plans.len(), 1);
        assert!(matches!(
            plans[0].action,
            RotationAction::ShowPlaylistItem { index: 0, .. }
        ));
        assert!(s.retries.is_empty(), "retry consumed by the restore");
        assert!(
            !s.deferred_tags
                .contains_key(&("A".to_string(), "p1".to_string(), 2)),
            "retry entry for the superseded slot must be discarded"
        );
        assert_eq!(
            s.position_changes,
            vec![("A".to_string(), "p1".to_string(), 0)]
        );
        assert!(s.take_persistable_position_changes(&plans).is_empty());
        s.note_succeeded(&plans[0]);
        assert!(!s.revision_deferred_positions.contains("A"));
    }

    #[test]
    fn timer_advance_discards_detached_prior_deferred_entry() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false); // advance 0 -> 1, deferred
        assert!(s.take_persistable_position_changes(&launch).is_empty());
        assert_eq!(
            s.deferred_tags.get(&("A".to_string(), "p1".to_string(), 1)),
            Some(&launch[0].seq)
        );
        // The launch advance keeps running detached; the next timer
        // advance supersedes it. Its deferred entry must be discarded
        // slot-scoped at emission — the new stamp kills its seq, so it
        // would otherwise strand after the new advance's success.
        assert!(!note_outcome(
            &mut s,
            launch[0].clone(),
            PLAN_STILL_RUNNING,
            t0,
            true
        ));
        let second = s.plan(secs(t0, 60), &ticks, 0, false); // advance 1 -> 2
        assert_eq!(second.len(), 1);
        assert!(matches!(
            second[0].action,
            RotationAction::ShowPlaylistItem { index: 2, .. }
        ));
        assert!(
            !s.deferred_tags
                .contains_key(&("A".to_string(), "p1".to_string(), 1)),
            "detached prior's deferred entry must be discarded at timer emission"
        );
        assert_eq!(
            s.position_changes,
            vec![("A".to_string(), "p1".to_string(), 2)]
        );
        assert!(s.take_persistable_position_changes(&second).is_empty());
        s.note_succeeded(&second[0]);
        assert!(!s.revision_deferred_positions.contains("A"));
        assert_eq!(
            s.take_deferred_position_changes("A", second[0].seq, false),
            vec![(("A".to_string(), "p1".to_string(), 2), second[0].seq)]
        );
    }

    #[test]
    fn timer_advance_discards_post_exhaustion_no_base_deferred_entry() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false); // advance 0 -> 1, deferred
        assert!(s.take_persistable_position_changes(&launch).is_empty());
        // Exhaust the advance with no rollback base standing: no rollback
        // change queues and the deferred entry/mark stay. The next timer
        // advance supersedes the exhausted seq, so its entry must be
        // discarded slot-scoped at emission.
        s.position_prev.remove("A");
        for _ in 0..=MAX_RETRIES {
            s.note_failed(launch[0].clone(), t0);
        }
        assert!(s.retries.is_empty());
        assert!(s.revision_deferred_positions.contains("A"));
        assert_eq!(
            s.deferred_tags.get(&("A".to_string(), "p1".to_string(), 1)),
            Some(&launch[0].seq)
        );
        let plans = s.plan(secs(t0, 60), &ticks, 0, false); // advance 1 -> 2
        assert_eq!(plans.len(), 1);
        assert!(
            !s.deferred_tags
                .contains_key(&("A".to_string(), "p1".to_string(), 1)),
            "post-exhaustion prior's deferred entry must be discarded at timer emission"
        );
        assert_eq!(
            s.position_changes,
            vec![("A".to_string(), "p1".to_string(), 2)]
        );
    }

    #[test]
    fn timer_advance_discards_exhausted_latest_behind_a_detached_prior() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(
            PlaylistMode::Mixed,
            vec![ws("a"), ws("b"), ws("c"), ws("d")],
        );
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false); // advance 0 -> 1, detached below
        assert!(s.take_persistable_position_changes(&launch).is_empty());
        assert!(!note_outcome(
            &mut s,
            launch[0].clone(),
            PLAN_STILL_RUNNING,
            t0,
            true
        ));
        // The next timer advance supersedes the detached launch advance;
        // its entry is discarded at emission and the detached plan stays
        // tracked (its real outcome has not been drained).
        let second = s.plan(secs(t0, 60), &ticks, 0, false); // advance 1 -> 2
        assert_eq!(second.len(), 1);
        assert!(s.detached_in_flight.contains_key("A"));
        assert!(s.take_persistable_position_changes(&second).is_empty());
        assert_eq!(
            s.deferred_tags.get(&("A".to_string(), "p1".to_string(), 2)),
            Some(&second[0].seq)
        );
        // Exhaust the second advance with no rollback base standing: its
        // deferred entry stays queued tagged with the exhausted (latest)
        // seq, behind the still-tracked older detached plan.
        s.position_prev.remove("A");
        for _ in 0..=MAX_RETRIES {
            s.note_failed(second[0].clone(), t0);
        }
        assert!(s.retries.is_empty());
        assert!(s.detached_in_flight.contains_key("A"));
        assert_eq!(s.latest_seq.get("A"), Some(&second[0].seq));
        // The next timer advance must capture the exhausted latest seq
        // too — not only the detached prior — and discard its entry.
        let plans = s.plan(secs(t0, 120), &ticks, 0, false); // advance 2 -> 3
        assert_eq!(plans.len(), 1);
        assert!(
            !s.deferred_tags
                .contains_key(&("A".to_string(), "p1".to_string(), 2)),
            "exhausted latest's retagged entry must be discarded at timer emission"
        );
        assert_eq!(
            s.position_changes,
            vec![("A".to_string(), "p1".to_string(), 3)]
        );
    }

    #[test]
    fn superseded_seqs_in_negative_guards() {
        // Direct guard coverage for `superseded_seqs_in` (slice-97.8): the
        // integration legs cover the timer/AppLaunch/forced captures, these
        // pin when the latest stamped seq must NOT be captured.
        fn run(
            detached: &[u64],
            rollback_base: bool,
            latest: Option<u64>,
            failures: bool,
            retagged: bool,
        ) -> Vec<u64> {
            let detached_map: HashMap<String, Vec<(u64, Option<usize>)>> = HashMap::from([(
                "A".to_string(),
                detached.iter().map(|seq| (*seq, None)).collect(),
            )]);
            let position_prev: HashMap<String, (String, usize)> = if rollback_base {
                HashMap::from([("A".to_string(), ("p1".to_string(), 0))])
            } else {
                HashMap::new()
            };
            let latest_seq: HashMap<String, u64> = latest
                .map(|seq| HashMap::from([("A".to_string(), seq)]))
                .unwrap_or_default();
            let failures_map: HashMap<String, u8> = if failures {
                HashMap::from([("A".to_string(), 1)])
            } else {
                HashMap::new()
            };
            let deferred_tags: HashMap<(String, String, usize), u64> = if retagged {
                HashMap::from([(("A".to_string(), "p1".to_string(), 1), 9)])
            } else {
                HashMap::new()
            };
            RotationScheduler::superseded_seqs_in(
                &detached_map,
                &position_prev,
                &latest_seq,
                &deferred_tags,
                &failures_map,
                "A",
            )
        }
        // Rollback base standing: latest is never captured (its rollback /
        // retry bookkeeping still owns it), detached seqs still are.
        assert_eq!(run(&[3], true, Some(9), false, true), vec![3]);
        assert_eq!(run(&[], true, Some(9), false, true), Vec::<u64>::new());
        // Latest already tracked detached: captured once, not duplicated.
        assert_eq!(run(&[9, 3], false, Some(9), false, true), vec![9, 3]);
        // Detached tracked + failure count standing (a retry is pending):
        // latest is the pending retry's seq, captured neither when its
        // entry is retagged with it nor when it is not.
        assert_eq!(run(&[3], false, Some(9), true, true), vec![3]);
        assert_eq!(run(&[3], false, Some(9), true, false), vec![3]);
        // Detached tracked, no failures, but nothing retagged to the
        // latest seq: not the completed-exhausted shape, not captured.
        assert_eq!(run(&[3], false, Some(9), false, false), vec![3]);
        // No latest stamped at all: detached seqs only.
        assert_eq!(run(&[3], false, None, false, false), vec![3]);
        // Positive controls: exhausted latest behind a detached prior is
        // captured; with nothing detached the latest is captured outright.
        assert_eq!(run(&[3], false, Some(9), false, true), vec![3, 9]);
        assert_eq!(run(&[], false, Some(9), true, false), vec![9]);
        // Another monitor's detached/latest state never leaks in.
        let detached_other: HashMap<String, Vec<(u64, Option<usize>)>> =
            HashMap::from([("B".to_string(), vec![(5, None)])]);
        let latest_other: HashMap<String, u64> = HashMap::from([("B".to_string(), 9)]);
        assert_eq!(
            RotationScheduler::superseded_seqs_in(
                &detached_other,
                &HashMap::new(),
                &latest_other,
                &HashMap::new(),
                &HashMap::new(),
                "A",
            ),
            Vec::<u64>::new()
        );
    }

    #[test]
    fn app_launch_branch_discards_detached_prior_deferred_entry() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        // A detached prior advance from a previous scheduler instance
        // (its outcome drained before this scheduler's first plan) owns a
        // deferred entry for slot 2. The launch rotation advances 0 -> 1
        // and its stamp kills the detached seq, so the AppLaunch branch
        // must discard that entry slot-scoped at emission.
        let detached_seq = 424_242;
        s.detached_in_flight
            .insert("A".to_string(), vec![(detached_seq, Some(2))]);
        let stale_entry = ("A".to_string(), "p1".to_string(), 2);
        s.position_changes.push(stale_entry.clone());
        s.deferred_tags.insert(stale_entry.clone(), detached_seq);
        s.revision_deferred_positions.insert("A".to_string());
        let plans = s.plan(t0, &ticks, 0, false); // first plan: launch advance 0 -> 1
        assert_eq!(plans.len(), 1);
        assert!(matches!(
            plans[0].action,
            RotationAction::ShowPlaylistItem { index: 1, .. }
        ));
        assert!(
            !s.deferred_tags.contains_key(&stale_entry),
            "detached prior's deferred entry must be discarded at AppLaunch emission"
        );
        assert_eq!(
            s.position_changes,
            vec![("A".to_string(), "p1".to_string(), 1)]
        );
        assert!(!s.revision_deferred_positions.contains("A"));
    }

    #[test]
    fn forced_next_discards_detached_prior_deferred_entry() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false); // advance 0 -> 1, deferred
        assert!(s.take_persistable_position_changes(&launch).is_empty());
        assert_eq!(
            s.deferred_tags.get(&("A".to_string(), "p1".to_string(), 1)),
            Some(&launch[0].seq)
        );
        // The launch advance keeps running detached (no retry stands, so
        // only the detached capture at the forced site can discard its
        // entry when the forced plan's stamp kills its seq).
        assert!(!note_outcome(
            &mut s,
            launch[0].clone(),
            PLAN_STILL_RUNNING,
            t0,
            true
        ));
        assert!(s
            .detached_in_flight
            .get("A")
            .is_some_and(|entries| entries.iter().any(|(seq, _)| *seq == launch[0].seq)));
        s.note_force_next("A");
        let plans = s.plan(secs(t0, 1), &ticks, 0, false); // forced advance 1 -> 2
        assert_eq!(plans.len(), 1);
        assert!(matches!(
            plans[0].action,
            RotationAction::ShowPlaylistItem { index: 2, .. }
        ));
        assert!(
            !s.deferred_tags
                .contains_key(&("A".to_string(), "p1".to_string(), 1)),
            "detached prior's deferred entry must be discarded at forced emission"
        );
        assert_eq!(
            s.position_changes,
            vec![("A".to_string(), "p1".to_string(), 2)]
        );
        assert!(s.take_persistable_position_changes(&plans).is_empty());
        s.note_succeeded(&plans[0]);
        assert!(!s.revision_deferred_positions.contains("A"));
    }

    #[test]
    fn note_outcome_acceptance_gates_the_caller_persist() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false); // advance 0 -> 1
                                                   // A success outcome at the current revision is accepted.
        assert!(note_outcome(
            &mut s,
            launch[0].clone(),
            PlanOutcome::default(),
            t0,
            true
        ));
        let plans = s.plan(secs(t0, 60), &ticks, 0, false); // advance 1 -> 2
        assert_eq!(s.position_prev.get("A"), Some(&("p1".to_string(), 1)));
        // An edit landing after emission but before confirmation must make
        // `note_outcome` reject the success (revision-dropped failure
        // path), so the caller never persists the deferred advance into
        // the edited playlist's slot.
        invalidate_playlist_cache();
        assert!(!playlist_revision_current(&plans[0]));
        assert!(!note_outcome(
            &mut s,
            plans[0].clone(),
            PlanOutcome::default(),
            secs(t0, 61),
            true
        ));
        assert_eq!(
            s.position_prev.get("A"),
            Some(&("p1".to_string(), 1)),
            "rejected success keeps the rollback base"
        );
        assert_eq!(
            s.retries.len(),
            1,
            "rejected success is retried immediately"
        );
        assert_eq!(s.retries[0].1, secs(t0, 61));
    }

    #[test]
    fn manual_rotation_bumps_the_generation_plans_are_checked_against() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let mut mine = photo_plan("GEN-MINE");
        let mut other = photo_plan("GEN-OTHER");
        // Stamp what `plan` would stamp now (the global generation may
        // already have moved in an earlier test), then a same-source
        // manual re-apply (which the persisted-source recheck in
        // `execute_plan` cannot see).
        let (gen, global) = manual_generations_for("GEN-MINE");
        mine.manual_generation = gen;
        mine.manual_global_generation = global;
        let (other_gen, other_global) = manual_generations_for("GEN-OTHER");
        other.manual_generation = other_gen;
        other.manual_global_generation = other_global;
        assert!(manual_generation_current(&mine));
        assert!(manual_generation_current(&other));
        note_manual_rotation(Some("GEN-MINE"), true);
        assert!(
            !manual_generation_current(&mine),
            "manual note after emission supersedes the plan"
        );
        assert!(
            manual_generation_current(&other),
            "another monitor's manual note does not supersede this plan"
        );
        note_manual_rotation(None, false);
        assert!(
            !manual_generation_current(&other),
            "a global manual note (None) supersedes every Photo API plan"
        );
        // The global note is a photo rotation (`photo_rotate_next(None)`): it
        // does not supersede non-photo plans, but a per-monitor note still does.
        let mut workshop_plan = photo_plan("GEN-WS");
        workshop_plan.source = WallpaperSource::Workshop {
            wallpaper_id: "w".into(),
        };
        let (gen, global) = manual_generations_for("GEN-WS");
        workshop_plan.manual_generation = gen;
        workshop_plan.manual_global_generation = global;
        note_manual_rotation(None, false);
        assert!(
            manual_generation_current(&workshop_plan),
            "a global photo note does not supersede a Workshop plan"
        );
        note_manual_rotation(Some("GEN-WS"), true);
        assert!(
            !manual_generation_current(&workshop_plan),
            "a per-monitor manual note supersedes any plan for that monitor"
        );
        let _ = take_manual_notes();
    }

    #[test]
    fn routed_span_generations_supersede_a_sibling_plan() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        // A plan for a spanned sibling, stamped with its whole routed group
        // (itself, the span source, and a fellow sibling) as `run_tick` does.
        let mut plan = photo_plan("GEN-SIB-PLAN");
        let (gen, global) = manual_generations_for("GEN-SIB-PLAN");
        plan.manual_generation = gen;
        plan.manual_global_generation = global;
        plan.manual_routed_generations = ["GEN-SIB-PLAN", "GEN-SPAN-SRC", "GEN-SIB-OTHER"]
            .iter()
            .map(|id| (id.to_string(), manual_generations_for(id).0))
            .collect();
        assert!(manual_generation_current(&plan));
        assert!(manual_generation_current_routed(
            &plan,
            Some("GEN-SPAN-SRC")
        ));
        // A manual bump on the routed span source supersedes the sibling's
        // plan even though the sibling's own generation is unchanged.
        note_manual_rotation(Some("GEN-SPAN-SRC"), true);
        assert!(
            !manual_generation_current(&plan),
            "span-source manual note supersedes a sibling plan through the routed entry"
        );

        let mut plan = photo_plan("GEN-SIB-PLAN2");
        let (gen, global) = manual_generations_for("GEN-SIB-PLAN2");
        plan.manual_generation = gen;
        plan.manual_global_generation = global;
        plan.manual_routed_generations = ["GEN-SIB-PLAN2", "GEN-SPAN-SRC2", "GEN-SIB-OTHER2"]
            .iter()
            .map(|id| (id.to_string(), manual_generations_for(id).0))
            .collect();
        // A manual bump on a fellow sibling sharing the routed entry too.
        note_manual_rotation(Some("GEN-SIB-OTHER2"), false);
        assert!(
            !manual_generation_current(&plan),
            "sibling manual note supersedes a plan through the shared routed entry"
        );
        // Routing moved off the stamped group: superseded at execute.
        let mut plan = photo_plan("GEN-SIB-PLAN3");
        let (gen, global) = manual_generations_for("GEN-SIB-PLAN3");
        plan.manual_generation = gen;
        plan.manual_global_generation = global;
        plan.manual_routed_generations = vec![("GEN-SIB-PLAN3".to_string(), gen)];
        assert!(manual_generation_current_routed(
            &plan,
            Some("GEN-SIB-PLAN3")
        ));
        assert!(
            !manual_generation_current_routed(&plan, Some("GEN-ELSEWHERE")),
            "a routed entry outside the stamped group supersedes the plan"
        );
        let _ = take_manual_notes();
    }

    #[test]
    fn global_generation_supersedes_routed_group_plans_of_any_source() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let _ = take_manual_notes();
        // A non-PhotoApi plan stamped with its routed group (it draws the
        // shared routed entry): a global photo note supersedes it even
        // though its own source is Workshop/Playlist.
        for (id, source) in [
            (
                "GEN-GLOBAL-ROUTE-WS",
                WallpaperSource::Workshop {
                    wallpaper_id: "w".into(),
                },
            ),
            (
                "GEN-GLOBAL-ROUTE-PL",
                WallpaperSource::Playlist {
                    playlist_id: "p".into(),
                },
            ),
        ] {
            let mut plan = photo_plan(id);
            plan.source = source;
            let (gen, global) = manual_generations_for(id);
            plan.manual_generation = gen;
            plan.manual_global_generation = global;
            // A multi-monitor routed group (this monitor plus the span
            // source it draws): only this shape is a routed-group plan.
            let routed_source = format!("{id}-SRC");
            plan.manual_routed_generations = vec![
                (id.to_string(), gen),
                (
                    routed_source.clone(),
                    manual_generations_for(&routed_source).0,
                ),
            ];
            assert!(
                manual_generation_current(&plan),
                "{id}: routed-group plan current before the global note"
            );
            note_manual_rotation(None, false);
            assert!(
                !manual_generation_current(&plan),
                "{id}: global note supersedes a routed-group plan of any source"
            );
            // Re-stamp at the new global: a fresh routed-group plan of the
            // same source is current again.
            let (_, global) = manual_generations_for(id);
            plan.manual_global_generation = global;
            assert!(manual_generation_current(&plan));
        }
        // A non-routed Workshop plan is still not superseded by the global
        // note (covered in `manual_rotation_bumps...`): no stamped group.
        let mut plan = photo_plan("GEN-GLOBAL-NOROUTE");
        plan.source = WallpaperSource::Workshop {
            wallpaper_id: "w".into(),
        };
        let (gen, global) = manual_generations_for("GEN-GLOBAL-NOROUTE");
        plan.manual_generation = gen;
        plan.manual_global_generation = global;
        note_manual_rotation(None, false);
        assert!(manual_generation_current(&plan));
        // A singleton stamp (only the plan monitor itself) is not a
        // multi-monitor routed group: the global note must not supersede
        // it either (production stamps singleton groups empty).
        let mut singleton = photo_plan("GEN-GLOBAL-SINGLE");
        singleton.source = WallpaperSource::Workshop {
            wallpaper_id: "w".into(),
        };
        let (gen, global) = manual_generations_for("GEN-GLOBAL-SINGLE");
        singleton.manual_generation = gen;
        singleton.manual_global_generation = global;
        singleton.manual_routed_generations = vec![("GEN-GLOBAL-SINGLE".to_string(), gen)];
        note_manual_rotation(None, false);
        assert!(
            manual_generation_current(&singleton),
            "a singleton-stamped plan is not a routed-group plan for the global generation"
        );
        let _ = take_manual_notes();
    }

    #[test]
    fn late_joining_routed_sibling_generation_supersedes_a_stamped_plan() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let _ = take_manual_notes();
        // Snapshot group is {plan monitor, span source}; the sibling is
        // absent from the stamped generations.
        let mut plan = photo_plan("LATE6-PLAN");
        let (gen, global) = manual_generations_for("LATE6-PLAN");
        plan.manual_generation = gen;
        plan.manual_global_generation = global;
        plan.manual_routed_generations = vec![
            ("LATE6-PLAN".to_string(), gen),
            (
                "LATE6-SRC".to_string(),
                manual_generations_for("LATE6-SRC").0,
            ),
        ];
        let host = crate::host::WallpaperHost::new();
        host.set_span_source(Some("LATE6-SRC".into()));
        assert!(
            manual_generation_current_for_host(&plan, &host),
            "no late joiner yet: stamped group still current"
        );
        // The sibling joins the routed group after the snapshot and a
        // manual action bumps its generation: it is absent from the
        // stamped set, so only the current-group recheck can see it.
        host.set_runtime(
            "LATE6-SIB",
            crate::host::ActiveRuntime::Webview {
                kind: crate::host::WebviewKind::Web,
                label: "LATE6-SIB".into(),
                preview_path: None,
            },
            crate::models::UniversalAdjustments::default(),
            false,
        );
        note_manual_rotation(Some("LATE6-SIB"), false);
        assert!(
            !manual_generation_current_for_host(&plan, &host),
            "a late-joining sibling's manual bump supersedes through the \
             shared routed entry"
        );
        // A current-group member that never bumped (generation still the
        // `0` sentinel) does not supersede on its own.
        let never_bumped = vec!["LATE6-PLAN".to_string(), "LATE6-SRC".to_string()];
        assert!(manual_generation_current_routed_group(
            &plan,
            Some("LATE6-PLAN"),
            &never_bumped,
        ));
        let _ = take_manual_notes();
    }

    #[test]
    fn empty_stamp_plan_rechecks_the_live_routed_group() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let _ = take_manual_notes();
        // A singleton-at-emission plan carries an empty routed stamp. The
        // recheck must still derive the routed group live: a sibling that
        // joins the group afterwards and bumps its manual generation
        // supersedes through the shared entry, instead of the empty stamp
        // skipping the routed checks entirely.
        let mut plan = photo_plan("GL39-PLAN");
        let (gen, global) = manual_generations_for("GL39-PLAN");
        plan.manual_generation = gen;
        plan.manual_global_generation = global;
        assert!(plan.manual_routed_generations.is_empty());
        let host = crate::host::WallpaperHost::new();
        host.set_span_source(Some("GL39-SRC".into()));
        assert!(
            manual_generation_current_for_host(&plan, &host),
            "empty stamp, nobody bumped: current"
        );
        // The sibling joins the routed group after the stamp, then a
        // manual action bumps its generation.
        host.set_runtime(
            "GL39-SIB",
            crate::host::ActiveRuntime::Webview {
                kind: crate::host::WebviewKind::Web,
                label: "GL39-SIB".into(),
                preview_path: None,
            },
            crate::models::UniversalAdjustments::default(),
            false,
        );
        assert!(
            manual_generation_current_for_host(&plan, &host),
            "late joiner joins unbumped (generation 0): still current"
        );
        note_manual_rotation(Some("GL39-SIB"), false);
        assert!(
            !manual_generation_current_for_host(&plan, &host),
            "a late joiner's bump supersedes an empty-stamp plan via the \
             live routed group"
        );
        // The routed-entry check also applies to the implicit singleton
        // stamp: an entry outside it supersedes, the plan monitor's own
        // entry does not (group members unbumped here).
        assert!(manual_generation_current_routed_group(
            &plan,
            Some("GL39-PLAN"),
            &["GL39-PLAN".to_string(), "GL39-SRC".to_string()],
        ));
        assert!(!manual_generation_current_routed_group(
            &plan,
            Some("GL39-SRC"),
            &["GL39-PLAN".to_string(), "GL39-SRC".to_string()],
        ));
        let _ = take_manual_notes();
    }

    #[test]
    fn playlist_revision_stamps_item_plans_and_invalidate_stales_them() {
        // Serializes against the other revision test: both bump the global
        // playlist revision, which would stale the other's fresh plans.
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b")]);
        let ticks = [playlist_tick("REV-MON", &p)];
        let mut s = RotationScheduler::new(0);
        let plans = s.plan(t0, &ticks, 0, false);
        assert_eq!(plans.len(), 1);
        assert!(
            matches!(plans[0].action, RotationAction::ShowPlaylistItem { .. }),
            "{plans:?}"
        );
        assert_ne!(
            plans[0].playlist_revision, 0,
            "item plan is revision-stamped"
        );
        assert!(playlist_revision_current(&plans[0]));
        // A playlist edit (invalidation) after emission stales the plan even
        // though the source and manual generations are unchanged.
        invalidate_playlist_cache();
        assert!(
            !playlist_revision_current(&plans[0]),
            "edit after emission must stale the stamped plan"
        );
        // A fresh plan from the edited snapshot stamps the new revision.
        let mut s = RotationScheduler::new(0);
        let plans = s.plan(secs(t0, 60), &ticks, 0, false);
        assert!(playlist_revision_current(&plans[0]));
        // Non-playlist plans carry no revision and are never staled by edits.
        assert!(playlist_revision_current(&photo_plan("REV-MON")));
    }

    #[test]
    fn playlist_revision_stamps_playlist_restore_plans_too() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b")]);
        let mut tick = playlist_tick("REV-RESTORE-MON", &p);
        tick.renderable = false; // launch restores instead of rotating
        let mut s = RotationScheduler::new(0);
        let plans = s.plan(t0, &[tick], 0, false);
        assert_eq!(plans.len(), 1);
        // An unseeded new monitor's restore is seeded from the tick snapshot
        // (first playable index) instead of delegating to a generic Restore
        // that would recompute playability fresh at execute time.
        assert_eq!(
            plans[0].action,
            RotationAction::ShowPlaylistItem {
                playlist_id: "p1".into(),
                index: 0,
                item: ws("a"),
            },
            "{plans:?}"
        );
        assert_eq!(s.playlist_index("REV-RESTORE-MON"), Some(0));
        assert_ne!(
            plans[0].playlist_revision, 0,
            "a playlist-source restore carries the tick revision"
        );
        assert!(playlist_revision_current(&plans[0]));
        invalidate_playlist_cache();
        assert!(!playlist_revision_current(&plans[0]));
    }

    #[test]
    fn revision_dropped_outcome_keeps_position_prev_and_retries() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        sch.plan(t0, &ticks, 0, false); // launch advance 0 -> 1
        sch.take_position_changes();
        sch.note_force_next("A");
        let plans = sch.plan(secs(t0, 1), &ticks, 0, false); // advance 1 -> 2
        assert_eq!(sch.position_prev.get("A"), Some(&("p1".to_string(), 1)));
        // A revision drop is not a success: prev is kept for the retry.
        note_outcome(
            &mut sch,
            plans[0].clone(),
            PLAN_REVISION_DROPPED,
            secs(t0, 2),
            true,
        );
        assert_eq!(sch.position_prev.get("A"), Some(&("p1".to_string(), 1)));
        assert_eq!(sch.retries.len(), 1, "revision-dropped plan is retried");
        assert_eq!(
            sch.retries[0].1,
            secs(t0, 2),
            "revision-dropped replacement is due immediately, not after RETRY_DELAY"
        );
        assert!(sch.failures.contains_key("A"));
    }

    #[test]
    fn revision_dropped_after_manual_supersede_is_discarded_not_retried() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        sch.plan(t0, &ticks, 0, false); // launch advance 0 -> 1
        sch.take_position_changes();
        sch.note_force_next("A");
        let plans = sch.plan(secs(t0, 1), &ticks, 0, false); // advance 1 -> 2
        assert_eq!(sch.position_prev.get("A"), Some(&("p1".to_string(), 1)));
        // Post-install manual supersede reports the same revision-dropped
        // outcome, but `manual_current` is false: discard the advance (no
        // immediate retry re-stamped over the manual wallpaper), reverting
        // the in-memory index to the displayed rollback base.
        note_outcome(
            &mut sch,
            plans[0].clone(),
            PLAN_REVISION_DROPPED,
            secs(t0, 2),
            false,
        );
        assert!(
            sch.retries.is_empty(),
            "a manual-superseded revision drop must not queue a retry: {:?}",
            sch.retries
        );
        assert!(!sch.failures.contains_key("A"));
        assert!(
            !sch.position_prev.contains_key("A"),
            "the rollback base is consumed by the discard"
        );
        assert_eq!(sch.playlist_index("A"), Some(1));
    }

    #[test]
    fn confirmation_after_playlist_edit_does_not_confirm_success() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("CONFIRM-MON", &p)];
        let mut sch = RotationScheduler::new(0);
        sch.plan(t0, &ticks, 0, false); // launch advance 0 -> 1
        sch.take_position_changes();
        sch.note_force_next("CONFIRM-MON");
        let plans = sch.plan(secs(t0, 1), &ticks, 0, false); // advance 1 -> 2
        assert_eq!(
            sch.position_prev.get("CONFIRM-MON"),
            Some(&("p1".to_string(), 1))
        );
        assert!(sch.take_persistable_position_changes(&plans).is_empty());
        assert!(sch.revision_deferred_positions.contains("CONFIRM-MON"));
        // The playlist is edited after execute's post-install revision check,
        // before the outcome is confirmed in the tick.
        invalidate_playlist_cache();
        assert!(
            !executed_success(&sch, &plans[0], &PlanOutcome::default(), true),
            "a stale-revision outcome must not confirm (deferred index stays held)"
        );
        note_outcome(
            &mut sch,
            plans[0].clone(),
            PlanOutcome::default(),
            secs(t0, 2),
            true,
        );
        assert_eq!(
            sch.position_prev.get("CONFIRM-MON"),
            Some(&("p1".to_string(), 1)),
            "position_prev is kept for the replan, not cleared as shown"
        );
        assert!(sch.revision_deferred_positions.contains("CONFIRM-MON"));
        assert_eq!(
            sch.position_changes,
            vec![("CONFIRM-MON".to_string(), "p1".to_string(), 2)],
            "the held advance was not released by the stale confirmation"
        );
        assert_eq!(sch.retries.len(), 1, "the stale plan replans immediately");
        assert_eq!(sch.retries[0].1, secs(t0, 2));
    }

    #[test]
    fn revision_stamped_positions_persist_only_after_success() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        sch.plan(t0, &ticks, 0, false);
        sch.take_position_changes();
        sch.note_force_next("A");
        let plans = sch.plan(secs(t0, 1), &ticks, 0, false); // advance 1 -> 2
        assert_ne!(plans[0].playlist_revision, 0);
        // Pre-execute: the revision-stamped change is held, not persistable.
        assert!(
            sch.take_persistable_position_changes(&plans).is_empty(),
            "revision-stamped index must not persist pre-execute"
        );
        assert!(sch.revision_deferred_positions.contains("A"));
        // Recorded success releases it for persistence.
        note_outcome(
            &mut sch,
            plans[0].clone(),
            PlanOutcome::default(),
            secs(t0, 2),
            true,
        );
        assert!(!sch.revision_deferred_positions.contains("A"));
        assert_eq!(
            sch.take_deferred_position_changes("A", plans[0].seq, false),
            vec![(("A".to_string(), "p1".to_string(), 2), plans[0].seq)]
        );
    }

    #[test]
    fn deferred_release_is_scoped_to_the_succeeding_plan() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        let launch = sch.plan(t0, &ticks, 0, false); // advance 0 -> 1, deferred
        assert!(sch.take_persistable_position_changes(&launch).is_empty());
        // A Restore success releases none of the deferred entries.
        assert!(sch
            .take_deferred_position_changes("A", launch[0].seq, true)
            .is_empty());
        assert_eq!(sch.position_changes.len(), 1, "entry stays queued");
        // Another plan's success releases none either — in particular not a
        // rollback-released unshown advance re-tagged to its exhausted seq.
        assert!(sch
            .take_deferred_position_changes("A", 999, false)
            .is_empty());
        assert!(
            sch.revision_deferred_positions.contains("A"),
            "mark stands while other-tagged entries remain"
        );
        assert_eq!(sch.position_changes.len(), 1);
        // Only the owning plan's success releases its entry.
        assert_eq!(
            sch.take_deferred_position_changes("A", launch[0].seq, false),
            vec![(("A".to_string(), "p1".to_string(), 1), launch[0].seq)]
        );
        assert!(!sch.revision_deferred_positions.contains("A"));
    }

    #[test]
    fn a_shown_advance_after_a_detached_one_reseeds_the_rollback_base() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut s = RotationScheduler::new(0);
        s.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = s.plan(t0, &ticks, 0, false);
        note_outcome(&mut s, launch[0].clone(), PLAN_STILL_RUNNING, t0, true);
        let second = s.plan(secs(t0, 60), &ticks, 0, false);
        assert_eq!(
            s.position_prev.get("A"),
            Some(&("p1".into(), 0)),
            "detached intermediate must not become the base"
        );
        // The second advance shows and succeeds (clearing the base) while
        // the first plan's real outcome has not been drained yet.
        s.note_succeeded(&second[0]);
        assert!(!s.position_prev.contains_key("A"));
        assert!(s.detached_in_flight.contains_key("A"));
        // The next advance must seed its rollback base from the shown item
        // (index 2), not stay base-less behind the detached suppression.
        let third = s.plan(secs(t0, 120), &ticks, 0, false);
        assert_eq!(third.len(), 1);
        assert_eq!(s.position_prev.get("A"), Some(&("p1".into(), 2)));
    }

    #[test]
    fn unrevalidatable_retry_without_fallback_clears_deferred_advance_state() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        sch.plan(t0, &ticks, 0, false); // launch advance 0 -> 1
        sch.take_position_changes();
        sch.note_force_next("A");
        let plans = sch.plan(secs(t0, 1), &ticks, 0, false); // advance 1 -> 2
        assert_eq!(sch.position_prev.get("A"), Some(&("p1".to_string(), 1)));
        // The revision-stamped advance is held unpersisted...
        assert!(sch.take_persistable_position_changes(&plans).is_empty());
        assert!(sch.revision_deferred_positions.contains("A"));
        assert_eq!(
            sch.position_changes,
            vec![("A".to_string(), "p1".to_string(), 2)]
        );
        sch.note_failed(plans[0].clone(), secs(t0, 2));

        // ...the playlist is edited so no item is allowed any more: the retry
        // neither revalidates nor has a playable fallback to resume.
        let edited = playlist(PlaylistMode::PhotosOnly, vec![ws("a"), ws("b"), ws("c")]);
        let edited_ticks = [playlist_tick("A", &edited)];
        let due = secs(t0, 2) + RETRY_DELAY;
        assert!(sch.plan(due, &edited_ticks, 0, false).is_empty());
        assert!(!sch.revision_deferred_positions.contains("A"));
        assert!(
            sch.position_changes.is_empty(),
            "the unshown deferred index must not persist later: {:?}",
            sch.position_changes
        );
        assert!(!sch.position_prev.contains_key("A"));
        assert_eq!(
            sch.playlist_index("A"),
            Some(1),
            "in-memory position returns to the displayed item"
        );
        assert_eq!(
            sch.positions.get("A"),
            Some(&("p1".to_string(), 1)),
            "persisted-position mirror matches, so no replacement change queues"
        );
        assert!(sch.retries.is_empty());
        assert!(sch.failures.is_empty());
    }

    #[test]
    fn retry_fallback_to_different_slot_discards_superseded_deferred_entry() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        sch.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        sch.plan(t0, &ticks, 0, false); // launch advance 0 -> 1
        sch.take_position_changes();
        sch.note_force_next("A");
        let plans = sch.plan(secs(t0, 1), &ticks, 0, false); // advance 1 -> 2
        assert!(sch.take_persistable_position_changes(&plans).is_empty());
        let superseded_tag = plans[0].seq;
        assert_eq!(
            sch.deferred_tags
                .get(&("A".to_string(), "p1".to_string(), 2)),
            Some(&superseded_tag)
        );
        sch.note_failed(plans[0].clone(), secs(t0, 2));

        // The failed advance's slot is edited away: the retry cannot
        // revalidate and falls back to a different slot (first playable).
        let edited = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b")]);
        let edited_ticks = [playlist_tick("A", &edited)];
        let due = secs(t0, 2) + RETRY_DELAY;
        let recovered = sch.plan(due, &edited_ticks, 0, false);
        assert_eq!(recovered.len(), 1);
        assert_eq!(
            recovered[0].action,
            RotationAction::ShowPlaylistItem {
                playlist_id: "p1".into(),
                index: 0,
                item: ws("a"),
            }
        );
        assert!(
            !sch.deferred_tags
                .contains_key(&("A".to_string(), "p1".to_string(), 2)),
            "the superseded advance's deferred entry must be discarded, not left dead-tagged"
        );
        assert!(sch.take_persistable_position_changes(&recovered).is_empty());
        assert_eq!(
            sch.position_changes,
            vec![("A".to_string(), "p1".to_string(), 0)],
            "only the fallback slot's change stays queued"
        );
        // The fallback's success is not blocked by the dead tag.
        sch.note_succeeded(&recovered[0]);
        assert!(!sch.revision_deferred_positions.contains("A"));
        assert_eq!(
            sch.take_deferred_position_changes("A", recovered[0].seq, false),
            vec![(("A".to_string(), "p1".to_string(), 0), recovered[0].seq)]
        );
    }

    #[test]
    fn due_retry_is_skipped_when_interval_turns_never() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let ticks = [playlist_tick("A", &p)];
        let mut sch = RotationScheduler::new(0);
        sch.restore_positions(HashMap::from([("A".to_string(), ("p1".to_string(), 0))]));
        let launch = sch.plan(t0, &ticks, 0, false); // launch advance 0 -> 1
        sch.note_failed(launch[0].clone(), secs(t0, 1));

        // The user sets the playlist to "Never" before the retry is due:
        // the pending retry must not execute once.
        let mut never = playlist_tick("A", &p);
        never.interval_secs = 0;
        let due = secs(t0, 1) + RETRY_DELAY;
        assert!(sch.plan(due, &[never], 0, false).is_empty());
        assert_eq!(sch.retries.len(), 1, "the retry stays queued, not executed");

        // Restoring an interval lets the still-pending retry fire.
        let recovered = sch.plan(secs(t0, 61), &ticks, 0, false);
        assert_eq!(recovered.len(), 1);
        assert!(matches!(
            recovered[0].action,
            RotationAction::ShowPlaylistItem { index: 1, .. }
        ));
    }

    #[test]
    fn due_retry_for_a_forced_press_runs_while_unrenderable() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        // A forced "next" press failed and its retry comes due while the
        // monitor is unrenderable (and the interval is "Never"): the
        // despite-suspended exception must emit it anyway, like the fresh
        // forced branch does — its pending state was consumed at plan time.
        let mut s = RotationScheduler::new(0);
        let monitors = [photo_tick("m", 0)];
        s.plan(t0, &monitors, 0, false); // launch restore, consumed
        s.note_force_next("m");
        let forced = s.plan(secs(t0, 1), &monitors, 0, false);
        assert_eq!(forced.len(), 1);
        assert_eq!(forced[0].trigger, RotationTrigger::Manual);
        assert!(plan_runs_despite_suspended(&forced[0]));
        s.note_failed(forced[0].clone(), secs(t0, 1));
        assert_eq!(s.retries.len(), 1);
        let mut paused = photo_tick("m", 0);
        paused.renderable = false;
        let retried = s.plan(secs(t0, 1) + RETRY_DELAY, &[paused], 0, false);
        assert_eq!(retried.len(), 1, "forced retry emits while unrenderable");
        assert_eq!(retried[0].trigger, RotationTrigger::Manual);
        assert!(
            s.retries.is_empty(),
            "the retry was consumed by its emission"
        );

        // Control: a normal timer retry has no exception and stays queued
        // while unrenderable, then fires once renderable again.
        let mut s = RotationScheduler::new(0);
        let monitors = [photo_tick("m", 60)];
        s.plan(t0, &monitors, 0, false);
        let timer = s.plan(secs(t0, 60), &monitors, 0, false);
        assert_eq!(timer.len(), 1);
        assert!(!plan_runs_despite_suspended(&timer[0]));
        s.note_failed(timer[0].clone(), secs(t0, 60));
        let mut paused = photo_tick("m", 60);
        paused.renderable = false;
        let due = secs(t0, 60) + RETRY_DELAY;
        assert!(s.plan(due, &[paused], 0, false).is_empty());
        assert_eq!(s.retries.len(), 1, "timer retry stays queued, not executed");
        let recovered = s.plan(due + NOT_RENDERABLE_RECHECK, &monitors, 0, false);
        assert_eq!(
            recovered.len(),
            1,
            "timer retry fires once renderable again"
        );
    }

    #[test]
    fn pause_superseded_timer_re_marks_overdue_instead_of_waiting_full_interval() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let mut monitors = vec![photo_tick("A", 30)];
        let mut s = RotationScheduler::new(0);
        s.plan(t0, &monitors, 0, false);
        assert!(s.plan(secs(t0, 29), &monitors, 0, false).is_empty());
        let timer = s.plan(secs(t0, 30), &monitors, 0, false);
        assert_eq!(timer.len(), 1);
        assert_eq!(timer[0].trigger, RotationTrigger::Timer);

        // The monitor is paused between emission and execution: the plan
        // is dropped as pause-superseded. Its timer was already consumed
        // at emission, so the discard re-marks it overdue.
        note_outcome(
            &mut s,
            timer[0].clone(),
            PLAN_PAUSE_SUPERSEDED,
            secs(t0, 30),
            true,
        );
        monitors[0].renderable = false;
        assert!(
            s.plan(secs(t0, 31), &monitors, 0, false).is_empty(),
            "still paused: suppressed, mark preserved"
        );
        monitors[0].renderable = true;
        let plans = s.plan(secs(t0, 32), &monitors, 0, false);
        assert_eq!(
            summary(&plans),
            vec![(
                "A".into(),
                RotationTrigger::DisplayWake,
                RotationAction::NextPhoto
            )],
            "fires on unpause instead of waiting until t0+60"
        );
        assert!(s.plan(secs(t0, 33), &monitors, 0, false).is_empty());
    }

    #[test]
    fn pause_superseded_launch_sole_workshop_item_is_shown_on_wake() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let single = playlist(PlaylistMode::Mixed, vec![ws("only")]);
        let mut monitors = vec![playlist_tick("A", &single)];
        let mut s = RotationScheduler::new(0);
        let launch = s.plan(t0, &monitors, 0, false);
        assert_eq!(
            summary(&launch),
            vec![(
                "A".into(),
                RotationTrigger::AppLaunch,
                RotationAction::ShowPlaylistItem {
                    playlist_id: "p1".into(),
                    index: 0,
                    item: ws("only"),
                }
            )]
        );

        // Paused between launch emission and execution: the sole item's
        // show never reached the display. The discard re-marks the wake,
        // but the wake's `rotation_action` sees an unchanged Workshop item
        // and returns `None` — consuming the wake there lost the item.
        note_outcome(&mut s, launch[0].clone(), PLAN_PAUSE_SUPERSEDED, t0, true);
        monitors[0].renderable = false;
        assert!(
            s.plan(secs(t0, 1), &monitors, 0, false).is_empty(),
            "still paused: wake and unshown mark preserved"
        );
        monitors[0].renderable = true;
        let plans = s.plan(secs(t0, 2), &monitors, 0, false);
        assert_eq!(
            summary(&plans),
            vec![(
                "A".into(),
                RotationTrigger::DisplayWake,
                RotationAction::ShowPlaylistItem {
                    playlist_id: "p1".into(),
                    index: 0,
                    item: ws("only"),
                }
            )],
            "the wake re-emits the not-yet-shown sole item instead of \
             swallowing it as unchanged"
        );
        // Once shown, the unchanged sole Workshop item rotates to nothing.
        assert!(s.plan(secs(t0, 3), &monitors, 0, false).is_empty());
        assert!(s.plan(secs(t0, 62), &monitors, 0, false).is_empty());
    }

    #[test]
    fn manual_note_eviction_advances_the_evicted_generation_monotonically() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let _ = take_manual_notes();
        let before = manual_generations_for("EVICT-MON").0;
        let other_before = manual_generations_for("EVICT-OTHER").0;
        {
            let mut generations = MANUAL_GENERATIONS.lock();
            *generations
                .per_monitor
                .entry("EVICT-OTHER".to_string())
                .or_insert(0) += MAX_PENDING_MANUAL_NOTES as u64;
            let mut notes = MANUAL_NOTES.lock();
            notes.clear();
            for _ in 0..MAX_PENDING_MANUAL_NOTES {
                notes.push(ManualNote {
                    monitor_id: Some("EVICT-OTHER".to_string()),
                    restart_playlist: false,
                });
            }
        }
        // One more note for a different monitor evicts the oldest
        // other-monitor note: the evicted monitor's generation advances
        // monotonically (never decremented back to a value an in-flight
        // plan may have stamped) while the new note's bump lands on its
        // own monitor.
        let stamped_before_eviction = other_before + MAX_PENDING_MANUAL_NOTES as u64;
        note_manual_rotation(Some("EVICT-MON"), false);
        assert_eq!(
            manual_generations_for("EVICT-OTHER").0,
            stamped_before_eviction + 1,
            "evicted other-monitor generation advances, never reverts"
        );
        assert_eq!(manual_generations_for("EVICT-MON").0, before + 1);
        assert_eq!(MANUAL_NOTES.lock().len(), MAX_PENDING_MANUAL_NOTES);
        // A sibling plan stamped with the pre-eviction routed generation is
        // superseded, not resurrected as current by the eviction.
        let mut stale_plan = photo_plan("EVICT-SIBLING");
        let (sibling_gen, sibling_global) = manual_generations_for("EVICT-SIBLING");
        stale_plan.manual_generation = sibling_gen;
        stale_plan.manual_global_generation = sibling_global;
        stale_plan.manual_routed_generations = vec![
            ("EVICT-SIBLING".to_string(), sibling_gen),
            ("EVICT-OTHER".to_string(), stamped_before_eviction),
        ];
        assert!(
            !manual_generation_current_routed(&stale_plan, Some("EVICT-SIBLING")),
            "a plan stamped before the eviction must not become current again"
        );
        // The drained batch holds MAX-1 other notes + the new one; the
        // snapshot carries the monotonic post-eviction generation.
        let (notes, snapshot) = take_manual_notes_with_snapshot();
        assert_eq!(
            notes
                .iter()
                .filter(|n| n.monitor_id.as_deref() == Some("EVICT-OTHER"))
                .count(),
            MAX_PENDING_MANUAL_NOTES - 1
        );
        assert_eq!(
            snapshot.per_monitor.get("EVICT-OTHER"),
            Some(&(stamped_before_eviction + 1))
        );
        assert_eq!(snapshot.per_monitor.get("EVICT-MON"), Some(&(before + 1)));
        // A queue holding only same-monitor notes never evicts one of
        // them: with no other-monitor candidate the queue grows past
        // the cap instead (and the generation keeps matching the count).
        {
            let mut generations = MANUAL_GENERATIONS.lock();
            *generations
                .per_monitor
                .entry("EVICT-MON".to_string())
                .or_insert(0) += MAX_PENDING_MANUAL_NOTES as u64;
            let mut notes = MANUAL_NOTES.lock();
            notes.clear();
            for _ in 0..MAX_PENDING_MANUAL_NOTES {
                notes.push(ManualNote {
                    monitor_id: Some("EVICT-MON".to_string()),
                    restart_playlist: false,
                });
            }
        }
        let queued_generation = manual_generations_for("EVICT-MON").0;
        note_manual_rotation(Some("EVICT-MON"), false);
        assert_eq!(
            manual_generations_for("EVICT-MON").0,
            queued_generation + 1,
            "same-monitor note is not evicted, so no bump is reverted"
        );
        assert_eq!(
            MANUAL_NOTES.lock().len(),
            MAX_PENDING_MANUAL_NOTES + 1,
            "queue grows past the cap when no other-monitor note can go"
        );
        let _ = take_manual_notes();
    }

    #[test]
    fn queued_restart_mirror_and_drain_snapshot_track_the_atomic_bump() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let before = manual_generations_for("QUEUED-RESTART-MON").0;
        assert!(!queued_playlist_restart_pending("QUEUED-RESTART-MON"));
        note_manual_rotation(Some("QUEUED-RESTART-MON"), true);
        assert!(queued_playlist_restart_pending("QUEUED-RESTART-MON"));
        assert!(!queued_playlist_restart_pending("QUEUED-NORESTART-MON"));
        // The drain snapshot includes exactly the queued bump: the note is in
        // the batch and its generation is in the stamp.
        let (notes, snapshot) = take_manual_notes_with_snapshot();
        assert!(notes.iter().any(|n| {
            n.monitor_id.as_deref() == Some("QUEUED-RESTART-MON") && n.restart_playlist
        }));
        assert_eq!(
            snapshot.per_monitor.get("QUEUED-RESTART-MON"),
            Some(&(before + 1))
        );
        assert!(!queued_playlist_restart_pending("QUEUED-RESTART-MON"));
        // At drain time (run_tick) the queued-restart mirror takes over
        // from MANUAL_NOTES, so controls still sees the pending restart
        // between the drain and the end-of-plan mirror refresh.
        for note in notes
            .iter()
            .filter(|n| n.monitor_id.as_deref() == Some("QUEUED-RESTART-MON"))
        {
            mirror_drained_manual_note(note);
        }
        assert!(live_playlist_restart_pending("QUEUED-RESTART-MON"));
        LIVE_PENDING_PLAYLIST_RESTARTS
            .lock()
            .remove("QUEUED-RESTART-MON");
    }

    #[test]
    fn live_reset_snapshot_reads_both_restart_flags() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let id = "SNAPSHOT-RESTART-MON";
        // Queued (un-drained) restart note: only the queued flag is set.
        note_manual_rotation(Some(id), true);
        let snap = live_reset_snapshot(
            &crate::host::WallpaperHost::new(),
            id,
            &WallpaperSource::PhotoApi,
        );
        assert!(snap.live.is_none());
        assert!(snap.queued_playlist_restart_pending);
        assert!(!snap.entryless_playlist_restart_pending);

        // After the drain mirrors the note, the entry-less flag takes over
        // and the queued flag clears — one snapshot sees the pair together.
        let (notes, _) = take_manual_notes_with_snapshot();
        for note in notes.iter().filter(|n| n.monitor_id.as_deref() == Some(id)) {
            mirror_drained_manual_note(note);
        }
        let snap = live_reset_snapshot(
            &crate::host::WallpaperHost::new(),
            id,
            &WallpaperSource::PhotoApi,
        );
        assert!(!snap.queued_playlist_restart_pending);
        assert!(snap.entryless_playlist_restart_pending);
        LIVE_PENDING_PLAYLIST_RESTARTS.lock().remove(id);
    }

    #[test]
    fn live_reset_snapshot_reports_drained_unmirrored_restart() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let id = "SNAPSHOT-DRAINED-RESTART-MON";
        // A restart note drained this tick but carried by neither mirror
        // (recorded only in the drained window): the snapshot still
        // reports the pending first-item reset for controls.
        LIVE_DRAINED_MANUAL_NOTES
            .lock()
            .insert((id.to_string(), true));
        let snap = live_reset_snapshot(
            &crate::host::WallpaperHost::new(),
            id,
            &WallpaperSource::PhotoApi,
        );
        assert!(snap.live.is_none());
        assert!(snap.drained_playlist_restart_pending);
        assert!(!snap.queued_playlist_restart_pending);
        assert!(!snap.entryless_playlist_restart_pending);
        LIVE_DRAINED_MANUAL_NOTES
            .lock()
            .remove(&(id.to_string(), true));
        // A drained non-restart note is not a restart reset.
        LIVE_DRAINED_MANUAL_NOTES
            .lock()
            .insert((id.to_string(), false));
        let snap = live_reset_snapshot(
            &crate::host::WallpaperHost::new(),
            id,
            &WallpaperSource::PhotoApi,
        );
        assert!(!snap.drained_playlist_restart_pending);
        LIVE_DRAINED_MANUAL_NOTES
            .lock()
            .remove(&(id.to_string(), false));
    }

    #[test]
    fn live_reset_snapshot_reports_queued_manual_revert_index() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let id = "SNAPSHOT-REVERT-MON";
        let source = WallpaperSource::Playlist {
            playlist_id: "p1".to_string(),
        };
        LIVE_POSITION_PREV
            .lock()
            .insert(id.to_string(), ("p1".to_string(), 1));
        // No queued note: no revert applies.
        let snap = live_reset_snapshot(&crate::host::WallpaperHost::new(), id, &source);
        assert_eq!(snap.manual_revert_index, None);
        // A queued non-restart own note reverts to the displayed base.
        note_manual_rotation(Some(id), false);
        let snap = live_reset_snapshot(&crate::host::WallpaperHost::new(), id, &source);
        assert_eq!(snap.manual_revert_index, Some(1));
        // A rollback base for a different playlist does not apply.
        let other = WallpaperSource::Playlist {
            playlist_id: "p2".to_string(),
        };
        let snap = live_reset_snapshot(&crate::host::WallpaperHost::new(), id, &other);
        assert_eq!(snap.manual_revert_index, None);
        LIVE_POSITION_PREV.lock().remove(id);
        let _ = take_manual_notes_with_snapshot();
    }

    #[test]
    fn live_reset_snapshot_reports_drained_sibling_revert_for_a_pruned_monitor() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let _ = take_manual_notes_with_snapshot();
        // Span source SRC with no installed runtime anywhere: a pruned
        // sibling routes to SRC by the apply-time decision alone.
        let host = crate::host::WallpaperHost::new();
        host.set_span_source(Some("SRC-DRAIN".into()));
        assert_eq!(routed_entry_for_group(&host, "SIB-DRAIN"), "SRC-DRAIN");
        let source = WallpaperSource::Playlist {
            playlist_id: "p1".to_string(),
        };
        LIVE_POSITION_PREV
            .lock()
            .insert("SRC-DRAIN".to_string(), ("p1".to_string(), 1));
        // The sibling's note was drained earlier this tick (out of
        // MANUAL_NOTES, only in the drained window) and the sibling has
        // no host entry: the routed group must still count it, or the
        // revert is missed until the plan-end mirror clears the window.
        mirror_drained_manual_note(&ManualNote {
            monitor_id: Some("SIB-DRAIN".to_string()),
            restart_playlist: false,
        });
        let snap = live_reset_snapshot(&host, "SRC-DRAIN", &source);
        assert_eq!(
            snap.manual_revert_index,
            Some(1),
            "drained sibling note reverts the shared entry in the drain window"
        );
        let snap = live_reset_snapshot(&host, "SRC-DRAIN", &WallpaperSource::PhotoApi);
        assert_eq!(
            snap.manual_revert_index, None,
            "revert keys on the playlist"
        );
        LIVE_POSITION_PREV.lock().remove("SRC-DRAIN");
        LIVE_DRAINED_MANUAL_NOTES
            .lock()
            .remove(&("SIB-DRAIN".to_string(), false));
    }

    #[test]
    fn stored_application_verdict_is_a_cache_hit_for_its_identity() {
        let identity = (
            std::path::PathBuf::from("/nonexistent/truongpaper-test-exe"),
            42,
            std::time::SystemTime::now(),
        );
        store_application_playable_verdict("VERDICT-STORE-TEST", identity.clone(), true);
        let mut cache = APPLICATION_PLAYABLE_CACHE.lock();
        let entry = cache.get("VERDICT-STORE-TEST").expect("verdict stored");
        assert_eq!(
            application_playable_cache_hit(entry, &identity, Instant::now()),
            Some(true)
        );
        cache.remove("VERDICT-STORE-TEST");
    }

    #[test]
    fn application_playable_cache_evicts_oldest_half_not_everything() {
        let identity = (
            std::path::PathBuf::from("/nonexistent/truongpaper-test-exe"),
            42,
            std::time::SystemTime::now(),
        );
        let base = Instant::now();
        {
            let mut cache = APPLICATION_PLAYABLE_CACHE.lock();
            // Staggered stamps, all in the past: half are strictly older
            // than the other half, so the eviction boundary is exact.
            for i in 0..APPLICATION_PLAYABLE_CACHE_MAX {
                cache.insert(
                    format!("EVICT-HALF-{i:04}"),
                    ApplicationPlayableEntry {
                        playable: true,
                        identity: identity.clone(),
                        checked_at: base
                            - Duration::from_secs((APPLICATION_PLAYABLE_CACHE_MAX - i) as u64),
                    },
                );
            }
            assert!(cache.contains_key("EVICT-HALF-0000"));
            assert!(cache.contains_key("EVICT-HALF-0511"));
        }
        // Storing past the cap evicts only the oldest half: the newer half
        // (and the just-stored verdict) survive, instead of a full clear.
        store_application_playable_verdict("EVICT-HALF-NEW", identity.clone(), true);
        let mut cache = APPLICATION_PLAYABLE_CACHE.lock();
        assert!(
            cache.len() >= APPLICATION_PLAYABLE_CACHE_MAX / 2 + 1
                && cache.len() <= APPLICATION_PLAYABLE_CACHE_MAX,
            "bounded partial eviction: roughly half kept plus the new verdict, cache len {}",
            cache.len()
        );
        assert!(!cache.contains_key("EVICT-HALF-0000"), "oldest evicted");
        assert!(
            !cache.contains_key("EVICT-HALF-0255"),
            "boundary: the older half's newest entry is evicted"
        );
        assert!(
            cache.contains_key("EVICT-HALF-0256"),
            "newer half's oldest entry survives"
        );
        assert!(cache.contains_key("EVICT-HALF-0511"), "newest survives");
        assert!(cache.contains_key("EVICT-HALF-NEW"), "just stored survives");
        for i in APPLICATION_PLAYABLE_CACHE_MAX / 2..APPLICATION_PLAYABLE_CACHE_MAX {
            cache.remove(&format!("EVICT-HALF-{i:04}"));
        }
        drop(cache);
        APPLICATION_PLAYABLE_CACHE.lock().remove("EVICT-HALF-NEW");
    }

    #[test]
    fn a_manual_note_for_an_absent_monitor_clears_its_pending_retry() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let mut s = RotationScheduler::new(0);
        let monitors = [retry_tick("ABSENT-MANUAL")];
        assert_eq!(s.plan(t0, &monitors, 0, false).len(), 1, "launch restore");
        s.note_failed(photo_plan("ABSENT-MANUAL"), t0);
        assert_eq!(s.retries.len(), 1);
        assert!(!s.failures.is_empty());
        s.note_manual(ManualNote {
            monitor_id: Some("ABSENT-MANUAL".into()),
            restart_playlist: false,
        });
        // Absent from the next tick: the note is still applied (retry cleared),
        // not dropped with the taken list.
        assert!(s
            .plan(t0 + Duration::from_secs(1), &[], 0, false)
            .is_empty());
        assert!(
            s.retries.is_empty(),
            "absent manual note must clear the pending retry"
        );
        assert!(s.failures.is_empty());
        // And the cleared retry does not fire when the monitor reconnects.
        let later = s.plan(
            t0 + RETRY_DELAY + Duration::from_secs(1),
            &monitors,
            0,
            false,
        );
        assert!(later.iter().all(|p| p.action != RotationAction::NextPhoto));

        // Entry-less bookkeeping (a retry recorded for a never-scheduled
        // monitor) is cleared by an absent note too.
        s.note_failed(photo_plan("ABSENT-GHOST"), t0);
        assert_eq!(s.retries.len(), 1);
        assert!(s.monitors.get("ABSENT-GHOST").is_none());
        s.note_manual(ManualNote {
            monitor_id: Some("ABSENT-GHOST".into()),
            restart_playlist: false,
        });
        assert!(s
            .plan(t0 + Duration::from_secs(2), &monitors, 0, false)
            .iter()
            .all(|p| p.monitor_id != "ABSENT-GHOST"));
        assert!(s.retries.is_empty(), "entry-less retry must be cleared");
        assert!(s.failures.get("ABSENT-GHOST").is_none());
    }

    #[test]
    fn entry_less_playlist_restart_is_consumed_at_seed() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let p = playlist(PlaylistMode::Mixed, vec![ws("a"), ws("b"), ws("c")]);
        let mut s = RotationScheduler::new(0);
        // Launch with another monitor so `launched` is set (an all-empty
        // first tick would return before taking manual notes).
        assert_eq!(s.plan(t0, &[photo_tick("OTHER", 0)], 0, false).len(), 1);
        // Manual playlist restart for a monitor with no schedule entry yet,
        // absent from the next tick: recorded instead of dropped.
        s.note_manual(ManualNote {
            monitor_id: Some("RESTART-MON".into()),
            restart_playlist: true,
        });
        assert!(s.plan(secs(t0, 1), &[], 0, false).is_empty());
        assert!(
            s.pending_playlist_restarts.contains("RESTART-MON"),
            "entry-less restart must be recorded"
        );
        assert!(s.monitors.get("RESTART-MON").is_none());
        // The monitor appears with a persisted position at item 2: seeding
        // must consume the restart and start at the first item, not item 2.
        s.restore_positions(HashMap::from([(
            "RESTART-MON".to_string(),
            ("p1".to_string(), 2),
        )]));
        let plans = s.plan(secs(t0, 2), &[playlist_tick("RESTART-MON", &p)], 0, false);
        assert_eq!(plans.len(), 1);
        assert!(
            matches!(&plans[0].action, RotationAction::ShowPlaylistItem { index: 0, item, .. } if item == &ws("a")),
            "seeded restart shows the first item, got {:?}",
            plans[0].action
        );
        assert_eq!(s.playlist_index("RESTART-MON"), Some(0));
        assert!(s.pending_playlist_restarts.is_empty(), "restart consumed");
    }

    #[test]
    fn a_detached_outcome_from_before_this_scheduler_is_stale() {
        let _guard = MANUAL_NOTES_TEST_LOCK.lock();
        let t0 = Instant::now();
        let monitors = [retry_tick("SEQ-FLOOR-MON")];
        let mut first = RotationScheduler::new(0);
        let stamped = first.plan(t0, &monitors, 0, false);
        assert_eq!(stamped.len(), 1, "launch restore");
        let stamped = stamped[0].clone();
        assert!(stamped.seq > 0, "plan emission stamps the sequence");
        // Same instance: the outcome is current and records the retry.
        first.note_failed(stamped.clone(), t0);
        assert_eq!(first.retries.len(), 1);
        // Restarted instance: the pre-restart outcome is drained before its
        // first plan, so no `latest_seq` entry exists — `seq_floor` (captured
        // at creation) still marks it stale instead of creating a retry for a
        // rotation this scheduler never planned.
        let mut restarted = RotationScheduler::new(0);
        restarted.note_failed(stamped.clone(), t0);
        assert!(
            restarted.retries.is_empty(),
            "pre-restart outcome must be dropped as stale"
        );
        assert!(restarted.failures.is_empty());
    }

    #[test]
    fn application_playable_cache_hits_only_for_the_same_identity_within_ttl() {
        let identity: ApplicationExeIdentity = (
            std::path::PathBuf::from("/tmp/app.exe"),
            42,
            std::time::SystemTime::now(),
        );
        let now = Instant::now();
        let entry = ApplicationPlayableEntry {
            playable: true,
            identity: identity.clone(),
            checked_at: now,
        };
        assert_eq!(
            application_playable_cache_hit(&entry, &identity, now),
            Some(true)
        );
        let mut changed = identity.clone();
        changed.1 += 1;
        assert_eq!(application_playable_cache_hit(&entry, &changed, now), None);
        assert_eq!(
            application_playable_cache_hit(
                &entry,
                &identity,
                now + APPLICATION_PLAYABLE_TTL + Duration::from_secs(1),
            ),
            None
        );
    }
}
