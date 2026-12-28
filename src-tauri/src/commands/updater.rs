//! Signed self-update commands. The Studio window gets no `updater` or `process` plugin
//! permission: it can only check the feed, install the update the feed offers and restart.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::UpdaterExt;

const FEED_TIMEOUT: Duration = Duration::from_secs(20);
static INSTALLING: AtomicBool = AtomicBool::new(false);

/// Whether an update is downloading or installing right now.
pub(crate) fn installing() -> bool {
    INSTALLING.load(Ordering::SeqCst)
}

/// Why an install stopped. `hosts_stopped` tells the Studio that the desktop wallpapers are
/// already gone, so it has to restart the app to bring them back.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallError {
    pub message: String,
    pub hosts_stopped: bool,
}

impl InstallError {
    fn before_stop(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            hosts_stopped: false,
        }
    }
}

/// Downloads and verifies the update, detaches the wallpaper hosts, installs and restarts.
/// Progress goes out as `desktop-update-progress` events, at most every 256 KiB.
#[tauri::command]
pub async fn install_native_update(app: AppHandle) -> Result<(), InstallError> {
    install_update(app, false).await
}

/// A click in Settings can skip the idle timer, but must still leave transfers running.
pub(super) fn check_manual_install(steam: &super::steam::SteamSession) -> Result<(), InstallError> {
    if let Some(reason) = crate::transfer_busy_reason(steam) {
        return Err(InstallError::before_stop(format!(
            "{reason}. Wait for it to finish, then try the update again."
        )));
    }
    Ok(())
}

/// The install behind the Settings button (`auto` false) and automatic updates (`auto` true).
/// An automatic update checks that it can finish on its own before downloading, checks again
/// that nothing started meanwhile, and reopens the app as it was.
pub(crate) async fn install_update(app: AppHandle, auto: bool) -> Result<(), InstallError> {
    if INSTALLING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(InstallError::before_stop(
            "An update is already being installed.",
        ));
    }
    struct Unlock;
    impl Drop for Unlock {
        fn drop(&mut self) {
            INSTALLING.store(false, Ordering::SeqCst);
        }
    }
    let _unlock = Unlock;
    if auto {
        crate::auto_update::can_install_unattended(&app).map_err(InstallError::before_stop)?;
    } else {
        check_manual_install(&app.state::<crate::AppState>().steam)?;
    }

    let exit_app = app.clone();
    let updater = app
        .updater_builder()
        .timeout(FEED_TIMEOUT)
        .on_before_exit(move || {
            // Windows: the installer is about to replace TruongPaper.exe.
            if let Some(st) = exit_app.try_state::<crate::AppState>() {
                st.shutdown_now();
            }
            exit_app.cleanup_before_exit();
        })
        .build()
        .map_err(|e| InstallError::before_stop(e.to_string()))?;
    let update = updater
        .check()
        .await
        .map_err(|e| InstallError::before_stop(e.to_string()))?
        .ok_or_else(|| InstallError::before_stop("No update is available."))?;

    // Download (and verify) first: a failed download must not leave the desktop without wallpapers.
    let downloaded = Arc::new(AtomicU64::new(0));
    let last_sent = Arc::new(AtomicU64::new(0));
    let progress_app = app.clone();
    let (dl, sent) = (Arc::clone(&downloaded), Arc::clone(&last_sent));
    let bytes = update
        .download(
            move |chunk, total| {
                let now = dl.fetch_add(chunk as u64, Ordering::Relaxed) + chunk as u64;
                if now.saturating_sub(sent.load(Ordering::Relaxed)) >= 256 * 1024
                    || total.is_some_and(|t| now >= t)
                {
                    sent.store(now, Ordering::Relaxed);
                    let _ = progress_app.emit(
                        "desktop-update-progress",
                        serde_json::json!({ "downloaded": now, "total": total }),
                    );
                }
            },
            || {},
        )
        .await
        .map_err(|e| InstallError::before_stop(e.to_string()))?;

    let auto_updater = app
        .try_state::<Arc<crate::auto_update::AutoUpdater>>()
        .map(|au| Arc::clone(au.inner()));
    let hidden = if auto {
        // A Workshop download or an import may have started during the download.
        if let Some(reason) = match &auto_updater {
            Some(au) => au.blocker(&app).await,
            None => None,
        } {
            return Err(InstallError::before_stop(format!(
                "{}{reason}",
                crate::auto_update::BUSY_ERROR_PREFIX
            )));
        }
        Some(crate::auto_update::AutoUpdater::relaunch_hidden(&app))
    } else {
        // A download or import may have started while the update was downloading.
        check_manual_install(&app.state::<crate::AppState>().steam)?;
        None
    };

    // Detach the desktop wallpaper hosts before the installer replaces the executable.
    app.state::<crate::AppState>()
        .shutdown_all_wallpaper_hosts()
        .await;
    // The copy that starts after the install opens Studio again, or opens as it was after an
    // automatic update.
    mark_relaunch(&app, hidden);
    if let Err(e) = update.install(bytes) {
        clear_relaunch(&app);
        if let (Some(hidden), Some(au)) = (hidden, &auto_updater) {
            // The wallpapers are already gone and nobody is at the computer to restart the app:
            // restart it now, and wait hours before trying this version again.
            au.record_failure(&update.version, &e.to_string());
            mark_relaunch(&app, Some(hidden));
            relaunch_after_update(&app, true);
        }
        return Err(InstallError {
            message: e.to_string(),
            hosts_stopped: true,
        });
    }
    relaunch_after_update(&app, hidden.is_some());
}

