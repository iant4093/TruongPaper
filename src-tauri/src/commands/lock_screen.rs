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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tauri::{Listener, Manager};
    use tokio::sync::Notify;

    /// `(notify, requested)`: `notify` wakes a loop currently parked in
    /// `notified()`, and `requested` is the stored permit for a request that
    /// arrived while the loop was busy (encoding/applying a still, where no
    /// waiter exists and a plain notification can be lost — the pass then
    /// backed off toward 60s with a stale still). The loop checks the flag at
    /// the top of every iteration before waiting.
    struct SyncRequest(Arc<Notify>, Arc<AtomicBool>);

    /// Records one sync request: sets the pending flag (checked at the loop
    /// top, so a request made with no waiter parked — mid-encode/mid-apply —
    /// still fires the next wait immediately instead of sleeping through the
    /// failure backoff) and wakes a parked waiter, if any.
    fn mark_requested(notify: &Notify, requested: &AtomicBool) {
        requested.store(true, Ordering::SeqCst);
        notify.notify_one();
    }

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
        let notify = Arc::new(Notify::new());
        let requested = Arc::new(AtomicBool::new(false));
        app.manage(SyncRequest(notify.clone(), requested.clone()));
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
                //
                // A request that arrived while the previous pass was busy
                // (encoding/applying, no waiter parked) set the pending flag:
                // consume it here and skip the backoff wait entirely instead of
                // sleeping toward 60s with the newer wallpaper unapplied. The
                // flag is also cleared after a waited wake, so the pass this
                // wake starts does not re-consume the same request next loop.
                if !requested.swap(false, Ordering::SeqCst) {
                    let _ = tokio::time::timeout(retry_wait, notify.notified()).await;
                    requested.store(false, Ordering::SeqCst);
                } else {
                    // Drain the stored permit `request_sync`'s `notify_one`
                    // left behind, so the next loop's wait still backs off
                    // instead of waking instantly for one unbacked pass.
                    let _ =
                        tokio::time::timeout(std::time::Duration::ZERO, notify.notified()).await;
                }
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
                        last_signature = Some(Some(applied));
                        retry_wait = std::time::Duration::from_secs(2);
                    }
                    Ok(None) => {
                        // Nothing was (verifiably) applied this pass. Clear
                        // the recorded signature so the next loop re-runs
                        // `update` instead of skipping on equality: a pass
                        // dropped because the route changed *during* the
                        // OS call already published a stale still, and if
                        // the route then flips back to the previously
                        // applied tuple the equality check would skip
                        // forever with that stale still on the lock
                        // screen. (`update` clearing `last` in that case
                        // is what makes the re-run actually re-apply.)
                        last_signature = None;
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
        if let Some(request) = app.try_state::<SyncRequest>() {
            mark_requested(&request.0, &request.1);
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
        let Some((effective_id, generation, wallpaper_id, wallpaper_source, source, root)) =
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
        let output = prepare_output(source, root, folder.clone()).await?;
        // Encoding may take a while. A wallpaper change queues another pass, so drop this
        // result when the monitor already shows something else.
        // Hoist the settings read into a bool first: a guard temporary in
        // the `if` condition would live across the route check and the
        // `remove_file` await below, blocking settings writers meanwhile.
        let sync_enabled = state.settings.lock().sync_lock_screen;
        if !sync_enabled || !still_current_route(state, &monitor.id, &key.0, key.1, &key.2, &key.3)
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
        // done (and leave its file for that pass to replace/prune). The OS call above
        // already published this stale still, so the previously applied still is no
        // longer the one on the lock screen: clear `last` too, or the re-run pass would
        // hit the `last == key` early return for the flip-back tuple and never
        // re-apply it (the caller also clears its signature on this `Ok(None)`).
        if !still_current_route(state, &monitor.id, &key.0, key.1, &key.2, &key.3) {
            *last = None;
            // The OS call above already published this stale still, so
            // `output` is the referenced file now: prune superseded
            // stills except it (like the success path) instead of
            // leaving them for a later pass that may never prune.
            prune_superseded_stills(&folder, &output).await;
            return Ok(None);
        }
        *last = Some(key.clone());
        // Keep the image Windows currently references; replace it with a new filename each time.
        prune_superseded_stills(&folder, &output).await;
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

/// Removes every generated still in `folder` except `keep` (the still the
/// OS currently references — deleting it would pull the lock-screen image
/// out from under Windows/a still-pending redo). Shared by the sync pass
/// and the manual retry so superseded stills are pruned on stale-apply
/// and failure returns too, not only on the success path.
async fn prune_superseded_stills(folder: &Path, keep: &Path) {
    if let Ok(mut files) = tokio::fs::read_dir(folder).await {
        while let Ok(Some(file)) = files.next_entry().await {
            let path = file.path();
            if !same_canonical_path(&path, keep) && is_generated_still(&path) {
                let _ = tokio::fs::remove_file(path).await;
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) use sync::{request as request_sync, start as start_sync};

/// Longest edge of the lock screen still.
const STILL_MAX_EDGE: u32 = 3840;

/// Link count of the opened still source: a hardlinked file can be swapped
/// through its other name outside the confined root, so stills require
/// exactly one link. Unix reads it from the handle's metadata; Windows from
/// `BY_HANDLE_FILE_INFORMATION` on the opened handle.
fn opened_link_count(file: &fs::File) -> anyhow::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok(file.metadata()?.nlink())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        #[repr(C)]
        struct ByHandleFileInformation {
            file_attributes: u32,
            creation_time: [u32; 2],
            last_access_time: [u32; 2],
            last_write_time: [u32; 2],
            volume_serial_number: u32,
            file_size_high: u32,
            file_size_low: u32,
            number_of_links: u32,
            file_index_high: u32,
            file_index_low: u32,
        }
        extern "system" {
            fn GetFileInformationByHandle(
                file: *mut std::ffi::c_void,
                information: *mut ByHandleFileInformation,
            ) -> i32;
        }
        let mut info = ByHandleFileInformation {
            file_attributes: 0,
            creation_time: [0; 2],
            last_access_time: [0; 2],
            last_write_time: [0; 2],
            volume_serial_number: 0,
            file_size_high: 0,
            file_size_low: 0,
            number_of_links: 0,
            file_index_high: 0,
            file_index_low: 0,
        };
        // SAFETY: `file` is a live opened handle; `info` is a valid out-pointer.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(u64::from(info.number_of_links))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok(1)
    }
}

/// Final path of an opened file (the path the handle actually denotes, after
/// every symlink/junction resolution at open time).
#[cfg(windows)]
fn opened_handle_path(file: &fs::File) -> anyhow::Result<PathBuf> {
    use std::os::windows::io::AsRawHandle as _;
    extern "system" {
        fn GetFinalPathNameByHandleW(
            h_file: *mut std::ffi::c_void,
            lpsz_file_path: *mut u16,
            cch_file_path: u32,
            dw_flags: u32,
        ) -> u32;
    }
    let mut buf = vec![0u16; 1024];
    let len = loop {
        // SAFETY: `buf` is a valid writable UTF-16 buffer of `buf.len()` units.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle() as *mut std::ffi::c_void,
                buf.as_mut_ptr(),
                buf.len() as u32,
                0, // VOLUME_NAME_DOS (verbatim form, like `canonicalize` results)
            )
        };
        if n == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if (n as usize) < buf.len() {
            break n as usize;
        }
        buf.resize(n as usize + 1, 0);
    };
    let final_path = String::from_utf16_lossy(&buf[..len]).replace('/', "\\");
    let verbatim = if final_path.starts_with(r"\\?\") {
        final_path
    } else if let Some(rest) = final_path.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{rest}")
    } else {
        format!(r"\\?\{final_path}")
    };
    Ok(PathBuf::from(verbatim))
}

