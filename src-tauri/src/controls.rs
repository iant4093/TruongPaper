//! User controls that work without the Studio window: global hotkeys, the tray's Next / Pause
//! actions (the same Rust handlers), and persistence of the user pause and display volumes.
//!
//! - Hotkeys are `AppSettings::next_hotkey` / `pause_hotkey` (Tauri accelerator strings, empty =
//!   disabled), registered with `tauri-plugin-global-shortcut` and handled here, so they work
//!   while the Studio webview is closed.
//! - `settings` keys: [`SETTING_USER_PAUSE`] (`{ global, monitors }`) and
//!   [`SETTING_MONITOR_VOLUMES`] (`{ monitorId: 0..1 }`) are restored at startup before the
//!   first frame.

use crate::commands::monitor::live_monitors;
use crate::commands::photo::{rotate_photo_next, PhotoServiceState};
use crate::host::WallpaperHost;
use crate::models::{PlaybackPauseChanged, WallpaperSource, EVENT_PLAYBACK_PAUSE_CHANGED};
use crate::state::AppState;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::BTreeMap;
use tauri::{AppHandle, Emitter, Listener, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use truongpaper_core::{get_setting, set_setting, CoreError, CoreResult};

/// `settings` key of the persisted user pause.
pub const SETTING_USER_PAUSE: &str = "user_pause";
/// `settings` key of the persisted per-display volumes.
pub const SETTING_MONITOR_VOLUMES: &str = "monitor_volumes";
/// `settings` key of the backend-persisted Studio selection, written by the
/// selected-monitor listener on every applied frontend event and seeded
/// back into [`SELECTED_MONITOR`] by [`restore_persisted`] at startup, so
/// tray/hotkey Next targets the restored display before Studio interaction.
pub const SETTING_SELECTED_MONITOR_ID: &str = "selected_monitor_id";

// ---------------------------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------------------------

/// Persisted user pause: the "pause all" flag plus the displays that differ from it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PauseState {
    pub global: bool,
    pub monitors: BTreeMap<String, bool>,
}

/// Reads a JSON setting distinguishing *absent* from *undecodable*:
/// `truongpaper_core::get_setting` collapses both to `None` (its decode
/// uses `.ok()`), so migration paths built on it mistook a corrupt stored
/// value for an empty setting — nothing to move — and could persist the
/// migrated flag over legacy data it never read. This raw read returns
/// `Ok(None)` only when no row exists; a present-but-corrupt (or
/// wrong-type) value is an `Err`, so fail-closed callers (the monitor-id
/// migration) retry next launch instead of enshrining the loss. The
/// `settings` table is read directly (read-only here) because the core
/// helper offers no strict variant.
fn get_setting_strict<T: DeserializeOwned>(conn: &Connection, key: &str) -> CoreResult<Option<T>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            rusqlite::params![key],
            |r| r.get(0),
        )
        .optional()?;
    match raw {
        None => Ok(None),
        Some(value) => Ok(Some(serde_json::from_str(&value)?)),
    }
}

pub fn load_pause(conn: &Connection) -> PauseState {
    load_pause_result(conn).unwrap_or_default()
}

/// [`load_pause`] with the read error propagated: the monitor-id migration
/// paths must not mistake a failed *or undecodable* read for an empty
/// (nothing-to-move) setting (see [`monitor_id_migration_pending`]).
fn load_pause_result(conn: &Connection) -> CoreResult<PauseState> {
    Ok(get_setting_strict::<PauseState>(conn, SETTING_USER_PAUSE)?.unwrap_or_default())
}

/// Records a user pause change (`monitor_id = None` = all displays).
pub fn persist_pause(conn: &Connection, monitor_id: Option<&str>, paused: bool) -> CoreResult<()> {
    let mut state = load_pause(conn);
    match monitor_id {
        None => {
            state.global = paused;
            state.monitors.clear();
        }
        Some(id) if paused == state.global => {
            state.monitors.remove(id);
        }
        Some(id) => {
            state.monitors.insert(id.to_string(), paused);
        }
    }
    set_setting(conn, SETTING_USER_PAUSE, &state)
}

pub fn load_monitor_volumes(conn: &Connection) -> BTreeMap<String, f32> {
    load_monitor_volumes_result(conn).unwrap_or_default()
}

/// [`load_monitor_volumes`] with the read error propagated (see
/// [`load_pause_result`]).
fn load_monitor_volumes_result(conn: &Connection) -> CoreResult<BTreeMap<String, f32>> {
    Ok(
        get_setting_strict::<BTreeMap<String, f32>>(conn, SETTING_MONITOR_VOLUMES)?
            .unwrap_or_default(),
    )
}

pub fn persist_monitor_volume(
    conn: &Connection,
    monitor_id: &str,
    volume: f32,
) -> Result<(), String> {
    let mut volumes = load_monitor_volumes(conn);
    if (volume - 1.0).abs() < f32::EPSILON {
        volumes.remove(monitor_id);
    } else {
        volumes.insert(monitor_id.to_string(), volume);
    }
    set_setting(conn, SETTING_MONITOR_VOLUMES, &volumes).map_err(|e| e.to_string())
}

/// `volume` must be a finite number in `0..=1`.
pub fn validate_volume(volume: f32) -> Result<f32, String> {
    if volume.is_finite() && (0.0..=1.0).contains(&volume) {
        Ok(volume)
    } else {
        Err("Volume must be between 0 and 1".into())
    }
}

/// Moves per-display data stored under an old monitor id to its new id, for each
/// `(old, new)` pair: the display's wallpaper, playlist position, pause, volume and the
/// persisted Studio selection ([`SETTING_SELECTED_MONITOR_ID`], a single value naming the old
/// id). Data already stored under the new id wins (for the single-valued selection, a value
/// already naming the new id is left alone). Used once at startup on Windows, where ids moved
/// from GDI names (`\\.\DISPLAY5`) to stable monitor ids.
///
/// `enumeration_complete` gates the whole move: the renames are only as
/// good as the display-identity enumeration they were derived from, and
/// an incomplete enumeration (a failed or partial query, whose list may
/// miss a display or name a stale target) must not move anything — the
/// caller would then persist the migrated flag over data it never read
/// correctly, orphaning the missing display's records permanently.
/// An incomplete enumeration is an `Err` before any read or write, so
/// the startup caller leaves the migrated flag unset and retries next
/// launch, when the enumeration may succeed.
pub fn migrate_monitor_ids(
    conn: &Connection,
    renames: &[(String, String)],
    enumeration_complete: bool,
) -> CoreResult<usize> {
    if !enumeration_complete {
        return Err(CoreError::InvalidInput(
            "display identity enumeration was incomplete; not migrating monitor ids".to_string(),
        ));
    }
    let mut moved = 0;
    // Result loaders: a failed read must surface as an error (the caller
    // then leaves the migrated flag unset and retries next launch) instead
    // of an empty default that silently skips the move and reports success.
    let mut pause = load_pause_result(conn)?;
    let mut volumes = load_monitor_volumes_result(conn)?;
    // The stored selection is an `Option<String>` JSON value (`null` when
    // no display is selected — see `persist_selected_monitor`): parse it as
    // such so a stored `null` reads as "no selection" instead of failing
    // the strict decode forever and blocking the whole migration.
    let mut selected =
        get_setting_strict::<Option<String>>(conn, SETTING_SELECTED_MONITOR_ID)?.flatten();
    let (mut pause_changed, mut volumes_changed, mut selected_changed) = (false, false, false);
    for (old, new) in renames.iter().filter(|(old, new)| old != new) {
        for table in ["monitor_assignments", "playlist_positions"] {
            moved += conn.execute(
                &format!(
                    "UPDATE {table} SET monitor_id = ?2 WHERE monitor_id = ?1
                     AND NOT EXISTS (SELECT 1 FROM {table} WHERE monitor_id = ?2)"
                ),
                rusqlite::params![old, new],
            )?;
        }
        if let Some(p) = pause.monitors.remove(old) {
            pause.monitors.entry(new.clone()).or_insert(p);
            pause_changed = true;
        }
        if let Some(v) = volumes.remove(old) {
            volumes.entry(new.clone()).or_insert(v);
            volumes_changed = true;
        }
        if selected.as_deref() == Some(old.as_str()) {
            selected = Some(new.clone());
            selected_changed = true;
        }
    }
    if pause_changed {
        set_setting(conn, SETTING_USER_PAUSE, &pause)?;
    }
    if volumes_changed {
        set_setting(conn, SETTING_MONITOR_VOLUMES, &volumes)?;
    }
    if selected_changed {
        set_setting(conn, SETTING_SELECTED_MONITOR_ID, &selected)?;
    }
    Ok(moved
        + usize::from(pause_changed)
        + usize::from(volumes_changed)
        + usize::from(selected_changed))
}

/// Whether any legacy-id data is still waiting to move (a row that
/// [`migrate_monitor_ids`] would move, a pause/volume entry under the old id, or the
/// persisted selection naming the old id).
/// `false` after a completed move, so a retry whose only leftover is the unsaved
/// `monitor_ids_migrated` flag skips the move entirely instead of re-running it
/// against whatever display now holds a legacy GDI name.
///
/// Fail-closed: any read error (pause, volumes, selection, or a row query)
/// reports `true` — `false` is returned only on definitive reads showing
/// nothing to move, so the startup caller can persist the migrated flag on
/// a `false` (and on a successful [`migrate_monitor_ids`]) without ever
/// enshrining an unread legacy row as migrated. An incomplete identity
/// enumeration (`enumeration_complete == false`) likewise reports `true`
/// without any DB read: the renames may be missing a display entirely, so
/// "nothing pending" under them is not definitive.
pub fn monitor_id_migration_pending(
    conn: &Connection,
    renames: &[(String, String)],
    enumeration_complete: bool,
) -> bool {
    if !enumeration_complete {
        return true;
    }
    monitor_id_migration_pending_result(conn, renames).unwrap_or(true)
}

