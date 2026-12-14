//! Small local photo previews served only to Studio and its tray popover.

use crate::commands::photo::PhotoServiceState;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tauri::http::{header, Method, Request, Response, StatusCode};
use tokio::io::AsyncReadExt;
use truongpaper_core::{get_cached_photo, photo_preview_path};
use truongpaper_photo_api::{decoder::encode_photo_preview, queue::is_safe_photo_id};

pub const SCHEME: &str = "photo-preview";
static GENERATE_PREVIEW: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Cached previews larger than this are refused (an 800 px JPEG is far below it; the bound
/// keeps a corrupt or replaced cache file from being read into memory whole).
const MAX_CACHED_PREVIEW_BYTES: u64 = 4 * 1024 * 1024;
/// Fingerprint sidecars are tiny (`len|nanos|hash`); anything larger is not one of ours.
const MAX_SIDECAR_BYTES: u64 = 4096;
/// Content hashes by `(path, size, mtime, ctime, inode)`: a stat that matches a cached
/// entry reuses its hash, so repeat requests do not re-read the whole photo just to
/// fingerprint it. The inode (and ctime, where the OS exposes it) keeps a
/// same-size/same-mtime *replacement* file from inheriting the previous file's hash.
static HASH_CACHE: std::sync::LazyLock<
    parking_lot::Mutex<HashMap<PathBuf, (u64, u128, i128, u64, u64)>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));
/// Decode failures by `(path, size, mtime-nanos)` stat fingerprint, with
/// their expiry: an undecodable photo otherwise pays a full fingerprint
/// + a serialized decode attempt behind `GENERATE_PREVIEW` on *every*
/// request. A fresh entry short-circuits the request before either;
/// the short TTL bounds how long a same-stat replacement is refused.
static DECODE_FAILURES: std::sync::LazyLock<
    parking_lot::Mutex<HashMap<(PathBuf, u64, u128), std::time::Instant>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));
const DECODE_FAILURE_TTL: std::time::Duration = std::time::Duration::from_secs(60);
const MAX_DECODE_FAILURE_ENTRIES: usize = 256;

/// Process/session start, captured at first touch in the load path
/// (`serve`, the module's entry — not at first sweep, which happens deep
/// inside a generation behind the decode lock): preview `.part` temps
/// older than this belong to a previous (possibly crashed) session and
/// are swept by [`sweep_stale_preview_temps`]. The mtime bound alone is
/// not sufficient (another live process's temps can predate a late first
/// touch), so the sweep additionally requires the temp's pid to be dead
/// (see `preview_temp_pid`).
static SESSION_START: std::sync::LazyLock<SystemTime> = std::sync::LazyLock::new(SystemTime::now);
/// Preview directories already swept this session (one listing per
/// photo directory per process is enough for the stale-temp sweep),
/// oldest-first and bounded to `MAX_SWEPT_PREVIEW_DIRS` entries: past
/// the cap the oldest directory is forgotten (and may be swept again on
/// a later request) instead of the set growing for the process lifetime.
/// A directory is recorded only after its listing succeeded, so a
/// transient `read_dir` failure does not disable its sweep forever.
static SWEPT_PREVIEW_DIRS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::VecDeque<PathBuf>>,
> = std::sync::LazyLock::new(Default::default);
const MAX_SWEPT_PREVIEW_DIRS: usize = 256;

/// Whether `name` matches this module's atomic-write temp pattern
/// (`{target}.part{pid}-{counter}` from `write_atomic_excl`).
fn is_preview_temp_name(name: &str) -> bool {
    let Some((_, suffix)) = name.rsplit_once(".part") else {
        return false;
    };
    let Some((pid, counter)) = suffix.split_once('-') else {
        return false;
    };
    !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && !counter.is_empty()
        && counter.bytes().all(|b| b.is_ascii_digit())
}

/// The pid encoded in a temp name (`{target}.part{pid}-{counter}`), or
/// `None` when the name does not match the pattern (same validation as
/// [`is_preview_temp_name`], plus the pid must fit a `u32`).
fn preview_temp_pid(name: &str) -> Option<u32> {
    let Some((_, suffix)) = name.rsplit_once(".part") else {
        return None;
    };
    let (pid, counter) = suffix.split_once('-')?;
    if pid.is_empty()
        || !pid.bytes().all(|b| b.is_ascii_digit())
        || counter.is_empty()
        || !counter.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    pid.parse::<u32>().ok()
}

/// Whether a temp's pid makes it sweepable: never this process's own
/// temps, and never a live process's (another concurrently running
/// instance's in-flight generation). Pure; unit tested.
fn temp_pid_sweepable(pid: u32, current_pid: u32, alive: bool) -> bool {
    pid != current_pid && !alive
}

/// Whether `pid` names a live process. Fail-safe: anything inconclusive
/// (unrepresentable pid, an OS refusal that still proves existence, an
/// unsupported platform) reads as alive, so a temp is skipped rather
/// than deleted under a possibly-live writer.
#[cfg(unix)]
fn preview_temp_pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return true;
    }
    extern "C" {
        fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
    }
    // SAFETY: a signal-0 existence probe on a plain pid value.
    if unsafe { kill(pid as std::ffi::c_int, 0) } == 0 {
        return true;
    }
    // EPERM: the process exists but is not ours to signal.
    std::io::Error::last_os_error().raw_os_error() == Some(1)
}

/// Windows twin of the Unix signal-0 probe: `OpenProcess` with
/// query-limited access succeeds for a live process; `ERROR_ACCESS_DENIED`
/// (5) still proves existence (not openable by us), anything else is dead.
#[cfg(windows)]
fn preview_temp_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    extern "system" {
        fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    // SAFETY: plain pid probe; a returned handle is closed immediately.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if !handle.is_null() {
        unsafe { CloseHandle(handle) };
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(5)
}

#[cfg(not(any(unix, windows)))]
fn preview_temp_pid_alive(_pid: u32) -> bool {
    true
}

/// Records `dir` in a swept-set (oldest-first), returning `false` when it
/// was already present; past `cap` the oldest entries are forgotten.
/// Pure; unit tested.
fn record_swept_dir(
    swept: &mut std::collections::VecDeque<PathBuf>,
    dir: &Path,
    cap: usize,
) -> bool {
    if swept.contains(&dir.to_path_buf()) {
        return false;
    }
    swept.push_back(dir.to_path_buf());
    while swept.len() > cap {
        swept.pop_front();
    }
    true
}

fn preview_dir_already_swept(dir: &Path) -> bool {
    SWEPT_PREVIEW_DIRS.lock().contains(&dir.to_path_buf())
}

/// Whether `path` is still a direct child of the pinned (canonical) sweep
/// directory, rechecked per deletion: the lexical parent must be the
/// pinned dir and its canonical form must still resolve to it, so a
/// component swapped for a symlink after the listing cannot redirect
/// the removal into the symlink target (the `wallpaper_preview`
/// eviction pattern).
fn sweep_parent_still_pinned(path: &Path, pinned: &Path) -> bool {
    path.parent().is_some_and(|parent| parent == pinned)
        && path
            .parent()
            .and_then(|parent| std::fs::canonicalize(parent).ok())
            .is_some_and(|canon| canon == pinned)
}

