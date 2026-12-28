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
/// The physical display whose assignment currently feeds the shared canvas.
const SETTING_SPAN_SOURCE: &str = "span_source_monitor";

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
/// stored under the new id wins. Used at startup when switching from a Windows GDI name
/// or a macOS display name to a persistent panel ID.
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

/// Old display name and stable ID for every connected panel whose ID changed.
pub fn legacy_monitor_id_renames(_app: &AppHandle) -> Vec<(String, String)> {
    #[cfg(target_os = "macos")]
    return crate::commands::monitor::mac_legacy_monitor_ids(_app);
    #[cfg(not(target_os = "macos"))]
    truongpaper_platform::display_identity::display_identities()
        .into_iter()
        .filter(|d| d.gdi_name != d.stable_id)
        .map(|d| (d.gdi_name, d.stable_id))
        .collect()
}

/// Legacy Mac profiles only know the display's name. Remember which physical panel
/// had that name, including conflicts, so unplugging a twin cannot make an
/// ambiguous name look unique on the next launch. A failed enumeration supplies
/// no candidates and never marks the remaining profile as migrated.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn mac_monitor_renames(
    conn: &Connection,
    candidates: &[(String, String)],
    settings: &truongpaper_core::AppSettings,
) -> CoreResult<Vec<(String, String)>> {
    const KEY: &str = "mac_display_name_history";
    let mut names = get_setting::<BTreeMap<String, Option<String>>>(conn, KEY)?.unwrap_or_default();
    let before = names.clone();
    for (name, id) in candidates {
        let saved = names
            .entry(name.clone())
            .or_insert_with(|| Some(id.clone()));
        if saved.as_ref() != Some(id) {
            *saved = None;
        }
    }

    // A second panel may have been unplugged before this version ever ran.
    let mut duplicates = conn.prepare(
        "SELECT EXISTS(SELECT 1 FROM monitor_assignments WHERE monitor_id = ?1
                       UNION ALL SELECT 1 FROM playlist_positions WHERE monitor_id = ?1)",
    )?;
    let pause = load_pause(conn);
    let volumes = load_monitor_volumes(conn);
    let pending = crate::commands::backup::pending_display_ids(conn)?;
    for (name, panel) in names.iter_mut().filter(|(_, panel)| panel.is_some()) {
        let twin = format!("{name} #2");
        if settings.photo_caption_by_monitor.contains_key(&twin)
            || pause.monitors.contains_key(&twin)
            || volumes.contains_key(&twin)
            || pending.contains(&twin)
            || duplicates.query_row([&twin], |r| r.get::<_, bool>(0))?
        {
            *panel = None;
        }
    }
    if before != names {
        set_setting(conn, KEY, &names)?;
    }
    Ok(names
        .into_iter()
        .filter_map(|(name, id)| Some((name, id?)))
        .collect())
}

/// Remember the display a manual apply promoted, keeping dormant assignments intact
/// for independent mode. Automatic rotations don't need to rewrite this preference.
pub(crate) fn persist_span_source(conn: &Connection, source: Option<&str>) -> CoreResult<()> {
    if get_setting::<String>(conn, SETTING_SPAN_SOURCE)?.as_deref() != source {
        set_setting(conn, SETTING_SPAN_SOURCE, &source)?;
    }
    Ok(())
}

pub(crate) fn record_display_choice(state: &AppState, id: &str) {
    let mode = state.settings.lock().multi_monitor_mode.clone();
    save_display_choice(&state.db.lock(), &state.host, id, &mode);
}

fn save_display_choice(conn: &Connection, host: &WallpaperHost, id: &str, mode: &str) {
    crate::commands::backup::forget_pending_display(conn, id);
    if !crate::desktop_host::is_span_mode(mode) {
        return;
    }
    let current = host.span_source_id();
    if current.as_deref().is_some_and(|owner| owner != id) {
        return;
    }
    // Undocking removes the live span. A new photo or scene on the remaining
    // display must still supersede the saved source when the others reconnect.
    let leader = host.monitor(id).filter(|rt| !rt.independent()).map(|_| id);
    if current.is_none() && leader.is_none() {
        return;
    }
    if let Err(err) = persist_span_source(conn, leader) {
        tracing::warn!("could not remember the span source: {err}");
    }
}