fn monitor_id_migration_pending_result(
    conn: &Connection,
    renames: &[(String, String)],
) -> CoreResult<bool> {
    let pause = load_pause_result(conn)?;
    let volumes = load_monitor_volumes_result(conn)?;
    // Same `Option<String>` tolerance as `migrate_monitor_ids`: a stored
    // `null` selection is "nothing to move", not a read error.
    let selected =
        get_setting_strict::<Option<String>>(conn, SETTING_SELECTED_MONITOR_ID)?.flatten();
    for (old, new) in renames.iter().filter(|(old, new)| old != new) {
        if selected.as_deref() == Some(old.as_str())
            || pause.monitors.contains_key(old)
            || volumes.contains_key(old)
        {
            return Ok(true);
        }
        for table in ["monitor_assignments", "playlist_positions"] {
            let pending = conn.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM {table} WHERE monitor_id = ?1 \
                     AND NOT EXISTS (SELECT 1 FROM {table} WHERE monitor_id = ?2))"
                ),
                rusqlite::params![old, new],
                |row| row.get::<_, bool>(0),
            )?;
            if pending {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// `(GDI name, stable id)` for every connected Windows display whose id changed, plus
/// whether the identity enumeration behind the list was complete. `false` means the
/// enumeration failed or was incomplete (the returned renames are partial or stale):
/// the caller must not migrate under them or persist the migrated flag — both
/// [`migrate_monitor_ids`] and [`monitor_id_migration_pending`] fail closed on
/// `false`, so the migration retries next launch.
pub fn legacy_monitor_id_renames() -> (Vec<(String, String)>, bool) {
    let (identities, enumeration_complete) =
        truongpaper_platform::display_identity::display_identities_with_status();
    (renames_from_identities(&identities), enumeration_complete)
}

/// [`legacy_monitor_id_renames`] over a given identity set. Cloned
/// displays share one GDI source, so several per-target identities
/// legitimately carry the same GDI name with different stable ids:
/// emitting one rename per identity let enumeration order pick the
/// migration target (the first pair applied wins in
/// [`migrate_monitor_ids`]), which need not be the display the live
/// resolution names. Dedupe by GDI name (case-insensitive, like
/// `stable_id_for_gdi_name`) to that resolution's winner — the smallest
/// stable id for the name — so migrated data lands under the id the
/// live monitor actually resolves to, deterministically.
fn renames_from_identities(
    identities: &[truongpaper_platform::display_identity::DisplayIdentity],
) -> Vec<(String, String)> {
    use truongpaper_platform::display_identity::stable_id_for_gdi_name;
    let mut seen: Vec<String> = Vec::new();
    let mut renames = Vec::new();
    for identity in identities {
        if seen
            .iter()
            .any(|gdi| gdi.eq_ignore_ascii_case(&identity.gdi_name))
        {
            continue;
        }
        seen.push(identity.gdi_name.clone());
        let Some(winner) = stable_id_for_gdi_name(identities, &identity.gdi_name) else {
            continue;
        };
        if winner != identity.gdi_name {
            renames.push((identity.gdi_name.clone(), winner.to_string()));
        }
    }
    renames
}

/// Applies the persisted pause and display volumes to the host, and seeds
/// the backend Studio selection from [`SETTING_SELECTED_MONITOR_ID`] when
/// present. Called once during setup, before the render thread and the
/// webview bridge start, so the first frame already honors them — and so a
/// tray/hotkey Next before Studio is shown still targets the display the
/// user last selected (the frontend otherwise only reports its selection
/// after an in-Studio change, leaving the backend at `None`/primary).
pub fn restore_persisted(conn: &Connection, host: &WallpaperHost) {
    // Stored as an `Option<String>` JSON value (`null` = no selection):
    // a stored `null` seeds no selection, a stored string seeds it.
    if let Ok(Some(selected)) = get_setting::<Option<String>>(conn, SETTING_SELECTED_MONITOR_ID) {
        set_selected_monitor(selected);
    }
    let pause = load_pause(conn);
    host.set_user_paused(None, pause.global);
    for (id, paused) in &pause.monitors {
        host.set_user_paused(Some(id), *paused);
    }
    for (id, volume) in load_monitor_volumes(conn) {
        if let Ok(volume) = validate_volume(volume) {
            host.set_monitor_volume(&id, volume);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Actions shared by the tray menu and the global hotkeys
// ---------------------------------------------------------------------------------------------

/// Event the frontend emits when the user selects a display in Studio: `{ "monitorId": "..." }`.
pub const EVENT_SELECTED_MONITOR: &str = "ui://selected-monitor";

/// Display currently selected in Studio (`None` until the UI reports one),
/// plus the highest frontend `seq` token applied so far. The frontend
/// stamps every selection with a monotonic token (`Date.now()`-based, so
/// tokens order across windows); the backend listener drops tokens below
/// the last applied one, or a stale cross-window event delivered late
/// would revert the tray/hotkey target to an older display. An *equal*
/// token is the one exception: the frontend generator
/// (`max(Date.now(), own + 1)`) can mint the same millisecond token in two
/// windows for *different* displays, and first-wins would keep whichever
/// happened to land first — so an equal token naming a different monitor
/// applies, while equal + same monitor is a duplicate and drops. Both
/// fields live under one lock so the check and the store are atomic.
#[derive(Debug, Default)]
struct SelectedMonitorState {
    monitor_id: Option<String>,
    seq: u64,
}

static SELECTED_MONITOR: Mutex<SelectedMonitorState> =
    parking_lot::const_mutex(SelectedMonitorState {
        monitor_id: None,
        seq: 0,
    });

/// Direct (Rust-side) selection set: unconditional, and it leaves the
/// event `seq` guard untouched so a later stale event still loses. This is
/// the production seeding path for a restored selection
/// ([`restore_persisted`] at startup); the frontend otherwise drives the
/// selection through [`EVENT_SELECTED_MONITOR`], which
/// [`listen_selected_monitor`] applies (and persists) the same way.
pub fn set_selected_monitor(monitor_id: Option<String>) {
    SELECTED_MONITOR.lock().monitor_id = monitor_id.filter(|id| !id.trim().is_empty());
}

pub fn selected_monitor() -> Option<String> {
    SELECTED_MONITOR.lock().monitor_id.clone()
}

/// Applies one `ui://selected-monitor` event: a token below the last
/// applied one is stale and ignored entirely; a fresher token is recorded
/// even when the monitor is unchanged (mirroring the frontend listener).
/// An equal token applies only when it names a different monitor than the
/// last applied one (same-millisecond tokens minted independently by two
/// windows — see [`SelectedMonitorState`]); equal + same monitor drops as
/// a duplicate. Events without a token apply unconditionally.
fn apply_selected_monitor(monitor_id: Option<String>, seq: Option<u64>) -> bool {
    let mut state = SELECTED_MONITOR.lock();
    let monitor_id = monitor_id.filter(|id| !id.trim().is_empty());
    if let Some(seq) = seq {
        if seq < state.seq {
            return false;
        }
        if seq == state.seq && state.monitor_id == monitor_id {
            return false;
        }
        state.seq = seq;
    }
    state.monitor_id = monitor_id;
    true
}

/// Parses an `ui://selected-monitor` payload.
#[allow(dead_code)] // exercised by tests; production goes through `apply_selected_payload`
fn parse_selected_payload(payload: &str) -> Option<String> {
    parse_selected_payload_with_seq(payload).and_then(|(monitor_id, _seq)| monitor_id)
}

/// Strict `seq` token parse, mirroring the frontend listener
/// (`Number.isSafeInteger` + non-negative): only a finite JSON number with
/// an integral value in `0..=i64::MAX` is a token. Anything else present
/// (non-number, float fraction, negative, or above the sane bound) is
/// invalid — a huge token here would otherwise be recorded and block
/// every legitimate `Date.now()`-based frontend token forever.
fn strict_selected_seq(value: &serde_json::Value) -> Option<u64> {
    let number = value.as_number()?;
    if let Some(u) = number.as_u64() {
        return (u <= i64::MAX as u64).then_some(u);
    }
    let f = number.as_f64()?;
    // Strict bound below 2^63: `i64::MAX as f64` rounds *up* to exactly
    // 2^63, so `f <= i64::MAX as f64` would admit 2^63 itself, whose cast to
    // an integer saturates/overflows the bound. The largest f64 below 2^63
    // is integral and fits. (Exact power of two, no rounding ambiguity.)
    if f.is_finite() && f.fract() == 0.0 && f >= 0.0 && f < 9_223_372_036_854_775_808.0 {
        Some(f as u64)
    } else {
        None
    }
}

/// Parses an `ui://selected-monitor` payload into `(monitorId, seq)`.
/// `None` is an invalid payload to ignore entirely: unparseable, or a
/// `seq` that is present but not a strict token (see
/// [`strict_selected_seq`]) — a present-but-invalid seq must never
/// degrade to the token-less path, which would apply unconditionally.
/// An *absent* `seq` stays token-less (legacy emitters).
fn parse_selected_payload_with_seq(payload: &str) -> Option<(Option<String>, Option<u64>)> {
    let value = serde_json::from_str::<serde_json::Value>(payload).ok()?;
    let monitor_id = value
        .get("monitorId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let seq = match value.get("seq") {
        None => None,
        Some(v) => Some(strict_selected_seq(v)?),
    };
    Some((monitor_id, seq))
}

/// Parses and applies one `ui://selected-monitor` payload (see
/// [`apply_selected_monitor`] for the seq-token rule). Returns whether a
/// selection was applied (and so should be persisted by the listener).
/// Invalid payloads — unparseable, a present-but-invalid `seq`, or a
/// missing/empty/blank/whitespace-padded `monitorId` — are ignored
/// entirely: no clear of the current selection, no `seq` record (a
/// garbage token must not block a later legitimate equal-seq event), and
/// no persist. A padded id names no real monitor, so it is garbage too,
/// not a selection to store verbatim.
fn apply_selected_payload(payload: &str) -> bool {
    let Some((monitor_id, seq)) = parse_selected_payload_with_seq(payload) else {
        return false;
    };
    let Some(monitor_id) =
        monitor_id.filter(|id| !id.trim().is_empty() && id.trim() == id.as_str())
    else {
        return false;
    };
    apply_selected_monitor(Some(monitor_id), seq)
}

/// Persists the current backend selection under
/// [`SETTING_SELECTED_MONITOR_ID`], so [`restore_persisted`] can seed it
/// again next startup (before Studio shows/restores its own selection).
fn persist_selected_monitor(conn: &Connection) -> CoreResult<()> {
    set_setting(conn, SETTING_SELECTED_MONITOR_ID, &selected_monitor())
}

/// Tracks the Studio display selection so the tray and hotkeys act on it.
/// Every applied event is also persisted backend-side
/// ([`persist_selected_monitor`]): the frontend's own copy lives in
/// `localStorage`, which only an in-Studio change emits — persisting here
/// is what lets a later startup seed the backend selection from settings
/// instead of defaulting to the primary display.
pub fn listen_selected_monitor(app: &AppHandle) {
    let app_handle = app.clone();
    app.listen(EVENT_SELECTED_MONITOR, move |event| {
        // Persist only an applied selection: invalid payloads (and stale
        // drops) leave both the in-memory selection and the persisted
        // copy untouched.
        if apply_selected_payload(event.payload()) {
            if let Some(state) = app_handle.try_state::<AppState>() {
                let _ = persist_selected_monitor(&state.db.lock());
            }
        }
    });
}

/// The display Next acts on: the one selected in Studio while it is connected, else the primary
/// display, else the first one.
pub fn pick_target_monitor<'a, T>(
    selected: Option<&str>,
    monitors: &'a [T],
    id_of: impl Fn(&T) -> &str,
    is_primary: impl Fn(&T) -> bool,
) -> Option<&'a T> {
    selected
        .and_then(|id| monitors.iter().find(|m| id_of(m) == id))
        .or_else(|| monitors.iter().find(|m| is_primary(m)))
        .or_else(|| monitors.first())
}

/// Next wallpaper on the display selected in Studio (primary when none): the next photo, or the
/// next playlist item.
pub fn next_wallpaper(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(err) = next_wallpaper_now(&app).await {
            tracing::warn!("next wallpaper: {err}");
        }
    });
}

pub async fn next_wallpaper_now(app: &AppHandle) -> Result<(), String> {
    crate::commands::updater::ensure_not_updater_shutdown()?;
    let monitors = live_monitors(app);
    let target = pick_target_monitor(
        selected_monitor().as_deref(),
        &monitors,
        |m| m.id.as_str(),
        |m| m.is_primary,
    )
    .cloned()
    .ok_or("No display is connected")?;
    next_on_monitor(app, &target.id).await
}

/// Whether a playlist item can actually be shown right now. The Workshop check
/// hashes Application executables and runs via `workshop_playable_async`
/// (`spawn_blocking` inside `commands/monitor.rs`), never on this async task —
/// unless the scheduler's 60 s verdict cache already has a fresh entry for
/// this Application executable, which is reused instead of re-hashing. On a
/// miss `scheduler::workshop_playable_verdict` stores the fresh verdict back
/// into that cache, so the next simulation step (and the next tick) reuses it
/// instead of hashing the same executable again within the TTL.
async fn playlist_item_playable_now(state: &AppState, item: &crate::models::PlaylistItem) -> bool {
    match item {
        crate::models::PlaylistItem::PhotoApiDraw => true,
        crate::models::PlaylistItem::Workshop { wallpaper_id } => {
            crate::scheduler::workshop_playable_verdict(state, wallpaper_id).await
        }
    }
}

/// Index of the first allowed+playable item (the scheduler's `first_index`),
/// computed with the same (cache-aware) checks as the rest of this module.
async fn first_playable_index(
    state: &AppState,
    playlist: &crate::models::Playlist,
) -> Option<usize> {
    for (index, item) in playlist.items.iter().enumerate() {
        if crate::scheduler::playlist_item_allowed(playlist.mode, item)
            && playlist_item_playable_now(state, item).await
        {
            return Some(index);
        }
    }
    None
}

/// A scheduler reset pending for the monitor that re-seeds its playlist index
/// before a queued forced Next is applied (`RotationScheduler::plan`):
/// `FirstItem` (source change / playlist restart) resets to the first
/// allowed+playable item, `RestoreCurrent` (disconnect restore) resumes the
/// current item when still allowed+playable, else the first such item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingReset {
    None,
    FirstItem,
    RestoreCurrent,
}