#[tauri::command]
pub async fn update_feed_status(app: tauri::AppHandle) -> String {
    let url = app
        .config()
        .plugins
        .0
        .get("updater")
        .and_then(|u| u.get("endpoints"))
        .and_then(|e| e.get(0))
        .and_then(|e| e.as_str())
        .unwrap_or_default()
        .to_owned();
    if url.is_empty() {
        return "no update feed is configured".into();
    }
    let client = match reqwest::Client::builder()
        .user_agent("tauri-updater")
        .timeout(std::time::Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => return e.to_string(),
    };
    match client.get(&url).send().await {
        Ok(res) if res.status().is_success() => "ok".into(),
        Ok(res) if res.status() == reqwest::StatusCode::NOT_FOUND => "feed_not_found".into(),
        Ok(res) => format!("GitHub answered HTTP {}", res.status()),
        Err(e) if e.is_timeout() => "GitHub didn’t answer within 15 seconds".into(),
        Err(e) if e.is_connect() => "couldn’t connect to GitHub (offline, VPN or firewall?)".into(),
        Err(e) => e.to_string(),
    }
}

/// Restarts TruongPaper after installing an update without spawning a duplicate macOS Dock icon.
///
/// Tauri's `relaunch()` / `app.restart()` runs `/usr/bin/open -n <bundle>` *before* the old
/// process exits, forcing macOS Dock to open a second tile while the pinned tile is still held
/// by the exiting PID. On macOS we wait for this PID to exit first, refresh LaunchServices, and
/// launch the `.app` bundle with plain `/usr/bin/open` (no `-n`) so the pinned Dock tile is reused.
#[tauri::command]
pub fn restart_app_after_update(app: tauri::AppHandle) {
    mark_relaunch(&app, None);
    relaunch_after_update(&app, false);
}

/// Shuts the wallpaper hosts down and starts the new copy (the shared relaunch keeps the macOS
/// Dock tile). `background` (an automatic update) starts it without taking focus.
fn relaunch_after_update(app: &tauri::AppHandle, background: bool) -> ! {
    if let Some(state) = app.try_state::<crate::AppState>() {
        state.shutdown_now();
    }
    crate::updater::relaunch_after_update(app, background)
}

const POST_UPDATE_MARKER: &str = "post_update_relaunch";

/// Tells the next start how to open (`updater::take_post_update_marker` reads it): the Studio
/// for an update the user started, or as it was for an automatic one (`Some(hidden)`).
fn mark_relaunch(app: &tauri::AppHandle, auto: Option<bool>) {
    if let Some(state) = app.try_state::<crate::AppState>() {
        let contents: &[u8] = match auto {
            None => b"1",
            Some(false) => b"background",
            Some(true) => b"hidden",
        };
        let _ = std::fs::write(state.app_data_dir.join(POST_UPDATE_MARKER), contents);
    }
}

fn clear_relaunch(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<crate::AppState>() {
        let _ = std::fs::remove_file(state.app_data_dir.join(POST_UPDATE_MARKER));
    }
}