#[cfg(target_os = "macos")]
fn opened_handle_path(file: &fs::File) -> anyhow::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    use std::os::unix::io::AsRawFd as _;
    // `fcntl(F_GETPATH_NOFIRMLINK)` (declared directly: no direct `libc`
    // dependency), the macOS way to ask a descriptor for the path it
    // denotes in the same realpath form `canonicalize` produces:
    // `F_GETPATH` can return a firmlink spelling (`/var/…` instead of
    // `/private/var/…`) that would never equal the canonical source path
    // the confinement check compares against. `F_GETPATH_NOFIRMLINK` is
    // 102 in the macOS SDK headers (`sys/fcntl.h`); on systems too old to
    // know it the call fails and plain `F_GETPATH` (50) is the fallback.
    extern "C" {
        fn fcntl(fd: std::ffi::c_int, cmd: std::ffi::c_int, ...) -> std::ffi::c_int;
    }
    const F_GETPATH: std::ffi::c_int = 50;
    const F_GETPATH_NOFIRMLINK: std::ffi::c_int = 102;
    let mut buf = vec![0u8; 1024];
    // SAFETY: `buf` is a valid writable PATH_MAX-sized (1024 on macOS)
    // NUL-terminated string buffer for the variadic pointer argument.
    let mut rc = unsafe { fcntl(file.as_raw_fd(), F_GETPATH_NOFIRMLINK, buf.as_mut_ptr()) };
    if rc != 0 {
        buf.iter_mut().for_each(|byte| *byte = 0);
        rc = unsafe { fcntl(file.as_raw_fd(), F_GETPATH, buf.as_mut_ptr()) };
    }
    if rc != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let end = buf
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| anyhow::anyhow!("opened still source path is not NUL-terminated"))?;
    Ok(PathBuf::from(std::ffi::OsString::from_vec(
        buf[..end].to_vec(),
    )))
}

