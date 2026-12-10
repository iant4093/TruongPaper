//! Publish a still of the selected wallpaper through the system personalization API.

use crate::commands::library::is_strictly_within;
use crate::commands::monitor::{ensure_live_monitor, lock_monitor_applies, validate_monitor_id};
use crate::host::ActiveRuntime;
use crate::models::WallpaperSource;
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

    /// What the primary display currently draws, for change detection:
    /// `(effective monitor, generation, wallpaper id, source)`.
    type SyncIdentity = (String, u64, Option<String>, WallpaperSource);

    /// The sync identity of the primary display right now (`capture_route` applied).
    /// A span toggle / route rearrangement changes the effective monitor (or the
    /// wallpaper/source under it) without any wallpaper-changed event, which is how
    /// the poll loop in `start` notices it.
    fn route_signature(state: &AppState, app: &AppHandle) -> Option<SyncIdentity> {
        let monitor = live_monitors(app).into_iter().find(|m| m.is_primary)?;
        let effective = capture_route(state, &monitor.id);
        let rt = state.host.monitor(&effective)?;
        Some((
            effective,
            rt.generation,
            rt.wallpaper_id.clone(),
            rt.source.clone(),
        ))
    }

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
            let mut last_signature: Option<Option<SyncIdentity>> = None;
            // Consecutive-failure backoff for the poll wait below: starts at the 2s
            // poll cadence, doubles per failed/no-still pass up to ~60s (a wallpapers-
            // with-no-still source would otherwise retry every 2s forever), and
            // resets on a successful apply.
            let mut retry_wait = std::time::Duration::from_secs(2);
            loop {
                // Wake on wallpaper-changed/toggle notifications, but also poll: no
                // event fires for a span toggle / route rearrangement (the host/setting
                // change does not emit `wallpaper://changed`), yet the primary display
                // may then draw a different runtime. The route signature (effective
                // monitor + generation + wallpaper/source identity) changes exactly
                // when the still source would, so a changed signature runs an update
                // pass even without a notification.
                let _ = tokio::time::timeout(retry_wait, pending.notified()).await;
                let state = app.state::<AppState>();
                if !state.settings.lock().sync_lock_screen {
                    last = None;
                    last_signature = None;
                    continue;
                }
                let signature = route_signature(&state, &app);
                if last_signature.is_some() && last_signature == Some(signature.clone()) {
                    continue;
                }
                // Record the signature the pass actually *applied* (returned by
                // `update`), not the pre-pass snapshot above: the wallpaper can
                // change between this snapshot and the pass's own capture, and
                // recording the pre-pass one would leave the applied key
                // unrecorded (a redundant pass) — recording anything on Err /
                // no-still / aborted passes would skip retries instead. Failures
                // and no-still passes back off exponentially (see `retry_wait`).
                match update(&app, &state, &mut last).await {
                    Ok(Some(applied)) => {
                        last_signature = Some(applied);
                        retry_wait = std::time::Duration::from_secs(2);
                    }
                    Ok(None) => {
                        retry_wait = (retry_wait * 2).min(std::time::Duration::from_secs(60));
                    }
                    Err(error) => {
                        tracing::warn!("could not sync lock screen: {error}");
                        retry_wait = (retry_wait * 2).min(std::time::Duration::from_secs(60));
                    }
                }
            }
        });
    }

    pub fn request(app: &AppHandle) {
        if let Some(pending) = app.try_state::<SyncRequest>() {
            pending.0.notify_one();
        }
    }

    /// `Ok(Some(key))` = a still was applied for `key` (or was already applied for
    /// this identity) — the caller records that applied key; `Ok(None)` = nothing
    /// applied this pass (no usable still, or the wallpaper changed
    /// mid-encode/mid-apply and the result was dropped) — the caller must not
    /// record the pass's signature as handled then.
    async fn update(
        app: &AppHandle,
        state: &AppState,
        last: &mut Option<SyncIdentity>,
    ) -> Result<Option<SyncIdentity>, String> {
        let _setting = SET_LOCK_SCREEN.lock().await;
        if !state.settings.lock().sync_lock_screen {
            return Ok(None);
        }
        let Some(monitor) = live_monitors(app).into_iter().find(|m| m.is_primary) else {
            return Ok(None);
        };
        let Some((effective_id, generation, wallpaper_id, wallpaper_source, source)) =
            capture_source(state, &monitor.id).await?
        else {
            // Some wallpapers have no local still. Leave the last usable image in place.
            // (Unexpected failures — e.g. the DB read — propagate and are logged by the caller.)
            return Ok(None);
        };
        // Keyed by the routed (span-source) monitor: in span mode the primary's own
        // runtime may be empty while the shown wallpaper lives on the source monitor.
        // Wallpaper id + source are part of the identity: the generation alone does not
        // change on every source/wallpaper switch under the same runtime.
        let key = (effective_id, generation, wallpaper_id, wallpaper_source);
        if last.as_ref() == Some(&key) {
            return Ok(Some(key));
        }
        let folder = state.app_data_dir.join("lock-screen").join("sync");
        let output = prepare_output(source, folder.clone()).await?;
        // Encoding may take a while. A wallpaper change queues another pass, so drop this
        // result when the monitor already shows something else.
        if !state.settings.lock().sync_lock_screen
            || !still_current_route(state, &monitor.id, &key.0, key.1, &key.2, &key.3)
        {
            let _ = tokio::fs::remove_file(&output).await;
            return Ok(None);
        }
        if let Err(error) = apply_still(app.clone(), output.clone()).await {
            let _ = tokio::fs::remove_file(&output).await;
            return Err(error);
        }
        // Changed again while the OS call ran: the wallpaper-changed event queues another
        // pass that applies the correct still, so do not record this stale generation as
        // done (and leave its file for that pass to replace/prune).
        if !still_current_route(state, &monitor.id, &key.0, key.1, &key.2, &key.3) {
            return Ok(None);
        }
        *last = Some(key.clone());
        // Keep the image Windows currently references; replace it with a new filename each time.
        if let Ok(mut files) = tokio::fs::read_dir(folder).await {
            while let Ok(Some(file)) = files.next_entry().await {
                let path = file.path();
                if path != output && is_generated_still(&path) {
                    let _ = tokio::fs::remove_file(path).await;
                }
            }
        }
        Ok(Some(key))
    }
}

