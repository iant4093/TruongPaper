//! Monitor, playback & property customization commands:
//! `monitors_list`, `monitor_apply_wallpaper`, `monitor_update_property`,
//! `monitor_update_adjustments`, `playback_set_paused`.

use crate::commands::photo::{rotate_photo_for_locked_monitor, PhotoServiceState};
use crate::db;
use crate::host::{ActiveRuntime, RenderEvent, SceneDescriptor, WebviewKind};
use crate::models::{
    validate_property_update, IpcFitMode, IpcTransitionType, MonitorInfo, PlaybackPauseChanged,
    Playlist, PlaylistItem, UniversalAdjustments, WallpaperChangedPayload, WallpaperItem,
    WallpaperSource, EVENT_PLAYBACK_PAUSE_CHANGED, EVENT_WALLPAPER_CHANGED,
};
use crate::state::AppState;
use crate::wallpaper_webview::{self, WebviewSpec};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use tauri::{AppHandle, Emitter, State};
use truongpaper_platform::is_wallpaper_type_supported_on_this_os;
use truongpaper_renderer::WallpaperRuntimeKind;
use truongpaper_we_formats::WeVirtualFileSystem;

/// Fallback when the OS does not report a refresh rate through Tauri's monitor API.
pub const DEFAULT_REFRESH_RATE_HZ: f64 = 60.0;

/// A connected display as reported by Tauri, with a stable TruongPaper monitor id.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveMonitor {
    pub id: String,
    pub name: String,
    /// Physical pixels.
    pub width: u32,
    pub height: u32,
    /// Physical top-left in the virtual screen.
    pub x: i32,
    pub y: i32,
    pub scale_factor: f64,
    pub is_primary: bool,
}

impl LiveMonitor {
    pub fn is_portrait(&self) -> bool {
        self.height > self.width
    }

    /// `(x, y, w, h)` in logical points (Quartz global space on macOS).
    pub fn logical_rect(&self) -> (f64, f64, f64, f64) {
        let s = if self.scale_factor > 0.0 {
            self.scale_factor
        } else {
            1.0
        };
        (
            self.x as f64 / s,
            self.y as f64 / s,
            self.width as f64 / s,
            self.height as f64 / s,
        )
    }
}

/// Monitor ids from id bases (the display UUID on macOS, the connected monitor's device path
/// on Windows): `DISPLAY-<n>` when unnamed, and a `#<k>` suffix for duplicates (two identical
/// external panels on macOS).
pub fn assign_monitor_ids(names: &[Option<String>]) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let base = name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("DISPLAY-{}", i + 1));
            let n = seen.entry(base.clone()).or_insert(0);
            *n += 1;
            if *n > 1 {
                format!("{base} #{n}")
            } else {
                base
            }
        })
        .collect()
}

/// `(id bases, user-facing names)` for the OS display names Tauri reports.
///
/// Windows reports GDI names (`\\.\DISPLAY5`) that grow as monitors reconnect, so ids come from
/// the connected monitor ([`truongpaper_platform::display_identity`]) and names from its EDID
/// ("DELL U2720Q", else "Display <n>"). macOS keeps the friendly name separate from its UUID.
#[cfg(not(target_os = "macos"))]
fn monitor_ids_and_names(os_names: &[Option<String>]) -> (Vec<Option<String>>, Vec<String>) {
    use truongpaper_platform::display_identity::{display_identities, display_names};
    let identities = display_identities();
    if cfg!(target_os = "windows") {
        let found: Vec<_> = os_names
            .iter()
            .map(|name| {
                name.as_deref().and_then(|n| {
                    identities
                        .iter()
                        .find(|d| d.gdi_name.eq_ignore_ascii_case(n))
                })
            })
            .collect();
        let ids = os_names
            .iter()
            .zip(&found)
            .map(|(name, d)| d.map(|d| d.stable_id.clone()).or_else(|| name.clone()))
            .collect();
        let friendly: Vec<Option<String>> = found
            .iter()
            .map(|d| d.and_then(|d| d.friendly_name.clone()))
            .collect();
        (ids, display_names(&friendly))
    } else {
        let names = os_names
            .iter()
            .enumerate()
            .map(|(i, n)| n.clone().unwrap_or_else(|| format!("Display {}", i + 1)))
            .collect();
        (os_names.to_vec(), names)
    }
}