/// Whether the scheduler's forced-Next path will advance `playlist`.
///
/// Mirrors the scheduler exactly. When a live schedule entry exists
/// (`live_entry`, from `scheduler::live_playlist_index`), `rotation_action`
/// reads its *raw* index: the search wraps from `raw % len` and the
/// unchanged-single-Workshop rule compares against the raw index — an
/// invalid persisted index does not re-seed an existing entry. With no live
/// entry, schedule creation seeds from the persisted position via the
/// scheduler's `saved_index` gate (in range, mode-allowed and playable);
/// an invalid persisted index — out of range, disallowed, or unplayable —
/// and no persisted position at all seed with the first allowed+playable
/// item, exactly like schedule creation. From the seeded/live index the
/// search goes forward (wrapping) for the first allowed+playable item.
///
/// A pending scheduler reset (`pending_reset`) supersedes both indexes: the
/// next tick resets the entry (source change / playlist restart to the first
/// item, disconnect restore to the current-or-first item) and only then
/// applies the requeued forced Next from the reset index.
async fn forced_next_can_advance(
    state: &AppState,
    playlist: &crate::models::Playlist,
    persisted: Option<usize>,
    live_entry: Option<usize>,
    pending_reset: PendingReset,
) -> bool {
    let len = playlist.items.len();
    if len == 0 {
        return false;
    }
    // The persisted-seed gate only matters with no live entry and no pending
    // reset; elsewhere `plan` never consults it for the forced branch.
    let seeded = if pending_reset == PendingReset::None && live_entry.is_none() {
        match persisted {
            Some(raw) if raw < len => {
                let item = &playlist.items[raw];
                if crate::scheduler::playlist_item_allowed(playlist.mode, item)
                    && playlist_item_playable_now(state, item).await
                {
                    Some(raw)
                } else {
                    None
                }
            }
            _ => None,
        }
    } else {
        None
    };
    let (search_from, unchanged_index) = match pending_reset {
        PendingReset::FirstItem => {
            let Some(first) = first_playable_index(state, playlist).await else {
                return false;
            };
            (first, first)
        }
        PendingReset::RestoreCurrent => {
            // `restored_playlist_action`: keep the live raw index when its
            // item is still allowed+playable, else the first such item.
            let restored = match live_entry {
                Some(raw) if raw < len => {
                    let item = &playlist.items[raw];
                    if crate::scheduler::playlist_item_allowed(playlist.mode, item)
                        && playlist_item_playable_now(state, item).await
                    {
                        Some(raw)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            match restored {
                Some(raw) => (raw, raw),
                None => {
                    let Some(first) = first_playable_index(state, playlist).await else {
                        return false;
                    };
                    (first, first)
                }
            }
        }
        PendingReset::None => match live_entry {
            // Live entry: mirror `rotation_action`'s raw-index semantics (both
            // the wrapped search start and the raw unchanged comparison).
            Some(raw) => (raw % len, raw),
            None => match seeded {
                Some(raw) => (raw, raw),
                None => {
                    let Some(first) = first_playable_index(state, playlist).await else {
                        return false;
                    };
                    (first, first)
                }
            },
        },
    };
    let mut next = None;
    for step in 1..=len {
        let idx = (search_from + step) % len;
        let item = &playlist.items[idx];
        if crate::scheduler::playlist_item_allowed(playlist.mode, item)
            && playlist_item_playable_now(state, item).await
        {
            next = Some(idx);
            break;
        }
    }
    next.is_some_and(|next| {
        !(next == unchanged_index
            && matches!(
                playlist.items.get(next),
                Some(crate::models::PlaylistItem::Workshop { .. })
            ))
    })
}

/// Whether a forced playlist Next validated for `playlist_id` may still be
/// queued for `monitor_id`: the display is still connected and its current
/// source is still that same playlist. Re-checked after the playability
/// simulation's awaits (`next_on_monitor`): a disconnect or a source /
/// playlist change landing during the awaits must not queue a forced Next
/// for a display (or playlist) that no longer matches the validation.
/// Pure; unit tested.
fn playlist_next_target_still_current(
    connected: bool,
    current_source: &WallpaperSource,
    playlist_id: &str,
) -> bool {
    connected
        && matches!(
            current_source,
            WallpaperSource::Playlist { playlist_id: id } if id == playlist_id
        )
}

/// The pending reset and effective live index a forced Next must be
/// simulated from, derived from one atomic `live_reset_snapshot`: a
/// first-item reset (source change / playlist restart / restore) reseeds
/// the entry before the forced Next applies, and a queued non-restart
/// manual note reverts the entry to the displayed rollback base when the
/// next tick drains it (unless a first-item reset overwrites the revert),
/// so the simulation starts from the reverted index, not the live
/// mirror's advanced (unshown) one.
fn pending_reset_and_effective_index(
    reset_snapshot: &crate::scheduler::LiveResetSnapshot,
) -> (PendingReset, Option<usize>) {
    let live_state = reset_snapshot.live;
    let pending_reset = match live_state {
        Some(s) if s.source_changed || s.restart_playlist_pending => PendingReset::FirstItem,
        Some(s) if s.restore_pending => PendingReset::RestoreCurrent,
        _ if reset_snapshot.entryless_playlist_restart_pending => PendingReset::FirstItem,
        _ if reset_snapshot.queued_playlist_restart_pending => PendingReset::FirstItem,
        _ if reset_snapshot.drained_playlist_restart_pending => PendingReset::FirstItem,
        _ => PendingReset::None,
    };
    let effective_live_index = if pending_reset == PendingReset::FirstItem {
        live_state.map(|s| s.playlist_index)
    } else {
        reset_snapshot
            .manual_revert_index
            .map(Some)
            .unwrap_or_else(|| live_state.map(|s| s.playlist_index))
    };
    (pending_reset, effective_live_index)
}

/// Next photo, or next playlist item, on one display.
pub async fn next_on_monitor(app: &AppHandle, monitor_id: &str) -> Result<(), String> {
    let state = app.try_state::<AppState>().ok_or("App is starting")?;
    let photo = app
        .try_state::<PhotoServiceState>()
        .ok_or("App is starting")?;
    if !live_monitors(app).iter().any(|m| m.id == monitor_id) {
        return Err(format!("Monitor '{monitor_id}' is not connected"));
    }
    let source = crate::db::monitor_sources(&state.db.lock())?
        .remove(monitor_id)
        .unwrap_or_default();
    match source {
        WallpaperSource::PhotoApi => {
            // `rotate_photo_next(manual = true)` already bumps the manual
            // generation under the apply lock (commands::photo); a second
            // bump here would double-count the same manual action.
            rotate_photo_next(app, &photo, Some(monitor_id.to_string()), true).await?;
            Ok(())
        }
        WallpaperSource::Playlist { playlist_id } => {
            // Validate first: the scheduler silently drops a next-request it cannot advance
            // (missing/empty playlist, no allowed item, single unchanged Workshop item), so
            // report that here instead of success.
            // One lock scope for both reads: the guard ends here, well before
            // the await below (a `MutexGuard` held across an await would make
            // this future non-`Send`).
            let (playlist, current) = {
                let conn = state.db.lock();
                let playlist = crate::db::get_playlist(&conn, playlist_id.as_str())?;
                let current = crate::db::load_playlist_positions(&conn)?
                    .get(monitor_id)
                    .filter(|(id, _)| id.as_str() == playlist_id.as_str())
                    .map(|(_, index)| *index);
                (playlist, current)
            };
            let Some(playlist) = playlist else {
                return Err("This playlist has nothing to advance".into());
            };
            // The playability simulation hashes Application executables; it runs
            // through the async helpers in `commands/monitor.rs` (each check on a
            // blocking worker), never synchronously on this async task.
            // `next_on_monitor` is async — its callers are the `playback_next`
            // command and `next_wallpaper_now`.
            // A scheduler reset pending for this monitor (source change /
            // playlist restart / restore, an entry-less deferred restart, or a
            // playlist-restart manual note still queued in the scheduler, or
            // one already drained this tick but carried by neither mirror
            // flag — drained notes reset to the first item on the next tick,
            // which then requeues this forced Next) re-seeds the index before
            // the forced Next is applied, so the simulation must start from
            // the reset index, not the raw one.
            // One atomic snapshot (live mirror + every restart flag under
            // the scheduler's locks together): reading the accessors
            // separately could mix a drained note's before/after states
            // and miss or invent the pending reset.
            let reset_snapshot = crate::scheduler::live_reset_snapshot(
                &state.host,
                monitor_id,
                &WallpaperSource::Playlist {
                    playlist_id: playlist_id.clone(),
                },
            );
            let (pending_reset, effective_live_index) =
                pending_reset_and_effective_index(&reset_snapshot);
            let can_advance = forced_next_can_advance(
                &state,
                &playlist,
                current,
                effective_live_index,
                pending_reset,
            )
            .await;
            if !can_advance {
                return Err("This playlist has nothing to advance".into());
            }
            // The simulation above awaits (Application executable hashes):
            // an updater shutdown may have begun meanwhile, so recheck
            // before queueing the forced Next for a dying scheduler.
            crate::commands::updater::ensure_not_updater_shutdown()?;
            // The awaits above also span disconnects and source/playlist
            // changes: recheck that this display is still connected and
            // still shows the playlist the simulation validated, before
            // queueing the forced Next for it.
            let connected = live_monitors(app).iter().any(|m| m.id == monitor_id);
            if !connected {
                return Err(format!("Monitor '{monitor_id}' is not connected"));
            }
            let current_source = crate::db::monitor_sources(&state.db.lock())?
                .remove(monitor_id)
                .unwrap_or_default();
            if !playlist_next_target_still_current(connected, &current_source, playlist_id.as_str())
            {
                return Err("This playlist has nothing to advance".into());
            }
            // The connected/source recheck alone is not enough: the
            // simulation's awaits also span playlist-content edits and
            // scheduler reset/index changes, so the `can_advance`
            // validated above may describe contents (or a reset/index)
            // that no longer exist. Re-derive it from fresh contents,
            // reset state and index before queueing the forced Next.
            let (fresh_playlist, fresh_current) = {
                let conn = state.db.lock();
                let playlist = crate::db::get_playlist(&conn, playlist_id.as_str())?;
                let current = crate::db::load_playlist_positions(&conn)?
                    .get(monitor_id)
                    .filter(|(id, _)| id.as_str() == playlist_id.as_str())
                    .map(|(_, index)| *index);
                (playlist, current)
            };
            let Some(fresh_playlist) = fresh_playlist else {
                return Err("This playlist has nothing to advance".into());
            };
            let fresh_reset_snapshot = crate::scheduler::live_reset_snapshot(
                &state.host,
                monitor_id,
                &WallpaperSource::Playlist {
                    playlist_id: playlist_id.clone(),
                },
            );
            let (fresh_pending_reset, fresh_effective_live_index) =
                pending_reset_and_effective_index(&fresh_reset_snapshot);
            let can_advance_now = forced_next_can_advance(
                &state,
                &fresh_playlist,
                fresh_current,
                fresh_effective_live_index,
                fresh_pending_reset,
            )
            .await;
            if !can_advance_now {
                return Err("This playlist has nothing to advance".into());
            }
            // The re-derivation above awaits again: an updater shutdown
            // may have begun meanwhile.
            crate::commands::updater::ensure_not_updater_shutdown()?;
            // That second await spans disconnects and source/playlist
            // changes just like the first simulation did, so recheck
            // connected/source once more before queueing: a display that
            // disconnected (or moved to another source) during the
            // re-derivation must not receive a forced Next validated for
            // a playlist it no longer shows.
            let connected = live_monitors(app).iter().any(|m| m.id == monitor_id);
            if !connected {
                return Err(format!("Monitor '{monitor_id}' is not connected"));
            }
            let current_source = crate::db::monitor_sources(&state.db.lock())?
                .remove(monitor_id)
                .unwrap_or_default();
            if !playlist_next_target_still_current(connected, &current_source, playlist_id.as_str())
            {
                return Err("This playlist has nothing to advance".into());
            }
            crate::scheduler::request_next(monitor_id);
            Ok(())
        }
        WallpaperSource::Workshop { .. } => {
            Err("This display shows a single wallpaper: nothing to advance".into())
        }
        WallpaperSource::None => Err("This display has no wallpaper: nothing to advance".into()),
    }
}

/// Studio and menu bar "Next": the next photo or playlist item on `monitor_id`.
#[tauri::command]
pub async fn playback_next(app: AppHandle, monitor_id: String) -> Result<(), String> {
    crate::commands::updater::ensure_not_updater_shutdown()?;
    next_on_monitor(&app, &monitor_id).await
}

/// Effective user-pause state of one display, merging host state with the
/// persisted per-monitor exceptions: an installed runtime (generation != 0,
/// i.e. a wallpaper actually landed, so its in-memory value is newer than
/// the persisted snapshot) wins; an absent or generation-0 entry (created
/// unseeded, e.g. by a monitors-changed refresh racing the pause seeding)
/// reads the persisted exception the seed would land, falling back to the
/// persisted global. This is the single source both the toggle decision
/// ([`toggle_pause_now`]) and the tray pause label (`tray::refresh_pause_label`)
/// must use, so the label never promises "Resume" for a state the toggle
/// would read as "pause again" (and vice versa).
pub fn effective_user_paused(
    host: &WallpaperHost,
    persisted: &PauseState,
    monitor_id: &str,
) -> bool {
    match host.monitor(monitor_id) {
        Some(rt) if rt.generation != 0 => rt.user_paused,
        _ => persisted
            .monitors
            .get(monitor_id)
            .copied()
            .unwrap_or(persisted.global),
    }
}

/// Whether every connected display counts as paused under
/// [`effective_user_paused`] — the condition the tray label shows "Resume"
/// for and [`toggle_pause_now`] resumes on. With no connected display it
/// falls back to the host's global flag (the `""` entry), as before.
pub fn all_displays_paused(
    host: &WallpaperHost,
    persisted: &PauseState,
    monitor_ids: &[String],
) -> bool {
    if monitor_ids.is_empty() {
        host.user_paused("")
    } else {
        monitor_ids
            .iter()
            .all(|id| effective_user_paused(host, persisted, id))
    }
}

/// Pause every display, or resume them all when every display is already paused. This is
/// deliberately "all displays", whatever display Studio has selected.
pub fn toggle_pause(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(err) = toggle_pause_now(&app) {
            tracing::warn!("toggle pause: {err}");
        }
    });
}

pub fn toggle_pause_now(app: &AppHandle) -> Result<(), String> {
    crate::commands::updater::ensure_not_updater_shutdown()?;
    let state = app.try_state::<AppState>().ok_or("App is starting")?;
    let monitors = live_monitors(app);
    // Atomic read-decide-write under the DB lock — the same lock
    // `apply_user_pause` (commands::monitor) holds across its persist +
    // host setter, inlined here because that helper takes the lock itself
    // (holding it across the call would deadlock) and the decision must
    // not be separated from the write it steers: deciding from the host
    // state and only then applying let a concurrent pause write land in
    // between, so two rapid toggles both read "unpaused" and both paused
    // instead of the second resuming. Persist first (a failed write keeps
    // the old host state), setter and emit under the same lock so emit
    // order is persist order (see `apply_user_pause`).
    let conn = state.db.lock();
    // Decide from the same merged source the tray label uses
    // (`all_displays_paused`): host state alone reads unseeded
    // generation-0 entries at their defaults, so a click on a tray item
    // reading "Resume All Displays" could pause again instead of
    // resuming. Persisted exceptions are read under this same DB lock.
    let persisted = load_pause(&conn);
    let monitor_ids: Vec<String> = monitors.iter().map(|m| m.id.clone()).collect();
    let pause = !all_displays_paused(&state.host, &persisted, &monitor_ids);
    persist_pause(&conn, None, pause).map_err(|err| err.to_string())?;
    state.host.set_user_paused(None, pause);
    let _ = app.emit(
        EVENT_PLAYBACK_PAUSE_CHANGED,
        PlaybackPauseChanged {
            monitor_id: None,
            paused: pause,
        },
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Global hotkeys
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Next,
    Pause,
}

#[derive(Default, Clone)]
struct Registered {
    next: Option<Shortcut>,
    pause: Option<Shortcut>,
}

static REGISTERED: Mutex<Registered> = parking_lot::const_mutex(Registered {
    next: None,
    pause: None,
});
/// Serializes [`apply_hotkeys`]. `REGISTERED` itself is never held across a plugin call: those
/// wait for the main thread, where [`on_shortcut`] locks `REGISTERED` (a hotkey pressed during
/// a change would otherwise freeze the app).
static APPLYING: Mutex<()> = parking_lot::const_mutex(());

/// Why an orphaned shortcut is in [`ORPHANED`]: the two kinds need opposite retries.
/// `StillRegistered` (a failed `unregister` left it OS-registered, swallowing
/// keypresses) is retried by unregistering. `NotRegistered` (a failed *re-register*
/// during a rollback restore left it not registered at all, and untracked) must
/// instead be *registered* again when wanted — unregistering it would never bring
/// the hotkey back — and simply forgotten when no longer wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrphanKind {
    StillRegistered,
    NotRegistered,
}

#[derive(Debug, Clone, Copy)]
struct OrphanedShortcut {
    shortcut: Shortcut,
    kind: OrphanKind,
}

/// Shortcuts `REGISTERED` no longer tracks (see [`OrphanKind`]). Retried at the
/// start of the next [`apply_hotkeys`] instead of being forgotten.
static ORPHANED: Mutex<Vec<OrphanedShortcut>> = parking_lot::const_mutex(Vec::new());

/// `(still-registered zombie, not-registered)` orphan counts, for error reporting.
fn orphan_kind_counts() -> (usize, usize) {
    let orphans = ORPHANED.lock();
    (
        orphans
            .iter()
            .filter(|o| o.kind == OrphanKind::StillRegistered)
            .count(),
        orphans
            .iter()
            .filter(|o| o.kind == OrphanKind::NotRegistered)
            .count(),
    )
}

/// Whether failed-unregister shortcuts are waiting for their next retry. The settings
/// command uses this to route same-value saves through [`apply_hotkeys`] (whose first
/// step retries orphans) instead of skipping the call entirely when nothing changed.
pub fn has_orphaned_hotkeys() -> bool {
    !ORPHANED.lock().is_empty()
}

/// Empty = disabled (`None`); otherwise a valid Tauri accelerator such as `CmdOrCtrl+Alt+P`.
///
/// Modifier-less (and Shift-only) shortcuts are rejected for ordinary keys: a global `P` or
/// `Shift+P` would swallow normal typing system-wide. Bare F-keys and media/volume keys are
/// exempt (they have no typing role). On Windows `Ctrl+Alt` alone is also rejected for
/// printable keys: AltGr is Ctrl+Alt there, so it would swallow AltGr characters.
pub fn parse_accelerator(raw: &str) -> Result<Option<Shortcut>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.chars().count() > 64 {
        return Err(format!("'{raw}' is not a valid shortcut: too long"));
    }
    let shortcut: Shortcut = raw
        .parse()
        .map_err(|e| format!("'{raw}' is not a valid shortcut: {e}"))?;
    let bare_ok = {
        let name = format!("{:?}", shortcut.key);
        let f_key = name
            .strip_prefix('F')
            .is_some_and(|rest| rest.parse::<u32>().is_ok_and(|n| (1..=35).contains(&n)));
        f_key || name.starts_with("Media") || name.starts_with("Audio")
    };
    let mods = shortcut.mods;
    use tauri_plugin_global_shortcut::Modifiers;
    let only_shift_or_none = mods.is_empty() || mods == Modifiers::SHIFT;
    if only_shift_or_none && !bare_ok {
        return Err(format!(
            "'{raw}' is not a valid shortcut: it needs a Ctrl, Alt or Cmd modifier (a bare or Shift-only key would swallow normal typing everywhere; add e.g. Ctrl+)"
        ));
    }
    if cfg!(target_os = "windows") && mods == (Modifiers::CONTROL | Modifiers::ALT) && !bare_ok {
        return Err(format!(
            "'{raw}' is not a valid shortcut: Ctrl+Alt conflicts with AltGr on Windows (add Shift to make it Ctrl+Alt+Shift+…)"
        ));
    }
    Ok(Some(shortcut))
}