#[cfg(target_os = "linux")]
fn opened_handle_path(file: &fs::File) -> anyhow::Result<PathBuf> {
    use std::os::unix::io::AsRawFd as _;
    Ok(fs::read_link(format!(
        "/proc/self/fd/{}",
        file.as_raw_fd()
    ))?)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn opened_handle_path(_file: &fs::File) -> anyhow::Result<PathBuf> {
    Err(anyhow::anyhow!(
        "cannot determine the opened still source's final path on this platform"
    ))
}

/// Normalizes macOS firmlink spellings for path *comparison* only:
/// `F_GETPATH` can return the firmlink form (`/System/Volumes/Data/Users/…`)
/// where a canonicalized path carries the real form (`/Users/…`), and the
/// Cryptexes firmlinks spell `/System/Library/…` under
/// `/Library/Apple/System/Cryptexes/OS/…` (or `/System/Cryptexes/OS/…`).
/// Stripping the known firmlink prefixes from both sides of a comparison
/// makes the spellings meet; on other platforms (and paths under no known
/// firmlink) this is the identity.
fn normalize_firmlink_spelling(path: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        const FIRMLINK_PREFIXES: [&str; 3] = [
            "/System/Volumes/Data",
            "/Library/Apple/System/Cryptexes/OS",
            "/System/Cryptexes/OS",
        ];
        for prefix in FIRMLINK_PREFIXES {
            if let Ok(rest) = path.strip_prefix(prefix) {
                if rest.as_os_str().is_empty() {
                    return PathBuf::from("/");
                }
                return Path::new("/").join(rest);
            }
        }
        path.to_path_buf()
    }
    #[cfg(not(target_os = "macos"))]
    {
        path.to_path_buf()
    }
}

/// Whether two paths denote the same file, compared canonically when both
/// resolve (the lexical folder spelling and the canonical output path can
/// differ by symlink/firmlink/`\\?\` spelling for the very same file).
/// Falls back to exact equality when either side cannot be canonicalized.
fn same_canonical_path(a: &Path, b: &Path) -> bool {
    // Strip a Windows verbatim (`\\?\`) prefix before equality: the
    // canonical spelling of one side may carry `\\?\C:\…` while the
    // other is the plain `C:\…` form (and likewise in the fallback when
    // either side cannot be canonicalized) — they denote the same file.
    fn strip_verbatim_prefix(path: &Path) -> PathBuf {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            PathBuf::from(format!(r"\\{rest}"))
        } else if let Some(rest) = text.strip_prefix(r"\\?\") {
            PathBuf::from(rest)
        } else {
            path.to_path_buf()
        }
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(canon_a), Ok(canon_b)) => {
            canon_a == canon_b || strip_verbatim_prefix(&canon_a) == strip_verbatim_prefix(&canon_b)
        }
        _ => a == b || strip_verbatim_prefix(a) == strip_verbatim_prefix(b),
    }
}