/// Exact generated-still name: `wallpaper-<pid>-<millis>-<counter>.jpg` (see
/// `prepare_output`) — three all-digit segments, nothing else. A loose prefix/suffix
/// check would also match (and delete) look-alike user files in the folder.
fn is_generated_still(path: &Path) -> bool {
    let Some(name) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("wallpaper-")?.strip_suffix(".jpg"))
    else {
        return false;
    };
    let parts: Vec<&str> = name.split('-').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
        && parts[0].parse::<u32>().is_ok()
        && parts[1].parse::<u64>().is_ok()
        && parts[2].parse::<u64>().is_ok()
}

#[cfg(target_os = "windows")]
pub(crate) use sync::{request as request_sync, start as start_sync};

/// Longest edge of the lock screen still.
const STILL_MAX_EDGE: u32 = 3840;

fn prepare_still(source: &Path, output: &Path) -> anyhow::Result<()> {
    // Open once, without following symlinks, and decode from that handle's
    // bytes: the path-based decoder would reopen by name and could be raced
    // into following a swapped-in symlink after capture confined the path.
    // The read is bounded by the decoder's own input cap (over-cap inputs are
    // refused exactly as the streaming decoder would refuse them), and the
    // in-memory decoder still bounds the decoded size to STILL_MAX_EDGE.
    use std::io::Read as _;
    let canon = source.canonicalize()?;
    let mut file = crate::photo_preview::open_no_follow_sync(&canon)?;
    if !file.metadata()?.is_file() {
        return Err(anyhow::anyhow!("still source is not a regular file"));
    }
    let cap = truongpaper_photo_api::decoder::MAX_DECODE_BYTES;
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(cap + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(anyhow::anyhow!("still source exceeds the decode size cap"));
    }
    let decoded = truongpaper_photo_api::decode_photo_bytes_for_wgpu(&bytes, STILL_MAX_EDGE)?;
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
    // Platform first: on unsupported systems refuse before any capture,
    // decode or encode work (the still would be discarded by apply anyway).
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        return Err("System wallpaper integration is available on macOS and Windows".into());
    }
    validate_monitor_id(&monitor_id)?;
    // The direct target must be a connected monitor before any still is
    // looked up (mirroring `monitor_apply_wallpaper`): span routing would
    // otherwise publish the span source's still for a bogus/disconnected
    // target id that passes format validation alone.
    ensure_live_monitor(&app, &monitor_id)?;
    let _setting = SET_LOCK_SCREEN.lock().await;
    let folder = state.app_data_dir.join("lock-screen");
    let still_current = |effective_id: &str,
                         generation: u64,
                         wallpaper_id: &Option<String>,
                         source: &WallpaperSource| {
        still_current_route(
            &state,
            &monitor_id,
            effective_id,
            generation,
            wallpaper_id,
            source,
        )
    };
    // Encoding and the OS call are both slow and run without the apply lock held, so the
    // generation is re-checked before *and after* applying. If it changed during the OS
    // call, redo once from a fresh capture instead of leaving a stale still behind.
    for attempt in 0..2 {
        let Some((effective_id, generation, wallpaper_id, wallpaper_source, source)) =
            capture_source(&state, &monitor_id).await?
        else {
            return Err("This wallpaper has no preview image to use as a still".into());
        };
        let output = prepare_output(source, folder.clone()).await?;
        if !still_current(&effective_id, generation, &wallpaper_id, &wallpaper_source) {
            let _ = tokio::fs::remove_file(&output).await;
            if attempt == 1 {
                return Err(
                    "The wallpaper changed while the still was being prepared; try again".into(),
                );
            }
            continue;
        }
        if let Err(error) = apply_still(app.clone(), output.clone()).await {
            let _ = tokio::fs::remove_file(&output).await;
            return Err(error);
        }
        if !still_current(&effective_id, generation, &wallpaper_id, &wallpaper_source) {
            if attempt == 1 {
                return Err(
                    "The wallpaper changed while the still was being applied; try again".into(),
                );
            }
            // Keep `output` (the OS now references it) until the redo's prune removes it.
            continue;
        }
        // Prune superseded stills on every platform (macOS included): retention is the
        // single file just applied, so the folder stays bounded instead of growing a
        // full-size JPEG per lock-screen set.
        if let Ok(mut files) = tokio::fs::read_dir(&folder).await {
            while let Ok(Some(file)) = files.next_entry().await {
                let path = file.path();
                if path != output && is_generated_still(&path) {
                    let _ = tokio::fs::remove_file(path).await;
                }
            }
        }
        return Ok(());
    }
    Err("The wallpaper changed while the still was being prepared; try again".into())
}

