//! Small still previews of library wallpapers, served only to Studio and its tray popover.
//!
//! Workshop previews are often full-size or animated GIFs. Showing them as-is made the Studio
//! web view hold hundreds of megabytes of decoded frames, so tiles get a 512 px JPEG of the
//! first frame instead, cached on disk next to the other app caches.

use crate::db;
use parking_lot::Mutex;
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tauri::http::{header, Method, Request, Response, StatusCode};
use tokio::io::AsyncReadExt;

pub const SCHEME: &str = "wallpaper-preview";
/// Longest edge of a cached preview, in pixels.
const PREVIEW_EDGE: u32 = 512;
/// Larger sources are refused rather than decoded.
const MAX_SOURCE_BYTES: u64 = 64 * 1024 * 1024;
/// Ceiling for one generated preview (a 512 px JPEG at quality 82 is far below this; anything
/// larger is not one of ours or is corrupt, and is regenerated/refused instead of served).
const MAX_PREVIEW_BYTES: u64 = 4 * 1024 * 1024;
/// On-disk cache bounds: oldest previews are evicted past these limits, so the cache folder
/// cannot grow without bound as wallpapers come and go (deleted ids included).
const MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CACHE_FILES: usize = 2048;
static GENERATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Content hashes by canonical path + stat: hashing up to 64 MiB on every request — cache
/// hits and 304 revalidations included — is wasted work while the file is unchanged, so a
/// matching `(size, mtime, ctime, inode)` reuses the hash and only a stat change re-reads
/// the source. (The `photo_preview` pattern; `ctime` is Unix-only, `0` elsewhere.)
static HASH_CACHE: std::sync::LazyLock<Mutex<HashMap<PathBuf, (u64, SystemTime, u64, i128, u64)>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
/// Recent decode failures by cache-file path: a corrupt/undecodable source is retried at
/// most once per TTL instead of re-running the decoder on every tile request.
static DECODE_FAILURES: std::sync::LazyLock<Mutex<HashMap<String, Instant>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
const DECODE_FAILURE_TTL: Duration = Duration::from_secs(30);

fn decode_failure_recent(key: &str) -> bool {
    DECODE_FAILURES
        .lock()
        .get(key)
        .is_some_and(|at| at.elapsed() < DECODE_FAILURE_TTL)
}

fn record_decode_failure(key: &str) {
    let mut failures = DECODE_FAILURES.lock();
    if failures.len() >= 512 {
        failures.clear();
    }
    failures.insert(key.to_string(), Instant::now());
}

fn clear_decode_failure(key: &str) {
    DECODE_FAILURES.lock().remove(key);
}

/// What `serve` needs from the app state.
#[derive(Clone)]
pub struct PreviewContext {
    pub db: Arc<Mutex<Connection>>,
    pub cache_dir: PathBuf,
}

/// The pinned canonical wallpaper-preview cache dir for `app_data_dir`
/// (`<app_data>/cache/wallpaper-previews`), or `None` when it cannot be
/// confined (see [`pinned_preview_cache_dir`]). `lib.rs` constructs the
/// serve context through here so a symlinked cache component never
/// redirects generation/rename/serve/eviction outside the app cache.
pub fn preview_cache_dir(app_data_dir: &Path) -> Option<PathBuf> {
    pinned_preview_cache_dir(&app_data_dir.join("cache").join("wallpaper-previews"))
}

/// The canonical cache root for a lexical `cache_dir`, pinned like
/// `photo_caption`'s photos root: the anchor (the app-data dir for the
/// `cache/wallpaper-previews` layout, else the cache dir's parent) is
/// canonicalized — the trusted creation path — then each remaining
/// component is walked with `symlink_metadata` and *refused* if it is a
/// symlink or not a directory. Missing components are created under the
/// canonical anchor (fixing the not-yet-created layout), never through
/// a symlinked path. A symlinked cache dir therefore refuses (`None`)
/// instead of redirecting writes/renames/eviction into its target.
fn pinned_preview_cache_dir(cache_dir: &Path) -> Option<PathBuf> {
    let Some(file_name) = cache_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return std::fs::canonicalize(cache_dir).ok();
    };
    let parent = cache_dir.parent()?;
    let (anchor, components): (&Path, Vec<String>) = if file_name == "wallpaper-previews"
        && parent.file_name().is_some_and(|name| name == "cache")
    {
        (
            parent.parent()?,
            vec!["cache".to_string(), "wallpaper-previews".to_string()],
        )
    } else {
        (parent, vec![file_name])
    };
    let anchor_for_canon = if anchor.as_os_str().is_empty() {
        Path::new(".")
    } else {
        anchor
    };
    let mut current = std::fs::canonicalize(anchor_for_canon).ok()?;
    for component in &components {
        let next = current.join(component);
        match std::fs::symlink_metadata(&next) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return None;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // Create the missing component under the canonical
                // anchor, then verify it is a real directory (a raced
                // symlink swap fails the create and the re-stat).
                if std::fs::create_dir(&next).is_err() {
                    let meta = std::fs::symlink_metadata(&next).ok()?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return None;
                    }
                } else {
                    let meta = std::fs::symlink_metadata(&next).ok()?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return None;
                    }
                }
            }
            Err(_) => return None,
        }
        current = next;
    }
    Some(current)
}

/// Path equality for confinement checks on case-insensitive filesystems:
/// exact, or ASCII case-insensitive on Windows *and macOS* (APFS is
/// case-insensitive by default, so a canonical parent may respell a
/// `Cache`/`cache` component's case relative to the pinned spelling).
fn paths_equal_fs(a: &Path, b: &Path) -> bool {
    a == b
        || (cfg!(any(windows, target_os = "macos"))
            && a.to_string_lossy()
                .eq_ignore_ascii_case(&b.to_string_lossy()))
}

/// Dirfd-relative syscalls for the pinned-cache write/eviction below,
/// declared directly (the `photo_preview` pattern — `libc` is not a
/// direct dependency of this crate) with per-OS flag constants.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod dirfd_sys {
    use std::ffi::{c_char, c_int};
    extern "C" {
        #[link_name = "open"]
        pub(super) fn open_sys(path: *const c_char, flags: c_int, ...) -> c_int;
        #[link_name = "openat"]
        pub(super) fn openat_sys(dirfd: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
        pub(super) fn renameat(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
        ) -> c_int;
        pub(super) fn unlinkat(dirfd: c_int, path: *const c_char, flags: c_int) -> c_int;
    }
    pub(super) const O_RDONLY: c_int = 0;
    pub(super) const O_WRONLY: c_int = 1;
    #[cfg(target_os = "macos")]
    pub(super) const O_CREAT: c_int = 0x0200;
    #[cfg(target_os = "macos")]
    pub(super) const O_EXCL: c_int = 0x0800;
    #[cfg(target_os = "macos")]
    pub(super) const O_DIRECTORY: c_int = 0x0010_0000;
    #[cfg(target_os = "macos")]
    pub(super) const O_NOFOLLOW: c_int = 0x0100;
    #[cfg(target_os = "macos")]
    pub(super) const O_CLOEXEC: c_int = 0x0100_0000;
    #[cfg(target_os = "linux")]
    pub(super) const O_CREAT: c_int = 0x40;
    #[cfg(target_os = "linux")]
    pub(super) const O_EXCL: c_int = 0x80;
    #[cfg(target_os = "linux")]
    pub(super) const O_DIRECTORY: c_int = 0x1_0000;
    #[cfg(target_os = "linux")]
    pub(super) const O_NOFOLLOW: c_int = 0x2_0000;
    #[cfg(target_os = "linux")]
    pub(super) const O_CLOEXEC: c_int = 0x8_0000;
}

/// Opens the pinned cache directory itself as a directory fd, walking
/// component-by-component with `openat(O_DIRECTORY|O_NOFOLLOW)` from the
/// root: a symlinked component (final or intermediate, whenever swapped
/// in) refuses instead of being followed, and the returned handle pins
/// the directory *inode* — later dirfd-relative creates/renames/unlinks
/// through it cannot be redirected by any subsequent path swap.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn open_pinned_cache_dir(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::FromRawFd as _;
    if !dir.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "pinned cache dir is not absolute",
        ));
    }
    let root_c = std::ffi::CString::new("/").expect("static root path");
    // SAFETY: plain open/openat calls on NUL-terminated single components;
    // every fd is wrapped in a `File` (and closed) as soon as it is
    // superseded.
    unsafe {
        let mut fd = dirfd_sys::open_sys(
            root_c.as_ptr(),
            dirfd_sys::O_RDONLY | dirfd_sys::O_DIRECTORY | dirfd_sys::O_CLOEXEC,
        );
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        for component in dir.components() {
            let name = match component {
                std::path::Component::RootDir | std::path::Component::CurDir => continue,
                std::path::Component::Normal(name) => name,
                _ => {
                    drop(std::fs::File::from_raw_fd(fd));
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "pinned cache dir has a non-normal component",
                    ));
                }
            };
            let name_c = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "cache dir component contains NUL",
                )
            })?;
            let next = dirfd_sys::openat_sys(
                fd,
                name_c.as_ptr(),
                dirfd_sys::O_RDONLY
                    | dirfd_sys::O_DIRECTORY
                    | dirfd_sys::O_NOFOLLOW
                    | dirfd_sys::O_CLOEXEC,
            );
            drop(std::fs::File::from_raw_fd(fd));
            if next < 0 {
                return Err(std::io::Error::last_os_error());
            }
            fd = next;
        }
        let file = std::fs::File::from_raw_fd(fd);
        // The handle's own metadata must be a directory (the open flags
        // already require it; this keeps the invariant on the fd).
        if !file.metadata()?.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "pinned cache handle is not a directory",
            ));
        }
        Ok(file)
    }
}

