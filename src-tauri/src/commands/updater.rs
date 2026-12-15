//! Auto-updater diagnostic & clean shutdown commands.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Set once an updater shutdown begins (`runtime_shutdown_for_update` /
/// `restart_app_after_update`) and never cleared: from that moment the install window is
/// open and nothing may respawn wallpaper hosts or re-register hotkeys. Checked at
/// command entries (`monitor_apply_wallpaper`, the photo commands, `playlist_delete`,
/// `settings_update` hotkey registration) and, for applies already in flight, at the
/// spawn points in `commands::monitor` (`activate` — including the WebView show
/// callback — and the Application process spawn). The scheduler/controls internal
/// paths must check it too (they have their own stopped-state handling — see
/// `crate::scheduler::stop`).
///
/// This latch is NEVER cleared: the scheduler stop is process-final and the
/// hosts are torn down, so there is no wedged-process recovery in-place. In
/// particular the macOS restore-failure path (the updater moved the old app
/// away and could not put it back) must EXIT the process — via
/// `restart_app_after_update`, whose relaunch against the missing bundle
/// exits (see the missing-bundle fast path in `relaunch_after_update`) —
/// after the frontend tells the user to move the kept app back and relaunch
/// manually; lingering here would leave a latched, host-less process whose
/// install retries run against the missing bundle.
pub(crate) static UPDATER_SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Whether an updater shutdown has been requested (see [`UPDATER_SHUTDOWN_REQUESTED`]).
pub(crate) fn updater_shutdown_requested() -> bool {
    UPDATER_SHUTDOWN_REQUESTED.load(Ordering::SeqCst)
}

/// Non-photo wallpaper applies currently in flight (library runtime builds:
/// scene hash, WebView build until `activate`, Application spawn), process-wide.
/// The photo in-flight counter (`commands::photo::photo_applies_in_flight`) cannot
/// see these, and a built WebView window is not in the hosts' `WINDOWS` registry
/// until `activate` runs inside its show callback — so without this count the
/// drain below could tear the hosts down under a build that is about to activate.
/// Counted for the whole `show_library_wallpaper` span (see `ApplyGuard` there);
/// the spawn-point gates in `activate` remain the hard stop for builds still in
/// flight past the drain's bounded wait.
static APPLIES_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Number of non-photo applies in flight right now (see [`APPLIES_IN_FLIGHT`]).
pub(crate) fn applies_in_flight() -> usize {
    APPLIES_IN_FLIGHT.load(Ordering::SeqCst)
}

/// RAII registration of one in-flight non-photo apply; drops decrement the counter.
pub(crate) struct ApplyGuard;

