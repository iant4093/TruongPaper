//! Auto-updater diagnostic & clean shutdown commands.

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

#[tauri::command]
pub async fn runtime_shutdown_for_update(
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
) -> Result<(), String> {
    // Stop hotkey-triggered rotations first: applying empty accelerators unregisters every
    // global shortcut, so a stray Next/Pause press during the install window cannot
    // respawn a wallpaper host the updater is about to tear down.
    if let Err(err) = crate::controls::apply_hotkeys(&app, "", "") {
        tracing::warn!("runtime_shutdown_for_update: could not unregister hotkeys: {err}");
    }
    // Stop timer-driven rotations next: the scheduler loop exits on its next tick and
    // its supervisor treats that as final, so no due rotation can respawn a wallpaper
    // host between this shutdown and the installer overwriting the binary.
    crate::scheduler::stop();
    // 1. Terminate any active Windows Application (.exe) JobObjects or DepotDownloader sidecars
    // 2. Detach any desktop child HWNDs from Progman/WorkerW so NSIS can overwrite TruongPaper.exe cleanly
    state.shutdown_all_wallpaper_hosts().await;
    Ok(())
}

/// Restarts TruongPaper after installing an update without spawning a duplicate macOS Dock icon.
///
/// Tauri's `relaunch()` / `app.restart()` runs `/usr/bin/open -n <bundle>` *before* the old
/// process exits, forcing macOS Dock to open a second tile while the pinned tile is still held
/// by the exiting PID. On macOS we wait for this PID to exit first, refresh LaunchServices, and
/// launch the `.app` bundle with plain `/usr/bin/open` (no `-n`) so the pinned Dock tile is reused.
#[tauri::command]
pub async fn restart_app_after_update(app: tauri::AppHandle) {
    use tauri::Manager;

    if let Some(state) = app.try_state::<crate::AppState>() {
        // Awaited: sidecar tasks must have ended (children killed) before the process exits.
        state.shutdown_all_wallpaper_hosts().await;
    }
    relaunch_after_update(&app);
}

fn relaunch_after_update(app: &tauri::AppHandle) -> ! {
    #[cfg(target_os = "macos")]
    {
        use tauri::Manager;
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
                              /usr/bin/open \"$app\"";
                let spawned = Command::new("/bin/sh")
                    .arg("-c")
                    .arg(script)
                    .arg("--")
                    .arg(&pid)
                    .arg(&bundle_root)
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