/// One cache-file name as a NUL-terminated single component for the
/// dirfd-relative calls (no separators ever reach the kernel).
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn cache_component_c(name: &std::ffi::OsStr) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt as _;
    if name.as_bytes().iter().any(|&b| b == 0 || b == b'/') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cache file name is not a single component",
        ));
    }
    std::ffi::CString::new(name.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cache file name contains NUL",
        )
    })
}

/// Writes `bytes` to `temp_name` in the pinned cache dir and renames it
/// to `target_name`, both *relative to the opened dir fd*
/// (`openat(O_CREAT|O_EXCL|O_NOFOLLOW)` + `renameat`): no path string is
/// ever resolved after the pin, so a symlink swap anywhere in the path
/// during decode cannot redirect the create or the rename. A stale
/// `.part` from a crashed generation (generation lock held by the
/// caller, so no live writer owns it) is unlinked relative to the same
/// fd and the exclusive create retried once.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn write_cache_file_via_dir(
    dir: &std::fs::File,
    temp_name: &std::ffi::OsStr,
    target_name: &std::ffi::OsStr,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
    let temp_c = cache_component_c(temp_name)?;
    let target_c = cache_component_c(target_name)?;
    let dirfd = dir.as_raw_fd();
    // SAFETY: plain openat/renameat/unlinkat calls on NUL-terminated
    // single components relative to the pinned dir fd; the temp fd is
    // wrapped in a `File` immediately.
    let attempt = || -> std::io::Result<()> {
        unsafe {
            let fd = dirfd_sys::openat_sys(
                dirfd,
                temp_c.as_ptr(),
                dirfd_sys::O_WRONLY
                    | dirfd_sys::O_CREAT
                    | dirfd_sys::O_EXCL
                    | dirfd_sys::O_NOFOLLOW
                    | dirfd_sys::O_CLOEXEC,
                0o600,
            );
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut file = std::fs::File::from_raw_fd(fd);
            let written = file.write_all(bytes).and_then(|()| file.sync_all());
            drop(file);
            if let Err(err) = written {
                let _ = dirfd_sys::unlinkat(dirfd, temp_c.as_ptr(), 0);
                return Err(err);
            }
            if dirfd_sys::renameat(dirfd, temp_c.as_ptr(), dirfd, target_c.as_ptr()) != 0 {
                let err = std::io::Error::last_os_error();
                let _ = dirfd_sys::unlinkat(dirfd, temp_c.as_ptr(), 0);
                return Err(err);
            }
            Ok(())
        }
    };
    match attempt() {
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            // SAFETY: as above, relative to the pinned dir fd.
            unsafe {
                let _ = dirfd_sys::unlinkat(dirfd, temp_c.as_ptr(), 0);
            }
            attempt()
        }
        other => other,
    }
}

/// Unlinks one cache-file name relative to the pinned dir fd (eviction
/// deletions on Unix): the name inside the pinned directory inode is
/// removed whatever any path spelling now resolves to.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn unlink_via_dir(dir: &std::fs::File, name: &std::ffi::OsStr) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd as _;
    let name_c = cache_component_c(name)?;
    // SAFETY: plain unlinkat on a NUL-terminated single component
    // relative to the pinned dir fd.
    unsafe {
        if dirfd_sys::unlinkat(dir.as_raw_fd(), name_c.as_ptr(), 0) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

pub async fn serve(ctx: Option<PreviewContext>, request: Request<Vec<u8>>) -> Response<Vec<u8>> {
    let Some(ctx) = ctx else {
        return empty(StatusCode::FORBIDDEN);
    };
    let raw = request.uri().path().trim_start_matches('/');
    let Ok(id) = percent_decode(raw) else {
        return empty(StatusCode::BAD_REQUEST);
    };
    if request.method() != Method::GET || id.is_empty() || id.len() > 200 {
        return empty(StatusCode::BAD_REQUEST);
    }
    let row = db::get_wallpaper(&ctx.db.lock(), &id).ok().flatten();
    let Some((install_dir, preview)) =
        row.and_then(|r| Some((PathBuf::from(r.install_dir), PathBuf::from(r.preview_path?))))
    else {
        return empty(StatusCode::NOT_FOUND);
    };
    match load(&ctx.cache_dir, &id, &install_dir, &preview).await {
        Ok(loaded) => {
            // `no-cache` + ETag: the fingerprint changes with the source, so after a
            // wallpaper update the client revalidates (a cheap 304 when nothing changed)
            // instead of showing a stale tile from `max-age` until it expires.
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
            tracing::debug!("wallpaper preview unavailable for {id}: {error}");
            empty(StatusCode::NOT_FOUND)
        }
    }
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

fn empty(status: StatusCode) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .body(Vec::new())
        .expect("valid status")
}

fn percent_decode(raw: &str) -> Result<String, ()> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = raw.get(i + 1..i + 3).ok_or(())?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| ())?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

fn fnv1a(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Stable cache file name for a key (FNV-1a, so ids and paths never reach the file system).
fn cache_file(cache_dir: &Path, key: &str) -> PathBuf {
    cache_dir.join(format!("{:016x}.jpg", fnv1a(key)))
}

/// What identifies one version of a wallpaper's preview source: its canonical path, size,
/// modification time and a hash of its (bounded) contents. A replaced, resized, relocated
/// or same-size/same-mtime preview yields a different fingerprint — and therefore a
/// different cache file and ETag.
fn preview_fingerprint(source: &Path, len: u64, modified: SystemTime, content_hash: u64) -> String {
    let nanos = modified
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}|{len}|{nanos}|{content_hash:016x}", source.display())
}

