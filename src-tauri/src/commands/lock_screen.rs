//! Publish a still of the selected wallpaper through the system personalization API.

use crate::commands::library::is_strictly_within;
use crate::commands::monitor::{lock_monitor_apply, validate_monitor_id};
use crate::host::{ActiveRuntime, WallpaperHost};
use crate::{db, AppState};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, State};

static SET_LOCK_SCREEN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(target_os = "windows")]
mod sync {
    use super::*;
    use crate::commands::monitor::live_monitors;
    use crate::models::EVENT_WALLPAPER_CHANGED;
    use std::sync::Arc;
    use tauri::{Listener, Manager};
    use tokio::sync::Notify;

    struct SyncRequest(Arc<Notify>);

    pub fn start(app: &AppHandle) {
        let pending = Arc::new(Notify::new());
        app.manage(SyncRequest(pending.clone()));
        let app = app.clone();
        // Changing Span can replace the primary's visible source without a new assignment.
        for event in [
            EVENT_WALLPAPER_CHANGED,
            crate::desktop_host::EVENT_MONITORS_CHANGED,
        ] {
            let on_event = app.clone();
            app.listen(event, move |_| {
                if on_event
                    .state::<AppState>()
                    .settings
                    .lock()
                    .sync_lock_screen
                {
                    request(&on_event);
                }
            });
        }
        tauri::async_runtime::spawn(async move {
            let mut last = None;
            loop {
                pending.notified().await;
                let state = app.state::<AppState>();
                if !state.settings.lock().sync_lock_screen {
                    last = None;
                    continue;
                }
                if let Err(error) = update(&app, &state, &mut last).await {
                    tracing::warn!("could not sync lock screen: {error}");
                }
            }
        });
    }

    pub fn request(app: &AppHandle) {
        if let Some(pending) = app.try_state::<SyncRequest>() {
            pending.0.notify_one();
        }
    }

    async fn update(
        app: &AppHandle,
        state: &AppState,
        last: &mut Option<(String, u64)>,
    ) -> Result<(), String> {
        let _setting = SET_LOCK_SCREEN.lock().await;
        if !state.settings.lock().sync_lock_screen {
            return Ok(());
        }
        let Some(monitor) = live_monitors(app).into_iter().find(|m| m.is_primary) else {
            return Ok(());
        };
        let Ok((key, source)) = capture_source(state, &monitor.id).await else {
            // Some wallpapers have no local still. Leave the last usable image in place.
            return Ok(());
        };
        if last.as_ref() == Some(&key) {
            return Ok(());
        }
        let folder = state.app_data_dir.join("lock-screen").join("sync");
        let output = prepare_output(source, folder.clone()).await?;
        // Encoding may take a while. A wallpaper change queues another pass, so drop this
        // result when the monitor already shows something else.
        if !state.settings.lock().sync_lock_screen
            || !source_is_current(&state.host, &monitor.id, &key)
        {
            let _ = tokio::fs::remove_file(&output).await;
            return Ok(());
        }
        if let Err(error) = apply_still(app.clone(), output.clone()).await {
            let _ = tokio::fs::remove_file(&output).await;
            return Err(error);
        }
        *last = Some(key);
        // Keep the image Windows currently references; replace it with a new filename each time.
        remove_other_stills(&folder, &output).await;
        Ok(())
    }
}

/// Deletes the stills in `folder` made before `keep`, the one the system now references.
async fn remove_other_stills(folder: &Path, keep: &Path) {
    if let Ok(mut files) = tokio::fs::read_dir(folder).await {
        while let Ok(Some(file)) = files.next_entry().await {
            let path = file.path();
            if path != keep && is_generated_still(&path) {
                let _ = tokio::fs::remove_file(path).await;
            }
        }
    }
}

fn is_generated_still(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("wallpaper-")?.strip_suffix(".jpg"))
        .and_then(|name| name.split_once('-'))
        .is_some_and(|(pid, millis)| pid.parse::<u32>().is_ok() && millis.parse::<u64>().is_ok())
}

#[cfg(target_os = "windows")]
pub(crate) use sync::{request as request_sync, start as start_sync};

/// After the data folder moved, sets the lock screen picture again from its new place. On Mac
/// the old folder links to the new one, so the system's choice keeps working as it is.
pub(crate) fn reapply_after_move(app: &AppHandle) {
    #[cfg(target_os = "windows")]
    {
        use tauri::Manager;
        let state = app.state::<AppState>();
        if state.settings.lock().sync_lock_screen {
            sync::request(app);
            return;
        }
        let folder = state.app_data_dir.join("lock-screen");
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let _setting = SET_LOCK_SCREEN.lock().await;
            let Some(still) = newest_still(&folder) else {
                return;
            };
            if let Err(error) = apply_still(app, still).await {
                tracing::warn!("could not set the lock screen again after the move: {error}");
            }
        });
    }
    #[cfg(not(target_os = "windows"))]
    let _ = app;
}

