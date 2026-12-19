// src-tauri/src/lib.rs
mod about;
pub mod accent;
pub mod audio_bridge;
mod auto_update;
pub mod commands;
pub mod controls;
pub mod data_dir;
pub mod data_home;
pub mod db;
pub mod desktop_host;
pub mod error_log;
pub mod gpu_select;
pub mod host;
pub mod models;
pub mod photo_caption;
mod photo_preview;
mod post_update;
pub mod power;
pub mod protocol;
pub mod quit;
pub mod scene_runtime;
pub mod scheduler;
pub mod secrets;
pub mod settings_file;
pub mod smart_pause;
pub mod state;
pub mod tray;
mod wallpaper_preview;
pub mod wallpaper_webview;

pub use state::AppState;

use commands::photo::PhotoServiceState;
use std::sync::Arc;
use tauri::Manager;

/// SQLite file inside `app_data_dir`.
pub const DB_FILE_NAME: &str = "truongpaper.db";

/// Logs the time since setup started at the end of each startup stage (`RUST_LOG=info`).
struct StartupClock(std::time::Instant);

impl StartupClock {
    fn mark(&self, stage: &str) {
        tracing::info!(
            "startup: {stage} at +{:.1} ms",
            self.0.elapsed().as_secs_f64() * 1000.0
        );
    }
}

/// Points the scene VFS at our own bundled stock-effect and shader-include implementations
/// (`resources/core-assets`, shipped through `bundle.resources`). Dev builds fall back to the
/// repository copy because resources are not copied next to the debug binary.
fn register_bundled_core_assets(app: &tauri::App) {
    let packaged = app
        .path()
        .resource_dir()
        .ok()
        .map(|dir| dir.join("core-assets").join("assets"))
        .filter(|dir| dir.is_dir());
    let dir = packaged.or_else(|| {
        let dev =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/core-assets/assets");
        (cfg!(debug_assertions) && dev.is_dir()).then_some(dev)
    });
    match dir {
        Some(dir) => truongpaper_we_formats::set_bundled_assets_dir(dir),
        None => {
            tracing::warn!("bundled core assets not found; stock effects need Wallpaper Engine")
        }
    }
}

/// Moves TruongPaper's files into its folder once (`TruongPaper` in Application Support on
/// Mac, in Local AppData on Windows, so hundreds of MB of wallpapers never roam with the user
/// profile). Older builds used the app-id folder: Local, and before that Roaming, on Windows.
fn data_layout(app: &tauri::App) -> Result<data_dir::Opened, Box<dyn std::error::Error>> {
    let path = app.path();
    let old = if cfg!(target_os = "windows") {
        vec![path.app_local_data_dir()?, path.app_data_dir()?]
    } else {
        vec![path.app_data_dir()?]
    };
    let local = path.app_local_data_dir()?;
    Ok(data_dir::open(&home(), &old, &local, DB_FILE_NAME))
}

/// TruongPaper's own folder: settings.json, data, cache and logs.
pub fn home() -> data_home::Home {
    data_home::Home::for_app(data_dir::HOME_NAME)
}

/// What an automatic update must not cut short: a Steam Workshop download or sign-in, or a
/// wallpaper being copied into the library.
async fn paper_busy_reason(app: tauri::AppHandle) -> Option<String> {
    let state = app.try_state::<AppState>()?;
    if state.steam.running_count() > 0 {
        return Some("A Steam Workshop download is running".into());
    }
    commands::library::imports_running().then(|| "A wallpaper is being imported".into())
}

/// What quitting would cut short: an update being installed, or [`paper_busy_reason`].
pub(crate) async fn quit_busy_reason(app: tauri::AppHandle) -> Option<String> {
    if commands::updater::installing() {
        return Some("An update is being installed".into());
    }
    paper_busy_reason(app).await
}

/// Argument the login item starts TruongPaper with: wallpapers start, Studio stays hidden.
const AUTOSTART_ARG: &str = "--autostart";