fn fnv1a_bytes(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// FNV-1a over the contents of an already-open source file, read in bounded chunks
/// (never more than [`MAX_SOURCE_BYTES`] + 1): two sources with the same path, size and
/// mtime but different bytes must not share a fingerprint. Reuses the stat-keyed cache
/// ([`HASH_CACHE`]) so an unchanged source is not re-read on every request.
/// Change-time (Unix `ctime`) in nanoseconds, `0` where unavailable.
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

async fn content_hash(
    source: &Path,
    len: u64,
    modified: SystemTime,
    file: &mut tokio::fs::File,
) -> anyhow::Result<u64> {
    // Keyed by stat *and inode/ctime* (from this fd): a same-size/same-mtime
    // replacement file must not inherit the previous file's hash. The cache
    // is only trusted with a ctime (Unix); elsewhere rehash (the
    // `photo_preview` discipline).
    let pre = file.metadata().await.ok();
    let inode = pre
        .as_ref()
        .map_or(0, |m| crate::photo_preview::file_inode(m));
    let ctime = pre.as_ref().map_or(0, file_ctime_nanos);
    if ctime != 0 {
        if let Some(&(_, _, _, _, hash)) = HASH_CACHE.lock().get(source).filter(
            |&&(cached_len, cached_modified, cached_inode, cached_ctime, _)| {
                cached_len == len
                    && cached_modified == modified
                    && cached_inode == inode
                    && cached_ctime == ctime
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
        anyhow::ensure!(total <= MAX_SOURCE_BYTES, "preview file is too large");
        hash = fnv1a_bytes(hash, &buf[..n]);
    }
    anyhow::ensure!(
        total == len,
        "preview source changed while it was being hashed"
    );
    // Post-read revalidation (like `photo_preview`): a replacement landing
    // during the read (same size, new mtime/ctime/inode) must not be cached
    // under the pre-read stat.
    let post = file.metadata().await?;
    anyhow::ensure!(
        post.is_file()
            && post.len() == len
            && post.modified().map_or(SystemTime::UNIX_EPOCH, |t| t) == modified
            && file_ctime_nanos(&post) == ctime
            && crate::photo_preview::file_inode(&post) == inode,
        "preview source changed while it was being hashed"
    );
    let mut cache = HASH_CACHE.lock();
    if cache.len() >= 1024 {
        cache.clear();
    }
    cache.insert(source.to_path_buf(), (len, modified, inode, ctime, hash));
    Ok(hash)
}

/// Strong ETag for a fingerprint.
fn etag_for(fingerprint: &str) -> String {
    format!("\"{:016x}\"", fnv1a(fingerprint))
}

struct LoadedPreview {
    bytes: Vec<u8>,
    etag: String,
}

async fn load(
    cache_dir: &Path,
    id: &str,
    install_dir: &Path,
    preview: &Path,
) -> anyhow::Result<LoadedPreview> {
    // Pin the cache root before any serve/generate/rename/evict use: a
    // symlinked cache component refuses here instead of redirecting
    // cache reads, writes and eviction deletions into its target.
    let pinned_cache_dir = pinned_preview_cache_dir(cache_dir).ok_or_else(|| {
        anyhow::anyhow!("wallpaper preview cache directory is not confined to the app cache")
    })?;
    let cache_dir: &Path = &pinned_cache_dir;
    let root = tokio::fs::canonicalize(install_dir).await?;
    let source = tokio::fs::canonicalize(preview).await?;
    anyhow::ensure!(
        source.starts_with(&root),
        "preview is outside its wallpaper folder"
    );
    // Only regular files: the decoder opens this path under the generation lock, and a
    // FIFO/device there would wedge every later preview behind it forever. The path check
    // refuses non-regular files before any open; metadata + hash then come from the one
    // opened fd (fstat on the fd, hashed from the same file) so they cannot describe
    // different files the way separate metadata/hash opens could.
    let path_meta = tokio::fs::metadata(&source).await?;
    anyhow::ensure!(path_meta.is_file(), "preview is not a regular file");
    let path_inode = crate::photo_preview::file_inode(&path_meta);
    // Open through the no-follow walk (canonicalized path, each component
    // opened relative to the previous dir fd): a symlink swapped in after
    // canonicalization is refused instead of followed out of the folder,
    // and the post-open inode compare pins the fd to the checked path.
    let mut source_file =
        tokio::fs::File::from_std(crate::photo_preview::open_no_follow_sync(&source)?);
    let meta = source_file.metadata().await?;
    anyhow::ensure!(meta.is_file(), "preview is not a regular file");
    anyhow::ensure!(
        crate::photo_preview::file_inode(&meta) == path_inode,
        "preview changed after its path check"
    );
    // Multi-link refusal on the opened fd: a hard link planted inside the
    // wallpaper folder passes the canonical `starts_with` confinement while
    // naming a file outside it, so a source with more than one link is
    // refused (Unix `nlink` from the fd's own metadata; on Windows the
    // handle link count, failing closed when unavailable).
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(meta.nlink() <= 1, "preview source has multiple hard links");
    }
    #[cfg(windows)]
    anyhow::ensure!(
        crate::photo_preview::tokio_windows_link_count(&source_file)
            .is_some_and(|links| links <= 1),
        "preview source has multiple hard links or link count unavailable"
    );
    anyhow::ensure!(meta.len() <= MAX_SOURCE_BYTES, "preview file is too large");
    let modified = meta.modified()?;
    let hash = content_hash(&source, meta.len(), modified, &mut source_file).await?;
    let fingerprint = preview_fingerprint(&source, meta.len(), modified, hash);
    let etag = etag_for(&fingerprint);
    // Keyed by id + fingerprint: an updated source misses this file and regenerates. The
    // fingerprint (path + size + mtime + content hash) is the freshness test itself, so a
    // future-dated source hits its cache file like any other.
    let cached = cache_file(cache_dir, &format!("{id}\0{fingerprint}"));
    if let Some(bytes) = fresh(&cached, cache_dir).await {
        return Ok(LoadedPreview { bytes, etag });
    }
    // One decode at a time keeps a burst of new tiles from spiking memory.
    let _one = GENERATE.lock().await;
    if let Some(bytes) = fresh(&cached, cache_dir).await {
        return Ok(LoadedPreview { bytes, etag });
    }
    // A source that just failed to decode (corrupt/undecodable) is not re-decoded on
    // every tile request: briefly refuse from the negative cache instead.
    let failure_key = cached.to_string_lossy().into_owned();
    anyhow::ensure!(
        !decode_failure_recent(&failure_key),
        "preview recently failed to decode"
    );
    let expected_len = meta.len();
    let expected_inode = crate::photo_preview::file_inode(&meta);
    let expected_ctime = file_ctime_nanos(&meta);
    let cache_dir = cache_dir.to_path_buf();
    let written = cached.clone();
    // Single-fd flow (like `photo_preview`): the decoder reads from the very file the
    // fingerprint was hashed from — moved onto the blocking thread — never a reopened
    // path a swap could redirect between fingerprint and decode. The size/mtime checks
    // below re-validate that fd before decoding.
    let std_file = source_file
        .try_into_std()
        .map_err(|_| anyhow::anyhow!("preview source file is busy"))?;
    let generated = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<u8>> {
        // Re-pin inside the writer: a cache component swapped for a
        // symlink between the load-start pin and this write (decode /
        // lock wait) must refuse here, not redirect the create/rename/
        // evict below into the symlink target.
        let pinned_cache = pinned_preview_cache_dir(&cache_dir).ok_or_else(|| {
            anyhow::anyhow!("wallpaper preview cache directory is not confined to the app cache")
        })?;
        anyhow::ensure!(
            pinned_cache == cache_dir,
            "wallpaper preview cache directory changed while generating"
        );
        // Unix: pin the cache dir by an opened dir fd *before* the
        // (slow) decode, and hold it across it — the create/rename
        // below are dirfd-relative (`openat`/`renameat`), so a symlink
        // swap during decode cannot redirect the write. (The earlier
        // re-pin alone could not: it resolved a path string that a
        // later swap could re-point before the create/rename.)
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let pinned_dir = open_pinned_cache_dir(&pinned_cache).map_err(|err| {
            anyhow::anyhow!("could not open pinned wallpaper preview cache directory: {err}")
        })?;
        let bytes = encode_from_open_file(
            std_file,
            &source,
            expected_len,
            modified,
            expected_inode,
            expected_ctime,
        )?;
        // Exclusive create (`create_new` = O_EXCL/CREATE_NEW, or
        // `openat(O_EXCL|O_NOFOLLOW)` via the pinned dir fd on Unix): a
        // pre-planted symlink at the predictable `.part` path is refused
        // instead of followed into its target. A stale `.part` from a
        // crashed generation (generation lock held here, so no live
        // writer owns it) is removed and the exclusive create retried
        // once. A cache-write failure surfaces as a generation failure
        // (the caller negative-caches it like a decode failure):
        // returning the bytes as a silent success would re-encode on
        // every request against a permanently unwritable cache dir.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let target_name = written
                .file_name()
                .ok_or_else(|| anyhow::anyhow!("wallpaper preview cache file has no file name"))?;
            let temp_name_path = Path::new(target_name).with_extension("part");
            let temp_name = temp_name_path
                .file_name()
                .ok_or_else(|| anyhow::anyhow!("wallpaper preview temp file has no file name"))?;
            write_cache_file_via_dir(&pinned_dir, temp_name, target_name, &bytes)
                .map_err(|err| anyhow::anyhow!("could not cache wallpaper preview: {err}"))?;
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let temp = written.with_extension("part");
            // Windows (no dirfd ops): re-pin and re-verify the parent
            // canonical equality immediately before the create *and*
            // immediately before the rename — a swap during decode must
            // refuse here rather than redirect either path operation —
            // and check the temp's final component before renaming.
            // Cleanup removals go through the same re-pin: a temp under
            // a swapped parent is left for eviction, never removed by
            // a redirected path.
            let repin = || -> std::io::Result<()> {
                let denied = |msg: &'static str| {
                    std::io::Error::new(std::io::ErrorKind::PermissionDenied, msg)
                };
                let repinned = pinned_preview_cache_dir(&cache_dir)
                    .ok_or_else(|| denied("wallpaper preview cache directory is not confined"))?;
                if !paths_equal_fs(&repinned, &pinned_cache) {
                    return Err(denied("wallpaper preview cache directory changed"));
                }
                let parent_canon = std::fs::canonicalize(&pinned_cache)?;
                if !paths_equal_fs(&parent_canon, &pinned_cache) {
                    return Err(denied("wallpaper preview cache parent changed"));
                }
                Ok(())
            };
            // Re-pin BEFORE `create_dir_all` too: creating under a
            // swapped component would otherwise mutate the symlink
            // target's tree before the first repin gets to refuse.
            repin()?;
            std::fs::create_dir_all(&pinned_cache)?;
            use std::io::Write;
            let write_part = |temp: &Path| -> std::io::Result<()> {
                repin()?;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(temp)?;
                file.write_all(&bytes).and_then(|()| file.sync_all())
            };
            let rename_in = |temp: &Path| -> std::io::Result<()> {
                write_part(temp)?;
                repin()?;
                let meta = std::fs::symlink_metadata(temp)?;
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "wallpaper preview temp file is not a regular file",
                    ));
                }
                std::fs::rename(temp, &written)
            };
            let mut rename_result = rename_in(&temp);
            if let Err(err) = &rename_result {
                if err.kind() == std::io::ErrorKind::AlreadyExists {
                    // `create_new` refused (stale temp or planted entry):
                    // drop a stale `.part` *only through the still-pinned
                    // parent* (removing a symlink removes the link, never
                    // its target) and retry the exclusive create once.
                    if repin().is_ok() {
                        let _ = std::fs::remove_file(&temp);
                    }
                    rename_result = rename_in(&temp);
                }
            }
            if let Err(err) = rename_result {
                if repin().is_ok() {
                    let _ = std::fs::remove_file(&temp);
                }
                return Err(anyhow::anyhow!("could not cache wallpaper preview: {err}"));
            }
        }
        evict_cache_dir(&pinned_cache, &written);
        Ok(bytes)
    })
    .await;
    let bytes = match generated {
        Ok(Ok(bytes)) => {
            clear_decode_failure(&failure_key);
            bytes
        }
        Ok(Err(err)) => {
            record_decode_failure(&failure_key);
            return Err(err);
        }
        Err(err) => {
            // A panicked decode is a decode failure too: negative-cache it like an
            // ordinary error so every tile request does not re-run the panicking decode.
            record_decode_failure(&failure_key);
            return Err(err.into());
        }
    };
    Ok(LoadedPreview { bytes, etag })
}

