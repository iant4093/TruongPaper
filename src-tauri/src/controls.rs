//! User controls that work without the Studio window: global hotkeys, the tray's Next / Pause
//! actions (the same Rust handlers), and persistence of the user pause and display volumes.
//!
//! - Hotkeys are `AppSettings::next_hotkey` / `pause_hotkey` (Tauri accelerator strings, empty =
//!   disabled), registered with `tauri-plugin-global-shortcut` and handled here, so they work
//!   while the Studio webview is closed.
//! - `settings` keys: [`SETTING_USER_PAUSE`] (`{ global, monitors }`) and
//!   [`SETTING_MONITOR_VOLUMES`] (`{ monitorId: 0..1 }`) are restored at startup before the
//!   first frame.

use crate::commands::monitor::{apply_user_pause, live_monitors};
use crate::commands::photo::{rotate_photo_next, PhotoServiceState};
use crate::host::WallpaperHost;
use crate::models::WallpaperSource;
use crate::state::AppState;
use parking_lot::Mutex;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tauri::{AppHandle, Listener, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use truongpaper_core::{get_setting, set_setting, CoreResult};

/// `settings` key of the persisted user pause.
pub const SETTING_USER_PAUSE: &str = "user_pause";
/// `settings` key of the persisted per-display volumes.
pub const SETTING_MONITOR_VOLUMES: &str = "monitor_volumes";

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

pub fn load_pause(conn: &Connection) -> PauseState {
    get_setting::<PauseState>(conn, SETTING_USER_PAUSE)
        .ok()
        .flatten()
        .unwrap_or_default()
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
    get_setting::<BTreeMap<String, f32>>(conn, SETTING_MONITOR_VOLUMES)
        .ok()
        .flatten()
        .unwrap_or_default()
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
/// `(old, new)` pair: the display's wallpaper, playlist position, pause and volume. Data already
/// stored under the new id wins. Used once at startup on Windows, where ids moved from GDI
/// names (`\\.\DISPLAY5`) to stable monitor ids.
pub fn migrate_monitor_ids(conn: &Connection, renames: &[(String, String)]) -> CoreResult<usize> {
    let mut moved = 0;
    let mut pause = load_pause(conn);
    let mut volumes = load_monitor_volumes(conn);
    let (mut pause_changed, mut volumes_changed) = (false, false);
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
    }
    if pause_changed {
        set_setting(conn, SETTING_USER_PAUSE, &pause)?;
    }
    if volumes_changed {
        set_setting(conn, SETTING_MONITOR_VOLUMES, &volumes)?;
    }
    Ok(moved + usize::from(pause_changed) + usize::from(volumes_changed))
}

/// Whether any legacy-id data is still waiting to move (a row that
/// [`migrate_monitor_ids`] would move, or a pause/volume entry under the old id).
/// `false` after a completed move, so a retry whose only leftover is the unsaved
/// `monitor_ids_migrated` flag skips the move entirely instead of re-running it
/// against whatever display now holds a legacy GDI name.
pub fn monitor_id_migration_pending(conn: &Connection, renames: &[(String, String)]) -> bool {
    let pause = load_pause(conn);
    let volumes = load_monitor_volumes(conn);
    renames
        .iter()
        .filter(|(old, new)| old != new)
        .any(|(old, new)| {
            pause.monitors.contains_key(old)
                || volumes.contains_key(old)
                || ["monitor_assignments", "playlist_positions"]
                    .iter()
                    .any(|table| {
                        conn.query_row(
                            &format!(
                                "SELECT EXISTS(SELECT 1 FROM {table} WHERE monitor_id = ?1 \
                                 AND NOT EXISTS (SELECT 1 FROM {table} WHERE monitor_id = ?2))"
                            ),
                            rusqlite::params![old, new],
                            |row| row.get::<_, bool>(0),
                        )
                        .unwrap_or(false)
                    })
        })
}

/// `(GDI name, stable id)` for every connected Windows display whose id changed.
pub fn legacy_monitor_id_renames() -> Vec<(String, String)> {
    truongpaper_platform::display_identity::display_identities()
        .into_iter()
        .filter(|d| d.gdi_name != d.stable_id)
        .map(|d| (d.gdi_name, d.stable_id))
        .collect()
}

/// Applies the persisted pause and display volumes to the host. Called once during setup,
/// before the render thread and the webview bridge start, so the first frame already honors them.
pub fn restore_persisted(conn: &Connection, host: &WallpaperHost) {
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

/// Display currently selected in Studio (`None` until the UI reports one).
static SELECTED_MONITOR: Mutex<Option<String>> = parking_lot::const_mutex(None);

pub fn set_selected_monitor(monitor_id: Option<String>) {
    *SELECTED_MONITOR.lock() = monitor_id.filter(|id| !id.trim().is_empty());
}

pub fn selected_monitor() -> Option<String> {
    SELECTED_MONITOR.lock().clone()
}

/// Parses an `ui://selected-monitor` payload.
fn parse_selected_payload(payload: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    value
        .get("monitorId")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Tracks the Studio display selection so the tray and hotkeys act on it.
pub fn listen_selected_monitor(app: &AppHandle) {
    app.listen(EVENT_SELECTED_MONITOR, |event| {
        set_selected_monitor(parse_selected_payload(event.payload()));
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
            rotate_photo_next(app, &photo, Some(monitor_id.to_string())).await?;
            crate::scheduler::note_manual_rotation(Some(monitor_id), false);
            Ok(())
        }
        WallpaperSource::Playlist { playlist_id } => {
            // Validate first: the scheduler silently drops a next-request it cannot advance
            // (missing/empty playlist, no allowed item, single unchanged Workshop item), so
            // report that here instead of success.
            let conn = state.db.lock();
            let playlist = crate::db::get_playlist(&conn, playlist_id.as_str())?;
            let current = crate::db::load_playlist_positions(&conn)?
                .get(monitor_id)
                .filter(|(id, _)| id.as_str() == playlist_id.as_str())
                .map(|(_, index)| *index);
            drop(conn);
            let Some(playlist) = playlist else {
                return Err("This playlist has nothing to advance".into());
            };
            // Seed exactly like the scheduler: the persisted position only counts
            // when it is mode-allowed *and playable* (the scheduler's in-memory
            // position is local to its loop task and not accessible here; the
            // persisted position it mirrors is the accessible equivalent), and the
            // fallback is the first allowed+playable item, not first-allowed.
            let current = current
                .filter(|index| {
                    playlist.items.get(*index).is_some_and(|item| {
                        crate::scheduler::playlist_item_allowed(playlist.mode, item)
                            && match item {
                                crate::models::PlaylistItem::PhotoApiDraw => true,
                                crate::models::PlaylistItem::Workshop { wallpaper_id } => {
                                    crate::commands::monitor::workshop_playable(
                                        &state,
                                        wallpaper_id,
                                    )
                                }
                            }
                    })
                })
                .or_else(|| {
                    crate::commands::monitor::first_playable_playlist_index(&state, &playlist)
                })
                .unwrap_or(0);
            // Mirror the scheduler's advance exactly: the next mode-allowed *and playable*
            // item (installed/readable/OS-supported/trusted), wrapping. `Ok` must mean the
            // scheduler will actually show a new item, not merely that some allowed item
            // exists (e.g. a Workshop item that is no longer playable).
            let len = playlist.items.len();
            let next = (1..=len).map(|step| (current + step) % len).find(|&idx| {
                let item = &playlist.items[idx];
                crate::scheduler::playlist_item_allowed(playlist.mode, item)
                    && match item {
                        crate::models::PlaylistItem::PhotoApiDraw => true,
                        crate::models::PlaylistItem::Workshop { wallpaper_id } => {
                            crate::commands::monitor::workshop_playable(&state, wallpaper_id)
                        }
                    }
            });
            let can_advance = next.is_some_and(|next| {
                !(next == current
                    && matches!(
                        playlist.items.get(next),
                        Some(crate::models::PlaylistItem::Workshop { .. })
                    ))
            });
            if !can_advance {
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
    next_on_monitor(&app, &monitor_id).await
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
    let state = app.try_state::<AppState>().ok_or("App is starting")?;
    let monitors = live_monitors(app);
    let pause = if monitors.is_empty() {
        // No live display: still flip the global flag.
        !state.host.user_paused("")
    } else {
        monitors.iter().any(|m| !state.host.user_paused(&m.id))
    };
    apply_user_pause(app, &state, None, pause)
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

/// Shortcuts the OS still has registered but `REGISTERED` no longer tracks (an `unregister`
/// failed during a swap). They swallow the keypress and route nowhere, so they are retried
/// at the start of the next [`apply_hotkeys`] instead of being forgotten.
static ORPHANED: Mutex<Vec<Shortcut>> = parking_lot::const_mutex(Vec::new());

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
    let mut orphans = ORPHANED.lock();
    if !orphans.contains(&shortcut) {
        orphans.push(shortcut);
    }
}

/// Replaces the registered hotkeys. On failure (invalid, duplicate or already taken by another
/// application) the previous hotkeys stay registered and a clear error is returned.
/// The empty target is the force path: it clears tracking even if a previous shortcut
/// refuses to unregister (updater shutdown / disabling both hotkeys), tracking any
/// failure as orphaned instead of aborting back to the removed hotkeys.
pub fn apply_hotkeys(app: &AppHandle, next: &str, pause: &str) -> Result<(), String> {
    let _applying = APPLYING.lock();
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
    // Retry orphans before every early return below (invalid/duplicate wanted), so a
    // same-value or rejected apply still gets the retry instead of skipping it. The
    // settings command only calls this when a hotkey changed, so this is also the
    // retry a same-value re-save would get if it reached here at all.
    {
        let mut orphans = ORPHANED.lock();
        let pending = std::mem::take(&mut *orphans);
        for shortcut in pending {
            if !unregister(shortcut) {
                orphans.push(shortcut);
            }
        }
    }
    let wanted = Registered {
        next: parse_accelerator(next)?,
        pause: parse_accelerator(pause)?,
    };
    if wanted.next.is_some() && wanted.next == wanted.pause {
        return Err("Next and Pause cannot use the same shortcut".into());
    }
    let previous = REGISTERED.lock().clone();
    // Publish the wanted mapping first: a press delivered during the swap is then either
    // ignored (still physically on the old shortcut) or routed to the new action, never
    // misrouted through the stale mapping.
    *REGISTERED.lock() = wanted.clone();
    // An empty target is a force-unregister (updater shutdown, or the user disabling
    // both hotkeys): it must clear tracking even when a previous shortcut refuses to
    // unregister, instead of aborting back to the very hotkeys being removed. Failures
    // stay tracked as orphans for the next swap's retry.
    let target_empty = wanted.next.is_none() && wanted.pause.is_none();
    let mut released: Vec<Shortcut> = Vec::new();
    for shortcut in [previous.next, previous.pause].into_iter().flatten() {
        if unregister(shortcut) {
            released.push(shortcut);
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
                    tracing::warn!(
                        "could not restore hotkey {s:?} after an aborted swap ({err}); it is no longer registered"
                    );
                    // Tracked (not silently dropped) so the next swap retries it;
                    // it is also removed from the restored mapping below.
                    track_orphan(s);
                    failed_restores.push(s);
                    if restored.next == Some(s) {
                        restored.next = None;
                    }
                    if restored.pause == Some(s) {
                        restored.pause = None;
                    }
                }
            }
            *REGISTERED.lock() = restored;
            return Err(if failed_restores.is_empty() {
                format!(
                    "Could not release the previous hotkey '{shortcut:?}'; your previous hotkeys stay in effect"
                )
            } else {
                format!(
                    "Could not release the previous hotkey '{shortcut:?}'; your previous hotkeys could not be fully restored — {} failed to re-register and {} no longer active (tracked as orphaned for retry on the next hotkey change)",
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
        match manager.register(shortcut) {
            Ok(()) => done.push(shortcut),
            Err(err) => {
                for s in done {
                    if !unregister(s) {
                        track_orphan(s);
                    }
                }
                let original = format!(
                    "Cannot use '{}' for {label}: it is already taken by another shortcut or application ({err})",
                    raw.trim()
                );
                // Roll back to the previous hotkeys and only claim they are active again
                // when every one actually re-registered.
                let mut rollback_errors = Vec::new();
                let mut restored_shortcuts: Vec<Shortcut> = Vec::new();
                for s in [previous.next, previous.pause].into_iter().flatten() {
                    match manager.register(s) {
                        Ok(()) => restored_shortcuts.push(s),
                        Err(e) => rollback_errors.push(e.to_string()),
                    }
                }
                if rollback_errors.is_empty() {
                    *REGISTERED.lock() = previous;
                    return Err(original);
                }
                // Partial rollback: any previous shortcut that did re-register is still
                // OS-hooked. Unregister those instead of resetting the tracking to empty
                // and stranding live-but-untracked hotkeys.
                for s in restored_shortcuts {
                    if !unregister(s) {
                        track_orphan(s);
                    }
                }
                *REGISTERED.lock() = Registered::default();
                let orphaned = ORPHANED.lock().len();
                return Err(if orphaned == 0 {
                    format!(
                        "{original}; additionally the previous hotkeys could not be restored ({}), so no global hotkeys are active now",
                        rollback_errors.join("; ")
                    )
                } else {
                    // Orphans are still OS-registered (and swallow their keypress),
                    // so "none active" would be false: none are *tracked* as active,
                    // and the orphans are retried on the next hotkey change.
                    format!(
                        "{original}; additionally the previous hotkeys could not be restored ({}), so no global hotkeys are tracked as active now; {orphaned} shortcut(s) remain registered with the OS untracked (orphaned, still swallowing their keypress) and will be retried on the next hotkey change",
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
        orphans.retain(|s| Some(*s) != wanted.next && Some(*s) != wanted.pause);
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

        let renames = vec![
            (old.clone(), new.clone()),
            // Data already under the stable id wins over the legacy row.
            (r"\\.\DISPLAY6".to_string(), kept.clone()),
        ];
        assert!(migrate_monitor_ids(&conn, &renames).unwrap() > 0);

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
        // Running again changes nothing.
        assert_eq!(migrate_monitor_ids(&conn, &renames[..1]).unwrap(), 0);
    }

    #[test]
    fn migration_pending_reflects_only_rows_still_to_move() {
        let conn = test_db();
        let old = r"\\.\DISPLAY5".to_string();
        let new = "DISPLAY#STABLE".to_string();
        let renames = vec![(old.clone(), new.clone())];
        assert!(!monitor_id_migration_pending(&conn, &renames));
        conn.execute(
            "INSERT INTO monitor_assignments (monitor_id, source_json, updated_at)
             VALUES (?1, 'a', 0)",
            rusqlite::params![old],
        )
        .unwrap();
        assert!(monitor_id_migration_pending(&conn, &renames));
        migrate_monitor_ids(&conn, &renames).unwrap();
        // After the move the retry guard reports nothing pending, so a leftover
        // unsaved migrated-flag cannot re-run the move.
        assert!(!monitor_id_migration_pending(&conn, &renames));
        // A pause entry under the old id alone is still pending work.
        persist_pause(&conn, Some(&old), true).unwrap();
        assert!(monitor_id_migration_pending(&conn, &renames));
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
}