/// Applies the persisted pause, display volumes and span leader to the host. Called once during setup,
/// before the render thread and the webview bridge start, so the first frame already honors them.
pub fn restore_persisted(conn: &Connection, host: &WallpaperHost, mode: &str) {
    if crate::desktop_host::is_span_mode(mode) {
        // The renderer rechecks this hint against the connected, participating displays.
        if let Ok(Some(id)) = get_setting::<String>(conn, SETTING_SPAN_SOURCE) {
            host.sync_span_source(None, Some(&id));
        }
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

const SETTING_SELECTED_MONITOR: &str = "selected_monitor";

/// The last Studio selection also drives Next when launched at login without a webview.
static SELECTED_MONITOR: Mutex<Option<String>> = parking_lot::const_mutex(None);

pub fn set_selected_monitor(monitor_id: Option<String>) -> bool {
    let id = monitor_id.filter(|id| crate::commands::monitor::validate_monitor_id(id).is_ok());
    let mut current = SELECTED_MONITOR.lock();
    if *current == id {
        return false;
    }
    *current = id;
    true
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

fn persist_selected_monitor(conn: &Connection, id: &str) -> CoreResult<()> {
    if get_setting::<String>(conn, SETTING_SELECTED_MONITOR)?.as_deref() != Some(id) {
        set_setting(conn, SETTING_SELECTED_MONITOR, &id)?;
    }
    Ok(())
}

/// The picker checks the saved ID against live displays each time Next runs.
pub fn listen_selected_monitor(app: &AppHandle) {
    let db = app.state::<AppState>().db.clone();
    set_selected_monitor(
        get_setting(&db.lock(), SETTING_SELECTED_MONITOR)
            .ok()
            .flatten(),
    );
    app.listen(EVENT_SELECTED_MONITOR, move |event| {
        if !set_selected_monitor(parse_selected_payload(event.payload())) {
            return;
        }
        let db = db.clone();
        // Never wait for SQLite in the native event handler. Read the latest choice
        // after acquiring the database so queued writes cannot restore an older one.
        tauri::async_runtime::spawn_blocking(move || {
            let conn = db.lock();
            if let Some(id) = selected_monitor() {
                if let Err(err) = persist_selected_monitor(&conn, &id) {
                    tracing::warn!("could not remember the selected display: {err}");
                }
            }
        });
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
    let target = state.host.route_apply(monitor_id, true);
    let monitor_id = target.as_str();
    let source = crate::db::monitor_sources(&state.db.lock())?
        .remove(monitor_id)
        .unwrap_or_default();
    match source {
        WallpaperSource::PhotoApi => {
            rotate_photo_next(app, &photo, Some(monitor_id.to_string()), true).await?;
            crate::scheduler::note_manual_rotation(Some(monitor_id), false);
            Ok(())
        }
        WallpaperSource::Playlist { .. } => {
            let ticket = crate::commands::monitor::take_apply_ticket(monitor_id);
            let _apply = crate::commands::monitor::lock_monitor_apply(monitor_id).await;
            if crate::commands::monitor::apply_version(monitor_id) != ticket {
                return Ok(());
            }
            let conn = state.db.lock();
            if crate::db::monitor_sources(&conn)?.get(monitor_id) != Some(&source) {
                return Ok(());
            }
            crate::scheduler::request_next(monitor_id);
            crate::commands::backup::forget_pending_display(&conn, monitor_id);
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

/// The tray popover's Studio button. Studio is built on first use, so the popover cannot
/// just show an existing window.
#[tauri::command]
pub async fn show_studio(app: AppHandle) {
    crate::studio::request_open(&app);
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

/// Empty = disabled (`None`); otherwise a valid Tauri accelerator such as `CmdOrCtrl+Alt+P`.
pub fn parse_accelerator(raw: &str) -> Result<Option<Shortcut>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    raw.parse::<Shortcut>()
        .map(Some)
        .map_err(|e| format!("'{raw}' is not a valid shortcut: {e}"))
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

/// Replaces the registered hotkeys. On failure (invalid, duplicate or already taken by another
/// application) the previous hotkeys stay registered and a clear error is returned.
pub fn apply_hotkeys(app: &AppHandle, next: &str, pause: &str) -> Result<(), String> {
    let wanted = Registered {
        next: parse_accelerator(next)?,
        pause: parse_accelerator(pause)?,
    };
    if wanted.next.is_some() && wanted.next == wanted.pause {
        return Err("Next and Pause cannot use the same shortcut".into());
    }
    let _applying = APPLYING.lock();
    let manager = app.global_shortcut();
    let previous = REGISTERED.lock().clone();
    for shortcut in [previous.next, previous.pause].into_iter().flatten() {
        let _ = manager.unregister(shortcut);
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
                    let _ = manager.unregister(s);
                }
                for s in [previous.next, previous.pause].into_iter().flatten() {
                    let _ = manager.register(s);
                }
                return Err(format!(
                    "Cannot use '{}' for {label}: it is already taken by another shortcut or application ({err})",
                    raw.trim()
                ));
            }
        }
    }
    *REGISTERED.lock() = wanted;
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
        assert!(set_selected_monitor(Some("DISPLAY-2".into())));
        assert!(!set_selected_monitor(Some("DISPLAY-2".into())));
        assert_eq!(selected_monitor().as_deref(), Some("DISPLAY-2"));
        set_selected_monitor(Some("  ".into()));
        assert_eq!(selected_monitor(), None);
    }

    #[test]
    fn display_rejoining_a_span_stays_in_charge_after_restart() {
        use crate::host::{ActiveRuntime, WebviewKind};
        let conn = test_db();
        let mut settings = truongpaper_core::AppSettings {
            multi_monitor_mode: "span".into(),
            ..Default::default()
        };
        crate::state::persist_settings(&conn, &settings).unwrap();
        let host = WallpaperHost::new();
        host.set_photo("span-primary", "original.jpg".into(), None);
        host.set_runtime(
            "span-secondary",
            ActiveRuntime::Webview {
                kind: WebviewKind::Video,
                label: "video".into(),
                preview_path: None,
            },
            Default::default(),
            false,
        );
        host.set_span_source(Some("span-primary".into()));
        let target = host.route_apply("span-secondary", true);
        assert_eq!(target, "span-secondary");
        host.set_photo(&target, "chosen.jpg".into(), None);
        save_display_choice(&conn, &host, &target, &settings.multi_monitor_mode);
        let writes = conn.total_changes();
        save_display_choice(&conn, &host, &target, &settings.multi_monitor_mode);
        assert_eq!(conn.total_changes(), writes);

        let restarted = WallpaperHost::new();
        let mode = crate::state::load_settings(&conn).multi_monitor_mode;
        restore_persisted(&conn, &restarted, &mode);
        restarted.set_photo("span-secondary", "chosen.jpg".into(), None);
        restarted.set_photo("span-primary", "original.jpg".into(), None);
        assert_eq!(
            restarted.route_apply("span-primary", true),
            "span-secondary"
        );
        assert_eq!(
            restarted.route_apply("span-secondary", true),
            "span-secondary"
        );

        settings.multi_monitor_mode = "independent".into();
        crate::state::persist_settings(&conn, &settings).unwrap();
        let independent = WallpaperHost::new();
        let mode = crate::state::load_settings(&conn).multi_monitor_mode;
        restore_persisted(&conn, &independent, &mode);
        assert_eq!(
            independent.route_apply("span-primary", true),
            "span-primary"
        );
        persist_span_source(&conn, None).unwrap();
        assert_eq!(
            get_setting::<String>(&conn, SETTING_SPAN_SOURCE).unwrap(),
            None
        );
    }

    #[test]
    fn a_new_photo_while_undocked_supersedes_the_saved_span_source_only_in_span_mode() {
        let conn = test_db();
        let mut settings = truongpaper_core::AppSettings {
            multi_monitor_mode: "span".into(),
            ..Default::default()
        };
        crate::state::persist_settings(&conn, &settings).unwrap();
        persist_span_source(&conn, Some("dock")).unwrap();
        let host = WallpaperHost::new();
        restore_persisted(&conn, &host, &settings.multi_monitor_mode);
        host.sync_span_source(Some("dock"), None);
        host.set_photo("laptop", "undocked.jpg".into(), None);
        save_display_choice(&conn, &host, "laptop", &settings.multi_monitor_mode);

        let restarted = WallpaperHost::new();
        restore_persisted(&conn, &restarted, &settings.multi_monitor_mode);
        assert_eq!(restarted.route_apply("dock", true), "laptop");

        settings.multi_monitor_mode = "independent".into();
        crate::state::persist_settings(&conn, &settings).unwrap();
        let writes = conn.total_changes();
        host.set_photo("dock", "independent.jpg".into(), None);
        save_display_choice(&conn, &host, "dock", &settings.multi_monitor_mode);
        assert_eq!(conn.total_changes(), writes);
    }

    #[test]
    fn silent_start_recalls_the_last_display_and_falls_back_if_unplugged() {
        let conn = test_db();
        persist_selected_monitor(&conn, "A").unwrap();
        persist_selected_monitor(&conn, "B").unwrap();
        let writes = conn.total_changes();
        persist_selected_monitor(&conn, "B").unwrap();
        assert_eq!(conn.total_changes(), writes);
        let saved = get_setting::<String>(&conn, SETTING_SELECTED_MONITOR).unwrap();
        let monitors = [("A", true), ("B", false)];
        let pick = |count| {
            pick_target_monitor(saved.as_deref(), &monitors[..count], |m| m.0, |m| m.1).map(|m| m.0)
        };
        assert_eq!(pick(2), Some("B"));
        assert_eq!(pick(1), Some("A"));
        assert_eq!(pick(0), None);
    }

    #[test]
    fn mac_monitor_history_rejects_twins_even_after_one_disconnects() {
        let conn = test_db();
        let settings = truongpaper_core::AppSettings::default();
        let panels = [
            ("Built-in".into(), "MAC-laptop".into()),
            ("Studio".into(), "MAC-left".into()),
            ("Studio".into(), "MAC-right".into()),
            ("Desk".into(), "MAC-desk".into()),
        ];
        // A prior layout used two Desk panels, only one is attached at upgrade.
        persist_monitor_volume(&conn, "Desk #2", 0.0).unwrap();
        let expected = vec![panels[0].clone()];
        assert_eq!(
            mac_monitor_renames(&conn, &panels, &settings).unwrap(),
            expected
        );
        assert_eq!(
            mac_monitor_renames(&conn, &panels[..2], &settings).unwrap(),
            expected
        );
        // The same name encountered later on a different panel is ambiguous too.
        let replacement = [("Built-in".into(), "MAC-other".into())];
        assert!(mac_monitor_renames(&conn, &replacement, &settings)
            .unwrap()
            .is_empty());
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
        restore_persisted(&conn, &host, "independent");
        // Displays that connect later still follow "pause all".
        assert!(host.user_paused("unseen"));
        assert!(!host.monitor_should_render("unseen"));
        assert!(!host.user_paused("B"));
        assert_eq!(host.monitor_volume("B"), 0.0);
        assert_eq!(host.monitor_volume("A"), 0.5);
        assert_eq!(host.monitor_volume("unseen"), 1.0);
    }
}