/// Unlinks one temp name relative to the pinned directory handle (Unix):
/// no path spelling is resolved for the delete itself, so even a swap
/// landing after the canonical-parent recheck cannot redirect it.
#[cfg(unix)]
fn unlink_temp_via_dir(dir: &std::fs::File, name: &std::ffi::OsStr) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn unlinkat(
            dirfd: std::ffi::c_int,
            pathname: *const std::ffi::c_char,
            flags: std::ffi::c_int,
        ) -> std::ffi::c_int;
    }
    let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "preview temp name contains NUL",
        )
    })?;
    // SAFETY: plain unlinkat on a NUL-terminated single component
    // relative to the live held dir fd. `ENOENT` surfaces as the
    // `NotFound` error so the caller can read already-gone as success
    // (the temp was concurrently swept) instead of a deletion failure.
    let rc = unsafe { unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Sweeps stale preview temp files (`.part{pid}-{counter}`) from `dir`
/// (a confined preview directory under the pinned photos root), once per
/// directory per process. Temps leak when a generation is interrupted
/// between create and rename (crash, kill); without the sweep they
/// accumulate beside every previewed photo forever. A temp is removed
/// only when *all* of: it matches the temp pattern; its pid is neither
/// this process's nor a live process's (a stale-mtime temp of a live
/// concurrent generation is never deleted); its mtime predates this
/// session's start; and it is still a regular non-symlink direct child
/// of the pinned canonical directory at deletion time (canonical-parent
/// recheck per deletion, dirfd-relative unlink on Unix). The directory
/// is pinned by canonicalizing it at sweep start, listed under that
/// pin, and marked swept only after the listing succeeded.
fn sweep_stale_preview_temps(dir: &Path) {
    let Ok(pinned) = std::fs::canonicalize(dir) else {
        return;
    };
    // Confinement gate: the pinned (canonical) sweep dir must still be
    // confined under the pinned photos root (`<pinned app-data>/
    // wallpapers/photos`, pinned at first preview request) before ANY
    // deletion — a swapped component above `dir` could canonicalize it
    // outside the cache root, and sweeping there would unlink files in
    // an unrelated directory. Unpinned (no preview served yet) also
    // aborts: fail closed rather than sweeping an unverified dir.
    let Some(pinned_app_data) = PINNED_APP_DATA_ROOT.get() else {
        return;
    };
    let pinned_photos_root = crate::data_dir::photos_root(pinned_app_data);
    if !pinned.starts_with(&pinned_photos_root) {
        return;
    }
    if preview_dir_already_swept(&pinned) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&pinned) else {
        return;
    };
    // An iteration error is a failed entry, not a silent skip: discarding
    // it with `flatten()` could drop a stale temp from consideration and
    // still latch the dir swept below, stranding that temp for the whole
    // process. Count it as a deletion failure so the dir stays unswept
    // and a later request retries the listing.
    let mut deletion_failures = 0usize;
    // (Named apart from the iterator: shadowing `entries` here would
    // make the loop scrutee the vec being built.)
    let mut listings: Vec<_> = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => listings.push(entry),
            Err(_) => deletion_failures += 1,
        }
    }
    let entries = listings;
    // NOT recorded swept yet: the dir is latched as swept only after
    // every deletion below was attempted and succeeded (or found
    // already gone). A transient unlink/remove failure leaves it
    // unswept so a later request retries instead of stranding the temp
    // for the whole process lifetime.
    let session_start = *SESSION_START;
    let current_pid = std::process::id();
    #[cfg(unix)]
    let pinned_dir_handle = open_no_follow_sync(&pinned).ok();
    for entry in entries {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let Some(pid) = preview_temp_pid(name) else {
            continue;
        };
        if pid == current_pid {
            continue;
        }
        if !temp_pid_sweepable(pid, current_pid, preview_temp_pid_alive(pid)) {
            continue;
        }
        let path = pinned.join(&name_os);
        // Per-deletion recheck immediately before removal (see
        // `sweep_parent_still_pinned`): a swap since the listing skips
        // this temp instead of sweeping the swap target. A safety skip
        // counts as a deletion failure so the dir stays unswept for a
        // later retry instead of latching swept with the temp left
        // behind (a fresh-mtime skip below is *not* a failure: the
        // temp is legitimately not stale yet).
        if !sweep_parent_still_pinned(&path, &pinned) {
            deletion_failures += 1;
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            deletion_failures += 1;
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            deletion_failures += 1;
            continue;
        }
        match meta.modified() {
            Ok(mtime) if mtime >= session_start => continue,
            Ok(_) => {}
            Err(_) => {
                deletion_failures += 1;
                continue;
            }
        }
        // Confinement re-verified immediately before deleting, with a
        // FRESH canonicalization of the pinned dir (not the loop-stable
        // lexical `pinned` value, whose `starts_with` check could never
        // fail): if the dir no longer canonicalizes to itself under the
        // pinned photos root (component swap since the sweep start),
        // abort the whole sweep instead of deleting anything further.
        let still_confined = std::fs::canonicalize(&pinned)
            .is_ok_and(|canon| canon == pinned && canon.starts_with(&pinned_photos_root));
        if !still_confined {
            deletion_failures += 1;
            break;
        }
        #[cfg(unix)]
        {
            // Fail closed on Unix: unlink ONLY via the pinned dirfd.
            // When the dir handle/`unlinkat` is unavailable or fails,
            // record the failure and skip the file — never fall back to
            // a by-path `remove_file`, which a path swap could redirect
            // outside the pinned directory.
            match &pinned_dir_handle {
                // `ENOENT` (already gone, concurrently swept) is success.
                Some(dir_handle) => match unlink_temp_via_dir(dir_handle, &name_os) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => deletion_failures += 1,
                },
                None => deletion_failures += 1,
            }
        }
        #[cfg(not(unix))]
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => deletion_failures += 1,
        }
    }
    // Latch swept only when every attempted deletion succeeded (or the
    // file was already gone): a transient failure above leaves the dir
    // unswept so the next request retries the remaining temps.
    if deletion_failures == 0 {
        record_swept_dir(
            &mut SWEPT_PREVIEW_DIRS.lock(),
            &pinned,
            MAX_SWEPT_PREVIEW_DIRS,
        );
    }
}

fn decode_failure_fresh(key: &(PathBuf, u64, u128)) -> bool {
    DECODE_FAILURES
        .lock()
        .get(key)
        .is_some_and(|expiry| *expiry > std::time::Instant::now())
}

fn record_decode_failure(key: (PathBuf, u64, u128)) {
    let mut failures = DECODE_FAILURES.lock();
    let now = std::time::Instant::now();
    failures.retain(|_, expiry| *expiry > now);
    if failures.len() >= MAX_DECODE_FAILURE_ENTRIES {
        failures.clear();
    }
    failures.insert(key, now + DECODE_FAILURE_TTL);
}

fn clear_decode_failure(key: &(PathBuf, u64, u128)) {
    DECODE_FAILURES.lock().remove(key);
}

/// The `(path, size, mtime-nanos)` stat fingerprint embedded in a
/// source fingerprint (`len|nanos|hash`), for negative-cache keying.
fn stat_key_from_fingerprint(path: &Path, fingerprint: &str) -> Option<(PathBuf, u64, u128)> {
    let mut parts = fingerprint.split('|');
    let len = parts.next()?.parse::<u64>().ok()?;
    let nanos = parts.next()?.parse::<u128>().ok()?;
    Some((path.to_path_buf(), len, nanos))
}

pub async fn serve(
    state: Option<PhotoServiceState>,
    request: Request<Vec<u8>>,
) -> Response<Vec<u8>> {
    // Capture the session start at the module's first request, not at the
    // first stale-temp sweep deep inside a generation: the later the
    // capture, the more live foreign temps predate it (the sweep's
    // pid-liveness check covers the rest).
    let _session_start = *SESSION_START;
    let id = request.uri().path().trim_start_matches('/');
    if request.method() != Method::GET || !is_safe_photo_id(id) {
        return empty_response(StatusCode::BAD_REQUEST);
    }
    let Some(state) = state else {
        return empty_response(StatusCode::FORBIDDEN);
    };
    let row = get_cached_photo(&state.db.lock(), id).ok().flatten();
    let Some(row) = row.filter(|photo| photo.file_present) else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let root = crate::data_dir::photos_root(&state.app_data_dir);
    // Pin the cache root identity for the EXIF confinement too (first use wins):
    // `photo_caption` reads photo files outside this server and must confine to
    // the same root instead of any `wallpapers/photos` suffix anywhere.
    crate::photo_caption::pin_photos_root(&root);
    let source = state.app_data_dir.join(row.file_path);
    match load_preview(root, state.app_data_dir.clone(), source).await {
        Ok(loaded) => {
            // `no-cache` + ETag (the `wallpaper_preview` pattern): the fingerprint changes
            // with the source, so the client revalidates instead of trusting a stale
            // preview for an hour under `max-age`.
            let if_none_match = request
                .headers()
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok());
            if if_none_match_matches(if_none_match, &loaded.etag) {
                return Response::builder()
                    .status(StatusCode::NOT_MODIFIED)
                    .header(header::ETAG, loaded.etag.as_str())
                    .header(header::CACHE_CONTROL, "private, no-cache")
                    .body(Vec::new())
                    .expect("valid preview response");
            }
            Response::builder()
                .header(header::CONTENT_TYPE, "image/jpeg")
                .header(header::CACHE_CONTROL, "private, no-cache")
                .header(header::ETAG, loaded.etag.as_str())
                .body(loaded.bytes)
                .expect("valid preview response")
        }
        Err(error) => {
            tracing::debug!("photo preview unavailable for {id}: {error}");
            empty_response(StatusCode::NOT_FOUND)
        }
    }
}

fn empty_response(status: StatusCode) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .body(Vec::new())
        .expect("valid status")
}

/// `true` when an `If-None-Match` value (single tag, weak tag, list, or `*`) covers `etag`.
fn if_none_match_matches(header_value: Option<&str>, etag: &str) -> bool {
    let Some(value) = header_value else {
        return false;
    };
    value.split(',').any(|candidate| {
        let candidate = candidate.trim();
        let candidate = candidate.strip_prefix("W/").unwrap_or(candidate);
        candidate == "*" || candidate == etag
    })
}