/// The monitor whose runtime `monitor_id` actually displays for capture purposes: the
/// span source only when that source's runtime is span-eligible (photo/scene) *and* the
/// target is not pinned to its own Web/Video/Application window, exactly like
/// `display_is_spanned`; otherwise the target's own runtime. (A bare
/// `route_apply(target, true)` assumes span eligibility and would read the span source's
/// runtime even when this display shows its own wallpaper.)
fn capture_route(state: &AppState, monitor_id: &str) -> String {
    let routed = state.host.route_apply(monitor_id, true);
    if routed == monitor_id {
        return routed;
    }
    // Mirror `desktop_host::display_is_spanned` fully: route only when the span source
    // is eligible *and* the target is not pinned to its own per-display window. A
    // target showing its own Web/Video/Application runtime draws that runtime, not the
    // span source's, however eligible the source is.
    let target_pinned_native = state
        .host
        .monitor(monitor_id)
        .is_some_and(|rt| crate::desktop_host::span_unsupported(&rt.active));
    if target_pinned_native {
        return monitor_id.to_string();
    }
    match state.host.monitor(&routed) {
        Some(rt) if rt.active.span_eligible() => routed,
        _ => monitor_id.to_string(),
    }
}

/// Whether `(effective_id, generation, wallpaper_id, source)` is still what `target`
/// displays: generation match, the recomputed capture route still lands on
/// `effective_id` (a span-source change must invalidate a still captured from the
/// previous source), and the wallpaper/source identity still matches (a same-generation
/// source change — e.g. a playlist switching under the same runtime — must not keep a
/// still captured for the previous wallpaper).
///
/// All runtime fields (generation, wallpaper id, source, pinned/eligibility) come
/// from one `monitors_snapshot()` read, never a sequence of per-monitor reads that
/// could straddle a runtime change and pair a fresh generation with a stale
/// identity. The span-source id itself is read inside `route_apply`'s own host
/// lock; folding it into the same snapshot needs a host-side helper (host.rs is
/// another agent's territory — see the round report).
fn still_current_route(
    state: &AppState,
    target: &str,
    effective_id: &str,
    generation: u64,
    wallpaper_id: &Option<String>,
    source: &WallpaperSource,
) -> bool {
    let routed = state.host.route_apply(target, true);
    let snapshot = state.host.monitors_snapshot();
    let find = |id: &str| snapshot.iter().find(|(mid, _)| mid == id).map(|(_, rt)| rt);
    // Mirror `capture_route` from the single snapshot: span source only when
    // eligible and the target is not pinned to its own runtime.
    let effective_now = if routed == target {
        target.to_string()
    } else if find(target).is_some_and(|rt| crate::desktop_host::span_unsupported(&rt.active)) {
        target.to_string()
    } else if find(&routed).is_some_and(|rt| rt.active.span_eligible()) {
        routed.clone()
    } else {
        target.to_string()
    };
    effective_now == effective_id
        && find(effective_id).is_some_and(|rt| {
            rt.generation == generation
                && rt.wallpaper_id.as_ref() == wallpaper_id.as_ref()
                && &rt.source == source
        })
}