impl ApplyGuard {
    pub(crate) fn new() -> Self {
        APPLIES_IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for ApplyGuard {
    fn drop(&mut self) {
        APPLIES_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `Err` when called during the updater install window: applying a wallpaper then would
/// respawn a host the installer is about to tear down / overwrite.
pub(crate) fn ensure_not_updater_shutdown() -> Result<(), String> {
    if updater_shutdown_requested() {
        Err(
            "TruongPaper is shutting down to install an update; please try again after it restarts"
                .into(),
        )
    } else {
        Ok(())
    }
}

/// Opens the install window: sets the gate above and the Steam session's updater flag
/// (so no DepotDownloader sidecar/bootstrap can start, and a sign-in completing during
/// the window cannot re-enable them — `SteamSession::reset_shutdown` clears only the
/// session flag).
fn begin_updater_shutdown(state: &crate::AppState) {
    UPDATER_SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    state.steam.begin_updater_shutdown();
}

/// Waits (bounded) until the host goes quiet: no epoch change for a full quiet
/// window, meaning no in-flight apply/scheduler plan installed a runtime recently.
/// The host exposes no in-flight apply count (`epoch()`/`wake()` are all there is),
/// so this epoch-quiet poll is extended past a bare few polls: the quiet window
/// must elapse *after the last observed epoch advance*, and every advance pushes
/// the window out (bounded by a hard overall cap, after which shutdown proceeds
/// and logs). The epoch alone cannot see a photo apply awaiting a refill/decode
/// (it installs nothing and bumps nothing until the show), so quiescence also
/// requires the commands-side photo in-flight counter
/// (`commands::photo::photo_applies_in_flight`, held across each photo apply's
/// refill/decode/show span, which also bumps the epoch via `host.wake()` at apply
/// start): an epoch-quiet drain must not return while a photo apply is still in
/// flight. Non-photo applies are counted too ([`APPLIES_IN_FLIGHT`], held across
/// `show_library_wallpaper`): a WebView build is not in any host registry until
/// `activate`, so the epoch/photo counters alone could miss it. An apply still in
/// flight past this wait (e.g. hashing an Application
/// executable, which bumps no epoch) is stopped at the spawn-point gates in
/// `commands::monitor`/`commands::photo` (`activate`, the Application spawn,
/// `show_prepared`) instead of installing a runtime into the install window; the
/// host shutdown that follows is the hard stop for anything already installed.
async fn wait_for_host_quiesce(host: &crate::host::WallpaperHost, caller: &str) {
    const POLL: std::time::Duration = std::time::Duration::from_millis(100);
    const QUIET_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);
    const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
    let started = std::time::Instant::now();
    let mut seen = host.epoch();
    let mut last_advance = started;
    loop {
        tokio::time::sleep(POLL).await;
        let now = host.epoch();
        let t = std::time::Instant::now();
        if now != seen {
            seen = now;
            last_advance = t;
        }
        if t.duration_since(last_advance) >= QUIET_WINDOW
            && crate::commands::photo::photo_applies_in_flight() == 0
            && applies_in_flight() == 0
        {
            break;
        }
        if t.duration_since(started) >= MAX_WAIT {
            tracing::warn!(
                "{caller}: host still active after {MAX_WAIT:?}; \
                 proceeding with shutdown anyway"
            );
            break;
        }
    }
}

/// Substitutes the updater endpoint template variables exactly like the
/// updater plugin does before probing (`{{target}}`, `{{arch}}`,
/// `{{current_version}}`, `{{bundle_type}}`, plus their percent-encoded
/// `%7B%7B…%7D%7D` spellings): probing the literal template 404s (or
/// errors in the URL parser) even when the real feed is healthy.
/// Plugin `updater_os`/`updater_arch` spellings: linux/darwin/windows
/// and the supported architectures only. `None` on any other OS/arch —
/// the plugin has no target spelling for it, so callers report a
/// diagnostic instead of guessing.
fn updater_os_arch() -> Option<(&'static str, &'static str)> {
    let target = if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        return None;
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        "x86" => "i686",
        "arm" => "armv7",
        // `ARCH` is "riscv64gc" for riscv64gc targets while the plugin's
        // `cfg!(target_arch = "riscv64")` arm spells it "riscv64".
        "riscv64gc" | "riscv64" => "riscv64",
        _ => return None,
    };
    Some((target, arch))
}

/// Plugin `installer_for_bundle_type(bundle_type()).name()`: `None`
/// when the bundle type is not an installer the plugin knows (the
/// plugin then tries only the bare `{os}-{arch}` target).
fn updater_installer_name() -> Option<&'static str> {
    use tauri::utils::config::BundleType;
    match tauri::utils::platform::bundle_type() {
        Some(BundleType::Deb) => Some("deb"),
        Some(BundleType::Rpm) => Some("rpm"),
        Some(BundleType::AppImage) => Some("appimage"),
        Some(BundleType::Msi) => Some("msi"),
        Some(BundleType::Nsis) => Some("nsis"),
        Some(BundleType::App) => Some("app"),
        _ => None,
    }
}

/// The static-manifest target keys the plugin would look up for this
/// install, in its `get_urls` order: `{os}-{arch}-{installer}` (when
/// the bundle type names a known installer), then `{os}-{arch}`.
/// Empty on an unsupported OS/arch.
fn current_platform_target_keys() -> Vec<String> {
    let Some((os, arch)) = updater_os_arch() else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    if let Some(installer) = updater_installer_name() {
        keys.push(format!("{os}-{arch}-{installer}"));
    }
    keys.push(format!("{os}-{arch}"));
    keys
}

fn substitute_updater_endpoint(template: &str, app: &tauri::AppHandle) -> Option<String> {
    use tauri::utils::config::BundleType;
    let (target, arch) = updater_os_arch()?;
    let encoded_version = app.package_info().version.to_string().replace('+', "%2B");
    // Plugin `installer_for_bundle_type(bundle_type())`, `"unknown"` when
    // the bundle type is not an installer the plugin knows.
    let installer = match tauri::utils::platform::bundle_type() {
        Some(BundleType::Deb) => "deb",
        Some(BundleType::Rpm) => "rpm",
        Some(BundleType::AppImage) => "appimage",
        Some(BundleType::Msi) => "msi",
        Some(BundleType::Nsis) => "nsis",
        Some(BundleType::App) => "app",
        _ => "unknown",
    };
    Some(
        template
            .replace("%7B%7Bcurrent_version%7D%7D", &encoded_version)
            .replace("%7B%7Btarget%7D%7D", target)
            .replace("%7B%7Barch%7D%7D", arch)
            .replace("%7B%7Bbundle_type%7D%7D", installer)
            .replace("{{current_version}}", &encoded_version)
            .replace("{{target}}", target)
            .replace("{{arch}}", arch)
            .replace("{{bundle_type}}", installer),
    )
}

/// Probe verdict for a 200 feed body (see [`manifest_verdict_for`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManifestVerdict {
    /// A usable `RemoteRelease` for this install (or no update to
    /// offer): the feed is healthy.
    Ok,
    /// A well-shaped static release with no entry for this platform,
    /// at a version *newer* than the running build: the plugin's
    /// `TargetsNotFound` case. Distinct from an unparseable manifest —
    /// the feed itself is fine, it just carries no release here.
    NoPlatformRelease,
    /// Not shaped like the plugin's `RemoteRelease` at all (the exact
    /// deserialization the plugin performs on a 200 fails): a captive
    /// portal / wrong-endpoint payload, however valid its JSON.
    Unparseable,
}

/// Classifies a feed body for `platform_keys` (the plugin's
/// `{os}-{arch}-{installer}`/`{os}-{arch}` lookup keys for this
/// install) against `current_version`: a `RemoteRelease`-shaped
/// static manifest with no platform entry is
/// [`ManifestVerdict::NoPlatformRelease`] *only* when its version is
/// newer than the running build — mirroring the plugin, where a
/// not-an-update release with no entry for the target is quietly "no
/// update", not an error. A dynamic (server-resolved) release carries
/// its url/signature at top level and applies to every platform.
fn manifest_verdict_for(
    value: &serde_json::Value,
    platform_keys: &[String],
    current_version: &str,
) -> ManifestVerdict {
    let Ok(release) = serde_json::from_value::<tauri_plugin_updater::RemoteRelease>(value.clone())
    else {
        return ManifestVerdict::Unparseable;
    };
    match &release.data {
        tauri_plugin_updater::RemoteReleaseInner::Dynamic(_) => ManifestVerdict::Ok,
        tauri_plugin_updater::RemoteReleaseInner::Static { platforms } => {
            if platform_keys.iter().any(|key| platforms.contains_key(key)) {
                return ManifestVerdict::Ok;
            }
            // Parse into the release version's own type (inferred from
            // the comparison and the fallback clone): an unparseable
            // running version cannot be newer than anything.
            let current = current_version
                .parse()
                .unwrap_or_else(|_| release.version.clone());
            if release.version > current {
                ManifestVerdict::NoPlatformRelease
            } else {
                ManifestVerdict::Ok
            }
        }
    }
}

