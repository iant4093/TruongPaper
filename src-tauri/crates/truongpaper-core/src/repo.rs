//! Shared SQLite data-access helpers for the photo cache.
//!
//! Every function takes a plain `&Connection` / `&mut Connection` (or an
//! `Arc<Mutex<Connection>>` for the `_unlocked` variants) so the photo-api crate and the
//! Tauri command layer can share one implementation. All user-influenced values are bound as
//! SQL parameters; no value is ever interpolated into SQL text.

use crate::error::{CoreError, CoreResult};
use crate::models::*;
use parking_lot::Mutex;
use rand::seq::SliceRandom;
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Settings keys in the `settings` table.
pub const SETTING_FILTER_MODE: &str = "photo_filter_mode";
pub const SETTING_FEATURED_ONLY: &str = "photo_featured_only";
/// Photo favorites restored from a backup before the photo was downloaded on this machine;
/// applied by [`upsert_cached_photo`] when it arrives.
pub const SETTING_PENDING_FAVORITES: &str = "photo_pending_favorites";
/// Most pending favorites kept.
const MAX_PENDING_FAVORITES: usize = 10_000;
pub const SETTING_EXHAUSTION_AUTO_RESET: &str = "exhaustion_auto_reset";
pub const SETTING_MAX_CACHE_BYTES: &str = "max_photo_cache_bytes";
/// `{ "day": "YYYY-MM-DD", "count": n }`: photos downloaded on that local day.
pub const SETTING_PHOTO_DOWNLOADS_TODAY: &str = "photo_downloads_today";

/// Unix epoch milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Today's date on this computer, `YYYY-MM-DD` (the download budget resets at local midnight).
pub fn local_day() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

#[derive(Debug, Default, Serialize, serde::Deserialize)]
struct DownloadDay {
    day: String,
    count: u32,
}

/// Photos downloaded on `day`.
pub fn photo_downloads_on(conn: &Connection, day: &str) -> CoreResult<u32> {
    Ok(
        get_setting::<DownloadDay>(conn, SETTING_PHOTO_DOWNLOADS_TODAY)?
            .filter(|d| d.day == day)
            .map_or(0, |d| d.count),
    )
}

/// Counts one photo download on `day`.
pub fn record_photo_download(conn: &Connection, day: &str) -> CoreResult<()> {
    let count = photo_downloads_on(conn, day)? + 1;
    set_setting(
        conn,
        SETTING_PHOTO_DOWNLOADS_TODAY,
        &DownloadDay {
            day: day.to_string(),
            count,
        },
    )
}

/// Photos on disk that match the filter, shown or not (blacklisted ones excluded).
pub fn count_cached_for_filter(conn: &Connection, filter: &PhotoFilter) -> CoreResult<usize> {
    let (clause, values) = filter_clause(filter);
    let sql = format!(
        "SELECT COUNT(*) FROM photos_cache WHERE file_present = 1
         AND id NOT IN (SELECT photo_id FROM photos_blacklist){clause}"
    );
    let n: i64 = conn.query_row(&sql, params_from_iter(values), |r| r.get(0))?;
    Ok(n.max(0) as usize)
}

/// "Unused" means not in the persistent shown history. `last_shown_at` is kept across history
/// resets (it only orders rotation), so it is deliberately not part of this predicate.
const UNUSED_PREDICATE: &str = "file_present = 1
    AND id NOT IN (SELECT photo_id FROM photos_history)
    AND id NOT IN (SELECT photo_id FROM photos_blacklist)";

/// Builds the ` AND ...` fragment for a [`PhotoFilter`] with bound parameters.
///
/// Album slugs are normalized with [`parse_album_slug`]. If the caller supplied slugs but none
/// is valid, the clause matches nothing (so a malformed slug can never widen a destructive
/// operation such as a history reset to "all albums").
fn filter_clause(filter: &PhotoFilter) -> (String, Vec<Value>) {
    filter_clause_for(filter, "")
}

/// [`filter_clause`] with every column qualified by `qualifier` (e.g.
/// `"photos_cache."`), for statements that read the same columns from two
/// tables at once (the history reset joins the cache against the snapshot).
fn filter_clause_for(filter: &PhotoFilter, qualifier: &str) -> (String, Vec<Value>) {
    let mut sql = String::new();
    let mut values = Vec::new();
    if filter.featured_only {
        sql.push_str(&format!(" AND {qualifier}featured = 1"));
    }
    if let Some(orientation) = filter.orientation() {
        // Zero/unknown dimensions are UNKNOWN orientation (like
        // `deck_orientation_clause`): a row stored with `width = 0` or
        // `height = 0` carries a derived/default orientation that must
        // not exclude it from the opposite orientation's queue — it
        // falls through and passes either requirement. `photos_history`
        // has no dimension columns (its snapshot orientation is all
        // there is), so the plain comparison stands there.
        if qualifier == "photos_history." {
            sql.push_str(&format!(" AND {qualifier}orientation = ?"));
        } else {
            sql.push_str(&format!(
                " AND ({qualifier}width IS NULL OR {qualifier}height IS NULL \
                 OR {qualifier}width <= 0 OR {qualifier}height <= 0 \
                 OR {qualifier}orientation = ?)"
            ));
        }
        values.push(Value::Text(orientation.as_str().to_string()));
    }
    if !filter.album_slugs.is_empty() {
        let slugs: Vec<String> = filter
            .album_slugs
            .iter()
            .filter_map(|s| parse_album_slug(s))
            .collect();
        if slugs.is_empty() {
            sql.push_str(" AND 0");
        } else {
            let marks = vec!["?"; slugs.len()].join(",");
            sql.push_str(&format!(" AND {qualifier}album_slug IN ({marks})"));
            values.extend(slugs.into_iter().map(Value::Text));
        }
    }
    (sql, values)
}

/// ` AND <column> NOT IN (?, ...)` for a list of ids (empty list = no clause).
fn exclusion_clause(column: &str, ids: &[String]) -> (String, Vec<Value>) {
    if ids.is_empty() {
        return (String::new(), Vec::new());
    }
    let marks = vec!["?"; ids.len()].join(",");
    (
        format!(" AND {column} NOT IN ({marks})"),
        ids.iter().cloned().map(Value::Text).collect(),
    )
}

fn to_u32(v: i64) -> u32 {
    v.clamp(0, u32::MAX as i64) as u32
}

fn to_u64(v: i64) -> u64 {
    v.max(0) as u64
}

// ---------------------------------------------------------------------------------------------
// Queue reads
// ---------------------------------------------------------------------------------------------

/// Counts unused photos on disk matching the filter.
pub fn count_unused_in_queue(conn: &Connection, filter: &PhotoFilter) -> CoreResult<usize> {
    let (clause, values) = filter_clause(filter);
    let sql = format!("SELECT COUNT(*) FROM photos_cache WHERE {UNUSED_PREDICATE}{clause}");
    let n: i64 = conn.query_row(&sql, params_from_iter(values), |r| r.get(0))?;
    Ok(n.max(0) as usize)
}

/// Loads a cached photo as an IPC item with an absolute `file_path`.
pub fn query_photo_item_by_id(
    conn: &Connection,
    app_data_dir: &Path,
    photo_id: &str,
) -> CoreResult<Option<PhotoItem>> {
    let item = conn
        .query_row(
            &format!("SELECT {PHOTO_ITEM_COLUMNS} FROM photos_cache WHERE id = ?1"),
            params![photo_id],
            |r| photo_item_from_row(r, app_data_dir),
        )
        .optional()?;
    Ok(item)
}

/// Column list read by [`photo_item_from_row`].
const PHOTO_ITEM_COLUMNS: &str = "id, album_slug, album_url, file_path, width, height, bytes,
    featured, is_favorite, downloaded_at, last_shown_at";

/// Maps a row selected with [`PHOTO_ITEM_COLUMNS`].
fn photo_item_from_row(r: &rusqlite::Row<'_>, app_data_dir: &Path) -> rusqlite::Result<PhotoItem> {
    photo_item_from_row_at(r, 0, app_data_dir)
}

/// Like [`photo_item_from_row`] with the photo columns starting at index `o`.
fn photo_item_from_row_at(
    r: &rusqlite::Row<'_>,
    o: usize,
    app_data_dir: &Path,
) -> rusqlite::Result<PhotoItem> {
    let rel_path: String = r.get(o + 3)?;
    Ok(PhotoItem {
        id: r.get(o)?,
        album_slug: r.get(o + 1)?,
        album_url: r.get(o + 2)?,
        file_path: app_data_dir.join(rel_path).to_string_lossy().into_owned(),
        width: Some(to_u32(r.get(o + 4)?)),
        height: Some(to_u32(r.get(o + 5)?)),
        bytes: to_u64(r.get(o + 6)?),
        featured: r.get::<_, i64>(o + 7)? != 0,
        is_favorite: r.get::<_, i64>(o + 8)? != 0,
        downloaded_at: r.get(o + 9)?,
        last_shown_at: r.get(o + 10)?,
    })
}

fn cached_row(r: &Row<'_>) -> rusqlite::Result<CachedPhotoRow> {
    Ok(CachedPhotoRow {
        id: r.get(0)?,
        file_path: r.get(1)?,
        file_present: r.get::<_, i64>(2)? != 0,
        album_slug: r.get(3)?,
        album_url: r.get(4)?,
        featured: r.get::<_, i64>(5)? != 0,
        fallback_used: r.get::<_, i64>(6)? != 0,
        width: to_u32(r.get(7)?),
        height: to_u32(r.get(8)?),
        orientation: r.get(9)?,
        bytes: to_u64(r.get(10)?),
        is_favorite: r.get::<_, i64>(11)? != 0,
        downloaded_at: r.get(12)?,
        last_shown_at: r.get(13)?,
        shown_count: to_u32(r.get(14)?),
    })
}

/// Loads the full `photos_cache` row for an id.
pub fn get_cached_photo(conn: &Connection, photo_id: &str) -> CoreResult<Option<CachedPhotoRow>> {
    let row = conn
        .query_row(
            "SELECT id, file_path, file_present, album_slug, album_url, featured, fallback_used,
                    width, height, orientation, bytes, is_favorite, downloaded_at,
                    last_shown_at, shown_count
             FROM photos_cache WHERE id = ?1",
            params![photo_id],
            cached_row,
        )
        .optional()?;
    Ok(row)
}

#[derive(Clone, Copy)]
pub enum RotationPhotoPool {
    Unused,
    Favorites,
    PreviouslyShown,
}

fn pool_predicate_and_order(pool: RotationPhotoPool) -> (&'static str, &'static str) {
    match pool {
        RotationPhotoPool::Unused => (
            UNUSED_PREDICATE,
            "COALESCE(shuffle_order, 2147483647) ASC, downloaded_at ASC, id",
        ),
        // Photos already shown come back in a random order (the recent-shown window keeps the
        // last few out), so a small collection does not cycle in the same sequence.
        RotationPhotoPool::Favorites => (
            "file_present = 1 AND is_favorite = 1 AND id NOT IN (SELECT photo_id FROM photos_blacklist)",
            "RANDOM()",
        ),
        RotationPhotoPool::PreviouslyShown => (
            "file_present = 1 AND last_shown_at IS NOT NULL AND id NOT IN (SELECT photo_id FROM photos_blacklist)",
            "RANDOM()",
        ),
    }
}

/// Largest number of recently shown photos kept out of the Favorites / PreviouslyShown pools.
pub const RECENT_SHOWN_WINDOW: usize = 20;

/// Ids to keep out of a repeat-prone pool: the last `min(20, pool_size - 1)` shown photos of
/// that pool, so at least one candidate always remains. The `Unused` pool needs no window.
pub fn recent_shown_exclusions(
    conn: &Connection,
    filter: &PhotoFilter,
    pool: RotationPhotoPool,
) -> CoreResult<Vec<String>> {
    if matches!(pool, RotationPhotoPool::Unused) {
        return Ok(Vec::new());
    }
    let (predicate, _) = pool_predicate_and_order(pool);
    let (clause, values) = filter_clause(filter);
    let size: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM photos_cache WHERE {predicate}{clause}"),
        params_from_iter(values.iter()),
        |r| r.get(0),
    )?;
    let window = (size.max(0) as usize)
        .saturating_sub(1)
        .min(RECENT_SHOWN_WINDOW);
    if window == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT id FROM photos_cache WHERE {predicate}{clause}
         AND last_shown_at IS NOT NULL ORDER BY last_shown_at DESC, id LIMIT {window}"
    ))?;
    let ids = stmt
        .query_map(params_from_iter(values.iter()), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

/// Picks the oldest unused or least recently shown eligible photo. Missing files are skipped
/// and their cache rows are marked unavailable.
fn pop_candidate(
    conn: &Connection,
    app_data_dir: &Path,
    filter: &PhotoFilter,
    exclude_ids: &[String],
    pool: RotationPhotoPool,
) -> CoreResult<Option<(String, PathBuf)>> {
    let (clause, mut values) = filter_clause(filter);
    let (excl, excl_values) = exclusion_clause("id", exclude_ids);
    values.extend(excl_values);
    let (predicate, order) = pool_predicate_and_order(pool);
    let sql = format!(
        "SELECT id, file_path FROM photos_cache WHERE {predicate}{clause}{excl} ORDER BY {order} LIMIT 1"
    );
    loop {
        let row: Option<(String, String)> = conn
            .query_row(&sql, params_from_iter(values.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((id, rel_path)) = row else {
            return Ok(None);
        };
        let abs_path = app_data_dir.join(&rel_path);
        if abs_path.is_file() {
            return Ok(Some((id, abs_path)));
        }
        conn.execute(
            "UPDATE photos_cache SET file_present = 0 WHERE id = ?1",
            params![id],
        )?;
    }
}

/// Step 1: pick the next unused photo from the local disk queue (zero API calls).
/// Returns `None` if the local unused queue for this filter is empty.
pub fn pop_next_queued_photo(
    conn: &Connection,
    app_data_dir: &Path,
    filter: &PhotoFilter,
) -> CoreResult<Option<(String, PathBuf)>> {
    pop_candidate(conn, app_data_dir, filter, &[], RotationPhotoPool::Unused)
}

/// Like [`pop_next_queued_photo`] but skips ids already on screen and returns an IPC item.
pub fn pop_next_queued_photo_with_exclusions(
    conn: &Connection,
    app_data_dir: &Path,
    filter: &PhotoFilter,
    currently_displayed_ids: &[String],
) -> CoreResult<Option<PhotoItem>> {
    pick_cached_rotation_photo(
        conn,
        app_data_dir,
        filter,
        currently_displayed_ids,
        RotationPhotoPool::Unused,
    )
}

/// Reads a rotation candidate from disk without updating its shown history.
pub fn pick_cached_rotation_photo(
    conn: &Connection,
    app_data_dir: &Path,
    filter: &PhotoFilter,
    exclude_ids: &[String],
    pool: RotationPhotoPool,
) -> CoreResult<Option<PhotoItem>> {
    match pop_candidate(conn, app_data_dir, filter, exclude_ids, pool)? {
        Some((id, _)) => query_photo_item_by_id(conn, app_data_dir, &id),
        None => Ok(None),
    }
}

/// All unused photos matching the filter, in playback order (shuffled deck / reset order first,
/// then oldest download first).
pub fn list_unused_queue(
    conn: &Connection,
    app_data_dir: &Path,
    filter: &PhotoFilter,
) -> CoreResult<Vec<PhotoItem>> {
    let (clause, values) = filter_clause(filter);
    let sql = format!(
        "SELECT {PHOTO_ITEM_COLUMNS} FROM photos_cache
         WHERE {UNUSED_PREDICATE}{clause}
         ORDER BY COALESCE(shuffle_order, 2147483647) ASC, downloaded_at ASC, id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let items = stmt
        .query_map(params_from_iter(values), |r| {
            photo_item_from_row(r, app_data_dir)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(items)
}

/// Favorites belong to the local collection regardless of the active rotation filter,
/// but a blacklisted photo never lists (mirroring the Favorites rotation pool: a
/// backup/pending-favorite restore can re-mark a blacklisted row favorite+present).
pub fn list_favorite_photos(conn: &Connection, app_data_dir: &Path) -> CoreResult<Vec<PhotoItem>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {PHOTO_ITEM_COLUMNS} FROM photos_cache WHERE file_present = 1 AND is_favorite = 1
         AND id NOT IN (SELECT photo_id FROM photos_blacklist)
         ORDER BY last_shown_at DESC, downloaded_at DESC, id"
    ))?;
    let photos = stmt
        .query_map([], |r| photo_item_from_row(r, app_data_dir))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(photos)
}

/// A derived thumbnail stays beside its cached original and follows the same eviction rules.
pub fn photo_preview_path(path: &Path) -> PathBuf {
    path.with_extension("preview-v1.jpg")
}

/// A secured replacement kept beside its cached final (`{id}.jpg.kept`, see the
/// photo-api queue): it holds real bytes on disk, so eviction/clear-cache/blacklist
/// removal of the final must take it too, or it would squat outside every budget
/// and sweep forever.
pub fn photo_kept_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".kept");
    PathBuf::from(os)
}

/// Removes a cached photo's final file and every sibling (see
/// [`try_remove_cached_photo_files`]). Surfaces the result: `true` only
/// when the final and every sibling are actually gone, so callers that
/// already flipped `file_present` can restore the row on `false`
/// instead of silently orphaning surviving bytes.
pub fn remove_cached_photo_files(path: &Path) -> bool {
    try_remove_cached_photo_files(path)
}

/// All kept-replacement siblings of a cached final file: the canonical
/// `{id}.jpg.kept` plus every `{id}.jpg.kept-<pid>-<n>` alternate (see the
/// photo-api queue's `secure_kept_copy`: alternates exist when the canonical
/// kept slot could not be cleared/renamed onto, e.g. a locked prior kept file
/// on Windows). Removal/eviction credit must take alternates too, or they
/// squat outside every budget. The canonical path is always included (removal
/// of a missing file is a no-op); alternates are discovered by scanning the
/// final file's directory for the `{filename}.kept-` prefix.
pub fn photo_kept_sibling_paths(path: &Path) -> Vec<PathBuf> {
    let mut out = vec![photo_kept_path(path)];
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return out;
    };
    let prefix = format!("{file_name}.kept-");
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut alternates: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(prefix.as_str()))
            })
            .map(|e| e.path())
            .collect();
        alternates.sort();
        out.extend(alternates);
    }
    out
}

/// Fingerprint sidecar of a photo preview (`{preview}.fp`, written by the
/// preview generator in the Tauri layer): it sits beside the preview and
/// must go with it, or it squats as an orphan no row accounts for.
pub fn photo_preview_fingerprint_path(path: &Path) -> PathBuf {
    let preview = photo_preview_path(path);
    let mut os = preview.as_os_str().to_owned();
    os.push(".fp");
    PathBuf::from(os)
}

/// Removes the final file, its preview (and the preview's `.fp` fingerprint
/// sidecar) and every kept sibling (canonical and `<pid>-<n>` alternates).
/// Returns `true` only when the final file *and* every sibling are actually
/// gone afterwards (a locked final on Windows survives `remove_file`, so
/// callers must not mark the row evicted on `false`; a surviving
/// preview/kept sibling likewise surfaces as `false` instead of a silent
/// success that would strand its bytes outside every budget).
pub fn try_remove_cached_photo_files(path: &Path) -> bool {
    let _ = std::fs::remove_file(path);
    // Only once the final file is actually gone may its preview/kept
    // siblings go: if the final removal failed (locked on Windows), the
    // siblings may be the photo's only surviving copies.
    if path.exists() {
        return false;
    }
    let mut siblings = vec![
        photo_preview_path(path),
        photo_preview_fingerprint_path(path),
    ];
    siblings.extend(photo_kept_sibling_paths(path));
    for sibling in &siblings {
        let _ = std::fs::remove_file(sibling);
    }
    !siblings.iter().any(|sibling| sibling.exists())
}

/// The canonical photos cache root (`<app_data_dir>/wallpapers/photos`)
/// for eviction confinement, computed without letting a swapped-in
/// symlink component below the app-data anchor redefine it (mirrors the
/// Tauri layer's `canonical_root_no_follow`): the anchor is canonicalized,
/// then each remaining component must be a real directory, not a link.
fn canonical_photos_root(app_data_dir: &Path) -> Option<PathBuf> {
    let mut current = std::fs::canonicalize(app_data_dir).ok()?;
    for component in ["wallpapers", "photos"] {
        let next = current.join(component);
        let metadata = std::fs::symlink_metadata(&next).ok()?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return None;
        }
        current = next;
    }
    Some(current)
}

/// Whether `path` may be deleted as a cached photo by an evictor: a direct
/// child of the canonical cache root (mirrors the command layer's
/// `confined_photo_delete`). A stored `file_path` that escapes the root
/// (`../` rel paths, an absolute path, a swapped-in symlink) must never be
/// deleted on the strength of the DB row alone — evictors treat `false`
/// exactly like a removal failure (row kept/restored, id excluded and
/// retried on a later pass).
fn is_confined_cached_photo_path(path: &Path, app_data_dir: &Path) -> bool {
    let Some(canon) = std::fs::canonicalize(path).ok() else {
        return false;
    };
    let Some(root) = canonical_photos_root(app_data_dir) else {
        return false;
    };
    canon.parent() == Some(root.as_path())
}

/// Confinement for a MISSING final file (canonicalize fails): the
/// canonical parent directory must be exactly the canonical photos
/// root and the path must carry a plain filename, so the derived
/// preview/`.fp`/`.kept` siblings (same parent, names derived from
/// that filename) are confined to the cache root even though the
/// final file itself is gone.
fn is_confined_missing_cached_photo_path(path: &Path, app_data_dir: &Path) -> bool {
    // Existence check first (mirrors the command layer's
    // `confined_photo_delete`): an EXISTING final — even a dangling
    // symlink whose target escapes the root, which `canonicalize`
    // would resolve outside while its parent stays the root — is not
    // "missing", and must not pass on the parent-canonical gate alone.
    // `symlink_metadata` sees dangling links `exists()` would miss.
    if std::fs::symlink_metadata(path).is_ok() {
        return false;
    }
    let Some(root) = canonical_photos_root(app_data_dir) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    if path
        .file_name()
        .is_none_or(|n| n.is_empty() || n == ".." || n == ".")
    {
        return false;
    }
    std::fs::canonicalize(parent).is_ok_and(|canon| canon == root)
}

/// [`try_remove_cached_photo_files`] behind the cache-root confinement
/// gate: unconfined paths are skipped (reported as a failed removal, so
/// the evictors' existing failure handling keeps/excludes the row without
/// marking it evicted over a file that still exists). A missing final
/// file still clears its confined siblings (parent-canonicalized gate
/// above) and reports success when they are gone, so sidecar bytes are
/// not stranded outside every budget forever.
fn try_remove_confined_cached_photo_files(path: &Path, app_data_dir: &Path) -> bool {
    is_evictable_confined_cached_photo_path(path, app_data_dir)
        && try_remove_cached_photo_files(path)
}