/// The still made last in `folder`, the one the lock screen shows.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn newest_still(folder: &Path) -> Option<PathBuf> {
    fs::read_dir(folder)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_generated_still(path))
        .filter_map(|path| Some((fs::metadata(&path).ok()?.modified().ok()?, path)))
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, path)| path)
}

/// Longest edge of the lock screen still.
const STILL_MAX_EDGE: u32 = 3840;

fn prepare_still(source: &Path, output: &Path) -> anyhow::Result<()> {
    // Shrunk while decoding, so a large photo is never held at full size in several copies.
    let decoded =
        truongpaper_photo_api::decode_photo_for_wgpu_fitted(source, STILL_MAX_EDGE, |(w, h)| {
            let longest = w.max(h).max(1);
            if longest <= STILL_MAX_EDGE {
                return (w, h);
            }
            let scale = STILL_MAX_EDGE as f64 / longest as f64;
            (
                ((w as f64 * scale).round() as u32).max(1),
                ((h as f64 * scale).round() as u32).max(1),
            )
        })?;
    let image = image::DynamicImage::ImageRgba8(decoded.rgba).into_rgb8();
    let mut writer = BufWriter::new(fs::File::create_new(output)?);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, 90).encode_image(&image)?;
    writer.flush()?;
    Ok(())
}

#[tauri::command]
pub async fn wallpaper_set_lock_screen(
    app: AppHandle,
    state: State<'_, AppState>,
    monitor_id: String,
) -> Result<(), String> {
    validate_monitor_id(&monitor_id)?;
    let _setting = SET_LOCK_SCREEN.lock().await;
    let (key, source) = capture_source(&state, &monitor_id).await?;
    let folder = state.app_data_dir.join("lock-screen");
    let output = prepare_output(source, folder.clone()).await?;
    if !source_is_current(&state.host, &monitor_id, &key) {
        let _ = tokio::fs::remove_file(&output).await;
        return Err("The wallpaper changed. Try again.".into());
    }
    if let Err(error) = apply_still(app, output.clone()).await {
        let _ = tokio::fs::remove_file(&output).await;
        return Err(error);
    }
    remove_other_stills(&folder, &output).await;
    Ok(())
}

fn source_is_current(host: &WallpaperHost, monitor_id: &str, key: &(String, u64)) -> bool {
    host.route_apply(monitor_id, true) == key.0
        && host
            .monitor(&key.0)
            .is_some_and(|rt| rt.generation == key.1 && !rt.photo_was_hidden(Some(key.1)))
}

async fn capture_source(
    state: &AppState,
    monitor_id: &str,
) -> Result<((String, u64), PathBuf), String> {
    let shown = state.host.route_apply(monitor_id, true);
    let _apply = lock_monitor_apply(&shown).await;
    if state.host.route_apply(monitor_id, true) != shown {
        return Err("The wallpaper changed. Try again.".into());
    }
    let runtime = state
        .host
        .monitor(&shown)
        .filter(|rt| !rt.photo_was_hidden(Some(rt.generation)))
        .ok_or("No wallpaper is active on this display")?;
    let path = match runtime.active {
        ActiveRuntime::Photo { path: Some(path) } => path,
        ActiveRuntime::None | ActiveRuntime::Photo { path: None } => {
            return Err("No wallpaper is active on this display".into());
        }
        _ => {
            let id = runtime
                .wallpaper_id
                .ok_or("No wallpaper is active on this display")?;
            let row = db::get_wallpaper(&state.db.lock(), &id)?
                .ok_or("Wallpaper is no longer installed")?;
            let path = row
                .preview_path
                .map(PathBuf::from)
                .ok_or("This wallpaper has no preview image")?;
            if !is_strictly_within(&path, Path::new(&row.install_dir)) {
                return Err("This wallpaper has no local preview image".into());
            }
            path
        }
    };
    Ok(((shown, runtime.generation), path))
}

