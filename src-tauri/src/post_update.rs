//! Opens the window the right way after an in-app update.
//!
//! Installing an update starts the new copy with the same arguments as the old one (Windows
//! passes them to the installer). An app that was started at login with `--autostart` would come
//! back hidden. A one-shot marker, written once the update is downloaded, tells the new copy how
//! to open: after an update the user started it shows and focuses its window, whatever its
//! arguments say; after an automatic update it comes back as it was, without taking focus.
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

/// How the copy that starts after an update opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relaunch {
    /// The user installed the update: show and focus the window.
    Open,
    /// Installed automatically while the window was open: show it without taking focus.
    Background,
    /// Installed automatically while the app sat in the tray: stay there.
    Hidden,
}

/// Call once the update is downloaded, right before it is installed. `auto` is `Some(hidden)`
/// for an automatic update.
pub fn mark<R: Runtime>(app: &AppHandle<R>, auto: Option<bool>) {
    if let Some(path) = marker_path(app) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let contents: &[u8] = match auto {
            None => b"1",
            Some(false) => b"background",
            Some(true) => b"hidden",
        };
        let _ = std::fs::write(path, contents);
    }
}

/// Call when the install fails, so the next start at login stays hidden.
pub fn clear<R: Runtime>(app: &AppHandle<R>) {
    if let Some(path) = marker_path(app) {
        let _ = std::fs::remove_file(path);
    }
}

/// `Some` (once) when this copy was started by an in-app update. Call early in `setup`.
pub fn take<R: Runtime>(app: &AppHandle<R>) -> Option<Relaunch> {
    let path = marker_path(app)?;
    let fresh = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|written| SystemTime::now().duration_since(written).ok())
        .is_some_and(|age| age < MAX_AGE);
    let contents = std::fs::read(&path).unwrap_or_default();
    if std::fs::remove_file(&path).is_err() || !fresh {
        return None;
    }
    Some(match contents.as_slice() {
        b"background" => Relaunch::Background,
        b"hidden" => Relaunch::Hidden,
        _ => Relaunch::Open,
    })
}