/// The cached preview for one exact fingerprint: it exists only under that fingerprint's
/// file name, so presence (within the size bound) is the hit test. The file
/// is opened first and stat'ed *on the opened fd* (no stat-then-path-open
/// pair a swap could split), reads are capped at bound + 1 so a file that
/// grows after the check is refused, not read whole, and multi-link cache
/// files (a planted hard link naming an outside file) miss.
async fn fresh(path: &Path, cache_dir: &Path) -> Option<Vec<u8>> {
    // The pinned cache root must still pin to itself: a cache component
    // swapped for a symlink after the load-start pin resolves the
    // canonical parent below into the target (which a parent-only
    // confinement would happily serve from), so re-pin and miss.
    if !pinned_preview_cache_dir(cache_dir).is_some_and(|pinned| paths_equal_fs(&pinned, cache_dir))
    {
        return None;
    }
    // Open no-follow on the canonical path, confined to its canonical
    // parent: a planted symlink at the cache name resolves outside the
    // cache dir and misses instead of being followed and served.
    let canon = tokio::fs::canonicalize(path).await.ok()?;
    let parent_canon = tokio::fs::canonicalize(path.parent()?).await.ok()?;
    // The canonical path must be the expected cache file *itself*
    // (canonical parent + this file name), not merely some other file in
    // the same directory: a symlink planted at the cache name pointing at
    // a sibling file would otherwise pass a parent-only check and serve
    // the sibling's bytes as this fingerprint's preview.
    if canon != parent_canon.join(path.file_name()?) {
        return None;
    }
    // The canonical parent must be the pinned cache dir itself (exact,
    // or case-insensitively on Windows and macOS — APFS is
    // case-insensitive by default, so canonicalization may respell a
    // `Cache` component's case relative to the pinned spelling, and an
    // exact compare missed every hit there): serving from any other
    // resolved parent (a swapped-in symlink component's target) misses.
    let parent_is_pinned = paths_equal_fs(&parent_canon, cache_dir);
    if !parent_is_pinned {
        return None;
    }
    let file = tokio::fs::File::from_std(crate::photo_preview::open_no_follow_sync(&canon).ok()?);
    let meta = file.metadata().await.ok()?;
    if !meta.is_file() || meta.len() > MAX_PREVIEW_BYTES {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return None;
        }
    }
    #[cfg(windows)]
    if !crate::photo_preview::tokio_windows_link_count(&file).is_some_and(|links| links <= 1) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_PREVIEW_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    // Size alone is not a hit test: a ≤ bound file that is not a
    // structurally valid JPEG (corrupt, or a stray file under our cache
    // name) must miss and be regenerated, not served as one.
    (bytes.len() as u64 <= MAX_PREVIEW_BYTES && is_jpeg(&bytes)).then_some(bytes)
}