async fn prepare_output(source: PathBuf, folder: PathBuf) -> Result<PathBuf, String> {
    let output = folder.join(format!(
        "wallpaper-{}-{}.jpg",
        std::process::id(),
        truongpaper_core::now_ms()
    ));
    let still = output.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        fs::create_dir_all(&folder)?;
        prepare_still(&source, &still)
    })
    .await
    .map_err(|err| err.to_string())?;
    if let Err(error) = prepared {
        let _ = tokio::fs::remove_file(&output).await;
        return Err(format!("Could not prepare a wallpaper image: {error}"));
    }
    Ok(output)
}

#[cfg(target_os = "macos")]
async fn apply_still(app: AppHandle, output: PathBuf) -> Result<(), String> {
    let (send, receive) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let result = objc2::MainThreadMarker::new()
            .ok_or_else(|| "Could not access the macOS wallpaper settings".into())
            .map(|mtm| truongpaper_platform::mac_desktop::reveal_system_wallpaper(mtm, &output));
        let _ = send.send(result);
    })
    .map_err(|err| err.to_string())?;
    receive.await.map_err(|err| err.to_string())?
}

#[cfg(target_os = "windows")]
async fn apply_still(_: AppHandle, output: PathBuf) -> Result<(), String> {
    tokio::task::spawn_blocking(move || -> windows::core::Result<()> {
        use windows::core::HSTRING;
        use windows::Storage::StorageFile;
        use windows::System::UserProfile::LockScreen;
        use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

        // SAFETY: both operations run on this blocking thread, with a balanced WinRT apartment.
        // A reused pool thread may already be in another apartment (RPC_E_CHANGED_MODE): it is
        // usable as is, and the apartment is not ours to uninitialize.
        let owns_apartment = match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
            Ok(()) => true,
            Err(err) if err.code() == windows::Win32::Foundation::RPC_E_CHANGED_MODE => false,
            Err(err) => return Err(err),
        };
        // StorageFile rejects forward slashes.
        let output = PathBuf::from(output.to_string_lossy().replace('/', "\\"));
        let result = (|| {
            let image =
                StorageFile::GetFileFromPathAsync(&HSTRING::from(output.as_os_str()))?.join()?;
            LockScreen::SetImageFileAsync(&image)?.join()
        })();
        if owns_apartment {
            unsafe { RoUninitialize() };
        }
        result
    })
    .await
    .map_err(|err| err.to_string())?
    .map_err(|err| format!("Windows could not set the lock screen image: {err}"))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
async fn apply_still(_: AppHandle, _: PathBuf) -> Result<(), String> {
    Err("System wallpaper integration is available on macOS and Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lock_screen_follows_the_visible_span_and_rejects_stale_stills() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let state = AppState::new(
            crate::state::test_db(),
            crate::data_dir::Layout {
                home: home.to_owned(),
                data: home.join("data"),
                cache: home.join("cache"),
                auto_update: home.join("auto_update.json"),
            },
            reqwest::Client::new(),
        );
        let host = &state.host;
        for (name, color) in [("primary.jpg", [255, 0, 0]), ("second.jpg", [0, 0, 255])] {
            image::RgbImage::from_pixel(16, 16, image::Rgb(color))
                .save(home.join(name))
                .unwrap();
        }
        let a = host.set_photo("primary", home.join("primary.jpg"), None);
        let b = host.set_photo("second", home.join("second.jpg"), None);
        host.set_span_source(Some("second".into()));
        let (key, path) = capture_source(&state, "primary").await.unwrap();
        assert_eq!(path, home.join("second.jpg"));
        assert_eq!(key, ("second".into(), b));
        assert!(source_is_current(host, "primary", &key));
        let output = prepare_output(path, home.join("stills")).await.unwrap();
        let still = image::open(output).unwrap().to_rgb8();
        assert!(
            still.get_pixel(0, 0)[2] > 240,
            "the visible wallpaper is blue"
        );
        host.set_span_source(None);
        assert!(!source_is_current(host, "primary", &key));
        let (key, path) = capture_source(&state, "primary").await.unwrap();
        assert_eq!(path, home.join("primary.jpg"));
        assert_eq!(key, ("primary".into(), a));
        host.set_span_source(Some("primary".into()));
        assert_eq!(capture_source(&state, "second").await.unwrap().0, key);
        host.set_photo("primary", home.join("new.jpg"), None);
        assert!(!source_is_current(host, "second", &key));
        host.invalidate_photo(&home.join("new.jpg"));
        assert!(capture_source(&state, "second").await.is_err());
        host.set_photo("primary", home.join("primary.jpg"), None);
        host.set_runtime("second", ActiveRuntime::None, Default::default(), false);
        assert!(capture_source(&state, "second").await.is_err());
    }
}