struct LoadedPreview {
    bytes: Vec<u8>,
    etag: String,
}

/// Strong ETag for a fingerprint (its alphabet is digits, `|` and hex, safe quoted).
fn etag_for(fingerprint: &str) -> String {
    format!("\"{fingerprint}\"")
}

/// What identifies one version of a source photo: size, modification time and a bounded
/// content hash (stored next to the cached preview). Two same-size/same-mtime replacements
/// with different bytes therefore never share a fingerprint.
fn source_fingerprint(len: u64, modified: SystemTime, content_hash: u64) -> String {
    let nanos = modified
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{len}|{nanos}|{content_hash:016x}")
}

fn fnv1a_bytes(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Opens a file without following any symlink component: callers pass a canonical
/// (absolute, symlink-resolved) path, and each component is opened relative to the
/// previous directory fd with `O_NOFOLLOW`, so a swapped-in intermediate symlink after
/// canonicalization is refused rather than followed into a directory the confinement
/// check never saw. `O_NONBLOCK` keeps a swapped-in FIFO/device from wedging the open
/// before the caller fstats the fd and rejects non-regular files. The sync walk is a
/// handful of syscalls; converting the std file keeps the call sites async.
async fn open_no_follow(path: &Path) -> io::Result<tokio::fs::File> {
    let file = open_no_follow_sync(path)?;
    Ok(tokio::fs::File::from_std(file))
}

/// Blocking twin of [`open_no_follow`] for the generation thread, with the same
/// fd-relative walk (see [`open_walk_no_follow`]).
pub(crate) fn open_no_follow_sync(path: &Path) -> io::Result<std::fs::File> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        open_walk_no_follow(path)
    }
    #[cfg(windows)]
    {
        open_windows_no_follow(path)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        // Fail closed: a plain `File::open` follows symlinks, which would
        // defeat the confinement this helper exists to enforce.
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "no-follow open is unsupported on this platform",
        ))
    }
}

/// Windows open without following the final symlink: attributes are checked
/// first (no-follow `GetFileAttributesW` refuses reparse points and devices —
/// a plain `File::open` of a pipe/device path can block indefinitely), then
/// a *synchronous* `CreateFileW` with `FILE_FLAG_OPEN_REPARSE_POINT`, so even
/// a symlink swapped in after the check opens as the reparse point itself
/// (refused by the handle recheck below, never followed into its target),
/// and the *handle's* attributes are rechecked
/// (`GetFileInformationByHandle`) before the handle's final path is verified
/// against the caller's canonical `path`.
///
/// The handle must be synchronous: every caller reads/seeks it through the
/// std/tokio `File` surface (`read`, `seek`, `take(..).read_to_end`), and a
/// `FILE_FLAG_OVERLAPPED` handle wrapped as a sync `File` does not honor
/// file-pointer sync reads (overlapped I/O needs an explicit `OVERLAPPED`
/// per operation, which none of those paths supply). FIFO residual of the
/// sync open: a blocking open needs a pipe/device *named at the filesystem
/// path itself* — on Windows those live in the device namespace and reach a
/// filesystem path only through a symlink/junction (a reparse point,
/// opened-and-refused above without following) or a device path (refused by
/// the attribute checks), so within the pinned cache roots the residual is
/// documented rather than eliminated; the Unix twin uses `O_NONBLOCK` +
/// fstat for the same reason.
#[cfg(windows)]
fn open_windows_no_follow(path: &Path) -> io::Result<std::fs::File> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;

    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn GetFileAttributesW(lp_file_name: *const u16) -> u32;
        fn GetFileInformationByHandle(h_file: *mut c_void, lp_file_information: *mut u8) -> i32;
    }
    const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;
    const FILE_ATTRIBUTE_DEVICE: u32 = 0x0000_0040;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    // Required for directory handles; harmless for files (round-7 commands fix).
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path for the calls
    // below; the returned handle is owned by the `File` constructed from
    // it. The extern block above is declared at function scope, so all
    // three calls are in scope in this single block; the handle attribute
    // recheck runs inside it (a device/reparse point swapped in after the
    // pre-check is refused from the handle itself) before the `File` is
    // handed out.
    let file = unsafe {
        use std::os::windows::io::AsRawHandle;
        let attrs = GetFileAttributesW(wide.as_ptr());
        if attrs == INVALID_FILE_ATTRIBUTES {
            return Err(io::Error::last_os_error());
        }
        if attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to open a reparse point or device",
            ));
        }
        let handle = CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        );
        if handle.is_null() || handle as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        let file = std::fs::File::from_raw_handle(handle as std::os::windows::io::RawHandle);
        let mut info = [0u8; 52];
        if GetFileInformationByHandle(file.as_raw_handle() as *mut c_void, info.as_mut_ptr()) == 0 {
            return Err(io::Error::last_os_error());
        }
        let handle_attrs = u32::from_le_bytes([info[0], info[1], info[2], info[3]]);
        if handle_attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to open a reparse point or device",
            ));
        }
        file
    };
    verify_final_path(&file, path)?;
    Ok(file)
}

/// Opens the canonical `path` component-by-component with `openat` (declared directly:
/// the app crate has no direct `libc` dependency to take it from). Intermediate
/// components must be directories and no component may be a symlink.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn open_walk_no_follow(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;
    use std::path::Component;

    extern "C" {
        fn openat(
            dirfd: std::ffi::c_int,
            pathname: *const std::ffi::c_char,
            flags: std::ffi::c_int,
            ...
        ) -> std::ffi::c_int;
    }
    const AT_FDCWD: std::ffi::c_int = -100;
    const O_RDONLY: std::ffi::c_int = 0;
    #[cfg(target_os = "macos")]
    const O_NOFOLLOW: std::ffi::c_int = 0x0100;
    #[cfg(target_os = "macos")]
    const O_NONBLOCK: std::ffi::c_int = 0x0004;
    #[cfg(target_os = "macos")]
    const O_DIRECTORY: std::ffi::c_int = 0x0010_0000;
    #[cfg(target_os = "macos")]
    const O_CLOEXEC: std::ffi::c_int = 0x0100_0000;
    #[cfg(target_os = "linux")]
    const O_NOFOLLOW: std::ffi::c_int = 0x2_0000;
    #[cfg(target_os = "linux")]
    const O_NONBLOCK: std::ffi::c_int = 0x0800;
    #[cfg(target_os = "linux")]
    const O_DIRECTORY: std::ffi::c_int = 0x1_0000;
    #[cfg(target_os = "linux")]
    const O_CLOEXEC: std::ffi::c_int = 0x8_0000;

    // Absolute paths only, and only Normal components after the root: a
    // relative path (or one carrying `.`/`..`) must be refused outright
    // rather than silently re-rooted at `/` from its Normal components.
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "open_walk_no_follow needs an absolute path",
        ));
    }
    let mut components: Vec<std::ffi::OsString> = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => components.push(name.to_os_string()),
            Component::RootDir => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "open_walk_no_follow refuses non-normal path components",
                ));
            }
        }
    }
    if components.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "open_walk_no_follow needs a non-root path",
        ));
    }
    let root = std::ffi::CString::new("/").expect("static");
    // SAFETY: plain openat calls on NUL-terminated component strings; every fd is
    // wrapped in a File (and closed on drop) as soon as it exists.
    unsafe {
        let mut fd = openat(
            AT_FDCWD,
            root.as_ptr(),
            O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
        );
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let last = components.len() - 1;
        for (index, component) in components.iter().enumerate() {
            let name = std::ffi::CString::new(component.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL")
            })?;
            let mut flags = O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC;
            if index != last {
                flags |= O_DIRECTORY;
            }
            let next = openat(fd, name.as_ptr(), flags);
            // The previous directory fd has done its job either way.
            drop(std::fs::File::from_raw_fd(fd));
            fd = next;
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(std::fs::File::from_raw_fd(fd))
    }
}