/// [`manifest_verdict_for`] for this install's actual platform keys.
fn manifest_verdict(value: &serde_json::Value, current_version: &str) -> ManifestVerdict {
    manifest_verdict_for(value, &current_platform_target_keys(), current_version)
}

#[tauri::command]
pub async fn update_feed_status(app: tauri::AppHandle) -> String {
    // Probe every configured endpoint in order, first success wins
    // (mirroring the updater plugin's own iteration): probing only
    // `endpoints[0]` reported a dead/misconfigured first feed as broken
    // even when a fallback endpoint would have answered.
    let endpoints: Vec<String> = app
        .config()
        .plugins
        .0
        .get("updater")
        .and_then(|u| u.get("endpoints"))
        .and_then(|e| e.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|e| e.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if endpoints.is_empty() {
        return "no update feed is configured".into();
    }
    let client = match reqwest::Client::builder()
        .user_agent("tauri-updater")
        .timeout(std::time::Duration::from_secs(20))
        .build()
    {
        Ok(c) => c,
        Err(e) => return e.to_string(),
    };
    let mut not_found_count = 0usize;
    let mut first_failure: Option<String> = None;
    for url_template in &endpoints {
        let Some(url) = substitute_updater_endpoint(url_template, &app) else {
            // Unsupported OS/architecture for the updater plugin: a
            // diagnostic verdict, not a probe with a guessed target.
            return "update feed is not supported on this OS/architecture".into();
        };
        match client
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
        {
            // 204 No Content is a healthy feed answer (no update
            // available): `ok` without requiring a manifest body.
            Ok(res) if res.status() == reqwest::StatusCode::NO_CONTENT => {
                return "ok".into();
            }
            Ok(mut res) if res.status().is_success() => {
                // A 200 alone is not a healthy feed: a captive portal / wrong
                // endpoint can answer 200 with an HTML or empty body that the
                // updater would reject as an unparseable manifest. Read the
                // body (bounded) and require it to parse as JSON before
                // reporting `ok`; a parse failure is a diagnostic, and the
                // next endpoint still gets its turn.
                // Raised from 1 MiB: a real multi-platform feed
                // (per-platform URLs/signatures for every target)
                // can exceed 1 MiB, and rejecting it as oversized
                // misreported a healthy feed as broken. The body
                // still arrives streamed (`res.chunk()` below) and
                // the accumulation stops at this cap.
                const MAX_FEED_BODY_BYTES: usize = 16 * 1024 * 1024;
                let mut body: Vec<u8> = Vec::new();
                let mut body_ok = true;
                let mut chunk_failure: Option<String> = None;
                loop {
                    match res.chunk().await {
                        Ok(Some(chunk)) => {
                            if body.len() + chunk.len() > MAX_FEED_BODY_BYTES {
                                body_ok = false;
                                break;
                            }
                            body.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(err) => {
                            body_ok = false;
                            // Classify a body-read timeout as a timeout
                            // (not a generic unparseable manifest).
                            chunk_failure = Some(if err.is_timeout() {
                                "update feed endpoint didn’t answer within 20 seconds".into()
                            } else {
                                "update feed endpoint answered 200 with an unparseable manifest"
                                    .into()
                            });
                            break;
                        }
                    }
                }
                // A mid-body read failure is terminal, like invalid
                // JSON: the endpoint answered 200 but its body cannot
                // be trusted complete, and probing further endpoints
                // against the same broken transport would only pile
                // on equivalent failures.
                if let Some(failure) = chunk_failure {
                    return failure;
                }
                // The manifest body must be a RemoteRelease-shaped JSON
                // OBJECT (see `manifest_is_remote_release`): an array /
                // scalar / wrong-shaped object answer parses as JSON but
                // is not a valid updater manifest — a diagnostic, not
                // `ok`. A body that is not JSON at all (captive portal,
                // wrong endpoint serving HTML) aborts the diagnostic
                // loop immediately instead of probing every remaining
                // endpoint against the same interceptor.
                if body_ok && !body.is_empty() {
                    match serde_json::from_slice::<serde_json::Value>(&body) {
                        Ok(value) => {
                            if value.is_object() {
                                match manifest_verdict(
                                    &value,
                                    &app.package_info().version.to_string(),
                                ) {
                                    ManifestVerdict::Ok => return "ok".into(),
                                    ManifestVerdict::NoPlatformRelease => {
                                        // The first parseable manifest is
                                        // authoritative: a well-shaped feed
                                        // with no release for this platform
                                        // is a terminal diagnostic, not a
                                        // reason to probe further endpoints
                                        // (a later endpoint's release could
                                        // only belong to another platform
                                        // lineup). Return immediately.
                                        return "no release for this platform".into();
                                    }
                                    ManifestVerdict::Unparseable => {}
                                }
                            }
                            // Valid JSON, wrong shape: record the
                            // diagnostic and let the next endpoint try.
                        }
                        Err(_) => {
                            return "update feed endpoint answered 200 with an unparseable manifest"
                                .into();
                        }
                    }
                } else if body_ok && body.is_empty() {
                    return "update feed endpoint answered 200 with an unparseable manifest".into();
                }
                if first_failure.is_none() {
                    first_failure = Some(
                        "update feed endpoint answered 200 with an unparseable manifest".into(),
                    );
                }
            }
            Ok(res) if res.status() == reqwest::StatusCode::NOT_FOUND => {
                not_found_count += 1;
            }
            Ok(res) => {
                if first_failure.is_none() {
                    first_failure = Some(format!(
                        "update feed endpoint answered HTTP {}",
                        res.status()
                    ));
                }
            }
            Err(e) if e.is_timeout() => {
                if first_failure.is_none() {
                    first_failure =
                        Some("update feed endpoint didn’t answer within 20 seconds".into());
                }
            }
            Err(e) if e.is_connect() => {
                if first_failure.is_none() {
                    first_failure = Some(
                        "couldn’t connect to the update feed endpoint (offline, VPN or firewall?)"
                            .into(),
                    );
                }
            }
            Err(e) => {
                if first_failure.is_none() {
                    first_failure = Some(e.to_string());
                }
            }
        }
    }
    // `feed_not_found` only when *every* endpoint 404'd: a single 404
    // beside an earlier transport failure must not mask that failure.
    if not_found_count == endpoints.len() {
        "feed_not_found".into()
    } else if let Some(failure) = first_failure {
        failure
    } else {
        "no update feed is configured".into()
    }
}

#[tauri::command]
pub async fn runtime_shutdown_for_update(
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
) -> Result<(), String> {
    // Open the install window first: from here on, applies and Steam sidecar spawns are
    // refused by the gate/flags this sets, so nothing racing this shutdown can respawn
    // what is being torn down below.
    begin_updater_shutdown(&state);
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
    // Drain applies already in flight: `stop()` prevents new plans and makes a running
    // tick re-check between stages, but a plan whose apply has started may still be
    // installing a runtime. Wait (bounded) for the host epoch to go quiet before
    // tearing the hosts down from under it.
    wait_for_host_quiesce(&state.host, "runtime_shutdown_for_update").await;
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
        // Same install-window preamble as `runtime_shutdown_for_update`: gate applies
        // and Steam sidecar spawns, unregister hotkeys so a stray Next/Pause cannot
        // respawn a host, and stop the scheduler so no timer-driven rotation respawns
        // one between this shutdown and the relaunch.
        begin_updater_shutdown(&state);
        if let Err(err) = crate::controls::apply_hotkeys(&app, "", "") {
            tracing::warn!("restart_app_after_update: could not unregister hotkeys: {err}");
        }
        crate::scheduler::stop();
        wait_for_host_quiesce(&state.host, "restart_app_after_update").await;
        // Awaited: sidecar tasks must have ended (children killed) before the process exits.
        state.shutdown_all_wallpaper_hosts().await;
    }
    relaunch_after_update(&app);
}

/// The running binary's path, resolved for relaunch purposes:
/// Tauri's `current_binary` first, falling back to
/// `std::env::current_exe()` when it errors — which it does when
/// an ancestor of the executable path is a symlink (the canonical
/// bundle/exe resolution refuses the symlinked spelling). Without
/// the fallback the macOS relaunch gate skipped its bundle path
/// entirely and `app.restart()` (which resolves through the same
/// `current_binary`) failed the same way, stranding the user with
/// hosts torn down and nothing relaunched.
fn current_binary_with_fallback(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    use tauri::Manager as _;
    tauri::process::current_binary(&app.env())
        .ok()
        .or_else(|| std::env::current_exe().ok())
}

fn relaunch_after_update(app: &tauri::AppHandle) -> ! {
    #[cfg(target_os = "macos")]
    {
        use tauri::Manager;
        if let Some(exe) = current_binary_with_fallback(app) {
            if let Some(bundle_root) = macos_app_bundle_root(&exe) {
                if !bundle_root.exists() {
                    // The bundle is gone from its original location (the
                    // macOS restore-failure path: the updater moved the old
                    // app to a kept location and could not put it back).
                    // There is nothing to relaunch — the helper/`open` dance
                    // below would only fail against the missing bundle — so
                    // exit nonzero now (after the same cleanup the exit paths
                    // below run) instead of lingering wedged with the updater
                    // latch set and the hosts torn down. The frontend has
                    // already told the user to move the kept app back and
                    // relaunch it manually.
                    tracing::warn!(
                        "macOS app bundle {bundle_root:?} is missing (update restore failure?); \
                         exiting instead of relaunching"
                    );
                    app.cleanup_before_exit();
                    std::process::exit(1);
                }
                use std::os::unix::process::CommandExt;
                use std::process::{Command, Stdio};

                // Direct-spawn targets resolve the updated bundle's
                // `CFBundleExecutable`, not this (pre-update) process's
                // own binary name, which an update may have renamed.
                let exe = macos_bundle_executable(&bundle_root, &exe);
                let pid = std::process::id().to_string();
                // Forward the original process args (minus argv0) to the
                // relaunched app via `open --args`, like `app.restart()`
                // preserves `args_os` on Windows/Linux: dropping them lost
                // `--autostart`, so an autostart launch relaunched into a
                // focused Studio window instead of staying hidden.
                let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
                // Handshake so the `open` result is actually checked: the
                // helper registers the bundle, writes `ready` to the status
                // file, and only then waits for this process to exit before
                // opening (opening while this PID lives would merely activate
                // it, and the exit that follows would leave nothing running).
                // This process waits briefly for `ready` before
                // cleanup/exit; after the exit, the helper records the
                // `open` exit code in the same file, exits nonzero itself on
                // failure, and falls back to spawning the bundle binary
                // directly — the Tauri `restart_macos_app` pattern — so a
                // failed `open` still relaunches instead of vanishing with
                // this process. The in-script direct spawn waits for this
                // PID to exit first (bounded attempts, child liveness
                // rechecked): spawning it against a still-alive parent
                // races the singleton socket and the child exits at once.
                // (The helper must perform that last fallback:
                // the `open` it checks can only run after this PID is gone,
                // so this process cannot wait for the final code itself.)
                let nonce = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let status_path =
                    std::env::temp_dir().join(format!("truongpaper-relaunch-{pid}-{nonce}.status"));
                let status_created = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&status_path)
                    .is_ok();
                // Diagnostic log for the helper's later (post-exit) fallback:
                // appended by the detached helper when `open` fails or the
                // parent outlives the wait, so a vanished relaunch leaves a
                // record instead of nothing (the parent cannot log helper
                // outcomes after it exits). Empty when no app-data dir is
                // available — the script then logs beside the status file
                // (that same-path default log, and only that one, is
                // removed by the helper at exit; a real log is kept).
                let relaunch_log = app
                    .path()
                    .app_data_dir()
                    .ok()
                    .map(|dir| dir.join("truongpaper-relaunch.log"));
                // Probe the log path before handing it to the helper: a
                // `create_dir_all` failure ignored here would only surface
                // inside the helper shell, where the `>> "$log"` redirect
                // failing prevents the fallback spawn entirely. An
                // unwritable log therefore falls back to `/dev/null`
                // (the spawn redirect can never fail on it), and a
                // writable log is rotated first so decades of launches
                // cannot grow it without bound.
                let relaunch_log_arg = match &relaunch_log {
                    Some(log) => {
                        let parent_ok = log
                            .parent()
                            .map(|parent| std::fs::create_dir_all(parent).is_ok())
                            .unwrap_or(true);
                        let writable = parent_ok
                            && std::fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(log)
                                .is_ok();
                        if writable {
                            rotate_relaunch_log(log);
                            log.as_os_str().to_owned()
                        } else {
                            tracing::warn!(
                                "macOS relaunch log {} is not writable; \
                                 redirecting helper output to /dev/null",
                                log.display()
                            );
                            std::ffi::OsString::from("/dev/null")
                        }
                    }
                    None => std::ffi::OsString::new(),
                };
                let mut helper_ready = false;
                if status_created {
                    // The wait for this PID exiting is hard-capped in two
                    // bounded passes (30 s + 30 s): the old single 30 s cap
                    // proceeded to `open` while a wedged parent still lived,
                    // and `open` then merely *activated* it (rc 0), skipping
                    // the direct-exec fallback entirely — the parent's exit
                    // left nothing running. After the hard cap, a still-alive
                    // parent (checked again after a short grace following
                    // the `open`) also takes the fallback.
                    let script = "pid=\"$1\"; app=\"$2\"; status=\"$3\"; exe=\"$4\"; log=\"$5\"; shift 5; \
                                  default_log=0; if [ -z \"$log\" ]; then log=\"${status}.log\"; default_log=1; fi; \
                                  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f \"$app\" >/dev/null 2>&1 || true; \
                                  printf 'ready\\n' > \"$status\" || exit 1; \
                                  i=0; \
                                  while [ \"$i\" -lt 600 ] && kill -0 \"$pid\" 2>/dev/null; do \
                                    sleep 0.05; i=$((i + 1)); \
                                  done; \
                                  if kill -0 \"$pid\" 2>/dev/null; then \
                                    i=0; \
                                    while [ \"$i\" -lt 600 ] && kill -0 \"$pid\" 2>/dev/null; do \
                                      sleep 0.05; i=$((i + 1)); \
                                    done; \
                                  fi; \
                                  parent_alive_at_open=0; \
                                  if kill -0 \"$pid\" 2>/dev/null; then parent_alive_at_open=1; fi; \
                                  if [ \"$#\" -gt 0 ]; then \
                                    /usr/bin/open \"$app\" --args \"$@\"; \
                                  else \
                                    /usr/bin/open \"$app\"; \
                                  fi; \
                                  rc=$?; printf '%s\\n' \"$rc\" > \"$status\" || true; \
                                  fallback=0; \
                                  if [ \"$rc\" -ne 0 ]; then fallback=1; fi; \
                                  if [ \"$parent_alive_at_open\" -eq 1 ]; then \
                                    i=0; \
                                    while [ \"$i\" -lt 40 ]; do \
                                      if ! kill -0 \"$pid\" 2>/dev/null; then fallback=1; break; fi; \
                                      sleep 0.05; i=$((i + 1)); \
                                    done; \
                                    if kill -0 \"$pid\" 2>/dev/null; then fallback=1; fi; \
                                  fi; \
                                  if [ \"$fallback\" -eq 1 ]; then \
                                    printf '%s relaunch fallback: open rc=%s exe=%s\\n' \"$(date '+%Y-%m-%dT%H:%M:%S%z' 2>/dev/null || echo unknown-time)\" \"$rc\" \"$exe\" >> \"$log\" 2>/dev/null || true; \
                                    attempt=0; \
                                    while [ \"$attempt\" -lt 3 ]; do \
                                      attempt=$((attempt + 1)); \
                                      i=0; \
                                      while [ \"$i\" -lt 600 ] && kill -0 \"$pid\" 2>/dev/null; do \
                                        sleep 0.05; i=$((i + 1)); \
                                      done; \
                                      if [ \"$#\" -gt 0 ]; then \
                                        nohup \"$exe\" \"$@\" >> \"$log\" 2>&1 & \
                                      else \
                                        nohup \"$exe\" >> \"$log\" 2>&1 & \
                                      fi; \
                                      child=$!; \
                                      i=0; \
                                      while [ \"$i\" -lt 200 ] && kill -0 \"$child\" 2>/dev/null; do \
                                        sleep 0.05; i=$((i + 1)); \
                                      done; \
                                      if kill -0 \"$child\" 2>/dev/null; then \
                                        if ! kill -0 \"$pid\" 2>/dev/null; then break; fi; \
                                        i=0; \
                                        while [ \"$i\" -lt 600 ] && kill -0 \"$pid\" 2>/dev/null; do \
                                          sleep 0.05; i=$((i + 1)); \
                                        done; \
                                        if kill -0 \"$child\" 2>/dev/null; then break; fi; \
                                      fi; \
                                    done; \
                                  fi; \
                                  rm -f \"$status\"; if [ \"$default_log\" = 1 ]; then rm -f \"$log\"; fi; exit \"$rc\"";
                    match Command::new("/bin/sh")
                        .arg("-c")
                        .arg(script)
                        .arg("--")
                        .arg(&pid)
                        .arg(&bundle_root)
                        .arg(&status_path)
                        .arg(&exe)
                        .arg(&relaunch_log_arg)
                        .args(&args)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .process_group(0)
                        .spawn()
                    {
                        Ok(mut helper) => {
                            // Wait briefly for the helper's `ready` status
                            // before cleanup/exit (bounded: a helper that
                            // never signals is killed and the direct-spawn
                            // fallback below runs instead). Poll the child
                            // every iteration: a dead helper (spawn raced,
                            // lsregister/`printf ready` failed) must fall
                            // back immediately instead of burning the whole
                            // readiness window.
                            let mut helper_exited = false;
                            for _ in 0..100 {
                                if std::fs::read_to_string(&status_path)
                                    .is_ok_and(|text| text.trim() == "ready")
                                {
                                    helper_ready = true;
                                    break;
                                }
                                match helper.try_wait() {
                                    Ok(Some(_status)) => {
                                        helper_exited = true;
                                        break;
                                    }
                                    Ok(None) => {}
                                    Err(_) => {
                                        helper_exited = true;
                                        break;
                                    }
                                }
                                std::thread::sleep(std::time::Duration::from_millis(50));
                            }
                            if !helper_ready {
                                // Final status recheck after the last sleep,
                                // before any kill: a helper that became ready
                                // in the final interval must take the
                                // LaunchServices path, not be killed here.
                                if std::fs::read_to_string(&status_path)
                                    .is_ok_and(|text| text.trim() == "ready")
                                {
                                    helper_ready = true;
                                }
                            }
                            if !helper_ready {
                                tracing::warn!(
                                    "macOS relaunch helper did not signal readiness; \
                                     falling back to spawning the binary directly"
                                );
                                if !helper_exited {
                                    let _ = helper.kill();
                                }
                                let _ = helper.wait();
                                // The helper is gone (killed or already
                                // exited): remove its status file here — no
                                // later path of the helper's can.
                                let _ = std::fs::remove_file(&status_path);
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                "could not spawn the macOS relaunch helper ({err}); \
                                 falling back to spawning the binary directly"
                            );
                            let _ = std::fs::remove_file(&status_path);
                        }
                    }
                }
                if helper_ready {
                    // Parent exit path: remove the status file we created
                    // (the helper removes it again before its own exit —
                    // it recreates it briefly writing the open rc — and in
                    // the kill/fallback paths above this removal is the
                    // only one, the helper being gone).
                    if status_created {
                        let _ = std::fs::remove_file(&status_path);
                    }
                    app.cleanup_before_exit();
                    std::process::exit(0);
                }
                // Fallback (helper unavailable or never ready): spawn the
                // current binary directly, as Tauri's `restart_macos_app`
                // does, then exit into it. Release the singleton lock
                // (`cleanup_before_exit`) BEFORE spawning the child: the
                // child connects to the live singleton socket during its
                // setup, and against this still-live parent it would be
                // told another instance is running and exit — leaving
                // nothing relaunched once this parent then exits. The
                // helper path above avoids the race by waiting for this
                // parent's exit; the direct spawn cannot, so the lock
                // goes first (a failed spawn falls through to
                // `app.restart()` below, which relaunches regardless).
                if status_created {
                    let _ = std::fs::remove_file(&status_path);
                }
                app.cleanup_before_exit();
                let direct_spawned = Command::new(&exe)
                    .args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .process_group(0)
                    .spawn();
                if direct_spawned.is_ok() {
                    std::process::exit(0);
                }
                tracing::warn!(
                    "macOS relaunch fallback spawn failed: {:?}; using app.restart()",
                    direct_spawned.err()
                );
                if status_created {
                    let _ = std::fs::remove_file(&status_path);
                }
            }
        }
    }

    // Last resort before `app.restart()`: spawn the binary directly
    // through the same fallback resolution (see
    // `current_binary_with_fallback`). `app.restart()` resolves via
    // `current_binary` internally, so when that resolution is what
    // failed (symlink ancestor) it cannot relaunch either — the
    // direct spawn of the fallback-resolved exe can. Mirrors the
    // macOS direct-spawn fallback above (cleanup/lock release
    // BEFORE spawning, so the child does not connect to this still-
    // live parent's singleton socket and exit).
    if let Some(exe) = current_binary_with_fallback(app) {
        let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        app.cleanup_before_exit();
        let spawned = std::process::Command::new(&exe)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if spawned.is_ok() {
            std::process::exit(0);
        }
        tracing::warn!(
            "direct relaunch spawn of {:?} failed: {:?}; using app.restart()",
            exe,
            spawned.err()
        );
    }

    app.restart();
}