/// The deletion gate's confinement predicate, shared with the eviction
/// budget totals: a row whose path escapes the cache root can never be
/// freed by eviction (the gate above skips it), so its bytes must not
/// count toward the budget the planner tries to free — counting them
/// made the planner evict confined candidates to cover bytes that
/// freeing them could never reclaim.
fn is_evictable_confined_cached_photo_path(path: &Path, app_data_dir: &Path) -> bool {
    is_confined_cached_photo_path(path, app_data_dir)
        || is_confined_missing_cached_photo_path(path, app_data_dir)
}

/// Total bytes of derived preview sidecars (`*.preview-v1.jpg` plus the
/// `.fp` fingerprint beside it) belonging
/// to *non-favorite, present* cache rows, counted toward the cache budget
/// like kept replacements: they are real disk bytes the DB rows never
/// account for, and eviction (`try_remove_cached_photo_files`) deletes them
/// alongside every final file it frees, so both the budget total and the
/// per-eviction credit must include them or previews permanently squat
/// outside the budget. Favorites' previews and orphan previews (no cache
/// row) are deliberately excluded: eviction can never free or credit them
/// (favorites are never chosen, orphans have no candidate row), so counting
/// them inflated `bytes_to_free` and evicted extra photos for room that
/// freeing a candidate could never reclaim. The row set matches
/// [`evictable_cache_bytes`]' basis. (A sidecar surviving a partially-failed
/// eviction in the *same* evictor call is carried into that call's re-plans
/// explicitly — see `unfreed_sibling_bytes` in
/// `plan_cache_eviction_excluding` — rather than by counting rows already
/// marked evicted here, whose long-orphaned sidecars eviction can no longer
/// free.)
/// The blacklisted photo ids, loaded once per eviction plan: blacklisted
/// rows are excluded from every eviction total — their final/preview/
/// kept bytes can never be freed by eviction (the deletion gate refuses
/// them), so counting them inflated `bytes_to_free` and evicted extra
/// healthy photos to cover bytes no eviction could reclaim.
fn blacklist_id_set(conn: &Connection) -> CoreResult<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT photo_id FROM photos_blacklist")?;
    let ids = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids.into_iter().collect())
}

fn preview_files_bytes(conn: &Connection, app_data_dir: &Path) -> CoreResult<u64> {
    let blacklisted = blacklist_id_set(conn)?;
    let mut stmt = conn.prepare(
        "SELECT id, file_path FROM photos_cache WHERE file_present = 1 AND is_favorite = 0",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut total = 0u64;
    for (id, rel_path) in rows {
        if blacklisted.contains(&id) {
            continue;
        }
        let full = app_data_dir.join(rel_path);
        // Unconfined rows can never be freed by eviction (see
        // `is_evictable_confined_cached_photo_path`): exclude their
        // preview bytes from the budget total.
        if !is_evictable_confined_cached_photo_path(&full, app_data_dir) {
            continue;
        }
        total = total.saturating_add(preview_sidecar_bytes(&full));
    }
    Ok(total)
}

/// Bytes of a final file's derived sidecars that eviction deletes with
/// it: the preview thumbnail plus its `.fp` fingerprint sidecar. Both
/// hold real disk bytes no DB row accounts for, so the budget total and
/// the per-eviction credit must include both or they squat outside the
/// budget (the `.fp` is small but permanent).
fn preview_sidecar_bytes(full_path: &Path) -> u64 {
    // `symlink_metadata` (non-following): eviction unlinks the sidecar
    // entry itself, so a sidecar symlinked to a large external file
    // frees only the link, not its target's bytes — following it would
    // credit phantom bytes against the cache budget.
    std::fs::symlink_metadata(photo_preview_path(full_path))
        .map(|m| m.len())
        .unwrap_or(0)
        .saturating_add(
            std::fs::symlink_metadata(photo_preview_fingerprint_path(full_path))
                .map(|m| m.len())
                .unwrap_or(0),
        )
}

/// Kept-replacement bytes per final file for `rel_paths`, from a single
/// scan of each distinct parent directory (not one `read_dir` per row):
/// every `{final}.kept` / `{final}.kept-<pid>-<n>` entry found in that scan
/// is credited to its final file by name prefix. Missing directories or
/// files contribute 0, matching the per-row metadata fallback.
fn kept_bytes_for_paths(rel_paths: &[String], app_data_dir: &Path) -> HashMap<PathBuf, u64> {
    // Group final files by parent directory, then scan each directory once
    // into a `{final file name} -> kept bytes` map.
    let mut by_dir: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for rel_path in rel_paths {
        let full = app_data_dir.join(rel_path);
        let dir = full
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        by_dir.entry(dir).or_default().push(full);
    }
    let mut out: HashMap<PathBuf, u64> = HashMap::new();
    for (dir, finals) in by_dir {
        // Match entries by known final-file name prefix (mirroring
        // `surviving_sibling_bytes`): an entry is credited to a final
        // file only when its name is exactly `{final}.kept` or starts
        // with `{final}.kept-`. Splitting at the first `.kept` in the
        // entry name mis-credited/missed finals whose own names contain
        // `.kept` (e.g. final `a.kept.jpg`, entry `a.kept.jpg.kept`).
        // The longest matching final name wins when one final's name
        // prefixes another's kept entry.
        let final_names: Vec<String> = finals
            .iter()
            .filter_map(|full| {
                full.file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
            })
            .collect();
        let mut kept_by_final_name: HashMap<String, u64> = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                let matched = final_names
                    .iter()
                    .filter(|final_name| {
                        name.strip_prefix(final_name.as_str())
                            .is_some_and(|suffix| suffix == ".kept" || suffix.starts_with(".kept-"))
                    })
                    .max_by_key(|final_name| final_name.len());
                let Some(final_name) = matched else {
                    continue;
                };
                let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                let total = kept_by_final_name.entry(final_name.clone()).or_insert(0);
                *total = total.saturating_add(len);
            }
        }
        for full in finals {
            let kept = full
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|name| kept_by_final_name.get(name))
                .copied()
                .unwrap_or(0);
            out.insert(full, kept);
        }
    }
    out
}

/// Per-final-file bytes of kept replacements (`*.jpg.kept` /
/// `*.jpg.kept-*`) for *non-favorite, present* cache rows, counted toward
/// the cache budget like previews: they are real disk bytes the DB rows
/// never account for,
/// and eviction (`try_remove_cached_photo_files`) deletes them alongside
/// every final file it frees, crediting them per candidate — so both the
/// budget total and the credit must include only rows eviction can choose.
/// Scanning the directory instead also counted favorites' kept copies and
/// orphans / `file_present = 0` rows' kept copies, which eviction can never
/// free or credit, inflating `bytes_to_free`. The row set matches
/// [`evictable_cache_bytes`]' basis (and [`preview_files_bytes`]).
fn kept_bytes_by_path(conn: &Connection, app_data_dir: &Path) -> CoreResult<HashMap<PathBuf, u64>> {
    let blacklisted = blacklist_id_set(conn)?;
    let mut stmt = conn.prepare(
        "SELECT id, file_path FROM photos_cache WHERE file_present = 1 AND is_favorite = 0",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    // Unconfined rows can never be freed by eviction: exclude their kept
    // bytes from the budget total (same predicate as the deletion gate).
    // Blacklisted rows are excluded too (see `blacklist_id_set`).
    let paths: Vec<String> = rows
        .into_iter()
        .filter(|(id, rel_path)| {
            !blacklisted.contains(id)
                && is_evictable_confined_cached_photo_path(
                    &app_data_dir.join(rel_path),
                    app_data_dir,
                )
        })
        .map(|(_, rel_path)| rel_path)
        .collect();
    Ok(kept_bytes_for_paths(&paths, app_data_dir))
}

/// Bytes of a final file's sidecars (preview + fingerprint + every kept
/// replacement) still on disk *right now*. Used after a removal that deleted
/// the final file but left a sibling behind: the row is marked evicted, so
/// the sibling drops out of the `file_present = 1` budget totals on the next
/// plan even though its bytes were credited but never freed (phantom-freed).
/// The evictors carry this amount into their re-plans for the rest of the
/// call so later candidates are selected to cover the still-occupied bytes.
fn surviving_sibling_bytes(full_path: &Path) -> u64 {
    let mut total = preview_sidecar_bytes(full_path);
    let (Some(parent), Some(final_name)) = (
        full_path.parent().filter(|p| !p.as_os_str().is_empty()),
        full_path.file_name().and_then(|n| n.to_str()),
    ) else {
        return total;
    };
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(rest) = name.strip_prefix(final_name) else {
                continue;
            };
            if rest == ".kept" || rest.starts_with(".kept-") {
                total = total.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
            }
        }
    }
    total
}

// ---------------------------------------------------------------------------------------------
// Queue writes
// ---------------------------------------------------------------------------------------------

/// Tolerant pending-favorites read shared by the restore, upsert and
/// blacklist paths: returns the salvaged id list plus whether the blob
/// may be overwritten (`false` only when the stored value cannot be
/// salvaged at all, in which case the raw string must be preserved
/// untouched rather than replaced). A strict `Vec<String>` parse is
/// tried first; a JSON-array blob with mixed entry types salvages its
/// string ids (the restore path's long-standing behaviour, now applied
/// consistently — the strict `get_setting` read silently dropped every
/// pending id in such a blob at upsert/blacklist time). A missing blob
/// is an empty list that may be overwritten.
/// Sanitizes salvaged pending-favorite ids: trimmed, empty/control/
/// overlong dropped, deduped (first occurrence wins), capped at
/// [`MAX_PENDING_FAVORITES`]. Verbatim junk (`" id "`, duplicates) read
/// back untouched never matched the exact-id consume/purge lookups and
/// crowded the cap ahead of real pendings.
fn sanitize_pending_favorite_ids(ids: Vec<String>) -> Vec<String> {
    const MAX_PENDING_FAVORITE_ID_CHARS: usize = 256;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for raw in ids {
        let id = raw.trim();
        if id.is_empty()
            || id.chars().count() > MAX_PENDING_FAVORITE_ID_CHARS
            || id.chars().any(char::is_control)
            || !seen.insert(id.to_string())
        {
            continue;
        }
        out.push(id.to_string());
        if out.len() >= MAX_PENDING_FAVORITES {
            break;
        }
    }
    out
}

fn pending_favorites_salvaged(conn: &Connection) -> CoreResult<(Vec<String>, bool)> {
    let raw_pending: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            params![SETTING_PENDING_FAVORITES],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match &raw_pending {
        None => (Vec::new(), true),
        Some(raw) => match serde_json::from_str::<Vec<String>>(raw) {
            Ok(v) => (sanitize_pending_favorite_ids(v), true),
            Err(_) => match serde_json::from_str::<serde_json::Value>(raw) {
                Ok(serde_json::Value::Array(items)) => (
                    sanitize_pending_favorite_ids(
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(String::from))
                            .collect(),
                    ),
                    true,
                ),
                _ => (Vec::new(), false),
            },
        },
    })
}

/// The canonical spelling of an album slug for STORAGE writes
/// (`parse_album_slug`: URL/case/padding-normalized), or the verbatim
/// slug when it does not parse (legacy rows, the empty slug of a
/// non-album photo) — storage must converge on the canonical form so
/// exact-match album filters and deck/cache joins stop splitting one
/// album across spellings (`" Album-X "` / URL spellings / upper case
/// all store as `album-x`).
fn canonical_album_slug_for_storage(album_slug: &str) -> String {
    parse_album_slug(album_slug).unwrap_or_else(|| album_slug.to_string())
}

/// Inserts a freshly downloaded photo into the unused queue (`last_shown_at = NULL`) and
/// refreshes all metadata when the id already exists.
pub fn upsert_cached_photo(conn: &Connection, photo: &NewCachedPhoto) -> CoreResult<()> {
    // Store the canonical album slug (see `canonical_album_slug_for_storage`).
    let album_slug = canonical_album_slug_for_storage(&photo.album_slug);
    // One transaction for the row upsert plus the pending-favorite consume below: separate
    // autocommits could lose the favorite if the second write failed after the first landed.
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO photos_cache (
            id, file_path, file_present, album_slug, album_url,
            featured, fallback_used, width, height, orientation,
            bytes, is_favorite, downloaded_at, last_shown_at, shown_count
        ) VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, ?11, NULL, 0)
        ON CONFLICT(id) DO UPDATE SET
            file_path = excluded.file_path,
            file_present = 1,
            album_slug = excluded.album_slug,
            album_url = excluded.album_url,
            featured = excluded.featured,
            fallback_used = excluded.fallback_used,
            width = excluded.width,
            height = excluded.height,
            orientation = excluded.orientation,
            bytes = excluded.bytes,
            downloaded_at = excluded.downloaded_at,
            last_shown_at = NULL",
        params![
            photo.id,
            photo.rel_path,
            album_slug,
            photo.album_url,
            i32::from(photo.featured),
            i32::from(photo.fallback_used),
            photo.width,
            photo.height,
            photo.orientation().as_str(),
            photo.bytes as i64,
            photo.downloaded_at,
        ],
    )?;
    let (mut pending, pending_overwrite_ok) = pending_favorites_salvaged(&tx)?;
    if pending.iter().any(|id| *id == photo.id) {
        // A blacklist landing since the pending favorite was recorded
        // wins over the consume: never favorite a blacklisted row (the
        // row above just (re)inserted it present). The pending id is
        // still consumed so it cannot linger and fire on a later
        // download either.
        let blacklisted: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM photos_blacklist WHERE photo_id = ?1)",
            params![photo.id],
            |r| r.get(0),
        )?;
        if !blacklisted {
            set_favorite(&tx, &photo.id, true)?;
        }
        // Purge *every* occurrence (a legacy verbatim blob could carry
        // duplicates the sanitized read now dedupes, but a consume must
        // never leave a twin behind to fire again).
        while let Some(at) = pending.iter().position(|id| *id == photo.id) {
            pending.swap_remove(at);
        }
        if pending_overwrite_ok {
            set_setting(&tx, SETTING_PENDING_FAVORITES, &pending)?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Marks `photo_id` a favorite (backup restore). A photo that is not downloaded on this
/// machine yet becomes a favorite when it is.
pub fn restore_favorite(conn: &Connection, photo_id: &str) -> CoreResult<()> {
    restore_favorites(conn, std::slice::from_ref(&photo_id.to_string()))
}

/// Bulk form of [`restore_favorite`]: backup imports restore many favorites at once, so the
/// pending-favorites list is read and written once for the whole batch (one transaction)
/// instead of rewriting the whole JSON blob per photo.
pub fn restore_favorites(conn: &Connection, photo_ids: &[String]) -> CoreResult<()> {
    if photo_ids.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    // Distinguish a missing pending blob (empty list) from an
    // undecodable one: `get_setting` maps both to `None`, and pushing a
    // new id onto the empty fallback and writing it back would silently
    // discard every id already recorded in an undecodable blob. Salvage
    // string ids from a JSON-array blob via a tolerant parse; when the
    // blob cannot be salvaged at all, preserve the raw string untouched
    // (no overwrite this call) instead of replacing it.
    let (mut pending, pending_overwrite_ok) = pending_favorites_salvaged(&tx)?;
    let mut pending_dirty = false;
    for photo_id in photo_ids {
        // Use the trimmed id for EVERYTHING (blacklist probe, pending
        // purge, cache update): pending ids are stored sanitized
        // (trimmed), so an untrimmed `photo_id` missed the blacklist row
        // and the pending twin while only the new-pending path trimmed.
        let trimmed_id = photo_id.trim();
        // A blacklisted photo stays unfavorited (and never pending): a
        // backup restore naming it must not resurrect it as a favorite.
        let blacklisted: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM photos_blacklist WHERE photo_id = ?1)",
            params![trimmed_id],
            |r| r.get(0),
        )?;
        if blacklisted {
            // Purge any pending id recorded before the blacklist landed:
            // leaving it would let a later download consume it into a
            // favorite (the upsert recheck is the backstop, not the
            // primary cleanup).
            while let Some(at) = pending.iter().position(|id| id == trimmed_id) {
                pending.swap_remove(at);
                pending_dirty = true;
            }
            continue;
        }
        let updated = tx.execute(
            "UPDATE photos_cache SET is_favorite = 1 WHERE id = ?1",
            params![trimmed_id],
        )?;
        if updated > 0 {
            // The favorite landed on the cached row, so any pending
            // twin for this id is consumed: leaving it would let a
            // later download re-fire it (and resurrect the favorite
            // after a later explicit unfavorite, whose own purge can
            // only remove what is still recorded here).
            while let Some(at) = pending.iter().position(|id| id.trim() == trimmed_id) {
                pending.swap_remove(at);
                pending_dirty = true;
            }
        }
        // Store the sanitized spelling (trimmed; junk ids skipped) so
        // the writeback round-trips through the same rules the reader
        // applies in `sanitize_pending_favorite_ids`.
        let pending_id = trimmed_id;
        if updated == 0
            && !pending_id.is_empty()
            && pending_id.chars().count() <= 256
            && !pending_id.chars().any(char::is_control)
            && !pending.iter().any(|id| id == pending_id)
            && pending.len() < MAX_PENDING_FAVORITES
        {
            pending.push(pending_id.to_string());
            pending_dirty = true;
        }
    }
    if pending_dirty && pending_overwrite_ok {
        set_setting(&tx, SETTING_PENDING_FAVORITES, &pending)?;
    }
    tx.commit()?;
    Ok(())
}

/// Step 2: call ONLY AFTER the wallpaper change / GPU transition succeeded on the desktop.
/// Marks the cache row shown and upserts the persistent history row in one transaction.
pub fn mark_photo_shown(conn: &mut Connection, photo_id: &str) -> CoreResult<()> {
    let tx = conn.transaction()?;
    mark_photo_shown_in_transaction(&tx, photo_id)?;
    tx.commit()?;
    Ok(())
}