/// The user-facing message for a failed hotkey registration, classified by
/// the register error's text: the plugin surfaces OS-level failures whose
/// remedies differ — an unknown/unsupported key (bad scancode), a permission
/// or event-tap refusal (macOS Accessibility), or a genuine already-taken
/// conflict — and claiming "already taken" for all of them sends the user to
/// free a shortcut that was never the problem. The needles include the real
/// `global-hotkey` 0.8 macOS error strings: media keys register through a
/// `CGEventTap`, whose creation failure surfaces verbatim as "Failed to
/// watch media key event" (no "permission"/"tap" wording to match), and an
/// ordinary-key `RegisterEventHotKey` failure wraps as "Unable to register
/// hotkey: RegisterEventHotKey failed for …" (no "already"/"registered"
/// wording to match). Pure; unit tested.
fn hotkey_register_failure_message(label: &str, raw: &str, err: &str) -> String {
    let raw = raw.trim();
    let lower = err.to_ascii_lowercase();
    if lower.contains("permission")
        || lower.contains("accessibility")
        || lower.contains("event tap")
        || lower.contains("cgeventtap")
        || lower.contains("failed to watch media key event")
        || lower.contains("not trusted")
        || lower.contains("trust")
    {
        format!(
            "Cannot use '{raw}' for {label}: registering it needs a permission this app does not have (on macOS, Accessibility / event-tap access) ({err})"
        )
    } else if lower.contains("unknown")
        || lower.contains("unsupported")
        || lower.contains("unrecognized")
        || lower.contains("invalid")
        || lower.contains("scancode")
        || lower.contains("no such key")
    {
        format!(
            "Cannot use '{raw}' for {label}: that key is not recognized or not supported on this system ({err})"
        )
    } else if lower.contains("already")
        || lower.contains("taken")
        || lower.contains("in use")
        || lower.contains("registered")
        || lower.contains("registereventhotkey failed")
    {
        format!(
            "Cannot use '{raw}' for {label}: it is already taken by another shortcut or application ({err})"
        )
    } else {
        format!("Cannot use '{raw}' for {label}: it could not be registered ({err})")
    }
}

/// Plugin callback: runs the action of a pressed registered shortcut.
pub fn on_shortcut(app: &AppHandle, shortcut: &Shortcut, state: ShortcutState) {
    if state != ShortcutState::Pressed {
        return;
    }
    let action = {
        let registered = REGISTERED.lock();
        if registered.next.as_ref() == Some(shortcut) {
            Action::Next
        } else if registered.pause.as_ref() == Some(shortcut) {
            Action::Pause
        } else {
            return;
        }
    };
    match action {
        Action::Next => next_wallpaper(app),
        Action::Pause => toggle_pause(app),
    }
}

/// Records `shortcut` in [`ORPHANED`] (once), for retry at the next swap.
fn track_orphan(shortcut: Shortcut) {
    track_orphan_kind(shortcut, OrphanKind::StillRegistered);
}

/// Like [`track_orphan`], for a shortcut a failed re-register left *not* OS-registered.
fn track_orphan_not_registered(shortcut: Shortcut) {
    track_orphan_kind(shortcut, OrphanKind::NotRegistered);
}

fn track_orphan_kind(shortcut: Shortcut, kind: OrphanKind) {
    let mut orphans = ORPHANED.lock();
    if let Some(existing) = orphans.iter_mut().find(|o| o.shortcut == shortcut) {
        // StillRegistered dominates: a shortcut tracked as not-registered can be
        // re-registered later, and if the cleanup unregister then fails it is a
        // live zombie that must be retried by unregistering — never downgraded.
        if kind == OrphanKind::StillRegistered {
            existing.kind = OrphanKind::StillRegistered;
        }
    } else {
        orphans.push(OrphanedShortcut { shortcut, kind });
    }
}

