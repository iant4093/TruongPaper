//! Publish a still of the selected wallpaper through the system personalization API.

use crate::commands::library::is_strictly_within;
use crate::commands::monitor::{lock_monitor_apply, validate_monitor_id};
use crate::host::ActiveRuntime;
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
        let on_event = app.clone();
        app.listen(EVENT_WALLPAPER_CHANGED, move |_| {
            if on_event
                .state::<AppState>()
                .settings
                .lock()
                .sync_lock_screen
            {
                request(&on_event);
            }
        });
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
        let Some((generation, source)) = capture_source(state, &monitor.id).await? else {
            // Some wallpapers have no local still. Leave the last usable image in place.
            // (Unexpected failures — e.g. the DB read — propagate and are logged by the caller.)
            return Ok(());
        };
        let key = (monitor.id, generation);
        if last.as_ref() == Some(&key) {
            return Ok(());
        }
        let folder = state.app_data_dir.join("lock-screen").join("sync");
        let output = prepare_output(source, folder.clone()).await?;
        // Encoding may take a while. A wallpaper change queues another pass, so drop this
        // result when the monitor already shows something else.
        if !state.settings.lock().sync_lock_screen
            || state
                .host
                .monitor(&key.0)
                .is_none_or(|rt| rt.generation != key.1)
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
        if let Ok(mut files) = tokio::fs::read_dir(folder).await {
            while let Ok(Some(file)) = files.next_entry().await {
                let path = file.path();
                if path != output && is_generated_still(&path) {
                    let _ = tokio::fs::remove_file(path).await;
                }
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
fn is_generated_still(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("wallpaper-")?.strip_suffix(".jpg"))
        .map(|name| {
            let mut parts = name.split('-');
            (
                parts.next().unwrap_or_default(),
                parts.next().unwrap_or_default(),
            )
        })
        .is_some_and(|(pid, millis)| pid.parse::<u32>().is_ok() && millis.parse::<u64>().is_ok())
}

#[cfg(target_os = "windows")]
pub(crate) use sync::{request as request_sync, start as start_sync};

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
    // The caller claimed this filename with create_new, so truncating our own placeholder is safe.
    let mut writer = BufWriter::new(fs::File::create(output)?);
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
    let Some((generation, source)) = capture_source(&state, &monitor_id).await? else {
        return Err("This wallpaper has no preview image to use as a still".into());
    };
    let folder = state.app_data_dir.join("lock-screen");
    let output = prepare_output(source, folder.clone()).await?;
    // Encoding is slow: if the wallpaper changed meanwhile, this still is stale.
    if state
        .host
        .monitor(&monitor_id)
        .is_none_or(|rt| rt.generation != generation)
    {
        let _ = tokio::fs::remove_file(&output).await;
        return Err("The wallpaper changed while the still was being prepared; try again".into());
    }
    if let Err(error) = apply_still(app, output.clone()).await {
        let _ = tokio::fs::remove_file(&output).await;
        return Err(error);
    }
    #[cfg(target_os = "windows")]
    if let Ok(mut files) = tokio::fs::read_dir(&folder).await {
        while let Ok(Some(file)) = files.next_entry().await {
            let path = file.path();
            if path != output && is_generated_still(&path) {
                let _ = tokio::fs::remove_file(path).await;
            }
        }
    }
    Ok(())
}

/// The still source for a monitor. `Ok(None)` = benign "no local still" (no active
/// wallpaper, no preview, preview outside the install dir); unexpected failures (DB errors)
/// propagate as `Err` so callers can log them instead of mistaking them for "no still".
async fn capture_source(
    state: &AppState,
    monitor_id: &str,
) -> Result<Option<(u64, PathBuf)>, String> {
    let _apply = lock_monitor_apply(monitor_id).await;
    let Some(runtime) = state.host.monitor(monitor_id) else {
        return Ok(None);
    };
    let path = match runtime.active {
        ActiveRuntime::Photo { path: Some(path) } => path,
        ActiveRuntime::None | ActiveRuntime::Photo { path: None } => return Ok(None),
        _ => {
            let Some(id) = runtime.wallpaper_id else {
                return Ok(None);
            };
            let Some(row) = db::get_wallpaper(&state.db.lock(), &id)? else {
                return Ok(None);
            };
            let Some(path) = row.preview_path.map(PathBuf::from) else {
                return Ok(None);
            };
            if !is_strictly_within(&path, Path::new(&row.install_dir)) {
                return Ok(None);
            }
            path
        }
    };
    Ok(Some((runtime.generation, path)))
}

static STILL_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

async fn prepare_output(source: PathBuf, folder: PathBuf) -> Result<PathBuf, String> {
    // Claim a unique filename first (create_new placeholder): only a file this call created
    // may be removed on failure — a pre-existing file that happens to share the name is never
    // touched. A counter suffix makes same-millisecond collisions practically impossible, and
    // the retry loop covers the rest.
    for _attempt in 0..16 {
        let n = STILL_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let output = folder.join(format!(
            "wallpaper-{}-{}-{n}.jpg",
            std::process::id(),
            truongpaper_core::now_ms()
        ));
        let claimed = {
            let (folder2, output2) = (folder.clone(), output.clone());
            tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                fs::create_dir_all(&folder2)?;
                fs::File::create_new(&output2)?;
                Ok(())
            })
            .await
        };
        match claimed {
            Ok(Ok(())) => {
                let (still, src) = (output.clone(), source.clone());
                let folder2 = folder.clone();
                let join = tokio::task::spawn_blocking(move || {
                    let _ = folder2;
                    prepare_still(&src, &still)
                })
                .await;
                match join {
                    Ok(Ok(())) => return Ok(output),
                    Ok(Err(error)) => {
                        let _ = tokio::fs::remove_file(&output).await;
                        return Err(format!("Could not prepare a wallpaper image: {error}"));
                    }
                    Err(err) => {
                        // Panicking task: still remove the partial file this call created.
                        let _ = tokio::fs::remove_file(&output).await;
                        return Err(format!("Could not prepare a wallpaper image: {err}"));
                    }
                }
            }
            Ok(Err(err)) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Ok(Err(err)) => return Err(format!("Could not prepare a wallpaper image: {err}")),
            Err(err) => return Err(format!("Could not prepare a wallpaper image: {err}")),
        }
    }
    Err("Could not prepare a wallpaper image: could not allocate a filename".into())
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
