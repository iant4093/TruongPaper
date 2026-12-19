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

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedUpdate {
    pub version: String,
    pub current_version: String,
    pub date: Option<String>,
    pub notes: Option<String>,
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

/// Reads `latest.json` and returns the newer release it offers, if any.
#[tauri::command]
pub async fn check_update_feed(app: AppHandle) -> Result<Option<FeedUpdate>, String> {
    let updater = app
        .updater_builder()
        .timeout(FEED_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let update = updater.check().await.map_err(|e| e.to_string())?;
    Ok(update.map(|u| FeedUpdate {
        date: u
            .raw_json
            .get("pub_date")
            .and_then(|d| d.as_str())
            .map(str::to_owned),
        version: u.version,
        current_version: u.current_version,
        notes: u.body,
    }))
}

/// Downloads and verifies the update, detaches the wallpaper hosts, installs and restarts.
/// Progress goes out as `desktop-update-progress` events, at most every 256 KiB.
#[tauri::command]
pub async fn install_native_update(app: AppHandle) -> Result<(), InstallError> {
    install_update(app, false).await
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
        None
    };

    // Detach the desktop wallpaper hosts before the installer replaces the executable.
    app.state::<crate::AppState>()
        .shutdown_all_wallpaper_hosts()
        .await;
    // The copy that starts after the install opens Studio again, or opens as it was after an
    // automatic update.
    crate::post_update::mark(&app, hidden);
    if let Err(e) = update.install(bytes) {
        crate::post_update::clear(&app);
        if let (Some(hidden), Some(au)) = (hidden, &auto_updater) {
            // The wallpapers are already gone and nobody is at the computer to restart the app:
            // restart it now, and wait hours before trying this version again.
            au.record_failure(&update.version, &e.to_string());
            crate::post_update::mark(&app, Some(hidden));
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
    crate::post_update::mark(&app, None);
    relaunch_after_update(&app, false);
}

/// `background` (an automatic update) starts the new copy without bringing it to the front.
fn relaunch_after_update(app: &tauri::AppHandle, background: bool) -> ! {
    if let Some(state) = app.try_state::<crate::AppState>() {
        state.shutdown_now();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = background;
    #[cfg(target_os = "macos")]
    {
        if let Ok(exe) = tauri::process::current_binary(&app.env()) {
            if let Some(bundle_root) = macos_app_bundle_root(&exe) {
                use std::os::unix::process::CommandExt;
                use std::process::{Command, Stdio};

                let pid = std::process::id().to_string();
                let script = "pid=\"$1\"; app=\"$2\"; i=0; \
                              while [ \"$i\" -lt 200 ] && kill -0 \"$pid\" 2>/dev/null; do \
                                sleep 0.05; i=$((i + 1)); \
                              done; \
                              /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f \"$app\" >/dev/null 2>&1 || true; \
                              if [ \"$3\" = 1 ]; then /usr/bin/open -g \"$app\"; else /usr/bin/open \"$app\"; fi";
                let spawned = Command::new("/bin/sh")
                    .arg("-c")
                    .arg(script)
                    .arg("--")
                    .arg(&pid)
                    .arg(&bundle_root)
                    .arg(if background { "1" } else { "0" })
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .process_group(0)
                    .spawn();
                if spawned.is_ok() {
                    app.cleanup_before_exit();
                    std::process::exit(0);
                }
            }
        }
    }

    app.restart();
}

#[cfg(target_os = "macos")]
fn macos_app_bundle_root(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::ffi::OsStr;
    use std::path::Component;

    let macos_dir = exe.parent()?;
    if macos_dir.components().next_back() != Some(Component::Normal(OsStr::new("MacOS"))) {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.components().next_back() != Some(Component::Normal(OsStr::new("Contents"))) {
        return None;
    }
    let bundle_root = contents_dir.parent()?;
    if bundle_root.extension() != Some(OsStr::new("app")) {
        return None;
    }
    Some(bundle_root.to_path_buf())
}