fn is_jpeg(bytes: &[u8]) -> bool {
    // Structural scan beyond SOI/EOI: walk marker segments (each length
    // checked against the buffer), requiring an SOF0/SOF2 frame header
    // before the SOS segment, then require the entropy data to terminate
    // in EOI exactly at the end. Our encoder
    // always emits well-formed segment structure terminated by EOI, so a
    // truncated write or stray file carrying only the SOI/EOI bookends
    // (with garbage between them) misses and regenerates instead of being
    // served as a decodable preview.
    if bytes.len() < 4 || !bytes.starts_with(b"\xFF\xD8\xFF") || !bytes.ends_with(b"\xFF\xD9") {
        return false;
    }
    let mut pos = 2usize; // past SOI
    let mut saw_sos = false;
    let mut saw_sof = false;
    // SOF2 (progressive) vs SOF0 (baseline) for the SOS Ss/Se/AhAl
    // validation: sequential scans must carry the defaults, progressive
    // scans carry spectral-selection/successive-approximation ranges.
    let mut sof_progressive = false;
    // Restart interval from the latest DRI segment before SOS (0 = none
    // defined): RSTn markers in the entropy stream are only legal when
    // a restart interval > 0 was defined.
    let mut restart_interval: u32 = 0;
    // Our encoder always emits quantization (DQT) and Huffman (DHT)
    // tables before the scan: entropy data without either table is
    // not a preview we wrote (see the SOS gate below).
    let mut saw_dqt = false;
    let mut saw_dht = false;
    // DHT tables actually defined (DC/AC by table id 0..=3), for the
    // SOS Td/Ta selector check below.
    let mut dht_dc_defined = [false; 4];
    let mut dht_ac_defined = [false; 4];
    // Quantization tables actually defined by a DQT segment (by table
    // id 0..=3), for the SOS-gate check against the SOF's per-component
    // quant ids below. The check sits at SOS, not at SOF: encoders may
    // emit DQT after SOF (the `image` crate does), and a quant table
    // only has to be defined before the scan that uses it — a frame
    // naming a quant table no DQT ever defined is not decodable
    // (mirrors the DHT selector gate).
    let mut dqt_defined = [false; 4];
    // SOF component ids/count, for the SOS component-relation checks.
    let mut sof_components: Vec<u8> = Vec::new();
    // SOF per-component quantization table ids, checked at the SOS gate.
    let mut sof_quant_ids: Vec<u8> = Vec::new();
    while pos + 1 < bytes.len() {
        if bytes[pos] != 0xFF {
            return false;
        }
        // Skip padding FF bytes before the marker code.
        let mut marker_at = pos + 1;
        while marker_at < bytes.len() && bytes[marker_at] == 0xFF {
            marker_at += 1;
        }
        if marker_at >= bytes.len() {
            return false;
        }
        let marker = bytes[marker_at];
        let at = marker_at + 1; // first byte after the marker code
        match marker {
            0xD9 => return saw_sos && at == bytes.len(), // EOI
            // Rejected segment markers: `0x00` is the stuffed-byte
            // escape (entropy data only, never a header marker), and
            // a second SOI (`0xD8`) mid-stream is a concatenated-file
            // splice, not an encoder segment. Neither may be walked
            // as a length-prefixed segment.
            0x00 | 0xD8 => return false,
            // Standalone RSTn/TEM markers are entropy-data-only: the
            // outer walk runs strictly before SOS (the SOS arm scans
            // the entropy stream itself, restarts included), so any
            // standalone marker seen here is before the scan and not
            // a shape our encoder emits.
            0x01 | 0xD0..=0xD7 => return false,
            0xDA => {
                // SOS: a length-prefixed header, then entropy-coded data
                // running to the final EOI (already checked above). A
                // frame header (SOF0/SOF2) must have preceded it — entropy
                // data with no frame is not a decodable JPEG — and so
                // must both tables our encoder emits before the scan
                // (DQT + DHT).
                if !saw_sof || !saw_dqt || !saw_dht || at + 1 >= bytes.len() {
                    return false;
                }
                // Every SOF component's quantization table must have
                // been defined by a DQT segment before this scan (the
                // check lives here, not at SOF, because encoders may
                // emit DQT after SOF — definedness by scan time is
                // what decodability needs).
                if sof_quant_ids
                    .iter()
                    .any(|&quant| !dqt_defined[quant as usize])
                {
                    return false;
                }
                let len = u16::from_be_bytes([bytes[at], bytes[at + 1]]) as usize;
                if len < 2 || at + len > bytes.len() {
                    return false;
                }
                // SOS header relations to the SOF: Ns (component count,
                // the byte after the length) is 1..=Nf, the header length
                // is exactly 6 + 2*Ns (length field + Ns + 2 bytes per
                // component + Ss/Se/AhAl), and every scanned component id
                // is an SOF component, listed once.
                if len < 6 || at + 2 >= at + len {
                    return false;
                }
                let ns = bytes[at + 2] as usize;
                if ns == 0 || ns > sof_components.len() || len != 6 + 2 * ns {
                    return false;
                }
                for i in 0..ns {
                    let cs = bytes[at + 3 + 2 * i];
                    if !sof_components.contains(&cs) || (0..i).any(|j| bytes[at + 3 + 2 * j] == cs)
                    {
                        return false;
                    }
                    // Td/Ta selectors (high/low nibbles of the byte
                    // after Cs): JPEG defines only table ids 0..=3, and
                    // the selected DC/AC Huffman tables must actually
                    // have been defined by a DHT segment before this
                    // SOS — a selector naming an undefined table is not
                    // a decodable scan.
                    let selector = bytes[at + 3 + 2 * i + 1];
                    let (td, ta) = (selector >> 4, selector & 0x0F);
                    if td > 3
                        || ta > 3
                        || !dht_dc_defined[td as usize]
                        || !dht_ac_defined[ta as usize]
                    {
                        return false;
                    }
                }
                // Ss/Se/AhAl (the final three header bytes): spectral
                // selection bounds 0..=63 in order, successive-
                // approximation nibbles 0..=13, a DC scan (Ss = 0)
                // covers only the DC coefficient (Se = 0), and a
                // sequential (baseline) scan carries exactly the
                // defaults Ss=0, Se=63, Ah=Al=0.
                let ss_at = at + 3 + 2 * ns;
                let (ss, se, ah_al) = (bytes[ss_at], bytes[ss_at + 1], bytes[ss_at + 2]);
                let (ah, al) = (ah_al >> 4, ah_al & 0x0F);
                if ss > 63 || se > 63 || ss > se || ah > 13 || al > 13 {
                    return false;
                }
                if sof_progressive {
                    if ss == 0 && se != 0 {
                        return false;
                    }
                } else if ss != 0 || se != 63 || ah != 0 || al != 0 {
                    return false;
                }
                saw_sos = true;
                // Entropy scan: FF00 is a stuffed FF, FFDn are restarts,
                // FFD9 must be the closing EOI at the very end.
                let mut i = at + len;
                while i + 1 < bytes.len() {
                    if bytes[i] == 0xFF {
                        match bytes[i + 1] {
                            0x00 => i += 2,
                            // Restart markers occur only between restart
                            // units of a defined restart interval: with no
                            // DRI (or Ri = 0) seen before this SOS, an
                            // RSTn in the entropy data is not decodable.
                            0xD0..=0xD7 => {
                                if restart_interval == 0 {
                                    return false;
                                }
                                i += 2
                            }
                            0xFF => i += 1, // padding
                            0xD9 => return i + 2 == bytes.len(),
                            _ => return false,
                        }
                    } else {
                        i += 1;
                    }
                }
                return false;
            }
            _ => {
                if at + 1 >= bytes.len() {
                    return false;
                }
                let len = u16::from_be_bytes([bytes[at], bytes[at + 1]]) as usize;
                if len < 2 || at + len > bytes.len() {
                    return false;
                }
                // Frame-header markers other than the SOF0/SOF2 our
                // encoder emits (extended/differential/lossless/
                // arithmetic sequential+progressive frames) are not a
                // preview we wrote: a spliced `FFC1` beside a real frame
                // must reject, not walk as an opaque segment.
                if matches!(
                    marker,
                    0xC1 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
                ) {
                    return false;
                }
                // Table segments must actually describe tables (an empty
                // `len == 2` segment, or a truncated/over-declared one,
                // describes none): every DQT/DHT table in the segment
                // is walked and range-checked, and only a fully valid
                // segment counts toward the SOS gate's saw-flags.
                if marker == 0xDB {
                    // DQT: per table, 1 id byte (Pq<<4|Tq, Pq 0/1,
                    // Tq 0..=3) + 64 (8-bit) or 128 (16-bit) values.
                    let end = at + len;
                    let mut off = at + 2;
                    let mut tables = 0usize;
                    while off < end {
                        let pq_tq = bytes[off];
                        let (pq, tq) = (pq_tq >> 4, pq_tq & 0x0F);
                        if pq > 1 || tq > 3 {
                            return false;
                        }
                        let values = if pq == 1 { 128 } else { 64 };
                        if off + 1 + values > end {
                            return false;
                        }
                        // An all-zero quantization table divides by zero
                        // in any decoder: it defines no usable table, so
                        // (like an empty/truncated segment) it must not
                        // satisfy the SOS gate's saw-DQT flag.
                        if bytes[off + 1..off + 1 + values]
                            .iter()
                            .all(|&value| value == 0)
                        {
                            return false;
                        }
                        dqt_defined[tq as usize] = true;
                        off += 1 + values;
                        tables += 1;
                    }
                    if tables == 0 {
                        return false;
                    }
                    saw_dqt = true;
                } else if marker == 0xC4 {
                    // DHT: per table, 1 class/id byte (Tc<<4|Th,
                    // Tc 0/1, Th 0..=3) + 16 code-length counts + the
                    // symbols they declare (at least one).
                    let end = at + len;
                    let mut off = at + 2;
                    let mut tables = 0usize;
                    while off < end {
                        if off + 17 > end {
                            return false;
                        }
                        let (class, id) = (bytes[off] >> 4, (bytes[off] & 0x0F) as usize);
                        if class > 1 || id > 3 {
                            return false;
                        }
                        let symbols: usize =
                            bytes[off + 1..off + 17].iter().map(|&c| c as usize).sum();
                        // A Huffman table defines at most 256 symbols
                        // (one per byte value): a count sum above that
                        // is not a table any encoder wrote, however
                        // well the segment bounds fit it. A DC-class
                        // table defines only the difference-category
                        // symbols (at most 15), never a full byte alphabet.
                        if symbols == 0
                            || symbols > 256
                            || (class == 0 && symbols > 15)
                            || off + 17 + symbols > end
                        {
                            return false;
                        }
                        // Kraft oversubscription: a prefix code's code
                        // lengths must satisfy sum(2^-len) <= 1 (scaled
                        // by 2^16: sum(count[len] << (16 - len)) <= 2^16).
                        // Three length-1 codes (sum 3/2) fit the symbol
                        // count bound above yet no prefix code realizes
                        // them — the table is not one an encoder wrote.
                        let kraft_scaled: u32 = bytes[off + 1..off + 17]
                            .iter()
                            .enumerate()
                            .map(|(idx, &count)| (count as u32) << (15 - idx))
                            .sum();
                        if kraft_scaled > (1 << 16) {
                            return false;
                        }
                        if class == 0 {
                            dht_dc_defined[id] = true;
                        } else {
                            dht_ac_defined[id] = true;
                        }
                        off += 17 + symbols;
                        tables += 1;
                    }
                    if tables == 0 {
                        return false;
                    }
                    saw_dht = true;
                }
                if marker == 0xDD {
                    // DRI: exactly the 2-byte restart interval. Recorded
                    // for the SOS entropy scan's RSTn gate below (a later
                    // DRI before SOS overrides an earlier one).
                    if len != 4 {
                        return false;
                    }
                    restart_interval =
                        u32::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
                }
                if matches!(marker, 0xC0 | 0xC2) {
                    // Exactly one frame header: a second SOF is a
                    // spliced/concatenated stream, not our encode.
                    if saw_sof {
                        return false;
                    }
                    // SOF fields must actually be present: the segment
                    // length covers the 2 length bytes plus precision (1)
                    // + height (2) + width (2) + component count (1), and
                    // both dimensions are non-zero. A bare `FFC0 0002`
                    // bookend segment claimed a frame it never described.
                    if len < 8 {
                        return false;
                    }
                    // Our encoder writes 8-bit samples only.
                    if bytes[at + 2] != 8 {
                        return false;
                    }
                    let height = u16::from_be_bytes([bytes[at + 3], bytes[at + 4]]);
                    let width = u16::from_be_bytes([bytes[at + 5], bytes[at + 6]]);
                    if width == 0 || height == 0 {
                        return false;
                    }
                    // Cache previews are our 512px-edge encodes: a frame
                    // larger than that is not a preview we wrote.
                    if u32::from(width) > PREVIEW_EDGE || u32::from(height) > PREVIEW_EDGE {
                        return false;
                    }
                    // The segment length is exactly 8 + 3*components
                    // (length field + precision/height/width/count +
                    // 3 bytes per component), and the count is non-zero:
                    // a length padded past the described components (or a
                    // bare count byte with no component specs) is not the
                    // frame our encoder wrote.
                    let components = bytes[at + 7] as usize;
                    if components == 0 || components > 4 || len != 8 + 3 * components {
                        return false;
                    }
                    // Per-component specs must be in valid ranges:
                    // distinct ids, sampling factors H/V each 1..=4
                    // with their sum of products within the JPEG
                    // limit of 10, and a quantization table id 0..=3
                    // (definedness vs DQT is checked at the SOS gate:
                    // DQT may legitimately follow SOF).
                    let mut ids: Vec<u8> = Vec::with_capacity(components);
                    let mut quant_ids: Vec<u8> = Vec::with_capacity(components);
                    let mut sampling_sum = 0usize;
                    for i in 0..components {
                        let base = at + 8 + 3 * i;
                        let (id, sampling, quant) = (bytes[base], bytes[base + 1], bytes[base + 2]);
                        if ids.contains(&id) {
                            return false;
                        }
                        ids.push(id);
                        let (h_factor, v_factor) = (sampling >> 4, sampling & 0x0F);
                        if !(1..=4).contains(&h_factor) || !(1..=4).contains(&v_factor) {
                            return false;
                        }
                        sampling_sum += usize::from(h_factor) * usize::from(v_factor);
                        if quant > 3 {
                            return false;
                        }
                        quant_ids.push(quant);
                    }
                    if sampling_sum > 10 {
                        return false;
                    }
                    sof_components = ids;
                    sof_quant_ids = quant_ids;
                    sof_progressive = marker == 0xC2;
                    saw_sof = true;
                }
                pos = at + len;
            }
        }
    }
    false
}

/// Oldest-first eviction plan for `(path, size, modified)` entries over both bounds.
/// `keep` (the preview just written) is never evicted.
fn plan_evictions(
    entries: &[(PathBuf, u64, SystemTime)],
    max_bytes: u64,
    max_files: usize,
    keep: &Path,
) -> Vec<PathBuf> {
    let mut candidates: Vec<&(PathBuf, u64, SystemTime)> =
        entries.iter().filter(|(p, _, _)| p != keep).collect();
    candidates.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    // Saturating: entry sizes come from filesystem metadata, and a
    // plain `sum()` overflowed (panic in debug, wrap in release) on
    // planted near-`u64::MAX` sizes — a wrapped total reads as
    // under-budget and evicts nothing.
    let mut total: u64 = entries
        .iter()
        .map(|(_, size, _)| *size)
        .fold(0u64, u64::saturating_add);
    let mut count = entries.len();
    let mut evict = Vec::new();
    for (path, size, _) in candidates {
        if total <= max_bytes && count <= max_files {
            break;
        }
        evict.push(path.clone());
        total = total.saturating_sub(*size);
        count -= 1;
    }
    evict
}