/// Windows: verifies the opened handle's final path (via `GetFinalPathNameByHandleW`,
/// declared directly — the `windows` crate feature for it is not enabled here) names
/// exactly the caller-canonicalized `expected` path, so a symlink swapped in after
/// canonicalization is refused instead of read through. The expected path is passed
/// in by the caller (which canonicalized it); re-canonicalizing `path` here after
/// the open would resolve whatever is at the path *now* and could bless the swap.
#[cfg(windows)]
fn verify_final_path(file: &std::fs::File, expected: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    // Exact wide-unit comparison (only the verbatim prefix is normalized and
    // `/` folded to `\`): a lossy/lowercased string compare could equate
    // distinct paths (lone surrogates collapse to U+FFFD; case-folding can
    // merge names the on-disk directory distinguishes in its records).
    fn normalize(mut wide: Vec<u16>) -> Vec<u16> {
        for unit in wide.iter_mut() {
            if *unit == b'/' as u16 {
                *unit = b'\\' as u16;
            }
        }
        let unc_prefix: Vec<u16> = r"\\?\UNC\".encode_utf16().collect();
        let verbatim_prefix: Vec<u16> = r"\\?\".encode_utf16().collect();
        if wide.len() >= unc_prefix.len() && wide[..unc_prefix.len()] == unc_prefix[..] {
            let mut out: Vec<u16> = vec![b'\\' as u16, b'\\' as u16];
            out.extend_from_slice(&wide[unc_prefix.len()..]);
            out
        } else if wide.len() >= verbatim_prefix.len()
            && wide[..verbatim_prefix.len()] == verbatim_prefix[..]
        {
            wide[verbatim_prefix.len()..].to_vec()
        } else {
            wide
        }
    }
    let final_path = final_path_wide_of_handle(file)?;
    let expected: Vec<u16> = expected.as_os_str().encode_wide().collect();
    if normalize(final_path) != normalize(expected) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "opened file is not at the expected path",
        ));
    }
    Ok(())
}

/// Raw wide units of a handle's final path (no lossy conversion), for exact
/// comparison in `verify_final_path`.
#[cfg(windows)]
fn final_path_wide_of_handle(file: &std::fs::File) -> io::Result<Vec<u16>> {
    use std::os::windows::io::AsRawHandle;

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
                0, // VOLUME_NAME_DOS (0x2 is VOLUME_NAME_NT, which returns \??\ paths)
            )
        };
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if (n as usize) < buf.len() {
            break n as usize;
        }
        buf.resize(n as usize + 1, 0);
    };
    Ok(buf[..len].to_vec())
}

/// Captures the expected preview parent at generation start. On Windows the
/// capture goes through an opened parent handle's final path (the handle is
/// opened no-follow against the canonical parent and its *own* final path
/// is the capture, so a by-path re-canonicalization later cannot redefine
/// it); elsewhere the canonical parent. Any failure is an error the caller
/// propagates — there is no write-time derivation fallback.
fn capture_expected_parent(parent: &Path, root: &Path) -> io::Result<PathBuf> {
    // Pin the *confirmed* parent: the capture must stay inside the
    // confined canonical root the caller revalidated the source against.
    // A parent component swapped for a symlink after that revalidation
    // would otherwise canonicalize outside the root and redefine the
    // expected parent at write time.
    #[cfg(windows)]
    {
        let canon = std::fs::canonicalize(parent)?;
        if !canon.starts_with(root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "preview parent is outside the pinned photos root",
            ));
        }
        let handle = open_windows_no_follow(&canon)?;
        // Exact wide-unit comparison (see `verify_final_path`): a
        // lossy `String`/`PathBuf` compare of the handle's final path
        // could equate distinct paths (lone surrogates collapse to
        // U+FFFD) and bless a swapped parent. `canon` already passed
        // the `starts_with(root)` confinement check above.
        verify_final_path(&handle, &canon).map_err(|_| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "preview parent changed while being pinned",
            )
        })?;
        Ok(canon)
    }
    #[cfg(not(windows))]
    {
        let canon = std::fs::canonicalize(parent)?;
        if !canon.starts_with(root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "preview parent is outside the pinned photos root",
            ));
        }
        Ok(canon)
    }
}

/// Windows `BY_HANDLE_FILE_INFORMATION` via `GetFileInformationByHandle`:
/// `(volume-serial ^ file-index) identity, hard-link count`. Declared directly
/// (the `windows` crate feature for it is not enabled here); the stable
/// `MetadataExt` surface has no file index (`windows_by_handle` is unstable),
/// and its creation/write-time composite is spoofable by a same-size/same-mtime
/// replacement that copies timestamps.
#[cfg(windows)]
fn windows_file_info(handle: *mut std::ffi::c_void) -> Option<(u64, u32)> {
    // The real `BY_HANDLE_FILE_INFORMATION` layout (52 bytes): file size, link
    // count, then the file index — in that order. (The previous hand-rolled
    // copy omitted the size fields, so `n_number_of_links` read the file
    // index low half and the "index" it computed was the file size.)
    #[repr(C)]
    struct ByHandleFileInformation {
        dw_file_attributes: u32,
        ft_creation_time: (u32, u32),
        ft_last_access_time: (u32, u32),
        ft_last_write_time: (u32, u32),
        dw_volume_serial_number: u32,
        n_file_size_high: u32,
        n_file_size_low: u32,
        n_number_of_links: u32,
        n_file_index_high: u32,
        n_file_index_low: u32,
    }
    const _: () = assert!(std::mem::size_of::<ByHandleFileInformation>() == 52);
    extern "system" {
        fn GetFileInformationByHandle(
            h_file: *mut std::ffi::c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
    }
    let mut info = ByHandleFileInformation {
        dw_file_attributes: 0,
        ft_creation_time: (0, 0),
        ft_last_access_time: (0, 0),
        ft_last_write_time: (0, 0),
        dw_volume_serial_number: 0,
        n_file_size_high: 0,
        n_file_size_low: 0,
        n_number_of_links: 0,
        n_file_index_high: 0,
        n_file_index_low: 0,
    };
    // SAFETY: `handle` is a live file handle from the caller; `info` is a valid
    // writable buffer for the call.
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    if ok == 0 {
        return None;
    }
    let file_index = ((u64::from(info.n_file_index_high)) << 32) | u64::from(info.n_file_index_low);
    // Mix the creation FILETIME in: a deleted file's index can be reused by a
    // same-size/same-mtime replacement, but its creation time cannot match the
    // predecessor's, so the identity separates them. (An in-place same-length
    // edit keeps file id, index and creation time — that case is handled by
    // never trusting the hash cache without a ctime, see `content_hash`.)
    // FILETIME: low word first, high word second.
    let creation = (u64::from(info.ft_creation_time.1)) << 32 | u64::from(info.ft_creation_time.0);
    let id = file_index
        ^ u64::from(info.dw_volume_serial_number).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ creation.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    Some((id, info.n_number_of_links))
}

/// Hard-link count of an opened Windows file (`None` where unavailable).
#[cfg(windows)]
pub(crate) fn windows_link_count(file: &std::fs::File) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    windows_file_info(file.as_raw_handle() as *mut std::ffi::c_void).map(|(_, n)| n)
}

/// Per-file identity from an *open handle* (Windows: the `FILE_ID` above, which
/// a timestamp-copying replacement cannot spoof; elsewhere [`file_inode`] of the
/// fd's metadata).
pub(crate) fn file_identity_for_handle(file: &std::fs::File, metadata: &std::fs::Metadata) -> u64 {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        if let Some((id, _)) = windows_file_info(file.as_raw_handle() as *mut std::ffi::c_void) {
            if id != 0 {
                return id;
            }
        }
        file_inode(metadata)
    }
    #[cfg(not(windows))]
    {
        let _ = file;
        file_inode(metadata)
    }
}

/// [`file_identity_for_handle`] for the async (tokio) twin.
fn tokio_file_identity(file: &tokio::fs::File, metadata: &std::fs::Metadata) -> u64 {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        if let Some((id, _)) = windows_file_info(file.as_raw_handle() as *mut std::ffi::c_void) {
            if id != 0 {
                return id;
            }
        }
        file_inode(metadata)
    }
    #[cfg(not(windows))]
    {
        let _ = file;
        file_inode(metadata)
    }
}

/// Hard-link count of an opened Windows tokio file (`None` where unavailable).
#[cfg(windows)]
pub(crate) fn tokio_windows_link_count(file: &tokio::fs::File) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    windows_file_info(file.as_raw_handle() as *mut std::ffi::c_void).map(|(_, n)| n)
}

/// `true` for a file with more than one hard link: a planted hard link inside
/// the cache root passes the `starts_with` confinement (it *is* the path) while
/// naming a file outside it, so multi-link sources are refused. This helper is
/// the Unix (`nlink`) surface; Windows has no stable metadata link count, so
/// its call sites additionally query the opened handle
/// (`windows_link_count` / `tokio_windows_link_count`) and fail closed when the
/// count is unavailable — on the async fingerprint, cached-serve and sync
/// generation paths alike.
fn has_multiple_links(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.nlink() > 1
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

/// Stable per-file identity for the hash cache key: `(dev, ino)` on Unix, the NTFS file
/// index on Windows, `0` where neither exists (the size+mtime parts still apply).
pub(crate) fn file_inode(metadata: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.dev().wrapping_mul(1 << 32) ^ metadata.ino()
    }
    #[cfg(windows)]
    {
        // `MetadataExt::file_index` is unstable (`windows_by_handle`); the stable
        // per-file fields (creation FILETIME + attributes) still separate a same-size/
        // same-mtime replacement in the common case.
        use std::os::windows::fs::MetadataExt;
        let mut h = u64::from(metadata.file_attributes());
        h = h.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ metadata.creation_time();
        h = h.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ metadata.last_write_time();
        h
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = metadata;
        0
    }
}