/// Caps the relaunch diagnostic log: an append-only file written by every
/// detached helper that ever fell back would grow without bound over the
/// app's lifetime. Over [`RELAUNCH_LOG_MAX_BYTES`] the file is truncated
/// to its last [`RELAUNCH_LOG_KEEP_BYTES`] bytes (the most recent
/// fallback attempts, which are the diagnostically useful tail).
/// Best-effort: any failure leaves the log as-is (the caller has already
/// probed the path writable, and the helper's redirects tolerate it).
#[cfg(target_os = "macos")]
fn rotate_relaunch_log(path: &std::path::Path) {
    const RELAUNCH_LOG_MAX_BYTES: u64 = 64 * 1024;
    const RELAUNCH_LOG_KEEP_BYTES: u64 = 32 * 1024;
    use std::io::{Read, Seek, SeekFrom, Write};
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() <= RELAUNCH_LOG_MAX_BYTES {
        return;
    }
    let mut file = match std::fs::OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(_) => return,
    };
    // Re-stat at read time (the sampled `meta.len()` above can be stale by
    // now): seek from the handle's current length, never the sample.
    let current_len = match file.metadata() {
        Ok(m) if m.len() > RELAUNCH_LOG_MAX_BYTES => m.len(),
        _ => return,
    };
    if file
        .seek(SeekFrom::Start(current_len - RELAUNCH_LOG_KEEP_BYTES))
        .is_err()
    {
        return;
    }
    let mut tail = Vec::new();
    if file.read_to_end(&mut tail).is_err() {
        return;
    }
    drop(file);
    // Atomic replace: write the tail to a sibling temp file and rename it
    // over the log, instead of truncating the live log in place (a crash
    // mid truncate+rewrite lost the whole tail, and a helper appending
    // during the rewrite raced the truncate). A failed rename leaves the
    // original log untouched; the temp is cleaned up.
    let tmp_path = {
        let mut name = path.as_os_str().to_owned();
        name.push(".rotate-tmp");
        std::path::PathBuf::from(name)
    };
    let write_tmp = (|| -> std::io::Result<()> {
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        out.write_all(&tail)?;
        out.sync_all()
    })();
    if write_tmp.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return;
    }
    if std::fs::rename(&tmp_path, path).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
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