/// Bounds the on-disk cache: serves the eviction plan for everything in `cache_dir` and
/// removes any stale `.part` temp files a crashed generation left behind. Runs under the
/// caller's generation lock, so no writer is active when `.part` files are swept.
fn evict_cache_dir(cache_dir: &Path, keep: &Path) {
    evict_cache_dir_with_limits(cache_dir, keep, MAX_CACHE_BYTES, MAX_CACHE_FILES);
}

fn evict_cache_dir_with_limits(cache_dir: &Path, keep: &Path, max_bytes: u64, max_files: usize) {
    // Confine eviction to the pinned canonical cache dir: a symlinked
    // cache component refuses here (deleting nothing) instead of
    // sweeping the symlink target's `*.jpg`/`*.part` files.
    let Some(pinned) = pinned_preview_cache_dir(cache_dir) else {
        return;
    };
    // Normalize `keep` into the pinned spelling (it may arrive under
    // the lexical cache dir) so the just-written preview is protected.
    let keep_pinned: PathBuf = match (keep.parent(), keep.file_name()) {
        (Some(parent), Some(name))
            if std::fs::canonicalize(parent).is_ok_and(|canon| paths_equal_fs(&canon, &pinned)) =>
        {
            pinned.join(name)
        }
        _ => keep.to_path_buf(),
    };
    // Confinement recheck per deletion: the entry must be a direct
    // child of the pinned dir *and* its canonical parent must still
    // resolve to the pinned dir at the moment of removal — a component
    // swapped for a symlink after the pin/listing resolves the parent
    // into the target, and the deletion is skipped instead of
    // sweeping the target. On Unix the removal itself is additionally
    // dirfd-relative (`unlinkat` on the pinned dir inode opened once
    // here), so no path spelling is resolved for the delete at all.
    let parent_still_pinned = |path: &Path| -> bool {
        path.parent()
            .is_some_and(|parent| paths_equal_fs(parent, &pinned))
            && path
                .parent()
                .and_then(|parent| std::fs::canonicalize(parent).ok())
                .is_some_and(|canon| paths_equal_fs(&canon, &pinned))
    };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let pinned_dir_handle = open_pinned_cache_dir(&pinned).ok();
    let remove_direct_child = |path: &Path| {
        if !parent_still_pinned(path) {
            return;
        }
        // Unix: fail CLOSED when the pinned dir handle could not be
        // opened — unlink only via the dirfd, never by path: a by-path
        // `remove_file` fallback would resolve whatever a swap put at
        // the path since the parent recheck, defeating the pin. (The
        // by-path remove stands only on platforms without dirfd ops.)
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            match &pinned_dir_handle {
                Some(dir) => {
                    if let Some(name) = path.file_name() {
                        let _ = unlink_via_dir(dir, name);
                    }
                }
                None => {}
            }
            return;
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = std::fs::remove_file(path);
        }
    };
    let mut entries = Vec::new();
    let Ok(read_dir) = std::fs::read_dir(&pinned) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "part") && path != keep_pinned {
            remove_direct_child(&path);
            continue;
        }
        if path.extension().is_some_and(|e| e == "jpg") {
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if meta.is_file() {
                    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    entries.push((path, meta.len(), modified));
                }
            }
        }
    }
    for path in plan_evictions(&entries, max_bytes, max_files, &keep_pinned) {
        // Belt-and-braces: only direct-child regular files of the pinned
        // dir are ever removed (entries come from `read_dir(pinned)`,
        // a swap since the listing fails the re-stat), and the
        // canonical-parent confinement is rechecked per deletion in
        // `remove_direct_child` immediately before the remove.
        let confined = path.parent() == Some(pinned.as_path())
            && parent_still_pinned(&path)
            && std::fs::symlink_metadata(&path)
                .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink());
        if confined {
            remove_direct_child(&path);
        }
    }
}

/// First frame, scaled to fit `PREVIEW_EDGE`, as a JPEG.
#[allow(dead_code)] // exercised by tests; production goes through `encode_from_open_file`
fn encode(source: &Path) -> anyhow::Result<Vec<u8>> {
    encode_checked(source, None)
}