/// Change-time stamp of a file in nanoseconds where the OS exposes one (Unix
/// `ctime`), `0` elsewhere (the size/mtime/inode parts of the cache key still apply,
/// and the post-read revalidation below still catches mid-read changes there).
fn file_ctime_nanos(metadata: &std::fs::Metadata) -> i128 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec())
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        0
    }
}

/// Modification time in nanoseconds since the epoch (`0` before the epoch / unknown).
fn modified_nanos(modified: SystemTime) -> u128 {
    modified
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

/// Content hash of an already-open source file, bounded by the ingest cap and cached by
/// `(path, size, mtime, ctime, inode)` so an unchanged stat does not re-read a large
/// photo per request (the inode/ctime come from this fd's fstat, so they describe the
/// hashed file). The fd is re-statted after the read and the entry is discarded (not
/// cached, and an error returned) when size/mtime/ctime/inode moved under the read.
async fn content_hash(
    path: &Path,
    len: u64,
    modified: SystemTime,
    file: &mut tokio::fs::File,
) -> anyhow::Result<u64> {
    let nanos = modified_nanos(modified);
    let pre = file.metadata().await?;
    let inode = tokio_file_identity(file, &pre);
    let ctime = file_ctime_nanos(&pre);
    // The cache is only trusted with a ctime: on Windows `ctime` is always 0, and
    // (path, size, mtime, file-id) cannot distinguish an in-place same-length
    // edit whose mtime was reset to the cached value — the file identity and
    // creation time are unchanged too. Rehashing is the sound option there; the
    // fingerprint then changes with the bytes. (Keying on the handle's creation
    // time instead would still miss the in-place edit.)
    if ctime != 0 {
        if let Some(&(_, _, _, _, hash)) = HASH_CACHE.lock().get(path).filter(
            |&&(cached_len, cached_nanos, cached_ctime, cached_inode, _)| {
                cached_len == len
                    && cached_nanos == nanos
                    && cached_ctime == ctime
                    && cached_inode == inode
            },
        ) {
            return Ok(hash);
        }
    }
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut total: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        total += n as u64;
        anyhow::ensure!(
            total <= truongpaper_photo_api::queue::MAX_IMAGE_BYTES as u64,
            "photo file exceeds the preview size limit"
        );
        hash = fnv1a_bytes(hash, &buf[..n]);
    }
    anyhow::ensure!(
        total == len,
        "photo changed while it was being fingerprinted"
    );
    // Post-read revalidation: a replacement landing during the read (same size, new
    // mtime/ctime/inode) must not be cached under the pre-read stat.
    let post = file.metadata().await?;
    anyhow::ensure!(
        post.is_file()
            && post.len() == len
            && post.modified().map_or(0, modified_nanos) == nanos
            && file_ctime_nanos(&post) == ctime
            && tokio_file_identity(file, &post) == inode,
        "photo changed while it was being fingerprinted"
    );
    let mut cache = HASH_CACHE.lock();
    if cache.len() >= 512 {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (len, nanos, ctime, inode, hash));
    Ok(hash)
}

/// Blocking twin of [`content_hash`] for the generation thread (no stat cache: a miss is
/// rare, and the fingerprint comparison must cover the bytes the decoder is about to
/// see). `expected` is the fd stat taken just before the read and `expected_id`
/// its handle identity ([`file_identity_for_handle`]): the byte count must
/// match its length exactly, and the fd is re-statted afterwards, so a file that grows,
/// shrinks or is replaced under the read is refused instead of hashed halfway.
fn content_hash_sync(
    file: &mut std::fs::File,
    expected: &std::fs::Metadata,
    expected_id: u64,
) -> anyhow::Result<u64> {
    use std::io::Read;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut total: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        anyhow::ensure!(
            total <= truongpaper_photo_api::queue::MAX_IMAGE_BYTES as u64,
            "photo file exceeds the preview size limit"
        );
        hash = fnv1a_bytes(hash, &buf[..n]);
    }
    anyhow::ensure!(
        total == expected.len(),
        "photo changed while it was being fingerprinted"
    );
    let post = file.metadata()?;
    anyhow::ensure!(
        post.is_file()
            && post.len() == expected.len()
            && post.modified().map_or(0, modified_nanos)
                == expected.modified().map_or(0, modified_nanos)
            && file_ctime_nanos(&post) == file_ctime_nanos(expected)
            && file_identity_for_handle(file, &post) == expected_id,
        "photo changed while it was being fingerprinted"
    );
    Ok(hash)
}

fn fingerprint_path(preview: &Path) -> PathBuf {
    let mut os = preview.as_os_str().to_os_string();
    os.push(".fp");
    PathBuf::from(os)
}

/// Opens `source` (no-follow where available), fstats the opened fd, and returns its
/// fingerprint — the single-open flow, so metadata and hash describe the same file the
/// checks just saw. Mirror the download ingest cap: a cached file larger than any
/// legitimate download is refused before the decoder sees it (which also caps it).
/// The fd is dropped as soon as the fingerprint is captured: generation
/// re-opens and re-verifies the file under the lock, so retaining the
/// async fd across the lock wait/decode only pinned an FD for nothing.
async fn fingerprint_open(path: &Path) -> anyhow::Result<String> {
    let mut file = open_no_follow(path).await?;
    let metadata = file.metadata().await?;
    anyhow::ensure!(metadata.is_file(), "photo is not a regular file");
    anyhow::ensure!(
        !has_multiple_links(&metadata),
        "photo has multiple hard links"
    );
    #[cfg(windows)]
    anyhow::ensure!(
        tokio_windows_link_count(&file).is_some_and(|links| links <= 1),
        "photo has multiple hard links or link count unavailable"
    );
    anyhow::ensure!(
        metadata.len() <= truongpaper_photo_api::queue::MAX_IMAGE_BYTES as u64,
        "photo file exceeds the preview size limit"
    );
    let hash = content_hash(path, metadata.len(), metadata.modified()?, &mut file).await?;
    let fingerprint = source_fingerprint(metadata.len(), metadata.modified()?, hash);
    drop(file);
    Ok(fingerprint)
}

/// Memory twin of `encode_photo_preview` for platforms without `/dev/fd`, over
/// bytes already read from the verified fd. The decode goes through the
/// photo-api crate's bytes entry (`decode_photo_bytes_for_wgpu`) so the
/// non-Unix path gets exactly the Unix encoder's accounting — WebP EXIF
/// prescan, retained-peak limits and decoder allocation limits — instead of
/// a local width/total-bytes check that missed animated-WebP retained
/// buffers and oversized EXIF chunks. The crate decode applies EXIF
/// orientation and downscales into the 800 px box, matching the preview's
/// 800 px cap; only the JPEG encode is local.
#[cfg(not(unix))]
fn encode_preview_from_memory(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    use image::ImageEncoder;
    let decoded = truongpaper_photo_api::decoder::decode_photo_bytes_for_wgpu(bytes, 800)?;
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
        .encode_image(&image::DynamicImage::ImageRgba8(decoded.rgba).into_rgb8())?;
    Ok(out)
}

/// Canonical app-data root pinned at first use: the cache root is derived from
/// it lexically (`<pinned>/wallpapers/photos`), so a `wallpapers/photos`
/// symlink swapped in *below* the app-data dir (even before the first request)
/// cannot redefine the root — canonicalizing the photos dir in isolation
/// would happily resolve the swap and then confine against the target.
/// A mismatch between the canonical photos dir and the pinned derivation is
/// refused rather than served.
static PINNED_APP_DATA_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

async fn pinned_photos_root(app_data_dir: &Path, root: &Path) -> anyhow::Result<PathBuf> {
    let root = tokio::fs::canonicalize(root).await?;
    let pinned = match PINNED_APP_DATA_ROOT.get() {
        Some(pinned) => pinned.clone(),
        None => {
            let canonical = tokio::fs::canonicalize(app_data_dir).await?;
            match PINNED_APP_DATA_ROOT.set(canonical.clone()) {
                Ok(()) => canonical,
                Err(_) => PINNED_APP_DATA_ROOT
                    .get()
                    .cloned()
                    .expect("set by the racing initializer"),
            }
        }
    };
    let expected = crate::data_dir::photos_root(&pinned);
    anyhow::ensure!(
        root == expected,
        "photo cache root is not the pinned app-data photos directory"
    );
    Ok(root)
}

