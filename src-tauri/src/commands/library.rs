//! Wallpaper library & preset commands: `library_list_wallpapers`, `library_delete_wallpaper`,
//! `wallpaper_save_preset`, `wallpaper_apply_preset`.

use crate::db::{self, WallpaperRow};
use crate::models::{IpcFitMode, IpcTransitionType, WallpaperItem, WallpaperPreset};
use crate::state::AppState;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tauri::{AppHandle, Manager, State};

/// Parsed `project.json` per wallpaper folder, validated by the file's mtime and size, so
/// `library_list_wallpapers` stops re-reading and re-parsing every file on each call. Entries
/// are dropped explicitly on import, delete and download; the stat key also catches
/// edits made outside the app (Steam updates, the Workshop watcher).
#[derive(Default)]
pub struct LibraryCache {
    projects: Mutex<HashMap<PathBuf, CachedProject>>,
    /// Preview files already granted to the asset protocol scope.
    allowed_previews: Mutex<HashSet<PathBuf>>,
}

struct CachedProject {
    modified: Option<SystemTime>,
    len: u64,
    value: Value,
}

impl LibraryCache {
    /// Parsed `project.json` of `install_dir`, from the cache while the file is unchanged.
    pub fn project_json(&self, install_dir: &Path) -> Option<Value> {
        let path = install_dir.join("project.json");
        let meta = std::fs::metadata(&path).ok()?;
        let (modified, len) = (meta.modified().ok(), meta.len());
        if let Some(hit) = self.projects.lock().get(install_dir) {
            if hit.modified == modified && hit.len == len {
                return Some(hit.value.clone());
            }
        }
        let value = db::read_project_json(install_dir)?;
        self.projects.lock().insert(
            install_dir.to_path_buf(),
            CachedProject {
                modified,
                len,
                value: value.clone(),
            },
        );
        Some(value)
    }

    /// Forgets one wallpaper folder (import, delete, download).
    pub fn invalidate(&self, install_dir: &Path) {
        self.projects.lock().remove(install_dir);
    }

    /// Drops entries of folders that are no longer in the library.
    fn retain_dirs(&self, keep: &HashSet<&str>) {
        self.projects
            .lock()
            .retain(|dir, _| dir.to_str().is_some_and(|d| keep.contains(d)));
    }

    /// `true` the first time `preview` is seen, so scope grants happen once per file.
    fn mark_preview_allowed(&self, preview: &Path) -> bool {
        self.allowed_previews.lock().insert(preview.to_path_buf())
    }

    fn forget_preview(&self, preview: &Path) {
        self.allowed_previews.lock().remove(preview);
    }

    /// Same as `WallpaperRow::to_item`, with a cached `project.json`.
    pub fn item(&self, row: &WallpaperRow, default_fit: IpcFitMode) -> Option<WallpaperItem> {
        let project_json = self.project_json(Path::new(&row.install_dir))?;
        Some(WallpaperItem {
            wallpaper_id: row.wallpaper_id.clone(),
            workshop_id: row.workshop_id.clone(),
            title: row.title.clone(),
            wallpaper_type: row.wallpaper_type.clone(),
            preview_path: row.preview_path.clone().unwrap_or_default(),
            install_dir: row.install_dir.clone(),
            bytes: row.bytes,
            audio_reactive: row.audio_reactive,
            windows_only: !truongpaper_platform::is_wallpaper_type_supported_on_this_os(
                &row.wallpaper_type,
            ),
            project_json,
            user_properties: row.user_properties(),
            adjustments: row.adjustments(default_fit),
            is_favorite: row.is_favorite,
        })
    }
}

pub(super) fn default_fit(state: &AppState) -> IpcFitMode {
    IpcFitMode::from_setting(&state.settings.lock().default_fit_mode)
}

/// Lists library rows whose folder still has a readable `project.json`.
pub async fn list_items(state: &AppState) -> Result<Vec<WallpaperItem>, String> {
    let rows = {
        let conn = state.db.lock();
        db::list_wallpapers(&conn)?
    };
    let fit = default_fit(state);
    let cache = state.library.clone();
    tokio::task::spawn_blocking(move || {
        let keep: HashSet<&str> = rows.iter().map(|r| r.install_dir.as_str()).collect();
        cache.retain_dirs(&keep);
        rows.iter().filter_map(|r| cache.item(r, fit)).collect()
    })
    .await
    .map_err(|e| e.to_string())
}

/// `<app_data>/wallpapers/local`: copies made by `library_import_local`.
pub fn local_dir(state: &AppState) -> PathBuf {
    state.app_data_dir.join("wallpapers").join("local")
}