/// The executable to direct-spawn for an updated macOS bundle: the
/// bundle's `CFBundleExecutable` (from `Contents/Info.plist`), which
/// is the name LaunchServices would run for the *new* bundle — the
/// running process's own binary name/path may be stale after an
/// update that renamed the executable. Falls back to `current_exe`
/// when the plist is missing/unreadable or names no plain file name.
#[cfg(target_os = "macos")]
fn macos_bundle_executable(
    bundle_root: &std::path::Path,
    current_exe: &std::path::Path,
) -> std::path::PathBuf {
    macos_bundle_executable_in(bundle_root, current_exe, None)
}

#[cfg(any(target_os = "macos", test))]
fn macos_bundle_executable_in(
    bundle_root: &std::path::Path,
    current_exe: &std::path::Path,
    plist_override: Option<&str>,
) -> std::path::PathBuf {
    let text = match plist_override {
        Some(text) => text.to_string(),
        None => {
            let plist = bundle_root.join("Contents").join("Info.plist");
            match std::fs::read_to_string(&plist) {
                Ok(text) => text,
                Err(_) => return current_exe.to_path_buf(),
            }
        }
    };
    let Some(name) = cf_bundle_executable_name(&text) else {
        return current_exe.to_path_buf();
    };
    bundle_root.join("Contents").join("MacOS").join(name)
}