#[cfg(any(target_os = "macos", test))]
fn panel_id_candidates(
    names: &[Option<String>],
    panel_ids: &[Option<String>],
) -> Vec<(String, String)> {
    // A generated index (including " #2") is only meaningful for one enumeration.
    // Pass duplicate names through unchanged so the migration can reject both.
    names
        .iter()
        .zip(panel_ids)
        .filter_map(|(name, id)| {
            let name = name.as_deref()?.trim();
            let id = id.as_deref()?;
            if name.is_empty()
                || name.starts_with("MAC-")
                || !id.starts_with("MAC-")
                || panel_ids
                    .iter()
                    .filter(|p| p.as_deref() == Some(id))
                    .count()
                    != 1
            {
                return None;
            }
            Some((name.to_owned(), id.to_owned()))
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn stable_panel_ids(monitors: &[tauri::Monitor]) -> Vec<Option<String>> {
    monitors
        .iter()
        .map(|m| {
            let scale = m.scale_factor().max(1.0);
            let x = (m.position().x as f64 + m.size().width as f64 * 0.5) / scale;
            let y = (m.position().y as f64 + m.size().height as f64 * 0.5) / scale;
            truongpaper_platform::display_identity::mac_display_id_at(x, y)
                .or_else(|| m.name().cloned())
        })
        .collect()
}

pub fn live_monitors(app: &AppHandle) -> Vec<LiveMonitor> {
    let monitors = app.available_monitors().unwrap_or_default();
    let primary = app.primary_monitor().ok().flatten();
    let os_names: Vec<Option<String>> = monitors.iter().map(|m| m.name().cloned()).collect();
    #[cfg(not(target_os = "macos"))]
    let (id_bases, names) = monitor_ids_and_names(&os_names);
    #[cfg(target_os = "macos")]
    let (id_bases, names) = (
        stable_panel_ids(&monitors),
        truongpaper_platform::display_identity::display_names(&os_names),
    );
    let ids = assign_monitor_ids(&id_bases);
    let mut out: Vec<LiveMonitor> = monitors
        .iter()
        .zip(ids.into_iter().zip(names))
        .map(|(m, (id, name))| LiveMonitor {
            name,
            id,
            width: m.size().width,
            height: m.size().height,
            x: m.position().x,
            y: m.position().y,
            scale_factor: m.scale_factor(),
            is_primary: primary
                .as_ref()
                .is_some_and(|p| p.position() == m.position() && p.size() == m.size()),
        })
        .collect();
    if !out.is_empty() && !out.iter().any(|m| m.is_primary) {
        out[0].is_primary = true;
    }
    out
}

#[cfg(target_os = "macos")]
pub fn mac_legacy_monitor_ids(app: &AppHandle) -> Vec<(String, String)> {
    let monitors = app.available_monitors().unwrap_or_default();
    let names: Vec<_> = monitors.iter().map(|m| m.name().cloned()).collect();
    panel_id_candidates(&names, &stable_panel_ids(&monitors))
}

/// `(monitor_id, is_portrait)` for every connected display.
pub fn live_monitor_orientations(app: &AppHandle) -> Vec<(String, bool)> {
    live_monitors(app)
        .into_iter()
        .map(|m| {
            let portrait = m.is_portrait();
            (m.id, portrait)
        })
        .collect()
}

pub fn validate_monitor_id(monitor_id: &str) -> Result<(), String> {
    if monitor_id.trim().is_empty() || monitor_id.len() > 256 {
        Err("Invalid monitor id".into())
    } else {
        Ok(())
    }
}

static APPLY_LOCKS: LazyLock<parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

/// Serializes everything that changes what `monitor_id` shows (`monitor_apply_wallpaper` and
/// the rotation scheduler), so a scheduled rotation can neither overwrite a concurrent user
/// apply nor open a second wallpaper window with the same label. Hold the guard for the whole
/// apply; the helpers below never take it themselves (no re-entrancy).
pub(crate) async fn lock_monitor_apply(monitor_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = Arc::clone(
        APPLY_LOCKS
            .lock()
            .entry(monitor_id.to_string())
            .or_default(),
    );
    lock.lock_owned().await
}

/// Newest user apply request per monitor. When several clicks queue behind a slow apply,
/// only the newest one runs; the ones in between are skipped instead of each loading in turn.
static APPLY_TICKETS: LazyLock<
    parking_lot::Mutex<HashMap<String, tokio::sync::watch::Sender<u64>>>,
> = LazyLock::new(Default::default);

pub(crate) fn take_apply_ticket(monitor_id: &str) -> u64 {
    let mut tickets = APPLY_TICKETS.lock();
    let ticket = tickets
        .entry(monitor_id.to_string())
        .or_insert_with(|| tokio::sync::watch::channel(0).0);
    ticket.send_modify(|v| *v = v.wrapping_add(1));
    let version = *ticket.borrow();
    version
}

pub(crate) fn watch_apply(monitor_id: &str) -> tokio::sync::watch::Receiver<u64> {
    APPLY_TICKETS
        .lock()
        .entry(monitor_id.to_string())
        .or_insert_with(|| tokio::sync::watch::channel(0).0)
        .subscribe()
}

pub(crate) fn apply_version(monitor_id: &str) -> u64 {
    APPLY_TICKETS
        .lock()
        .get(monitor_id)
        .map_or(0, |ticket| *ticket.borrow())
}

fn is_latest_apply(monitor_id: &str, ticket: u64) -> bool {
    APPLY_TICKETS
        .lock()
        .get(monitor_id)
        .is_some_and(|current| *current.borrow() == ticket)
}

/// Multi-monitor applies always lock sorted, unique IDs to avoid opposing clone deadlocks.
pub(crate) async fn lock_monitor_applies<'a>(
    monitor_ids: impl IntoIterator<Item = &'a str>,
) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
    let ids: std::collections::BTreeSet<_> = monitor_ids.into_iter().collect();
    let mut guards = Vec::with_capacity(ids.len());
    for id in ids {
        guards.push(lock_monitor_apply(id).await);
    }
    guards
}

/// Transition for what `source` shows: a playlist's own effect and length, otherwise the global
/// (Photography) setting with no length override.
fn transition_for(state: &AppState, source: &WallpaperSource) -> (IpcTransitionType, Option<f32>) {
    if let WallpaperSource::Playlist { playlist_id } = source {
        if let Ok(Some(playlist)) = db::get_playlist(&state.db.lock(), playlist_id) {
            if let Some(t) = playlist.transition {
                return (
                    IpcTransitionType::from_setting(&t.transition_type),
                    Some(t.duration_seconds),
                );
            }
        }
    }
    (settings_modes(state).1, None)
}

fn settings_modes(state: &AppState) -> (IpcFitMode, IpcTransitionType) {
    let s = state.settings.lock();
    (
        IpcFitMode::from_setting(&s.default_fit_mode),
        IpcTransitionType::from_setting(&s.transition_type),
    )
}

/// Every user property of a wallpaper as `{ key: value }`: the `project.json`
/// `general.properties.<key>.value` defaults overlaid with the stored user overrides.
pub fn effective_user_properties(
    project_json: &Value,
    user: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(props) = project_json
        .pointer("/general/properties")
        .and_then(Value::as_object)
    {
        for (key, prop) in props {
            if let Some(v) = prop.get("value") {
                out.insert(key.clone(), v.clone());
            }
        }
    }
    for (key, v) in user {
        out.insert(key.clone(), v.clone());
    }
    out
}

/// `window.__truongpaper_dispatch_properties({"key":{"value":v},...}, null);` for Web pages.
pub fn web_properties_js(props: &Map<String, Value>) -> Result<String, String> {
    let pairs: Vec<(String, String)> = props
        .iter()
        .map(|(k, v)| (k.clone(), v.to_string()))
        .collect();
    truongpaper_renderer::properties_dispatch_js(
        &truongpaper_renderer::we_property_payload(&pairs)?,
        None,
    )
}

/// `<install_dir>/<project.json file>` for an Application wallpaper, which must resolve to an
/// existing file strictly inside the install directory (no `..` / symlink escapes).
pub(crate) fn application_exe_path(
    install_dir: &Path,
    project_file: &str,
) -> Result<PathBuf, String> {
    let rel = project_file.trim();
    if rel.is_empty() {
        return Err("project.json has no executable 'file'".into());
    }
    let exe = install_dir.join(rel);
    if !exe.is_file() || !crate::commands::library::is_strictly_within(&exe, install_dir) {
        return Err(format!(
            "Application executable '{rel}' is not inside the wallpaper folder"
        ));
    }
    Ok(exe)
}

/// Part of the error for an Application wallpaper the user has not allowed to run (or whose
/// program changed since); the rotation scheduler does not retry it.
pub(crate) const APPLICATION_NOT_APPROVED: &str = "needs your OK before it runs";

/// The program an Application wallpaper starts, or `None` for every other type.
fn application_exe_of(state: &AppState, wallpaper_id: &str) -> Result<Option<PathBuf>, String> {
    let row = db::get_wallpaper(&state.db.lock(), wallpaper_id)?
        .ok_or_else(|| format!("Wallpaper '{wallpaper_id}' is not in the library"))?;
    if crate::host::runtime_kind_for(&row.wallpaper_type) != Ok(WallpaperRuntimeKind::Application) {
        return Ok(None);
    }
    let (default_fit, _) = settings_modes(state);
    let item = state
        .library
        .item(&row, default_fit)
        .ok_or_else(|| format!("Wallpaper '{wallpaper_id}' has no readable project.json"))?;
    let file = item
        .project_json
        .get("file")
        .and_then(Value::as_str)
        .unwrap_or_default();
    application_exe_path(Path::new(&row.install_dir), file).map(Some)
}

/// `true` when the wallpaper may run: not a program, or a program the user allowed as it is now.
#[tauri::command]
pub async fn wallpaper_application_approved(
    state: State<'_, AppState>,
    wallpaper_id: String,
) -> Result<bool, String> {
    match application_exe_of(&state, &wallpaper_id)? {
        Some(exe) => db::application_approved(&state.db.lock(), &wallpaper_id, &exe),
        None => Ok(true),
    }
}

/// The user agreed to run this Application wallpaper's program (as the file is now).
#[tauri::command]
pub async fn wallpaper_approve_application(
    state: State<'_, AppState>,
    wallpaper_id: String,
) -> Result<(), String> {
    if let Some(exe) = application_exe_of(&state, &wallpaper_id)? {
        db::approve_application(&state.db.lock(), &wallpaper_id, &exe)?;
    }
    Ok(())
}

/// Starts the live runtime for a library wallpaper on `monitor_id` (scene descriptor for the
/// render thread, desktop webview window, or Windows Application process).
#[allow(clippy::too_many_arguments)]
async fn start_wallpaper_runtime(
    app: &AppHandle,
    state: &AppState,
    monitor_id: &str,
    wallpaper_id: &str,
    source: &WallpaperSource,
    kind: Result<WallpaperRuntimeKind, String>,
    item: &WallpaperItem,
    install_dir: &Path,
    core_assets_dir: PathBuf,
    vfs: WeVirtualFileSystem,
) -> Result<(), String> {
    let project_file = item
        .project_json
        .get("file")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let adjustments = item.adjustments;
    let audio_reactive = item.audio_reactive;
    let props = effective_user_properties(&item.project_json, &item.user_properties);
    let host = &state.host;
    let activate = || -> Result<(), String> {
        persist_source(&state.db.lock(), monitor_id, source, Some(wallpaper_id))?;
        let (transition, secs) = transition_for(state, source);
        host.set_source(
            monitor_id,
            source.clone(),
            Some(wallpaper_id.to_string()),
            adjustments.compositor_uniforms(transition),
        );
        host.set_transition_secs(monitor_id, secs);
        Ok(())
    };
    // Checked before the display switches, so a refused program leaves it as it was.
    #[cfg(target_os = "windows")]
    if kind == Ok(WallpaperRuntimeKind::Application) {
        let exe = application_exe_path(install_dir, &project_file)?;
        if !db::application_approved(&state.db.lock(), wallpaper_id, &exe)? {
            let message = format!(
                "'{}' is a program wallpaper and {APPLICATION_NOT_APPROVED}. Choose it in TruongPaper to allow it.",
                item.title
            );
            let _ = app.emit(
                crate::desktop_host::EVENT_WALLPAPER_ERROR,
                crate::desktop_host::WallpaperErrorPayload {
                    monitor_id: monitor_id.to_string(),
                    wallpaper_id: Some(wallpaper_id.to_string()),
                    message: message.clone(),
                },
            );
            return Err(message);
        }
    }
    match kind {
        Ok(WallpaperRuntimeKind::Scene) => {
            let scene_file = if project_file.is_empty() {
                "scene.json".to_string()
            } else {
                project_file
            };
            let roots = vec![install_dir.to_path_buf(), core_assets_dir.clone()];
            let content_revision =
                tokio::task::spawn_blocking(move || crate::host::scene_content_revision(&roots))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
            activate()?;
            host.set_runtime(
                monitor_id,
                ActiveRuntime::Scene(SceneDescriptor {
                    install_dir: install_dir.to_path_buf(),
                    core_assets_dir,
                    scene_file,
                    content_revision,
                    user_properties_json: Value::Object(props).to_string(),
                }),
                adjustments,
                audio_reactive,
            );
            if !host.live_renderer_attached() {
                tracing::warn!(
                    "scene wallpaper '{}' selected but no desktop renderer is attached",
                    item.title
                );
            }
            Ok(())
        }
        Ok(k @ (WallpaperRuntimeKind::Web | WallpaperRuntimeKind::Video)) => {
            let (webview_kind, url, on_load) = if k == WallpaperRuntimeKind::Web {
                (
                    WebviewKind::Web,
                    truongpaper_renderer::web_wallpaper_url(&project_file),
                    // Volume is owned by the webview bridge (sound owner x display volume);
                    // the page starts silent.
                    web_properties_js(&props)?,
                )
            } else {
                // Starts muted; the webview bridge sets the real sound once the page loaded.
                let silent = UniversalAdjustments {
                    muted: true,
                    ..adjustments
                };
                let adj_json = serde_json::to_string(&silent).map_err(|e| e.to_string())?;
                (
                    WebviewKind::Video,
                    truongpaper_renderer::video_host_url(&project_file),
                    truongpaper_renderer::video_adjustments_js(&adj_json)?,
                )
            };
            let url = url.ok_or_else(|| {
                format!("'{}' has no valid entry file in project.json", item.title)
            })?;
            let preview_path = PathBuf::from(&item.preview_path);
            let preview_path = (cfg!(target_os = "macos")
                && preview_path.is_file()
                && crate::commands::library::is_strictly_within(&preview_path, install_dir))
            .then_some(preview_path);
            let vfs = Arc::new(vfs);
            wallpaper_webview::show(
                app,
                host,
                Arc::clone(&vfs),
                WebviewSpec {
                    monitor_id: monitor_id.to_string(),
                    kind: webview_kind,
                    wallpaper_id: wallpaper_id.to_string(),
                    url,
                    audio_reactive,
                    on_load_scripts: vec![on_load],
                },
                |label| {
                    activate()?;
                    host.set_active_vfs(wallpaper_id, vfs);
                    host.set_runtime(
                        monitor_id,
                        ActiveRuntime::Webview {
                            kind: webview_kind,
                            label,
                            preview_path,
                        },
                        adjustments,
                        audio_reactive,
                    );
                    Ok(())
                },
            )
            .await
        }
        #[cfg(target_os = "windows")]
        Ok(WallpaperRuntimeKind::Application) => {
            let exe = application_exe_path(install_dir, &project_file)?;
            let rect = live_monitors(app)
                .iter()
                .find(|m| m.id == monitor_id)
                .map(crate::host::application_rect)
                .ok_or_else(|| format!("Monitor '{monitor_id}' is not connected"))?;
            // Spawn first: a launch failure must not leave the monitor marked Application
            // with no process.
            let spawn_exe = exe.clone();
            let process = tokio::task::spawn_blocking(move || {
                truongpaper_platform::application::ApplicationWallpaperProcess::spawn(
                    &spawn_exe, rect,
                )
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("Could not start '{}': {e}", item.title))?;
            activate()?;
            host.set_runtime(
                monitor_id,
                ActiveRuntime::Application { exe_path: exe },
                adjustments,
                false,
            );
            host.set_application_process(monitor_id, process);
            crate::desktop_host::emit_loaded(app, monitor_id, Some(wallpaper_id.to_owned()));
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        Ok(WallpaperRuntimeKind::Application) => Err(format!(
            "'{}' is a Windows-only Application wallpaper",
            item.title
        )),
        Err(err) => Err(format!("Cannot play '{}': {err}", item.title)),
    }
}

/// Mounts a library wallpaper as the active `wpe://` VFS, persists `source` for the monitor,
/// starts its live runtime and emits `wallpaper://changed`.
pub(crate) async fn show_library_wallpaper(
    app: &AppHandle,
    state: &AppState,
    monitor_id: &str,
    wallpaper_id: &str,
    source: WallpaperSource,
) -> Result<(), String> {
    let _files = crate::commands::library::lock_wallpaper_changes(wallpaper_id).await;
    let row = {
        let conn = state.db.lock();
        db::get_wallpaper(&conn, wallpaper_id)?
    }
    .ok_or_else(|| format!("Wallpaper '{wallpaper_id}' is not in the library"))?;
    if !is_wallpaper_type_supported_on_this_os(&row.wallpaper_type) {
        return Err(format!(
            "'{}' is a Windows-only Application wallpaper",
            row.title
        ));
    }
    let kind = crate::host::runtime_kind_for(&row.wallpaper_type);
    let (default_fit, transition) = settings_modes(state);
    let core_fallback = state.core_assets_root().join("assets");
    let install_dir = PathBuf::from(&row.install_dir);
    let mount_dir = install_dir.clone();
    let (item, vfs, core_dir) = tokio::task::spawn_blocking(move || {
        let item = row.to_item(default_fit);
        let core_dir = truongpaper_steam::find_local_we_core_assets_dir().unwrap_or(core_fallback);
        let vfs = WeVirtualFileSystem::mount(mount_dir, core_dir.clone());
        (item, vfs, core_dir)
    })
    .await
    .map_err(|e| e.to_string())?;
    let item = item.ok_or_else(|| {
        format!("Wallpaper '{wallpaper_id}' has no readable project.json; re-sync the library")
    })?;
    #[cfg(target_os = "windows")]
    if kind == Ok(WallpaperRuntimeKind::Application) {
        let file = item
            .project_json
            .get("file")
            .and_then(Value::as_str)
            .unwrap_or_default();
        application_exe_path(&install_dir, file)?;
    }

    start_wallpaper_runtime(
        app,
        state,
        monitor_id,
        wallpaper_id,
        &source,
        kind,
        &item,
        &install_dir,
        core_dir,
        vfs,
    )
    .await?;
    crate::accent::wallpaper_applied(app, monitor_id, &item);
    let _ = app.emit(
        EVENT_WALLPAPER_CHANGED,
        WallpaperChangedPayload {
            monitor_id,
            source: &source,
            current_item: Some(&item),
            transition_used: transition.as_str(),
        },
    );
    Ok(())
}

/// Forwards changed user properties (`{ key: value }`) to the live Web pages and scenes of
/// `wallpaper_id`.
pub(crate) fn forward_properties(
    state: &AppState,
    wallpaper_id: &str,
    changed: &Map<String, Value>,
) {
    if changed.is_empty() {
        return;
    }
    let showing = state.host.monitors_showing(wallpaper_id);
    if showing.iter().any(|(_, rt)| {
        matches!(
            rt.active,
            ActiveRuntime::Webview {
                kind: WebviewKind::Web,
                ..
            }
        )
    }) {
        wallpaper_webview::remember_web_properties(wallpaper_id, changed);
        match web_properties_js(changed) {
            Ok(js) => wallpaper_webview::eval_for_wallpaper(wallpaper_id, WebviewKind::Web, &js),
            Err(err) => tracing::warn!("property update for {wallpaper_id}: {err}"),
        }
    }
    if showing.iter().any(|(_, rt)| rt.active.is_scene()) {
        let changed_json = Value::Object(changed.clone()).to_string();
        state.host.merge_scene_properties(wallpaper_id, changed);
        state.host.push_render_event(RenderEvent::SceneProperties {
            wallpaper_id: wallpaper_id.to_string(),
            changed_json,
        });
    }
}

/// Applies new adjustments to the renderer and the active pages of `wallpaper_id`.
pub(crate) fn forward_adjustments(
    state: &AppState,
    wallpaper_id: &str,
    adjustments: &UniversalAdjustments,
    transition: IpcTransitionType,
) {
    state.host.update_adjustments_for_wallpaper(
        wallpaper_id,
        *adjustments,
        adjustments.compositor_uniforms(transition),
    );
    // Web / Video sound (volume, mute, playback speed) is pushed by the webview bridge from the
    // host state updated above, so the sound owner and display volume rules always apply.
}

/// Updates the source assignment and fit mode for the photo about to be shown.
pub(crate) fn set_photo_host_source(
    state: &AppState,
    monitor_id: &str,
) -> Result<WallpaperSource, String> {
    let (default_fit, _) = settings_modes(state);
    let source = {
        let conn = state.db.lock();
        db::monitor_sources(&conn)?
            .remove(monitor_id)
            .unwrap_or_default()
    };
    let (transition, secs) = transition_for(state, &source);
    let uniforms = UniversalAdjustments {
        fit_mode: default_fit,
        ..Default::default()
    }
    .compositor_uniforms(transition);
    state
        .host
        .set_source(monitor_id, source.clone(), None, uniforms);
    state.host.set_transition_secs(monitor_id, secs);
    Ok(source)
}

/// A direct photo source, either restored or advanced by the scheduler.
pub(crate) async fn show_photo(
    app: &AppHandle,
    state: &AppState,
    photo: &PhotoServiceState,
    monitor_id: &str,
    draw_new: bool,
) -> Result<(), String> {
    show_photo_source(
        app,
        state,
        photo,
        monitor_id,
        draw_new,
        &WallpaperSource::PhotoApi,
    )
    .await
}

/// Keep the existing assignment until a replacement is ready. In particular a playlist
/// draw must not clear a visible photo while a network request is still in flight.
async fn show_photo_source(
    app: &AppHandle,
    state: &AppState,
    photo: &PhotoServiceState,
    monitor_id: &str,
    draw_new: bool,
    source: &WallpaperSource,
) -> Result<(), String> {
    let choice = watch_apply(monitor_id);
    let current = {
        let conn = state.db.lock();
        truongpaper_core::current_photo_by_monitor(&conn, &state.app_data_dir)
            .map_err(|e| e.to_string())?
            .remove(monitor_id)
            .flatten()
    }
    .filter(|item| Path::new(&item.file_path).is_file());
    let match_orientation = state.settings.lock().skip_mismatched_orientation;
    let should_draw = draw_new
        || current.as_ref().is_none_or(|item| {
            match_orientation
                && !crate::commands::photo::photo_matches_display(app, monitor_id, item)
        });
    if should_draw {
        match rotate_photo_for_locked_monitor(app, photo, monitor_id, draw_new, source).await {
            Ok(_) => return Ok(()),
            Err(_) if choice.has_changed().unwrap_or(true) => return Ok(()),
            Err(err) => {
                // A failed transition never changes a running non-photo wallpaper.
                if state.host.monitor(monitor_id).is_some_and(|rt| {
                    !matches!(rt.active, ActiveRuntime::None | ActiveRuntime::Photo { .. })
                }) {
                    return Err(err);
                }
                tracing::debug!("no new photo for {monitor_id}: {err}");
            }
        }
    }

    // A failed launch draw can still restore the last visible photo, including when
    // the user has since disabled the last album. Hide must win over a slow decode.
    let _rotation = photo.rotation_mutex.lock().await;
    if let Some(item) = current {
        let path = PathBuf::from(&item.file_path);
        let on_screen = state.host.monitor(monitor_id).is_some_and(|rt| {
            rt.active
                == ActiveRuntime::Photo {
                    path: Some(path.clone()),
                }
        });
        let decoded = if on_screen {
            None
        } else {
            crate::commands::photo::decode_for_desktop(&state.host, &path).await
        };
        if choice.has_changed().unwrap_or(true) {
            return Ok(());
        }
        let restored = {
            let mut conn = state.db.lock();
            let tx = conn.transaction().map_err(|e| e.to_string())?;
            let valid = truongpaper_core::current_photo_by_monitor(&tx, &state.app_data_dir)
                .map_err(|e| e.to_string())?
                .get(monitor_id)
                .and_then(Option::as_ref)
                .is_some_and(|saved| saved.id == item.id)
                && path.is_file()
                && (on_screen || !state.host.live_renderer_attached() || decoded.is_some());
            if valid {
                persist_source(&tx, monitor_id, source, None)?;
                truongpaper_core::assign_photo_to_monitor(&tx, monitor_id, &item.id)
                    .map_err(|e| e.to_string())?;
                tx.commit().map_err(|e| e.to_string())?;
            }
            valid
        };
        if restored {
            let source = set_photo_host_source(state, monitor_id)?;
            crate::commands::photo::set_host_caption(app, state, &item);
            if !on_screen {
                crate::accent::photo_shown(app, monitor_id, &path, decoded.as_deref());
                state.host.set_photo(monitor_id, path, decoded);
            }
            let _ = app.emit(
                EVENT_WALLPAPER_CHANGED,
                WallpaperChangedPayload {
                    monitor_id,
                    source: &source,
                    current_item: Some(&item),
                    transition_used: settings_modes(state).1.as_str(),
                },
            );
            return Ok(());
        }
    }
    if choice.has_changed().unwrap_or(true) {
        return Ok(());
    }
    {
        let mut conn = state.db.lock();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        persist_source(&tx, monitor_id, source, None)?;
        tx.execute(
            "UPDATE monitor_assignments SET current_photo_id = NULL WHERE monitor_id = ?1",
            [monitor_id],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
    }
    let source = set_photo_host_source(state, monitor_id)?;
    state.host.set_runtime(
        monitor_id,
        ActiveRuntime::Photo { path: None },
        Default::default(),
        false,
    );
    crate::commands::photo::retry_empty_displays_later(app);
    let _ = app.emit(
        EVENT_WALLPAPER_CHANGED,
        WallpaperChangedPayload::<truongpaper_photo_api::PhotoItem> {
            monitor_id,
            source: &source,
            current_item: None,
            transition_used: settings_modes(state).1.as_str(),
        },
    );
    Ok(())
}

/// An edit or deletion may have won the race while a file was loading. Check
/// playlist membership under the same SQLite lock as the assignment.
pub(crate) fn persist_source(
    conn: &rusqlite::Connection,
    monitor_id: &str,
    source: &WallpaperSource,
    wallpaper_id: Option<&str>,
) -> Result<(), String> {
    if let WallpaperSource::Playlist { playlist_id } = source {
        let item = wallpaper_id.map_or(PlaylistItem::PhotoApiDraw, |id| PlaylistItem::Workshop {
            wallpaper_id: id.to_owned(),
        });
        let available = db::get_playlist(conn, playlist_id)?.is_some_and(|p| {
            crate::scheduler::playlist_item_allowed(p.mode, &item) && p.items.contains(&item)
        });
        if !available {
            return Err("The playlist changed.".into());
        }
    }
    db::set_monitor_source(conn, monitor_id, source)
}

/// An item being removed is never a valid rollback destination.
pub(crate) async fn fall_back_after_removal(
    app: &AppHandle,
    state: &AppState,
    photo: &PhotoServiceState,
    monitor_id: &str,
) -> Result<(), String> {
    if show_photo(app, state, photo, monitor_id, false)
        .await
        .is_ok()
        && state
            .host
            .monitor(monitor_id)
            .is_some_and(|rt| matches!(rt.active, ActiveRuntime::Photo { path: Some(_) }))
    {
        return Ok(());
    }
    show_no_wallpaper(app, state, monitor_id)
}

/// Index of the playlist item `monitor_apply_wallpaper` shows first (the first item allowed by
/// the playlist mode).
pub fn first_playlist_index(playlist: &Playlist) -> Option<usize> {
    playlist
        .items
        .iter()
        .position(|item| crate::scheduler::playlist_item_allowed(playlist.mode, item))
}

/// Shows `item` of a playlist on `monitor_id` (the persisted source stays the playlist).
pub(crate) async fn show_playlist_item(
    app: &AppHandle,
    state: &AppState,
    photo: &PhotoServiceState,
    monitor_id: &str,
    playlist_id: &str,
    item: &PlaylistItem,
    draw_new_photo: bool,
) -> Result<(), String> {
    let source = WallpaperSource::Playlist {
        playlist_id: playlist_id.to_string(),
    };
    match item {
        PlaylistItem::Workshop { wallpaper_id } => {
            show_library_wallpaper(app, state, monitor_id, wallpaper_id, source).await
        }
        PlaylistItem::PhotoApiDraw => {
            show_photo_source(app, state, photo, monitor_id, draw_new_photo, &source).await
        }
    }
}

/// Stops whatever `monitor_id` shows and hands the display back to the system wallpaper: the
/// render thread hides its desktop surface there and Web/Video windows and Application
/// processes close.
pub(crate) fn show_no_wallpaper(
    app: &AppHandle,
    state: &AppState,
    monitor_id: &str,
) -> Result<(), String> {
    let source = WallpaperSource::None;
    {
        let conn = state.db.lock();
        db::set_monitor_source(&conn, monitor_id, &source)?;
    }
    state.host.set_source(
        monitor_id,
        source.clone(),
        None,
        UniversalAdjustments::default().compositor_uniforms(IpcTransitionType::Crossfade),
    );
    state.host.set_runtime(
        monitor_id,
        ActiveRuntime::None,
        UniversalAdjustments::default(),
        false,
    );
    let _ = app.emit(
        EVENT_WALLPAPER_CHANGED,
        WallpaperChangedPayload::<truongpaper_photo_api::PhotoItem> {
            monitor_id,
            source: &source,
            current_item: None,
            transition_used: IpcTransitionType::Crossfade.as_str(),
        },
    );
    Ok(())
}

/// Applies `source` to a monitor (the body of `monitor_apply_wallpaper`, also used by the
/// rotation scheduler to restore persisted sources on launch).
pub(crate) async fn apply_source(
    app: &AppHandle,
    state: &AppState,
    photo: &PhotoServiceState,
    monitor_id: &str,
    source: &WallpaperSource,
) -> Result<(), String> {
    match source {
        WallpaperSource::PhotoApi => show_photo(app, state, photo, monitor_id, false).await,
        WallpaperSource::Workshop { wallpaper_id } => {
            show_library_wallpaper(app, state, monitor_id, wallpaper_id, source.clone()).await
        }
        WallpaperSource::None => {
            show_no_wallpaper(app, state, monitor_id)?;
            Ok(())
        }
        WallpaperSource::Playlist { playlist_id } => {
            let playlist = db::get_playlist(&state.db.lock(), playlist_id)?
                .ok_or_else(|| format!("Playlist '{playlist_id}' not found"))?;
            let available = first_playable_item(&state.db, &playlist)?.map(|(index, _)| index);
            if playlist.items.is_empty() {
                return Err(format!("Playlist '{}' has no items", playlist.name));
            }
            let index = available.ok_or_else(|| {
                format!(
                    "Playlist '{}' has no items allowed by its mode that are still in the library",
                    playlist.name
                )
            })?;
            show_playlist_item(
                app,
                state,
                photo,
                monitor_id,
                playlist_id,
                &playlist.items[index],
                false,
            )
            .await?;
            if first_playlist_index(&playlist) != Some(index) {
                // A disconnected project was skipped even during launch restore.
                crate::scheduler::note_manual_rotation(Some(monitor_id), true);
            }
            Ok(())
        }
    }
}

#[tauri::command]
pub async fn monitors_list(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<MonitorInfo>, String> {
    let sources = {
        let conn = state.db.lock();
        db::monitor_sources(&conn)?
    };
    Ok(live_monitors(&app)
        .into_iter()
        .map(|m| {
            let shown = state.host.route_apply(&m.id, true);
            let runtime = state.host.monitor(&shown).filter(|rt| {
                rt.generation != 0
                    || (rt.load_error.is_some() && sources.get(&shown) == Some(&rt.source))
            });
            let volume = state.host.monitor_volume(&m.id);
            MonitorInfo {
                active_source: runtime
                    .as_ref()
                    .map(|rt| rt.source.clone())
                    .or_else(|| sources.get(&shown).cloned())
                    .unwrap_or_default(),
                // A span has one error card and one retry target, but each display
                // still has its own automatic pause policy.
                load_error: runtime
                    .as_ref()
                    .filter(|_| shown == m.id)
                    .and_then(|rt| rt.load_error.clone()),
                policy_state: state.host.monitor_policy(&m.id).as_str().to_owned(),
                active_wallpaper_id: runtime.and_then(|rt| rt.wallpaper_id),
                is_portrait: m.is_portrait(),
                user_paused: state.host.user_paused(&m.id),
                monitor_id: m.id,
                name: m.name,
                width: m.width,
                height: m.height,
                scale_factor: m.scale_factor,
                refresh_rate_hz: DEFAULT_REFRESH_RATE_HZ,
                is_primary: m.is_primary,
                volume: Some(volume),
            }
        })
        .collect())
}

/// Whether this entry can play here and, if so, whether it uses the shared GPU
/// canvas. Retain offline and platform-specific references for the next sync.
pub(crate) fn playlist_item_span(
    database: &parking_lot::Mutex<rusqlite::Connection>,
    item: &PlaylistItem,
) -> Result<Option<bool>, String> {
    let PlaylistItem::Workshop { wallpaper_id } = item else {
        return Ok(Some(true));
    };
    let row = db::get_wallpaper(&database.lock(), wallpaper_id)?;
    let Some(row) = row else { return Ok(None) };
    if !matches!(
        row.wallpaper_type.as_str(),
        "scene" | "video" | "web" | "application"
    ) || !is_wallpaper_type_supported_on_this_os(&row.wallpaper_type)
        || !Path::new(&row.install_dir).join("project.json").is_file()
    {
        return Ok(None);
    }
    Ok(Some(row.wallpaper_type == "scene"))
}

pub(crate) fn first_playable_item(
    database: &parking_lot::Mutex<rusqlite::Connection>,
    playlist: &Playlist,
) -> Result<Option<(usize, bool)>, String> {
    for (index, item) in playlist.items.iter().enumerate() {
        if crate::scheduler::playlist_item_allowed(playlist.mode, item) {
            if let Some(span) = playlist_item_span(database, item)? {
                return Ok(Some((index, span)));
            }
        }
    }
    Ok(None)
}

/// Only GPU content is shared. Resolve its destination before the lock, history write
/// and renderer activation so every step uses the same monitor.
fn uses_span(state: &AppState, source: &WallpaperSource) -> Result<bool, String> {
    match source {
        WallpaperSource::PhotoApi => Ok(true),
        WallpaperSource::None => Ok(false),
        WallpaperSource::Workshop { wallpaper_id } => {
            Ok(db::get_wallpaper(&state.db.lock(), wallpaper_id)?
                .is_some_and(|row| row.wallpaper_type == "scene"))
        }
        WallpaperSource::Playlist { playlist_id } => {
            let playlist = db::get_playlist(&state.db.lock(), playlist_id)?;
            let Some(playlist) = playlist else {
                return Ok(false);
            };
            Ok(first_playable_item(&state.db, &playlist)?.is_some_and(|(_, span)| span))
        }
    }
}

#[tauri::command]
pub async fn monitor_apply_wallpaper(
    app: AppHandle,
    state: State<'_, AppState>,
    photo: State<'_, PhotoServiceState>,
    monitor_id: String,
    source: WallpaperSource,
    retry_wallpaper_id: Option<String>,
) -> Result<(), String> {
    validate_monitor_id(&monitor_id)?;
    // A retry follows the runtime that failed. The first playlist entry may
    // have a different span policy (for example, a scene before a video).
    let retry = retry_wallpaper_id.filter(|_| matches!(source, WallpaperSource::Playlist { .. }));
    let spanning =
        state.host.span_source_id().is_some() && (retry.is_some() || uses_span(&state, &source)?);
    let monitor_id = state.host.route_apply(&monitor_id, spanning);
    // A stale error card cannot cancel an already queued Next, Stop or
    // source change. A retry only reloads the item if it still owns the display.
    let ticket = if retry.is_some() {
        *watch_apply(&monitor_id).borrow()
    } else {
        take_apply_ticket(&monitor_id)
    };
    {
        let _apply = lock_monitor_apply(&monitor_id).await;
        // A newer click arrived while this one waited behind a slower apply.
        if !is_latest_apply(&monitor_id, ticket) {
            return Ok(());
        }
        if let Some(id) = retry {
            // Recheck under the display lock. A slow retry must not undo a
            // newer Next or switch. persist_source also checks membership.
            if !state
                .host
                .monitor(&monitor_id)
                .is_some_and(|rt| rt.source == source && rt.wallpaper_id.as_ref() == Some(&id))
            {
                return Err("The playlist item has already changed.".into());
            }
            show_library_wallpaper(&app, &state, &monitor_id, &id, source).await?;
        } else {
            apply_source(&app, &state, &photo, &monitor_id, &source).await?;
        }
        if !is_latest_apply(&monitor_id, ticket) {
            return Ok(());
        }
        crate::controls::record_display_choice(&state.db.lock(), &state.host, &monitor_id);
    }
    // The scheduler restarts this monitor's timer (and playlist position) from now.
    crate::scheduler::note_manual_rotation(Some(&monitor_id), true);
    Ok(())
}

#[tauri::command]
pub async fn monitor_update_property(
    app: AppHandle,
    state: State<'_, AppState>,
    wallpaper_id: String,
    prop_key: String,
    prop_value: Value,
) -> Result<(), String> {
    validate_property_update(&prop_key, &prop_value)?;
    {
        let conn = state.db.lock();
        db::set_user_property(&conn, &wallpaper_id, &prop_key, &prop_value)?;
    }
    let key = prop_key.trim().to_string();
    let scheme = key == crate::accent::SCHEME_COLOR_KEY;
    let mut changed = Map::new();
    changed.insert(key, prop_value);
    forward_properties(&state, &wallpaper_id, &changed);
    if scheme {
        crate::accent::refresh(&app);
    }
    Ok(())
}

#[tauri::command]
pub async fn monitor_update_adjustments(
    state: State<'_, AppState>,
    wallpaper_id: String,
    adjustments: UniversalAdjustments,
) -> Result<(), String> {
    let adjustments = adjustments.sanitized();
    {
        let conn = state.db.lock();
        db::set_adjustments(&conn, &wallpaper_id, &adjustments)?;
    }
    let (_, transition) = settings_modes(&state);
    forward_adjustments(&state, &wallpaper_id, &adjustments, transition);
    Ok(())
}

#[tauri::command]
pub async fn playback_set_paused(
    app: AppHandle,
    state: State<'_, AppState>,
    monitor_id: Option<String>,
    paused: bool,
) -> Result<(), String> {
    apply_user_pause(&app, &state, monitor_id, paused)
}

/// Sets the user pause of one display (`Some`) or all displays (`None`), persists it and emits
/// `playback://pause-changed`. Shared by the IPC command, the tray menu and the global hotkey.
/// Unknown display ids are rejected.
pub(crate) fn apply_user_pause(
    app: &AppHandle,
    state: &AppState,
    monitor_id: Option<String>,
    paused: bool,
) -> Result<(), String> {
    if let Some(id) = &monitor_id {
        validate_monitor_id(id)?;
        ensure_live_monitor(app, id)?;
    }
    state.host.set_user_paused(monitor_id.as_deref(), paused);
    if let Err(err) =
        crate::controls::persist_pause(&state.db.lock(), monitor_id.as_deref(), paused)
    {
        tracing::warn!("cannot persist the pause state: {err}");
    }
    let _ = app.emit(
        EVENT_PLAYBACK_PAUSE_CHANGED,
        PlaybackPauseChanged { monitor_id, paused },
    );
    Ok(())
}

fn ensure_live_monitor(app: &AppHandle, monitor_id: &str) -> Result<(), String> {
    if live_monitors(app).iter().any(|m| m.id == monitor_id) {
        Ok(())
    } else {
        Err(format!("Monitor '{monitor_id}' is not connected"))
    }
}

/// Per-display output volume `0..=1`; the played volume is the wallpaper's volume times this.
#[tauri::command]
pub async fn monitor_set_volume(
    app: AppHandle,
    state: State<'_, AppState>,
    monitor_id: String,
    volume: f32,
) -> Result<(), String> {
    validate_monitor_id(&monitor_id)?;
    let volume = crate::controls::validate_volume(volume)?;
    ensure_live_monitor(&app, &monitor_id)?;
    state.host.set_monitor_volume(&monitor_id, volume);
    crate::controls::persist_monitor_volume(&state.db.lock(), &monitor_id, volume)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_newest_queued_apply_runs() {
        let first = take_apply_ticket("TEST-APPLY");
        let mut watch = watch_apply("TEST-APPLY");
        assert!(!watch.has_changed().unwrap());
        let second = take_apply_ticket("TEST-APPLY");
        assert!(watch.has_changed().unwrap());
        assert_eq!(*watch.borrow_and_update(), second);
        assert!(!is_latest_apply("TEST-APPLY", first));
        assert!(is_latest_apply("TEST-APPLY", second));
        assert!(!is_latest_apply("TEST-OTHER", 0));
    }

    #[test]
    fn offline_playlists_skip_a_missing_project_and_a_deleted_source_cannot_be_restored() {
        let conn = parking_lot::Mutex::new(crate::state::test_db());
        conn.lock().execute(
            "INSERT INTO wallpaper_configs (wallpaper_id, title, wallpaper_type, install_dir, updated_at)
             VALUES ('offline', 'T', 'web', 'missing-linked-test-folder', 1)", [],
        ).unwrap();
        let playlist = db::save_playlist(
            &conn.lock(),
            Playlist {
                playlist_id: "mixed".into(),
                name: "Mixed".into(),
                mode: crate::models::PlaylistMode::Mixed,
                interval_seconds: 0,
                items: vec![
                    PlaylistItem::Workshop {
                        wallpaper_id: "offline".into(),
                    },
                    PlaylistItem::PhotoApiDraw,
                ],
                transition: None,
            },
        )
        .unwrap();
        assert_eq!(
            first_playable_item(&conn, &playlist).unwrap(),
            Some((1, true))
        );
        let source = WallpaperSource::Playlist {
            playlist_id: playlist.playlist_id.clone(),
        };
        assert!(persist_source(&conn.lock(), "m", &source, Some("removed")).is_err());
        persist_source(&conn.lock(), "m", &source, None).unwrap();
        db::delete_playlist(&conn.lock(), &playlist.playlist_id).unwrap();
        assert!(persist_source(&conn.lock(), "m", &source, None).is_err());
        assert_eq!(
            db::monitor_sources(&conn.lock()).unwrap()["m"],
            WallpaperSource::PhotoApi
        );
        assert!(db::get_wallpaper(&conn.lock(), "offline")
            .unwrap()
            .is_some());
    }

    #[test]
    fn matching_display_names_do_not_reassign_a_remaining_panel() {
        let names = [Some("Studio".into()), Some("Studio".into())];
        let ids = [Some("MAC-a".into()), Some("MAC-b".into())];
        assert_eq!(
            panel_id_candidates(&names, &ids),
            vec![
                ("Studio".into(), "MAC-a".into()),
                ("Studio".into(), "MAC-b".into())
            ]
        );
        assert_eq!(assign_monitor_ids(&ids[1..]), ["MAC-b"]);
        let reversed = [ids[1].clone(), ids[0].clone()];
        assert_eq!(assign_monitor_ids(&reversed), ["MAC-b", "MAC-a"]);
        assert!(panel_id_candidates(&names, &names).is_empty());
        assert!(panel_id_candidates(&[None, None], &ids).is_empty());
        assert!(panel_id_candidates(&names, &[ids[0].clone(), ids[0].clone()]).is_empty());
    }

    #[test]
    fn monitor_ids_are_unique_and_named() {
        let ids = assign_monitor_ids(&[
            Some("LG UltraFine".into()),
            None,
            Some("LG UltraFine".into()),
            Some("  ".into()),
            Some("\\\\.\\DISPLAY1".into()),
        ]);
        assert_eq!(
            ids,
            vec![
                "LG UltraFine".to_string(),
                "DISPLAY-2".into(),
                "LG UltraFine #2".into(),
                "DISPLAY-4".into(),
                "\\\\.\\DISPLAY1".into(),
            ]
        );
    }

    #[test]
    fn logical_rect_and_orientation() {
        let m = LiveMonitor {
            id: "A".into(),
            name: "A".into(),
            width: 2880,
            height: 5120,
            x: -2880,
            y: 0,
            scale_factor: 2.0,
            is_primary: false,
        };
        assert!(m.is_portrait());
        assert_eq!(m.logical_rect(), (-1440.0, 0.0, 1440.0, 2560.0));
    }

    #[test]
    fn monitor_id_validation() {
        assert!(validate_monitor_id("DISPLAY-1").is_ok());
        assert!(validate_monitor_id(" ").is_err());
        assert!(validate_monitor_id(&"x".repeat(300)).is_err());
    }

    #[test]
    fn effective_properties_overlay_user_values_on_project_defaults() {
        let project = serde_json::json!({
            "file": "index.html",
            "general": { "properties": {
                "speed": { "type": "slider", "value": 5 },
                "tint": { "type": "color", "value": "1 0 0" },
                "label": { "type": "text" }
            }}
        });
        let mut user = Map::new();
        user.insert("speed".into(), serde_json::json!(8));
        user.insert("extra".into(), serde_json::json!(true));
        let props = effective_user_properties(&project, &user);
        assert_eq!(props.get("speed"), Some(&serde_json::json!(8)));
        assert_eq!(props.get("tint"), Some(&serde_json::json!("1 0 0")));
        assert_eq!(props.get("extra"), Some(&serde_json::json!(true)));
        assert!(!props.contains_key("label"));
        assert!(effective_user_properties(&serde_json::json!({}), &Map::new()).is_empty());

        let js = web_properties_js(&props).unwrap();
        assert!(js.starts_with("window.__truongpaper_dispatch_properties({"));
        assert!(js.contains("\"speed\":{\"value\":8}"));
        assert!(js.ends_with(", null);"));
        // Script text in values is escaped, never injected.
        let mut evil = Map::new();
        evil.insert("x".into(), serde_json::json!("</script><script>alert(1)"));
        assert!(!web_properties_js(&evil).unwrap().contains("</script>"));
    }

    #[test]
    fn application_exe_must_stay_inside_the_install_dir() {
        let root = std::env::temp_dir().join(format!("truongpaper-app-exe-{}", std::process::id()));
        let install = root.join("wallpaper");
        std::fs::create_dir_all(install.join("bin")).unwrap();
        std::fs::write(install.join("bin/app.exe"), b"MZ").unwrap();
        std::fs::write(root.join("outside.exe"), b"MZ").unwrap();
        assert_eq!(
            application_exe_path(&install, "bin/app.exe").unwrap(),
            install.join("bin/app.exe")
        );
        assert!(application_exe_path(&install, "../outside.exe").is_err());
        assert!(application_exe_path(&install, "missing.exe").is_err());
        assert!(
            application_exe_path(&install, "bin").is_err(),
            "directories are rejected"
        );
        assert!(application_exe_path(&install, "  ").is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