/// Stores an imported item. It has no Workshop id, so `workshop_id` stays NULL.
pub fn upsert_local(
    conn: &rusqlite::Connection,
    item: &truongpaper_steam::local_sync::DiscoveredWorkshopWallpaper,
) -> Result<(), String> {
    db::upsert_discovered(conn, item)?;
    conn.execute(
        "UPDATE wallpaper_configs SET workshop_id = NULL WHERE wallpaper_id = ?1",
        [&item.wallpaper_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// `true` when `child` resolves to a path strictly inside `parent` (symlinks resolved).
pub fn is_strictly_within(child: &Path, parent: &Path) -> bool {
    match (child.canonicalize(), parent.canonicalize()) {
        (Ok(c), Ok(p)) => c != p && c.starts_with(&p),
        _ => false,
    }
}

/// `true` when `child` resolves (symlinks resolved) to an immediate subfolder of `parent`.
pub fn is_direct_child(child: &Path, parent: &Path) -> bool {
    match (child.canonicalize(), parent.canonicalize()) {
        (Ok(c), Ok(p)) => c.parent() == Some(p.as_path()),
        _ => false,
    }
}

#[tauri::command]
pub async fn library_list_wallpapers(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<WallpaperItem>, String> {
    let items = list_items(&state).await?;
    allow_previews(&app, &state, &items);
    Ok(items)
}

pub(super) fn allow_previews(app: &AppHandle, state: &AppState, items: &[WallpaperItem]) {
    let scope = app.asset_protocol_scope();
    for item in items {
        let preview = Path::new(&item.preview_path);
        // Local Steam installs live outside app data. Grant only a real preview image
        // within its wallpaper directory, never the whole Steam library or a symlink escape.
        if state.library.mark_preview_allowed(preview)
            && preview.is_file()
            && is_strictly_within(preview, Path::new(&item.install_dir))
        {
            if let Err(err) = scope.allow_file(preview) {
                tracing::warn!(
                    "cannot allow wallpaper preview {}: {err}",
                    preview.display()
                );
            }
        }
    }
}

/// Local imports in progress, so an automatic update waits for them.
static IMPORTS_RUNNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(super) struct ImportRunning;
impl ImportRunning {
    pub(super) fn start() -> Self {
        IMPORTS_RUNNING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}
impl Drop for ImportRunning {
    fn drop(&mut self) {
        IMPORTS_RUNNING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(crate) fn imports_running() -> bool {
    IMPORTS_RUNNING.load(std::sync::atomic::Ordering::SeqCst) > 0
}

/// Copies a Wallpaper Engine item folder (with `project.json`) or a video file
/// (.mp4/.webm/.mov/.mkv) into the app's local library and returns the new item (`local:<slug>`).
#[tauri::command]
pub async fn library_import_local(
    state: State<'_, AppState>,
    path: String,
) -> Result<WallpaperItem, String> {
    let _running = ImportRunning::start();
    let root = local_dir(&state);
    let source = PathBuf::from(path);
    let found = tokio::task::spawn_blocking(move || {
        truongpaper_steam::local_import::import_local(&source, &root)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    let fit = default_fit(&state);
    let row = {
        let conn = state.db.lock();
        upsert_local(&conn, &found)?;
        db::get_wallpaper(&conn, &found.wallpaper_id)?
    };
    state.library.invalidate(Path::new(&found.install_dir));
    row.and_then(|r| state.library.item(&r, fit))
        .ok_or_else(|| "The imported wallpaper could not be read".to_string())
}

/// Removes the wallpaper from the library. Files are deleted only for items TruongPaper
/// downloaded or imported itself (`<app_data>/wallpapers/workshop/<id>` or a direct child of
/// `<app_data>/wallpapers/local`); folders owned by a local Steam install are left for Steam.
#[tauri::command]
pub async fn library_delete_wallpaper(
    app: AppHandle,
    state: State<'_, AppState>,
    wallpaper_id: String,
) -> Result<(), String> {
    let row = {
        let conn = state.db.lock();
        db::get_wallpaper(&conn, &wallpaper_id)?
    }
    .ok_or_else(|| format!("Wallpaper '{wallpaper_id}' is not in the library"))?;
    // Displays whose playlist is showing it go back to that playlist afterwards; switching off
    // saves photos as their source.
    let saved = db::monitor_sources(&state.db.lock()).unwrap_or_default();
    let playlists: Vec<(String, crate::models::WallpaperSource)> = state
        .host
        .monitors_showing(&wallpaper_id)
        .into_iter()
        .filter_map(|(id, _)| match saved.get(&id) {
            Some(source @ crate::models::WallpaperSource::Playlist { .. }) => {
                Some((id, source.clone()))
            }
            _ => None,
        })
        .collect();
    let switched = switch_monitors_off(&app, &state, &wallpaper_id).await;
    state.host.unmount_if(&wallpaper_id);

    let install_dir = PathBuf::from(&row.install_dir);
    let workshop_root = state.workshop_dir();
    let local_root = local_dir(&state);
    // The render thread releases the scene (and its mmap of scene.pkg) a moment after the
    // monitor switched; give it that moment before the first attempt.
    let first_delay = if switched {
        DELETE_SETTLE
    } else {
        Duration::ZERO
    };
    let dir = install_dir.clone();
    // Files go first: the row stays when they can't be deleted, so the user can try again.
    let deleted = tokio::task::spawn_blocking(move || {
        if is_strictly_within(&dir, &workshop_root) || is_direct_child(&dir, &local_root) {
            std::thread::sleep(first_delay);
            remove_dir_all_with_retry(&dir, DELETE_RETRY_DELAYS, |p| std::fs::remove_dir_all(p))
                .map_err(|e| format!("Deleting the wallpaper's files failed: {e}"))
        } else {
            Ok(())
        }
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|result| result)
    .and_then(|()| db::delete_wallpaper(&state.db.lock(), &wallpaper_id).map(|_| ()));

    if deleted.is_ok() {
        crate::scheduler::invalidate_playlist_cache();
        state.library.invalidate(&install_dir);
        if let Some(preview) = &row.preview_path {
            state.library.forget_preview(Path::new(preview));
        }
        crate::wallpaper_preview::remove_cached(&state.layout.cache, &wallpaper_id);
    }

    if let Some(photo) = app.try_state::<crate::commands::photo::PhotoServiceState>() {
        for (monitor_id, source) in &playlists {
            let _apply = crate::commands::monitor::lock_monitor_apply(monitor_id).await;
            if let Err(err) =
                crate::commands::monitor::apply_source(&app, &state, &photo, monitor_id, source)
                    .await
            {
                tracing::warn!("could not return {monitor_id} to its playlist: {err}");
            }
        }
    }
    deleted
}

/// Time the render thread gets to drop a scene after its monitor switched away.
const DELETE_SETTLE: Duration = Duration::from_millis(250);
/// Waits between deletion attempts: Windows reports a sharing violation while the renderer or
/// a webview still holds a file of the wallpaper.
const DELETE_RETRY_DELAYS: &[Duration] = &[
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
];

/// Before an install replaces `wallpaper_id`'s folder: switches every monitor showing it to
/// photos and unmounts its files, then waits for the renderer to let go. Windows refuses to
/// rename a folder while a file inside it is open or memory-mapped. Returns the monitors to
/// give the wallpaper back to with [`reapply_wallpaper`].
pub(crate) async fn release_wallpaper_files(
    app: &AppHandle,
    state: &AppState,
    wallpaper_id: &str,
) -> Vec<(String, crate::models::WallpaperSource)> {
    // Each monitor's saved source (the wallpaper itself, or a playlist that is showing it).
    let saved = db::monitor_sources(&state.db.lock()).unwrap_or_default();
    let monitors: Vec<(String, crate::models::WallpaperSource)> = state
        .host
        .monitors_showing(wallpaper_id)
        .into_iter()
        .map(|(id, _)| {
            let source = saved.get(&id).cloned().unwrap_or_else(|| {
                crate::models::WallpaperSource::Workshop {
                    wallpaper_id: wallpaper_id.to_string(),
                }
            });
            (id, source)
        })
        .collect();
    let switched = switch_monitors_off(app, state, wallpaper_id).await;
    state.host.unmount_if(wallpaper_id);
    if switched {
        tokio::time::sleep(DELETE_SETTLE).await;
    }
    monitors
}

/// Gives each monitor its saved source back after [`release_wallpaper_files`].
pub(crate) async fn reapply_wallpaper(
    app: &AppHandle,
    state: &AppState,
    wallpaper_id: &str,
    monitors: &[(String, crate::models::WallpaperSource)],
) {
    let Some(photo) = app.try_state::<crate::commands::photo::PhotoServiceState>() else {
        return;
    };
    for (monitor_id, source) in monitors {
        let _apply = crate::commands::monitor::lock_monitor_apply(monitor_id).await;
        if let Err(err) =
            crate::commands::monitor::apply_source(app, state, &photo, monitor_id, source).await
        {
            tracing::warn!("could not show the updated {wallpaper_id} on {monitor_id}: {err}");
        }
    }
}

/// Runs `op` again after each of [`DELETE_RETRY_DELAYS`] while it fails: Defender, the search
/// indexer and a closing webview hold files of a wallpaper for a short moment on Windows.
pub(crate) fn with_io_retry<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut delays = DELETE_RETRY_DELAYS.iter();
    loop {
        match op() {
            Ok(v) => return Ok(v),
            Err(err) => match delays.next() {
                Some(delay) => std::thread::sleep(*delay),
                None => return Err(err),
            },
        }
    }
}

/// Retries `remove` on failure after each delay; a folder that is already gone counts as done.
fn remove_dir_all_with_retry<F>(path: &Path, delays: &[Duration], remove: F) -> std::io::Result<()>
where
    F: Fn(&Path) -> std::io::Result<()>,
{
    let mut attempt = 0;
    loop {
        match remove(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => match delays.get(attempt) {
                Some(delay) => {
                    std::thread::sleep(*delay);
                    attempt += 1;
                }
                None => return Err(err),
            },
        }
    }
}

/// Moves every monitor showing `wallpaper_id` back to the Photo API so nothing holds the
/// wallpaper's files open. Returns whether any monitor was switched. Failures are logged: the
/// delete still goes ahead.
async fn switch_monitors_off(app: &AppHandle, state: &AppState, wallpaper_id: &str) -> bool {
    let showing = state.host.monitors_showing(wallpaper_id);
    let Some(photo) = app.try_state::<crate::commands::photo::PhotoServiceState>() else {
        return false;
    };
    let mut switched = false;
    for (monitor_id, _) in showing {
        let _apply = crate::commands::monitor::lock_monitor_apply(&monitor_id).await;
        match crate::commands::monitor::apply_source(
            app,
            state,
            &photo,
            &monitor_id,
            &crate::models::WallpaperSource::PhotoApi,
        )
        .await
        {
            Ok(()) => switched = true,
            Err(err) => {
                tracing::warn!("could not switch {monitor_id} off a deleted wallpaper: {err}");
            }
        }
    }
    switched
}

/// Marks / unmarks any library wallpaper as a favorite.
#[tauri::command]
pub async fn library_set_favorite(
    state: State<'_, AppState>,
    wallpaper_id: String,
    favorite: bool,
) -> Result<(), String> {
    let conn = state.db.lock();
    db::set_wallpaper_favorite(&conn, &wallpaper_id, favorite)
}

#[tauri::command]
pub async fn wallpaper_save_preset(
    state: State<'_, AppState>,
    wallpaper_id: String,
    preset_name: String,
) -> Result<WallpaperPreset, String> {
    let fit = default_fit(&state);
    let conn = state.db.lock();
    db::save_preset(&conn, &wallpaper_id, &preset_name, fit)
}

#[tauri::command]
pub async fn wallpaper_apply_preset(
    state: State<'_, AppState>,
    wallpaper_id: String,
    preset_id: String,
) -> Result<(), String> {
    let fit = default_fit(&state);
    let (before, row) = {
        let conn = state.db.lock();
        let before = db::get_wallpaper(&conn, &wallpaper_id)?;
        db::apply_preset(&conn, &wallpaper_id, &preset_id)?;
        (before, db::get_wallpaper(&conn, &wallpaper_id)?)
    };
    if let Some(row) = row {
        let transition = IpcTransitionType::from_setting(&state.settings.lock().transition_type);
        // Live wallpapers pick up the preset's adjustments and properties.
        crate::commands::monitor::forward_adjustments(
            &state,
            &wallpaper_id,
            &row.adjustments(fit),
            transition,
        );
        // A preset stores only the values it overrides; properties it does not mention go back
        // to their defaults. Send every property whose effective value changes, including
        // those, so the wallpaper on screen matches the inspector.
        let project = state
            .library
            .project_json(Path::new(&row.install_dir))
            .unwrap_or_default();
        let old_user = before.map(|b| b.user_properties()).unwrap_or_default();
        let changed = preset_property_changes(&project, &old_user, &row.user_properties());
        crate::commands::monitor::forward_properties(&state, &wallpaper_id, &changed);
    }
    Ok(())
}

/// Effective properties (project defaults plus saved values) that differ between `old_user`
/// and `new_user`.
fn preset_property_changes(
    project: &serde_json::Value,
    old_user: &serde_json::Map<String, serde_json::Value>,
    new_user: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    use crate::commands::monitor::effective_user_properties;
    let before = effective_user_properties(project, old_user);
    let after = effective_user_properties(project, new_user);
    after
        .into_iter()
        .filter(|(key, value)| before.get(key) != Some(value))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_preset_resets_properties_it_does_not_store() {
        let project = json!({"general": {"properties": {
            "clouds": {"type": "bool", "value": true},
            "tint": {"type": "color", "value": "1 1 1"},
            "speed": {"type": "slider", "value": 1}
        }}});
        // Changed after the preset was saved: clouds off, a custom tint.
        let old = json!({"clouds": false, "tint": "1 0 0"});
        // The preset only set the speed.
        let new = json!({"speed": 2});
        let changed =
            preset_property_changes(&project, old.as_object().unwrap(), new.as_object().unwrap());
        assert_eq!(
            serde_json::Value::Object(changed),
            json!({"clouds": true, "tint": "1 1 1", "speed": 2})
        );
    }

    #[test]
    fn delete_retries_until_the_folder_is_free() {
        let calls = std::cell::Cell::new(0);
        let remove = |_: &Path| {
            calls.set(calls.get() + 1);
            if calls.get() < 3 {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            } else {
                Ok(())
            }
        };
        let delays = [Duration::ZERO; 4];
        assert!(remove_dir_all_with_retry(Path::new("x"), &delays, remove).is_ok());
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn delete_gives_up_after_the_last_delay() {
        let calls = std::cell::Cell::new(0);
        let remove = |_: &Path| {
            calls.set(calls.get() + 1);
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        };
        let delays = [Duration::ZERO; 2];
        assert!(remove_dir_all_with_retry(Path::new("x"), &delays, remove).is_err());
        assert_eq!(calls.get(), 3);
        // A folder that vanished meanwhile is success.
        let gone = |_: &Path| Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(remove_dir_all_with_retry(Path::new("x"), &delays, gone).is_ok());
    }

    fn project_dir(tag: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tp-libcache-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), body).unwrap();
        dir
    }

    #[test]
    fn project_json_is_cached_until_invalidated_or_changed() {
        let dir = project_dir("hit", r#"{"title":"a"}"#);
        let cache = LibraryCache::default();
        assert_eq!(cache.project_json(&dir), Some(json!({"title": "a"})));
        // Same size, preserved mtime: a hit does not touch the file contents.
        let path = dir.join("project.json");
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, r#"{"title":"b"}"#).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(cache.project_json(&dir), Some(json!({"title": "a"})), "hit");
        // Explicit invalidation (import / delete / download) re-reads it.
        cache.invalidate(&dir);
        assert_eq!(cache.project_json(&dir), Some(json!({"title": "b"})));
        // A changed size is noticed without any invalidation.
        std::fs::write(&path, r#"{"title":"longer"}"#).unwrap();
        assert_eq!(cache.project_json(&dir), Some(json!({"title": "longer"})));
        // A deleted file yields None.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(cache.project_json(&dir), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn retain_dirs_drops_removed_folders() {
        let (a, b) = (project_dir("ra", "{}"), project_dir("rb", "{}"));
        let cache = LibraryCache::default();
        cache.project_json(&a);
        cache.project_json(&b);
        cache.retain_dirs(&HashSet::from([a.to_str().unwrap()]));
        assert_eq!(cache.projects.lock().len(), 1);
        assert!(cache.mark_preview_allowed(&a));
        assert!(!cache.mark_preview_allowed(&a), "granted once");
        cache.forget_preview(&a);
        assert!(cache.mark_preview_allowed(&a));
        for d in [a, b] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn strictly_within_guards_deletion() {
        let root = std::env::temp_dir().join(format!("truongpaper-within-{}", std::process::id()));
        let child = root.join("123");
        std::fs::create_dir_all(&child).unwrap();
        assert!(is_strictly_within(&child, &root));
        assert!(!is_strictly_within(&root, &root));
        assert!(!is_strictly_within(&root.join("123/../.."), &root));
        assert!(!is_strictly_within(&std::env::temp_dir(), &root));
        assert!(!is_strictly_within(&root.join("missing"), &root));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn direct_child_guards_local_deletion() {
        let root = std::env::temp_dir().join(format!("truongpaper-direct-{}", std::process::id()));
        let item = root.join("clip-1");
        std::fs::create_dir_all(item.join("nested")).unwrap();
        assert!(is_direct_child(&item, &root));
        assert!(!is_direct_child(&item.join("nested"), &root));
        assert!(!is_direct_child(&root, &root));
        assert!(!is_direct_child(&root.join("clip-1/.."), &root));
        assert!(!is_direct_child(&root.join("missing"), &root));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