async fn load_preview(
    root: PathBuf,
    app_data_dir: PathBuf,
    source: PathBuf,
) -> anyhow::Result<LoadedPreview> {
    let root = pinned_photos_root(&app_data_dir, &root).await?;
    let original = tokio::fs::canonicalize(source).await?;
    anyhow::ensure!(original.starts_with(&root), "photo is outside its cache");
    // Negative cache: a recent decode failure for this exact stat
    // fingerprint refuses before the fingerprint/decode work (and
    // before queueing behind the generation lock). Stat-only, so no
    // rehash is needed to consult it.
    if let Ok(meta) = tokio::fs::metadata(&original).await {
        if meta.is_file() {
            let key = (
                original.clone(),
                meta.len(),
                meta.modified().map_or(0, modified_nanos),
            );
            if decode_failure_fresh(&key) {
                return Err(anyhow::anyhow!(
                    "photo preview decode recently failed for this file version"
                ));
            }
        }
    }
    let fingerprint = fingerprint_open(&original).await?;
    let preview = photo_preview_path(&original);
    if let Some(bytes) = cached_preview(&preview, &fingerprint).await {
        return Ok(LoadedPreview {
            bytes,
            etag: etag_for(&fingerprint),
        });
    }

    // One full-size decode at a time, on a worker thread. Warm thumbnails bypass this lock.
    let _generate = GENERATE_PREVIEW.lock().await;
    // Re-validate under the lock: while waiting, the source may have been replaced (a
    // re-download) or swapped for something outside the cache root — re-canonicalize and
    // re-confine, then fingerprint the *opened* replacement.
    let original = tokio::fs::canonicalize(&original).await?;
    anyhow::ensure!(original.starts_with(&root), "photo is outside its cache");
    let fingerprint = fingerprint_open(&original).await?;
    let preview = photo_preview_path(&original);
    // Sweep this photo directory's stale `.part` temps from previous
    // sessions once (confined listing, our temp pattern only).
    if let Some(parent) = preview.parent() {
        sweep_stale_preview_temps(parent);
    }
    if let Some(bytes) = cached_preview(&preview, &fingerprint).await {
        return Ok(LoadedPreview {
            bytes,
            etag: etag_for(&fingerprint),
        });
    }
    // Re-check the negative cache under the generation lock: a
    // concurrent request for this same file version may have failed
    // its decode (and recorded the failure) while this request waited
    // for the lock — without the re-check, duplicates re-decode
    // serially behind the lock on every burst.
    if let Some(key) = stat_key_from_fingerprint(&original, &fingerprint) {
        if decode_failure_fresh(&key) {
            return Err(anyhow::anyhow!(
                "photo preview decode recently failed for this file version"
            ));
        }
    }
    let root = root.clone();
    // Captured at generation start (before the decode): the Windows atomic-write
    // fallback pins the preview's parent against this, so a parent swapped
    // for a symlink before the *write* cannot redefine the expected parent
    // the way deriving it at write time would. On Windows the capture goes
    // through an opened parent handle's final path; a failed capture fails
    // the generation (no write-time derivation fallback).
    let expected_parent = capture_expected_parent(
        preview
            .parent()
            .ok_or_else(|| anyhow::anyhow!("preview file has no parent directory"))?,
        &root,
    )?;
    let original_for_encode = original.clone();
    let fingerprint_for_encode = fingerprint.clone();
    let preview_for_encode = preview.clone();
    let generated = tokio::task::spawn_blocking(move || {
        // Confinement, regular-file and size checks again on the blocking thread, right
        // before the decoder opens the path — and from an fd opened here, so the hashed
        // bytes are the ones fingerprinted.
        let canon = std::fs::canonicalize(&original_for_encode)?;
        anyhow::ensure!(canon.starts_with(&root), "photo is outside its cache");
        let mut opened = open_no_follow_sync(&canon)?;
        let checked = opened.metadata()?;
        anyhow::ensure!(checked.is_file(), "photo is not a regular file");
        anyhow::ensure!(
            !has_multiple_links(&checked),
            "photo has multiple hard links"
        );
        #[cfg(windows)]
        anyhow::ensure!(
            windows_link_count(&opened).is_some_and(|links| links <= 1),
            "photo has multiple hard links or link count unavailable"
        );
        anyhow::ensure!(
            checked.len() <= truongpaper_photo_api::queue::MAX_IMAGE_BYTES as u64,
            "photo file exceeds the preview size limit"
        );
        let checked_id = file_identity_for_handle(&opened, &checked);
        let opened_hash = content_hash_sync(&mut opened, &checked, checked_id)?;
        anyhow::ensure!(
            source_fingerprint(checked.len(), checked.modified()?, opened_hash)
                == fingerprint_for_encode,
            "original changed while generating its preview"
        );
        // Decode from the verified fd, never a reopened path: on Unix via /dev/fd (a
        // dup of this exact file, rewound first); elsewhere read the verified fd's
        // bytes (bounded by the fstat length just checked) and decode from memory.
        // The path inode is still re-verified immediately before decoding so a swap
        // landing between the hash and the decode is refused, and the after-encode
        // re-hash of the *same fd* below catches any in-place change during decoding.
        {
            use std::io::Seek;
            opened.seek(std::io::SeekFrom::Start(0))?;
        }
        let opened_inode = file_inode(&checked);
        if opened_inode != 0 {
            let path_inode = std::fs::metadata(&canon).map_or(0, |m| file_inode(&m));
            anyhow::ensure!(
                path_inode == opened_inode,
                "original changed while generating its preview"
            );
        }
        #[cfg(unix)]
        let bytes = {
            use std::os::unix::io::AsRawFd;
            let decode_path = PathBuf::from(format!("/dev/fd/{}", opened.as_raw_fd()));
            encode_photo_preview(&decode_path)?
        };
        #[cfg(not(unix))]
        let bytes = {
            use std::io::Read;
            let mut source_bytes = Vec::new();
            // `by_ref().take(..)`: a plain `opened.take(..)` moves the
            // receiver into the adapter, and the same fd is re-read and
            // re-hashed below — a compile break on non-Unix targets.
            opened
                .by_ref()
                .take(checked.len() + 1)
                .read_to_end(&mut source_bytes)?;
            anyhow::ensure!(
                source_bytes.len() as u64 == checked.len(),
                "original changed while generating its preview"
            );
            encode_preview_from_memory(&source_bytes)?
        };
        // After-encode check on the same fd that was decoded (no path reopen): the
        // fd must still be the regular file that was hashed, with the same bytes.
        {
            use std::io::Seek;
            opened.seek(std::io::SeekFrom::Start(0))?;
        }
        let after = opened.metadata()?;
        anyhow::ensure!(after.is_file(), "photo is not a regular file");
        let after_id = file_identity_for_handle(&opened, &after);
        let after_hash = content_hash_sync(&mut opened, &after, after_id)?;
        anyhow::ensure!(
            source_fingerprint(after.len(), after.modified()?, after_hash)
                == fingerprint_for_encode,
            "original changed while generating its preview"
        );
        // Post-decode source revalidation (mirroring the pre-decode check
        // above): the source may have been deleted while decoding — the
        // opened fd still hashes identically, so the fd checks pass —
        // and saving now would resurrect an orphan preview (plus its
        // sidecar) for a photo that no longer exists. Re-canonicalize
        // and re-confine the path, and require the path inode to still
        // be the decoded file's before any cache write.
        let canon_after = std::fs::canonicalize(&original_for_encode)?;
        anyhow::ensure!(canon_after.starts_with(&root), "photo is outside its cache");
        if opened_inode != 0 {
            let path_meta = std::fs::metadata(&canon_after)?;
            anyhow::ensure!(path_meta.is_file(), "photo is not a regular file");
            anyhow::ensure!(
                file_inode(&path_meta) == opened_inode,
                "original changed while generating its preview"
            );
        }
        // A cache-write failure is a generation failure (negative-
        // cached by the caller like a decode failure): swallowing it
        // as a success cleared any recorded failure and rehashed +
        // re-decoded on every request against a permanently
        // unwritable cache (the `wallpaper_preview` pattern).
        save_preview(
            &preview_for_encode,
            &bytes,
            &fingerprint_for_encode,
            Some(&expected_parent),
        )
        .map_err(|error| {
            anyhow::anyhow!(
                "could not cache photo preview {}: {error}",
                preview_for_encode.display()
            )
        })?;
        Ok(bytes)
    })
    .await;
    match generated {
        Ok(Ok(bytes)) => {
            if let Some(key) = stat_key_from_fingerprint(&original, &fingerprint) {
                clear_decode_failure(&key);
            }
            Ok(LoadedPreview {
                bytes,
                etag: etag_for(&fingerprint),
            })
        }
        Ok(Err(error)) => {
            // Negative-cache the undecodable stat fingerprint: the
            // next requests for this file version refuse quickly
            // instead of rehashing and re-decoding behind the lock.
            if let Some(key) = stat_key_from_fingerprint(&original, &fingerprint) {
                record_decode_failure(key);
            }
            Err(error)
        }
        Err(join_error) => {
            // A panicked decode is a decode failure too: negative-cache
            // it (mirroring `wallpaper_preview`) so every request does
            // not re-run the panicking decode.
            if let Some(key) = stat_key_from_fingerprint(&original, &fingerprint) {
                record_decode_failure(key);
            }
            Err(join_error.into())
        }
    }
}