/// Extracts the `CFBundleExecutable` string value from Info.plist
/// XML text with a proper (small) plist-dict parse: scan `<key>`
/// elements (whitespace/comments tolerated, key text
/// entity-decoded and trimmed), and for the matching key take the
/// NEXT element only — it must be a `<string>` (a non-string value,
/// or a string belonging to a later/nested entry, is not this
/// key's value). The string content is XML-entity decoded
/// (`&amp;`/`&lt;`/`&gt;`/`&quot;`/`&apos;`/`&#…;`/`&#x…;`), so an
/// executable legitimately named e.g. `Foo & Bar` (serialized
/// `Foo &amp; Bar`) resolves instead of spawning the raw entity
/// spelling. The decoded name must be a plain file name (no
/// separators, no `..`/`.`): `None` when absent or malformed.
#[cfg(any(target_os = "macos", test))]
fn cf_bundle_executable_name(plist_text: &str) -> Option<String> {
    fn decode_entities(raw: &str) -> Option<String> {
        let mut out = String::with_capacity(raw.len());
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '&' {
                out.push(c);
                continue;
            }
            let mut entity = String::new();
            let mut terminated = false;
            for next in chars.by_ref() {
                if next == ';' {
                    terminated = true;
                    break;
                }
                entity.push(next);
                if entity.len() > 12 {
                    return None;
                }
            }
            if !terminated {
                return None;
            }
            match entity.as_str() {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ => {
                    let cp = entity
                        .strip_prefix("#x")
                        .or_else(|| entity.strip_prefix("#X"))
                        .map(|hex| u32::from_str_radix(hex, 16).ok())
                        .or_else(|| entity.strip_prefix('#').map(|dec| dec.parse::<u32>().ok()))
                        .flatten()?;
                    out.push(char::from_u32(cp)?);
                }
            }
        }
        Some(out)
    }
    fn skip_ws_and_comments(mut rest: &str) -> &str {
        loop {
            let trimmed = rest.trim_start();
            match trimmed.strip_prefix("<!--") {
                Some(after) => match after.find("-->") {
                    Some(end) => rest = &after[end + 3..],
                    None => return trimmed,
                },
                None => return trimmed,
            }
        }
    }
    let mut rest = plist_text;
    loop {
        let key_at = rest.find("<key")?;
        let after_key = &rest[key_at + 4..];
        let tag_end = after_key.find('>')?;
        // A self-closing `<key/>` is not a dict key with text.
        if after_key[..tag_end].trim_end().ends_with('/') {
            rest = &after_key[tag_end + 1..];
            continue;
        }
        let content_and_rest = &after_key[tag_end + 1..];
        let close_at = content_and_rest.find("</key>")?;
        let key_text = decode_entities(content_and_rest[..close_at].trim())?;
        let after_close = &content_and_rest[close_at + "</key>".len()..];
        if key_text != "CFBundleExecutable" {
            rest = after_close;
            continue;
        }
        // The value is the NEXT element only.
        let value_rest = skip_ws_and_comments(after_close);
        let string_tag = value_rest.strip_prefix("<string")?;
        let open_end = string_tag.find('>')?;
        if string_tag[..open_end].trim_end().ends_with('/') {
            return None; // `<string/>`: empty value.
        }
        let content = &string_tag[open_end + 1..];
        let value_end = content.find("</string>")?;
        let name = decode_entities(content[..value_end].trim())?
            .trim()
            .to_string();
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
            || name == ".."
            || name == "."
        {
            return None;
        }
        return Some(name);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        cf_bundle_executable_name, macos_bundle_executable_in, manifest_verdict_for,
        ManifestVerdict,
    };

    #[test]
    fn cf_bundle_executable_resolves_from_info_plist() {
        let plist = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist><dict>\
             <key>CFBundleName</key><string>TruongPaper</string>\
             <key>CFBundleExecutable</key><string>TruongPaper Next</string>\
             </dict></plist>";
        assert_eq!(
            cf_bundle_executable_name(plist),
            Some("TruongPaper Next".to_string())
        );
        let bundle = std::path::Path::new("/tmp/TruongPaper.app");
        let current = std::path::Path::new("/tmp/TruongPaper.app/Contents/MacOS/old-name");
        assert_eq!(
            macos_bundle_executable_in(bundle, current, Some(plist)),
            bundle.join("Contents/MacOS/TruongPaper Next")
        );
        // Missing key, traversal, and separator names fall back.
        assert_eq!(cf_bundle_executable_name("<plist/>"), None);
        assert_eq!(
            cf_bundle_executable_name("<key>CFBundleExecutable</key><string>../evil</string>"),
            None
        );
        assert_eq!(
            macos_bundle_executable_in(bundle, current, Some("<plist/>")),
            current
        );
        // Proper parse: padded key text, comments between key and
        // value, and entity-decoded names (`&amp;`, numeric refs).
        assert_eq!(
            cf_bundle_executable_name(
                "<dict><key>\n  CFBundleExecutable\n</key><!-- c --><string>Foo &amp; Bar</string></dict>"
            ),
            Some("Foo & Bar".to_string())
        );
        assert_eq!(
            cf_bundle_executable_name(
                "<key>CFBundleExecutable</key><string>&#70;oo&#x20;Bar</string>"
            ),
            Some("Foo Bar".to_string())
        );
        // The value is the NEXT element only: a non-string value (or
        // a string from a later entry) is not this key's value.
        assert_eq!(
            cf_bundle_executable_name(
                "<key>CFBundleExecutable</key><integer>3</integer><key>Other</key><string>later</string>"
            ),
            None
        );
        // An entity decoding to a separator is still rejected.
        assert_eq!(
            cf_bundle_executable_name("<key>CFBundleExecutable</key><string>a&#47;b</string>"),
            None
        );
    }

    #[test]
    fn remote_release_shape_requires_version_and_platforms_or_url() {
        // Platform-independent: fixed lookup keys and an explicit
        // current version, so the verdicts are identical on every
        // host platform (including ones with no updater target keys).
        let keys = vec!["darwin-aarch64".to_string()];
        let mut platforms = serde_json::Map::new();
        platforms.insert(
            "darwin-aarch64".to_string(),
            serde_json::json!({
                "url": "https://example.com/app.tar.gz",
                "signature": "sig"
            }),
        );
        // Static form with a platform entry: healthy.
        assert_eq!(
            manifest_verdict_for(
                &serde_json::json!({
                    "version": "1.2.3",
                    "platforms": platforms,
                }),
                &keys,
                "1.0.0",
            ),
            ManifestVerdict::Ok
        );
        // Static form with no entry for the platform at a NEWER
        // version: the distinct platform-missing verdict (the
        // plugin's TargetsNotFound), not unparseable.
        let no_platform = serde_json::json!({
            "version": "1.2.3",
            "platforms": {
                "other-target": {
                    "url": "https://example.com/app.tar.gz",
                    "signature": "sig"
                }
            }
        });
        assert_eq!(
            manifest_verdict_for(&no_platform, &keys, "1.0.0"),
            ManifestVerdict::NoPlatformRelease
        );
        // The same no-platform manifest at or below the running
        // version is not an update, so the missing entry does not
        // matter (the plugin treats it as a quiet no-update).
        assert_eq!(
            manifest_verdict_for(&no_platform, &keys, "1.2.3"),
            ManifestVerdict::Ok
        );
        assert_eq!(
            manifest_verdict_for(&no_platform, &keys, "2.0.0"),
            ManifestVerdict::Ok
        );
        // Dynamic form: version + top-level url/signature.
        assert_eq!(
            manifest_verdict_for(
                &serde_json::json!({
                    "version": "1.2.3",
                    "url": "https://example.com/app.tar.gz",
                    "signature": "sig"
                }),
                &keys,
                "1.0.0",
            ),
            ManifestVerdict::Ok
        );
        // `name` is the plugin's version alias.
        assert_eq!(
            manifest_verdict_for(
                &serde_json::json!({
                    "name": "1.2.3",
                    "url": "https://example.com/app.tar.gz",
                    "signature": "sig"
                }),
                &keys,
                "1.0.0",
            ),
            ManifestVerdict::Ok
        );
        // A bare object, a missing platform/url, an unparseable version,
        // and non-objects are unparseable.
        for value in [
            serde_json::json!({}),
            serde_json::json!({"version": "1.2.3"}),
            serde_json::json!({
                "version": "not-a-version",
                "url": "https://example.com/app.tar.gz",
                "signature": "sig"
            }),
            serde_json::json!([{"version": "1.2.3"}]),
            serde_json::json!("ok"),
        ] {
            assert_eq!(
                manifest_verdict_for(&value, &keys, "1.0.0"),
                ManifestVerdict::Unparseable,
                "{value}"
            );
        }
    }
}
