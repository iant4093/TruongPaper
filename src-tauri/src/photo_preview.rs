//! Small local photo previews served only to Studio and its tray popover.

use crate::commands::photo::PhotoServiceState;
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
        Ok(bytes) => Response::builder()
            .header(header::CONTENT_TYPE, "image/jpeg")
            .header(header::CACHE_CONTROL, "private, max-age=3600")
            .body(bytes)
            .expect("valid preview response"),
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

/// What identifies one version of a source photo: its size and modification time (the same
/// pair `wallpaper_preview` folds into its cache key), stored next to the cached preview.
fn source_fingerprint(len: u64, modified: SystemTime) -> String {
    let nanos = modified
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{len}|{nanos}")
}

fn fingerprint_path(preview: &Path) -> PathBuf {
    let mut os = preview.as_os_str().to_os_string();
    os.push(".fp");
    PathBuf::from(os)
}

async fn load_preview(root: PathBuf, source: PathBuf) -> anyhow::Result<Vec<u8>> {
    let root = tokio::fs::canonicalize(root).await?;
    let original = tokio::fs::canonicalize(source).await?;
    anyhow::ensure!(original.starts_with(&root), "photo is outside its cache");
    // Mirror the download ingest cap: a cached file larger than any legitimate download is
    // refused before the decoder sees it (the decoder also caps dimensions/total bytes).
    let metadata = tokio::fs::metadata(&original).await?;
    anyhow::ensure!(metadata.is_file(), "photo is not a regular file");
    anyhow::ensure!(
        metadata.len() <= truongpaper_photo_api::queue::MAX_IMAGE_BYTES as u64,
        "photo file exceeds the preview size limit"
    );
    let source_len = metadata.len();
    let fingerprint = source_fingerprint(source_len, metadata.modified()?);
    let preview = photo_preview_path(&original);
    if let Some(bytes) = cached_preview(&preview, &fingerprint).await {
        return Ok(bytes);
    }

    // One full-size decode at a time, on a worker thread. Warm thumbnails bypass this lock.
    let _generate = GENERATE_PREVIEW.lock().await;
    // Re-validate under the lock: while waiting, the source may have been replaced (a
    // re-download) or swapped for something outside the cache root.
    let metadata = tokio::fs::metadata(&original).await?;
    anyhow::ensure!(metadata.is_file(), "photo is not a regular file");
    anyhow::ensure!(
        metadata.len() <= truongpaper_photo_api::queue::MAX_IMAGE_BYTES as u64,
        "photo file exceeds the preview size limit"
    );
    let fingerprint = source_fingerprint(metadata.len(), metadata.modified()?);
    if let Some(bytes) = cached_preview(&preview, &fingerprint).await {
        return Ok(bytes);
    }
    let root = root.clone();
    let original_for_encode = original.clone();
    tokio::task::spawn_blocking(move || {
        // Confinement, regular-file and size checks again on the blocking thread, right
        // before the decoder opens the path.
        let canon = std::fs::canonicalize(&original_for_encode)?;
        anyhow::ensure!(canon.starts_with(&root), "photo is outside its cache");
        let checked = std::fs::metadata(&canon)?;
        anyhow::ensure!(checked.is_file(), "photo is not a regular file");
        anyhow::ensure!(
            checked.len() <= truongpaper_photo_api::queue::MAX_IMAGE_BYTES as u64,
            "photo file exceeds the preview size limit"
        );
        anyhow::ensure!(
            source_fingerprint(checked.len(), checked.modified()?) == fingerprint,
            "original changed while generating its preview"
        );
        let bytes = encode_photo_preview(&canon)?;
        let after = std::fs::metadata(&canon)?;
        anyhow::ensure!(
            source_fingerprint(after.len(), after.modified()?) == fingerprint,
            "original changed while generating its preview"
        );
        if let Err(error) = save_preview(&preview, &bytes, &fingerprint) {
            tracing::debug!("could not cache photo preview: {error}");
        }
        if !canon.is_file() {
            let _ = std::fs::remove_file(&preview);
            let _ = std::fs::remove_file(fingerprint_path(&preview));
            anyhow::bail!("original was removed");
        }
        Ok(bytes)
    })
    .await?
}

/// Serves the cached preview only when its stored source fingerprint (size + mtime) still
/// matches and it is within the size bound; reads are capped at `cap + 1` so a cache file
/// that grows between the metadata check and the read is refused, not swallowed whole.
async fn cached_preview(path: &Path, fingerprint: &str) -> Option<Vec<u8>> {
    let metadata = tokio::fs::symlink_metadata(path).await.ok()?;
    if !metadata.is_file() || metadata.len() > MAX_CACHED_PREVIEW_BYTES {
        return None;
    }
    let stored = tokio::fs::read_to_string(fingerprint_path(path))
        .await
        .ok()?;
    if stored.trim() != fingerprint {
        return None;
    }
    let file = tokio::fs::File::open(path).await.ok()?;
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