fn prepare_still(source: &Path, root: &Path, output: &mut fs::File) -> anyhow::Result<()> {
    // Open once, without following symlinks, and decode from that handle's
    // bytes: the path-based decoder would reopen by name and could be raced
    // into following a swapped-in symlink after capture confined the path.
    // The read is bounded by the decoder's own input cap (over-cap inputs are
    // refused exactly as the streaming decoder would refuse them), and the
    // in-memory decoder still bounds the decoded size to STILL_MAX_EDGE.
    use std::io::Read as _;
    // Confinement is rechecked here against the root *as captured*:
    // `root` threaded in from capture is already the canonical root taken
    // at capture time (see `capture_source_locked`), and it is deliberately
    // NOT re-canonicalized here — a root component swapped for a symlink
    // between capture and now would move a freshly canonicalized root
    // along with the source and pass the pair, whereas the frozen
    // captured root fails closed when the source's canonical form (or the
    // opened handle's final path, checked below) resolves outside it.
    let canon_root = root;
    let canon = source.canonicalize()?;
    // Firmlink-normalized forms for both comparisons below (see
    // `normalize_firmlink_spelling`): the canonical source/root may carry
    // the real spelling while an `F_GETPATH` result carries the firmlink
    // one (or vice versa).
    let canon_cmp = normalize_firmlink_spelling(&canon);
    let root_cmp = normalize_firmlink_spelling(canon_root);
    if canon_cmp == root_cmp || !canon_cmp.starts_with(&root_cmp) {
        return Err(anyhow::anyhow!("still source is outside its confined root"));
    }
    let mut file = crate::photo_preview::open_no_follow_sync(&canon)?;
    if !file.metadata()?.is_file() {
        return Err(anyhow::anyhow!("still source is not a regular file"));
    }
    if opened_link_count(&file)? > 1 {
        return Err(anyhow::anyhow!(
            "still source has multiple hard links; refusing to use it"
        ));
    }
    // The opened handle's final path must be exactly the canonical source
    // (so a swap between canonicalize and open is caught) and strictly
    // within the canonical confined root.
    let final_path = opened_handle_path(&file)?;
    let final_cmp = normalize_firmlink_spelling(&final_path);
    if final_cmp != canon_cmp || final_cmp == root_cmp || !final_cmp.starts_with(&root_cmp) {
        return Err(anyhow::anyhow!(
            "opened still source is outside its confined root"
        ));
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
    // Encode through the caller's claimed `create_new` handle — never a
    // reopen-by-name `File::create`, which a swapped-in symlink at the
    // placeholder path could redirect onto an arbitrary file.
    {
        let mut writer = BufWriter::new(&mut *output);
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, 90).encode_image(&image)?;
        writer.flush()?;
    }
    output.sync_all()?;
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
    // `referenced_output` tracks the still the OS call last published in
    // this command (attempt 0's stale-applied still, kept across the
    // redo): failure returns prune superseded stills except it, so the
    // retry cannot strand a folder-full of full-size JPEGs — and never
    // deletes the file the lock screen currently references.
    let mut referenced_output: Option<PathBuf> = None;
    for attempt in 0..2 {
        let (effective_id, generation, wallpaper_id, wallpaper_source, source, root) =
            match capture_source(&state, &monitor_id).await {
                Ok(Some(captured)) => captured,
                Ok(None) => {
                    if let Some(keep) = &referenced_output {
                        prune_superseded_stills(&folder, keep).await;
                    }
                    return Err("This wallpaper has no preview image to use as a still".into());
                }
                Err(err) => {
                    if let Some(keep) = &referenced_output {
                        prune_superseded_stills(&folder, keep).await;
                    }
                    return Err(err);
                }
            };
        let output = match prepare_output(source, root, folder.clone()).await {
            Ok(output) => output,
            Err(err) => {
                if let Some(keep) = &referenced_output {
                    prune_superseded_stills(&folder, keep).await;
                }
                return Err(err);
            }
        };
        if !still_current(&effective_id, generation, &wallpaper_id, &wallpaper_source) {
            let _ = tokio::fs::remove_file(&output).await;
            if attempt == 1 {
                if let Some(keep) = &referenced_output {
                    prune_superseded_stills(&folder, keep).await;
                }
                return Err(
                    "The wallpaper changed while the still was being prepared; try again".into(),
                );
            }
            continue;
        }
        if let Err(error) = apply_still(app.clone(), output.clone()).await {
            let _ = tokio::fs::remove_file(&output).await;
            if let Some(keep) = &referenced_output {
                prune_superseded_stills(&folder, keep).await;
            }
            return Err(error);
        }
        if !still_current(&effective_id, generation, &wallpaper_id, &wallpaper_source) {
            // The OS now references `output` (just applied): track it as
            // the referenced file before any prune/redo.
            referenced_output = Some(output.clone());
            if attempt == 1 {
                prune_superseded_stills(&folder, &output).await;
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
        prune_superseded_stills(&folder, &output).await;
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
/// another agent's territory — see the round report). Residual (accepted,
/// documented): no combined host snapshot exists — `monitors_snapshot` holds
/// only the monitors map lock and `route_apply` reads the span source under a
/// separate host lock, so a span toggle landing between the two reads pairs
/// a fresh route with runtime fields from the other side of the toggle. This
/// fails closed — the mismatched generation/identity reports "not current"
/// and the caller redoes/retries the still instead of applying a stale one —
/// so the single-snapshot reads stay as they are until the host grows a
/// combined route+snapshot helper.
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
/// `(effective_monitor_id, generation, wallpaper_id, source, path, confinement_root)`.
/// `Ok(None)` = benign "no local still" (no active wallpaper, no preview, preview outside
/// the install dir); unexpected failures (DB errors) propagate as `Err` so callers can log
/// them instead of mistaking them for "no still".
///
/// In span mode a photo/scene apply for a secondary display lands on the span source
/// monitor (see `WallpaperHost::route_apply`), so capture reads — and locks — the routed
/// monitor, exactly like applies do; reading the target's own runtime would return the
/// stale/empty secondary entry and a generation that never matches the shown wallpaper.
/// A captured still source (see [`capture_source`]): the path plus the
/// *canonical* confinement root taken at capture time (the photos cache
/// root for a photo still, the wallpaper's install dir for a preview),
/// rechecked against the opened handle in [`prepare_still`] without
/// re-canonicalizing the root there.
type CapturedStill = (
    String,
    u64,
    Option<String>,
    WallpaperSource,
    PathBuf,
    PathBuf,
);

/// Bounded routing retries for [`capture_source`]: a span source flapping
/// on every lock acquisition (rapid span toggles / hotplug churn) must not
/// spin the capture loop — or hold the attempt's apply locks in a hot
/// retry — forever. After the last attempt the capture fails and the
/// callers' own retry/backoff (the sync loop's exponential wait, the
/// manual command's error return) takes over.
const CAPTURE_ROUTE_MAX_ATTEMPTS: usize = 8;

/// Backoff between capture routing retries: 5 ms doubling per attempt,
/// capped at 80 ms, slept *after* the attempt's apply locks are dropped
/// so a flapping route never holds them across the wait. Pure; unit tested.
fn capture_route_retry_delay(attempt: usize) -> std::time::Duration {
    const BASE_MS: u64 = 5;
    const CAP_MS: u64 = 80;
    let shifted = BASE_MS
        .checked_shl(attempt.min(16) as u32)
        .unwrap_or(CAP_MS);
    std::time::Duration::from_millis(shifted.min(CAP_MS))
}

async fn capture_source(
    state: &AppState,
    monitor_id: &str,
) -> Result<Option<CapturedStill>, String> {
    for attempt in 0..CAPTURE_ROUTE_MAX_ATTEMPTS {
        let routed = capture_route(state, monitor_id);
        let _locks = lock_monitor_applies([monitor_id, routed.as_str()]).await;
        if capture_route(state, monitor_id) == routed {
            return capture_source_locked(state, routed);
        }
        // Span source changed while locking: drop this attempt's locks
        // before backing off, then retry with the new routing — bounded
        // (see `CAPTURE_ROUTE_MAX_ATTEMPTS`) instead of an unbounded spin.
        drop(_locks);
        if attempt + 1 >= CAPTURE_ROUTE_MAX_ATTEMPTS {
            return Err(
                "The display routing kept changing while the still was being captured; try again"
                    .into(),
            );
        }
        tokio::time::sleep(capture_route_retry_delay(attempt)).await;
    }
    Err("The display routing kept changing while the still was being captured; try again".into())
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
    let (path, root) = match runtime.active {
        ActiveRuntime::Photo { path: Some(path) } => {
            // Confine photo stills to the photos cache root: a runtime photo
            // path outside it (stale or tampered) is no still at all, never a
            // file to open and publish as the lock-screen image.
            let root = crate::data_dir::photos_root(&state.app_data_dir);
            if !is_strictly_within(&path, &root) {
                return Ok(None);
            }
            // Freeze the canonical root at capture: `prepare_still`
            // compares the opened handle against this exact root instead
            // of re-canonicalizing the (possibly since-swapped) root.
            let Ok(canon_root) = root.canonicalize() else {
                return Ok(None);
            };
            (path, canon_root)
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
            // Frozen canonical confinement root at capture (see the photo
            // arm above): threaded to `prepare_still` as-is.
            let Ok(canon_root) = Path::new(&row.install_dir).canonicalize() else {
                return Ok(None);
            };
            (path, canon_root)
        }
    };
    Ok(Some((
        routed,
        runtime.generation,
        wallpaper_id,
        wallpaper_source,
        path,
        root,
    )))
}

static STILL_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Creates the `create_new` still placeholder inside the verified output
/// directory and returns the actual (canonical-dir) output path with the
/// claimed handle. The directory is pinned before anything is created:
/// on Unix the folder is opened no-follow, its dev/ino identity is
/// rechecked against the canonical folder immediately before an
/// `openat(dirfd, name, O_CREAT|O_EXCL|O_NOFOLLOW)` relative to that
/// held handle — a folder component swapped for a symlink after the
/// canonicalization cannot redirect the placeholder outside the folder.
/// Elsewhere (Windows has no std handle-relative create; a directory
/// handle there cannot be held through the photo_preview helper) the
/// canonical folder is re-verified immediately before a `create_new`
/// at the verified canonical path — `CREATE_NEW` still refuses a
/// pre-planted symlink/file at the final name; the residual is a
/// parent swap in the recheck-to-create window on that platform.
fn create_still_placeholder(
    folder: &Path,
    file_name: &str,
) -> std::io::Result<(PathBuf, fs::File)> {
    // A regular file (or other non-directory) already sitting at `folder`
    // makes `create_dir_all` fail `AlreadyExists` — which the caller's
    // filename-allocation retry reads as a placeholder collision and
    // retries pointlessly (same folder) into a generic allocation error.
    // A path that exists and is not a directory is a real folder error:
    // surface it immediately under a non-collision kind.
    if let Err(err) = fs::create_dir_all(folder) {
        if err.kind() == std::io::ErrorKind::AlreadyExists && !folder.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "still output folder is not a directory",
            ));
        }
        return Err(err);
    }
    let canon_folder = folder.canonicalize()?;
    if !canon_folder.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "still output folder is not a directory",
        ));
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::MetadataExt as _;
        use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
        extern "C" {
            fn openat(
                dirfd: std::ffi::c_int,
                pathname: *const std::ffi::c_char,
                flags: std::ffi::c_int,
                ...
            ) -> std::ffi::c_int;
        }
        const O_WRONLY: std::ffi::c_int = 0x1;
        #[cfg(target_os = "macos")]
        const O_CREAT: std::ffi::c_int = 0x0200;
        #[cfg(target_os = "macos")]
        const O_EXCL: std::ffi::c_int = 0x0800;
        #[cfg(target_os = "macos")]
        const O_NOFOLLOW: std::ffi::c_int = 0x0100;
        #[cfg(target_os = "macos")]
        const O_CLOEXEC: std::ffi::c_int = 0x0100_0000;
        #[cfg(target_os = "linux")]
        const O_CREAT: std::ffi::c_int = 0x40;
        #[cfg(target_os = "linux")]
        const O_EXCL: std::ffi::c_int = 0x80;
        #[cfg(target_os = "linux")]
        const O_NOFOLLOW: std::ffi::c_int = 0x2_0000;
        #[cfg(target_os = "linux")]
        const O_CLOEXEC: std::ffi::c_int = 0x8_0000;

        let dir = crate::photo_preview::open_no_follow_sync(&canon_folder)?;
        if !dir.metadata()?.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "still output folder is not a directory",
            ));
        }
        // Recheck the held dir's identity (and that the canonical folder
        // still resolves to itself) immediately before creating.
        let expected = fs::metadata(&canon_folder)?;
        let held = dir.metadata()?;
        if held.dev() != expected.dev()
            || held.ino() != expected.ino()
            || canon_folder.canonicalize()? != canon_folder
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "still output folder changed while claiming the placeholder",
            ));
        }
        let name = std::ffi::CString::new(file_name.as_bytes()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "still placeholder name contains NUL",
            )
        })?;
        // SAFETY: plain openat on a NUL-terminated single component
        // relative to the live held dir fd; the fd is wrapped immediately.
        let fd = unsafe {
            openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                0o666,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let file = unsafe { fs::File::from_raw_fd(fd) };
        Ok((canon_folder.join(file_name), file))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        // Rechecked immediately before the create at the verified path.
        if folder.canonicalize()? != canon_folder {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "still output folder changed while claiming the placeholder",
            ));
        }
        let output = canon_folder.join(file_name);
        let file = fs::File::create_new(&output)?;
        Ok((output, file))
    }
}