/// [`encode`] that first verifies the path still is the file the fd fingerprint was taken
/// from (same size + mtime) before the decoder opens it.
fn encode_checked(source: &Path, expected: Option<(u64, SystemTime)>) -> anyhow::Result<Vec<u8>> {
    // Re-checked here too: this runs under the generation lock, where a non-regular file
    // (FIFO, device) would block the open indefinitely.
    anyhow::ensure!(source.is_file(), "preview is not a regular file");
    if let Some((len, modified)) = expected {
        let meta = std::fs::metadata(source)?;
        anyhow::ensure!(
            meta.is_file() && meta.len() == len && meta.modified()? == modified,
            "preview source changed before decoding"
        );
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(512 * 1024 * 1024);
    let mut reader = image::ImageReader::open(source)?.with_guessed_format()?;
    reader.limits(limits);
    encode_decoded(decode_oriented(reader)?)
}

/// Decodes the preview from an already-open, already-fingerprinted file: re-validates
/// the fd (regular file, exact size + mtime + inode + ctime, like
/// `photo_preview`), reads it bounded, re-stats the fd afterwards (a
/// replacement or in-place edit landing during the read must not be decoded
/// under the fingerprinted identity), and decodes the bytes in memory — no
/// path reopen for a swap to redirect.
fn encode_from_open_file(
    mut file: std::fs::File,
    source: &Path,
    expected_len: u64,
    expected_modified: SystemTime,
    expected_inode: u64,
    expected_ctime: i128,
) -> anyhow::Result<Vec<u8>> {
    use std::io::{Read, Seek};
    let meta = file.metadata()?;
    anyhow::ensure!(
        meta.is_file()
            && meta.len() == expected_len
            && meta.modified()? == expected_modified
            && crate::photo_preview::file_inode(&meta) == expected_inode
            && file_ctime_nanos(&meta) == expected_ctime,
        "preview source changed before decoding"
    );
    // The caller hashed this fd to fingerprint it (on a cache miss it read to
    // EOF): rewind before reading the bytes to decode, like the sync path in
    // `photo_preview`.
    file.seek(std::io::SeekFrom::Start(0))?;
    let mut contents = Vec::new();
    file.by_ref()
        .take(MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut contents)?;
    anyhow::ensure!(
        contents.len() as u64 == expected_len,
        "preview source changed before decoding"
    );
    // Post-read revalidation (like `photo_preview::content_hash_sync`): the
    // fd must still be the fingerprinted file after the read.
    let post = file.metadata()?;
    anyhow::ensure!(
        post.is_file()
            && post.len() == expected_len
            && post.modified()? == expected_modified
            && crate::photo_preview::file_inode(&post) == expected_inode
            && file_ctime_nanos(&post) == expected_ctime,
        "preview source changed before decoding"
    );
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(512 * 1024 * 1024);
    let decode_guessed = |contents: &[u8]| {
        let mut reader =
            image::ImageReader::new(std::io::Cursor::new(contents)).with_guessed_format()?;
        reader.limits(limits.clone());
        decode_oriented(reader)
    };
    let image = match image::ImageFormat::from_path(source) {
        Ok(format) => {
            let mut reader =
                image::ImageReader::with_format(std::io::Cursor::new(&contents), format);
            reader.limits(limits.clone());
            match decode_oriented(reader) {
                Ok(image) => image,
                // Extension-forced format was wrong (mislabeled preview file):
                // retry with the format guessed from the bytes.
                Err(_) => decode_guessed(&contents)?,
            }
        }
        Err(_) => decode_guessed(&contents)?,
    };
    encode_decoded(image)
}

/// Decodes with the EXIF orientation applied (`ImageReader::decode` ignores it,
/// so a portrait phone photo's preview came out sideways): the decoder reports
/// the orientation, the pixels are rotated/flipped to match before scaling.
fn decode_oriented<R: std::io::BufRead + std::io::Seek>(
    reader: image::ImageReader<R>,
) -> anyhow::Result<image::DynamicImage> {
    use image::ImageDecoder;
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = image::DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

/// First frame, scaled to fit `PREVIEW_EDGE`, as a JPEG (shared decode tail).
fn encode_decoded(image: image::DynamicImage) -> anyhow::Result<Vec<u8>> {
    let image = if image.width().max(image.height()) > PREVIEW_EDGE {
        image.thumbnail(PREVIEW_EDGE, PREVIEW_EDGE)
    } else {
        image
    };
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 82)
        .encode_image(&image.into_rgb8())?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_PREVIEW_BYTES,
        "generated preview is too large"
    );
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_percent_escapes_and_rejects_bad_ones() {
        assert_eq!(percent_decode("workshop%3A123").unwrap(), "workshop:123");
        assert_eq!(percent_decode("local:a-b").unwrap(), "local:a-b");
        assert!(percent_decode("bad%zz").is_err());
        assert!(percent_decode("cut%4").is_err());
    }

    #[test]
    fn cache_names_never_contain_the_id() {
        let dir = Path::new("/c");
        let a = cache_file(dir, "workshop:1/../../x");
        assert_eq!(a.parent(), Some(dir));
        assert_ne!(a, cache_file(dir, "workshop:2"));
    }

    #[test]
    fn fingerprint_changes_when_the_source_changes() {
        let source = Path::new("/wallpapers/1/preview.gif");
        let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100);
        let a = preview_fingerprint(source, 1000, at, 0x1111);
        // Same path, same mtime, different size (a same-timestamp replacement): new key+ETag.
        let b = preview_fingerprint(source, 2000, at, 0x1111);
        assert_ne!(a, b);
        assert_ne!(etag_for(&a), etag_for(&b));
        assert_ne!(
            cache_file(Path::new("/c"), &format!("id\0{a}")),
            cache_file(Path::new("/c"), &format!("id\0{b}"))
        );
        // Same path, size and mtime but different bytes (same-timestamp rewrite): the
        // content hash still separates them.
        let c = preview_fingerprint(source, 1000, at, 0x2222);
        assert_ne!(a, c);
        assert_ne!(etag_for(&a), etag_for(&c));
        // Same fingerprint is stable, and a relocated source differs too.
        assert_eq!(a, preview_fingerprint(source, 1000, at, 0x1111));
        assert_ne!(
            a,
            preview_fingerprint(Path::new("/wallpapers/2/preview.gif"), 1000, at, 0x1111)
        );
    }

    #[test]
    fn if_none_match_covers_weak_list_and_star_forms() {
        let etag = etag_for("fp");
        assert!(if_none_match_matches(Some(&etag), &etag));
        assert!(if_none_match_matches(Some(&format!("W/{etag}")), &etag));
        assert!(if_none_match_matches(
            Some(&format!("\"other\", {etag}")),
            &etag
        ));
        assert!(if_none_match_matches(Some("*"), &etag));
        assert!(!if_none_match_matches(Some("\"other\""), &etag));
        assert!(!if_none_match_matches(None, &etag));
    }

    #[test]
    fn eviction_takes_oldest_first_and_never_the_kept_file() {
        let dir = Path::new("/c");
        let at = |secs: u64| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        let entries = vec![
            (dir.join("newest.jpg"), 100, at(30)),
            (dir.join("oldest.jpg"), 100, at(10)),
            (dir.join("middle.jpg"), 100, at(20)),
        ];
        // Byte bound: 300 > 250 keeps evicting oldest until under it (newest is `keep`).
        assert_eq!(
            plan_evictions(&entries, 250, 100, dir.join("newest.jpg").as_path()),
            vec![dir.join("oldest.jpg")]
        );
        assert_eq!(
            plan_evictions(&entries, 150, 100, dir.join("newest.jpg").as_path()),
            vec![dir.join("oldest.jpg"), dir.join("middle.jpg")]
        );
        // File-count bound behaves the same.
        assert_eq!(
            plan_evictions(&entries, u64::MAX, 2, dir.join("newest.jpg").as_path()),
            vec![dir.join("oldest.jpg")]
        );
        // Within both bounds nothing goes.
        assert!(plan_evictions(&entries, 300, 3, dir.join("newest.jpg").as_path()).is_empty());
        // Keep-is-the-oldest leg: the just-written file is never evicted
        // even when it carries the oldest mtime — the next-oldest
        // candidate goes instead, leaving exactly {oldest(keep), newest}.
        let keep_oldest = plan_evictions(&entries, 250, 100, dir.join("oldest.jpg").as_path());
        assert_eq!(keep_oldest, vec![dir.join("middle.jpg")]);
        let remainder: std::collections::BTreeSet<_> = entries
            .iter()
            .map(|(p, _, _)| p.clone())
            .filter(|p| !keep_oldest.contains(p))
            .collect();
        assert_eq!(
            remainder,
            std::collections::BTreeSet::from([dir.join("oldest.jpg"), dir.join("newest.jpg")]),
            "exact remainder after the keep-oldest eviction"
        );
        // Same leg under the file-count bound.
        assert_eq!(
            plan_evictions(&entries, u64::MAX, 2, dir.join("oldest.jpg").as_path()),
            vec![dir.join("middle.jpg")]
        );
    }

    #[test]
    fn eviction_removes_oldest_previews_and_stale_parts_on_disk() {
        let dir =
            std::env::temp_dir().join(format!("tp-wallpaper-preview-evict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["a.jpg", "b.jpg", "c.jpg"] {
            std::fs::write(dir.join(name), vec![0u8; 100]).unwrap();
        }
        std::fs::write(dir.join("a.part"), b"stale").unwrap();
        // Keep c.jpg (newest by name here; mtimes may tie, so make the intent robust by
        // keeping the file the byte bound would otherwise reach last).
        evict_cache_dir_with_limits(&dir, &dir.join("c.jpg"), 150, 100);
        assert!(dir.join("c.jpg").is_file(), "kept preview survives");
        assert!(!dir.join("a.part").exists(), "stale temp swept");
        // Exact remainder: 300 B over a 150 B bound evicts both
        // non-kept previews — only the kept file remains.
        let remaining: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining, vec!["c.jpg".to_string()], "exact remainder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn preview_cache_dir_pins_canonical_root_and_refuses_symlinks() {
        let base =
            std::env::temp_dir().join(format!("tp-wallpaper-preview-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let app = base.join("app");
        std::fs::create_dir_all(&app).unwrap();
        // Missing layout is created under the canonical anchor.
        let pinned = preview_cache_dir(&app).expect("pinned cache dir");
        assert!(pinned.is_dir());
        assert!(pinned.ends_with(Path::new("cache").join("wallpaper-previews")));
        assert_eq!(
            pinned,
            std::fs::canonicalize(&app)
                .unwrap()
                .join("cache")
                .join("wallpaper-previews")
        );
        // A symlinked `wallpaper-previews` component refuses, and
        // eviction through it deletes nothing in the target.
        let victim = base.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("keep.jpg"), b"keep").unwrap();
        std::fs::write(victim.join("stale.part"), b"stale").unwrap();
        let app2 = base.join("app2");
        std::fs::create_dir_all(app2.join("cache")).unwrap();
        std::os::unix::fs::symlink(&victim, app2.join("cache/wallpaper-previews")).unwrap();
        assert!(preview_cache_dir(&app2).is_none());
        evict_cache_dir_with_limits(
            &app2.join("cache/wallpaper-previews"),
            &victim.join("keep.jpg"),
            0,
            0,
        );
        assert!(victim.join("keep.jpg").is_file(), "victim jpg untouched");
        assert!(victim.join("stale.part").is_file(), "victim part untouched");
        // A directly symlinked cache dir also refuses.
        let link = base.join("cache-link");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(pinned_preview_cache_dir(&link).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cache_parent_equality_folds_case_on_case_insensitive_platforms() {
        let pinned = Path::new("/Users/x/Library/Caches/app/cache/wallpaper-previews");
        let differently_cased = Path::new("/Users/x/Library/caches/app/CACHE/Wallpaper-Previews");
        let other = Path::new("/Users/x/Library/Caches/app/cache/other-previews");
        assert!(paths_equal_fs(pinned, pinned));
        assert!(!paths_equal_fs(pinned, other));
        // APFS (macOS) and Windows filesystems are case-insensitive, so
        // a case-differing `Cache` spelling is the same parent there;
        // elsewhere the exact compare stands.
        #[cfg(any(windows, target_os = "macos"))]
        assert!(paths_equal_fs(pinned, differently_cased));
        #[cfg(not(any(windows, target_os = "macos")))]
        assert!(!paths_equal_fs(pinned, differently_cased));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn pinned_dir_write_and_unlink_are_dirfd_relative() {
        let dir =
            std::env::temp_dir().join(format!("tp-wallpaper-preview-dirfd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let canon = std::fs::canonicalize(&dir).unwrap();
        let pinned_dir = open_pinned_cache_dir(&canon).unwrap();
        // Create + rename happen through the fd, landing in the dir.
        write_cache_file_via_dir(
            &pinned_dir,
            std::ffi::OsStr::new("x.part"),
            std::ffi::OsStr::new("x.jpg"),
            b"data",
        )
        .unwrap();
        assert_eq!(std::fs::read(canon.join("x.jpg")).unwrap(), b"data");
        assert!(!canon.join("x.part").exists());
        // A stale `.part` is unlinked through the fd and retried.
        std::fs::write(canon.join("y.part"), b"stale").unwrap();
        write_cache_file_via_dir(
            &pinned_dir,
            std::ffi::OsStr::new("y.part"),
            std::ffi::OsStr::new("y.jpg"),
            b"new",
        )
        .unwrap();
        assert_eq!(std::fs::read(canon.join("y.jpg")).unwrap(), b"new");
        // Dirfd-relative unlink removes the name in the pinned dir.
        unlink_via_dir(&pinned_dir, std::ffi::OsStr::new("y.jpg")).unwrap();
        assert!(!canon.join("y.jpg").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jpeg_check_rejects_soi_eoi_bookended_garbage() {
        // SOI + EOI alone (or with a segment claiming bytes past the end)
        // is not a decodable preview and must regenerate.
        assert!(!is_jpeg(b"\xFF\xD8\xFF\xD9"));
        assert!(!is_jpeg(b"\xFF\xD8\xFF\xE0\x00\x10garbage\xFF\xD9"));
        assert!(!is_jpeg(b"\xFF\xD8\xFF\xDA\x00\x08abc\xFF\xD9"));
        // SOS + entropy + EOI with no SOF frame header is not decodable.
        assert!(!is_jpeg(b"\xFF\xD8\xFF\xDA\x00\x02\x00\xFF\xD9"));
        // A real encoder output passes the structural scan.
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([200, 30, 30]));
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 82)
            .encode_image(&img)
            .unwrap();
        assert!(is_jpeg(&bytes));
    }

    #[test]
    fn jpeg_check_requires_tables_and_rejects_spliced_or_early_markers() {
        // A real encoder output to mutate: locate its pre-SOS segments
        // (all length-prefixed) by walking marker/length pairs.
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([200, 30, 30]));
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 82)
            .encode_image(&img)
            .unwrap();
        assert!(is_jpeg(&bytes));
        let segment_range = |data: &[u8], wanted: u8| -> Option<(usize, usize)> {
            let mut pos = 2usize;
            while pos + 3 < data.len() {
                if data[pos] != 0xFF {
                    return None;
                }
                let marker = data[pos + 1];
                if marker == 0xDA {
                    return None;
                }
                let len = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
                if marker == wanted {
                    return Some((pos, pos + 2 + len));
                }
                pos += 2 + len;
            }
            None
        };
        // Dropping either table kind breaks the SOS gate (the encoder
        // may emit several segments of a kind — remove them all).
        for table_marker in [0xDBu8, 0xC4] {
            let mut mutated = bytes.clone();
            while let Some((start, end)) = segment_range(&mutated, table_marker) {
                mutated.drain(start..end);
            }
            assert!(
                !is_jpeg(&mutated),
                "missing table marker {table_marker:#x} must reject"
            );
        }
        // An EMPTY table segment (length field only, no payload) does
        // not count as the table: removing every real segment of a kind
        // and splicing in only an empty `FF <marker> 00 02` segment must
        // still fail the SOS gate.
        for table_marker in [0xDBu8, 0xC4] {
            let mut mutated = bytes.clone();
            while let Some((start, end)) = segment_range(&mutated, table_marker) {
                mutated.drain(start..end);
            }
            mutated.splice(2..2, [0xFF, table_marker, 0, 2]);
            assert!(
                !is_jpeg(&mutated),
                "empty table marker {table_marker:#x} must not satisfy the SOS gate"
            );
        }
        // A Kraft-oversubscribed DHT table (three length-1 codes:
        // sum(2^-len) = 3/2 > 1) rejects even though its symbol count
        // and segment bounds are well-formed.
        {
            let mut mutated = bytes.clone();
            while let Some((start, end)) = segment_range(&mutated, 0xC4) {
                mutated.drain(start..end);
            }
            let mut dht_payload: Vec<u8> = Vec::new();
            // DC table 0: Tc=0, Th=0, counts[0]=3, symbols 0,1,2.
            dht_payload.push(0x00);
            dht_payload.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            dht_payload.extend_from_slice(&[0, 1, 2]);
            // AC table 0: Tc=1, Th=0, counts[0]=2, symbols 0,1.
            dht_payload.push(0x10);
            dht_payload.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            dht_payload.extend_from_slice(&[0, 1]);
            let seg_len = (dht_payload.len() + 2) as u16;
            let mut segment = vec![0xFF, 0xC4];
            segment.extend_from_slice(&seg_len.to_be_bytes());
            segment.extend_from_slice(&dht_payload);
            mutated.splice(2..2, segment);
            assert!(!is_jpeg(&mutated), "Kraft-oversubscribed DHT must reject");
        }
        // A second SOF segment spliced after the first rejects.
        let (start, end) = segment_range(&bytes, 0xC0).unwrap();
        let mut mutated = bytes.clone();
        let sof: Vec<u8> = bytes[start..end].to_vec();
        mutated.splice(end..end, sof);
        assert!(!is_jpeg(&mutated), "second SOF must reject");
        // Standalone RST / stuffed-00 / SOI markers before SOS reject.
        for marker in [0xD0u8, 0x01, 0x00, 0xD8] {
            let mut mutated = bytes.clone();
            mutated.splice(2..2, [0xFF, marker]);
            assert!(!is_jpeg(&mutated), "early marker {marker:#x} must reject");
        }
    }

    #[test]
    fn jpeg_check_sos_rst_dri_dc_and_zero_dqt_legs() {
        // Slice-97 legs over a real encoder output: SOS selector/header
        // relations, the DRI-restart-interval gate on entropy RSTn
        // markers, DC-class DHT limits, and the all-zero DQT rejection.
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([200, 30, 30]));
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 82)
            .encode_image(&img)
            .unwrap();
        assert!(is_jpeg(&bytes));
        let segment_range = |data: &[u8], wanted: u8| -> Option<(usize, usize)> {
            let mut pos = 2usize;
            while pos + 3 < data.len() {
                if data[pos] != 0xFF {
                    return None;
                }
                let marker = data[pos + 1];
                if marker == 0xDA {
                    return None;
                }
                let len = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
                if marker == wanted {
                    return Some((pos, pos + 2 + len));
                }
                pos += 2 + len;
            }
            None
        };
        let sos_at = bytes
            .windows(2)
            .position(|w| w == [0xFF, 0xDA])
            .expect("encoder emits SOS");
        let sos_header = sos_at + 2; // first SOS length byte
        let sos_len = u16::from_be_bytes([bytes[sos_header], bytes[sos_header + 1]]) as usize;
        let ns = bytes[sos_header + 2] as usize;
        assert!(ns >= 1 && sos_len == 6 + 2 * ns, "baseline SOS layout");

        // SOS leg: Td/Ta selector naming table ids > 3 rejects.
        {
            let mut mutated = bytes.clone();
            mutated[sos_header + 4] = 0xFF;
            assert!(!is_jpeg(&mutated), "SOS selector 0xFF must reject");
        }
        // SOS leg: a baseline scan with Ss != 0 rejects.
        {
            let mut mutated = bytes.clone();
            mutated[sos_header + 3 + 2 * ns] = 1;
            assert!(!is_jpeg(&mutated), "baseline Ss=1 must reject");
        }
        // SOS leg: Ns beyond the SOF component count rejects (header
        // length no longer matches `6 + 2*Ns` either way).
        {
            let mut mutated = bytes.clone();
            mutated[sos_header + 2] = (ns + 1) as u8;
            assert!(!is_jpeg(&mutated), "SOS Ns+1 must reject");
        }
        // DRI/RST legs: an RST0 spliced into the entropy stream is legal
        // only under a preceding DRI with interval > 0.
        let entropy_at = sos_header + sos_len;
        for (interval, accepted) in [(0u16, false), (2u16, true)] {
            let mut mutated = bytes.clone();
            let mut dri = vec![0xFF, 0xDD, 0, 4];
            dri.extend_from_slice(&interval.to_be_bytes());
            mutated.splice(sos_at..sos_at, dri);
            // The RST splice point shifts by the inserted DRI segment.
            mutated.splice(entropy_at + 6..entropy_at + 6, [0xFF, 0xD0]);
            assert_eq!(
                is_jpeg(&mutated),
                accepted,
                "DRI interval {interval} with entropy RST0"
            );
        }
        // DRI leg: a DRI segment whose length is not exactly 4 rejects.
        {
            let mut mutated = bytes.clone();
            mutated.splice(sos_at..sos_at, [0xFF, 0xDD, 0, 3, 0]);
            assert!(!is_jpeg(&mutated), "short DRI must reject");
        }
        // DC leg: a DC-class Huffman table defining > 15 symbols is not
        // a table any encoder wrote (DC symbols are difference
        // categories, at most 15).
        {
            let mut mutated = bytes.clone();
            while let Some((start, end)) = segment_range(&mutated, 0xC4) {
                mutated.drain(start..end);
            }
            let mut payload: Vec<u8> = Vec::new();
            // DC table 0 with 16 length-1... counts sum to 16 symbols.
            payload.push(0x00);
            payload.extend_from_slice(&[16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            payload.extend_from_slice(&(0u8..16).collect::<Vec<_>>());
            // A well-formed AC table 0 alongside it.
            payload.push(0x10);
            payload.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            payload.extend_from_slice(&[0, 1]);
            let seg_len = (payload.len() + 2) as u16;
            let mut segment = vec![0xFF, 0xC4];
            segment.extend_from_slice(&seg_len.to_be_bytes());
            segment.extend_from_slice(&payload);
            mutated.splice(2..2, segment);
            assert!(!is_jpeg(&mutated), "DC table with 16 symbols must reject");
        }
        // DQT leg: zeroing every value of a present DQT table rejects
        // (an all-zero quantizer is not a defined table).
        {
            let (start, end) = segment_range(&bytes, 0xDB).expect("encoder emits DQT");
            let mut mutated = bytes.clone();
            for byte in &mut mutated[start + 5..end] {
                *byte = 0;
            }
            assert!(!is_jpeg(&mutated), "all-zero DQT table must reject");
        }
    }

    #[test]
    fn encodes_a_small_still_from_a_large_image() {
        let dir = std::env::temp_dir().join(format!("tp-wallpaper-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("preview.png");
        image::RgbImage::from_pixel(2000, 1000, image::Rgb([10, 200, 30]))
            .save(&source)
            .unwrap();
        let bytes = encode(&source).unwrap();
        assert!(bytes.len() as u64 <= MAX_PREVIEW_BYTES);
        let out = image::load_from_memory(&bytes).unwrap();
        assert_eq!((out.width(), out.height()), (512, 256));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
