//! Opens the window again after an in-app update.
//!
//! Installing an update starts the new copy with the same arguments as the old one (Windows
//! passes them to the installer). An app that was started at login with `--autostart` would come
//! back hidden. A one-shot marker, written once the update is downloaded, tells the new copy that
//! the user started this update: it shows and focuses its window, whatever its arguments say.
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use tauri::{AppHandle, Manager, Runtime};

const MARKER: &str = "post_update_relaunch";
/// A marker older than this was left by an update that never finished; ignore it.
const MAX_AGE: Duration = Duration::from_secs(30 * 60);

fn marker_path<R: Runtime>(app: &AppHandle<R>) -> Option<PathBuf> {
    app.path()
        .app_local_data_dir()
        .ok()
        .map(|dir| dir.join(MARKER))
}

/// Call once the update is downloaded, right before it is installed.
pub fn mark<R: Runtime>(app: &AppHandle<R>) {
    if let Some(path) = marker_path(app) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, b"1");
    }
}

/// Call when the install fails, so the next start at login stays hidden.
pub fn clear<R: Runtime>(app: &AppHandle<R>) {
    if let Some(path) = marker_path(app) {
        let _ = std::fs::remove_file(path);
    }
}

/// True (once) when this copy was started by an in-app update. Call early in `setup`.
pub fn take<R: Runtime>(app: &AppHandle<R>) -> bool {
    let Some(path) = marker_path(app) else {
        return false;
    };
    let fresh = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|written| SystemTime::now().duration_since(written).ok())
        .is_some_and(|age| age < MAX_AGE);
    std::fs::remove_file(&path).is_ok() && fresh
}