async fn prepare_output(
    source: PathBuf,
    root: PathBuf,
    folder: PathBuf,
) -> Result<PathBuf, String> {
    // Claim a unique filename first (create_new placeholder): only a file this call created
    // may be removed on failure — a pre-existing file that happens to share the name is never
    // touched. A counter suffix makes same-millisecond collisions practically impossible, and
    // the retry loop covers the rest. The claimed handle stays open and is handed to
    // `prepare_still`, which writes (and syncs) through it — the placeholder is never
    // reopened by name, so a symlink swapped onto the path cannot redirect the write.
    for _attempt in 0..16 {
        let n = STILL_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file_name = format!(
            "wallpaper-{}-{}-{n}.jpg",
            std::process::id(),
            truongpaper_core::now_ms()
        );
        let claimed = {
            let folder2 = folder.clone();
            tokio::task::spawn_blocking(move || create_still_placeholder(&folder2, &file_name))
                .await
        };
        match claimed {
            Ok(Ok((output, mut output_file))) => {
                let (src, root2) = (source.clone(), root.clone());
                let join = tokio::task::spawn_blocking(move || {
                    prepare_still(&src, &root2, &mut output_file)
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
    // Run the WinRT calls on a FRESH thread per attempt (joined from the
    // blocking pool, so the pool thread itself is never initialized):
    // a reused pool thread may already sit in a single-threaded
    // apartment, where `RoInitialize(RO_INIT_MULTITHREADED)` fails with
    // RPC_E_CHANGED_MODE and the WinRT calls cannot run as an MTA
    // client. A fresh thread has no apartment yet, so the MTA init
    // succeeds and is balanced before the thread exits; should a
    // changed-mode error still surface, that thread is discarded and
    // the attempt retries on another fresh thread.
    fn run_once(output: std::path::PathBuf) -> windows::core::Result<()> {
        use windows::core::HSTRING;
        use windows::Storage::StorageFile;
        use windows::System::UserProfile::LockScreen;
        use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

        // SAFETY: this runs on a dedicated thread that has made no prior
        // COM/WinRT initialization, with a balanced apartment: init here,
        // uninitialize only on the success path that owns the apartment.
        let owns_apartment = match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
            Ok(()) => true,
            Err(err) if err.code() == windows::Win32::Foundation::RPC_E_CHANGED_MODE => false,
            Err(err) => return Err(err),
        };
        // StorageFile rejects forward slashes — and the verbatim `\\?\`
        // prefix canonical paths carry (`\\?\C:\…`): strip it back to the
        // plain DOS form (`C:\…`, `\\server\share\…` for UNC) before the
        // `StorageFile` call, which rejects the verbatim spelling.
        let output = {
            let plain = output.to_string_lossy().replace('/', "\\");
            let stripped = if let Some(rest) = plain.strip_prefix(r"\\?\UNC\") {
                format!(r"\\{rest}")
            } else if let Some(rest) = plain.strip_prefix(r"\\?\") {
                rest.to_string()
            } else {
                plain
            };
            std::path::PathBuf::from(stripped)
        };
        let result = (|| {
            let image =
                StorageFile::GetFileFromPathAsync(&HSTRING::from(output.as_os_str()))?.join()?;
            LockScreen::SetImageFileAsync(&image)?.join()
        })();
        if owns_apartment {
            unsafe { RoUninitialize() };
        }
        result
    }

    tokio::task::spawn_blocking(move || -> Result<(), String> {
        const MAX_ATTEMPTS: usize = 2;
        for attempt in 0..MAX_ATTEMPTS {
            let thread_output = output.clone();
            let handle = std::thread::spawn(move || run_once(thread_output));
            match handle.join() {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(err))
                    if err.code() == windows::Win32::Foundation::RPC_E_CHANGED_MODE
                        && attempt + 1 < MAX_ATTEMPTS =>
                {
                    // Discard this thread (it exits now) and retry the
                    // WinRT init on a brand-new thread.
                    continue;
                }
                Ok(Err(err)) => return Err(err.to_string()),
                Err(_) => return Err("the lock-screen WinRT thread panicked".to_string()),
            }
        }
        Err("Windows could not initialize WinRT (RPC_E_CHANGED_MODE)".to_string())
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

    #[test]
    fn capture_route_retry_is_bounded_with_capped_backoff() {
        use std::time::Duration;
        // The attempt budget is finite and small: a flapping span route
        // exhausts it and fails the capture instead of spinning forever.
        assert!((1..=16).contains(&CAPTURE_ROUTE_MAX_ATTEMPTS));
        // Backoff doubles per attempt from a small base and is capped, so
        // the bounded loop's total wait stays well under a second.
        assert_eq!(capture_route_retry_delay(0), Duration::from_millis(5));
        assert_eq!(capture_route_retry_delay(1), Duration::from_millis(10));
        assert_eq!(capture_route_retry_delay(2), Duration::from_millis(20));
        assert_eq!(capture_route_retry_delay(3), Duration::from_millis(40));
        assert_eq!(capture_route_retry_delay(4), Duration::from_millis(80));
        for attempt in 5..CAPTURE_ROUTE_MAX_ATTEMPTS {
            assert_eq!(
                capture_route_retry_delay(attempt),
                Duration::from_millis(80),
                "attempt {attempt} stays at the cap"
            );
        }
        // Huge attempt indices cannot overflow the shift into a long sleep.
        assert_eq!(
            capture_route_retry_delay(usize::MAX),
            Duration::from_millis(80)
        );
        let total: Duration = (0..CAPTURE_ROUTE_MAX_ATTEMPTS)
            .map(capture_route_retry_delay)
            .sum();
        assert!(
            total < Duration::from_secs(1),
            "bounded total wait: {total:?}"
        );
    }

    #[test]
    fn placeholder_under_a_regular_file_folder_is_a_real_error_not_a_collision() {
        // A regular file at the output-folder path: `create_dir_all`
        // fails `AlreadyExists`, which must surface as the real folder
        // error immediately — not as a filename collision the caller
        // retries into a generic allocation failure.
        let n = STILL_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let folder =
            std::env::temp_dir().join(format!("truongpaper-lock-still-{}-{n}", std::process::id()));
        let _ = fs::remove_file(&folder);
        fs::write(&folder, b"not a directory").unwrap();
        let err = create_still_placeholder(&folder, "wallpaper-1-2-3.jpg").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{err}");
        let _ = fs::remove_file(&folder);
    }
}