fn setup_app(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let clock = StartupClock(std::time::Instant::now());
    // settings.json (theme, last page, last version) before any window asks for it.
    let settings = settings_file::Settings::load(home().settings_file());
    settings_file::import_theme_txt(&settings, app.handle());
    app.manage(settings);
    app.manage(std::sync::Arc::new(
        quit::QuitGuard::new(|app| app.exit(0)).busy_when(quit_busy_reason),
    ));
    #[cfg(target_os = "macos")]
    quit::install_mac_menu(app.handle())?;
    // Studio is only built when it is opened, so a login start never loads it. After an in-app
    // update it opens even if the old copy was started at login.
    match post_update::take(app.handle()) {
        Some(post_update::Relaunch::Open) => tray::show_studio(app.handle()),
        // An automatic update came back as it was: Studio open without taking focus, or not
        // open at all.
        Some(post_update::Relaunch::Background) => tray::show_studio_in_background(app.handle()),
        Some(post_update::Relaunch::Hidden) => {}
        None if !std::env::args().any(|a| a == AUTOSTART_ARG) => tray::show_studio(app.handle()),
        None => {}
    }
    register_bundled_core_assets(app);
    let data_dir::Opened {
        layout,
        moved_from,
        error,
    } = data_layout(app)?;
    if let Some(error) = &error {
        tracing::error!("could not move app data into the TruongPaper folder: {error}");
    }
    let _ = home().ensure_dirs();
    app.manage(data_home::DataFolder(layout.home.clone()));
    let app_data_dir = layout.data.clone();
    std::fs::create_dir_all(&app_data_dir)?;
    let existing_install = app_data_dir.join(DB_FILE_NAME).is_file();
    let conn = truongpaper_core::open_and_initialize_db(&app_data_dir.join(DB_FILE_NAME))?;
    if existing_install {
        match truongpaper_core::keep_all_photos_pool_of_earlier_install(&conn) {
            Ok(true) => tracing::info!("kept this install on all public photos"),
            Ok(false) => {}
            Err(err) => tracing::warn!("could not keep the photo pool: {err}"),
        }
    }
    if let Some(old) = &moved_from {
        match data_dir::rewrite_moved_paths(&conn, old, &app_data_dir) {
            Ok(n) => tracing::info!(
                "moved app data from {} to {} ({n} library paths updated)",
                old.display(),
                app_data_dir.display()
            ),
            Err(err) => tracing::warn!("could not update library paths after the move: {err}"),
        }
    }
    clock.mark("database ready");
    let http = reqwest::Client::builder()
        .user_agent(concat!("TruongPaper/", env!("CARGO_PKG_VERSION")))
        // Connect and idle limits rather than a total one: photos are several MB, and a 60 s
        // total timeout made the 10-30 MB originals the API used to serve fail every time on
        // connections under about 4 Mbit/s. The `gzip` and `brotli` features make every request
        // send `Accept-Encoding: gzip, br` and decode the reply (the paginated photo list is a
        // few hundred KB of JSON per refresh, a fraction of that compressed).
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(30))
        .build()?;
    clock.mark("http client ready");

    scene_runtime::set_script_storage_root(app_data_dir.join("scene-storage"));
    let state = AppState::new(conn, layout.clone(), http.clone());
    if cfg!(target_os = "windows") {
        let conn = state.db.lock();
        let mut settings = state.settings.lock();
        if state::migrate_legacy_hotkeys(&conn, &mut settings) {
            tracing::info!("default hotkeys now include Shift (AltGr is Ctrl+Alt on Windows)");
        }
    }
    {
        let conn = state.db.lock();
        let mut settings = state.settings.lock();
        if state::migrate_render_gpu_auto(&conn, &mut settings) {
            tracing::info!("wallpapers now draw on the GPU the displays are connected to");
        }
        if state::migrate_photo_downloads_unlimited(&conn, &mut settings) {
            tracing::info!("photo downloads moved off the old one-a-day default");
        }
        if state::migrate_photo_downloads_budget(&conn, &mut settings) {
            tracing::info!("photo downloads now use a daily budget; rotation reuses cached photos");
        }
        if state::migrate_photo_cache_default(&conn, &mut settings) {
            tracing::info!("photo cache default raised to 2 GB");
        }
    }
    // Windows ids used to be GDI names (`\\.\DISPLAY5`); carry their data over to stable ids.
    // Once only: a later run could otherwise move a disconnected monitor's old row onto a
    // different monitor that inherited its GDI number.
    if cfg!(target_os = "windows") {
        let conn = state.db.lock();
        let done = truongpaper_core::get_setting::<bool>(&conn, "monitor_ids_migrated")
            .ok()
            .flatten()
            .unwrap_or(false);
        if !done {
            match controls::migrate_monitor_ids(&conn, &controls::legacy_monitor_id_renames()) {
                Ok(n) => {
                    if n > 0 {
                        tracing::info!("moved {n} per-display records to stable monitor ids");
                    }
                    let _ = truongpaper_core::set_setting(&conn, "monitor_ids_migrated", &true);
                }
                Err(err) => {
                    tracing::warn!("could not move per-display records to stable ids: {err}")
                }
            }
        }
    }
    // Pause and display volumes survive restarts; restore them before any renderer starts.
    controls::restore_persisted(&state.db.lock(), &state.host);
    let hotkeys = {
        let s = state.settings.lock();
        (s.next_hotkey.clone(), s.pause_hotkey.clone())
    };
    let photo =
        PhotoServiceState::new(state.db.clone(), app_data_dir, http, state.settings.clone());
    let (settings, host) = (state.settings.clone(), state.host.clone());
    let (photo_db, photo_dir) = (photo.db.clone(), photo.app_data_dir.clone());
    app.manage(state);
    app.manage(photo);
    controls::listen_selected_monitor(app.handle());
    // Rewrite an existing login item so it carries `--autostart` (older builds registered it
    // without, which opened Studio at every sign-in).
    if settings.lock().launch_at_login {
        use tauri_plugin_autostart::ManagerExt;
        if let Err(err) = app.autolaunch().enable() {
            tracing::debug!("could not refresh the login item: {err}");
        }
    }
    clock.mark("state restored");

    // Critical path to the first frame: the live runtimes. Web / Video webview windows + their
    // bridge, then the desktop render thread (photos and scenes). Both stop on
    // `AppState::shutdown_now`.
    wallpaper_webview::start(app.handle().clone(), host.clone());
    desktop_host::start(app.handle().clone(), host.clone(), settings.clone());
    clock.mark("render threads started");

    // Everything below is not needed for the first frame, so it runs while the render thread
    // is already setting up wgpu and decoding the first photo. Library scans, Steam sync,
    // catalog fetches and cache eviction are not started here at all: they only run when the
    // UI asks for them.
    tray::setup_system_tray(app.handle())?;
    controls::register_startup_hotkeys(app.handle(), &hotkeys.0, &hotkeys.1);
    power::start(app.handle());
    smart_pause::spawn(app.handle().clone(), settings, host);
    #[cfg(target_os = "windows")]
    commands::lock_screen::start_sync(app.handle());
    if moved_from.is_some() {
        commands::lock_screen::reapply_after_move(app.handle());
    }
    scheduler::spawn(app.handle().clone());
    let auto_updater = auto_update::AutoUpdater::load(&layout.auto_update);
    app.manage(Arc::clone(&auto_updater));
    auto_update::start(
        app.handle(),
        auto_updater,
        auto_update::busy_check(paper_busy_reason),
        auto_update::installer(|app| async move {
            commands::updater::install_update(app, true)
                .await
                .map_err(|e| e.message)
        }),
    );
    tauri::async_runtime::spawn_blocking(move || {
        match commands::photo::drop_cached_photos_without_camera_settings(&photo_db, &photo_dir) {
            Ok(0) => {}
            Ok(n) => tracing::info!("dropped {n} cached photos without camera settings"),
            Err(err) => tracing::warn!("could not refresh cached photos: {err}"),
        }
    });
    clock.mark("setup finished");
    Ok(())
}