pub fn mark_photo_shown_in_transaction(
    tx: &rusqlite::Transaction<'_>,
    photo_id: &str,
) -> CoreResult<()> {
    let ts = now_ms();
    let meta: Option<(String, i64, String)> = tx
        .query_row(
            "SELECT album_slug, featured, orientation FROM photos_cache WHERE id = ?1",
            params![photo_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((album_slug, featured, orientation)) = meta {
        tx.execute(
            "UPDATE photos_cache
             SET last_shown_at = ?1, shown_count = shown_count + 1
             WHERE id = ?2",
            params![ts, photo_id],
        )?;
        tx.execute(
            "INSERT INTO photos_history
                (photo_id, album_slug, featured, orientation, first_shown_at, last_shown_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(photo_id) DO UPDATE SET
                last_shown_at = excluded.last_shown_at,
                album_slug = excluded.album_slug,
                featured = excluded.featured,
                orientation = excluded.orientation",
            params![photo_id, album_slug, featured, orientation, ts],
        )?;
    }
    Ok(())
}

/// Checks API metadata against local state BEFORE the image is downloaded.
///
/// Order: blacklist, orientation (only when both dimensions are known), unused queue (also
/// counts photos currently on screen), persistent history. The orientation
/// check uses the *effective* cached dimensions (`photos_cache` width/height,
/// which hold the EXIF-rotated display dimensions once the file was
/// inspected) when a cache row exists, falling back to the API dimensions
/// otherwise (or when the cached dimensions are zero): raw API dimensions
/// would misclassify an EXIF-rotated photo's orientation.
pub fn classify_candidate(
    conn: &Connection,
    photo_id: &str,
    width: Option<u32>,
    height: Option<u32>,
    required_orientation: Option<&str>,
    currently_displayed_ids: &[String],
) -> CoreResult<CandidateStatus> {
    let exists = |sql: &str| -> CoreResult<bool> {
        Ok(conn
            .query_row(sql, params![photo_id], |_| Ok(true))
            .optional()?
            .unwrap_or(false))
    };

    if exists("SELECT 1 FROM photos_blacklist WHERE photo_id = ?1")? {
        return Ok(CandidateStatus::Blacklisted);
    }
    // Canonicalize through `PhotoFilter::orientation()` semantics (any
    // value other than "portrait" is landscape, matching the SQL filter
    // clause): comparing the raw string against `Orientation::as_str()`
    // made every non-canonical spelling (e.g. a garbage settings value)
    // mismatch every photo, while the queue SQL treats it as landscape.
    let required_orientation = required_orientation.map(|required| {
        PhotoFilter {
            required_orientation: Some(required.to_string()),
            ..PhotoFilter::default()
        }
        .orientation()
        // `orientation()` maps every `Some(_)` to `Some(..)` (non-"portrait"
        // is landscape); the fallback matches that semantics instead of
        // panicking on a garbage stored orientation string.
        .unwrap_or(Orientation::Landscape)
    });
    if let Some(required) = required_orientation {
        let cached_dims: Option<(i64, i64)> = conn
            .query_row(
                "SELECT width, height FROM photos_cache WHERE id = ?1",
                params![photo_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let dims = cached_dims
            .and_then(|(w, h)| {
                if w > 0 && h > 0 {
                    Some((w as u32, h as u32))
                } else {
                    None
                }
            })
            // Zero API dimensions are UNKNOWN, exactly like the cached
            // branch above (which requires w/h > 0): (0, 4000) must not
            // read as a known portrait orientation.
            .or(match (width, height) {
                (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
                _ => None,
            });
        if let Some((w, h)) = dims {
            if Orientation::from_dimensions(w, h) != required {
                return Ok(CandidateStatus::OrientationMismatch);
            }
        }
    }
    // A photo on screen is treated like a queued one so its history row cannot trigger an
    // exhaustion reset.
    if exists(
        "SELECT 1 FROM photos_cache WHERE id = ?1 AND file_present = 1
         AND id NOT IN (SELECT photo_id FROM photos_history)",
    )? || currently_displayed_ids.iter().any(|d| d == photo_id)
    {
        return Ok(CandidateStatus::AlreadyInUnusedQueue);
    }
    if exists("SELECT 1 FROM photos_history WHERE photo_id = ?1")? {
        return Ok(CandidateStatus::AlreadyInHistory);
    }
    Ok(CandidateStatus::UniqueAndUnseen)
}

/// Step 4: resets shown history for an exhausted album/filter (preserving on-screen ids),
/// reshuffles the deck and cached files into a fresh random order for the new pass, and returns
/// the number of cache rows returned to the unused queue.
pub fn reset_exhausted_filter_history(
    conn: &mut Connection,
    filter: &PhotoFilter,
    currently_displayed_ids: &[String],
) -> CoreResult<usize> {
    let tx = conn.transaction()?;
    // Re-derive the filter columns from the cache row at reset time, not from
    // the `photos_history` snapshot taken when the photo was shown: cache
    // metadata can change after the snapshot (`upsert_cached_photo`,
    // `refresh_cached_photo_metadata`), so a snapshot-column delete would
    // miss rows the cache now matches (never requeued) and sweep rows the
    // cache no longer matches. History rows with no cache row anymore fall
    // back to their snapshot columns.
    let (cache_clause, cache_values) = filter_clause_for(filter, "photos_cache.");
    let (hist_clause, hist_values) = filter_clause_for(filter, "photos_history.");

    // Union the caller's on-screen ids with the photos *currently assigned*
    // in `monitor_assignments`, read inside this transaction: the caller's
    // snapshot can be stale (or miss an assignment made through another
    // path), and deleting the history row of a photo that is on screen
    // would immediately requeue it underneath its own display.
    let mut displayed_ids: Vec<String> = currently_displayed_ids.to_vec();
    {
        let mut stmt = tx.prepare(
            "SELECT current_photo_id FROM monitor_assignments \
             WHERE current_photo_id IS NOT NULL",
        )?;
        let assigned = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for id in assigned {
            if !displayed_ids.contains(&id) {
                displayed_ids.push(id);
            }
        }
    }
    let (hist_excl, hist_excl_values) = exclusion_clause("photo_id", &displayed_ids);
    let mut delete_values = hist_excl_values;
    delete_values.extend(cache_values);
    delete_values.extend(hist_values);
    tx.execute(
        &format!(
            "DELETE FROM photos_history WHERE 1=1{hist_excl} AND (\
               EXISTS (SELECT 1 FROM photos_cache \
                       WHERE photos_cache.id = photos_history.photo_id{cache_clause}) \
               OR (NOT EXISTS (SELECT 1 FROM photos_cache \
                                WHERE photos_cache.id = photos_history.photo_id) \
                   AND 1=1{hist_clause}))"
        ),
        params_from_iter(delete_values),
    )?;

    // Reshuffle the photo_deck for this filter (when present) and assign fresh shuffled orders
    // to re-queued cached photos so the new pass runs in a fresh random order without repeats.
    let deck_key = filter.deck_key();
    let mut deck_ids: Vec<String> = {
        let mut stmt = tx.prepare("SELECT photo_id FROM photo_deck WHERE filter_key = ?1")?;
        let rows = stmt
            .query_map(params![&deck_key], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    let mut rng = rand::thread_rng();
    let mut assigned_deck_ids = HashSet::with_capacity(deck_ids.len());
    if !deck_ids.is_empty() {
        // The new pass starts with the photos still on disk (each group in a fresh random
        // order): they cost no download, so photos that were evicted are only downloaded again
        // once the cached ones have all been shown, and only as the daily budget allows.
        let on_disk: HashSet<String> = {
            let mut stmt = tx.prepare("SELECT id FROM photos_cache WHERE file_present = 1")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<HashSet<_>, _>>()?;
            rows
        };
        deck_ids.shuffle(&mut rng);
        deck_ids.sort_by_key(|id| !on_disk.contains(id));
        for (idx, id) in deck_ids.iter().enumerate() {
            let order = idx as i64;
            tx.execute(
                "UPDATE photo_deck SET sort_order = ?1 WHERE filter_key = ?2 AND photo_id = ?3",
                params![order, &deck_key, id],
            )?;
            tx.execute(
                "UPDATE photos_cache SET shuffle_order = ?1 WHERE id = ?2",
                params![order, id],
            )?;
            assigned_deck_ids.insert(id.clone());
        }
    }

    let (unused_sql, unused_values) = filter_clause(filter);
    let cached_ids: Vec<String> = {
        let mut stmt = tx.prepare(&format!(
            "SELECT id FROM photos_cache WHERE {UNUSED_PREDICATE}{unused_sql}"
        ))?;
        let rows = stmt
            .query_map(params_from_iter(unused_values.iter()), |r| {
                r.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    let mut extra_cached: Vec<String> = cached_ids
        .iter()
        .filter(|id| !assigned_deck_ids.contains(*id))
        .cloned()
        .collect();
    if !extra_cached.is_empty() {
        extra_cached.shuffle(&mut rng);
        let base = deck_ids.len() as i64;
        for (idx, id) in extra_cached.iter().enumerate() {
            tx.execute(
                "UPDATE photos_cache SET shuffle_order = ?1 WHERE id = ?2",
                params![base + idx as i64, id],
            )?;
        }
    }

    let requeued = cached_ids.len();
    tx.commit()?;
    Ok(requeued)
}

// ---------------------------------------------------------------------------------------------
// Photo deck (full-pool shuffle-without-replacement from GET /v1/photos)
// ---------------------------------------------------------------------------------------------

/// When `filter_key`'s deck was last refreshed from `GET /v1/photos` (epoch ms), if ever.
pub fn photo_deck_refreshed_at(conn: &Connection, filter_key: &str) -> CoreResult<Option<i64>> {
    let ts: Option<i64> = conn
        .query_row(
            "SELECT refreshed_at FROM photo_deck_meta WHERE filter_key = ?1",
            params![filter_key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(ts)
}

/// Number of entries currently stored in `photo_deck` for `filter_key`.
pub fn photo_deck_count(conn: &Connection, filter_key: &str) -> CoreResult<usize> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM photo_deck WHERE filter_key = ?1",
        params![filter_key],
        |r| r.get(0),
    )?;
    Ok(n.max(0) as usize)
}

/// Drops the decks of `filter`'s photo pool fetched at other width tiers (or without one), after
/// the deck for `filter.deck_key()` was synced: the displays changed and those image links are
/// no longer used. Shown history and cached files are keyed by photo id and stay.
pub fn prune_other_width_decks(conn: &Connection, filter: &PhotoFilter) -> CoreResult<usize> {
    let pool = filter.pool_key();
    let keep = filter.deck_key();
    // Pool keys hold only `f=`, `a=`, digits, lower-case letters, `-`, `,` and `;`, so `LIKE`
    // has no wildcard to escape.
    let pattern = format!("{pool};w=%");
    let tx = conn.unchecked_transaction()?;
    let removed = tx.execute(
        "DELETE FROM photo_deck WHERE (filter_key = ?1 OR filter_key LIKE ?2) AND filter_key <> ?3",
        params![pool, pattern, keep],
    )?;
    tx.execute(
        "DELETE FROM photo_deck_meta WHERE (filter_key = ?1 OR filter_key LIKE ?2) AND filter_key <> ?3",
        params![pool, pattern, keep],
    )?;
    tx.commit()?;
    Ok(removed)
}

/// Marks `filter_key`'s deck as stale so the next refill refreshes fresh URLs from `GET /v1/photos`.
pub fn invalidate_photo_deck(conn: &Connection, filter_key: &str) -> CoreResult<()> {
    conn.execute(
        "DELETE FROM photo_deck_meta WHERE filter_key = ?1",
        params![filter_key],
    )?;
    Ok(())
}

/// Refreshes album/featured metadata of an already-cached photo from a fresh deck entry,
/// without touching its file, dimensions, or shown state.
pub fn refresh_cached_photo_metadata(
    conn: &Connection,
    photo_id: &str,
    album_slug: &str,
    album_url: &str,
    featured: bool,
) -> CoreResult<()> {
    // Canonicalize at the write (see `canonical_album_slug_for_storage`):
    // a refresh carrying a URL/upper-case/padded spelling must not
    // re-split the cached row's album from its canonical form.
    let album_slug = canonical_album_slug_for_storage(album_slug);
    conn.execute(
        "UPDATE photos_cache SET album_slug = ?1, album_url = ?2, featured = ?3 WHERE id = ?4",
        params![album_slug, album_url, i32::from(featured), photo_id],
    )?;
    Ok(())
}

/// Sets the playback order of a cached photo (used when downloading a photo from `photo_deck`).
pub fn set_cached_photo_shuffle_order(
    conn: &Connection,
    photo_id: &str,
    sort_order: i64,
) -> CoreResult<()> {
    conn.execute(
        "UPDATE photos_cache SET shuffle_order = ?1 WHERE id = ?2",
        params![sort_order, photo_id],
    )?;
    Ok(())
}

/// Persists EXIF-aware display dimensions back to `photo_deck` so mismatched photos are skipped
/// on future deck scans without re-downloading.
pub fn update_deck_photo_dimensions(
    conn: &Connection,
    photo_id: &str,
    width: u32,
    height: u32,
) -> CoreResult<()> {
    conn.execute(
        "UPDATE photo_deck SET width = ?1, height = ?2 WHERE photo_id = ?3",
        params![width, height, photo_id],
    )?;
    Ok(())
}

/// Synchronizes `photo_deck` for `filter_key` with the full list of entries from `GET /v1/photos`.
///
/// - Entries removed from the API are deleted from the deck.
/// - Existing entries keep their `sort_order` (updating URLs/metadata; preserving cached EXIF dimensions).
/// - Newly discovered entries are shuffled randomly into the deck (and if the deck was empty,
///   all entries receive a fresh Fisher-Yates shuffle).
pub fn sync_photo_deck(
    conn: &mut Connection,
    filter_key: &str,
    entries: &[DeckPhotoEntry],
    refreshed_at: i64,
) -> CoreResult<usize> {
    sync_photo_deck_inner(conn, filter_key, entries, Some(refreshed_at))
}

/// Partial form of [`sync_photo_deck`] for a rate-limited deck fetch: the
/// accumulated pages are MERGED (upserted) without deleting deck entries
/// the fetch never reached, and the deck is NOT stamped refreshed — the
/// completeness signal is the absent/stale `refreshed_at`, so the next
/// refill still refreshes. A complete sync on a later fetch reconciles
/// deletions and stamps freshness as usual.
pub fn sync_photo_deck_partial(
    conn: &mut Connection,
    filter_key: &str,
    entries: &[DeckPhotoEntry],
) -> CoreResult<usize> {
    sync_photo_deck_inner(conn, filter_key, entries, None)
}

fn sync_photo_deck_inner(
    conn: &mut Connection,
    filter_key: &str,
    entries: &[DeckPhotoEntry],
    refreshed_at: Option<i64>,
) -> CoreResult<usize> {
    let complete = refreshed_at.is_some();
    let tx = conn.transaction()?;

    let existing_orders: HashMap<String, i64> = {
        let mut stmt =
            tx.prepare("SELECT photo_id, sort_order FROM photo_deck WHERE filter_key = ?1")?;
        let rows = stmt
            .query_map(params![filter_key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().collect()
    };

    let cached_dims: HashMap<String, (u32, u32)> = {
        let mut stmt = tx
            .prepare("SELECT id, width, height FROM photos_cache WHERE width > 0 AND height > 0")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (to_u32(r.get(1)?), to_u32(r.get(2)?)),
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().collect()
    };

    // Deduplicate incoming entries by id while preserving deterministic first-seen metadata.
    let mut unique: Vec<&DeckPhotoEntry> = Vec::with_capacity(entries.len());
    let mut seen_ids: HashSet<&str> = HashSet::with_capacity(entries.len());
    for entry in entries {
        if seen_ids.insert(entry.id.as_str()) {
            unique.push(entry);
        }
    }

    // Drop deck entries that are no longer in the API pool. A partial
    // sync fetched only some pages: entries it never reached are not
    // "gone", so nothing is deleted (their rows keep their orders).
    if complete {
        for old_id in existing_orders.keys() {
            if !seen_ids.contains(old_id.as_str()) {
                tx.execute(
                    "DELETE FROM photo_deck WHERE filter_key = ?1 AND photo_id = ?2",
                    params![filter_key, old_id],
                )?;
            }
        }
    }

    // Build sort_order map: existing entries keep their order; new entries are shuffled in.
    let mut new_ids: Vec<&str> = unique
        .iter()
        .filter(|e| !existing_orders.contains_key(&e.id))
        .map(|e| e.id.as_str())
        .collect();
    let mut orders: HashMap<&str, i64> = HashMap::with_capacity(unique.len());
    let mut rng = rand::thread_rng();

    if existing_orders.is_empty() {
        new_ids.shuffle(&mut rng);
        for (idx, id) in new_ids.iter().enumerate() {
            orders.insert(*id, idx as i64);
        }
    } else if !complete {
        // Partial merge: fetched entries keep their existing orders and
        // the un-fetched tail keeps its rows untouched, so new photos
        // append after the current maximum order (shuffled among
        // themselves) instead of being mixed into slots the tail owns.
        for entry in &unique {
            if let Some(&ord) = existing_orders.get(&entry.id) {
                orders.insert(entry.id.as_str(), ord);
            }
        }
        let base = existing_orders.values().max().map(|m| m + 1).unwrap_or(0);
        new_ids.shuffle(&mut rng);
        for (idx, id) in new_ids.iter().enumerate() {
            orders.insert(*id, base + idx as i64);
        }
    } else {
        for entry in &unique {
            if let Some(&ord) = existing_orders.get(&entry.id) {
                orders.insert(entry.id.as_str(), ord);
            }
        }
        if !new_ids.is_empty() {
            // Mix newly added photos randomly among all remaining unshown photos in the deck.
            let shown: HashSet<String> = {
                let mut stmt = tx.prepare("SELECT photo_id FROM photos_history")?;
                let rows: HashSet<String> = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?
                    .into_iter()
                    .collect();
                rows
            };
            let mut unshown_existing: Vec<(&str, i64)> = unique
                .iter()
                .filter_map(|e| {
                    existing_orders
                        .get(&e.id)
                        .filter(|_| !shown.contains(&e.id))
                        .map(|&ord| (e.id.as_str(), ord))
                })
                .collect();
            unshown_existing.sort_by_key(|(_, ord)| *ord);
            let mut pool_ids: Vec<&str> = unshown_existing
                .iter()
                .map(|(id, _)| *id)
                .chain(new_ids.iter().copied())
                .collect();
            pool_ids.shuffle(&mut rng);
            let max_shown = orders
                .iter()
                .filter(|(id, _)| shown.contains(**id))
                .map(|(_, &ord)| ord)
                .max()
                .unwrap_or(-1);
            let base = max_shown + 1;
            for (idx, id) in pool_ids.iter().enumerate() {
                orders.insert(*id, base + idx as i64);
            }
        }
    }

    for entry in &unique {
        // Canonical album slug for both writes below (deck row and the
        // cached-row refresh): an API spelling variant must not split
        // the deck entry from the cached row's album.
        let album_slug = canonical_album_slug_for_storage(&entry.album_slug);
        let (width, height) = cached_dims
            .get(&entry.id)
            .map(|&(w, h)| (Some(w), Some(h)))
            .unwrap_or((entry.width, entry.height));
        let sort_order = orders[entry.id.as_str()];
        tx.execute(
            "INSERT INTO photo_deck (
                filter_key, photo_id, album_slug, album_url, image_url,
                width, height, bytes, featured, fallback_used, sort_order
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(filter_key, photo_id) DO UPDATE SET
                album_slug = excluded.album_slug,
                album_url = excluded.album_url,
                image_url = excluded.image_url,
                width = excluded.width,
                height = excluded.height,
                bytes = excluded.bytes,
                featured = excluded.featured,
                fallback_used = excluded.fallback_used,
                sort_order = excluded.sort_order",
            params![
                filter_key,
                entry.id,
                album_slug,
                entry.album_url,
                entry.image_url,
                width,
                height,
                entry.bytes as i64,
                i32::from(entry.featured),
                i32::from(entry.fallback_used),
                sort_order,
            ],
        )?;
        // The deck entry is the API's current classification, so it must reach
        // the cached row too — not just `photo_deck`: shown photos are never
        // candidates for the queue's metadata refresh, and the history reset
        // re-derives its filter columns from `photos_cache`. Without this a
        // reclassified (featured/album/orientation) shown photo would stay
        // stranded in history under its old classification. Orientation is
        // derived from the *effective* dimensions stored in `photo_deck`
        // above (`width`/`height`: the EXIF-rotated cached dimensions when
        // known, else the API entry's), so it stays consistent with what
        // deck scans filter on; zero or missing effective dimensions keep
        // the cached row's existing value. The cached file's own
        // width/height columns are deliberately untouched.
        let orientation = match (width, height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => {
                Some(Orientation::from_dimensions(w, h).as_str())
            }
            _ => None,
        };
        tx.execute(
            "UPDATE photos_cache SET shuffle_order = ?1, featured = ?2, album_slug = ?3,
                album_url = ?4, orientation = COALESCE(?5, orientation)
             WHERE id = ?6",
            params![
                sort_order,
                i32::from(entry.featured),
                album_slug,
                entry.album_url,
                orientation,
                entry.id,
            ],
        )?;
    }

    // Only a complete sync stamps freshness; a partial sync leaves any
    // existing stamp untouched so the next refill refreshes again.
    if let Some(refreshed_at) = refreshed_at {
        tx.execute(
            "INSERT INTO photo_deck_meta (filter_key, refreshed_at) VALUES (?1, ?2)
             ON CONFLICT(filter_key) DO UPDATE SET refreshed_at = excluded.refreshed_at",
            params![filter_key, refreshed_at],
        )?;
    }

    tx.commit()?;
    Ok(unique.len())
}

/// Orientation clause for deck queries: zero width/height counts as
/// UNKNOWN (falls through to the `ELSE 1` pass), exactly like the
/// cached-dimensions branch in [`classify_candidate`] — a 0 dimension
/// must never read as a known portrait/landscape.
fn deck_orientation_clause(filter: &PhotoFilter) -> &'static str {
    match filter.orientation() {
        None => "",
        Some(Orientation::Landscape) => {
            " AND (
                CASE
                    WHEN c.orientation IS NOT NULL AND c.width > 0 AND c.height > 0 THEN c.orientation = 'landscape'
                    WHEN d.width IS NOT NULL AND d.height IS NOT NULL AND d.width > 0 AND d.height > 0 THEN d.width >= d.height
                    ELSE 1
                END
              )"
        }
        Some(Orientation::Portrait) => {
            " AND (
                CASE
                    WHEN c.orientation IS NOT NULL AND c.width > 0 AND c.height > 0 THEN c.orientation = 'portrait'
                    WHEN d.width IS NOT NULL AND d.height IS NOT NULL AND d.width > 0 AND d.height > 0 THEN d.height > d.width
                    ELSE 1
                END
              )"
        }
    }
}

/// Next `limit` unshown, eligible photos in `photo_deck` for `filter`, ordered by `sort_order`.
/// Reports whether each photo's file is already present on disk (healing missing files).
pub fn next_deck_candidates(
    conn: &Connection,
    app_data_dir: &Path,
    filter: &PhotoFilter,
    currently_displayed_ids: &[String],
    limit: usize,
) -> CoreResult<Vec<DeckCandidate>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let deck_key = filter.deck_key();
    let featured_clause = if filter.featured_only {
        " AND d.featured = 1"
    } else {
        ""
    };
    let orient_clause = deck_orientation_clause(filter);
    let (excl_clause, excl_values) = exclusion_clause("d.photo_id", currently_displayed_ids);

    let mut values = vec![Value::Text(deck_key)];
    values.extend(excl_values);
    values.push(Value::Integer(limit as i64));

    let sql = format!(
        "SELECT d.photo_id, d.album_slug, d.album_url, d.image_url, d.width, d.height,
                d.bytes, d.featured, d.fallback_used, d.sort_order,
                COALESCE(c.file_present, 0), c.file_path
         FROM photo_deck d
         LEFT JOIN photos_cache c ON c.id = d.photo_id
         WHERE d.filter_key = ?
           AND d.photo_id NOT IN (SELECT photo_id FROM photos_history)
           AND d.photo_id NOT IN (SELECT photo_id FROM photos_blacklist)
           {featured_clause}{orient_clause}{excl_clause}
         ORDER BY d.sort_order ASC, d.photo_id ASC
         LIMIT ?"
    );
    let mut stmt = conn.prepare(&sql)?;
    let raw = stmt
        .query_map(params_from_iter(values), |r| {
            Ok((
                DeckPhotoEntry {
                    id: r.get(0)?,
                    album_slug: r.get(1)?,
                    album_url: r.get(2)?,
                    image_url: r.get(3)?,
                    width: r.get::<_, Option<i64>>(4)?.map(to_u32),
                    height: r.get::<_, Option<i64>>(5)?.map(to_u32),
                    bytes: to_u64(r.get(6)?),
                    featured: r.get::<_, i64>(7)? != 0,
                    fallback_used: r.get::<_, i64>(8)? != 0,
                },
                r.get::<_, i64>(9)?,
                r.get::<_, i64>(10)? != 0,
                r.get::<_, Option<String>>(11)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(raw.len());
    for (entry, sort_order, file_present, rel_path) in raw {
        let on_disk = if file_present {
            if let Some(rel) = rel_path {
                if app_data_dir.join(&rel).is_file() {
                    true
                } else {
                    conn.execute(
                        "UPDATE photos_cache SET file_present = 0 WHERE id = ?1",
                        params![&entry.id],
                    )?;
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        out.push(DeckCandidate {
            entry,
            sort_order,
            already_on_disk: on_disk,
        });
    }
    Ok(out)
}

/// Total eligible photos in `photo_deck` for `filter` (ignoring `photos_history`), excluding
/// `exclude_ids` (e.g. currently displayed photos).
pub fn count_eligible_in_deck(
    conn: &Connection,
    filter: &PhotoFilter,
    exclude_ids: &[String],
) -> CoreResult<usize> {
    let deck_key = filter.deck_key();
    let featured_clause = if filter.featured_only {
        " AND d.featured = 1"
    } else {
        ""
    };
    let orient_clause = deck_orientation_clause(filter);
    let (excl_clause, excl_values) = exclusion_clause("d.photo_id", exclude_ids);
    let mut values = vec![Value::Text(deck_key)];
    values.extend(excl_values);
    let sql = format!(
        "SELECT COUNT(*)
         FROM photo_deck d
         LEFT JOIN photos_cache c ON c.id = d.photo_id
         WHERE d.filter_key = ?
           AND d.photo_id NOT IN (SELECT photo_id FROM photos_blacklist)
           {featured_clause}{orient_clause}{excl_clause}"
    );
    let n: i64 = conn.query_row(&sql, params_from_iter(values), |r| r.get(0))?;
    Ok(n.max(0) as usize)
}

/// True when the local queue needs a refill: either `unused <= threshold`, or the active
/// `photo_deck` has upcoming photos among its next `target` entries that are not cached on disk.
pub fn needs_deck_refill(
    conn: &Connection,
    app_data_dir: &Path,
    filter: &PhotoFilter,
    currently_displayed_ids: &[String],
    threshold: usize,
    target: usize,
) -> CoreResult<bool> {
    if count_unused_in_queue(conn, filter)? <= threshold {
        return Ok(true);
    }
    if photo_deck_count(conn, &filter.deck_key())? == 0 {
        return Ok(false);
    }
    let upcoming =
        next_deck_candidates(conn, app_data_dir, filter, currently_displayed_ids, target)?;
    Ok(upcoming.iter().any(|c| !c.already_on_disk))
}

// ---------------------------------------------------------------------------------------------
// Cache eviction
// ---------------------------------------------------------------------------------------------

/// Bytes currently on disk for non-favorite cached photos whose paths are
/// confined to the cache root (the deletion gate's predicate): rows
/// escaping the root can never be freed by eviction, so their bytes are
/// excluded — counting them inflated the planner's `bytes_to_free` with
/// bytes no eviction could reclaim.
pub fn evictable_cache_bytes(conn: &Connection, app_data_dir: &Path) -> CoreResult<u64> {
    let blacklisted = blacklist_id_set(conn)?;
    let mut stmt = conn.prepare(
        "SELECT id, file_path, bytes FROM photos_cache WHERE file_present = 1 AND is_favorite = 0",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                to_u64(r.get::<_, i64>(2)?),
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter(|(id, rel_path, _)| {
            // Blacklisted rows can never be freed by eviction (their bytes
            // must not inflate the planner's `bytes_to_free`).
            if blacklisted.contains(id) {
                return false;
            }
            let full = app_data_dir.join(rel_path);
            // A row whose final file was deleted externally still claims
            // `file_present = 1` and its recorded bytes, but those bytes are
            // phantom: the confinement-missing gate may still let eviction
            // select the row to clear its confined siblings, yet the missing
            // final itself must count 0 toward the budget total — otherwise
            // `bytes_to_free` is inflated by bytes no deletion can reclaim
            // (an unshown missing row can never even be credited by the
            // planner, so real photos were evicted to cover it).
            full.exists() && is_evictable_confined_cached_photo_path(&full, app_data_dir)
        })
        .fold(0u64, |total, (_, _, bytes)| total.saturating_add(bytes)))
}

/// Total bytes of all photos currently on disk (favorites included).
pub fn cached_bytes_total(conn: &Connection) -> CoreResult<u64> {
    let n: i64 = conn.query_row(
        "SELECT COALESCE(SUM(bytes), 0) FROM photos_cache WHERE file_present = 1",
        [],
        |r| r.get(0),
    )?;
    Ok(to_u64(n))
}

/// Chooses which files must go to fit `incoming_bytes` under `max_cache_bytes`: oldest
/// already-shown, non-favorite, non-displayed first. Unshown (queued) photos are never chosen.
///
/// Accounting contract: `incoming_bytes` must NOT yet be reflected in `photos_cache`
/// (plan before inserting the new row), or the caller must pass `0` after inserting it.
/// Passing the new photo's bytes after its row is committed double-counts it and evicts
/// one photo too many.
pub fn plan_cache_eviction(
    conn: &Connection,
    app_data_dir: &Path,
    incoming_bytes: u64,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
) -> CoreResult<Vec<(String, PathBuf)>> {
    plan_cache_eviction_excluding(
        conn,
        app_data_dir,
        incoming_bytes,
        max_cache_bytes,
        currently_displayed_ids,
        &[],
        0,
    )
}

/// [`plan_cache_eviction`] excluding `excluded_ids` from selection (their
/// bytes still count toward the budget total — they are on disk — but
/// they are never chosen again). Both evictors re-plan with the ids whose
/// removal already failed (or that turned out unclaimable) excluded, so
/// selection continues past them within the same call instead of
/// stopping short of the budget. `unfreed_sibling_bytes` carries the
/// preview/kept bytes of candidates whose final file was removed but whose
/// sibling survived (and whose row was therefore marked evicted, dropping
/// the sibling out of the `file_present = 1` totals): counted here so the
/// re-plan does not phantom-free bytes that are still on disk.
fn plan_cache_eviction_excluding(
    conn: &Connection,
    app_data_dir: &Path,
    incoming_bytes: u64,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
    excluded_ids: &[String],
    unfreed_sibling_bytes: u64,
) -> CoreResult<Vec<(String, PathBuf)>> {
    // Kept replacements hold real bytes no DB row accounts for: count them toward
    // the budget so they cannot squat outside it, restricted to non-favorite
    // present rows (see `kept_bytes_by_path`, one batched scan for the
    // whole plan). Preview thumbnails likewise,
    // but only those of non-favorite existing rows (see `preview_files_bytes`):
    // `try_remove_cached_photo_files` deletes them with every evicted final,
    // so they count in the total here and in the per-eviction credit below —
    // favorites' and orphan previews could never be credited and inflated
    // `bytes_to_free`.
    let kept_bytes_by_path = kept_bytes_by_path(conn, app_data_dir)?;
    let kept_total = kept_bytes_by_path
        .values()
        .fold(0u64, |total, bytes| total.saturating_add(*bytes));
    let current_bytes = evictable_cache_bytes(conn, app_data_dir)?
        .saturating_add(kept_total)
        .saturating_add(preview_files_bytes(conn, app_data_dir)?)
        .saturating_add(unfreed_sibling_bytes);
    if current_bytes.saturating_add(incoming_bytes) <= max_cache_bytes {
        return Ok(Vec::new());
    }
    let mut bytes_to_free = current_bytes
        .saturating_add(incoming_bytes)
        .saturating_sub(max_cache_bytes);

    let mut stmt = conn.prepare(
        "SELECT id, file_path, bytes FROM photos_cache
         WHERE file_present = 1
           AND is_favorite = 0
           AND last_shown_at IS NOT NULL
           AND id IN (SELECT photo_id FROM photos_history)
         ORDER BY last_shown_at ASC",
    )?;
    let candidates = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                to_u64(r.get(2)?),
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let blacklisted = blacklist_id_set(conn)?;
    let mut selected = Vec::new();
    for (id, rel_path, file_bytes) in candidates {
        if bytes_to_free == 0 {
            break;
        }
        if currently_displayed_ids.contains(&id)
            || excluded_ids.contains(&id)
            || blacklisted.contains(&id)
        {
            continue;
        }
        let full_path = app_data_dir.join(&rel_path);
        // Unconfined paths can never be deleted by the confinement gate at
        // removal time: never select them (their bytes are already
        // excluded from the budget total above), or the plan would cover
        // `bytes_to_free` with bytes eviction cannot free.
        if !is_evictable_confined_cached_photo_path(&full_path, app_data_dir) {
            continue;
        }
        // Removing this photo also removes its kept siblings (canonical plus
        // every `.kept-<pid>-<n>` alternate) and its preview thumbnail, so
        // all of their bytes count toward what this eviction frees. Kept
        // bytes come from the plan's single batched scan above.
        let kept_bytes: u64 = kept_bytes_by_path.get(&full_path).copied().unwrap_or(0);
        let preview_bytes = preview_sidecar_bytes(&full_path);
        // A missing final file frees none of its recorded bytes (the row is
        // still selected so its confined siblings are cleared and credited
        // at their real on-disk sizes above); crediting the phantom count
        // would let this row cover `bytes_to_free` without freeing it.
        let freed_file_bytes = if full_path.exists() { file_bytes } else { 0 };
        selected.push((id, full_path));
        bytes_to_free = bytes_to_free
            .saturating_sub(freed_file_bytes)
            .saturating_sub(kept_bytes)
            .saturating_sub(preview_bytes);
    }
    Ok(selected)
}

/// Marks a cached photo's file as gone. `photos_history` is intentionally untouched so the id
/// is never shown again.
pub fn mark_file_evicted(conn: &Connection, photo_id: &str) -> CoreResult<()> {
    conn.execute(
        "UPDATE photos_cache SET file_present = 0 WHERE id = ?1",
        params![photo_id],
    )?;
    Ok(())
}

/// Step 3: history-preserving disk cache eviction (holds the connection for the whole call).
/// Returns the ids whose files were removed.
pub fn evict_old_cached_files_preserving_history(
    conn: &Connection,
    app_data_dir: &Path,
    incoming_bytes: u64,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
) -> CoreResult<Vec<String>> {
    // Re-plan past failures within this same call, like the unlocked
    // evictor: ids whose removal failed are excluded from the next plan
    // so selection continues to later candidates until the budget is
    // met or candidates are exhausted — instead of under-freeing by
    // exactly the failed candidate's bytes.
    let mut excluded_ids: Vec<String> = Vec::new();
    let mut evicted: Vec<String> = Vec::new();
    // Preview/kept bytes credited by a plan whose removal deleted the final
    // file but left the sibling behind: the row is marked evicted, so the
    // sibling leaves the present-row totals on the re-plan although its
    // bytes were never freed. Carry them into every later plan in this call.
    let mut unfreed_sibling_bytes: u64 = 0;
    loop {
        let plan = plan_cache_eviction_excluding(
            conn,
            app_data_dir,
            incoming_bytes,
            max_cache_bytes,
            currently_displayed_ids,
            &excluded_ids,
            unfreed_sibling_bytes,
        )?;
        if plan.is_empty() {
            break;
        }
        for (id, path) in plan {
            // Only mark the row gone when the final file actually went:
            // a removal that failed with the final still present (locked
            // file) leaves `file_present = 1` truthful, and the photo
            // stays evictable on a later pass instead of leaving an
            // orphan file no row accounts for. A failure with the final
            // already gone (only a sibling survived) marks it gone too —
            // the row must not claim a deleted final is present.
            if !try_remove_confined_cached_photo_files(&path, app_data_dir) {
                if path.exists() {
                    tracing::warn!(
                        "photo cache eviction could not remove {}; leaving its row present",
                        path.display()
                    );
                    excluded_ids.push(id);
                    continue;
                }
                tracing::warn!(
                    "photo cache eviction removed {} but a sibling survived; marking its row evicted",
                    path.display()
                );
                unfreed_sibling_bytes =
                    unfreed_sibling_bytes.saturating_add(surviving_sibling_bytes(&path));
                mark_file_evicted(conn, &id)?;
                excluded_ids.push(id.clone());
                evicted.push(id);
                continue;
            }
            mark_file_evicted(conn, &id)?;
            evicted.push(id);
        }
    }
    Ok(evicted)
}

/// Restores an eviction claim (`file_present = 0` flipped under the lock
/// before an outside-lock removal) after the removal was aborted or failed
/// with the file still present. Retried once; a still-failing restore is
/// logged loudly (never swallowed) because it leaves the row claiming a
/// missing file while the file sits on disk — a delete-integrity follow-up
/// (next repair pass / manual clean) must reconcile it, and the caller
/// excludes the id so this pass does not spin on it.
fn restore_eviction_claim(db: &Arc<Mutex<Connection>>, id: &str, path: &Path) {
    for attempt in 1..=2 {
        let result = {
            let conn = db.lock();
            conn.execute(
                "UPDATE photos_cache SET file_present = 1 WHERE id = ?1 AND file_present = 0 \
                 AND NOT EXISTS (SELECT 1 FROM photos_blacklist WHERE photo_id = ?1)",
                params![id],
            )
        };
        match result {
            Ok(_) => return,
            Err(err) => {
                tracing::warn!(
                    "photo cache eviction could not restore file_present for {id} ({}): {err} \
                     (attempt {attempt}/2); row may be inconsistent — \
                     retry/delete-integrity follow-up needed",
                    path.display()
                );
            }
        }
    }
}

/// Same as [`evict_old_cached_files_preserving_history`] but removes files OUTSIDE the SQLite
/// mutex so a slow disk never blocks other database users.
pub fn evict_old_cached_files_preserving_history_unlocked(
    db: &Arc<Mutex<Connection>>,
    app_data_dir: &Path,
    incoming_bytes: u64,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
) -> CoreResult<Vec<String>> {
    evict_old_cached_files_preserving_history_unlocked_inner(
        db,
        app_data_dir,
        incoming_bytes,
        max_cache_bytes,
        currently_displayed_ids,
        None,
    )
}

/// [`evict_old_cached_files_preserving_history_unlocked`] variant that
/// also reports every id this pass CLAIMED (`file_present` flipped to
/// 0 under the lock), appended to `claimed` as each claim lands — so
/// the claimed set survives even when the pass then fails part-way
/// (`Err` loses the evicted list). Callers restoring survivors after
/// a failed pass must scope their candidates to this claimed-only
/// set, never to a pre-pass present-row snapshot (a concurrent pass's
/// claims in the window would otherwise be restored by this one).
pub fn evict_old_cached_files_preserving_history_unlocked_with_claimed(
    db: &Arc<Mutex<Connection>>,
    app_data_dir: &Path,
    incoming_bytes: u64,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
    claimed: &Arc<Mutex<Vec<String>>>,
) -> CoreResult<Vec<String>> {
    evict_old_cached_files_preserving_history_unlocked_inner(
        db,
        app_data_dir,
        incoming_bytes,
        max_cache_bytes,
        currently_displayed_ids,
        Some(claimed),
    )
}

fn evict_old_cached_files_preserving_history_unlocked_inner(
    db: &Arc<Mutex<Connection>>,
    app_data_dir: &Path,
    incoming_bytes: u64,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
    claimed_sink: Option<&Arc<Mutex<Vec<String>>>>,
) -> CoreResult<Vec<String>> {
    // Re-plan past failures within this same call: ids whose removal
    // failed (or that turned out unclaimable) are excluded from the next
    // plan, so selection continues to later candidates until the budget
    // is met or candidates are exhausted — instead of under-freeing by
    // exactly the failed candidate's bytes.
    let mut excluded_ids: Vec<String> = Vec::new();
    let mut evicted: Vec<String> = Vec::new();
    // See the locked evictor: preview/kept bytes of a final-gone/sibling-
    // survived removal are credited but never freed, and the evicted row
    // drops them from the present-row totals — carry them into re-plans.
    let mut unfreed_sibling_bytes: u64 = 0;
    loop {
        let plan = {
            let conn = db.lock();
            plan_cache_eviction_excluding(
                &conn,
                app_data_dir,
                incoming_bytes,
                max_cache_bytes,
                currently_displayed_ids,
                &excluded_ids,
                unfreed_sibling_bytes,
            )?
        };
        if plan.is_empty() {
            break;
        }
        for (id, path) in plan {
            // The plan is a snapshot; a photo may have been favorited or put on screen since.
            // Re-check against fresh state under the lock and flip `file_present` in the same
            // critical section, so nothing can pick the file once it is condemned.
            let claimed = {
                let conn = db.lock();
                let mut displayed = list_displayed_photo_ids(&conn)?;
                displayed.extend(currently_displayed_ids.iter().cloned());
                if displayed.contains(&id) {
                    false
                } else {
                    conn.execute(
                        "UPDATE photos_cache SET file_present = 0
                     WHERE id = ?1 AND file_present = 1 AND is_favorite = 0
                       AND last_shown_at IS NOT NULL
                       AND id IN (SELECT photo_id FROM photos_history)",
                        params![id],
                    )? > 0
                }
            };
            if claimed {
                // Report the claim the moment it lands (see
                // `..._with_claimed`): a later part-failed pass must
                // still know exactly which rows THIS pass claimed.
                if let Some(sink) = claimed_sink {
                    sink.lock().push(id.clone());
                }
                // Re-check the favorite flag AND the displayed set before
                // deleting: the claim flipped `file_present` under the lock
                // and checked displayed at claim time, but the removal runs
                // outside it, so a favorite OR a display assignment landing
                // in the claim→remove window must still spare the file.
                // Both checks run under this one lock scope. Restore the
                // row (unless blacklisted meanwhile, mirroring the
                // failure-path restore below) and exclude the id.
                let pre_delete_recheck: Result<(bool, bool), String> = {
                    let conn = db.lock();
                    let favorited = conn
                        .query_row(
                            "SELECT is_favorite FROM photos_cache WHERE id = ?1",
                            params![id],
                            |r| r.get::<_, i64>(0),
                        )
                        .optional()
                        .map(|opt| opt.is_some_and(|fav| fav != 0))
                        .map_err(|e| e.to_string());
                    let displayed = list_displayed_photo_ids(&conn)
                        .map(|ids| {
                            ids.iter().any(|d| d == &id)
                                || currently_displayed_ids.iter().any(|d| d == &id)
                        })
                        .map_err(|e| e.to_string());
                    match (favorited, displayed) {
                        (Ok(fav), Ok(disp)) => Ok((fav, disp)),
                        (Err(e), _) => Err(e),
                        (Ok(_), Err(e)) => Err(e),
                    }
                };
                let (favorited_before_delete, displayed_before_delete) = match pre_delete_recheck {
                    Ok(pair) => pair,
                    Err(err) => {
                        // Fail closed: a transient DB error must not be read
                        // as "not favorited/displayed" and delete a
                        // just-favorited/shown file. Abort, restore claim.
                        tracing::warn!(
                                "photo cache eviction pre-delete re-check failed for {id} ({}): {err}; \
                                 aborting eviction and restoring its row",
                                path.display()
                            );
                        restore_eviction_claim(db, &id, &path);
                        excluded_ids.push(id);
                        continue;
                    }
                };
                if favorited_before_delete || displayed_before_delete {
                    if displayed_before_delete {
                        tracing::warn!(
                            "photo cache eviction re-check found {id} displayed again; \
                             restoring its row instead of deleting {}",
                            path.display()
                        );
                    }
                    restore_eviction_claim(db, &id, &path);
                    excluded_ids.push(id);
                    continue;
                }
                // The claim above flipped `file_present` to 0 under the lock so
                // nothing can pick the file or favorite it mid-removal. That flip
                // only STANDS when the removal actually succeeded: if the file
                // survived (locked on Windows), restore `file_present = 1` so the
                // row stays truthful and the photo remains evictable later —
                // `file_present = 0` after a successful removal only.
                if try_remove_confined_cached_photo_files(&path, app_data_dir) {
                    // Success-path favorite re-check (mirrors the blacklist
                    // recheck on the failure path): a favorite landing
                    // during the removal itself gets its row restored
                    // instead of counting as evicted — the mutated row
                    // then re-downloads/repairs on the next pass rather
                    // than silently losing the favorite.
                    let favorited_after_delete = {
                        let conn = db.lock();
                        conn.query_row(
                            "SELECT is_favorite FROM photos_cache WHERE id = ?1",
                            params![id],
                            |r| r.get::<_, i64>(0),
                        )
                        .optional()
                        .map(|opt| opt.is_some_and(|fav| fav != 0))
                    };
                    let favorited_after_delete = match favorited_after_delete {
                        Ok(fav) => fav,
                        Err(err) => {
                            // Fail closed: do not count this as evicted on a
                            // DB error. Restore the row so the photo is
                            // re-downloaded/repaired on the next pass.
                            tracing::warn!(
                                "photo cache eviction post-delete favorite re-check failed for {id} ({}): {err}; \
                                 restoring its row instead of counting it evicted",
                                path.display()
                            );
                            restore_eviction_claim(db, &id, &path);
                            excluded_ids.push(id);
                            continue;
                        }
                    };
                    if favorited_after_delete {
                        restore_eviction_claim(db, &id, &path);
                        excluded_ids.push(id);
                    } else {
                        evicted.push(id);
                    }
                } else if path.exists() {
                    tracing::warn!(
                        "photo cache eviction could not remove {}; restoring its row to present",
                        path.display()
                    );
                    // Recheck the blacklist in the same statement/transaction
                    // as the flip: a blacklist landing while the removal was
                    // attempted outside the lock also leaves `file_present = 0`,
                    // and restoring it would resurrect a blacklisted row as
                    // present (and evictable) again. The final-file stat is
                    // rechecked under the same lock: a sibling-only failure
                    // (final deleted, preview/kept survived) must not flip
                    // the row back to present — it would claim a deleted
                    // final file is on disk.
                    if path.exists() {
                        restore_eviction_claim(db, &id, &path);
                    }
                    excluded_ids.push(id);
                } else {
                    // The final file is actually gone (only a sibling
                    // survived the removal): the claim's `file_present = 0`
                    // already tells the truth, so keep it and count the id
                    // evicted rather than resurrecting the row as present.
                    tracing::warn!(
                        "photo cache eviction removed {} but a sibling survived; leaving its row evicted",
                        path.display()
                    );
                    unfreed_sibling_bytes =
                        unfreed_sibling_bytes.saturating_add(surviving_sibling_bytes(&path));
                    excluded_ids.push(id.clone());
                    evicted.push(id);
                }
            } else {
                // Favorited/displayed/blacklisted since the plan (or otherwise
                // unclaimable): exclude it so the re-plan moves past it
                // instead of selecting it again forever.
                excluded_ids.push(id);
            }
        }
    }
    Ok(evicted)
}

/// Every non-favorite, non-displayed file still on disk (for `photo_clear_cache`).
pub fn plan_clear_cache(
    conn: &Connection,
    app_data_dir: &Path,
    currently_displayed_ids: &[String],
) -> CoreResult<Vec<(String, PathBuf)>> {
    let mut stmt = conn.prepare(
        "SELECT id, file_path FROM photos_cache WHERE file_present = 1 AND is_favorite = 0",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter(|(id, _)| !currently_displayed_ids.contains(id))
        .map(|(id, rel)| (id, app_data_dir.join(rel)))
        .collect())
}

// ---------------------------------------------------------------------------------------------
// Favorites, blacklist, history, counters
// ---------------------------------------------------------------------------------------------

/// Pins / unpins a cached photo (favorites are never evicted).
pub fn set_favorite(conn: &Connection, photo_id: &str, favorite: bool) -> CoreResult<()> {
    // An explicit favorite decision consumes any pending twin for this
    // id (in the same transaction when autocommitting; joining the
    // caller's transaction otherwise, e.g. the download-upsert consume
    // path): on an unfavorite, a surviving pending entry would
    // re-favorite the photo when it next downloads, silently undoing
    // the user's unpin. The id is trimmed once so the cache update and
    // the pending purge name the same canonical id.
    let photo_id = photo_id.trim();
    fn apply(conn: &Connection, photo_id: &str, favorite: bool) -> CoreResult<()> {
        conn.execute(
            "UPDATE photos_cache SET is_favorite = ?1 WHERE id = ?2",
            params![i32::from(favorite), photo_id],
        )?;
        let (mut pending, pending_overwrite_ok) = pending_favorites_salvaged(conn)?;
        let mut purged = false;
        while let Some(at) = pending.iter().position(|id| id.trim() == photo_id) {
            pending.swap_remove(at);
            purged = true;
        }
        if purged && pending_overwrite_ok {
            set_setting(conn, SETTING_PENDING_FAVORITES, &pending)?;
        }
        Ok(())
    }
    if conn.is_autocommit() {
        let tx = conn.unchecked_transaction()?;
        apply(&tx, photo_id, favorite)?;
        tx.commit()?;
        Ok(())
    } else {
        apply(conn, photo_id, favorite)
    }
}

/// "Hide / never show again": records the blacklist row and marks the cached file gone.
/// Returns the absolute file path the caller should delete, if the photo was cached.
pub fn blacklist_photo(
    conn: &Connection,
    app_data_dir: &Path,
    photo_id: &str,
) -> CoreResult<Option<PathBuf>> {
    // Trimmed once, used everywhere below: every keyed statement (cache
    // lookup, blacklist insert, cache update, pending-favorite purge)
    // must name the same canonical id — a padded argument previously
    // inserted a padded blacklist row that no trimmed lookup matched,
    // while the untrimmed cache update missed the row entirely.
    let photo_id = photo_id.trim();
    let meta: Option<(String, String)> = conn
        .query_row(
            "SELECT album_slug, file_path FROM photos_cache WHERE id = ?1",
            params![photo_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (album_slug, abs_path) = match meta {
        Some((slug, rel)) => (Some(slug), Some(app_data_dir.join(rel))),
        None => (None, None),
    };
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO photos_blacklist (photo_id, album_slug, hidden_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(photo_id) DO NOTHING",
        params![photo_id, album_slug, now_ms()],
    )?;
    tx.execute(
        "UPDATE photos_cache SET file_present = 0, is_favorite = 0 WHERE id = ?1",
        params![photo_id],
    )?;
    // Purge any pending favorite for this id in the same transaction:
    // a later download of the blacklisted photo must not consume it
    // into a favorite.
    let (mut pending, pending_overwrite_ok) = pending_favorites_salvaged(&tx)?;
    if pending.iter().any(|id| id.trim() == photo_id) {
        while let Some(at) = pending.iter().position(|id| id.trim() == photo_id) {
            pending.swap_remove(at);
        }
        if pending_overwrite_ok {
            set_setting(&tx, SETTING_PENDING_FAVORITES, &pending)?;
        }
    }
    tx.commit()?;
    Ok(abs_path)
}

/// Monitors currently showing a photo.
pub fn monitors_showing_photo(conn: &Connection, photo_id: &str) -> CoreResult<Vec<String>> {
    let mut stmt =
        conn.prepare("SELECT monitor_id FROM monitor_assignments WHERE current_photo_id = ?1")?;
    let ids = stmt
        .query_map(params![photo_id], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

/// Photo ids currently assigned to any monitor.
pub fn list_displayed_photo_ids(conn: &Connection) -> CoreResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT current_photo_id FROM monitor_assignments WHERE current_photo_id IS NOT NULL",
    )?;
    let ids = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

/// `monitor_id -> current photo` for the status panel.
pub fn current_photo_by_monitor(
    conn: &Connection,
    app_data_dir: &Path,
) -> CoreResult<HashMap<String, Option<PhotoItem>>> {
    // One LEFT JOIN instead of a lookup per monitor.
    let mut stmt = conn.prepare(
        "SELECT m.monitor_id, p.id, p.album_slug, p.album_url, p.file_path, p.width, p.height,
                p.bytes, p.featured, p.is_favorite, p.downloaded_at, p.last_shown_at
         FROM monitor_assignments m LEFT JOIN photos_cache p ON p.id = m.current_photo_id",
    )?;
    let rows = stmt.query_map([], |r| {
        let monitor_id: String = r.get(0)?;
        let item = if r.get::<_, Option<String>>(1)?.is_some() {
            Some(photo_item_from_row_at(r, 1, app_data_dir)?)
        } else {
            None
        };
        Ok((monitor_id, item))
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let (monitor_id, item) = row?;
        map.insert(monitor_id, item);
    }
    Ok(map)
}

/// Points a monitor at a photo (creates the assignment row for `photo_api` sources if missing).
pub fn assign_photo_to_monitor(
    conn: &Connection,
    monitor_id: &str,
    photo_id: &str,
) -> CoreResult<()> {
    conn.execute(
        "INSERT INTO monitor_assignments (monitor_id, source_json, current_photo_id, updated_at)
         VALUES (?1, '{\"kind\":\"photo_api\"}', ?2, ?3)
         ON CONFLICT(monitor_id) DO UPDATE SET
            current_photo_id = excluded.current_photo_id,
            updated_at = excluded.updated_at",
        params![monitor_id, photo_id, now_ms()],
    )?;
    Ok(())
}

/// Number of rows in `photos_history`.
pub fn history_count(conn: &Connection) -> CoreResult<usize> {
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM photos_history", [], |r| r.get(0))?;
    Ok(n.max(0) as usize)
}

/// Number of rows in `photos_blacklist`.
pub fn blacklist_count(conn: &Connection) -> CoreResult<usize> {
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM photos_blacklist", [], |r| r.get(0))?;
    Ok(n.max(0) as usize)
}

/// Reads one history row.
pub fn get_history_entry(
    conn: &Connection,
    photo_id: &str,
) -> CoreResult<Option<PhotoHistoryEntry>> {
    let row = conn
        .query_row(
            "SELECT photo_id, album_slug, featured, orientation, first_shown_at, last_shown_at
             FROM photos_history WHERE photo_id = ?1",
            params![photo_id],
            |r| {
                Ok(PhotoHistoryEntry {
                    photo_id: r.get(0)?,
                    album_slug: r.get(1)?,
                    featured: r.get::<_, i64>(2)? != 0,
                    orientation: r.get(3)?,
                    first_shown_at: r.get(4)?,
                    last_shown_at: r.get(5)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// Lists the blacklist, newest first.
pub fn list_blacklist(conn: &Connection) -> CoreResult<Vec<BlacklistEntry>> {
    let mut stmt = conn.prepare(
        "SELECT photo_id, album_slug, hidden_at FROM photos_blacklist ORDER BY hidden_at DESC",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(BlacklistEntry {
                photo_id: r.get(0)?,
                album_slug: r.get(1)?,
                hidden_at: r.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

// ---------------------------------------------------------------------------------------------
// Saved albums
// ---------------------------------------------------------------------------------------------

/// Every stored saved-album slug, oldest first.
fn all_saved_album_slugs(conn: &Connection) -> CoreResult<Vec<String>> {
    let mut stmt =
        conn.prepare("SELECT album_slug FROM saved_albums ORDER BY added_at, album_slug")?;
    let slugs = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(slugs)
}

/// Stored slugs denoting the same album as `slug` under canonicalization
/// (`parse_album_slug`): the exact slug plus every legacy non-canonical
/// spelling that parses to the same canonical slug (e.g. `Cape-Horn` for
/// `cape-horn`). An unparseable input matches only its exact spelling.
fn equivalent_saved_album_slugs(conn: &Connection, slug: &str) -> CoreResult<Vec<String>> {
    let canonical = parse_album_slug(slug);
    Ok(all_saved_album_slugs(conn)?
        .into_iter()
        .filter(|stored| {
            stored == slug
                || (canonical.is_some()
                    && parse_album_slug(stored).as_deref() == canonical.as_deref())
        })
        .collect())
}

/// Inserts or refreshes a saved album and (re-)enables it.
pub fn upsert_saved_album(conn: &Connection, album: &SavedAlbumUpsert) -> CoreResult<()> {
    if parse_album_slug(&album.album_slug).as_deref() != Some(album.album_slug.as_str()) {
        return Err(CoreError::InvalidInput(format!(
            "invalid album slug: {}",
            album.album_slug
        )));
    }
    // Legacy rows can carry a non-canonical spelling of this slug (`Cape-Horn`
    // for `cape-horn`): the exact-primary-key upsert below would insert a
    // second row beside it, leaving both spellings enabled (and disabling the
    // canonical one would leave the legacy row rotating). Merge them first:
    // rename the oldest legacy row onto the canonical slug when no canonical
    // row exists yet (preserving its `added_at`), and delete every other
    // equivalent spelling, so exactly one row denotes the album afterwards.
    // The whole merge + insert runs in ONE transaction (like
    // `set_album_enabled`): autocommitting each legacy rename/delete before
    // the INSERT could leave the album deleted/renamed-but-not-upserted if
    // a later statement failed.
    let tx = conn.unchecked_transaction()?;
    {
        let canonical_exists = all_saved_album_slugs(&tx)?.contains(&album.album_slug);
        let legacy: Vec<String> = equivalent_saved_album_slugs(&tx, &album.album_slug)?
            .into_iter()
            .filter(|stored| stored != &album.album_slug)
            .collect();
        for (index, legacy_slug) in legacy.iter().enumerate() {
            let renamed = index == 0
                && !canonical_exists
                && tx.execute(
                    "UPDATE saved_albums SET album_slug = ?1 WHERE album_slug = ?2",
                    params![album.album_slug, legacy_slug],
                )? > 0;
            if !renamed {
                tx.execute(
                    "DELETE FROM saved_albums WHERE album_slug = ?1",
                    params![legacy_slug],
                )?;
            }
        }
    }
    tx.execute(
        "INSERT INTO saved_albums (
            album_slug, title, description, category, album_url,
            cover_thumbnail_url, cover_blurhash, image_count, is_enabled, added_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9)
        ON CONFLICT(album_slug) DO UPDATE SET
            title = excluded.title,
            description = excluded.description,
            category = excluded.category,
            album_url = excluded.album_url,
            cover_thumbnail_url = COALESCE(excluded.cover_thumbnail_url, saved_albums.cover_thumbnail_url),
            cover_blurhash = CASE
                WHEN excluded.cover_thumbnail_url IS NOT NULL THEN excluded.cover_blurhash
                ELSE saved_albums.cover_blurhash
            END,
            image_count = COALESCE(excluded.image_count, saved_albums.image_count),
            is_enabled = 1",
        params![
            album.album_slug,
            album.title,
            album.description,
            album.category,
            album.album_url,
            album.cover_thumbnail_url,
            album.cover_blurhash,
            album.image_count,
            album.added_at,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Per-entry guard for [`upsert_saved_albums_bulk`]: either an owned
/// transaction (autocommit) or a named SAVEPOINT (already inside a
/// caller's transaction, e.g. `apply_backup_atomic`'s outer transaction).
/// A nested `unchecked_transaction` (`BEGIN`) inside that outer
/// transaction always fails ("cannot start a transaction within a
/// transaction"), which silently skipped *every* bulk entry on the
/// backup-atomic path; the savepoint joins the outer transaction instead,
/// so entries roll back individually (to the savepoint) without aborting
/// the caller's transaction.
enum BulkEntryGuard<'conn> {
    Transaction(rusqlite::Transaction<'conn>),
    Savepoint(&'conn Connection, String),
}

impl<'conn> BulkEntryGuard<'conn> {
    fn conn(&self) -> &Connection {
        match self {
            Self::Transaction(tx) => tx,
            Self::Savepoint(conn, _) => conn,
        }
    }

    fn commit(self) -> Result<(), rusqlite::Error> {
        match self {
            Self::Transaction(tx) => tx.commit(),
            Self::Savepoint(conn, name) => {
                match conn.execute_batch(&format!("RELEASE {name}")) {
                    Ok(()) => Ok(()),
                    Err(err) => {
                        // Roll the entry back so a failed release cannot
                        // leave its writes half-merged into the outer
                        // transaction while the entry goes uncounted.
                        let _ = conn.execute_batch(&format!("ROLLBACK TO {name}"));
                        let _ = conn.execute_batch(&format!("RELEASE {name}"));
                        Err(err)
                    }
                }
            }
        }
    }

    fn rollback(self) {
        match self {
            // Dropping a Transaction rolls it back; there is nothing to
            // propagate (the entry is skipped either way).
            Self::Transaction(tx) => drop(tx),
            Self::Savepoint(conn, name) => {
                let _ = conn.execute_batch(&format!("ROLLBACK TO {name}"));
                let _ = conn.execute_batch(&format!("RELEASE {name}"));
            }
        }
    }
}

/// Bulk form of [`upsert_saved_album`] plus the enabled flag, for restoring
/// many saved albums under one DB lock, one transaction per entry
/// (backup import).
///
/// The single-album form re-scans and re-sorts every stored slug (twice per
/// call, plus once more in [`set_album_enabled`]) — importing thousands of
/// tiny albums through it is O(n²) scans+sorts+slug parses under the lock.
/// This form snapshots the stored slugs *once* (`added_at, album_slug`
/// order, exactly as [`all_saved_album_slugs`] returns them), groups them
/// by canonical slug in memory, and then applies each entry against that
/// snapshot with primary-key-indexed statements only: the legacy-spelling
/// merge (rename the oldest legacy row onto the canonical slug when no
/// canonical row exists, delete every other equivalent spelling, preserving
/// `added_at`) and the `ON CONFLICT` cover/image-count coalescing are
/// identical to the single form, as is the final enabled state (`enabled`
/// here replaces the single form's `is_enabled = 1` followed by a separate
/// [`set_album_enabled`], which after the merge would only ever touch the
/// canonical row anyway).
///
/// Entries whose slug is not already canonical, or whose statements fail,
/// are skipped (not counted) rather than aborting the batch — the backup
/// import tallies them as failed upserts. Returns the number of entries
/// successfully stored. A failure of the initial snapshot/prepare still
/// propagates.
pub fn upsert_saved_albums_bulk(
    conn: &Connection,
    albums: &[(SavedAlbumUpsert, bool)],
) -> CoreResult<usize> {
    if albums.is_empty() {
        return Ok(0);
    }
    // One snapshot, in the single form's legacy-merge order. `present` and
    // `by_canonical` are kept in step with every rename/delete/insert below,
    // so later entries in the batch see the same state sequential
    // single-album upserts would have left behind.
    let existing_slugs = all_saved_album_slugs(conn)?;
    let mut present: HashSet<String> = existing_slugs.iter().cloned().collect();
    let mut by_canonical: HashMap<String, Vec<String>> = HashMap::new();
    for stored in &existing_slugs {
        let canonical = parse_album_slug(stored).unwrap_or_else(|| stored.clone());
        by_canonical
            .entry(canonical)
            .or_default()
            .push(stored.clone());
    }
    const BULK_INSERT_SQL: &str = "INSERT INTO saved_albums (
            album_slug, title, description, category, album_url,
            cover_thumbnail_url, cover_blurhash, image_count, is_enabled, added_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
        ON CONFLICT(album_slug) DO UPDATE SET
            title = excluded.title,
            description = excluded.description,
            category = excluded.category,
            album_url = excluded.album_url,
            cover_thumbnail_url = COALESCE(excluded.cover_thumbnail_url, saved_albums.cover_thumbnail_url),
            cover_blurhash = CASE
                WHEN excluded.cover_thumbnail_url IS NOT NULL THEN excluded.cover_blurhash
                ELSE saved_albums.cover_blurhash
            END,
            image_count = COALESCE(excluded.image_count, saved_albums.image_count),
            is_enabled = excluded.is_enabled";
    let mut stored_count = 0usize;
    // Inside a caller's transaction (backup atomic import) each entry
    // joins it via SAVEPOINT instead of a nested BEGIN (see
    // `BulkEntryGuard`); in autocommit each entry keeps its own
    // transaction exactly as before.
    let joined = !conn.is_autocommit();
    for (entry_idx, (album, enabled)) in albums.iter().enumerate() {
        if parse_album_slug(&album.album_slug).as_deref() != Some(album.album_slug.as_str()) {
            continue;
        }
        let canonical_exists = present.contains(&album.album_slug);
        let legacy: Vec<String> = by_canonical
            .get(&album.album_slug)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|stored| stored != &album.album_slug)
            .collect();
        // One transaction per entry (like `set_album_enabled` and the
        // single-album form): the legacy rename/delete merge and the
        // INSERT commit or roll back together, instead of autocommitting
        // each merge step before an INSERT that might fail. The
        // in-memory snapshot maps below are only mutated AFTER this
        // entry commits, so a rolled-back entry leaves them describing
        // the pre-entry state exactly as the DB does. Joined callers get
        // a per-entry SAVEPOINT (see `BulkEntryGuard`) so one bad entry
        // rolls back alone without aborting the caller's transaction.
        let guard = if joined {
            let name = format!("tp_bulk_album_{entry_idx}");
            match conn.execute_batch(&format!("SAVEPOINT {name}")) {
                Ok(()) => BulkEntryGuard::Savepoint(conn, name),
                Err(_) => continue,
            }
        } else {
            match conn.unchecked_transaction() {
                Ok(tx) => BulkEntryGuard::Transaction(tx),
                Err(_) => continue,
            }
        };
        let tx = guard.conn();
        let mut entry_failed = false;
        let mut renames: Vec<String> = Vec::new();
        let mut deletions: Vec<String> = Vec::new();
        for (index, legacy_slug) in legacy.iter().enumerate() {
            let mut renamed = false;
            if index == 0 && !canonical_exists {
                match tx.execute(
                    "UPDATE saved_albums SET album_slug = ?1 WHERE album_slug = ?2",
                    params![album.album_slug, legacy_slug],
                ) {
                    Ok(n) => renamed = n > 0,
                    Err(_) => entry_failed = true,
                }
            }
            if entry_failed {
                break;
            }
            if renamed {
                renames.push(legacy_slug.clone());
            } else if tx
                .execute(
                    "DELETE FROM saved_albums WHERE album_slug = ?1",
                    params![legacy_slug],
                )
                .is_err()
            {
                entry_failed = true;
                break;
            } else {
                deletions.push(legacy_slug.clone());
            }
        }
        if entry_failed {
            guard.rollback();
            continue;
        }
        let insert_result = tx.prepare(BULK_INSERT_SQL).and_then(|mut stmt| {
            stmt.execute(params![
                album.album_slug,
                album.title,
                album.description,
                album.category,
                album.album_url,
                album.cover_thumbnail_url,
                album.cover_blurhash,
                album.image_count,
                i32::from(*enabled),
                album.added_at,
            ])
        });
        if insert_result.is_err() {
            guard.rollback();
            continue;
        }
        if guard.commit().is_err() {
            continue;
        }
        for legacy_slug in &deletions {
            present.remove(legacy_slug);
            if let Some(group) = by_canonical.get_mut(&album.album_slug) {
                group.retain(|stored| stored != legacy_slug);
            }
        }
        for legacy_slug in &renames {
            present.remove(legacy_slug);
            present.insert(album.album_slug.clone());
            if let Some(group) = by_canonical.get_mut(&album.album_slug) {
                for stored in group.iter_mut() {
                    if stored == legacy_slug {
                        *stored = album.album_slug.clone();
                    }
                }
            }
        }
        stored_count += 1;
        if present.insert(album.album_slug.clone()) {
            by_canonical
                .entry(album.album_slug.clone())
                .or_default()
                .push(album.album_slug.clone());
        }
    }
    Ok(stored_count)
}

/// Enables / disables an album in the rotation pool. Every row denoting the
/// same album under canonicalization is updated, so disabling by the canonical
/// slug cannot leave a legacy non-canonical spelling rotating (and vice versa).
pub fn set_album_enabled(conn: &Connection, album_slug: &str, enabled: bool) -> CoreResult<()> {
    let stored_slugs = equivalent_saved_album_slugs(conn, album_slug)?;
    // One transaction for every spelling: autocommitting per spelling
    // could leave some equivalent rows flipped when a later update
    // failed mid-loop.
    let tx = conn.unchecked_transaction()?;
    for stored in &stored_slugs {
        tx.execute(
            "UPDATE saved_albums SET is_enabled = ?1 WHERE album_slug = ?2",
            params![i32::from(enabled), stored],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Removes a saved album (cached photos and history are kept). Every row
/// denoting the same album under canonicalization is removed, so a legacy
/// spelling cannot resurrect the album after the canonical row is deleted.
pub fn remove_saved_album(conn: &Connection, album_slug: &str) -> CoreResult<()> {
    let stored_slugs = equivalent_saved_album_slugs(conn, album_slug)?;
    // One transaction for every spelling (see `set_album_enabled`):
    // a mid-loop failure must not leave a legacy spelling undeleted.
    let tx = conn.unchecked_transaction()?;
    for stored in &stored_slugs {
        tx.execute(
            "DELETE FROM saved_albums WHERE album_slug = ?1",
            params![stored],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Slugs of albums included in the active multi-album rotation pool. Slugs
/// are canonicalized (`parse_album_slug`) and deduped: a legacy non-canonical
/// row and a canonical row for the same album contribute one canonical slug
/// (unparseable stored slugs pass through verbatim, as before).
pub fn list_enabled_album_slugs(conn: &Connection) -> CoreResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT album_slug FROM saved_albums WHERE is_enabled = 1 ORDER BY added_at, album_slug",
    )?;
    let slugs = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out: Vec<String> = Vec::new();
    for slug in slugs {
        let canonical = parse_album_slug(&slug).unwrap_or(slug);
        if !out.contains(&canonical) {
            out.push(canonical);
        }
    }
    Ok(out)
}

/// All saved albums, oldest first.
pub fn list_saved_albums(conn: &Connection) -> CoreResult<Vec<SavedAlbumRow>> {
    let mut stmt = conn.prepare(
        "SELECT album_slug, title, description, category, album_url, cover_thumbnail_url,
                cover_blurhash, image_count, is_enabled, added_at
         FROM saved_albums ORDER BY added_at, album_slug",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(SavedAlbumRow {
                album_slug: r.get(0)?,
                title: r.get(1)?,
                description: r.get(2)?,
                category: r.get(3)?,
                album_url: r.get(4)?,
                cover_thumbnail_url: r.get(5)?,
                cover_blurhash: r.get(6)?,
                image_count: r.get::<_, Option<i64>>(7)?.map(to_u32),
                is_enabled: r.get::<_, i64>(8)? != 0,
                added_at: r.get(9)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

// ---------------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------------

/// Reads a JSON setting; `None` if missing or not decodable as `T`.
pub fn get_setting<T: DeserializeOwned>(conn: &Connection, key: &str) -> CoreResult<Option<T>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
}

/// Writes (upserts) a JSON setting.
pub fn set_setting<T: Serialize>(conn: &Connection, key: &str, value: &T) -> CoreResult<()> {
    let json = serde_json::to_string(value)?;
    conn.execute(
        "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
        params![key, json],
    )?;
    Ok(())
}

/// Reads the photo-related settings, applying documented defaults.
pub fn load_photo_settings(conn: &Connection) -> CoreResult<PhotoSettings> {
    let defaults = PhotoSettings::default();
    Ok(PhotoSettings {
        filter_mode: get_setting(conn, SETTING_FILTER_MODE)?.unwrap_or(defaults.filter_mode),
        featured_only: get_setting(conn, SETTING_FEATURED_ONLY)?.unwrap_or(defaults.featured_only),
        exhaustion_auto_reset: get_setting(conn, SETTING_EXHAUSTION_AUTO_RESET)?
            .unwrap_or(defaults.exhaustion_auto_reset),
        max_cache_bytes: clamp_max_cache_bytes(
            get_setting(conn, SETTING_MAX_CACHE_BYTES)?.unwrap_or(defaults.max_cache_bytes),
        ),
    })
}

/// Persists the filter mode and featured-only flag in one transaction, so a failure
/// between the two writes cannot leave a half-applied filter.
pub fn save_photo_filter(
    conn: &Connection,
    mode: FilterMode,
    featured_only: bool,
) -> CoreResult<()> {
    let tx = conn.unchecked_transaction()?;
    set_setting(&tx, SETTING_FILTER_MODE, &mode)?;
    set_setting(&tx, SETTING_FEATURED_ONLY, &featured_only)?;
    tx.commit()?;
    Ok(())
}

/// Persists the disk cache budget (clamped to the UI contract range).
pub fn save_max_cache_bytes(conn: &Connection, max_bytes: u64) -> CoreResult<()> {
    let clamped = clamp_max_cache_bytes(max_bytes);
    set_setting(conn, SETTING_MAX_CACHE_BYTES, &clamped)
}

/// Builds the active [`PhotoFilter`] from settings + enabled albums, plus the ids on screen.
pub fn load_active_filter(
    conn: &Connection,
    required_orientation: Option<String>,
) -> CoreResult<(PhotoSettings, PhotoFilter, Vec<String>)> {
    let settings = load_photo_settings(conn)?;
    let album_slugs = if settings.filter_mode == FilterMode::Albums {
        let enabled = list_enabled_album_slugs(conn)?;
        if enabled.is_empty() {
            // Albums mode with nothing enabled must match nothing, not widen to all photos.
            vec![crate::NO_ALBUMS_SENTINEL.to_string()]
        } else {
            enabled
        }
    } else {
        Vec::new()
    };
    let filter = PhotoFilter {
        album_slugs,
        featured_only: match settings.filter_mode {
            FilterMode::All => false,
            FilterMode::Featured => true,
            FilterMode::Albums => settings.featured_only,
        },
        required_orientation,
        auto_reset_history_on_exhaustion: settings.exhaustion_auto_reset,
        // Set by the caller, which knows the displays.
        image_width: None,
    };
    let displayed = list_displayed_photo_ids(conn)?;
    Ok((settings, filter, displayed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SQLITE_SCHEMA_SQL;
    use std::sync::atomic::{AtomicU32, Ordering};

    pub(crate) struct TempDir(pub PathBuf);
    impl TempDir {
        pub fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "truongpaper-core-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(dir.join("wallpapers/photos")).unwrap();
            TempDir(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SQLITE_SCHEMA_SQL).unwrap();
        conn
    }

    #[test]
    fn photo_downloads_are_counted_per_day() {
        let conn = db();
        assert_eq!(photo_downloads_on(&conn, "2026-11-16").unwrap(), 0);
        record_photo_download(&conn, "2026-11-16").unwrap();
        record_photo_download(&conn, "2026-11-16").unwrap();
        assert_eq!(photo_downloads_on(&conn, "2026-11-16").unwrap(), 2);
        // A new day starts from zero.
        assert_eq!(photo_downloads_on(&conn, "2026-11-17").unwrap(), 0);
        record_photo_download(&conn, "2026-11-17").unwrap();
        assert_eq!(photo_downloads_on(&conn, "2026-11-17").unwrap(), 1);
        assert_eq!(local_day().len(), 10);
    }

    fn photo(id: &str, slug: &str, w: u32, h: u32, bytes: u64, at: i64) -> NewCachedPhoto {
        NewCachedPhoto {
            id: id.into(),
            rel_path: format!("wallpapers/photos/{id}.jpg"),
            album_slug: slug.into(),
            album_url: format!("https://iantruongphotography.com/album/{slug}"),
            featured: false,
            fallback_used: false,
            width: w,
            height: h,
            bytes,
            downloaded_at: at,
        }
    }

    /// Inserts a photo row and writes a matching file on disk.
    fn add(conn: &Connection, dir: &TempDir, p: &NewCachedPhoto) {
        upsert_cached_photo(conn, p).unwrap();
        std::fs::write(dir.0.join(&p.rel_path), vec![0u8; p.bytes as usize]).unwrap();
    }

    fn filter() -> PhotoFilter {
        PhotoFilter {
            auto_reset_history_on_exhaustion: true,
            ..Default::default()
        }
    }

    #[test]
    fn pop_is_fifo_and_skips_history_blacklist_and_exclusions() {
        let conn = db();
        let dir = TempDir::new();
        for (i, id) in ["a", "b", "c", "d"].iter().enumerate() {
            add(&conn, &dir, &photo(id, "album-x", 4000, 3000, 10, i as i64));
        }
        conn.execute("INSERT INTO photos_blacklist VALUES ('a', NULL, 1)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO photos_history VALUES ('b','album-x',0,'landscape',1,1)",
            [],
        )
        .unwrap();
        assert_eq!(count_unused_in_queue(&conn, &filter()).unwrap(), 2);

        let (id, path) = pop_next_queued_photo(&conn, &dir.0, &filter())
            .unwrap()
            .unwrap();
        assert_eq!(id, "c");
        assert!(path.ends_with("wallpapers/photos/c.jpg"));

        let item = pop_next_queued_photo_with_exclusions(&conn, &dir.0, &filter(), &["c".into()])
            .unwrap()
            .unwrap();
        assert_eq!(item.id, "d");
        assert!(item.file_path.starts_with(dir.0.to_str().unwrap()));
    }

    #[test]
    fn pop_heals_rows_whose_file_vanished() {
        let conn = db();
        let dir = TempDir::new();
        add(&conn, &dir, &photo("gone", "s", 10, 10, 5, 1));
        add(&conn, &dir, &photo("here", "s", 10, 10, 5, 2));
        std::fs::remove_file(dir.0.join("wallpapers/photos/gone.jpg")).unwrap();
        let (id, _) = pop_next_queued_photo(&conn, &dir.0, &filter())
            .unwrap()
            .unwrap();
        assert_eq!(id, "here");
        assert!(
            !get_cached_photo(&conn, "gone")
                .unwrap()
                .unwrap()
                .file_present
        );
    }

    #[test]
    fn filter_by_album_orientation_and_featured_uses_bound_params() {
        let conn = db();
        let dir = TempDir::new();
        add(&conn, &dir, &photo("land", "alpha", 4000, 3000, 1, 1));
        add(&conn, &dir, &photo("port", "alpha", 3000, 4000, 1, 2));
        add(&conn, &dir, &photo("beta1", "beta", 3000, 4000, 1, 3));
        conn.execute("UPDATE photos_cache SET featured = 1 WHERE id = 'port'", [])
            .unwrap();

        let mut f = filter();
        f.album_slugs = vec!["https://iantruongphotography.com/album/alpha".into()];
        f.required_orientation = Some("portrait".into());
        assert_eq!(count_unused_in_queue(&conn, &f).unwrap(), 1);
        f.featured_only = true;
        assert_eq!(count_unused_in_queue(&conn, &f).unwrap(), 1);
        f.album_slugs = vec!["beta".into()];
        assert_eq!(count_unused_in_queue(&conn, &f).unwrap(), 0);

        // Invalid slugs match nothing instead of widening to "all albums".
        f.featured_only = false;
        f.required_orientation = None;
        f.album_slugs = vec!["x'); DROP TABLE photos_cache;--".into()];
        assert_eq!(count_unused_in_queue(&conn, &f).unwrap(), 0);
        assert_eq!(
            list_unused_queue(&conn, &dir.0, &filter()).unwrap().len(),
            3
        );
    }

    #[test]
    fn mark_shown_writes_history_and_removes_from_queue() {
        let mut conn = db();
        let dir = TempDir::new();
        add(&conn, &dir, &photo("p1", "s", 4000, 3000, 1, 1));
        mark_photo_shown(&mut conn, "p1").unwrap();
        let row = get_cached_photo(&conn, "p1").unwrap().unwrap();
        assert!(row.last_shown_at.is_some());
        assert_eq!(row.shown_count, 1);
        let first = get_history_entry(&conn, "p1").unwrap().unwrap();
        assert_eq!(first.orientation, "landscape");
        assert_eq!(count_unused_in_queue(&conn, &filter()).unwrap(), 0);
        mark_photo_shown(&mut conn, "p1").unwrap();
        assert_eq!(
            get_cached_photo(&conn, "p1").unwrap().unwrap().shown_count,
            2
        );
        assert_eq!(history_count(&conn).unwrap(), 1);
        mark_photo_shown(&mut conn, "missing").unwrap();
        assert_eq!(history_count(&conn).unwrap(), 1);
    }

    #[test]
    fn classify_distinguishes_queue_history_blacklist_orientation() {
        let mut conn = db();
        let dir = TempDir::new();
        add(&conn, &dir, &photo("queued", "s", 4000, 3000, 1, 1));
        add(&conn, &dir, &photo("seen", "s", 4000, 3000, 1, 2));
        mark_photo_shown(&mut conn, "seen").unwrap();
        conn.execute("INSERT INTO photos_blacklist VALUES ('bad', 's', 1)", [])
            .unwrap();
        // Evicted from disk but still in history.
        conn.execute(
            "INSERT INTO photos_history VALUES ('evicted','s',0,'landscape',1,1)",
            [],
        )
        .unwrap();

        let c = |id: &str, w, h, o: Option<&str>, d: &[String]| {
            classify_candidate(&conn, id, w, h, o, d).unwrap()
        };
        assert_eq!(
            c("queued", None, None, None, &[]),
            CandidateStatus::AlreadyInUnusedQueue
        );
        assert_eq!(
            c("seen", None, None, None, &[]),
            CandidateStatus::AlreadyInHistory
        );
        assert_eq!(
            c("evicted", None, None, None, &[]),
            CandidateStatus::AlreadyInHistory
        );
        assert_eq!(
            c("bad", None, None, None, &[]),
            CandidateStatus::Blacklisted
        );
        assert_eq!(
            c("new", Some(3000), Some(4000), Some("landscape"), &[]),
            CandidateStatus::OrientationMismatch
        );
        assert_eq!(
            c("new", Some(4000), Some(3000), Some("landscape"), &[]),
            CandidateStatus::UniqueAndUnseen
        );
        // Non-canonical required orientations canonicalize via
        // `PhotoFilter::orientation()`: anything but "portrait" is
        // landscape (matching the SQL queue filter), not a universal
        // mismatch.
        assert_eq!(
            c("new", Some(4000), Some(3000), Some("garbage"), &[]),
            CandidateStatus::UniqueAndUnseen
        );
        assert_eq!(
            c("new", Some(3000), Some(4000), Some("garbage"), &[]),
            CandidateStatus::OrientationMismatch
        );
        assert_eq!(
            c("new", Some(3000), Some(4000), Some("PORTRAIT"), &[]),
            CandidateStatus::OrientationMismatch,
            "only the exact \"portrait\" spelling is portrait, as in PhotoFilter::orientation()"
        );
        // Orientation is only checked when dimensions are known.
        assert_eq!(
            c("new", None, None, Some("portrait"), &[]),
            CandidateStatus::UniqueAndUnseen
        );
        // Zero API dimensions are unknown too (like the cached branch):
        // (0, 4000) must not read as known portrait vs a landscape
        // requirement, and (4000, 0) must not read as known landscape
        // vs a portrait requirement.
        assert_eq!(
            c("new", Some(0), Some(4000), Some("landscape"), &[]),
            CandidateStatus::UniqueAndUnseen
        );
        assert_eq!(
            c("new", Some(4000), Some(0), Some("portrait"), &[]),
            CandidateStatus::UniqueAndUnseen
        );
        assert_eq!(
            c("new", Some(0), Some(0), Some("portrait"), &[]),
            CandidateStatus::UniqueAndUnseen
        );
        // The deck clause treats zero dims as unknown the same way
        // (both orientations fall through to the pass-through ELSE).
        for req in ["landscape", "portrait"] {
            let clause = deck_orientation_clause(&PhotoFilter {
                required_orientation: Some(req.into()),
                ..PhotoFilter::default()
            });
            assert!(
                clause.contains("d.width > 0") && clause.contains("d.height > 0"),
                "{req} deck clause must skip zero dims: {clause}"
            );
        }
        // A cached row's effective (EXIF-rotated) dimensions win over the
        // raw API dimensions: cached portrait 3000x4000 vs API landscape
        // 4000x3000.
        add(&conn, &dir, &photo("rotated", "s", 3000, 4000, 1, 3));
        assert_eq!(
            c("rotated", Some(4000), Some(3000), Some("landscape"), &[]),
            CandidateStatus::OrientationMismatch,
            "effective cached dims are portrait, whatever the API dims say"
        );
        assert_eq!(
            c("rotated", Some(4000), Some(3000), Some("portrait"), &[]),
            CandidateStatus::AlreadyInUnusedQueue,
            "portrait matches the effective cached dims, then the queue check applies"
        );
        // An on-screen photo counts as "already queued", even though it is in history.
        assert_eq!(
            c("seen", None, None, None, &["seen".into()]),
            CandidateStatus::AlreadyInUnusedQueue
        );
    }

    #[test]
    fn eviction_deletes_oldest_shown_files_and_preserves_history() {
        let mut conn = db();
        let dir = TempDir::new();
        for (i, id) in ["old", "mid", "fav", "shown_now", "queued"]
            .iter()
            .enumerate()
        {
            add(&conn, &dir, &photo(id, "s", 4000, 3000, 100, i as i64));
        }
        for id in ["old", "mid", "fav", "shown_now"] {
            mark_photo_shown(&mut conn, id).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        set_favorite(&conn, "fav", true).unwrap();

        // Evictable bytes = 400 (queued + old + mid + shown_now); budget 250, incoming 100 => free 250.
        let evicted = evict_old_cached_files_preserving_history(
            &conn,
            &dir.0,
            100,
            250,
            &["shown_now".to_string()],
        )
        .unwrap();
        assert_eq!(evicted, vec!["old".to_string(), "mid".to_string()]);
        for id in &evicted {
            assert!(!dir.0.join(format!("wallpapers/photos/{id}.jpg")).exists());
            assert!(!get_cached_photo(&conn, id).unwrap().unwrap().file_present);
            assert!(
                get_history_entry(&conn, id).unwrap().is_some(),
                "history kept"
            );
        }
        for id in ["fav", "shown_now", "queued"] {
            assert!(dir.0.join(format!("wallpapers/photos/{id}.jpg")).exists());
            assert!(get_cached_photo(&conn, id).unwrap().unwrap().file_present);
        }
        assert_eq!(history_count(&conn).unwrap(), 4);

        // Under budget => nothing happens.
        let none =
            evict_old_cached_files_preserving_history(&conn, &dir.0, 0, 10_000, &[]).unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn plan_eviction_ignores_favorite_and_orphan_previews() {
        let mut conn = db();
        let dir = TempDir::new();
        for (i, id) in ["cand1", "cand2", "fav"].iter().enumerate() {
            add(&conn, &dir, &photo(id, "s", 4000, 3000, 100, i as i64));
        }
        for id in ["cand1", "cand2", "fav"] {
            mark_photo_shown(&mut conn, id).unwrap();
        }
        set_favorite(&conn, "fav", true).unwrap();
        // Deterministic candidate order (oldest shown first).
        for (id, shown_at) in [("cand1", 1), ("cand2", 2), ("fav", 3)] {
            conn.execute(
                "UPDATE photos_cache SET last_shown_at = ?1 WHERE id = ?2",
                params![shown_at, id],
            )
            .unwrap();
        }
        let photos_dir = dir.0.join("wallpapers/photos");
        for (id, size) in [("cand1", 10usize), ("cand2", 10), ("fav", 1000)] {
            std::fs::write(
                photos_dir.join(format!("{id}.preview-v1.jpg")),
                vec![0u8; size],
            )
            .unwrap();
        }
        std::fs::write(photos_dir.join("orphan.preview-v1.jpg"), vec![0u8; 1000]).unwrap();

        // Non-favorite finals (200) + their previews (20) = 220 against a
        // 150 budget frees 70, which cand1 alone credits (100 + 10). The
        // favorite's and orphan's 1000-byte previews must not inflate
        // `bytes_to_free` into evicting cand2 as well.
        let plan = plan_cache_eviction(&conn, &dir.0, 0, 150, &[]).unwrap();
        let ids: Vec<&str> = plan.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["cand1"]);
    }

    #[test]
    fn plan_eviction_ignores_favorite_orphan_and_absent_kept_copies() {
        let mut conn = db();
        let dir = TempDir::new();
        for (i, id) in ["cand1", "cand2", "fav", "gone"].iter().enumerate() {
            add(&conn, &dir, &photo(id, "s", 4000, 3000, 100, i as i64));
        }
        for id in ["cand1", "cand2", "fav"] {
            mark_photo_shown(&mut conn, id).unwrap();
        }
        set_favorite(&conn, "fav", true).unwrap();
        mark_file_evicted(&conn, "gone").unwrap();
        for (id, shown_at) in [("cand1", 1), ("cand2", 2)] {
            conn.execute(
                "UPDATE photos_cache SET last_shown_at = ?1 WHERE id = ?2",
                params![shown_at, id],
            )
            .unwrap();
        }
        let photos_dir = dir.0.join("wallpapers/photos");
        for (name, size) in [
            ("cand1.jpg.kept", 10usize),
            ("cand2.jpg.kept", 10),
            ("fav.jpg.kept", 1000),
            ("gone.jpg.kept", 1000),
            ("orphan.jpg.kept", 1000),
        ] {
            std::fs::write(photos_dir.join(name), vec![0u8; size]).unwrap();
        }

        // Non-favorite present finals (cand1+cand2 = 200; `gone` is
        // file_present=0) + their kept copies (20) = 220 against a 150
        // budget frees 70, which cand1 alone
        // credits (100 + 10). The favorite's, the absent row's and the
        // orphan's 1000-byte kept copies must not inflate `bytes_to_free`
        // into evicting cand2 as well.
        let plan = plan_cache_eviction(&conn, &dir.0, 0, 150, &[]).unwrap();
        let ids: Vec<&str> = plan.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["cand1"]);
    }

    #[test]
    fn unlocked_eviction_restore_does_not_resurrect_a_blacklisted_row() {
        let mut conn = db();
        let dir = TempDir::new();
        add(&conn, &dir, &photo("locked", "s", 1, 1, 100, 1));
        mark_photo_shown(&mut conn, "locked").unwrap();
        let final_path = dir.0.join("wallpapers/photos/locked.jpg");
        // Blacklisted rows are now excluded from the eviction plan and
        // its totals outright, so the claim-flip/restore race this test
        // pins is exercised directly on `restore_eviction_claim`: the
        // row is claim-flipped to absent, a blacklist row lands before
        // the restore, and the restore must not flip it back to present.
        mark_file_evicted(&conn, "locked").unwrap();
        conn.execute("INSERT INTO photos_blacklist VALUES ('locked', 's', 1)", [])
            .unwrap();
        let shared = Arc::new(Mutex::new(conn));
        restore_eviction_claim(&shared, "locked", &final_path);
        let conn = shared.lock();
        assert!(
            !get_cached_photo(&conn, "locked")
                .unwrap()
                .unwrap()
                .file_present,
            "restore must not flip a blacklisted row back to present"
        );
    }

    #[test]
    fn unlocked_eviction_matches_locked_behavior() {
        let mut conn = db();
        let dir = TempDir::new();
        add(&conn, &dir, &photo("a", "s", 1, 1, 100, 1));
        add(&conn, &dir, &photo("b", "s", 1, 1, 100, 2));
        mark_photo_shown(&mut conn, "a").unwrap();
        let shared = Arc::new(Mutex::new(conn));
        let evicted =
            evict_old_cached_files_preserving_history_unlocked(&shared, &dir.0, 0, 100, &[])
                .unwrap();
        assert_eq!(evicted, vec!["a".to_string()]);
        assert!(!dir.0.join("wallpapers/photos/a.jpg").exists());
        assert!(dir.0.join("wallpapers/photos/b.jpg").exists());
    }

    #[test]
    fn unlocked_eviction_continues_past_a_failed_removal_in_the_same_call() {
        let mut conn = db();
        let dir = TempDir::new();
        for (i, id) in ["a", "b", "c"].iter().enumerate() {
            add(&conn, &dir, &photo(id, "s", 1, 1, 100, i as i64));
            mark_photo_shown(&mut conn, id).unwrap();
        }
        for (id, shown_at) in [("a", 1), ("b", 2), ("c", 3)] {
            conn.execute(
                "UPDATE photos_cache SET last_shown_at = ?1 WHERE id = ?2",
                params![shown_at, id],
            )
            .unwrap();
        }
        // The oldest candidate's removal fails (final path is a directory).
        // The first plan picks only "a" (300 bytes against a 200 budget);
        // the same call must re-plan past it and evict "b" instead.
        let a_path = dir.0.join("wallpapers/photos/a.jpg");
        std::fs::remove_file(&a_path).unwrap();
        std::fs::create_dir(&a_path).unwrap();
        let shared = Arc::new(Mutex::new(conn));
        let evicted =
            evict_old_cached_files_preserving_history_unlocked(&shared, &dir.0, 0, 200, &[])
                .unwrap();
        assert_eq!(evicted, vec!["b".to_string()]);
        let conn = shared.lock();
        assert!(
            get_cached_photo(&conn, "a").unwrap().unwrap().file_present,
            "failed removal restores the row to present"
        );
        assert!(
            !get_cached_photo(&conn, "b").unwrap().unwrap().file_present,
            "the replacement candidate was evicted"
        );
        assert!(
            get_cached_photo(&conn, "c").unwrap().unwrap().file_present,
            "budget met after b: c stays"
        );
    }

    #[test]
    fn unlocked_eviction_claimed_sink_reports_part_failed_pass_claims() {
        // Slice-97 claimed-sink leg: the claimed sink reports every
        // id THIS pass claimed — including the first candidate whose
        // removal then failed (its claim landed, row restored) —
        // so a caller restoring survivors after a part-failed pass
        // scopes candidates to claimed-only, never wider.
        let mut conn = db();
        let dir = TempDir::new();
        for (i, id) in ["a", "b", "c"].iter().enumerate() {
            add(&conn, &dir, &photo(id, "s", 1, 1, 100, i as i64));
            mark_photo_shown(&mut conn, id).unwrap();
        }
        for (id, shown_at) in [("a", 1), ("b", 2), ("c", 3)] {
            conn.execute(
                "UPDATE photos_cache SET last_shown_at = ?1 WHERE id = ?2",
                params![shown_at, id],
            )
            .unwrap();
        }
        // The oldest candidate's removal fails (final path is a directory).
        let a_path = dir.0.join("wallpapers/photos/a.jpg");
        std::fs::remove_file(&a_path).unwrap();
        std::fs::create_dir(&a_path).unwrap();
        let shared = Arc::new(Mutex::new(conn));
        let claimed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let evicted = evict_old_cached_files_preserving_history_unlocked_with_claimed(
            &shared,
            &dir.0,
            0,
            200,
            &[],
            &claimed,
        )
        .unwrap();
        assert_eq!(evicted, vec!["b".to_string()]);
        let claimed_ids = claimed.lock().clone();
        assert_eq!(
            claimed_ids,
            ["a".to_string(), "b".to_string()],
            "sink holds the failed candidate's claim too, in claim order"
        );
        let conn = shared.lock();
        assert!(
            get_cached_photo(&conn, "a").unwrap().unwrap().file_present,
            "failed removal restores the row to present"
        );
        assert!(get_cached_photo(&conn, "c").unwrap().unwrap().file_present);
    }

    #[test]
    fn locked_eviction_continues_past_a_failed_removal_in_the_same_call() {
        let mut conn = db();
        let dir = TempDir::new();
        for (i, id) in ["a", "b", "c"].iter().enumerate() {
            add(&conn, &dir, &photo(id, "s", 1, 1, 100, i as i64));
            mark_photo_shown(&mut conn, id).unwrap();
        }
        for (id, shown_at) in [("a", 1), ("b", 2), ("c", 3)] {
            conn.execute(
                "UPDATE photos_cache SET last_shown_at = ?1 WHERE id = ?2",
                params![shown_at, id],
            )
            .unwrap();
        }
        // The oldest candidate's removal fails (final path is a directory).
        // The first plan picks only "a" (300 bytes against a 200 budget);
        // the same call must re-plan past it and evict "b" instead.
        let a_path = dir.0.join("wallpapers/photos/a.jpg");
        std::fs::remove_file(&a_path).unwrap();
        std::fs::create_dir(&a_path).unwrap();
        let evicted =
            evict_old_cached_files_preserving_history(&conn, &dir.0, 0, 200, &[]).unwrap();
        assert_eq!(evicted, vec!["b".to_string()]);
        assert!(
            get_cached_photo(&conn, "a").unwrap().unwrap().file_present,
            "failed removal leaves the row present"
        );
        assert!(
            !get_cached_photo(&conn, "b").unwrap().unwrap().file_present,
            "the replacement candidate was evicted"
        );
        assert!(
            get_cached_photo(&conn, "c").unwrap().unwrap().file_present,
            "budget met after b: c stays"
        );
    }

    #[test]
    fn unlocked_eviction_sibling_failure_does_not_resurrect_the_row() {
        let mut conn = db();
        let dir = TempDir::new();
        add(&conn, &dir, &photo("a", "s", 1, 1, 100, 0));
        mark_photo_shown(&mut conn, "a").unwrap();
        // The final file is removable but its preview path is a
        // directory: removal surfaces false with the final actually
        // gone. The claimed row must stay evicted, not flip back to
        // present claiming a deleted final.
        let final_path = dir.0.join("wallpapers/photos/a.jpg");
        std::fs::create_dir(photo_preview_path(&final_path)).unwrap();
        let shared = Arc::new(Mutex::new(conn));
        let evicted =
            evict_old_cached_files_preserving_history_unlocked(&shared, &dir.0, 0, 0, &[]).unwrap();
        assert_eq!(evicted, vec!["a".to_string()]);
        assert!(!final_path.exists(), "the final itself was removed");
        let conn = shared.lock();
        assert!(
            !get_cached_photo(&conn, "a").unwrap().unwrap().file_present,
            "sibling-only failure keeps the row evicted"
        );
    }

    #[test]
    fn preview_bytes_include_the_fp_sidecar() {
        let conn = db();
        let dir = TempDir::new();
        add(&conn, &dir, &photo("a", "s", 1, 1, 100, 0));
        add(&conn, &dir, &photo("fav", "s", 1, 1, 100, 1));
        set_favorite(&conn, "fav", true).unwrap();
        let photos = dir.0.join("wallpapers/photos");
        for id in ["a", "fav"] {
            let final_path = photos.join(format!("{id}.jpg"));
            std::fs::write(photo_preview_path(&final_path), vec![0u8; 10]).unwrap();
            std::fs::write(photo_preview_fingerprint_path(&final_path), vec![0u8; 7]).unwrap();
        }
        // Only the non-favorite row's preview + .fp count (10 + 7).
        assert_eq!(preview_files_bytes(&conn, &dir.0).unwrap(), 17);
    }

    #[test]
    fn blacklist_purges_pending_favorites_and_upsert_rechecks_the_blacklist() {
        let conn = db();
        let dir = TempDir::new();
        let pending = |conn: &Connection| -> Vec<String> {
            // Exact read: a failed get_setting must fail the test, not
            // masquerade as an empty pending list (masking a purge bug).
            get_setting(conn, SETTING_PENDING_FAVORITES)
                .expect("pending favorites read")
                .unwrap_or_default()
        };
        // A pending favorite for a not-yet-downloaded photo.
        restore_favorites(&conn, &["pend".to_string()]).unwrap();
        assert_eq!(pending(&conn), vec!["pend".to_string()]);
        // Blacklisting purges the pending id in the same transaction.
        blacklist_photo(&conn, &dir.0, "pend").unwrap();
        assert!(pending(&conn).is_empty(), "blacklist purges pending");
        // A restore naming the blacklisted id purges (never re-adds) it.
        set_setting(&conn, SETTING_PENDING_FAVORITES, &vec!["pend".to_string()]).unwrap();
        restore_favorites(&conn, &["pend".to_string()]).unwrap();
        assert!(
            pending(&conn).is_empty(),
            "restore purges blacklisted pending"
        );
        // Even a pending id that slipped back in is rechecked at
        // consume time: the download lands present but not favorite,
        // and the pending id is consumed.
        set_setting(&conn, SETTING_PENDING_FAVORITES, &vec!["pend".to_string()]).unwrap();
        upsert_cached_photo(&conn, &photo("pend", "s", 1, 1, 10, 2)).unwrap();
        assert!(
            !get_cached_photo(&conn, "pend")
                .unwrap()
                .unwrap()
                .is_favorite,
            "blacklisted download stays unfavorited"
        );
        assert!(pending(&conn).is_empty(), "pending id consumed");
    }

    #[test]
    fn try_remove_takes_fp_sidecar_and_surfaces_surviving_siblings() {
        let dir = TempDir::new();
        let photos = dir.0.join("wallpapers/photos");
        let final_path = photos.join("x.jpg");
        std::fs::write(&final_path, b"final").unwrap();
        std::fs::write(photo_preview_path(&final_path), b"preview").unwrap();
        std::fs::write(photo_preview_fingerprint_path(&final_path), b"fp").unwrap();
        std::fs::write(photo_kept_path(&final_path), b"kept").unwrap();
        std::fs::write(photos.join("x.jpg.kept-123-1"), b"kept-alt").unwrap();
        assert!(try_remove_cached_photo_files(&final_path));
        assert!(!final_path.exists());
        assert!(!photo_preview_path(&final_path).exists());
        assert!(!photo_preview_fingerprint_path(&final_path).exists());
        assert!(!photo_kept_path(&final_path).exists());
        assert!(!photos.join("x.jpg.kept-123-1").exists());

        // A surviving sibling (preview path is a directory) surfaces as
        // false instead of a silent success.
        let final_path = photos.join("y.jpg");
        std::fs::write(&final_path, b"final").unwrap();
        std::fs::create_dir(photo_preview_path(&final_path)).unwrap();
        assert!(!try_remove_cached_photo_files(&final_path));
        assert!(!final_path.exists(), "the final itself was removed");
        assert!(photo_preview_path(&final_path).exists());
    }

    #[test]
    fn eviction_skips_a_file_path_escaping_the_photos_root() {
        let mut conn = db();
        let dir = TempDir::new();
        let outside = dir.0.join("outside.jpg");
        std::fs::write(&outside, b"keep me").unwrap();
        let mut escaped = photo("esc", "s", 10, 10, 7, 1);
        escaped.rel_path = "wallpapers/photos/../../outside.jpg".into();
        upsert_cached_photo(&conn, &escaped).unwrap();
        mark_photo_shown(&mut conn, "esc").unwrap();
        let evicted =
            evict_old_cached_files_preserving_history(&conn, &dir.0, 100, 0, &[]).unwrap();
        assert!(outside.exists(), "an escaping file_path is never deleted");
        assert!(
            evicted.is_empty(),
            "the skipped row is not reported evicted"
        );
        assert!(
            get_cached_photo(&conn, "esc")
                .unwrap()
                .unwrap()
                .file_present,
            "the row stays present for a later, confined tally"
        );
    }

    #[test]
    fn restore_favorites_skips_blacklisted_photos() {
        let conn = db();
        let dir = TempDir::new();
        add(&conn, &dir, &photo("fav-ok", "s", 1, 1, 10, 1));
        add(&conn, &dir, &photo("fav-bad", "s", 1, 1, 10, 2));
        blacklist_photo(&conn, &dir.0, "fav-bad").unwrap();
        // A blacklisted id with no cache row must not become pending either.
        conn.execute(
            "INSERT INTO photos_blacklist VALUES ('fav-ghost', 's', 1)",
            [],
        )
        .unwrap();
        restore_favorites(
            &conn,
            &[
                "fav-ok".to_string(),
                "fav-bad".to_string(),
                "fav-ghost".to_string(),
            ],
        )
        .unwrap();
        assert!(
            get_cached_photo(&conn, "fav-ok")
                .unwrap()
                .unwrap()
                .is_favorite
        );
        assert!(
            !get_cached_photo(&conn, "fav-bad")
                .unwrap()
                .unwrap()
                .is_favorite,
            "blacklisted row stays unfavorited"
        );
        let pending: Vec<String> = get_setting(&conn, SETTING_PENDING_FAVORITES)
            .expect("pending favorites read")
            .unwrap_or_default();
        assert!(
            !pending.contains(&"fav-bad".to_string())
                && !pending.contains(&"fav-ghost".to_string()),
            "blacklisted ids never become pending favorites: {pending:?}"
        );
    }

    #[test]
    fn reset_history_preserves_displayed_and_requeues_cached_files() {
        let mut conn = db();
        let dir = TempDir::new();
        for (i, id) in ["a", "b", "c"].iter().enumerate() {
            add(&conn, &dir, &photo(id, "album-x", 4000, 3000, 10, i as i64));
        }
        add(&conn, &dir, &photo("other", "album-y", 4000, 3000, 10, 9));
        for id in ["a", "b", "c", "other"] {
            mark_photo_shown(&mut conn, id).unwrap();
        }
        // "b" was evicted from disk: history is reset but it cannot be requeued.
        std::fs::remove_file(dir.0.join("wallpapers/photos/b.jpg")).unwrap();
        mark_file_evicted(&conn, "b").unwrap();

        let mut f = filter();
        f.album_slugs = vec!["album-x".into()];
        let requeued = reset_exhausted_filter_history(&mut conn, &f, &["c".to_string()]).unwrap();
        assert_eq!(
            requeued, 1,
            "only 'a' is on disk, not on screen and was shown"
        );

        assert!(get_history_entry(&conn, "a").unwrap().is_none());
        assert!(get_history_entry(&conn, "b").unwrap().is_none());
        assert!(
            get_history_entry(&conn, "c").unwrap().is_some(),
            "on-screen id kept"
        );
        assert!(
            get_history_entry(&conn, "other").unwrap().is_some(),
            "other album untouched"
        );
        assert!(
            get_cached_photo(&conn, "a")
                .unwrap()
                .unwrap()
                .last_shown_at
                .is_some(),
            "last_shown_at survives a reset so recency ordering still works"
        );
        assert!(get_cached_photo(&conn, "c")
            .unwrap()
            .unwrap()
            .last_shown_at
            .is_some());
        assert_eq!(count_unused_in_queue(&conn, &f).unwrap(), 1);
    }

    #[test]
    fn reset_preserves_photos_assigned_in_monitor_assignments() {
        let mut conn = db();
        let dir = TempDir::new();
        for (i, id) in ["a", "b"].iter().enumerate() {
            add(&conn, &dir, &photo(id, "album-x", 4000, 3000, 10, i as i64));
        }
        for id in ["a", "b"] {
            mark_photo_shown(&mut conn, id).unwrap();
        }
        // "b" is on screen per the persisted assignment, but the caller
        // passes no displayed ids: the in-transaction union must keep it.
        assign_photo_to_monitor(&conn, "M1", "b").unwrap();

        let mut f = filter();
        f.album_slugs = vec!["album-x".into()];
        let requeued = reset_exhausted_filter_history(&mut conn, &f, &[]).unwrap();
        assert_eq!(requeued, 1, "only the unassigned shown photo requeues");
        assert!(get_history_entry(&conn, "a").unwrap().is_none());
        assert!(
            get_history_entry(&conn, "b").unwrap().is_some(),
            "assigned (on-screen) photo history survives the reset"
        );
        assert_eq!(count_unused_in_queue(&conn, &f).unwrap(), 1);
    }

    #[test]
    fn reset_rederives_filter_columns_from_cache_not_history_snapshot() {
        let mut conn = db();
        let dir = TempDir::new();
        // Shown while not featured / in album-x; the cache row is refreshed
        // afterwards, so the history snapshot no longer matches the filter.
        add(&conn, &dir, &photo("a", "album-x", 4000, 3000, 10, 1));
        add(&conn, &dir, &photo("b", "album-x", 4000, 3000, 10, 2));
        mark_photo_shown(&mut conn, "a").unwrap();
        mark_photo_shown(&mut conn, "b").unwrap();
        refresh_cached_photo_metadata(&conn, "a", "album-y", "https://example/a", true).unwrap();
        // "b" stays non-featured in the cache (and in its snapshot).

        let mut f = filter();
        f.featured_only = true;
        let requeued = reset_exhausted_filter_history(&mut conn, &f, &[]).unwrap();
        assert_eq!(requeued, 1, "only the now-featured cached photo requeues");
        assert!(
            get_history_entry(&conn, "a").unwrap().is_none(),
            "cache reclassification must not strand the photo in history"
        );
        assert!(
            get_history_entry(&conn, "b").unwrap().is_some(),
            "a photo the cache does not match is not reset by this filter"
        );
    }

    #[test]
    fn sync_photo_deck_reclassifies_shown_cached_photos_for_history_reset() {
        let mut conn = db();
        let dir = TempDir::new();
        // Shown while portrait (cached EXIF-rotated dims 3000x4000),
        // unfeatured, in album-x. The API entry's raw dims are landscape
        // (4000x3000): orientation must follow the effective cached dims
        // stored in the deck, not the API dims.
        add(&conn, &dir, &photo("a", "album-x", 3000, 4000, 10, 1));
        mark_photo_shown(&mut conn, "a").unwrap();

        let mut entry = deck_entry("a");
        entry.album_slug = "album-y".into();
        entry.album_url = "https://iantruongphotography.com/album/album-y".into();
        entry.featured = true;
        entry.width = Some(4000);
        entry.height = Some(3000);
        sync_photo_deck(&mut conn, "f=0;a=", &[entry], 7).unwrap();

        let row = get_cached_photo(&conn, "a").unwrap().unwrap();
        assert!(
            row.featured,
            "featured reclassification reaches the cache row"
        );
        assert_eq!(row.album_slug, "album-y");
        assert!(row.album_url.ends_with("album-y"));
        assert_eq!(row.orientation, "portrait");

        // The history reset re-derives its filter from the cache row, so the
        // new classification must let this photo be requeued.
        let mut f = filter();
        f.featured_only = true;
        f.album_slugs = vec!["album-y".into()];
        f.required_orientation = Some("portrait".into());
        let requeued = reset_exhausted_filter_history(&mut conn, &f, &[]).unwrap();
        assert_eq!(requeued, 1);
        assert!(get_history_entry(&conn, "a").unwrap().is_none());

        // Unknown API dimensions keep the cached effective orientation.
        let mut entry = deck_entry("a");
        entry.album_slug = "album-y".into();
        entry.featured = true;
        entry.width = None;
        entry.height = None;
        sync_photo_deck(&mut conn, "f=0;a=", &[entry], 8).unwrap();
        assert_eq!(
            get_cached_photo(&conn, "a").unwrap().unwrap().orientation,
            "portrait"
        );
    }

    #[test]
    fn after_reset_requeued_photos_run_full_pass_without_repeats() {
        let mut conn = db();
        let dir = TempDir::new();
        for (i, id) in ["a", "b", "c", "d"].iter().enumerate() {
            add(&conn, &dir, &photo(id, "s", 4000, 3000, 10, i as i64));
        }
        for id in ["a", "b", "c", "d"] {
            mark_photo_shown(&mut conn, id).unwrap();
        }
        reset_exhausted_filter_history(&mut conn, &filter(), &["d".to_string()]).unwrap();
        assert_eq!(count_unused_in_queue(&conn, &filter()).unwrap(), 3);
        let mut seen = Vec::new();
        while let Some((id, _)) = pop_next_queued_photo(&conn, &dir.0, &filter()).unwrap() {
            mark_photo_shown(&mut conn, &id).unwrap();
            seen.push(id);
        }
        seen.sort();
        assert_eq!(
            seen,
            vec!["a", "b", "c"],
            "every non-displayed photo is shown once before repeating"
        );
    }

    #[test]
    fn photo_deck_sync_and_reshuffle_cover_full_pool_without_repeats() {
        let mut conn = db();
        let dir = TempDir::new();
        let mut f = filter();
        f.featured_only = true;
        f.required_orientation = Some("landscape".into());
        let key = f.deck_key();

        let entries: Vec<DeckPhotoEntry> = (0..5)
            .map(|i| DeckPhotoEntry {
                id: format!("p{i}"),
                album_slug: "s".into(),
                album_url: "https://iantruongphotography.com/album/s".into(),
                image_url: format!("https://photos-api.iantruongphotography.com/v1/images/{i}"),
                // Make p4 portrait so orientation filtering skips it.
                width: Some(if i == 4 { 3000 } else { 4000 }),
                height: Some(if i == 4 { 4000 } else { 3000 }),
                bytes: 1000,
                featured: true,
                fallback_used: false,
            })
            .collect();
        assert_eq!(sync_photo_deck(&mut conn, &key, &entries, 100).unwrap(), 5);
        assert_eq!(photo_deck_refreshed_at(&conn, &key).unwrap(), Some(100));
        assert_eq!(count_eligible_in_deck(&conn, &f, &[]).unwrap(), 4);

        let cands = next_deck_candidates(&conn, &dir.0, &f, &[], 10).unwrap();
        assert_eq!(cands.len(), 4);
        assert!(cands
            .iter()
            .all(|c| c.entry.id != "p4" && !c.already_on_disk));

        // Walk all 4 landscape photos, marking each shown.
        let mut first_pass = Vec::new();
        for c in &cands {
            let mut p = photo(&c.entry.id, "s", 4000, 3000, 10, 1);
            p.featured = true;
            add(&conn, &dir, &p);
            set_cached_photo_shuffle_order(&conn, &c.entry.id, c.sort_order).unwrap();
            mark_photo_shown(&mut conn, &c.entry.id).unwrap();
            first_pass.push(c.entry.id.clone());
        }
        assert!(next_deck_candidates(&conn, &dir.0, &f, &[], 5)
            .unwrap()
            .is_empty());

        // Reset preserving last displayed photo: remaining 3 return as already_on_disk.
        let last = first_pass.last().unwrap().clone();
        reset_exhausted_filter_history(&mut conn, &f, std::slice::from_ref(&last)).unwrap();
        let next =
            next_deck_candidates(&conn, &dir.0, &f, std::slice::from_ref(&last), 10).unwrap();
        assert_eq!(next.len(), 3);
        assert!(next.iter().all(|c| c.already_on_disk && c.entry.id != last));
    }

    #[test]
    fn partial_deck_sync_merges_without_deleting_tail_or_stamping() {
        let mut conn = db();
        let key = "f=0;a=";
        sync_photo_deck(
            &mut conn,
            key,
            &[deck_entry("p0"), deck_entry("p1"), deck_entry("p2")],
            100,
        )
        .unwrap();
        // Partial: p0 refreshed + new p3; p1/p2 never fetched this round.
        let mut refreshed = deck_entry("p0");
        refreshed.image_url = "https://photos-api.iantruongphotography.com/v1/images/p0-new".into();
        assert_eq!(
            sync_photo_deck_partial(&mut conn, key, &[refreshed, deck_entry("p3")]).unwrap(),
            2
        );
        assert_eq!(
            photo_deck_count(&conn, key).unwrap(),
            4,
            "tail preserved + new merged"
        );
        assert_eq!(
            photo_deck_refreshed_at(&conn, key).unwrap(),
            Some(100),
            "partial sync leaves the freshness stamp untouched"
        );
        // A later complete sync reconciles deletions and stamps.
        sync_photo_deck(&mut conn, key, &[deck_entry("p0"), deck_entry("p3")], 200).unwrap();
        assert_eq!(photo_deck_count(&conn, key).unwrap(), 2);
        assert_eq!(photo_deck_refreshed_at(&conn, key).unwrap(), Some(200));
    }

    #[test]
    fn pending_favorites_salvage_applies_at_upsert_and_blacklist() {
        let conn = db();
        let dir = TempDir::new();
        let raw_pending = |conn: &Connection| -> String {
            conn.query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                params![SETTING_PENDING_FAVORITES],
                |r| r.get(0),
            )
            .unwrap()
        };
        // Mixed-type blob: strict Vec<String> parse fails, string ids salvage.
        conn.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, '[\"pend-upsert\", 7, \"pend-blacklist\"]')",
            params![SETTING_PENDING_FAVORITES],
        )
        .unwrap();
        upsert_cached_photo(&conn, &photo("pend-upsert", "s", 1, 1, 10, 2)).unwrap();
        assert!(
            get_cached_photo(&conn, "pend-upsert")
                .unwrap()
                .unwrap()
                .is_favorite,
            "salvaged pending id fires at upsert"
        );
        assert_eq!(raw_pending(&conn), r#"["pend-blacklist"]"#);
        blacklist_photo(&conn, &dir.0, "pend-blacklist").unwrap();
        assert_eq!(
            raw_pending(&conn),
            "[]",
            "blacklist purges salvaged pending id"
        );
        // Unsalvageable blob: preserved untouched by both paths.
        conn.execute(
            "UPDATE settings SET value_json = 'not json' WHERE key = ?1",
            params![SETTING_PENDING_FAVORITES],
        )
        .unwrap();
        upsert_cached_photo(&conn, &photo("other", "s", 1, 1, 10, 3)).unwrap();
        assert_eq!(raw_pending(&conn), "not json");
        blacklist_photo(&conn, &dir.0, "other").unwrap();
        assert_eq!(raw_pending(&conn), "not json");
    }

    #[test]
    fn confined_missing_path_requires_actual_absence() {
        let dir = TempDir::new();
        let photos = dir.0.join("wallpapers/photos");
        std::fs::create_dir_all(&photos).unwrap();
        // Truly missing final inside the root: confined (siblings gate).
        assert!(is_evictable_confined_cached_photo_path(
            &photos.join("gone.jpg"),
            &dir.0
        ));
        // Existing regular file inside the root: confined.
        std::fs::write(photos.join("real.jpg"), b"x").unwrap();
        assert!(is_evictable_confined_cached_photo_path(
            &photos.join("real.jpg"),
            &dir.0
        ));
        #[cfg(unix)]
        {
            // Existing final SYMLINK escaping the root: its parent
            // canonicalizes to the root, so the missing-file gate alone
            // passed it as evictable — the existence check must refuse.
            let outside = dir.0.join("outside.jpg");
            std::fs::write(&outside, b"keep me").unwrap();
            std::os::unix::fs::symlink(&outside, photos.join("evil.jpg")).unwrap();
            assert!(!is_evictable_confined_cached_photo_path(
                &photos.join("evil.jpg"),
                &dir.0
            ));
            // Dangling symlink: `exists()` misses it, symlink_metadata sees it.
            std::os::unix::fs::symlink(
                dir.0.join("no-such-target.jpg"),
                photos.join("dangling.jpg"),
            )
            .unwrap();
            assert!(!is_evictable_confined_cached_photo_path(
                &photos.join("dangling.jpg"),
                &dir.0
            ));
        }
    }

    fn deck_entry(id: &str) -> DeckPhotoEntry {
        DeckPhotoEntry {
            id: id.into(),
            album_slug: "s".into(),
            album_url: "https://iantruongphotography.com/album/s".into(),
            image_url: format!("https://photos-api.iantruongphotography.com/v1/images/{id}"),
            width: Some(4000),
            height: Some(3000),
            bytes: 1000,
            featured: false,
            fallback_used: false,
        }
    }

    #[test]
    fn deck_key_includes_the_width_tier_and_other_tiers_are_pruned() {
        let mut conn = db();
        let mut f = filter();
        f.album_slugs = vec!["b-2".into(), "a-1".into()];
        assert_eq!(f.deck_key(), "f=0;a=a-1,b-2");
        f.image_width = Some(3840);
        assert_eq!(f.pool_key(), "f=0;a=a-1,b-2");
        assert_eq!(f.deck_key(), "f=0;a=a-1,b-2;w=3840");

        let entries = [deck_entry("p0"), deck_entry("p1")];
        for key in [
            "f=0;a=a-1,b-2",
            "f=0;a=a-1,b-2;w=2560",
            "f=0;a=a-1,b-2;w=3840",
            "f=0;a=a-1,b-2,c-3;w=2560",
            "f=1;a=a-1,b-2;w=2560",
        ] {
            sync_photo_deck(&mut conn, key, &entries, 1).unwrap();
        }
        assert_eq!(prune_other_width_decks(&conn, &f).unwrap(), 4);
        for (key, kept) in [
            ("f=0;a=a-1,b-2", false),
            ("f=0;a=a-1,b-2;w=2560", false),
            ("f=0;a=a-1,b-2;w=3840", true),
            ("f=0;a=a-1,b-2,c-3;w=2560", true),
            ("f=1;a=a-1,b-2;w=2560", true),
        ] {
            assert_eq!(photo_deck_count(&conn, key).unwrap() == 2, kept, "{key}");
            assert_eq!(photo_deck_refreshed_at(&conn, key).unwrap().is_some(), kept);
        }
    }

    #[test]
    fn a_new_pass_starts_with_the_photos_still_on_disk() {
        let mut conn = db();
        let dir = TempDir::new();
        let mut f = filter();
        f.image_width = Some(3840);
        let entries: Vec<DeckPhotoEntry> =
            (0..12).map(|i| deck_entry(&format!("p{i:02}"))).collect();
        sync_photo_deck(&mut conn, &f.deck_key(), &entries, 1).unwrap();
        // Every photo was downloaded and shown; the cache later evicted every other one.
        for (i, e) in entries.iter().enumerate() {
            add(&conn, &dir, &photo(&e.id, "s", 4000, 3000, 10, i as i64));
            mark_photo_shown(&mut conn, &e.id).unwrap();
            if i % 2 == 1 {
                mark_file_evicted(&conn, &e.id).unwrap();
            }
        }
        for _ in 0..5 {
            reset_exhausted_filter_history(&mut conn, &f, &[]).unwrap();
            let next = next_deck_candidates(&conn, &dir.0, &f, &[], 12).unwrap();
            assert_eq!(next.len(), 12);
            assert!(next[..6].iter().all(|c| c.already_on_disk), "{next:?}");
            assert!(next[6..].iter().all(|c| !c.already_on_disk), "{next:?}");
            // The cached photos are queued in the same order.
            let mut queued = Vec::new();
            for c in &next[..6] {
                let (id, _) = pop_next_queued_photo(&conn, &dir.0, &f).unwrap().unwrap();
                assert_eq!(id, c.entry.id);
                mark_photo_shown(&mut conn, &id).unwrap();
                queued.push(id);
            }
            assert!(pop_next_queued_photo(&conn, &dir.0, &f).unwrap().is_none());
        }
    }

    #[test]
    fn recent_exclusions_cover_window_but_never_empty_the_pool() {
        let mut conn = db();
        let dir = TempDir::new();
        for i in 0..30 {
            add(
                &conn,
                &dir,
                &photo(&format!("p{i:02}"), "s", 4000, 3000, 10, i),
            );
        }
        let ids = |conn: &Connection, pool| recent_shown_exclusions(conn, &filter(), pool).unwrap();
        assert!(ids(&conn, RotationPhotoPool::PreviouslyShown).is_empty());
        for i in 0..30 {
            mark_photo_shown(&mut conn, &format!("p{i:02}")).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let recent = ids(&conn, RotationPhotoPool::PreviouslyShown);
        assert_eq!(recent.len(), RECENT_SHOWN_WINDOW);
        assert_eq!(recent[0], "p29");
        assert!(ids(&conn, RotationPhotoPool::Unused).is_empty());

        // Pool of 2 favorites: window is 1, so one candidate always remains.
        set_favorite(&conn, "p28", true).unwrap();
        set_favorite(&conn, "p29", true).unwrap();
        assert_eq!(
            ids(&conn, RotationPhotoPool::Favorites),
            vec!["p29".to_string()]
        );
        // Pool of 1: nothing excluded.
        set_favorite(&conn, "p28", false).unwrap();
        assert!(ids(&conn, RotationPhotoPool::Favorites).is_empty());
    }

    #[test]
    fn upsert_refreshes_album_and_flag_metadata() {
        let conn = db();
        let mut p = photo("a", "old-album", 4000, 3000, 10, 1);
        upsert_cached_photo(&conn, &p).unwrap();
        p.album_slug = "new-album".into();
        p.album_url = "https://iantruongphotography.com/album/new-album".into();
        p.featured = true;
        p.fallback_used = true;
        upsert_cached_photo(&conn, &p).unwrap();
        let row = get_cached_photo(&conn, "a").unwrap().unwrap();
        assert_eq!(row.album_slug, "new-album");
        assert!(row.album_url.ends_with("new-album"));
        assert!(row.featured && row.fallback_used);
    }

    #[test]
    fn eviction_rechecks_favorite_and_displayed_state_before_each_delete() {
        let mut conn = db();
        let dir = TempDir::new();
        for (i, id) in ["a", "b", "c"].iter().enumerate() {
            add(&conn, &dir, &photo(id, "s", 1, 1, 100, i as i64));
            mark_photo_shown(&mut conn, id).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // After the plan would be computed: "a" gets favorited, "b" goes on screen.
        set_favorite(&conn, "a", true).unwrap();
        assign_photo_to_monitor(&conn, "DISPLAY-1", "b").unwrap();
        let shared = Arc::new(Mutex::new(conn));
        // The caller's displayed list is stale (empty); the fresh DB state must win.
        let evicted =
            evict_old_cached_files_preserving_history_unlocked(&shared, &dir.0, 0, 0, &[]).unwrap();
        assert_eq!(evicted, vec!["c".to_string()]);
        assert!(dir.0.join("wallpapers/photos/a.jpg").exists());
        assert!(dir.0.join("wallpapers/photos/b.jpg").exists());
        assert!(!dir.0.join("wallpapers/photos/c.jpg").exists());
    }

    #[test]
    fn blacklist_clear_cache_and_favorites() {
        let mut conn = db();
        let dir = TempDir::new();
        add(&conn, &dir, &photo("keep", "s", 1, 1, 5, 1));
        add(&conn, &dir, &photo("fav", "s", 1, 1, 5, 2));
        add(&conn, &dir, &photo("screen", "s", 1, 1, 5, 3));
        add(&conn, &dir, &photo("junk", "s", 1, 1, 5, 4));
        set_favorite(&conn, "fav", true).unwrap();
        mark_photo_shown(&mut conn, "fav").unwrap();
        let favorites = list_favorite_photos(&conn, &dir.0).unwrap();
        assert_eq!(favorites.len(), 1);
        assert_eq!(favorites[0].id, "fav");
        assert!(favorites[0].last_shown_at.is_some());

        let path = blacklist_photo(&conn, &dir.0, "junk").unwrap().unwrap();
        assert!(path.ends_with("junk.jpg"));
        assert_eq!(blacklist_count(&conn).unwrap(), 1);
        assert_eq!(
            list_blacklist(&conn).unwrap()[0].album_slug.as_deref(),
            Some("s")
        );
        assert!(
            !get_cached_photo(&conn, "junk")
                .unwrap()
                .unwrap()
                .file_present
        );

        assign_photo_to_monitor(&conn, "DISPLAY-1", "screen").unwrap();
        assert_eq!(
            monitors_showing_photo(&conn, "screen").unwrap(),
            vec!["DISPLAY-1"]
        );
        assert_eq!(list_displayed_photo_ids(&conn).unwrap(), vec!["screen"]);
        let by_mon = current_photo_by_monitor(&conn, &dir.0).unwrap();
        assert_eq!(by_mon["DISPLAY-1"].as_ref().unwrap().id, "screen");

        let plan = plan_clear_cache(&conn, &dir.0, &["screen".to_string()]).unwrap();
        let ids: Vec<_> = plan.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["keep"]);
        assert_eq!(cached_bytes_total(&conn).unwrap(), 15);
    }

    #[test]
    fn list_favorite_photos_excludes_blacklisted_rows() {
        let conn = db();
        let dir = TempDir::new();
        add(&conn, &dir, &photo("fav", "s", 1, 1, 5, 1));
        set_favorite(&conn, "fav", true).unwrap();
        conn.execute("INSERT INTO photos_blacklist VALUES ('fav', 's', 1)", [])
            .unwrap();
        let favorites = list_favorite_photos(&conn, &dir.0).unwrap();
        assert!(favorites.is_empty(), "blacklisted favorite must not list");
    }

    #[test]
    fn saved_albums_and_settings_roundtrip() {
        let conn = db();
        let album = SavedAlbumUpsert {
            album_slug: "cape-horn-11-7".into(),
            title: "Cape Horn 11-7".into(),
            description: Some("x".into()),
            category: Some("Hikes".into()),
            album_url: "https://iantruongphotography.com/album/cape-horn-11-7".into(),
            cover_thumbnail_url: Some("https://c/t.jpg".into()),
            cover_blurhash: None,
            image_count: Some(1),
            added_at: 5,
        };
        upsert_saved_album(&conn, &album).unwrap();
        set_album_enabled(&conn, "cape-horn-11-7", false).unwrap();
        assert!(list_enabled_album_slugs(&conn).unwrap().is_empty());
        upsert_saved_album(&conn, &album).unwrap();
        assert_eq!(
            list_enabled_album_slugs(&conn).unwrap(),
            vec!["cape-horn-11-7"]
        );
        let rows = list_saved_albums(&conn).unwrap();
        assert_eq!(rows[0].image_count, Some(1));
        assert_eq!(SavedAlbum::from(&rows[0]).title, "Cape Horn 11-7");
        let bad = SavedAlbumUpsert {
            album_slug: "Bad Slug".into(),
            ..album.clone()
        };
        assert!(matches!(
            upsert_saved_album(&conn, &bad),
            Err(CoreError::InvalidInput(_))
        ));

        assert_eq!(
            load_photo_settings(&conn).unwrap(),
            PhotoSettings::default()
        );
        save_photo_filter(&conn, FilterMode::Albums, true).unwrap();
        save_max_cache_bytes(&conn, 1234).unwrap();
        set_setting(&conn, SETTING_EXHAUSTION_AUTO_RESET, &false).unwrap();
        let s = load_photo_settings(&conn).unwrap();
        assert_eq!(s.filter_mode, FilterMode::Albums);
        assert!(s.featured_only && !s.exhaustion_auto_reset);
        // Values outside the UI contract range are clamped on save/load.
        assert_eq!(s.max_cache_bytes, MIN_MAX_CACHE_BYTES);
        save_max_cache_bytes(&conn, u64::MAX).unwrap();
        assert_eq!(
            load_photo_settings(&conn).unwrap().max_cache_bytes,
            MAX_MAX_CACHE_BYTES
        );

        let (_, f, displayed) = load_active_filter(&conn, Some("portrait".into())).unwrap();
        assert_eq!(f.album_slugs, vec!["cape-horn-11-7"]);
        assert!(f.featured_only && !f.auto_reset_history_on_exhaustion);
        assert_eq!(f.required_orientation.as_deref(), Some("portrait"));
        assert!(displayed.is_empty());

        save_photo_filter(&conn, FilterMode::All, true).unwrap();
        let (_, all, _) = load_active_filter(&conn, None).unwrap();
        assert!(!all.featured_only);
        assert!(all.album_slugs.is_empty());

        remove_saved_album(&conn, "cape-horn-11-7").unwrap();
        assert!(list_saved_albums(&conn).unwrap().is_empty());
    }

    #[test]
    fn saved_album_upsert_dedupes_legacy_noncanonical_spellings() {
        let conn = db();
        let insert_row = |slug: &str, title: &str, added_at: i64| {
            conn.execute(
                "INSERT INTO saved_albums (album_slug, title, description, category,
                    album_url, cover_thumbnail_url, cover_blurhash, image_count,
                    is_enabled, added_at)
                 VALUES (?1, ?2, NULL, NULL, '', NULL, NULL, NULL, 1, ?3)",
                params![slug, title, added_at],
            )
            .unwrap();
        };
        // A legacy row under a non-canonical spelling only.
        insert_row("Cape-Horn-11-7", "Legacy", 5);
        let album = SavedAlbumUpsert {
            album_slug: "cape-horn-11-7".into(),
            title: "Cape Horn 11-7".into(),
            description: None,
            category: None,
            album_url: "https://iantruongphotography.com/album/cape-horn-11-7".into(),
            cover_thumbnail_url: None,
            cover_blurhash: None,
            image_count: None,
            added_at: 99,
        };
        upsert_saved_album(&conn, &album).unwrap();
        let rows = list_saved_albums(&conn).unwrap();
        assert_eq!(rows.len(), 1, "legacy spelling merged, no duplicate row");
        assert_eq!(rows[0].album_slug, "cape-horn-11-7");
        assert_eq!(
            rows[0].added_at, 5,
            "legacy added_at preserved by the rename"
        );

        // A second legacy spelling beside the canonical row: the enabled list
        // dedupes to one canonical slug, and disabling by canonical slug
        // disables every equivalent row.
        insert_row("CAPE-HORN-11-7", "Legacy 2", 6);
        assert_eq!(
            list_enabled_album_slugs(&conn).unwrap(),
            vec!["cape-horn-11-7".to_string()]
        );
        set_album_enabled(&conn, "cape-horn-11-7", false).unwrap();
        assert!(list_enabled_album_slugs(&conn).unwrap().is_empty());

        // Re-adding under the canonical slug dedupes physically to one row.
        upsert_saved_album(&conn, &album).unwrap();
        let rows = list_saved_albums(&conn).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].album_slug, "cape-horn-11-7");
        assert!(rows[0].is_enabled);
    }

    #[test]
    fn set_enabled_and_remove_are_atomic_across_spellings() {
        let conn = db();
        for (slug, added_at) in [("cape-horn-11-7", 5i64), ("Cape-Horn-11-7", 6)] {
            conn.execute(
                "INSERT INTO saved_albums (album_slug, title, description, category,
                    album_url, cover_thumbnail_url, cover_blurhash, image_count,
                    is_enabled, added_at)
                 VALUES (?1, 'T', NULL, NULL, '', NULL, NULL, NULL, 1, ?2)",
                params![slug, added_at],
            )
            .unwrap();
        }
        // Abort the update/delete of the second spelling processed:
        // the whole multi-spelling operation must roll back, leaving
        // the first spelling untouched (no partial autocommits).
        conn.execute_batch(
            "CREATE TRIGGER fail_second_spelling_update
             BEFORE UPDATE ON saved_albums
             WHEN NEW.album_slug = 'Cape-Horn-11-7'
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )
        .unwrap();
        assert!(set_album_enabled(&conn, "cape-horn-11-7", false).is_err());
        let rows = list_saved_albums(&conn).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter().all(|r| r.is_enabled),
            "failed multi-spelling update rolls back every spelling"
        );
        conn.execute_batch("DROP TRIGGER fail_second_spelling_update")
            .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_second_spelling_delete
             BEFORE DELETE ON saved_albums
             WHEN OLD.album_slug = 'Cape-Horn-11-7'
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )
        .unwrap();
        assert!(remove_saved_album(&conn, "cape-horn-11-7").is_err());
        assert_eq!(
            list_saved_albums(&conn).unwrap().len(),
            2,
            "failed multi-spelling delete rolls back every spelling"
        );
    }

    #[test]
    fn saved_album_bulk_upsert_merges_legacy_and_sets_enabled() {
        let conn = db();
        let insert_row = |slug: &str, title: &str, added_at: i64| {
            conn.execute(
                "INSERT INTO saved_albums (album_slug, title, description, category,
                    album_url, cover_thumbnail_url, cover_blurhash, image_count,
                    is_enabled, added_at)
                 VALUES (?1, ?2, NULL, NULL, '', NULL, NULL, NULL, 1, ?3)",
                params![slug, title, added_at],
            )
            .unwrap();
        };
        // Legacy spelling of the first bulk entry's album, and a canonical
        // row with a second legacy spelling beside it for the second entry.
        insert_row("Cape-Horn-11-7", "Legacy", 5);
        insert_row("other-album-3-2", "Other", 7);
        insert_row("Other-Album-3-2", "Other legacy", 6);
        let album = |slug: &str, title: &str, added_at: i64| SavedAlbumUpsert {
            album_slug: slug.to_string(),
            title: title.to_string(),
            description: None,
            category: None,
            album_url: format!("https://iantruongphotography.com/album/{slug}"),
            cover_thumbnail_url: None,
            cover_blurhash: None,
            image_count: None,
            added_at,
        };
        let stored = upsert_saved_albums_bulk(
            &conn,
            &[
                (album("cape-horn-11-7", "Cape Horn 11-7", 99), false),
                (album("other-album-3-2", "Other New", 98), true),
                (album("cape-horn-11-7", "Cape Horn Again", 97), true),
                (album("Bad Slug", "Bad", 96), true),
            ],
        )
        .unwrap();
        // Three valid entries stored (the repeat updates the same row,
        // the invalid slug is skipped and not counted).
        assert_eq!(stored, 3);
        let rows = list_saved_albums(&conn).unwrap();
        assert_eq!(
            rows.len(),
            2,
            "legacy spellings merged, no duplicates: {rows:?}"
        );
        let cape = rows
            .iter()
            .find(|r| r.album_slug == "cape-horn-11-7")
            .unwrap();
        assert_eq!(cape.added_at, 5, "legacy added_at preserved by the rename");
        assert_eq!(cape.title, "Cape Horn Again");
        assert!(cape.is_enabled, "last entry for the slug wins, enabled");
        let other = rows
            .iter()
            .find(|r| r.album_slug == "other-album-3-2")
            .unwrap();
        assert_eq!(other.added_at, 7, "canonical row added_at preserved");
        assert!(other.is_enabled);
        assert_eq!(list_enabled_album_slugs(&conn).unwrap().len(), 2);
    }

    #[test]
    fn saved_album_bulk_upsert_joins_an_outer_transaction_via_savepoint() {
        // Inside a caller's transaction (the backup atomic import) the
        // per-entry BEGIN used to fail for every entry, silently
        // skipping the whole batch; entries must join via SAVEPOINT.
        let conn = db();
        let album = |slug: &str| SavedAlbumUpsert {
            album_slug: slug.to_string(),
            title: slug.to_string(),
            description: None,
            category: None,
            album_url: format!("https://iantruongphotography.com/album/{slug}"),
            cover_thumbnail_url: None,
            cover_blurhash: None,
            image_count: None,
            added_at: 1,
        };
        let tx = conn.unchecked_transaction().unwrap();
        let stored = upsert_saved_albums_bulk(
            &tx,
            &[
                (album("joined-album-1"), true),
                (album("joined-album-2"), false),
            ],
        )
        .unwrap();
        assert_eq!(stored, 2);
        tx.commit().unwrap();
        assert_eq!(list_saved_albums(&conn).unwrap().len(), 2);
        // Rolling the outer transaction back undoes the joined entries.
        let tx = conn.unchecked_transaction().unwrap();
        assert_eq!(
            upsert_saved_albums_bulk(&tx, &[(album("joined-album-3"), true)]).unwrap(),
            1
        );
        tx.rollback().unwrap();
        assert_eq!(list_saved_albums(&conn).unwrap().len(), 2);
    }

    #[test]
    fn eviction_replans_past_a_surviving_preview_sibling() {
        let mut conn = db();
        let dir = TempDir::new();
        add(&conn, &dir, &photo("a", "s", 4000, 3000, 10, 0));
        add(&conn, &dir, &photo("b", "s", 4000, 3000, 100, 1));
        for id in ["a", "b"] {
            mark_photo_shown(&mut conn, id).unwrap();
        }
        for (id, shown_at) in [("a", 1), ("b", 2)] {
            conn.execute(
                "UPDATE photos_cache SET last_shown_at = ?1 WHERE id = ?2",
                params![shown_at, id],
            )
            .unwrap();
        }
        // `a`'s preview is a directory: its removal fails, so evicting `a`
        // frees the final file but leaves the preview sibling behind.
        std::fs::create_dir(dir.0.join("wallpapers/photos/a.preview-v1.jpg")).unwrap();

        // Budget 100: finals (110) + a's preview directory size exceed it by
        // exactly a's credit (10 + preview), so the first plan selects only
        // `a`. The re-plan must still count the surviving preview and go on
        // to evict `b` instead of phantom-freeing the preview bytes.
        let evicted =
            evict_old_cached_files_preserving_history(&conn, &dir.0, 0, 100, &[]).unwrap();
        assert_eq!(evicted, vec!["a".to_string(), "b".to_string()]);
        assert!(dir.0.join("wallpapers/photos/a.preview-v1.jpg").exists());
    }
}