/// Content hash of a cached preview's bytes, recorded in its sidecar so a preview
/// file swapped after the sidecar landed (or a sidecar left over from an older preview
/// of the same source) cannot pair with a fingerprint it was never generated for.
fn preview_hash(bytes: &[u8]) -> u64 {
    fnv1a_bytes(0xcbf2_9ce4_8422_2325, bytes)
}

/// Serves the cached preview only when its stored source fingerprint still matches, the
/// preview bytes still hash to the value the sidecar recorded alongside that
/// fingerprint, and it is within the size bound. Both files are opened first and
/// fstat-checked on the fd (no check-then-open TOCTOU on paths), the sidecar read is
/// bounded, and the preview read is capped at `cap + 1` so a cache file that grows
/// mid-read is refused. Sidecars written before the preview hash existed simply miss
/// and the preview is regenerated.
async fn cached_preview(path: &Path, fingerprint: &str) -> Option<Vec<u8>> {
    let sidecar = open_no_follow(&fingerprint_path(path)).await.ok()?;
    let sidecar_meta = sidecar.metadata().await.ok()?;
    if !sidecar_meta.is_file()
        || sidecar_meta.len() > MAX_SIDECAR_BYTES
        || has_multiple_links(&sidecar_meta)
    {
        return None;
    }
    #[cfg(windows)]
    if !tokio_windows_link_count(&sidecar).is_some_and(|links| links <= 1) {
        return None;
    }
    let mut stored = String::new();
    sidecar
        .take(MAX_SIDECAR_BYTES + 1)
        .read_to_string(&mut stored)
        .await
        .ok()?;
    // `<source fingerprint>|<preview hash>`: the fingerprint itself contains `|`, so
    // split the preview hash off the end.
    let (stored_fingerprint, stored_preview_hash) = stored.trim().rsplit_once('|')?;
    if stored_fingerprint != fingerprint {
        return None;
    }
    let file = open_no_follow(path).await.ok()?;
    let metadata = file.metadata().await.ok()?;
    if !metadata.is_file()
        || metadata.len() > MAX_CACHED_PREVIEW_BYTES
        || has_multiple_links(&metadata)
    {
        return None;
    }
    #[cfg(windows)]
    if !tokio_windows_link_count(&file).is_some_and(|links| links <= 1) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_CACHED_PREVIEW_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    (bytes.len() as u64 <= MAX_CACHED_PREVIEW_BYTES
        && format!("{:016x}", preview_hash(&bytes)) == stored_preview_hash)
        .then_some(bytes)
}

/// Writes `contents` to `target` via a unique `create_new` (O_EXCL) temp sibling +
/// rename: a pre-planted symlink at a predictable `.part` path is refused instead of
/// followed, and a collision moves on to the next unique name (the `backup.rs` pattern).
/// The parent directory is pinned where the platform allows it (Unix `openat`/
/// `renameat` relative to a directory fd, so a swapped parent symlink cannot redirect
/// the temp or the rename); elsewhere (Windows) the parent is re-canonicalized
/// immediately before the create and again before the rename, and the created temp's
/// final path must name the expected canonical parent before it is renamed.
fn write_atomic_excl(
    target: &Path,
    contents: &[u8],
    _expected_parent: Option<&Path>,
) -> io::Result<()> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let target_name = target
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target has no file name"))?;
    for _attempt in 0..16 {
        let temp_name = format!(
            "{}.part{}-{}",
            target_name.to_string_lossy(),
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            if write_atomic_pinned(parent, target_name, &temp_name, contents)? {
                return Ok(());
            }
            continue;
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            match write_atomic_fallback(parent, target, &temp_name, contents, _expected_parent) {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not claim a unique preview temp file",
    ))
}

/// Unix pinned write: temp creation and rename are relative to an opened parent
/// directory fd (`openat`/`renameat` with `O_NOFOLLOW` on the temp), so a parent
/// swapped for a symlink after any check cannot redirect either operation.
/// Returns `false` when the temp name was already taken.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn write_atomic_pinned(
    parent: &Path,
    target_name: &std::ffi::OsStr,
    temp_name: &str,
    contents: &[u8],
) -> io::Result<bool> {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    extern "C" {
        #[link_name = "openat"]
        fn openat_create(
            dirfd: std::ffi::c_int,
            pathname: *const std::ffi::c_char,
            flags: std::ffi::c_int,
            ...
        ) -> std::ffi::c_int;
        fn renameat(
            olddirfd: std::ffi::c_int,
            oldpath: *const std::ffi::c_char,
            newdirfd: std::ffi::c_int,
            newpath: *const std::ffi::c_char,
        ) -> std::ffi::c_int;
        fn unlinkat(
            dirfd: std::ffi::c_int,
            pathname: *const std::ffi::c_char,
            flags: std::ffi::c_int,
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

    // Opened no-follow, component by component (the round-5 walk): a plain
    // `File::open` follows a parent swapped for a symlink and would pin the
    // temp/rename inside the symlink target instead of the real directory.
    let dir = if parent.is_absolute() {
        open_walk_no_follow(parent)?
    } else {
        // Relative parent: walk component by component from the cwd
        // (openat2-style). One `openat` on the whole relative path with
        // O_NOFOLLOW only refuses a symlinked *final* component — an
        // intermediate symlink swap would still redirect the walk.
        #[cfg(target_os = "macos")]
        const O_DIRECTORY: std::ffi::c_int = 0x0010_0000;
        #[cfg(target_os = "linux")]
        const O_DIRECTORY: std::ffi::c_int = 0x1_0000;
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        const O_DIRECTORY: std::ffi::c_int = 0;
        // SAFETY: plain openat calls on NUL-terminated single components;
        // every fd is wrapped in a File (and closed) as soon as it is superseded.
        unsafe {
            let mut fd: std::ffi::c_int = -100; // AT_FDCWD
            for component in parent.components() {
                let (name_bytes, nofollow): (&[u8], bool) = match component {
                    std::path::Component::Normal(name) => (name.as_bytes(), true),
                    std::path::Component::CurDir => (b".", true),
                    // `..` names the parent directory entry itself, never a
                    // symlink, so it needs no no-follow refusal.
                    std::path::Component::ParentDir => (b"..", false),
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "unsupported relative parent component",
                        ));
                    }
                };
                let name_c = std::ffi::CString::new(name_bytes).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "parent component contains NUL")
                })?;
                let mut flags = O_DIRECTORY | O_CLOEXEC;
                if nofollow {
                    flags |= O_NOFOLLOW;
                }
                let next = openat_create(fd, name_c.as_ptr(), flags);
                if fd >= 0 {
                    drop(std::fs::File::from_raw_fd(fd));
                }
                fd = next;
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if fd < 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "relative parent has no components",
                ));
            }
            std::fs::File::from_raw_fd(fd)
        }
    };
    let dirfd = dir.as_raw_fd();
    let temp_c = std::ffi::CString::new(temp_name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "temp name contains NUL"))?;
    let target_c = std::ffi::CString::new(target_name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "target name contains NUL"))?;
    // SAFETY: plain openat/renameat on NUL-terminated names relative to the
    // parent dir fd; the temp fd is wrapped in a `File` immediately.
    unsafe {
        let fd = openat_create(
            dirfd,
            temp_c.as_ptr(),
            O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
            0o600,
        );
        if fd < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::AlreadyExists {
                Ok(false)
            } else {
                Err(err)
            };
        }
        let mut file = std::fs::File::from_raw_fd(fd);
        let written = file.write_all(contents).and_then(|()| file.sync_all());
        drop(file);
        if let Err(err) = written {
            let _ = unlinkat(dirfd, temp_c.as_ptr(), 0);
            return Err(err);
        }
        if renameat(dirfd, temp_c.as_ptr(), dirfd, target_c.as_ptr()) != 0 {
            let err = io::Error::last_os_error();
            let _ = unlinkat(dirfd, temp_c.as_ptr(), 0);
            return Err(err);
        }
        Ok(true)
    }
}