/// Replaces the registered hotkeys. On failure (invalid, duplicate or already taken by another
/// application) the previous hotkeys stay registered and a clear error is returned.
/// The empty target is the force path: it clears tracking even if a previous shortcut
/// refuses to unregister (updater shutdown / disabling both hotkeys), tracking any
/// failure as orphaned instead of aborting back to the removed hotkeys.
pub fn apply_hotkeys(app: &AppHandle, next: &str, pause: &str) -> Result<(), String> {
    let _applying = APPLYING.lock();
    // In-lock recheck of the updater shutdown flag: a settings thread preempted
    // between its flag sample and this lock must not re-register shortcuts the
    // updater already unregistered. Non-empty targets degrade to the empty
    // force-clear path below (previous unregistered, nothing registered); the
    // updater's own empty-target call is unaffected.
    let (next, pause) = if crate::commands::updater::updater_shutdown_requested()
        && (!next.is_empty() || !pause.is_empty())
    {
        ("", "")
    } else {
        (next, pause)
    };
    let manager = app.global_shortcut();
    // Unregister with one retry and a log line: a discarded error here leaves an OS-level
    // "zombie" shortcut that swallows keypresses. Zombies that survive the retry are kept
    // in `ORPHANED` and retried on the next swap rather than forgotten.
    let unregister = |shortcut: Shortcut| -> bool {
        match manager.unregister(shortcut) {
            Ok(()) => true,
            Err(first) => {
                tracing::warn!("unregistering hotkey {shortcut:?} failed ({first}); retrying");
                match manager.unregister(shortcut) {
                    Ok(()) => true,
                    Err(second) => {
                        tracing::warn!(
                            "hotkey {shortcut:?} could not be unregistered ({second}); it stays registered with the OS until a later swap retries it"
                        );
                        false
                    }
                }
            }
        }
    };
    // Parse the wanted set first (deferring its error until after the
    // zombie retry below): which still-registered orphans the retry may
    // unregister depends on the wanted set. A wanted orphan must NOT be
    // unregistered by the retry — the orphan handling below *adopts* a
    // wanted still-registered orphan on the evidence it never left the
    // OS, and unregistering it first strands `REGISTERED` on a shortcut
    // the OS no longer has. The same protection covers a
    // previous-tracked orphan (still in `REGISTERED`): it is either
    // adopted below or released by the release loop, never unregistered
    // out from under adoption. Protected orphans stay tracked until
    // publish/adoption (or the release loop) resolves them, so an
    // invalid wanted set keeps previous-tracked zombies pending instead
    // of unregistering them blind.
    let wanted_result = (|| -> Result<Registered, String> {
        let wanted = Registered {
            next: parse_accelerator(next)?,
            pause: parse_accelerator(pause)?,
        };
        if wanted.next.is_some() && wanted.next == wanted.pause {
            return Err("Next and Pause cannot use the same shortcut".into());
        }
        Ok(wanted)
    })();
    let previous = REGISTERED.lock().clone();
    let wanted_shortcuts: Vec<Shortcut> = match &wanted_result {
        Ok(wanted) => [wanted.next, wanted.pause].into_iter().flatten().collect(),
        Err(_) => Vec::new(),
    };
    // Retry still-registered zombies before the early return below
    // (invalid/duplicate wanted), so a same-value or rejected apply still gets
    // the retry instead of skipping it — except the protected orphans
    // above. The settings command only calls this
    // when a hotkey changed, so this is also the retry a same-value re-save
    // would get if it reached here at all. Not-registered orphans are left in
    // place here: their retry (register-if-wanted, else forget) needs the
    // parsed wanted set below, and an invalid wanted set keeps them pending.
    {
        let mut orphans = ORPHANED.lock();
        let pending = std::mem::take(&mut *orphans);
        let mut kept = Vec::new();
        for orphan in pending {
            match orphan.kind {
                OrphanKind::StillRegistered => {
                    let protected = wanted_shortcuts.contains(&orphan.shortcut)
                        || Some(orphan.shortcut) == previous.next
                        || Some(orphan.shortcut) == previous.pause;
                    if protected {
                        kept.push(orphan);
                    } else if !unregister(orphan.shortcut) {
                        kept.push(orphan);
                    }
                }
                OrphanKind::NotRegistered => kept.push(orphan),
            }
        }
        *orphans = kept;
    }
    let wanted = wanted_result?;
    // Publish the wanted mapping BEFORE the orphan retry's OS
    // registrations below (and before the release loop): a press
    // delivered during the swap is then either ignored (still physically
    // on the old shortcut) or routed to the new action, never misrouted
    // through the stale mapping — registering a wanted orphan while
    // `REGISTERED` still held the previous mapping routed its presses by
    // the previous slot (e.g. Pause for a shortcut wanted as Next). The
    // assignment itself holds `REGISTERED` only momentarily, never
    // across a plugin call (see the lock invariant on `REGISTERED`).
    *REGISTERED.lock() = wanted.clone();
    // Retry orphans against the wanted set: a not-registered one that is wanted
    // again is registered now (and recorded in `already_registered` so the
    // commit loop below does not register it twice — the failed-restore slot
    // was cleared from `REGISTERED`, so the release loop below will not touch
    // it); a still-registered one that is wanted again is adopted straight
    // into `already_registered` (it never left the OS); one that is no longer
    // wanted is simply forgotten when not-registered, since nothing is
    // OS-registered for it, or kept for the next unregister retry when it is
    // still registered. A failed re-register stays tracked for next time.
    let mut already_registered: Vec<Shortcut> = Vec::new();
    // Still-registered orphans adopted below, kept apart from
    // `already_registered`: an adopted shortcut was never re-registered by
    // this swap (it is still zombie-registered from before) and may *also*
    // be a previous hotkey in `REGISTERED` — treating it as freshly
    // registered let the release loop unregister it and the commit loop
    // then skip re-registering it as "already registered", leaving
    // `REGISTERED` pointing at a shortcut the OS no longer has. Adopted
    // entries are excluded from the release loop (when previous) and are
    // only trusted at commit while live evidence says they were never
    // released in this swap.
    let mut adopted_registered: Vec<Shortcut> = Vec::new();
    {
        let mut orphans = ORPHANED.lock();
        let pending = std::mem::take(&mut *orphans);
        let mut kept = Vec::new();
        for orphan in pending {
            // A still-registered orphan that is wanted again is *adopted*:
            // it is already OS-registered, so recording it in
            // `adopted_registered` (and dropping the orphan entry) makes
            // the commit loop treat it as registered instead of failing
            // its register as already-registered and rolling the whole
            // swap back around a zombie that never left — without putting
            // it in the freshly-registered cache the release/abort/rollback
            // paths iterate (it may be a previous hotkey that must stay
            // registered). A still-registered orphan that is no longer
            // wanted stays tracked for the next swap's unregister retry.
            let is_wanted =
                Some(orphan.shortcut) == wanted.next || Some(orphan.shortcut) == wanted.pause;
            match orphan.kind {
                OrphanKind::StillRegistered => {
                    if is_wanted {
                        adopted_registered.push(orphan.shortcut);
                    } else {
                        kept.push(orphan);
                    }
                }
                OrphanKind::NotRegistered => {
                    if !is_wanted {
                        tracing::debug!(
                            "hotkey {:?} was a not-registered orphan that is no longer wanted; forgetting it",
                            orphan.shortcut
                        );
                        continue;
                    }
                    match manager.register(orphan.shortcut) {
                        Ok(()) => already_registered.push(orphan.shortcut),
                        Err(err) => {
                            // Leaked-entry cleanup, like the commit loop's
                            // register-error arm: the media-key path can
                            // insert the shortcut into the plugin's media
                            // set before its event tap fails, leaving an
                            // entry behind that fails every retry as
                            // already-registered. Unregistering removes
                            // it; the orphan stays tracked not-registered,
                            // so the next retry registers it fresh.
                            let _ = manager.unregister(orphan.shortcut);
                            tracing::warn!(
                                "could not re-register orphaned hotkey {:?} ({err}); it stays tracked for the next swap",
                                orphan.shortcut
                            );
                            kept.push(orphan);
                        }
                    }
                }
            }
        }
        *orphans = kept;
    }
    // (`previous` was snapshotted and the wanted mapping published above,
    // before this orphan retry's OS registrations.)
    // An empty target is a force-unregister (updater shutdown, or the user disabling
    // both hotkeys): it must clear tracking even when a previous shortcut refuses to
    // unregister, instead of aborting back to the very hotkeys being removed. Failures
    // stay tracked as orphans for the next swap's retry.
    let target_empty = wanted.next.is_none() && wanted.pause.is_none();
    let mut released: Vec<Shortcut> = Vec::new();
    for shortcut in [previous.next, previous.pause].into_iter().flatten() {
        // An adopted still-registered previous hotkey that is wanted again
        // stays OS-registered across the swap: releasing it here and then
        // skipping its commit register as adopted would strand `REGISTERED`
        // on a dead shortcut.
        if adopted_registered.contains(&shortcut) {
            continue;
        }
        if unregister(shortcut) {
            released.push(shortcut);
            // A previous-tracked orphan the swap-start retry deliberately
            // skipped (see above) is resolved by this release: it is
            // unregistered now, so its still-registered orphan entry is
            // spent instead of lingering for the next swap.
            ORPHANED
                .lock()
                .retain(|o| !(o.shortcut == shortcut && o.kind == OrphanKind::StillRegistered));
        } else if target_empty {
            tracing::warn!(
                "hotkey {shortcut:?} could not be unregistered on the force-clear path; \
                 it stays tracked as orphaned and routing to it is cleared"
            );
            track_orphan(shortcut);
        } else {
            // The old shortcut is still OS-registered, so abort the swap and keep it
            // tracked as active instead of publishing a mapping that ignores it.
            let mut restored = previous.clone();
            let mut failed_restores: Vec<Shortcut> = Vec::new();
            for s in released {
                if let Err(err) = manager.register(s) {
                    // Leaked-entry cleanup, like the commit loop: a
                    // register that half-landed (media set inserted,
                    // event tap failed) would otherwise fail every
                    // future retry as already-registered. This shortcut
                    // is tracked not-registered below, so unregistering
                    // the leak here is consistent with that state.
                    let _ = manager.unregister(s);
                    tracing::warn!(
                        "could not restore hotkey {s:?} after an aborted swap ({err}); it is no longer registered"
                    );
                    // Tracked (not silently dropped) so the next swap retries it;
                    // it is also removed from the restored mapping below. It is
                    // *not* OS-registered (the register just failed), so it is
                    // tracked as a not-registered orphan: the retry registers it
                    // again when wanted instead of unregister-only.
                    track_orphan_not_registered(s);
                    failed_restores.push(s);
                    if restored.next == Some(s) {
                        restored.next = None;
                    }
                    if restored.pause == Some(s) {
                        restored.pause = None;
                    }
                }
            }
            let restored_next = restored.next;
            let restored_pause = restored.pause;
            *REGISTERED.lock() = restored;
            // A wanted orphan re-registered by the retry above is not part of
            // the restored mapping: unregister it (tracking a zombie if that
            // fails) so the aborted swap does not strand it OS-registered.
            for s in already_registered.iter().chain(adopted_registered.iter()) {
                // An adopted shortcut that is part of the restored previous
                // mapping stays registered as that previous hotkey; only
                // pre-registered orphans outside the restored mapping are
                // released here.
                if Some(*s) == restored_next || Some(*s) == restored_pause {
                    continue;
                }
                if !unregister(*s) {
                    track_orphan(*s);
                }
            }
            let base = if failed_restores.is_empty() {
                format!(
                    "Could not release the previous hotkey '{shortcut:?}'; your previous hotkeys stay in effect"
                )
            } else {
                format!(
                    "Could not release the previous hotkey '{shortcut:?}'; your previous hotkeys could not be fully restored — {} failed to re-register and {} no longer active (tracked as not-registered orphaned; re-registered on the next hotkey change if still wanted)",
                    failed_restores
                        .iter()
                        .map(|s| format!("{s:?}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    if failed_restores.len() == 1 {
                        "is"
                    } else {
                        "are"
                    }
                )
            };
            // Mirror the commit-failure error: still-registered zombies (the
            // pre-registered orphans just above whose unregister failed, and
            // any surviving from the swap-start retry) swallow keypresses
            // while untracked, so say so instead of claiming the previous
            // hotkeys simply stay in effect.
            let zombies: Vec<Shortcut> = ORPHANED
                .lock()
                .iter()
                .filter(|o| o.kind == OrphanKind::StillRegistered)
                .map(|o| o.shortcut)
                .collect();
            return Err(if zombies.is_empty() {
                base
            } else {
                format!(
                    "{base}; additionally {} shortcut(s) could not be unregistered and remain registered with the OS untracked (orphaned, still swallowing their keypress; retried on the next hotkey change): {}",
                    zombies.len(),
                    zombies
                        .iter()
                        .map(|s| format!("{s:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            });
        }
    }
    if target_empty {
        // `REGISTERED` already holds the empty wanted mapping.
        return Ok(());
    }
    let mut done: Vec<Shortcut> = Vec::new();
    for (label, raw, shortcut) in [
        ("Next", next, wanted.next),
        ("Pause / Resume", pause, wanted.pause),
    ] {
        let Some(shortcut) = shortcut else { continue };
        // A wanted not-registered orphan was already registered by the retry
        // above; registering it again would fail as a duplicate. An adopted
        // still-registered orphan likewise skips the register — but only on
        // live evidence it was never released in this swap (the release loop
        // skips adopted previous hotkeys, and `released` is the record of
        // what this swap actually unregistered): a stale adoption alone must
        // never mark a shortcut registered that the OS no longer has.
        if already_registered.contains(&shortcut)
            || (adopted_registered.contains(&shortcut) && !released.contains(&shortcut))
        {
            done.push(shortcut);
            continue;
        }
        match manager.register(shortcut) {
            Ok(()) => done.push(shortcut),
            Err(err) => {
                // Best-effort cleanup of a leaked plugin entry for the failed
                // hotkey itself before rolling back: the media-key path
                // inserts the shortcut into the plugin's media set before
                // creating its event tap, so a tap-create failure leaves the
                // entry behind and every retry then fails as
                // AlreadyRegistered forever. Unregistering here removes that
                // leaked entry; for a genuinely-taken ordinary shortcut the
                // unregister simply finds nothing of ours to remove. Not
                // tracked as an orphan: this shortcut was never successfully
                // registered by us, so there is no zombie to retry — the
                // cleanup either landed or the next attempt re-reports the
                // real error.
                let _ = manager.unregister(shortcut);
                // Unregister everything this swap registered: the commit-loop
                // `done` *and* any not-registered orphan pre-registered into
                // `already_registered` that this failure never reached in the
                // loop (it is not in `done` then). The latter was dropped from
                // `ORPHANED` when pre-registered and is absent from the
                // restored `REGISTERED` below, so leaving it registered would
                // strand an untracked zombie. Unregistering before the
                // rollback re-register also covers the overlap case (a
                // pre-registered shortcut that is a previous hotkey): the
                // rollback registers it again.
                let mut rollback_release: Vec<Shortcut> = Vec::new();
                for s in done
                    .into_iter()
                    .chain(already_registered.iter().copied())
                    .chain(adopted_registered.iter().copied())
                {
                    // An adopted previous hotkey stays registered as the
                    // restored previous (it was never released above):
                    // unregistering it here would kill the very hotkey the
                    // rollback below restores to REGISTERED.
                    if adopted_registered.contains(&s)
                        && (Some(s) == previous.next || Some(s) == previous.pause)
                    {
                        continue;
                    }
                    if !rollback_release.contains(&s) {
                        rollback_release.push(s);
                    }
                }
                let mut still_registered_rollbacks: Vec<Shortcut> = Vec::new();
                for &s in &rollback_release {
                    if !unregister(s) {
                        track_orphan(s);
                        still_registered_rollbacks.push(s);
                    }
                }
                let original = hotkey_register_failure_message(label, raw, &err.to_string());
                // Roll back to the previous hotkeys and only claim they are active again
                // when every one actually re-registered.
                let mut rollback_errors = Vec::new();
                let mut restored_shortcuts: Vec<Shortcut> = Vec::new();
                // This swap's failed previous re-registers, tracked here so
                // the partial-rollback error below counts only these — not
                // every not-registered orphan accumulated in `ORPHANED`
                // across earlier swaps.
                let mut failed_previous: Vec<Shortcut> = Vec::new();
                for s in [previous.next, previous.pause].into_iter().flatten() {
                    // Adopted previous hotkey never released in this swap
                    // (release loop skipped it, rollback release excluded
                    // it): still OS-registered, so it is already restored —
                    // re-registering would only fail as a duplicate.
                    if adopted_registered.contains(&s)
                        && !released.contains(&s)
                        && !rollback_release.contains(&s)
                    {
                        restored_shortcuts.push(s);
                        continue;
                    }
                    match manager.register(s) {
                        Ok(()) => restored_shortcuts.push(s),
                        Err(e) if still_registered_rollbacks.contains(&s) => {
                            // The rollback-release unregister above failed, so
                            // this shortcut is *still registered* — the
                            // re-register only failed as already-registered.
                            // That is a successful restore (it is registered),
                            // not a failed previous: counting it as
                            // not-registered double-counts it (zombie +
                            // not-registered) and misreports it as orphaned
                            // not-registered. Its zombie orphan entry is
                            // dropped now that it is tracked as restored again
                            // (a later partial-rollback unregister re-tracks
                            // it if that unregister fails too).
                            restored_shortcuts.push(s);
                            ORPHANED.lock().retain(|o| {
                                !(o.shortcut == s && o.kind == OrphanKind::StillRegistered)
                            });
                            let _ = e;
                        }
                        Err(e) => {
                            // Leaked-entry cleanup, like the commit loop:
                            // a half-landed register (media set inserted,
                            // event tap failed) must not fail every future
                            // retry as already-registered. (The
                            // still-registered arm above deliberately does
                            // not unregister: that shortcut *is* the
                            // restored previous hotkey.)
                            let _ = manager.unregister(s);
                            // Not re-registered and (below) not tracked as active:
                            // track it as a not-registered orphan so the next swap
                            // re-registers it when wanted, instead of losing it.
                            track_orphan_not_registered(s);
                            failed_previous.push(s);
                            rollback_errors.push(e.to_string());
                        }
                    }
                }
                if rollback_errors.is_empty() {
                    *REGISTERED.lock() = previous;
                    // Even with the previous hotkeys restored, an earlier step of
                    // this swap may have left a shortcut OS-registered but
                    // untracked (a failed unregister of a partially registered
                    // wanted shortcut above). Say so instead of reporting only
                    // the original rejection: it still swallows its keypress.
                    let zombies: Vec<Shortcut> = ORPHANED
                        .lock()
                        .iter()
                        .filter(|o| o.kind == OrphanKind::StillRegistered)
                        .map(|o| o.shortcut)
                        .collect();
                    return Err(if zombies.is_empty() {
                        original
                    } else {
                        format!(
                            "{original}; additionally {} shortcut(s) could not be unregistered and remain registered with the OS untracked (orphaned, still swallowing their keypress; retried on the next hotkey change): {}",
                            zombies.len(),
                            zombies
                                .iter()
                                .map(|s| format!("{s:?}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    });
                }
                // Partial rollback: any previous shortcut that did re-register is still
                // OS-hooked. Unregister those instead of resetting the tracking to empty
                // and stranding live-but-untracked hotkeys.
                for s in restored_shortcuts {
                    if !unregister(s) {
                        track_orphan(s);
                    }
                }
                // `REGISTERED` consistency: the restored shortcuts were just
                // unregistered above (zombies tracked if that failed) and the
                // failed ones tracked as not-registered orphans, so nothing is
                // tracked as active — the empty mapping is accurate.
                *REGISTERED.lock() = Registered::default();
                // Zombies are reported globally (they genuinely remain
                // OS-registered untracked, whenever they were orphaned);
                // the not-registered count is this swap's failed previous
                // re-registers only — the global orphan count would inflate
                // it with leftovers from earlier swaps.
                let (zombies, _) = orphan_kind_counts();
                let not_registered = failed_previous.len();
                return Err(if zombies == 0 && not_registered == 0 {
                    format!(
                        "{original}; additionally the previous hotkeys could not be restored ({}), so no global hotkeys are active now",
                        rollback_errors.join("; ")
                    )
                } else {
                    // Still-registered orphans swallow their keypress, so "none
                    // active" would be false for them: none are *tracked* as
                    // active. Not-registered orphans are not OS-registered at
                    // all and are re-registered on the next change if wanted.
                    let mut detail = String::new();
                    if zombies > 0 {
                        detail.push_str(&format!(
                            "; {zombies} shortcut(s) remain registered with the OS untracked (orphaned, still swallowing their keypress) and will be retried (unregistered) on the next hotkey change"
                        ));
                    }
                    if not_registered > 0 {
                        detail.push_str(&format!(
                            "; {not_registered} previous shortcut(s) could not be re-registered and are not registered (tracked as not-registered orphaned; re-registered on the next hotkey change if still wanted)"
                        ));
                    }
                    format!(
                        "{original}; additionally the previous hotkeys could not be restored ({}), so no global hotkeys are tracked as active now{detail}",
                        rollback_errors.join("; ")
                    )
                });
            }
        }
    }
    // Successful commit: an orphan that is now wanted/registered is no longer an
    // orphan — drop it so the next swap does not try to unregister a live hotkey.
    {
        let mut orphans = ORPHANED.lock();
        orphans.retain(|o| Some(o.shortcut) != wanted.next && Some(o.shortcut) != wanted.pause);
    }
    Ok(())
}

/// Startup registration: when one shortcut is taken by another application, the other one
/// still works.
pub fn register_startup_hotkeys(app: &AppHandle, next: &str, pause: &str) {
    let Err(err) = apply_hotkeys(app, next, pause) else {
        return;
    };
    tracing::warn!("global hotkeys not registered: {err}");
    if !next.trim().is_empty() && apply_hotkeys(app, next, "").is_ok() {
        tracing::warn!("only the Next wallpaper hotkey is registered");
    } else if !pause.trim().is_empty() && apply_hotkeys(app, "", pause).is_ok() {
        tracing::warn!("only the Pause / Resume hotkey is registered");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_db;

    #[test]
    fn default_accelerators_parse() {
        for raw in [
            truongpaper_core::DEFAULT_NEXT_HOTKEY,
            truongpaper_core::DEFAULT_PAUSE_HOTKEY,
        ] {
            assert!(parse_accelerator(raw).unwrap().is_some(), "{raw}");
        }
        assert_eq!(parse_accelerator("  ").unwrap(), None);
        assert_eq!(parse_accelerator("").unwrap(), None);
        let err = parse_accelerator("Banana+Nope").unwrap_err();
        assert!(err.contains("Banana+Nope"), "{err}");
    }

    #[test]
    fn bare_and_shift_only_shortcuts_are_rejected() {
        // Ordinary typing must never be swallowed system-wide.
        for raw in ["P", "Escape", "Shift+P", "a"] {
            assert!(parse_accelerator(raw).is_err(), "{raw} must be rejected");
        }
        // Bare F-keys / media keys have no typing role and stay usable.
        assert!(parse_accelerator("F9").unwrap().is_some());
        assert!(parse_accelerator("MediaPlayPause").unwrap().is_some());
        assert!(parse_accelerator(&("Ctrl+".to_string() + &"A".repeat(70))).is_err());
    }

    #[test]
    fn register_failure_message_matches_the_error_class() {
        // The real `global-hotkey` 0.8 macOS strings (error.rs /
        // platform_impl/macos): an ordinary key whose RegisterEventHotKey
        // call fails wraps as `FailedToRegister("RegisterEventHotKey failed
        // for …")`, displayed with the "Unable to register hotkey: " prefix.
        // No "already"/"registered" wording — it must still classify as the
        // already-registered/conflict remedy, not the generic fallback.
        let taken = hotkey_register_failure_message(
            "Next",
            "Ctrl+Alt+N",
            "Unable to register hotkey: RegisterEventHotKey failed for KeyN",
        );
        assert!(taken.contains("already taken"), "{taken}");
        assert!(taken.contains("Ctrl+Alt+N"), "{taken}");
        // The crate's own already-registered variant, for media keys.
        let taken_media = hotkey_register_failure_message(
            "Next",
            "MediaPlayPause",
            "HotKey already registered: HotKey { code: MediaPlayPause, modifiers: \"\" }",
        );
        assert!(taken_media.contains("already taken"), "{taken_media}");
        // Unknown key: the macOS unknown-scancode wrap. Must not claim taken.
        let unknown = hotkey_register_failure_message(
            "Pause / Resume",
            "AudioVolumeUp",
            "Unable to register hotkey: Unknown scancode for AudioVolumeUp",
        );
        assert!(unknown.contains("not recognized"), "{unknown}");
        assert!(!unknown.contains("already taken"), "{unknown}");
        let unsupported =
            hotkey_register_failure_message("Next", "MediaPlayPause", "Unsupported scancode 0");
        assert!(unsupported.contains("not supported"), "{unsupported}");
        // Permission / tap refusal: its own remedy class. The real macOS
        // media-key string is the bare `FailedToWatchMediaKeyEvent`
        // display — no permission/tap wording at all — and it is the
        // Accessibility (event-tap) refusal, so it takes this branch.
        let denied = hotkey_register_failure_message(
            "Next",
            "MediaPlayPause",
            "Failed to watch media key event",
        );
        assert!(denied.contains("permission"), "{denied}");
        assert!(denied.contains("Accessibility"), "{denied}");
        assert!(!denied.contains("already taken"), "{denied}");
        // Anything else: a plain could-not-register, no invented cause.
        let other = hotkey_register_failure_message("Next", "F9", "os error 5");
        assert!(other.contains("could not be registered"), "{other}");
        assert!(!other.contains("already taken"), "{other}");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn ctrl_alt_without_shift_is_rejected_on_windows() {
        assert!(parse_accelerator("CmdOrCtrl+Alt+P").is_err());
        assert!(parse_accelerator("CmdOrCtrl+Alt+Shift+P")
            .unwrap()
            .is_some());
    }

    #[test]
    fn next_targets_the_selected_display_with_primary_fallback() {
        let monitors = [("A", true), ("B", false), ("C", false)];
        let pick = |sel: Option<&str>, list: &[(&'static str, bool)]| {
            pick_target_monitor(sel, list, |m| m.0, |m| m.1).map(|m| m.0)
        };
        assert_eq!(pick(Some("B"), &monitors), Some("B"));
        assert_eq!(pick(None, &monitors), Some("A"));
        // A selection that is no longer connected falls back to the primary display.
        assert_eq!(pick(Some("gone"), &monitors), Some("A"));
        // No primary flagged: first display.
        assert_eq!(pick(None, &[("X", false), ("Y", false)]), Some("X"));
        assert_eq!(pick(Some("B"), &[]), None);
    }

    #[test]
    fn strict_seq_rejects_two_to_the_sixty_third_as_a_float() {
        // `i64::MAX as f64` rounds up to exactly 2^63, so a float token of
        // 2^63 must be rejected by the strict `< 2^63` bound — admitting it
        // would record a saturating cast that blocks every Date.now() token.
        let value = |raw: &str| serde_json::from_str::<serde_json::Value>(raw).unwrap();
        // The exact integer 2^63 - 1 fits the u64 path and is accepted; it
        // does not round-trip through f64.
        assert_eq!(
            strict_selected_seq(&value("9223372036854775807")),
            Some(i64::MAX as u64)
        );
        // The largest float below 2^63 is integral and accepted, 2^63 itself
        // is not.
        assert_eq!(
            strict_selected_seq(&value("9223372036854774784.0")),
            Some(9223372036854774784)
        );
        assert_eq!(strict_selected_seq(&value("9223372036854775808.0")), None);
        assert_eq!(strict_selected_seq(&value("9.223372036854776e18")), None);
    }

    #[test]
    fn selected_monitor_event_payload_is_stored() {
        assert_eq!(
            parse_selected_payload(r#"{"monitorId":"DISPLAY-2"}"#).as_deref(),
            Some("DISPLAY-2")
        );
        assert_eq!(parse_selected_payload(r#"{"monitorId":null}"#), None);
        assert_eq!(parse_selected_payload("garbage"), None);
        set_selected_monitor(Some("DISPLAY-2".into()));
        assert_eq!(selected_monitor().as_deref(), Some("DISPLAY-2"));
        set_selected_monitor(Some("  ".into()));
        assert_eq!(selected_monitor(), None);

        // Frontend seq tokens: below-last-applied events are ignored,
        // fresher ones apply, and a token is recorded even when the monitor
        // is unchanged. Equal tokens apply only for a *different* monitor
        // (same-ms tokens minted by two windows); equal + same monitor
        // drops. Token-less events apply unconditionally (the frontend
        // listener treats them the same way). This test is the only writer
        // of the shared selection state, so reset it first.
        {
            let mut state = SELECTED_MONITOR.lock();
            state.monitor_id = None;
            state.seq = 0;
        }
        apply_selected_payload(r#"{"monitorId":"M2","seq":10}"#);
        assert_eq!(selected_monitor().as_deref(), Some("M2"));
        apply_selected_payload(r#"{"monitorId":"M-STALE","seq":9}"#);
        assert_eq!(
            selected_monitor().as_deref(),
            Some("M2"),
            "stale seq must not revert the selection"
        );
        apply_selected_payload(r#"{"monitorId":"M-STALE","seq":10}"#);
        assert_eq!(
            selected_monitor().as_deref(),
            Some("M-STALE"),
            "equal seq for a different monitor applies (same-ms cross-window)"
        );
        apply_selected_payload(r#"{"monitorId":"M-STALE","seq":10}"#);
        assert_eq!(
            selected_monitor().as_deref(),
            Some("M-STALE"),
            "equal seq for the same monitor is a duplicate and drops"
        );
        apply_selected_payload(r#"{"monitorId":"M3","seq":11}"#);
        assert_eq!(selected_monitor().as_deref(), Some("M3"));
        apply_selected_payload(r#"{"monitorId":"M4"}"#);
        assert_eq!(
            selected_monitor().as_deref(),
            Some("M4"),
            "token-less events apply unconditionally"
        );
        apply_selected_payload(r#"{"monitorId":"M2","seq":10}"#);
        assert_eq!(
            selected_monitor().as_deref(),
            Some("M4"),
            "a token-less apply leaves the seq guard (11) untouched"
        );
        apply_selected_payload(r#"{"monitorId":"M4","seq":11}"#);
        assert_eq!(
            selected_monitor().as_deref(),
            Some("M4"),
            "equal seq + same monitor drops"
        );
        apply_selected_payload(r#"{"monitorId":"M4","seq":12}"#);
        apply_selected_payload(r#"{"monitorId":"M-STALE","seq":12}"#);
        assert_eq!(
            selected_monitor().as_deref(),
            Some("M-STALE"),
            "the same-monitor fresh seq was recorded, then equal+different applied"
        );
        // Backend persistence + startup seeding: an applied selection is
        // persisted under `selected_monitor_id`, and `restore_persisted`
        // seeds it back before Studio is shown.
        apply_selected_payload(r#"{"monitorId":"M-SEED","seq":20}"#);
        assert_eq!(selected_monitor().as_deref(), Some("M-SEED"));
        let conn = test_db();
        persist_selected_monitor(&conn).unwrap();
        assert_eq!(
            get_setting::<String>(&conn, SETTING_SELECTED_MONITOR_ID).unwrap(),
            Some("M-SEED".to_string())
        );
        set_selected_monitor(None);
        assert_eq!(selected_monitor(), None);
        restore_persisted(&conn, &WallpaperHost::new());
        assert_eq!(
            selected_monitor().as_deref(),
            Some("M-SEED"),
            "startup seeding restores the persisted backend selection"
        );
        // Invalid payloads are ignored entirely: no clear, and their seq
        // tokens are not recorded (a later legitimate lower-but-fresher
        // token still applies). State here: M-SEED @ seq 20.
        for garbage in [
            "garbage",
            r#"{"seq":99}"#,
            r#"{"monitorId":"","seq":100}"#,
            r#"{"monitorId":"  ","seq":101}"#,
            r#"{"monitorId":123,"seq":102}"#,
            r#"{"monitorId":null,"seq":103}"#,
            // Whitespace-padded ids name no monitor: ignored entirely.
            r#"{"monitorId":" M-PADDED ","seq":104}"#,
            r#"{"monitorId":" M-PADDED","seq":105}"#,
            // Present-but-invalid seq tokens are rejected like the
            // frontend, never degraded to token-less: negative,
            // fractional, non-number, null, and above the sane bound.
            r#"{"monitorId":"M-X","seq":-1}"#,
            r#"{"monitorId":"M-X","seq":1.5}"#,
            r#"{"monitorId":"M-X","seq":"106"}"#,
            r#"{"monitorId":"M-X","seq":null}"#,
            r#"{"monitorId":"M-X","seq":18446744073709551615}"#,
        ] {
            assert!(!apply_selected_payload(garbage), "{garbage} must not apply");
            assert_eq!(
                selected_monitor().as_deref(),
                Some("M-SEED"),
                "{garbage} must not clear the selection"
            );
        }
        assert!(
            apply_selected_payload(r#"{"monitorId":"M-AFTER-GARBAGE","seq":21}"#),
            "a legitimate seq after garbage tokens still applies (none were recorded)"
        );
        assert_eq!(selected_monitor().as_deref(), Some("M-AFTER-GARBAGE"));
        {
            let mut state = SELECTED_MONITOR.lock();
            state.monitor_id = None;
            state.seq = 0;
        }
    }

    #[test]
    fn legacy_renames_dedupe_cloned_gdi_to_smallest_stable_id() {
        use truongpaper_platform::display_identity::DisplayIdentity;
        let identity = |gdi: &str, stable_id: &str| DisplayIdentity {
            gdi_name: gdi.to_string(),
            stable_id: stable_id.to_string(),
            friendly_name: None,
        };
        // Cloned displays: one GDI name, several stable ids. The rename
        // must name the live-resolution winner (smallest stable id),
        // emitted once, regardless of enumeration order.
        let identities = vec![
            identity(r"\\.\DISPLAY1", "DISPLAY#ZZZ"),
            identity(r"\\.\DISPLAY1", "DISPLAY#AAA"),
            identity(r"\\.\DISPLAY1", "DISPLAY#MMM"),
            identity(r"\\.\DISPLAY2", r"\\.\DISPLAY2"),
            identity(r"\\.\DISPLAY3", "DISPLAY#ONE"),
        ];
        assert_eq!(
            renames_from_identities(&identities),
            vec![
                (r"\\.\DISPLAY1".to_string(), "DISPLAY#AAA".to_string()),
                (r"\\.\DISPLAY3".to_string(), "DISPLAY#ONE".to_string()),
            ]
        );
        let mut reversed = identities;
        reversed.reverse();
        let renames = renames_from_identities(&reversed);
        assert_eq!(
            renames
                .iter()
                .filter(|(gdi, _)| gdi == r"\\.\DISPLAY1")
                .count(),
            1,
            "one rename per GDI name: {renames:?}"
        );
        assert!(
            renames.contains(&(r"\\.\DISPLAY1".to_string(), "DISPLAY#AAA".to_string())),
            "winner is the smallest stable id in any order: {renames:?}"
        );
    }

    #[test]
    fn legacy_monitor_ids_move_to_stable_ids() {
        let conn = test_db();
        let old = r"\\.\DISPLAY5".to_string();
        let new = "DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352".to_string();
        let kept = "DISPLAY#GSM5B7F#4&2b0d4c&0&UID256".to_string();
        for (id, src) in [
            (&old, "a"),
            (&r"\\.\DISPLAY6".to_string(), "b"),
            (&kept, "c"),
        ] {
            conn.execute(
                "INSERT INTO monitor_assignments (monitor_id, source_json, updated_at)
                 VALUES (?1, ?2, 0)",
                rusqlite::params![id, src],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO playlist_positions (monitor_id, playlist_id, item_index, updated_at)
             VALUES (?1, 'p', 3, 0)",
            rusqlite::params![old],
        )
        .unwrap();
        persist_pause(&conn, Some(&old), true).unwrap();
        persist_monitor_volume(&conn, &old, 0.25).unwrap();
        set_setting(&conn, SETTING_SELECTED_MONITOR_ID, &Some(old.clone())).unwrap();

        let renames = vec![
            (old.clone(), new.clone()),
            // Data already under the stable id wins over the legacy row.
            (r"\\.\DISPLAY6".to_string(), kept.clone()),
        ];
        assert!(migrate_monitor_ids(&conn, &renames, true).unwrap() > 0);

        let source = |id: &str| -> Option<String> {
            conn.query_row(
                "SELECT source_json FROM monitor_assignments WHERE monitor_id = ?1",
                [id],
                |r| r.get(0),
            )
            .ok()
        };
        assert_eq!(source(&new).as_deref(), Some("a"));
        assert_eq!(source(&old), None);
        assert_eq!(source(&kept).as_deref(), Some("c"));
        let index: i64 = conn
            .query_row(
                "SELECT item_index FROM playlist_positions WHERE monitor_id = ?1",
                [&new],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index, 3);
        assert_eq!(load_pause(&conn).monitors.get(&new), Some(&true));
        assert!(!load_pause(&conn).monitors.contains_key(&old));
        assert_eq!(load_monitor_volumes(&conn).get(&new), Some(&0.25));
        assert_eq!(
            get_setting::<String>(&conn, SETTING_SELECTED_MONITOR_ID).unwrap(),
            Some(new.clone()),
            "the persisted Studio selection moves to the stable id"
        );
        // Running again changes nothing.
        assert_eq!(migrate_monitor_ids(&conn, &renames[..1], true).unwrap(), 0);
    }

    #[test]
    fn migration_pending_reflects_only_rows_still_to_move() {
        let conn = test_db();
        let old = r"\\.\DISPLAY5".to_string();
        let new = "DISPLAY#STABLE".to_string();
        let renames = vec![(old.clone(), new.clone())];
        assert!(!monitor_id_migration_pending(&conn, &renames, true));
        conn.execute(
            "INSERT INTO monitor_assignments (monitor_id, source_json, updated_at)
             VALUES (?1, 'a', 0)",
            rusqlite::params![old],
        )
        .unwrap();
        assert!(monitor_id_migration_pending(&conn, &renames, true));
        migrate_monitor_ids(&conn, &renames, true).unwrap();
        // After the move the retry guard reports nothing pending, so a leftover
        // unsaved migrated-flag cannot re-run the move.
        assert!(!monitor_id_migration_pending(&conn, &renames, true));
        // A pause entry under the old id alone is still pending work.
        persist_pause(&conn, Some(&old), true).unwrap();
        assert!(monitor_id_migration_pending(&conn, &renames, true));

        // The persisted selection naming the old id alone is pending too,
        // and moving it clears the pending state.
        let conn = test_db();
        set_setting(&conn, SETTING_SELECTED_MONITOR_ID, &Some(old.clone())).unwrap();
        assert!(monitor_id_migration_pending(&conn, &renames, true));
        migrate_monitor_ids(&conn, &renames, true).unwrap();
        assert!(!monitor_id_migration_pending(&conn, &renames, true));
        assert_eq!(
            get_setting::<String>(&conn, SETTING_SELECTED_MONITOR_ID).unwrap(),
            Some(new.clone())
        );
    }

    #[test]
    fn migration_tolerates_a_stored_null_selection() {
        // `persist_selected_monitor` stores the selection as an
        // `Option<String>` JSON value, so a cleared selection persists as
        // `null`: that is a legitimate "no selection" value, not a corrupt
        // setting — the strict migration reads must tolerate it (other
        // legacy data still moves behind it).
        let conn = test_db();
        let old = r"\\.\DISPLAY5".to_string();
        let new = "DISPLAY#STABLE".to_string();
        let renames = vec![(old.clone(), new.clone())];
        set_setting(&conn, SETTING_SELECTED_MONITOR_ID, &None::<String>).unwrap();
        assert!(!monitor_id_migration_pending(&conn, &renames, true));
        assert_eq!(migrate_monitor_ids(&conn, &renames, true).unwrap(), 0);
        // Legacy rows still move with a `null` selection stored, and the
        // selection is left alone (still no selection).
        conn.execute(
            "INSERT INTO monitor_assignments (monitor_id, source_json, updated_at)
             VALUES (?1, 'a', 0)",
            rusqlite::params![old],
        )
        .unwrap();
        assert!(monitor_id_migration_pending(&conn, &renames, true));
        assert!(migrate_monitor_ids(&conn, &renames, true).unwrap() > 0);
        assert!(!monitor_id_migration_pending(&conn, &renames, true));
        assert_eq!(
            get_setting::<Option<String>>(&conn, SETTING_SELECTED_MONITOR_ID).unwrap(),
            Some(None)
        );
    }

    #[test]
    fn playlist_next_target_recheck_requires_same_playlist_connected() {
        let playlist = WallpaperSource::Playlist {
            playlist_id: "p1".to_string(),
        };
        assert!(playlist_next_target_still_current(true, &playlist, "p1"));
        // Same playlist but the display disconnected during the awaits.
        assert!(!playlist_next_target_still_current(false, &playlist, "p1"));
        // Connected, but the source moved to another playlist meanwhile.
        let other = WallpaperSource::Playlist {
            playlist_id: "p2".to_string(),
        };
        assert!(!playlist_next_target_still_current(true, &other, "p1"));
        // Connected, but the source is no longer a playlist at all.
        assert!(!playlist_next_target_still_current(
            true,
            &WallpaperSource::PhotoApi,
            "p1"
        ));
        assert!(!playlist_next_target_still_current(
            true,
            &WallpaperSource::None,
            "p1"
        ));
        assert!(!playlist_next_target_still_current(
            true,
            &WallpaperSource::Workshop {
                wallpaper_id: "w".to_string(),
            },
            "p1"
        ));
    }

    #[test]
    fn pending_reset_and_effective_index_derives_from_the_snapshot() {
        // Direct derivation pin (slice 97): `pending_reset_and_effective_index`
        // is the single pure mapping both `can_advance` simulations in
        // `next_on_monitor` start from, so each snapshot shape's reset kind
        // and effective index are asserted here without the scheduler.
        fn live(
            playlist_index: usize,
            source_changed: bool,
            restart_playlist_pending: bool,
            restore_pending: bool,
        ) -> crate::scheduler::LiveScheduleState {
            crate::scheduler::LiveScheduleState {
                playlist_index,
                source_changed,
                restart_playlist_pending,
                restore_pending,
            }
        }
        fn snap(
            live: Option<crate::scheduler::LiveScheduleState>,
            entryless_playlist_restart_pending: bool,
            queued_playlist_restart_pending: bool,
            drained_playlist_restart_pending: bool,
            manual_revert_index: Option<usize>,
        ) -> crate::scheduler::LiveResetSnapshot {
            crate::scheduler::LiveResetSnapshot {
                live,
                entryless_playlist_restart_pending,
                queued_playlist_restart_pending,
                drained_playlist_restart_pending,
                manual_revert_index,
            }
        }
        let clean = |index: usize| live(index, false, false, false);

        // No live entry, no restart flags, no revert: nothing pending and
        // no effective index (the simulation seeds from the persisted slot).
        assert_eq!(
            pending_reset_and_effective_index(&snap(None, false, false, false, None)),
            (PendingReset::None, None)
        );
        // Live entry, no flags, no revert: simulate from the live index.
        assert_eq!(
            pending_reset_and_effective_index(&snap(Some(clean(3)), false, false, false, None)),
            (PendingReset::None, Some(3))
        );
        // A queued non-restart manual note reverts the simulation start to
        // the rollback base, not the live mirror's advanced index — with
        // or without a live entry.
        assert_eq!(
            pending_reset_and_effective_index(&snap(Some(clean(3)), false, false, false, Some(1))),
            (PendingReset::None, Some(1)),
            "revert index wins over the live index when no reset is pending"
        );
        assert_eq!(
            pending_reset_and_effective_index(&snap(None, false, false, false, Some(2))),
            (PendingReset::None, Some(2))
        );
        // Source change and playlist restart both reseed to the first item;
        // a first-item reset overwrites the manual revert, so the effective
        // index stays the live one even when a revert index is present.
        for pending in [
            live(4, true, false, false),
            live(4, false, true, false),
            live(4, true, true, false),
        ] {
            assert_eq!(
                pending_reset_and_effective_index(&snap(
                    Some(pending),
                    false,
                    false,
                    false,
                    Some(1)
                )),
                (PendingReset::FirstItem, Some(4)),
                "first-item reset keeps the live index and ignores the revert"
            );
        }
        // Source change outranks a restore pending on the same entry.
        assert_eq!(
            pending_reset_and_effective_index(&snap(
                Some(live(4, true, false, true)),
                false,
                false,
                false,
                None
            )),
            (PendingReset::FirstItem, Some(4))
        );
        // Restore resumes the current item: the live index unless a manual
        // revert note overrides the start (a non-FirstItem reset).
        assert_eq!(
            pending_reset_and_effective_index(&snap(
                Some(live(5, false, false, true)),
                false,
                false,
                false,
                None
            )),
            (PendingReset::RestoreCurrent, Some(5))
        );
        assert_eq!(
            pending_reset_and_effective_index(&snap(
                Some(live(5, false, false, true)),
                false,
                false,
                false,
                Some(2)
            )),
            (PendingReset::RestoreCurrent, Some(2))
        );
        // A live restore outranks the entry-less restart flag (the live
        // match arms run before the flag arms).
        assert_eq!(
            pending_reset_and_effective_index(&snap(
                Some(live(5, false, false, true)),
                true,
                false,
                false,
                None
            )),
            (PendingReset::RestoreCurrent, Some(5))
        );
        // Each restart flag on its own (entry-less, queued, drained) is a
        // first-item reset; with no live entry the effective index is None
        // (and a revert index does not leak through a first-item reset).
        for flags in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            assert_eq!(
                pending_reset_and_effective_index(&snap(None, flags.0, flags.1, flags.2, Some(1))),
                (PendingReset::FirstItem, None),
                "entry-less/queued/drained restart flags={flags:?} reset to first item"
            );
            // With a live entry carrying no flags of its own, the flag arms
            // still fire and the live index is the effective start.
            assert_eq!(
                pending_reset_and_effective_index(&snap(
                    Some(clean(6)),
                    flags.0,
                    flags.1,
                    flags.2,
                    None
                )),
                (PendingReset::FirstItem, Some(6)),
                "restart flags={flags:?} over a clean live entry reset to first item"
            );
        }
    }

    #[test]
    fn migration_pending_is_fail_closed_on_read_errors() {
        let renames = vec![(r"\\.\DISPLAY5".to_string(), "DISPLAY#STABLE".to_string())];
        // Settings unreadable: pending reports true (never a definitive
        // nothing-to-move the caller could enshrine as migrated), and the
        // move itself errors instead of reporting a successful no-op.
        let conn = test_db();
        conn.execute("DROP TABLE settings", []).unwrap();
        assert!(monitor_id_migration_pending(&conn, &renames, true));
        assert!(migrate_monitor_ids(&conn, &renames, true).is_err());
        // Row tables unreadable (settings fine): also fail-closed.
        let conn = test_db();
        conn.execute("DROP TABLE monitor_assignments", []).unwrap();
        assert!(monitor_id_migration_pending(&conn, &renames, true));
    }

    #[test]
    fn migration_is_fail_closed_on_undecodable_settings() {
        let renames = vec![(r"\\.\DISPLAY5".to_string(), "DISPLAY#STABLE".to_string())];
        // A present-but-corrupt setting is not an absent one: every loader
        // the migration reads (pause :53, volumes :81, selection :121/:183)
        // must error so pending stays true and the move retries next
        // launch, instead of the core `get_setting` decode collapsing the
        // corruption to `None`/empty and reporting a successful no-op.
        for key in [
            SETTING_USER_PAUSE,
            SETTING_MONITOR_VOLUMES,
            SETTING_SELECTED_MONITOR_ID,
        ] {
            let conn = test_db();
            conn.execute(
                "INSERT INTO settings (key, value_json) VALUES (?1, '{corrupt')",
                rusqlite::params![key],
            )
            .unwrap();
            assert!(
                monitor_id_migration_pending(&conn, &renames, true),
                "{key} corrupt must read as pending (fail-closed)"
            );
            assert!(
                migrate_monitor_ids(&conn, &renames, true).is_err(),
                "{key} corrupt must make the move error, not silently no-op"
            );
        }
        // Wrong-type JSON (decodable JSON, undecodable as the setting) is
        // also an error, while a genuinely absent setting is not: fresh DB
        // above already proves absent reads as not-pending in
        // `migration_pending_reflects_only_rows_still_to_move`.
        let conn = test_db();
        conn.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, '123')",
            rusqlite::params![SETTING_USER_PAUSE],
        )
        .unwrap();
        assert!(monitor_id_migration_pending(&conn, &renames, true));
        assert!(migrate_monitor_ids(&conn, &renames, true).is_err());
    }

    #[test]
    fn migration_is_gated_on_complete_enumeration() {
        let renames = vec![(r"\\.\DISPLAY5".to_string(), "DISPLAY#STABLE".to_string())];
        let old = r"\\.\DISPLAY5";
        // Incomplete enumeration: pending reports true and the move errors
        // without touching any row, so the caller cannot persist the
        // migrated flag and the migration retries next launch. This holds
        // even on an empty DB, where a complete enumeration would read as
        // a definitive nothing-to-move.
        let empty = test_db();
        assert!(monitor_id_migration_pending(&empty, &renames, false));
        assert!(migrate_monitor_ids(&empty, &renames, false).is_err());

        let conn = test_db();
        conn.execute(
            "INSERT INTO monitor_assignments (monitor_id, source_json, updated_at)
             VALUES (?1, 'a', 0)",
            rusqlite::params![old],
        )
        .unwrap();
        let err = migrate_monitor_ids(&conn, &renames, false).unwrap_err();
        assert!(
            err.to_string().contains("incomplete"),
            "incomplete enumeration must be the reported reason: {err}"
        );
        // Nothing moved: the legacy row is still under the old id.
        let source: Option<String> = conn
            .query_row(
                "SELECT source_json FROM monitor_assignments WHERE monitor_id = ?1",
                [old],
                |r| r.get(0),
            )
            .ok();
        assert_eq!(source.as_deref(), Some("a"));
        assert!(monitor_id_migration_pending(&conn, &renames, false));
        // A complete enumeration migrates the same data normally.
        assert!(!monitor_id_migration_pending(&empty, &renames, true));
        assert!(migrate_monitor_ids(&conn, &renames, true).unwrap() > 0);
        assert!(!monitor_id_migration_pending(&conn, &renames, true));
    }

    #[test]
    fn toggle_decision_merges_persisted_exceptions_with_host_state() {
        let host = WallpaperHost::new();
        // Persisted: global unpaused, A is a paused exception.
        let mut persisted = PauseState::default();
        persisted.monitors.insert("A".to_string(), true);
        // Unseeded generation-0 host entry for A (unpaused default) must
        // not override the persisted exception.
        host.set_user_paused(Some("A"), false);
        assert_eq!(host.monitor("A").unwrap().generation, 0);
        assert!(
            effective_user_paused(&host, &persisted, "A"),
            "generation-0 entry reads the persisted exception"
        );
        assert!(!all_displays_paused(
            &host,
            &persisted,
            &["A".to_string(), "B".to_string()]
        ));
        // B has no exception and the global is unpaused: not all paused.
        persisted.monitors.insert("B".to_string(), true);
        assert!(all_displays_paused(
            &host,
            &persisted,
            &["A".to_string(), "B".to_string()]
        ));
        // Once A's runtime is installed, its in-memory state wins over the
        // persisted exception.
        host.set_photo("A", std::path::PathBuf::from("/tmp/x.jpg"), None);
        host.set_user_paused(Some("A"), false);
        assert!(!effective_user_paused(&host, &persisted, "A"));
        assert!(!all_displays_paused(
            &host,
            &persisted,
            &["A".to_string(), "B".to_string()]
        ));
    }

    #[test]
    fn pause_persistence_tracks_global_and_exceptions() {
        let conn = test_db();
        assert_eq!(load_pause(&conn), PauseState::default());
        persist_pause(&conn, Some("A"), true).unwrap();
        assert_eq!(load_pause(&conn).monitors.get("A"), Some(&true));
        persist_pause(&conn, None, true).unwrap();
        // "Pause all" overrides every display.
        assert_eq!(
            load_pause(&conn),
            PauseState {
                global: true,
                monitors: BTreeMap::new()
            }
        );
        // Resuming one display while paused globally is an exception.
        persist_pause(&conn, Some("B"), false).unwrap();
        assert_eq!(load_pause(&conn).monitors.get("B"), Some(&false));
        // Matching the global value drops the exception.
        persist_pause(&conn, Some("B"), true).unwrap();
        assert!(load_pause(&conn).monitors.is_empty());
    }

    #[test]
    fn volumes_are_validated_and_persisted() {
        assert_eq!(validate_volume(0.0), Ok(0.0));
        assert_eq!(validate_volume(1.0), Ok(1.0));
        assert!(validate_volume(1.01).is_err());
        assert!(validate_volume(-0.1).is_err());
        assert!(validate_volume(f32::NAN).is_err());
        let conn = test_db();
        persist_monitor_volume(&conn, "A", 0.25).unwrap();
        persist_monitor_volume(&conn, "B", 1.0).unwrap();
        let volumes = load_monitor_volumes(&conn);
        assert_eq!(volumes.get("A"), Some(&0.25));
        assert!(!volumes.contains_key("B"), "full volume is the default");
    }

    #[test]
    fn restore_applies_pause_and_volume_before_any_runtime_exists() {
        let conn = test_db();
        persist_pause(&conn, Some("A"), true).unwrap();
        persist_monitor_volume(&conn, "A", 0.5).unwrap();
        persist_pause(&conn, None, true).unwrap();
        persist_pause(&conn, Some("B"), false).unwrap();
        persist_monitor_volume(&conn, "B", 0.0).unwrap();
        let host = WallpaperHost::new();
        restore_persisted(&conn, &host);
        // Displays that connect later still follow "pause all".
        assert!(host.user_paused("unseen"));
        assert!(!host.monitor_should_render("unseen"));
        assert!(!host.user_paused("B"));
        assert_eq!(host.monitor_volume("B"), 0.0);
        assert_eq!(host.monitor_volume("A"), 0.5);
        assert_eq!(host.monitor_volume("unseen"), 1.0);
    }

    #[tokio::test]
    async fn forced_next_simulation_mirrors_the_scheduler_seeding() {
        use crate::models::{Playlist, PlaylistItem, PlaylistMode};
        let conn = test_db();
        let dir =
            std::env::temp_dir().join(format!("truongpaper-controls-{}", crate::db::new_id("t")));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("project.json"),
            r#"{"title":"T","type":"scene","file":"scene.json"}"#,
        )
        .unwrap();
        // One playable (installed/readable scene) and one missing Workshop item.
        for id in ["workshop:ok", "workshop:ok2"] {
            conn.execute(
                "INSERT INTO wallpaper_configs (wallpaper_id, title, wallpaper_type, install_dir, updated_at)
                 VALUES (?1, 'OK', 'scene', ?2, 1)",
                rusqlite::params![id, dir.to_string_lossy().into_owned()],
            )
            .unwrap();
        }
        let state = AppState::new(conn, std::env::temp_dir(), reqwest::Client::new());
        let workshop = |id: &str| PlaylistItem::Workshop {
            wallpaper_id: id.into(),
        };
        let mk = |items: Vec<PlaylistItem>| Playlist {
            playlist_id: "p".into(),
            name: "P".into(),
            mode: PlaylistMode::Mixed,
            interval_seconds: 0,
            items,
            transition: None,
        };
        let results = {
            let pair = mk(vec![workshop("workshop:ok"), workshop("workshop:missing")]);
            let two_ok = mk(vec![workshop("workshop:ok"), workshop("workshop:ok2")]);
            // Array, not tuple: 15 results exceed the 12-element tuple
            // `PartialEq`/`Debug` impls.
            [
                // Persisted index points at the unplayable item: the scheduler's
                // seeding rejects it (not allowed+playable) and fresh-seeds the
                // first playable item — unchanged single Workshop, dead Next.
                forced_next_can_advance(&state, &pair, Some(1), None, PendingReset::None).await,
                // Persisted index is the only playable Workshop item: dead.
                forced_next_can_advance(&state, &pair, Some(0), None, PendingReset::None).await,
                // No persisted position seeds the first playable item: dead.
                forced_next_can_advance(&state, &pair, None, None, PendingReset::None).await,
                // Out-of-range persisted index also fresh-seeds: dead here.
                forced_next_can_advance(&state, &pair, Some(99), None, PendingReset::None).await,
                // Photo draws always advance (redraw), even wrapping to self;
                // the invalid persisted index fresh-seeds the PhotoApiDraw.
                forced_next_can_advance(
                    &state,
                    &mk(vec![
                        PlaylistItem::PhotoApiDraw,
                        workshop("workshop:missing"),
                    ]),
                    Some(1),
                    None,
                    PendingReset::None,
                )
                .await,
                forced_next_can_advance(&state, &mk(vec![]), Some(0), None, PendingReset::None)
                    .await,
                // Valid persisted indexes with a second playable item advance.
                forced_next_can_advance(&state, &two_ok, Some(0), None, PendingReset::None).await,
                forced_next_can_advance(&state, &two_ok, Some(1), None, PendingReset::None).await,
                // Live entry exists: its raw index (not the invalid persisted
                // one) drives `rotation_action` — search wraps from raw % len
                // and the unchanged rule compares against raw, so the single
                // playable Workshop item at index 0 *does* advance from raw 1
                // or 99. The other direction (raw 0) stays dead.
                forced_next_can_advance(&state, &pair, Some(1), Some(1), PendingReset::None).await,
                forced_next_can_advance(&state, &pair, Some(99), Some(99), PendingReset::None)
                    .await,
                forced_next_can_advance(&state, &pair, Some(1), Some(0), PendingReset::None).await,
                // Pending first-item reset (source change / restart): the
                // forced Next applies from the first playable item (0), so
                // the raw live index 1 no longer makes the single playable
                // Workshop item advanceable. With a second playable item
                // the reset index does advance.
                forced_next_can_advance(&state, &pair, Some(1), Some(1), PendingReset::FirstItem)
                    .await,
                forced_next_can_advance(&state, &two_ok, Some(1), Some(1), PendingReset::FirstItem)
                    .await,
                // Pending restore: an out-of-range live index restores to
                // the first playable item (dead here, unlike raw 99 above);
                // a valid restored index with another playable item advances.
                forced_next_can_advance(
                    &state,
                    &pair,
                    Some(99),
                    Some(99),
                    PendingReset::RestoreCurrent,
                )
                .await,
                forced_next_can_advance(
                    &state,
                    &two_ok,
                    Some(0),
                    Some(0),
                    PendingReset::RestoreCurrent,
                )
                .await,
            ]
        };
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            results,
            [
                false, false, false, false, true, false, true, true, true, true, false, false,
                true, false, true
            ]
        );
    }

    #[test]
    fn orphan_tracking_distinguishes_registered_from_not_registered() {
        let (zombies_before, not_registered_before) = orphan_kind_counts();
        let zombie = parse_accelerator("CmdOrCtrl+Alt+F23").unwrap().unwrap();
        let missing = parse_accelerator("CmdOrCtrl+Alt+F24").unwrap().unwrap();
        track_orphan(zombie);
        track_orphan_not_registered(missing);
        // StillRegistered dominates: re-tracking a zombie as not-registered
        // never downgrades it, while re-tracking a not-registered orphan as
        // still-registered (re-register succeeded, cleanup unregister failed)
        // upgrades it.
        track_orphan_not_registered(zombie);
        track_orphan(missing);
        let (zombies, not_registered) = orphan_kind_counts();
        assert_eq!(zombies, zombies_before + 2);
        assert_eq!(not_registered, not_registered_before);
        ORPHANED
            .lock()
            .retain(|o| o.shortcut != zombie && o.shortcut != missing);
    }
}