/// The still source for a monitor, as
/// `(effective_monitor_id, generation, wallpaper_id, source, path)`.
/// `Ok(None)` = benign "no local still" (no active wallpaper, no preview, preview outside
/// the install dir); unexpected failures (DB errors) propagate as `Err` so callers can log
/// them instead of mistaking them for "no still".
///
/// In span mode a photo/scene apply for a secondary display lands on the span source
/// monitor (see `WallpaperHost::route_apply`), so capture reads — and locks — the routed
/// monitor, exactly like applies do; reading the target's own runtime would return the
/// stale/empty secondary entry and a generation that never matches the shown wallpaper.
/// A captured still source (see [`capture_source`]).
type CapturedStill = (String, u64, Option<String>, WallpaperSource, PathBuf);

async fn capture_source(
    state: &AppState,
    monitor_id: &str,
) -> Result<Option<CapturedStill>, String> {
    loop {
        let routed = capture_route(state, monitor_id);
        let _locks = lock_monitor_applies([monitor_id, routed.as_str()]).await;
        if capture_route(state, monitor_id) != routed {
            // Span source changed while locking: retry with the new routing.
            continue;
        }
        return capture_source_locked(state, routed);
    }
}

fn capture_source_locked(
    state: &AppState,
    routed: String,
) -> Result<Option<CapturedStill>, String> {
    let Some(runtime) = state.host.monitor(&routed) else {
        return Ok(None);
    };
    // Cloned up front: the match below moves `runtime.wallpaper_id`/`active` path out.
    let wallpaper_id = runtime.wallpaper_id.clone();
    let wallpaper_source = runtime.source.clone();
    let path = match runtime.active {
        ActiveRuntime::Photo { path: Some(path) } => {
            // Confine photo stills to the photos cache root: a runtime photo
            // path outside it (stale or tampered) is no still at all, never a
            // file to open and publish as the lock-screen image.
            let root = crate::data_dir::photos_root(&state.app_data_dir);
            if !is_strictly_within(&path, &root) {
                return Ok(None);
            }
            path
        }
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
    Ok(Some((
        routed,
        runtime.generation,
        wallpaper_id,
        wallpaper_source,
        path,
    )))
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
            .and_then(|mtm| {
                if truongpaper_platform::mac_desktop::reveal_system_wallpaper_checked(mtm, &output)
                {
                    Ok(())
                } else {
                    Err("Could not reveal the lock-screen image in Finder".into())
                }
            });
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

    #[test]
    fn generated_still_names_are_exact() {
        assert!(is_generated_still(Path::new(
            "/lock/wallpaper-1234-1730000000000-7.jpg"
        )));
        for bad in [
            "wallpaper-1-2.jpg",      // missing counter
            "wallpaper-1-2-3-4.jpg",  // extra segment
            "wallpaper-1-2-evil.jpg", // non-numeric counter
            "wallpaper-1-2-+3.jpg",   // signed counter
            "wallpaper-a-2-3.jpg",    // non-numeric pid
            "wallpaper-1-2-3.png",    // wrong suffix
            "other-1-2-3.jpg",        // wrong prefix
            "wallpaper-1--3.jpg",     // empty segment
        ] {
            assert!(!is_generated_still(Path::new(bad)), "{bad}");
        }
    }
}