/// Non-Unix fallback: canonicalize the parent, re-verify it immediately before
/// creating the temp (and again before the rename), and on Windows pin the
/// parent by opened handle (re-verified before create/rename/cleanup), verify
/// the created temp's final path before writing, and clean up only through
/// still-pinned parent paths.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn write_atomic_fallback(
    parent: &Path,
    target: &Path,
    temp_name: &str,
    contents: &[u8],
    expected_parent: Option<&Path>,
) -> io::Result<()> {
    use std::io::Write;
    // The expected parent is the one captured at generation start (Windows:
    // via the opened parent handle's final path): deriving it here, at
    // write time, would bless a parent swapped for a symlink since
    // generation began, so a missing capture is refused outright.
    let Some(expected_parent) = expected_parent.map(Path::to_path_buf) else {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "preview parent was not pinned at generation start",
        ));
    };
    if std::fs::canonicalize(parent)? != expected_parent {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "preview parent changed while writing",
        ));
    }
    // Windows: pin the parent through an opened handle for the whole write.
    // The handle's identity (its final path) is re-verified right before the
    // temp create, the rename, and any by-path cleanup — cleanup only ever
    // removes through paths in the still-pinned parent, never a swapped one.
    #[cfg(windows)]
    let parent_handle = open_windows_no_follow(&expected_parent)?;
    #[cfg(windows)]
    verify_final_path(&parent_handle, &expected_parent)?;
    let remove_if_pinned = |path: &Path| {
        let pinned = std::fs::canonicalize(parent).map_or(false, |c| c == expected_parent);
        #[cfg(windows)]
        let pinned = pinned && verify_final_path(&parent_handle, &expected_parent).is_ok();
        if pinned {
            let _ = std::fs::remove_file(path);
        }
    };
    let temp = expected_parent.join(temp_name);
    // Exclusive create (`CREATE_NEW`): a pre-planted temp path/symlink is
    // refused instead of followed, and the created handle's final path is
    // verified before any bytes are written through it.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    #[cfg(windows)]
    if let Err(err) = verify_final_path(&file, &temp) {
        drop(file);
        remove_if_pinned(&temp);
        return Err(err);
    }
    let result = file
        .write_all(contents)
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            #[cfg(windows)]
            verify_final_path(&file, &temp)?;
            Ok(())
        });
    drop(file);
    if let Err(err) = result {
        remove_if_pinned(&temp);
        return Err(err);
    }
    if std::fs::canonicalize(parent)? != expected_parent {
        remove_if_pinned(&temp);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "preview parent changed while writing",
        ));
    }
    // Re-verify the pinned parent *handle* right before the rename, and
    // refuse to overwrite a destination that is a symlink planted in the
    // window since the last check (a plain by-path rename can neither undo
    // an overwrite nor delete safely through a swapped parent).
    #[cfg(windows)]
    if let Err(err) = verify_final_path(&parent_handle, &expected_parent) {
        remove_if_pinned(&temp);
        return Err(err);
    }
    // Rename onto the pinned parent's child name, not the by-path target: the
    // by-path parent could have been swapped since the check above.
    let dest =
        expected_parent.join(target.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "target has no file name")
        })?);
    if std::fs::symlink_metadata(&dest).is_ok_and(|m| m.file_type().is_symlink()) {
        remove_if_pinned(&temp);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "preview destination is a symlink",
        ));
    }
    if let Err(err) = std::fs::rename(&temp, &dest) {
        remove_if_pinned(&temp);
        return Err(err);
    }
    // Post-rename verify: the placed file's final parent must be the pinned
    // parent. A parent swapped between the check above and the rename
    // redirects the by-path rename; a misplaced file is removed, not kept.
    let placed_parent = std::fs::canonicalize(&dest)
        .ok()
        .and_then(|canon| canon.parent().map(Path::to_path_buf));
    if placed_parent.as_deref() != Some(expected_parent.as_path()) {
        remove_if_pinned(&dest);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "preview landed outside its pinned parent",
        ));
    }
    Ok(())
}

fn save_preview(
    path: &Path,
    bytes: &[u8],
    fingerprint: &str,
    expected_parent: Option<&Path>,
) -> io::Result<()> {
    write_atomic_excl(path, bytes, expected_parent)?;
    // The fingerprint sidecar lands last (with the preview's own hash appended): a
    // crash between the two leaves a preview whose fingerprint/preview-hash pairing
    // does not verify, so it is regenerated instead of trusted.
    let sidecar = fingerprint_path(path);
    write_atomic_excl(
        &sidecar,
        format!("{fingerprint}|{:016x}\n", preview_hash(bytes)).as_bytes(),
        expected_parent,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_temp_name_matches_only_our_atomic_temp_pattern() {
        assert!(is_preview_temp_name("a.preview-v1.jpg.part1234-7"));
        assert!(is_preview_temp_name("a.preview-v1.jpg.fp.part42-0"));
        assert!(!is_preview_temp_name("a.preview-v1.jpg"));
        assert!(!is_preview_temp_name("a.part"));
        assert!(!is_preview_temp_name("a.part-1"));
        assert!(!is_preview_temp_name("a.part12-x"));
        assert!(!is_preview_temp_name("a.part12-3.bak"));
        assert!(!is_preview_temp_name("notes.txt"));
    }

    #[test]
    fn preview_temp_pid_parses_only_our_pattern() {
        assert_eq!(preview_temp_pid("a.preview-v1.jpg.part1234-7"), Some(1234));
        assert_eq!(preview_temp_pid("a.preview-v1.jpg.fp.part42-0"), Some(42));
        assert_eq!(preview_temp_pid("a.part0-0"), Some(0));
        assert_eq!(preview_temp_pid("a.preview-v1.jpg"), None);
        assert_eq!(preview_temp_pid("a.part"), None);
        assert_eq!(preview_temp_pid("a.part-1"), None);
        assert_eq!(preview_temp_pid("a.part12-x"), None);
        assert_eq!(preview_temp_pid("a.part12-3.bak"), None);
        assert_eq!(preview_temp_pid("notes.txt"), None);
        // A pid that overflows u32 is not a plausible temp owner.
        assert_eq!(preview_temp_pid("a.part99999999999999999999-1"), None);
    }

    #[test]
    fn sweepable_temp_pid_excludes_self_and_live_processes() {
        assert!(temp_pid_sweepable(4242, 1000, false));
        assert!(!temp_pid_sweepable(1000, 1000, false));
        assert!(!temp_pid_sweepable(4242, 1000, true));
        assert!(!temp_pid_sweepable(1000, 1000, true));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn current_process_reads_as_alive_for_the_sweep() {
        assert!(preview_temp_pid_alive(std::process::id()));
    }

    #[test]
    fn swept_dir_record_is_bounded_oldest_first() {
        let mut swept = std::collections::VecDeque::new();
        assert!(record_swept_dir(&mut swept, Path::new("/a"), 2));
        assert!(record_swept_dir(&mut swept, Path::new("/b"), 2));
        // A duplicate does not refresh or grow the set.
        assert!(!record_swept_dir(&mut swept, Path::new("/a"), 2));
        assert_eq!(swept.len(), 2);
        // Past the cap the oldest directory is forgotten.
        assert!(record_swept_dir(&mut swept, Path::new("/c"), 2));
        assert_eq!(
            swept.iter().map(|p| p.as_path()).collect::<Vec<_>>(),
            vec![Path::new("/b"), Path::new("/c")]
        );
        // A forgotten directory can be recorded (swept) again.
        assert!(record_swept_dir(&mut swept, Path::new("/a"), 2));
        assert!(swept.contains(&PathBuf::from("/a")));
    }

    #[test]
    fn decode_failure_negative_cache_keys_on_the_stat_fingerprint() {
        let path = PathBuf::from(format!(
            "/nonexistent/photo-preview-negative-cache-test-{}",
            std::process::id()
        ));
        let key = stat_key_from_fingerprint(&path, "12345|6789|0123abcdef")
            .expect("stat fields parse out of the fingerprint");
        assert_eq!(key, (path.clone(), 12345, 6789));
        assert!(!decode_failure_fresh(&key));
        record_decode_failure(key.clone());
        assert!(decode_failure_fresh(&key));
        // A different size or mtime is a different file version and is
        // not refused by this entry.
        assert!(!decode_failure_fresh(&(path.clone(), 999, 6789)));
        assert!(!decode_failure_fresh(&(path.clone(), 12345, 111)));
        clear_decode_failure(&key);
        assert!(!decode_failure_fresh(&key));
        assert!(stat_key_from_fingerprint(&path, "garbage").is_none());
    }
}