/// What the main window keeps between launches: size, position and maximized.
pub(crate) const WINDOW_STATE: tauri_plugin_window_state::StateFlags =
    tauri_plugin_window_state::StateFlags::SIZE
        .union(tauri_plugin_window_state::StateFlags::POSITION)
        .union(tauri_plugin_window_state::StateFlags::MAXIMIZED);

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run(log: std::sync::Arc<error_log::ErrorLog>) {
    let context = tauri::generate_context!();
    #[cfg(target_os = "macos")]
    let context = {
        let mut context = context;
        if let Some(studio) = context
            .config_mut()
            .app
            .windows
            .iter_mut()
            .find(|w| w.label == "main")
        {
            studio.decorations = true;
            studio.title_bar_style = tauri::TitleBarStyle::Overlay;
            studio.hidden_title = true;
            studio.traffic_light_position =
                Some(tauri::utils::config::LogicalPosition { x: 20.0, y: 22.0 });
        }
        context
    };
    let app = tauri::Builder::default()
        // First, as Tauri recommends: a second launch hands over before other plugins start.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !args.iter().any(|a| a == AUTOSTART_ARG) {
                tray::show_studio(app);
            }
        }))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![AUTOSTART_ARG]),
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(WINDOW_STATE)
                .with_filter(|label| label == "main")
                .build(),
        )
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    controls::on_shortcut(app, shortcut, event.state());
                })
                .build(),
        )
        .register_asynchronous_uri_scheme_protocol(
            protocol::WPE_SCHEME,
            |ctx, request, responder| {
                let host = ctx
                    .app_handle()
                    .try_state::<AppState>()
                    .map(|s| s.host.clone());
                let label = ctx.webview_label().to_string();
                // File reads (videos can be hundreds of MB) stay off the webview thread.
                tauri::async_runtime::spawn_blocking(move || {
                    responder.respond(protocol::serve(host.as_deref(), &label, request));
                });
            },
        )
        .register_asynchronous_uri_scheme_protocol(
            photo_preview::SCHEME,
            |ctx, request, responder| {
                let state = if matches!(ctx.webview_label(), "main" | "tray-popover") {
                    ctx.app_handle()
                        .try_state::<PhotoServiceState>()
                        .map(|state| state.inner().clone())
                } else {
                    None
                };
                tauri::async_runtime::spawn(async move {
                    responder.respond(photo_preview::serve(state, request).await);
                });
            },
        )
        .register_asynchronous_uri_scheme_protocol(
            wallpaper_preview::SCHEME,
            |ctx, request, responder| {
                let preview = if matches!(ctx.webview_label(), "main" | "tray-popover") {
                    ctx.app_handle()
                        .try_state::<state::AppState>()
                        .map(|state| wallpaper_preview::PreviewContext {
                            db: state.db.clone(),
                            cache_dir: wallpaper_preview::cache_dir(&state.layout.cache),
                        })
                } else {
                    None
                };
                tauri::async_runtime::spawn(async move {
                    responder.respond(wallpaper_preview::serve(preview, request).await);
                });
            },
        )
        .setup(move |app| {
            app.manage(log);
            setup_app(app)
        })
        .invoke_handler(tauri::generate_handler![
            settings_file::get_theme,
            settings_file::set_theme,
            about::about_info,
            about::open_data_folder,
            about::open_release_notes,
            about::take_version_change,
            // --- Photo API & Cache ---
            commands::photo::photo_get_status,
            commands::photo::photo_list_saved,
            commands::photo::photo_fetch_public_catalog,
            commands::photo::photo_rotate_next,
            commands::photo::photo_trigger_refill,
            commands::photo::photo_retry_now,
            commands::photo::photo_add_album,
            commands::photo::photo_list_albums,
            commands::photo::photo_toggle_album,
            commands::photo::photo_remove_album,
            commands::photo::photo_set_filter,
            commands::photo::photo_set_favorite,
            commands::photo::photo_apply_favorite,
            commands::photo::photo_blacklist_and_skip,
            commands::photo::photo_set_cache_limit,
            commands::photo::photo_clear_cache,
            commands::photo::photo_reset_history,
            // --- Steam Workshop & Wallpaper Engine ---
            commands::steam::steam_browse_workshop,
            commands::steam::steam_guest_availability,
            commands::steam::steam_inspect_url,
            commands::steam::steam_download_workshop_item,
            commands::steam::steam_login_qr,
            commands::steam::steam_login_credentials,
            commands::steam::steam_submit_2fa_code,
            commands::steam::steam_logout,
            commands::steam::steam_cancel_login,
            commands::steam::steam_cancel_download,
            commands::steam::steam_account,
            commands::steam::steam_sync_local_folders,
            commands::library::library_list_wallpapers,
            commands::library::library_delete_wallpaper,
            commands::library::library_import_local,
            commands::library::library_set_favorite,
            // --- Monitor, Playback & Property Customization ---
            commands::monitor::monitors_list,
            commands::monitor::monitor_apply_wallpaper,
            commands::lock_screen::wallpaper_set_lock_screen,
            commands::monitor::monitor_update_property,
            commands::monitor::monitor_update_adjustments,
            commands::library::wallpaper_save_preset,
            commands::library::wallpaper_apply_preset,
            commands::backup::wallpaper_list_presets,
            commands::monitor::playback_set_paused,
            controls::playback_next,
            controls::show_studio,
            audio_bridge::audio_capture_status,
            commands::monitor::monitor_set_volume,
            commands::monitor::wallpaper_application_approved,
            commands::monitor::wallpaper_approve_application,
            // --- Playlists, Auto-Updater & Global Settings ---
            commands::playlist::playlist_list,
            commands::playlist::playlist_save,
            commands::playlist::playlist_delete,
            commands::settings::settings_get,
            commands::settings::settings_update,
            commands::settings::gpu_list_adapters,
            commands::updater::update_feed_status,
            commands::updater::check_update_feed,
            commands::updater::install_native_update,
            commands::updater::restart_app_after_update,
            auto_update::get_auto_update,
            auto_update::set_auto_update,
            auto_update::set_auto_update_busy,
            commands::runtime::runtime_get_memory_usage,
            commands::backup::backup_export,
            commands::backup::backup_import,
            commands::backup::playlist_export,
            quit::request_quit,
            error_log::log_error,
            error_log::recent_errors,
            settings_file::settings_all,
            settings_file::settings_set,
        ])
        .build(context)
        .expect("error while building TruongPaper Tauri application");

    app.run(|handle, event| match event {
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen { .. } => tray::show_studio(handle),
        // Without Studio, closing the last other window (tray popover, a Web wallpaper) would
        // quit; TruongPaper keeps running in the tray. Quit asks with a code and still exits.
        tauri::RunEvent::ExitRequested {
            code: None, api, ..
        } => api.prevent_exit(),
        tauri::RunEvent::Exit => {
            if let Some(state) = handle.try_state::<AppState>() {
                state.shutdown_now();
            }
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    /// Command names registered in `generate_handler!` above.
    fn registered_commands() -> BTreeSet<String> {
        let src = include_str!("lib.rs");
        let start = src.find("generate_handler![").expect("handler list") + 18;
        let end = start + src[start..].find(']').expect("handler list end");
        src[start..end]
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("//"))
            .map(|l| {
                l.trim_end_matches(',')
                    .rsplit("::")
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    /// The frontend's IPC registry (`src/types/ipc.ts`), the single list of commands and events.
    const IPC_TS: &str = include_str!("../../src/types/ipc.ts");

    /// Quoted names inside `export const <name> = [ ... ] as const;` of `ipc.ts`.
    fn ipc_ts_list(name: &str) -> BTreeSet<String> {
        let start = IPC_TS
            .find(&format!("export const {name} = ["))
            .unwrap_or_else(|| panic!("{name} in ipc.ts"));
        let body = &IPC_TS[start..];
        let body = &body[..body.find("] as const").expect("end of list")];
        body.lines()
            .map(str::trim)
            .filter(|l| l.starts_with('\''))
            .filter_map(|l| l.split('\'').nth(1).map(str::to_string))
            .collect()
    }

    #[test]
    fn registered_commands_match_the_frontend_registry() {
        let listed = ipc_ts_list("IPC_COMMANDS");
        assert!(listed.len() > 50, "IPC_COMMANDS parse: {listed:?}");
        assert_eq!(registered_commands(), listed);
    }

    #[test]
    fn event_names_match_the_frontend_registry() {
        let listed = ipc_ts_list("IPC_EVENTS");
        for name in [
            crate::models::EVENT_WALLPAPER_CHANGED,
            crate::models::EVENT_PHOTO_QUEUE_UPDATED,
            crate::models::EVENT_SETTINGS_CHANGED,
            crate::models::EVENT_STEAM_DOWNLOAD_PROGRESS,
            crate::models::EVENT_STEAM_QR_MATRIX,
            crate::models::EVENT_STEAM_NEED_2FA,
            crate::models::EVENT_POLICY_STATE_CHANGED,
            crate::models::EVENT_PLAYBACK_PAUSE_CHANGED,
            crate::models::EVENT_SYSTEM_POWER,
        ] {
            assert!(listed.contains(name), "{name} not in IPC_EVENTS");
        }
    }

    #[test]
    fn tauri_config_has_required_windows_and_csp() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let csp = conf["app"]["security"]["csp"].as_str().unwrap();
        let img_src = csp
            .split(';')
            .map(str::trim)
            .find(|d| d.starts_with("img-src"))
            .unwrap();
        assert!(img_src.contains("https://*.cloudfront.net"));
        assert!(img_src.contains("https://*.steamusercontent.com"));
        let labels: Vec<&str> = conf["app"]["windows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["label"].as_str().unwrap())
            .collect();
        // The tray popover is built on first use (`tray.rs`), not at launch.
        assert_eq!(labels, ["main"]);

        assert_eq!(
            capability(include_str!("../capabilities/main.json"))["windows"],
            serde_json::json!(["main"])
        );
        assert_eq!(
            capability(include_str!("../capabilities/tray.json"))["windows"],
            serde_json::json!(["tray-popover"])
        );
    }

    fn capability(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap()
    }

    /// `allow-<command>` permissions granted by a capability file.
    fn granted_commands(text: &str) -> BTreeSet<String> {
        capability(text)["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p.as_str())
            .filter(|p| p.starts_with("allow-"))
            .map(str::to_string)
            .collect()
    }

    /// Command names in the `APP_COMMANDS` app ACL manifest of `build.rs`.
    fn manifest_commands() -> BTreeSet<String> {
        let src = include_str!("../build.rs");
        let start = src
            .find("APP_COMMANDS: &[&str] = &[")
            .expect("APP_COMMANDS");
        let end = start + src[start..].find("];").expect("APP_COMMANDS end");
        src[start..end]
            .split('"')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn app_acl_manifest_covers_every_registered_command() {
        // With an app manifest Tauri ACL-checks every app command, so a command missing here
        // would be unreachable from the Studio, and one missing from the handler list would
        // grant a permission for nothing.
        assert_eq!(manifest_commands(), registered_commands());

        let granted = granted_commands(include_str!("../capabilities/main.json"));
        let expected: BTreeSet<String> = registered_commands()
            .iter()
            .filter(|c| !TRAY_ONLY_COMMANDS.contains(&c.as_str()))
            .map(|c| format!("allow-{}", c.replace('_', "-")))
            .collect();
        assert_eq!(granted, expected);
    }

    /// Commands only the tray popover may call.
    const TRAY_ONLY_COMMANDS: &[&str] = &["show_studio"];

    #[test]
    fn tray_capability_is_a_small_subset_of_studio() {
        let mut studio = granted_commands(include_str!("../capabilities/main.json"));
        studio.extend(
            TRAY_ONLY_COMMANDS
                .iter()
                .map(|c| format!("allow-{}", c.replace('_', "-"))),
        );
        let tray_text = include_str!("../capabilities/tray.json");
        let tray = granted_commands(tray_text);
        assert!(tray.is_subset(&studio));
        // What TrayApp / the store call from the popover; anything else must stay Studio-only.
        let needed: BTreeSet<String> = [
            "photo_get_status",
            "photo_rotate_next",
            "photo_retry_now",
            "photo_set_favorite",
            "photo_blacklist_and_skip",
            "steam_account",
            "library_list_wallpapers",
            "monitors_list",
            "monitor_apply_wallpaper",
            "playback_set_paused",
            "playback_next",
            "playlist_list",
            "settings_get",
            "settings_update",
            "show_studio",
            "get_theme",
            // appShell.ts: errors go to the error log, Ctrl+Q quits.
            "log_error",
            "request_quit",
        ]
        .iter()
        .map(|c| format!("allow-{}", c.replace('_', "-")))
        .collect();
        assert_eq!(tray, needed);
        let all = capability(tray_text)["permissions"].to_string();
        for forbidden in [
            "dialog:",
            "updater:",
            "autostart:",
            "process:",
            "allow-close",
            "allow-minimize",
            "shell:default",
        ] {
            assert!(!all.contains(forbidden), "tray must not grant {forbidden}");
        }
    }

    #[test]
    fn no_capability_reaches_wallpaper_webviews() {
        // `wallpaper-*` windows run untrusted Workshop JavaScript: no capability file may name
        // them, directly or through a glob pattern.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("capabilities");
        let mut files = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let caps: serde_json::Value = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("{} is not JSON: {e}", path.display()));
            files += 1;
            for key in ["windows", "webviews"] {
                for w in caps[key].as_array().into_iter().flatten() {
                    let w = w.as_str().unwrap_or_default();
                    assert!(
                        !w.contains(['*', '?', '[']) && !w.starts_with("wallpaper"),
                        "{} grants {key} '{w}'",
                        path.display()
                    );
                }
            }
            assert!(caps.get("remote").is_none(), "no remote capabilities");
        }
        assert!(files >= 1);
        let label = crate::wallpaper_webview::wallpaper_window_label("DISPLAY-1");
        assert!(!["main", "tray-popover"].contains(&label.as_str()));
    }
}
