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
/// Content hashes by `(path, size, mtime)`: a stat that matches a cached entry reuses its
/// hash, so repeat requests do not re-read the whole photo just to fingerprint it.
static HASH_CACHE: std::sync::LazyLock<parking_lot::Mutex<HashMap<PathBuf, (u64, u128, u64)>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

pub async fn serve(
    state: Option<PhotoServiceState>,
    request: Request<Vec<u8>>,
) -> Response<Vec<u8>> {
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
    let root = state.app_data_dir.join("wallpapers").join("photos");
    let source = state.app_data_dir.join(row.file_path);
    match load_preview(root, source).await {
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

/// Opens a file without following a final-component symlink where the OS offers it, so a
/// swapped-in symlink is refused rather than read through. Other platforms fall back to a
/// plain open (the opened fd is still fstat-checked by callers).
async fn open_no_follow(path: &Path) -> io::Result<tokio::fs::File> {
    #[cfg(target_os = "macos")]
    const O_NOFOLLOW: i32 = 0x0100;
    #[cfg(target_os = "linux")]
    const O_NOFOLLOW: i32 = 0x2_0000;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        tokio::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW)
            .open(path)
            .await
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        tokio::fs::File::open(path).await
    }
}

/// Content hash of an already-open source file, bounded by the ingest cap and cached by
/// `(path, size, mtime)` so an unchanged stat does not re-read a large photo per request.
async fn content_hash(
    path: &Path,
    len: u64,
    modified: SystemTime,
    file: &mut tokio::fs::File,
) -> anyhow::Result<u64> {
    let nanos = modified
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    if let Some(&(_, _, hash)) = HASH_CACHE
        .lock()
        .get(path)
        .filter(|&&(cached_len, cached_nanos, _)| cached_len == len && cached_nanos == nanos)
    {
        return Ok(hash);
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
    let mut cache = HASH_CACHE.lock();
    if cache.len() >= 512 {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (len, nanos, hash));
    Ok(hash)
}

/// Blocking twin of [`content_hash`] for the generation thread (no stat cache: a miss is
/// rare, and the fingerprint comparison must cover the bytes the decoder is about to see).
fn content_hash_sync(file: &mut std::fs::File) -> anyhow::Result<u64> {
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
async fn fingerprint_open(path: &Path) -> anyhow::Result<(String, tokio::fs::File)> {
    let mut file = open_no_follow(path).await?;
    let metadata = file.metadata().await?;
    anyhow::ensure!(metadata.is_file(), "photo is not a regular file");
    anyhow::ensure!(
        metadata.len() <= truongpaper_photo_api::queue::MAX_IMAGE_BYTES as u64,
        "photo file exceeds the preview size limit"
    );
    let hash = content_hash(path, metadata.len(), metadata.modified()?, &mut file).await?;
    Ok((
        source_fingerprint(metadata.len(), metadata.modified()?, hash),
        file,
    ))
}

async fn load_preview(root: PathBuf, source: PathBuf) -> anyhow::Result<LoadedPreview> {
    let root = tokio::fs::canonicalize(root).await?;
    let original = tokio::fs::canonicalize(source).await?;
    anyhow::ensure!(original.starts_with(&root), "photo is outside its cache");
    let (fingerprint, _source_file) = fingerprint_open(&original).await?;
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
    let (fingerprint, _source_file) = fingerprint_open(&original).await?;
    let preview = photo_preview_path(&original);
    if let Some(bytes) = cached_preview(&preview, &fingerprint).await {
        return Ok(LoadedPreview {
            bytes,
            etag: etag_for(&fingerprint),
        });
    }
    let root = root.clone();
    let original_for_encode = original.clone();
    let fingerprint_for_encode = fingerprint.clone();
    let preview_for_encode = preview.clone();
    let bytes = tokio::task::spawn_blocking(move || {
        // Confinement, regular-file and size checks again on the blocking thread, right
        // before the decoder opens the path — and from an fd opened here, so the hashed
        // bytes are the ones fingerprinted.
        let canon = std::fs::canonicalize(&original_for_encode)?;
        anyhow::ensure!(canon.starts_with(&root), "photo is outside its cache");
        let mut opened = std::fs::File::open(&canon)?;
        let checked = opened.metadata()?;
        anyhow::ensure!(checked.is_file(), "photo is not a regular file");
        anyhow::ensure!(
            checked.len() <= truongpaper_photo_api::queue::MAX_IMAGE_BYTES as u64,
            "photo file exceeds the preview size limit"
        );
        let opened_hash = content_hash_sync(&mut opened)?;
        anyhow::ensure!(
            source_fingerprint(checked.len(), checked.modified()?, opened_hash)
                == fingerprint_for_encode,
            "original changed while generating its preview"
        );
        let bytes = encode_photo_preview(&canon)?;
        let mut after_file = std::fs::File::open(&canon)?;
        let after = after_file.metadata()?;
        let after_hash = content_hash_sync(&mut after_file)?;
        anyhow::ensure!(
            source_fingerprint(after.len(), after.modified()?, after_hash)
                == fingerprint_for_encode,
            "original changed while generating its preview"
        );
        if let Err(error) = save_preview(&preview_for_encode, &bytes, &fingerprint_for_encode) {
            tracing::debug!("could not cache photo preview: {error}");
        }
        if !canon.is_file() {
            let _ = std::fs::remove_file(&preview_for_encode);
            let _ = std::fs::remove_file(fingerprint_path(&preview_for_encode));
            anyhow::bail!("original was removed");
        }
        Ok(bytes)
    })
    .await??;
    Ok(LoadedPreview {
        bytes,
        etag: etag_for(&fingerprint),
    })
}

/// Serves the cached preview only when its stored source fingerprint still matches and it
/// is within the size bound. Both files are opened first and fstat-checked on the fd
/// (no check-then-open TOCTOU on paths), the sidecar read is bounded, and the preview
/// read is capped at `cap + 1` so a cache file that grows mid-read is refused.
async fn cached_preview(path: &Path, fingerprint: &str) -> Option<Vec<u8>> {
    let sidecar = open_no_follow(&fingerprint_path(path)).await.ok()?;
    let sidecar_meta = sidecar.metadata().await.ok()?;
    if !sidecar_meta.is_file() || sidecar_meta.len() > MAX_SIDECAR_BYTES {
        return None;
    }
    let mut stored = String::new();
    sidecar
        .take(MAX_SIDECAR_BYTES + 1)
        .read_to_string(&mut stored)
        .await
        .ok()?;
    if stored.trim() != fingerprint {
        return None;
    }
    let file = open_no_follow(path).await.ok()?;
    let metadata = file.metadata().await.ok()?;
    if !metadata.is_file() || metadata.len() > MAX_CACHED_PREVIEW_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_CACHED_PREVIEW_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    (bytes.len() as u64 <= MAX_CACHED_PREVIEW_BYTES).then_some(bytes)
}

fn save_preview(path: &Path, bytes: &[u8], fingerprint: &str) -> io::Result<()> {
    let temp = path.with_extension("part");
    std::fs::write(&temp, bytes).and_then(|()| std::fs::rename(&temp, path))?;
    // The fingerprint sidecar lands last: a crash between the two leaves a preview whose
    // fingerprint does not match, so it is regenerated instead of trusted.
    let sidecar = fingerprint_path(path);
    let sidecar_temp = sidecar.with_extension("part");
    let result = std::fs::write(&sidecar_temp, format!("{fingerprint}\n"))
        .and_then(|()| std::fs::rename(&sidecar_temp, &sidecar));
    if result.is_err() {
        let _ = std::fs::remove_file(&sidecar_temp);
    }
    result
}
