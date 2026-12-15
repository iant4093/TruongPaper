//! Offline photo queue refill.
//!
//! The queue keeps [`QUEUE_TARGET_UNUSED`] unused photos on disk so rotation needs zero API
//! calls. A refill is triggered when the unused count drops to [`QUEUE_REFILL_THRESHOLD`] or
//! below, makes at most [`MAX_REFILL_ATTEMPTS`] random-photo requests, and shares one
//! [`SlidingRateLimiter`] between JSON calls and image downloads.

use crate::client::{is_allowed_image_url, PhotoApiClient, PhotoTransport, RandomPhotoQuery};
use crate::decoder::inspect_display_dimensions;
use crate::error::{PhotoApiError, PhotoApiResult};
use crate::limiter::SlidingRateLimiter;
use crate::{
    ApiPhotoResponse, DECK_REFRESH_INTERVAL_MS, MAX_PHOTO_LIST_PAGES, MAX_REFILL_ATTEMPTS,
    QUEUE_REFILL_THRESHOLD, QUEUE_TARGET_UNUSED, SMALL_ALBUM_EXIT_CONSECUTIVE_DUPS,
};
use parking_lot::Mutex;
use rusqlite::Connection;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// Photos whose image download was rejected (403/404): id, last rejection, count. The first
/// rejection refreshes the photo list (signed image links expire); a photo rejected again
/// after that is left out of refills for [`REJECTED_HOLD`] instead of making every rotation
/// download the whole list again.
static REJECTED: Mutex<Vec<(String, Instant, u32)>> = parking_lot::const_mutex(Vec::new());
const REJECTED_HOLD: Duration = Duration::from_secs(6 * 60 * 60);
/// Age bound for kept files with NO cache row: a just-secured kept copy whose
/// insert failed is reused by a later attempt, so young orphans are kept; one
/// older than this (and not on screen — with no row it cannot be a favorite)
/// is reconciled away instead of squatting outside every budget forever.
const KEPT_ORPHAN_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Cap on local promotion/filesystem failures per refill (skip-set bound, like
/// the attempts cap): enough to ride out a few locked files, finite enough
/// that a wedged photos dir cannot make a refill churn candidates forever.
const MAX_LOCAL_FAILURES: usize = 12;
const MAX_REJECTED: usize = 512;

/// Downloads charged against today's budget whose `record_photo_download`
/// persistence FAILED in this process: `(day, count)`. The in-memory charge
/// is authoritative for the rest of the day — refill entry points subtract
/// it from the caller's DB-derived remaining budget, and the next
/// successful persistence flushes the backlog best-effort — so a transient
/// DB failure can never silently refund spent download budget.
static UNPERSISTED_DOWNLOADS: Mutex<std::collections::BTreeMap<String, (String, u32)>> =
    parking_lot::const_mutex(std::collections::BTreeMap::new());

/// Ledger key for one database handle: its file path when it has one
/// (the production case), else the `Arc` allocation identity (in-memory
/// test databases). Keying by database keeps parallel refills/tests on
/// different databases from charging each other's unpersisted backlog —
/// the old single global tuple raced every parallel test into one
/// shared ledger. The path form is also stable across `Arc` clones and
/// reopened handles to the same file.
fn unpersisted_key(db: &Arc<Mutex<Connection>>) -> String {
    match db.lock().path() {
        Some(path) => format!("file:{path}"),
        None => format!("arc:{:p}", Arc::as_ptr(db)),
    }
}

fn unpersisted_downloads_for(key: &str, day: &str) -> u32 {
    let map = UNPERSISTED_DOWNLOADS.lock();
    match map.get(key) {
        Some((pending_day, count)) if pending_day == day => *count,
        _ => 0,
    }
}

/// Test seam: drop every key's backlog (parallel tests share this
/// process-global ledger; keyed isolation is the production fix, and
/// tests that seed a backlog directly reset it before/after use).
#[cfg(test)]
fn reset_unpersisted_downloads_for_tests() {
    UNPERSISTED_DOWNLOADS.lock().clear();
}

/// Minimum cached-photo floor the caller's budget carries: the app-level
/// budget is `max(daily remaining, MIN_CACHED_PHOTOS - cached)`, so the
/// floor portion (`3 - cached`, when any) must survive backlog subtraction.
const MIN_CACHED_PHOTOS: usize = 3;

/// The caller's DB-derived remaining budget minus this process's
/// authoritative unpersisted charges for today, exempting the caller's
/// minimum-cached floor portion: when fewer than [`MIN_CACHED_PHOTOS`]
/// photos are cached, up to that many downloads of the caller's budget
/// are preserved regardless of the backlog. Without the exemption, >= 3
/// unpersisted charges on a capped day zeroed the whole budget — and the
/// backlog only flushes on a successful fetch, which the zeroed budget
/// gate then blocked until midnight. A successful floor download still
/// flushes the backlog via `charge_photo_download`.
#[allow(dead_code)] // legacy unkeyed entry point, retained for tests
fn effective_max_downloads_with_floor(max_downloads: usize, cached_photos: usize) -> usize {
    effective_max_downloads_with_floor_for("", max_downloads, cached_photos)
}

fn effective_max_downloads_with_floor_for(
    key: &str,
    max_downloads: usize,
    cached_photos: usize,
) -> usize {
    let floor_portion = MIN_CACHED_PHOTOS
        .saturating_sub(cached_photos)
        .min(max_downloads);
    max_downloads
        .saturating_sub(unpersisted_downloads_for(key, &local_day()) as usize)
        .max(floor_portion)
}

/// Cached-photo count for the floor exemption (0 on a count failure: the
/// floor portion then still preserves up to [`MIN_CACHED_PHOTOS`] of the
/// caller's budget so a wedged DB cannot deadlock the backlog flush).
fn cached_photos_for_floor(db: &Arc<Mutex<Connection>>, filter: &PhotoFilter) -> usize {
    count_cached_for_filter(&db.lock(), filter).unwrap_or(0)
}

fn note_unpersisted_download(key: &str, day: &str) {
    let mut map = UNPERSISTED_DOWNLOADS.lock();
    // Prune other keys' stale-day backlogs so the keyed map stays
    // bounded by today's live databases (a previous day's counts can
    // never be charged again: every reader checks the day first).
    map.retain(|k, (pending_day, _)| k == key || pending_day == day);
    let entry = map
        .entry(key.to_string())
        .or_insert_with(|| (day.to_string(), 0));
    if entry.0 != day {
        entry.0 = day.to_string();
        entry.1 = 0;
    }
    entry.1 = entry.1.saturating_add(1);
}

/// Charges one successful network fetch against the daily budget: persists
/// via [`record_photo_download`] (one retry), and on persistent failure
/// records the charge in [`UNPERSISTED_DOWNLOADS`] instead of dropping it.
/// A later success flushes any unpersisted backlog best-effort.
fn charge_photo_download(db: &Arc<Mutex<Connection>>) {
    let day = local_day();
    let key = unpersisted_key(db);
    let mut last_err: Option<truongpaper_core::CoreError> = None;
    let mut persisted = false;
    for _ in 0..2 {
        match record_photo_download(&db.lock(), &day) {
            Ok(()) => {
                persisted = true;
                break;
            }
            Err(err) => last_err = Some(err),
        }
    }
    if !persisted {
        tracing::warn!("could not count the photo download ({last_err:?}); charging it in-memory");
        note_unpersisted_download(&key, &day);
        return;
    }
    // Flush charges an earlier failure left unpersisted (best-effort: any
    // remainder goes back to the in-memory ledger).
    let pending = {
        let mut map = UNPERSISTED_DOWNLOADS.lock();
        match map.get_mut(&key) {
            Some((pending_day, count)) if *pending_day == day => {
                let n = *count;
                *count = 0;
                n
            }
            _ => 0,
        }
    };
    let mut flushed = 0u32;
    while flushed < pending {
        match record_photo_download(&db.lock(), &day) {
            Ok(()) => flushed += 1,
            Err(err) => {
                tracing::warn!("could not flush unpersisted photo download charges: {err}");
                break;
            }
        }
    }
    for _ in flushed..pending {
        note_unpersisted_download(&key, &day);
    }
}

/// Entries are keyed by data folder and photo id (one data folder per app; tests use many).
fn rejection_key(app_data_dir: &Path, id: &str) -> String {
    format!("{}|{id}", app_data_dir.display())
}

/// Filename of a secured replacement kept when the final path could not be cleared
/// mid-download (`{id}.jpg.kept`, next to the final file). Deliberately NOT a `.jpg.part`
/// name: the refill-start sweep removes `.part` files, and a kept replacement is the only
/// copy of that photo until it can be promoted onto the final path.
fn kept_part_path(photos_dir: &Path, id: &str) -> std::path::PathBuf {
    photos_dir.join(format!("{id}.jpg.kept"))
}

/// Alternate kept names for a secured replacement whose canonical kept slot could not
/// be cleared/renamed onto (e.g. a prior kept file locked on Windows): the canonical
/// `{id}.jpg.kept` plus `{id}.jpg.kept-<pid>-<counter>` siblings, all discoverable by
/// the reuse check and the sweep via [`kept_candidate_paths`]/[`kept_id_from_name`].
async fn kept_candidate_paths(photos_dir: &Path, id: &str) -> Vec<std::path::PathBuf> {
    let mut out = vec![kept_part_path(photos_dir, id)];
    if let Ok(mut entries) = tokio::fs::read_dir(photos_dir).await {
        let prefix = format!("{id}.jpg.kept-");
        let mut alternates = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(prefix.as_str())
            {
                alternates.push(entry.path());
            }
        }
        alternates.sort();
        out.extend(alternates);
    }
    out
}

/// Whether `id` already has a verified free copy on disk — a usable final
/// file (`{id}.jpg`, non-empty and within the size cap) or a verified kept
/// replacement (same bounds, plus exactly `expected_bytes` when the API
/// reported a nonzero size) — mirroring the reuse checks inside
/// `download_and_cache_photo`, which promote such copies before any
/// fresh-fetch gate. Used to defer the refill retry caps until kept
/// promotions have been tried.
async fn candidate_has_free_copy(photos_dir: &Path, id: &str, expected_bytes: u64) -> bool {
    let usable = |len: u64| len > 0 && len <= MAX_IMAGE_BYTES as u64;
    let final_path = photos_dir.join(format!("{id}.jpg"));
    if let Ok(m) = tokio::fs::metadata(&final_path).await {
        if m.is_file() && usable(m.len()) {
            return true;
        }
    }
    for candidate in kept_candidate_paths(photos_dir, id).await {
        if let Ok(m) = tokio::fs::metadata(&candidate).await {
            if m.is_file() && usable(m.len()) && (expected_bytes == 0 || m.len() == expected_bytes)
            {
                return true;
            }
        }
    }
    false
}

/// Photo id for a kept file name (`{id}.jpg.kept` / `{id}.jpg.kept-<suffix>`), if the
/// id portion is one this crate would accept as a photo id.
fn kept_id_from_name(name: &str) -> Option<String> {
    let idx = name.find(".jpg.kept")?;
    let rest = &name[idx + ".jpg.kept".len()..];
    if !rest.is_empty() && !rest.starts_with('-') {
        return None;
    }
    let id = &name[..idx];
    is_safe_photo_id(id).then(|| id.to_string())
}

/// Moves a secured copy at `source` onto a kept name (canonical first, then unique
/// alternates), returning the destination it landed at, or `source` itself when every
/// rename failed (the caller must then NOT disarm its `.part` guard before retrying:
/// the guard stays armed so the copy is never silently orphaned at the `.part` name
/// where the next refill sweep would delete the only copy).
async fn secure_kept_copy(source: &Path, photos_dir: &Path, id: &str) -> std::path::PathBuf {
    static KEPT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let kept_path = kept_part_path(photos_dir, id);
    let _ = tokio::fs::remove_file(&kept_path).await;
    if tokio::fs::rename(source, &kept_path).await.is_ok() {
        return kept_path;
    }
    for _ in 0..8 {
        let alt = photos_dir.join(format!(
            "{id}.jpg.kept-{}-{}",
            std::process::id(),
            KEPT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        if tokio::fs::rename(source, &alt).await.is_ok() {
            return alt;
        }
    }
    source.to_path_buf()
}

/// Removes leftover `*.jpg.part` files from cancelled/failed downloads. Runs at refill start;
/// refills are serialized by the caller, so no live download can own one of these files.
/// `*.jpg.kept` replacements are NOT swept here: they are reused (size-verified against the
/// photo's API byte count when known, then renamed onto the final path) by the next
/// download attempt for that photo, which deletes a kept file only after that reuse check
/// fails.
async fn sweep_stale_parts(photos_dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(photos_dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".jpg.part"))
        {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
}

/// Verdict for one kept file in [`sweep_kept_files`]: keep it, delete only
/// this file (unusable/aged sibling), or delete every kept copy of the
/// photo (blacklisted, a usable final already exists, or the photo no
/// longer matches the active filter).
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeptSweepDecision {
    Keep,
    DeleteFile,
    DeleteId,
}

/// Classifies one kept file against the CURRENT row/classification under
/// `conn`: the row (album/featured/favorite) is fetched fresh here, never
/// reused from an earlier snapshot, so callers can re-run this immediately
/// before deleting a file whose verdict was computed earlier.
fn kept_sweep_decision(
    conn: &Connection,
    photos_dir: &Path,
    id: &str,
    len: Option<u64>,
    modified: Option<SystemTime>,
    filter: &PhotoFilter,
    valid_slugs: &[String],
    currently_displayed_ids: &[String],
) -> KeptSweepDecision {
    // Unusable kept copy (empty/oversized): can never be promoted.
    // Per-FILE: only this bad sibling goes — a usable alternate kept
    // copy of the same photo must survive. A metadata error (`None`)
    // is unknown, not empty: it deletes nothing by itself.
    if let Some(len) = len {
        if len == 0 || len > MAX_IMAGE_BYTES as u64 {
            return KeptSweepDecision::DeleteFile;
        }
    }
    // A DB error is not "no row": keep the file (the per-file rule
    // above already handled provably unusable copies).
    let row = match get_cached_photo(conn, id) {
        Ok(row) => row,
        Err(_) => return KeptSweepDecision::Keep,
    };
    let blacklisted = classify_candidate(
        conn,
        id,
        row.as_ref().map(|r| r.width),
        row.as_ref().map(|r| r.height),
        filter.required_orientation.as_deref(),
        currently_displayed_ids,
    )
    .map(|status| status == CandidateStatus::Blacklisted)
    .unwrap_or(false);
    if blacklisted {
        return KeptSweepDecision::DeleteId;
    }
    // A usable final already on disk makes every kept copy a duplicate.
    let final_path = photos_dir.join(format!("{id}.jpg"));
    let final_usable = std::fs::metadata(&final_path)
        .map(|m| m.is_file() && m.len() > 0 && m.len() <= MAX_IMAGE_BYTES as u64)
        .unwrap_or(false);
    if final_usable {
        return KeptSweepDecision::DeleteId;
    }
    let aged_out = modified
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .is_some_and(|age| age > KEPT_ORPHAN_MAX_AGE);
    match &row {
        // Filtered out: only decidable when a cached row carries the metadata.
        Some(row) => {
            // Orientation mismatch alone never deletes kept copies:
            // it is a filter-setting attribute compared against the
            // row's stored orientation STRING, which can be stale,
            // non-canonical, or unparseable (`Orientation::parse`
            // failing read as a mismatch against every required
            // orientation) — and a kept copy here may be the sole
            // secured copy of the photo (no usable final exists: that
            // case returned `DeleteId` above). Album/featured
            // membership is intrinsic row data; orientation is not
            // proof enough to destroy the only copy. Aged copies are
            // still reconciled per-file below.
            let filtered_out = (filter.featured_only && !row.featured)
                || (!filter.album_slugs.is_empty()
                    && !valid_slugs.iter().any(|s| s == &row.album_slug));
            if currently_displayed_ids.iter().any(|d| d == id) || row.is_favorite {
                // Displayed/favorite guard (mirrors the no-row arm
                // below): a currently-displayed or favorited photo's
                // kept copies are never swept, however aged or
                // filtered-out its row is — favorites are pinned and
                // must survive filter changes.
                KeptSweepDecision::Keep
            } else if filtered_out {
                KeptSweepDecision::DeleteId
            } else if aged_out {
                // Aged kept copies are reconciled. A young kept copy
                // of an evicted row (`file_present = 0`) is NOT
                // deleted for that alone: it may be the sole copy
                // awaiting its promotion chance on a later attempt,
                // exactly like the no-row arm's young-orphan guard
                // below. Per-FILE: only this aged sibling goes, so a
                // young kept copy of the same photo survives.
                KeptSweepDecision::DeleteFile
            } else {
                KeptSweepDecision::Keep
            }
        }
        // No row: nothing can match the filter and no favorite flag
        // exists to protect (favorites live on the row). Reconcile
        // only past the age bound and only off-screen: a young kept
        // copy may still be the sole copy awaiting its retry, and an
        // on-screen photo's kept copy backs what is displayed.
        // Per-FILE: only aged siblings are deleted; young or
        // unknown-age (`modified` unavailable) siblings are kept.
        None => {
            if aged_out && !currently_displayed_ids.iter().any(|d| d == id) {
                KeptSweepDecision::DeleteFile
            } else {
                KeptSweepDecision::Keep
            }
        }
    }
}

/// Reconciles kept replacements at refill start. A kept file is only worth keeping
/// while it is the ONLY copy of a photo a later attempt may still need: it is deleted
/// when the photo is blacklisted, when a cached row exists and the photo no longer
/// matches the active filter (album/featured — orientation mismatch alone never
/// deletes a kept copy, see `kept_sweep_decision`), when a usable final file
/// already sits on disk (the kept copy is a duplicate), or when the kept file itself
/// is unusable (empty/oversized — per-FILE: only the bad sibling goes, never its
/// usable kept siblings; a metadata error is not "empty" and deletes nothing by
/// itself). Kept files with no cache row are kept while young (the file may be
/// the only copy of its download, awaiting the retry that inserts its row), but
/// reconciled once older than [`KEPT_ORPHAN_MAX_AGE`] when the photo is not on
/// screen (with no row it cannot be a favorite either). Their bytes are
/// additionally counted toward the cache budget in core's eviction planning, and
/// eviction/clear-cache remove the kept siblings of every file they delete.
async fn sweep_kept_files(
    photos_dir: &Path,
    db: &Arc<Mutex<Connection>>,
    filter: &PhotoFilter,
    currently_displayed_ids: &[String],
) {
    // Collect candidates first (no DB lock during directory IO).
    // Length/modified are `Option`: a metadata error is UNKNOWN, not empty —
    // conflating the two deleted every kept sibling of the photo.
    let mut candidates: Vec<(String, std::path::PathBuf, Option<u64>, Option<SystemTime>)> =
        Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(photos_dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Some(id) = entry
            .file_name()
            .to_string_lossy()
            .rsplit('/')
            .next()
            .and_then(kept_id_from_name)
        else {
            continue;
        };
        let (len, modified) = match entry.metadata().await {
            Ok(m) => (Some(m.len()), m.modified().ok()),
            Err(_) => (None, None),
        };
        candidates.push((id, entry.path(), len, modified));
    }
    if candidates.is_empty() {
        return;
    }
    let valid_slugs: Vec<String> = filter
        .album_slugs
        .iter()
        .filter_map(|s| parse_album_slug(s))
        .collect();
    let (delete_ids, delete_paths): (HashSet<String>, HashSet<std::path::PathBuf>) = {
        let conn = db.lock();
        let mut delete = HashSet::new();
        let mut delete_paths = HashSet::new();
        for (id, path, len, modified) in &candidates {
            if delete.contains(id) {
                continue;
            }
            match kept_sweep_decision(
                &conn,
                photos_dir,
                id,
                *len,
                *modified,
                filter,
                &valid_slugs,
                currently_displayed_ids,
            ) {
                KeptSweepDecision::DeleteId => {
                    delete.insert(id.clone());
                }
                KeptSweepDecision::DeleteFile => {
                    delete_paths.insert(path.clone());
                }
                KeptSweepDecision::Keep => {}
            }
        }
        (delete, delete_paths)
    };
    for (id, path, _, _) in &candidates {
        if !(delete_ids.contains(id) || delete_paths.contains(path)) {
            continue;
        }
        // Re-check before deleting: the classification pass released the
        // DB lock, and a favorite toggle, blacklist change, or a
        // metadata refresh (album/featured) landing since then must not
        // let the now-stale verdict delete a kept copy its current
        // classification protects. The row and the classification are
        // fetched fresh (and the file re-stated) under a new lock for
        // every single deletion.
        let (len, modified) = match tokio::fs::metadata(path).await {
            Ok(m) => (Some(m.len()), m.modified().ok()),
            Err(_) => (None, None),
        };
        let still_delete = {
            let conn = db.lock();
            kept_sweep_decision(
                &conn,
                photos_dir,
                id,
                len,
                modified,
                filter,
                &valid_slugs,
                currently_displayed_ids,
            ) != KeptSweepDecision::Keep
        };
        if still_delete {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

/// Ids (in `app_data_dir`) rejected at least twice within [`REJECTED_HOLD`].
fn held_rejections(app_data_dir: &Path) -> Vec<String> {
    let prefix = rejection_key(app_data_dir, "");
    let mut list = REJECTED.lock();
    list.retain(|(_, at, _)| at.elapsed() < REJECTED_HOLD);
    list.iter()
        .filter(|(_, _, n)| *n >= 2)
        .filter_map(|(key, _, _)| key.strip_prefix(&prefix).map(str::to_string))
        .collect()
}

/// Records a rejection of `id`; returns `true` for the first one in [`REJECTED_HOLD`].
fn note_rejection(app_data_dir: &Path, id: &str) -> bool {
    let key = rejection_key(app_data_dir, id);
    let id = key.as_str();
    let mut list = REJECTED.lock();
    list.retain(|(_, at, _)| at.elapsed() < REJECTED_HOLD);
    if let Some(entry) = list.iter_mut().find(|(known, _, _)| known == id) {
        entry.1 = Instant::now();
        entry.2 += 1;
        return false;
    }
    if list.len() >= MAX_REJECTED {
        list.remove(0);
    }
    list.push((id.to_string(), Instant::now(), 1));
    true
}
use truongpaper_core::{
    classify_candidate, count_cached_for_filter, count_eligible_in_deck, count_unused_in_queue,
    evict_old_cached_files_preserving_history_unlocked, get_cached_photo, invalidate_photo_deck,
    local_day, next_deck_candidates, now_ms, parse_album_slug, photo_deck_count,
    photo_deck_refreshed_at, prune_other_width_decks, record_photo_download,
    refresh_cached_photo_metadata, reset_exhausted_filter_history, set_cached_photo_shuffle_order,
    sync_photo_deck, sync_photo_deck_partial, update_deck_photo_dimensions, upsert_cached_photo,
    CandidateStatus, DeckPhotoEntry, NewCachedPhoto, Orientation, PhotoFilter,
};

/// Largest image the refill loop will accept. The API serves display-sized JPEGs (quality 92,
/// at most 5120 px wide: a few MB, rarely over 10 MB); the cap only guards against a broken or
/// hostile response (an older API deployment serving originals, up to ~30 MB, mostly still fits).
pub const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// Give up after this many API rejections (400 / 404 / unusable metadata) in one refill.
pub const MAX_API_REJECTIONS: usize = 4;

/// Why a refill call stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefillOutcome {
    /// Unused queue holds at least [`QUEUE_TARGET_UNUSED`] photos.
    TargetReached { unused_count: usize },
    /// A small album: every photo the API can return is already queued or on screen.
    SmallPoolFullyQueued { unused_count: usize },
    /// Every eligible photo was already shown; history was reset and cached files requeued.
    FilterExhaustedAndReset { unused_count: usize },
    /// Every eligible photo was already shown and auto-reset is disabled.
    FilterExhaustedHoldingLast,
    /// Local budget spent or the server asked us to back off.
    RateLimitedOrBackedOff,
    /// A network error ended the refill; the limiter is cooling down and flagged offline.
    Offline,
    /// [`MAX_REFILL_ATTEMPTS`] (or [`MAX_API_REJECTIONS`]) reached without a clear verdict.
    RetryCapReached { unused_count: usize },
    /// The download budget (new photos per day) is spent.
    DailyLimitReached { unused_count: usize },
}

/// True when the unused count is low enough to start a background refill.
pub fn needs_refill(unused_count: usize) -> bool {
    unused_count <= QUEUE_REFILL_THRESHOLD
}

/// Checks API metadata against the local database BEFORE `imageUrl` is downloaded.
pub fn classify_candidate_photo(
    conn: &Connection,
    resp: &ApiPhotoResponse,
    required_orientation: Option<&str>,
) -> PhotoApiResult<CandidateStatus> {
    classify_candidate_photo_with_displayed(conn, resp, required_orientation, &[])
}

/// [`classify_candidate_photo`] that also treats photos currently on screen as queued.
pub fn classify_candidate_photo_with_displayed(
    conn: &Connection,
    resp: &ApiPhotoResponse,
    required_orientation: Option<&str>,
    currently_displayed_ids: &[String],
) -> PhotoApiResult<CandidateStatus> {
    Ok(classify_candidate(
        conn,
        &resp.id,
        resp.width,
        resp.height,
        required_orientation,
        currently_displayed_ids,
    )?)
}

/// Photo ids become file names, so only a conservative character set is accepted.
pub fn is_safe_photo_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn unused_count(db: &Arc<Mutex<Connection>>, filter: &PhotoFilter) -> PhotoApiResult<usize> {
    let conn = db.lock();
    Ok(count_unused_in_queue(&conn, filter)?)
}

fn classify(
    db: &Arc<Mutex<Connection>>,
    meta: &ApiPhotoResponse,
    filter: &PhotoFilter,
    displayed: &[String],
) -> PhotoApiResult<CandidateStatus> {
    let conn = db.lock();
    // Canonical orientation string (`filter.orientation()` maps anything but
    // exactly `"portrait"` to landscape): the core classifier compares
    // against the stored `"landscape"`/`"portrait"` spellings, so the raw
    // filter string (`PORTRAIT`, garbled values) would never match.
    let required = filter.orientation().map(|o| o.as_str());
    classify_candidate_photo_with_displayed(&conn, meta, required, displayed)
}

fn reset_history(
    db: &Arc<Mutex<Connection>>,
    filter: &PhotoFilter,
    displayed: &[String],
) -> PhotoApiResult<usize> {
    let mut conn = db.lock();
    reset_exhausted_filter_history(&mut conn, filter, displayed)?;
    Ok(count_unused_in_queue(&conn, filter)?)
}

fn insert_cached(db: &Arc<Mutex<Connection>>, photo: &NewCachedPhoto) -> PhotoApiResult<()> {
    let conn = db.lock();
    Ok(upsert_cached_photo(&conn, photo)?)
}

/// Background refill with a `PhotoTransport` (production: `reqwest::Client`).
#[allow(clippy::too_many_arguments)]
pub async fn refill_queue<T: PhotoTransport>(
    transport: &T,
    limiter: &SlidingRateLimiter,
    db: &Arc<Mutex<Connection>>,
    app_data_dir: &Path,
    filter: &PhotoFilter,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
) -> PhotoApiResult<RefillOutcome> {
    let client = PhotoApiClient::new(transport);
    refill_queue_with_client(
        &client,
        limiter,
        db,
        app_data_dir,
        filter,
        max_cache_bytes,
        currently_displayed_ids,
    )
    .await
}

/// [`refill_queue`] that downloads at most `max_downloads` photos (each one is
/// counted in the per-day budget).
#[allow(clippy::too_many_arguments)]
pub async fn refill_queue_with_budget<T: PhotoTransport>(
    transport: &T,
    limiter: &SlidingRateLimiter,
    db: &Arc<Mutex<Connection>>,
    app_data_dir: &Path,
    filter: &PhotoFilter,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
    max_downloads: usize,
) -> PhotoApiResult<RefillOutcome> {
    let client = PhotoApiClient::new(transport);
    refill_queue_limited(
        &client,
        limiter,
        db,
        app_data_dir,
        filter,
        max_cache_bytes,
        currently_displayed_ids,
        max_downloads,
    )
    .await
}

/// Refill loop against an explicit [`PhotoApiClient`] (custom endpoints / tests).
#[allow(clippy::too_many_arguments)]
pub async fn refill_queue_with_client<T: PhotoTransport>(
    client: &PhotoApiClient<T>,
    limiter: &SlidingRateLimiter,
    db: &Arc<Mutex<Connection>>,
    app_data_dir: &Path,
    filter: &PhotoFilter,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
) -> PhotoApiResult<RefillOutcome> {
    refill_queue_limited(
        client,
        limiter,
        db,
        app_data_dir,
        filter,
        max_cache_bytes,
        currently_displayed_ids,
        usize::MAX,
    )
    .await
}

/// Refill using the full-pool `GET /v1/photos` deck for exact shuffle-without-replacement loops,
/// falling back seamlessly to `GET /v1/photos/random` if the server does not expose `/v1/photos`.
#[allow(clippy::too_many_arguments)]
pub async fn refill_queue_with_deck<T: PhotoTransport>(
    transport: &T,
    limiter: &SlidingRateLimiter,
    db: &Arc<Mutex<Connection>>,
    app_data_dir: &Path,
    filter: &PhotoFilter,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
    max_downloads: usize,
    force_deck_refresh: bool,
) -> PhotoApiResult<RefillOutcome> {
    let client = PhotoApiClient::new(transport);
    refill_queue_with_deck_client(
        &client,
        limiter,
        db,
        app_data_dir,
        filter,
        max_cache_bytes,
        currently_displayed_ids,
        max_downloads,
        force_deck_refresh,
    )
    .await
}

/// [`refill_queue_with_deck`] against an explicit [`PhotoApiClient`] (custom endpoints / tests).
#[allow(clippy::too_many_arguments)]
pub async fn refill_queue_with_deck_client<T: PhotoTransport>(
    client: &PhotoApiClient<T>,
    limiter: &SlidingRateLimiter,
    db: &Arc<Mutex<Connection>>,
    app_data_dir: &Path,
    filter: &PhotoFilter,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
    max_downloads: usize,
    force_deck_refresh: bool,
) -> PhotoApiResult<RefillOutcome> {
    // Albums mode with no enabled albums (sentinel slugs) matches nothing: never fetch the
    // whole portfolio and never burn the daily budget on arbitrary albums.
    if filter.matches_nothing() {
        return Ok(RefillOutcome::SmallPoolFullyQueued { unused_count: 0 });
    }
    // Canonical-dedupe the slugs before per-album queries: distinct
    // spellings of one album (`Nature`, the album URL, padded forms)
    // canonicalize to the same slug, and fetching it twice per refill
    // burns limiter budget (and can itself trip the limiter) for
    // duplicate pages. First occurrence wins, order preserved.
    let mut seen_slugs: HashSet<String> = HashSet::new();
    let slugs: Vec<String> = filter
        .album_slugs
        .iter()
        .filter_map(|s| parse_album_slug(s))
        .filter(|s| seen_slugs.insert(s.clone()))
        .collect();

    let photos_dir = app_data_dir.join("wallpapers").join("photos");
    tokio::fs::create_dir_all(&photos_dir).await?;
    sweep_stale_parts(&photos_dir).await;
    sweep_kept_files(&photos_dir, db, filter, currently_displayed_ids).await;

    // Effective fresh-download budget for THIS deck loop: the caller's
    // DB-derived remaining budget minus authoritative in-memory charges
    // whose persistence failed earlier today. (The random-path fallback
    // below receives the caller's original budget and applies the same
    // reduction itself, so it is not subtracted twice.)
    let budget = effective_max_downloads_with_floor_for(
        &unpersisted_key(db),
        max_downloads,
        cached_photos_for_floor(db, filter),
    );
    let deck_key = filter.deck_key();
    let (deck_count, needs_refresh) = {
        let conn = db.lock();
        let count = photo_deck_count(&conn, &deck_key)?;
        let refreshed_at = photo_deck_refreshed_at(&conn, &deck_key)?;
        (
            count,
            force_deck_refresh
                || count == 0
                || refreshed_at
                    .is_none_or(|ts| now_ms().saturating_sub(ts) >= DECK_REFRESH_INTERVAL_MS),
        )
    };
    // A spent daily budget must not be burned on list pages: reuse the existing deck, and
    // report the limit at once when there is no deck to reuse. Both gates use the
    // EFFECTIVE budget (raw minus this process's unpersisted charges): the raw
    // budget alone would fetch list pages for a budget already spent in-memory.
    if budget == 0 && deck_count == 0 {
        return Ok(RefillOutcome::DailyLimitReached {
            unused_count: unused_count(db, filter)?,
        });
    }

    // Deferred fresh-download outcomes (see the scan loop below): a
    // throttled/offline deck refresh defers its outcome and scans the
    // EXISTING deck instead of returning at once — kept promotions there
    // cost no network and may still fill the queue.
    let mut pending_network_outcome: Option<RefillOutcome> = None;
    let mut pending_daily_limit = false;
    if needs_refresh && budget > 0 {
        match fetch_deck_entries(
            client,
            limiter,
            &slugs,
            filter.featured_only,
            filter.image_width,
        )
        .await?
        {
            DeckFetch::Unsupported(partial_entries) => {
                // Partial-sync the pages fetched before the endpoint
                // turned out unsupported (merge without deleting the
                // un-fetched tail or stamping freshness, like the
                // throttle/offline arms below) before the legacy
                // fallback, so fetched pages are never discarded.
                if !partial_entries.is_empty() {
                    let mut conn = db.lock();
                    if let Err(sync_err) =
                        sync_photo_deck_partial(&mut conn, &deck_key, &partial_entries)
                    {
                        tracing::warn!(
                            "could not partial-sync deck pages after an unsupported fetch: {sync_err}"
                        );
                    }
                }
                return refill_queue_limited(
                    client,
                    limiter,
                    db,
                    app_data_dir,
                    filter,
                    max_cache_bytes,
                    currently_displayed_ids,
                    max_downloads,
                )
                .await;
            }
            DeckFetch::RateLimited(partial_entries) => {
                // Partial-sync the pages fetched before the limiter
                // tripped: merge them into the deck WITHOUT deleting
                // the un-fetched tail and WITHOUT stamping freshness
                // (completeness flag = the stale/absent `refreshed_at`),
                // so the next refill refreshes/continues instead of
                // starting from an empty deck — and the queue scan below
                // can already draw on the fetched pages.
                if !partial_entries.is_empty() {
                    let mut conn = db.lock();
                    // A sync failure must not replace the deferred
                    // throttle outcome with a DB error: log and let the
                    // deferred outcome below stand (mirrors the Failed
                    // arm).
                    if let Err(sync_err) =
                        sync_photo_deck_partial(&mut conn, &deck_key, &partial_entries)
                    {
                        tracing::warn!(
                            "could not partial-sync deck pages after a throttled fetch: {sync_err}"
                        );
                    }
                }
                if pending_network_outcome.is_none() {
                    pending_network_outcome = Some(RefillOutcome::RateLimitedOrBackedOff);
                }
            }
            DeckFetch::Offline(partial_entries) => {
                // Partial-sync the pages fetched before the network
                // failure exactly like the throttled arm above (merge
                // without deleting the un-fetched tail or stamping
                // freshness), so the queue scan below can draw on them
                // and the next refill continues instead of restarting
                // from an empty deck.
                if !partial_entries.is_empty() {
                    let mut conn = db.lock();
                    // As in the throttled arm: log a sync failure and
                    // keep the deferred offline outcome.
                    if let Err(sync_err) =
                        sync_photo_deck_partial(&mut conn, &deck_key, &partial_entries)
                    {
                        tracing::warn!(
                            "could not partial-sync deck pages after an offline fetch: {sync_err}"
                        );
                    }
                }
                if pending_network_outcome.is_none() {
                    pending_network_outcome = Some(RefillOutcome::Offline);
                }
            }
            DeckFetch::Rejected(partial_entries, message) => {
                // Partial-sync the pages fetched before the pagination
                // failure (merge without deleting the un-fetched tail
                // or stamping freshness, like the throttle/offline arms
                // above) BEFORE aborting, so a repeated cursor / early
                // end / truncation never discards pages already fetched.
                if !partial_entries.is_empty() {
                    let mut conn = db.lock();
                    // Log-and-continue like the Failed arm: the
                    // rejection below is the outcome the caller acts
                    // on, not an unrelated DB sync error.
                    if let Err(sync_err) =
                        sync_photo_deck_partial(&mut conn, &deck_key, &partial_entries)
                    {
                        tracing::warn!(
                            "could not partial-sync deck pages after a rejected fetch: {sync_err}"
                        );
                    }
                }
                return Err(PhotoApiError::Rejected(message));
            }
            DeckFetch::Failed(partial_entries, error) => {
                // Partial-sync the pages fetched before the generic
                // failure (merge without deleting the un-fetched tail
                // or stamping freshness, like the Rejected arm above),
                // then propagate the ORIGINAL error unchanged. A sync
                // failure here is logged only: propagating it with `?`
                // would replace the original fetch error the caller
                // surfaced (and acted on) with an unrelated DB error.
                if !partial_entries.is_empty() {
                    let mut conn = db.lock();
                    if let Err(sync_err) =
                        sync_photo_deck_partial(&mut conn, &deck_key, &partial_entries)
                    {
                        tracing::warn!(
                            "could not partial-sync deck pages after a failed fetch: {sync_err}"
                        );
                    }
                }
                return Err(error);
            }
            DeckFetch::Entries(entries) => {
                let mut conn = db.lock();
                sync_photo_deck(&mut conn, &deck_key, &entries, now_ms())?;
                // The displays changed tier: the old list's links are not used any more.
                prune_other_width_decks(&conn, filter)?;
            }
        }
    }

    let mut downloads = 0_usize;
    let mut api_rejections = 0_usize;
    let mut local_failures = 0_usize;
    let mut did_reset = false;
    // Deferred retry-cap outcome (see the cap check in the scan loop): a
    // candidate that would need a fresh fetch past the rejection/local
    // caps is skipped (kept promotions later in the deck still run); the
    // cap is reported only once the scan can make no more progress.
    let mut pending_retry_cap = false;
    // Deferred terminal outcomes from fresh-download failures: a throttled /
    // offline / over-budget fresh candidate abandons only ITSELF (it joins
    // `skipped_ids` so the window scans beyond it) while kept promotions
    // later in the deck — which cost no network — still run. The deferred
    // outcome is reported only when the scan can make no more progress, so
    // a refill that fills the queue from kept copies never misreports.
    // (`pending_network_outcome`/`pending_daily_limit` are declared above,
    // before the deck refresh, so a deferred refresh outcome lands here.)
    let mut skipped_ids: HashSet<String> = held_rejections(app_data_dir).into_iter().collect();

    for _round in 0..(MAX_REFILL_ATTEMPTS * 2) {
        let mut excluded = currently_displayed_ids.to_vec();
        excluded.extend(skipped_ids.iter().cloned());

        let candidates = {
            let conn = db.lock();
            next_deck_candidates(&conn, app_data_dir, filter, &excluded, QUEUE_TARGET_UNUSED)?
        };

        if candidates.is_empty() {
            let unused = unused_count(db, filter)?;
            // Actual-count verdicts first: at/over target is TargetReached
            // (or the reset outcome when history was reset this refill)
            // regardless of which path deferred an outcome on the way.
            if unused >= QUEUE_TARGET_UNUSED {
                return Ok(if did_reset {
                    RefillOutcome::FilterExhaustedAndReset {
                        unused_count: unused,
                    }
                } else {
                    RefillOutcome::TargetReached {
                        unused_count: unused,
                    }
                });
            }
            let eligible = {
                let conn = db.lock();
                // Held/rejected photos are excluded too: they are not exhaustion, and resetting
                // history for them only reshuffles the same broken links.
                count_eligible_in_deck(&conn, filter, &excluded)?
            };
            // Deferred outcomes must not bypass the history-reset path
            // below: with nothing unused, eligible photos excluded only by
            // history (and this refill's skip set), and auto-reset on, the
            // reset runs instead of reporting the deferred outcome.
            // A retry-cap outcome (rejections/local failures exhausted
            // the deck, possibly below the caps) is NOT filter
            // exhaustion: resetting history for it would reshuffle shown
            // photos on a transient link failure, so it outranks the
            // reset exactly like it outranks the small-pool verdicts
            // below.
            let reset_pending = unused == 0
                && filter.auto_reset_history_on_exhaustion
                && !did_reset
                && !pending_retry_cap;
            if !reset_pending {
                // A deferred fresh-download outcome (budget spent /
                // throttled / offline) is reported once the scan is
                // exhausted — unless kept promotions already filled the
                // queue to target in the meantime (handled above).
                if pending_daily_limit || pending_network_outcome.is_some() || pending_retry_cap {
                    if pending_daily_limit {
                        if did_reset {
                            return Ok(RefillOutcome::FilterExhaustedAndReset {
                                unused_count: unused,
                            });
                        }
                        return Ok(RefillOutcome::DailyLimitReached {
                            unused_count: unused,
                        });
                    }
                    if let Some(outcome) = pending_network_outcome.clone() {
                        // Only the two network outcomes are ever deferred.
                        return Ok(match outcome {
                            RefillOutcome::Offline => RefillOutcome::Offline,
                            _ => RefillOutcome::RateLimitedOrBackedOff,
                        });
                    }
                    if pending_retry_cap {
                        return Ok(if did_reset {
                            RefillOutcome::FilterExhaustedAndReset {
                                unused_count: unused,
                            }
                        } else {
                            RefillOutcome::RetryCapReached {
                                unused_count: unused,
                            }
                        });
                    }
                }
                // The eligible==0 shortcut lands only here, AFTER the
                // deferred-outcome and history-reset checks above: with a
                // reset pending it must not short-circuit the reset (the
                // reset is what makes photos eligible again), and a deferred
                // throttled/offline/over-budget outcome outranks it.
                if eligible == 0 {
                    return Ok(if did_reset {
                        RefillOutcome::FilterExhaustedAndReset {
                            unused_count: unused,
                        }
                    } else {
                        RefillOutcome::SmallPoolFullyQueued {
                            unused_count: unused,
                        }
                    });
                }
                if unused > 0 {
                    return Ok(if did_reset {
                        RefillOutcome::FilterExhaustedAndReset {
                            unused_count: unused,
                        }
                    } else {
                        RefillOutcome::SmallPoolFullyQueued {
                            unused_count: unused,
                        }
                    });
                }
            }
            if !filter.auto_reset_history_on_exhaustion {
                return Ok(RefillOutcome::FilterExhaustedHoldingLast);
            }
            if did_reset {
                return Ok(RefillOutcome::FilterExhaustedAndReset {
                    unused_count: unused,
                });
            }
            let requeued = reset_history(db, filter, currently_displayed_ids)?;
            // Nothing requeued by the reset: there is nothing to show, and
            // mapping this to `FilterExhaustedAndReset { 0 }` would skip
            // the quiet period — the caller would sweep and re-run this
            // reset on every rotation forever. This covers the empty /
            // all-excluded deck (`eligible == 0`) AND the case where
            // eligible photos exist only via the `monitor_assignments`
            // union inside the reset (history preserved for an assigned
            // photo absent from the caller's displayed snapshot), which
            // also requeues nothing. Report the exhausted small pool.
            if requeued == 0 {
                // The requeue count is ON-DISK unused photos only: the
                // history clear also makes evicted/no-row DECK entries
                // newly eligible, and those cost a fresh download the
                // scan below can still make. Peek the next candidate
                // window — if anything is now eligible, keep scanning
                // (deferred outcomes still outrank the final verdict
                // when the scan exhausts) instead of conflating
                // zero-on-disk-requeue with exhaustion.
                let peek_excluded: Vec<String> = currently_displayed_ids
                    .iter()
                    .cloned()
                    .chain(skipped_ids.iter().cloned())
                    .collect();
                let has_candidates = {
                    let conn = db.lock();
                    !next_deck_candidates(
                        &conn,
                        app_data_dir,
                        filter,
                        &peek_excluded,
                        QUEUE_TARGET_UNUSED,
                    )?
                    .is_empty()
                };
                if has_candidates {
                    skipped_ids.extend(held_rejections(app_data_dir));
                    // NOT `did_reset`: the reset requeued nothing
                    // on-disk (`requeued == 0` above), so the
                    // `FilterExhaustedAndReset` verdict mapping —
                    // which is reserved for a reset that actually
                    // requeued on-disk photos — must not fire when
                    // this peeked candidate window later exhausts.
                    // Those verdicts then report the deferred
                    // DailyLimit/RetryCap/SmallPool outcomes instead
                    // of a spurious reset verdict the caller would
                    // sweep-and-rerun on every rotation.
                    continue;
                }
                // A deferred throttled/offline/over-budget outcome outranks
                // the small-pool verdict (same priority as the checks above
                // the reset path): reporting SmallPool here would put the
                // caller into its long quiet period and suppress refills
                // well past the deferred outcome's cooldown.
                if pending_daily_limit {
                    return Ok(RefillOutcome::DailyLimitReached { unused_count: 0 });
                }
                if let Some(outcome) = pending_network_outcome.clone() {
                    // Only the two network outcomes are ever deferred.
                    return Ok(match outcome {
                        RefillOutcome::Offline => RefillOutcome::Offline,
                        _ => RefillOutcome::RateLimitedOrBackedOff,
                    });
                }
                if pending_retry_cap {
                    return Ok(RefillOutcome::RetryCapReached { unused_count: 0 });
                }
                return Ok(RefillOutcome::SmallPoolFullyQueued { unused_count: 0 });
            }
            // Union, don't replace: photos rejected during this same call stay skipped.
            skipped_ids.extend(held_rejections(app_data_dir));
            did_reset = true;
            continue;
        }

        let mut progressed = false;
        let mut all_ready = true;
        let mut hit_daily_limit = false;
        for cand in &candidates {
            if !is_safe_photo_id(&cand.entry.id) {
                // DB deck ids are revalidated before any file path is
                // built from them (kept-candidate, free-copy and final
                // paths in `download_and_cache_photo` and
                // `candidate_has_free_copy` all interpolate the id): a
                // tampered/legacy row carrying `../` would otherwise
                // escape `photos_dir`. Skip this candidate only.
                tracing::warn!(id = %cand.entry.id, "ignoring deck candidate with unsafe photo id");
                pending_retry_cap = true;
                skipped_ids.insert(cand.entry.id.clone());
                all_ready = false;
                progressed = true;
                continue;
            }
            // Gate on the FILE's existence, not the candidate
            // snapshot's `already_on_disk` flag (core): the flag is
            // existence-only at snapshot time, so a final that landed
            // after the snapshot (or whose row flag was never set)
            // must still take the free adoption path, while a
            // zero-byte or oversized final must not count as ready —
            // require the same usable length bounds as a reusable
            // final (`0 < len <= MAX_IMAGE_BYTES`), else fall through
            // to the download path, which replaces an unusable final.
            let usable_len = std::fs::metadata(photos_dir.join(format!("{}.jpg", cand.entry.id)))
                .ok()
                .filter(|m| m.is_file() && m.len() > 0 && m.len() <= MAX_IMAGE_BYTES as u64)
                .map(|m| m.len());
            let already_usable = usable_len.is_some();
            if already_usable {
                // No download needed. A usable final with a PRESENT
                // cache row only needs its album/featured metadata to
                // follow the freshly synced deck entry (refresh) —
                // but with NO cache row (or `file_present = 0`, e.g.
                // evicted after the candidate snapshot) that UPDATE is
                // a no-op and the photo would count ready while never
                // entering the queue: adopt the on-disk final through
                // the insert path instead. Everything after the
                // insert/refresh mirrors the fallthrough `Cached`
                // arm below (inspected dims first, shuffle order,
                // deck dims, orientation verdict, eviction on
                // adoption) so the shortcut can never diverge from
                // the download path it bypasses.
                let final_path = photos_dir.join(format!("{}.jpg", cand.entry.id));
                let (width, height) = inspect_display_dimensions(&final_path)
                    .or(match (cand.entry.width, cand.entry.height) {
                        (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
                        _ => None,
                    })
                    .or_else(|| {
                        imagesize::size(&final_path)
                            .ok()
                            .map(|d| (d.width as u32, d.height as u32))
                    })
                    .unwrap_or((3840, 2160));
                let needs_adopt = {
                    let conn = db.lock();
                    match get_cached_photo(&conn, &cand.entry.id)? {
                        Some(row) => !row.file_present,
                        None => true,
                    }
                };
                if needs_adopt {
                    insert_cached(
                        db,
                        &NewCachedPhoto {
                            id: cand.entry.id.clone(),
                            rel_path: format!("wallpapers/photos/{}.jpg", cand.entry.id),
                            album_slug: cand.entry.album_slug.clone(),
                            album_url: cand.entry.album_url.clone(),
                            featured: cand.entry.featured,
                            fallback_used: cand.entry.fallback_used,
                            width,
                            height,
                            bytes: usable_len.unwrap_or(cand.entry.bytes),
                            downloaded_at: now_ms(),
                        },
                    )?;
                    // Eviction parity with the download path: the
                    // adopted row newly counts toward the cache
                    // total (incoming bytes 0 — it already counts).
                    if let Err(e) = evict_old_cached_files_preserving_history_unlocked(
                        db,
                        app_data_dir,
                        0,
                        max_cache_bytes,
                        currently_displayed_ids,
                    ) {
                        tracing::warn!("photo cache eviction failed: {e}");
                    }
                } else {
                    let conn = db.lock();
                    refresh_cached_photo_metadata(
                        &conn,
                        &cand.entry.id,
                        &cand.entry.album_slug,
                        &cand.entry.album_url,
                        cand.entry.featured,
                    )?;
                    // Parity with the adopt insert above and the
                    // download path's `insert_cached`: the inspected
                    // dims (inspect-first chain computed above) are
                    // written to the CACHE row too, not only to the
                    // deck row below — a refresh carrying stale
                    // cached dims would leave orientation/queue
                    // consumers reading the wrong axes. The stored
                    // `orientation` column derives from those dims
                    // (`insert_cached`/`upsert_cached_photo` compute it
                    // from width/height), so it must be rewritten from
                    // the same inspected dims here — an EXIF-rotated
                    // refresh swaps the axes but stale `orientation`
                    // would keep filtering the photo as its old axes.
                    conn.execute(
                        "UPDATE photos_cache SET width = ?1, height = ?2, orientation = ?3 WHERE id = ?4",
                        rusqlite::params![
                            i64::from(width),
                            i64::from(height),
                            Orientation::from_dimensions(width, height).as_str(),
                            cand.entry.id
                        ],
                    )?;
                }
                {
                    let conn = db.lock();
                    set_cached_photo_shuffle_order(&conn, &cand.entry.id, cand.sort_order)?;
                    update_deck_photo_dimensions(&conn, &cand.entry.id, width, height)?;
                }
                progressed = true;
                if filter
                    .orientation()
                    .is_some_and(|req| Orientation::from_dimensions(width, height) != req)
                {
                    // EXIF rotation flipped orientation; re-query for a matching photo.
                    all_ready = false;
                    break;
                }
                continue;
            }
            // No daily-budget gate here: kept/reusable candidates are
            // checked BEFORE the budget gate inside
            // `download_and_cache_photo` (a verified kept copy or a usable
            // final on disk costs no download), and only a FRESH network
            // fetch is gated by `downloads >= budget` there. Returning on
            // the budget here would skip free promotions later in the deck
            // and report the limit even when the queue could still fill.
            // Retry caps are checked only AFTER the kept-copy check: a
            // candidate with a verified free copy (usable final or kept
            // replacement) promotes at zero network cost inside
            // `download_and_cache_photo` even at the cap, so the caps
            // return only for a candidate that would need a fresh fetch.
            if api_rejections >= MAX_API_REJECTIONS || local_failures >= MAX_LOCAL_FAILURES {
                let has_free_copy =
                    candidate_has_free_copy(&photos_dir, &cand.entry.id, cand.entry.bytes).await;
                if !has_free_copy {
                    // Skip only THIS candidate: a later candidate may still
                    // resolve from a free copy (checked above per candidate),
                    // beyond the current window (it joins `skipped_ids`), or
                    // already on disk. The cap outcome is deferred until the
                    // scan exhausts (see `pending_retry_cap`).
                    pending_retry_cap = true;
                    skipped_ids.insert(cand.entry.id.clone());
                    all_ready = false;
                    progressed = true;
                    continue;
                }
            }

            let meta = ApiPhotoResponse {
                id: cand.entry.id.clone(),
                album_slug: cand.entry.album_slug.clone(),
                album_url: cand.entry.album_url.clone(),
                image_url: cand.entry.image_url.clone(),
                width: cand.entry.width,
                height: cand.entry.height,
                bytes: cand.entry.bytes,
                featured: cand.entry.featured,
                fallback_used: cand.entry.fallback_used,
            };

            match download_and_cache_photo(
                client,
                limiter,
                db,
                app_data_dir,
                &photos_dir,
                &meta,
                max_cache_bytes,
                currently_displayed_ids,
                &mut downloads,
                budget,
            )
            .await?
            {
                DownloadStep::Cached { width, height } => {
                    {
                        let conn = db.lock();
                        set_cached_photo_shuffle_order(&conn, &meta.id, cand.sort_order)?;
                        update_deck_photo_dimensions(&conn, &meta.id, width, height)?;
                    }
                    progressed = true;
                    if filter
                        .orientation()
                        .is_some_and(|req| Orientation::from_dimensions(width, height) != req)
                    {
                        // EXIF rotation flipped orientation; re-query for a matching photo.
                        all_ready = false;
                        break;
                    }
                }
                DownloadStep::RateLimited => {
                    // Abandon only this fresh candidate: it joins the skip
                    // set (the window scans beyond it next round) and the
                    // batch CONTINUES — a later candidate may still resolve
                    // from a kept copy at zero network cost. The outcome is
                    // deferred (see `pending_network_outcome`) and reported
                    // only when no further progress is possible.
                    skipped_ids.insert(meta.id.clone());
                    if pending_network_outcome.is_none() {
                        pending_network_outcome = Some(RefillOutcome::RateLimitedOrBackedOff);
                    }
                    all_ready = false;
                    progressed = true;
                }
                DownloadStep::Offline => {
                    // Same fresh-candidate abandonment as the throttled arm:
                    // kept promotions later in the batch still run.
                    skipped_ids.insert(meta.id.clone());
                    if pending_network_outcome.is_none() {
                        pending_network_outcome = Some(RefillOutcome::Offline);
                    }
                    all_ready = false;
                    progressed = true;
                }
                DownloadStep::Rejected { stale_url } => {
                    // Refresh the list once per photo; a photo rejected again is held back.
                    if note_rejection(app_data_dir, &meta.id) && stale_url {
                        let _ = invalidate_photo_deck(&db.lock(), &deck_key);
                    }
                    skipped_ids.insert(meta.id.clone());
                    api_rejections += 1;
                    // Even below the cap, this rejection may exhaust a
                    // finite deck: arm the deferred retry-cap outcome so
                    // exhaustion reports `RetryCapReached` (short
                    // re-ask delay) instead of `SmallPoolFullyQueued`
                    // (the 6h quiet period) or a spurious history reset.
                    // It only surfaces if the scan ends below target —
                    // kept promotions that fill the queue outrank it.
                    pending_retry_cap = true;
                    all_ready = false;
                    progressed = true;
                    break;
                }
                DownloadStep::BudgetExhausted => {
                    // Fresh download needed but the daily budget is spent:
                    // record it and keep scanning — a later candidate may
                    // still be reusable/kept at zero download cost. The
                    // candidate joins `skipped_ids` so the NEXT round's
                    // window scans BEYOND it (a kept copy may sit past the
                    // current window); that window advance is progress, and
                    // the daily limit is reported (deferred) only once the
                    // scan exhausts with nothing promoted for free.
                    hit_daily_limit = true;
                    pending_daily_limit = true;
                    skipped_ids.insert(meta.id.clone());
                    all_ready = false;
                    progressed = true;
                }
                DownloadStep::LocalFailure => {
                    // Local promotion/filesystem failure for this candidate only:
                    // skip it for the rest of this refill and try the next deck
                    // candidate instead of aborting the whole refill.
                    local_failures += 1;
                    tracing::warn!(
                        id = %meta.id,
                        local_failures,
                        "skipping photo after local promotion failure; continuing refill"
                    );
                    skipped_ids.insert(meta.id.clone());
                    // Same below-cap exhaustion reasoning as the
                    // rejection arm: a local failure that exhausts the
                    // deck reports the retry cap, not the small-pool
                    // verdict or a history reset.
                    pending_retry_cap = true;
                    all_ready = false;
                    progressed = true;
                }
            }
        }

        if all_ready {
            let unused = unused_count(db, filter)?;
            // Deferred fresh-download outcomes outrank the generic small-pool
            // verdict below: this batch was clean, but an earlier candidate
            // was throttled/offline (or over budget / over the retry caps)
            // and the queue is still below target.
            if unused < QUEUE_TARGET_UNUSED {
                if pending_daily_limit {
                    return Ok(if did_reset {
                        RefillOutcome::FilterExhaustedAndReset {
                            unused_count: unused,
                        }
                    } else {
                        RefillOutcome::DailyLimitReached {
                            unused_count: unused,
                        }
                    });
                }
                if let Some(outcome) = pending_network_outcome.clone() {
                    return Ok(match outcome {
                        RefillOutcome::Offline => RefillOutcome::Offline,
                        _ => RefillOutcome::RateLimitedOrBackedOff,
                    });
                }
                if pending_retry_cap {
                    return Ok(if did_reset {
                        RefillOutcome::FilterExhaustedAndReset {
                            unused_count: unused,
                        }
                    } else {
                        RefillOutcome::RetryCapReached {
                            unused_count: unused,
                        }
                    });
                }
            }
            return Ok(if did_reset {
                RefillOutcome::FilterExhaustedAndReset {
                    unused_count: unused,
                }
            } else if unused < QUEUE_TARGET_UNUSED {
                // Actual unused count decides, not the candidate window
                // size (already-on-disk candidates may not have moved it).
                RefillOutcome::SmallPoolFullyQueued {
                    unused_count: unused,
                }
            } else {
                RefillOutcome::TargetReached {
                    unused_count: unused,
                }
            });
        }
        if hit_daily_limit && !progressed {
            // Nothing could be promoted for free and every fresh fetch is
            // over budget: report the limit (not the generic retry cap).
            let unused = unused_count(db, filter)?;
            return Ok(if did_reset {
                RefillOutcome::FilterExhaustedAndReset {
                    unused_count: unused,
                }
            } else {
                RefillOutcome::DailyLimitReached {
                    unused_count: unused,
                }
            });
        }
        if !progressed {
            break;
        }
    }

    let unused = unused_count(db, filter)?;
    // Rounds exhausted with a deferred fresh-download outcome still owing:
    // report it over the generic retry cap (unless the queue filled).
    if unused < QUEUE_TARGET_UNUSED {
        if pending_daily_limit {
            if did_reset {
                return Ok(RefillOutcome::FilterExhaustedAndReset {
                    unused_count: unused,
                });
            }
            return Ok(RefillOutcome::DailyLimitReached {
                unused_count: unused,
            });
        }
        if let Some(outcome) = pending_network_outcome.clone() {
            return Ok(match outcome {
                RefillOutcome::Offline => RefillOutcome::Offline,
                _ => RefillOutcome::RateLimitedOrBackedOff,
            });
        }
    }
    Ok(if did_reset {
        RefillOutcome::FilterExhaustedAndReset {
            unused_count: unused,
        }
    } else if unused >= QUEUE_TARGET_UNUSED {
        // Rounds exhausted but the queue is actually at target (kept
        // promotions landed after the last verdict): report the target,
        // not the generic retry cap.
        RefillOutcome::TargetReached {
            unused_count: unused,
        }
    } else {
        RefillOutcome::RetryCapReached {
            unused_count: unused,
        }
    })
}

enum DeckFetch {
    Entries(Vec<DeckPhotoEntry>),
    /// The list endpoint reported unsupported (`EndpointNotFound`)
    /// mid-fetch, carrying the pages accumulated before it: the
    /// caller partial-syncs them like the other arms (merge without
    /// deleting the un-fetched tail or stamping freshness) before
    /// falling back to the legacy limited refill, instead of
    /// discarding pages already fetched.
    Unsupported(Vec<DeckPhotoEntry>),
    /// Limiter trip (or a throttled page) mid-fetch, carrying the pages
    /// accumulated before the trip: the caller merge-syncs them as a
    /// partial deck (no tail deletion, no freshness stamp) so a pool
    /// larger than one limiter window still lands in the deck instead
    /// of being discarded on every attempt.
    RateLimited(Vec<DeckPhotoEntry>),
    /// Network failure mid-fetch, carrying the pages accumulated before
    /// the failure for the same partial sync as `RateLimited` (without
    /// it, a connection drop after some pages discarded those pages
    /// wholesale — the next refill restarted from an empty deck even
    /// though the fetched pages were already in hand).
    Offline(Vec<DeckPhotoEntry>),
    /// Pagination failure mid-fetch (repeated cursor, an early
    /// `NoPhotos` after some pages, or the page cap truncating the
    /// list), carrying the pages accumulated before the failure plus
    /// the rejection message: the caller partial-syncs the accumulated
    /// entries (merge without deleting the un-fetched tail or stamping
    /// freshness, exactly like the throttle/offline arms) BEFORE
    /// aborting the refill with the error, so fetched pages are never
    /// discarded wholesale.
    Rejected(Vec<DeckPhotoEntry>, String),
    /// Any other fetch failure mid-pagination (unexpected HTTP status,
    /// invalid parameters, malformed JSON, ...), carrying the pages
    /// accumulated before the failure plus the ORIGINAL error: the
    /// caller partial-syncs the accumulated entries exactly like the
    /// `Rejected` arm, then propagates the original error unchanged.
    /// (Returning the error directly discarded every fetched page.)
    Failed(Vec<DeckPhotoEntry>, PhotoApiError),
}

async fn fetch_deck_entries<T: PhotoTransport>(
    client: &PhotoApiClient<T>,
    limiter: &SlidingRateLimiter,
    slugs: &[String],
    featured_only: bool,
    width: Option<u32>,
) -> PhotoApiResult<DeckFetch> {
    // Canonicalize + dedupe slugs before building per-album queries:
    // two spellings of one album must not be fetched twice (the refill
    // caller already canonicalizes; doing it here too keeps direct
    // callers honest). Unparseable slugs fall back to their raw form so
    // the client's own slug error path still decides them.
    let mut seen_slugs: HashSet<String> = HashSet::new();
    let canonical_slugs: Vec<String> = slugs
        .iter()
        .map(|slug| parse_album_slug(slug).unwrap_or_else(|| slug.clone()))
        .filter(|slug| seen_slugs.insert(slug.clone()))
        .collect();
    let queries: Vec<RandomPhotoQuery> = if canonical_slugs.is_empty() {
        vec![RandomPhotoQuery {
            album: None,
            featured: featured_only,
            width,
        }]
    } else {
        canonical_slugs
            .iter()
            .map(|slug| RandomPhotoQuery {
                album: Some(slug.clone()),
                featured: featured_only,
                width,
            })
            .collect()
    };

    let mut entries = Vec::new();
    for query in &queries {
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut finished = false;
        for _page in 0..MAX_PHOTO_LIST_PAGES {
            if !limiter.try_acquire() {
                // Limiter trip: hand back everything accumulated so far
                // (this and any earlier album queries) for a partial
                // sync instead of discarding pages already fetched —
                // a pool needing more pages than one window allows
                // would otherwise never sync at all.
                return Ok(DeckFetch::RateLimited(entries));
            }
            match client.fetch_photo_list_page(query, cursor.as_deref()).await {
                Ok(page) => {
                    limiter.note_success();
                    for item in page.items {
                        if !is_safe_photo_id(&item.id) || !is_allowed_image_url(&item.image_url) {
                            continue;
                        }
                        entries.push(DeckPhotoEntry {
                            id: item.id,
                            album_slug: item.album_slug,
                            album_url: item.album_url,
                            image_url: item.image_url,
                            width: item.width,
                            height: item.height,
                            bytes: item.bytes,
                            featured: item.featured,
                            fallback_used: item.fallback_used,
                        });
                    }
                    match page.next_cursor {
                        Some(next) if !next.is_empty() => {
                            // Any repeated cursor (not just the immediately previous one)
                            // means the server is cycling; bail instead of looping.
                            if !seen_cursors.insert(next.clone()) {
                                return Ok(DeckFetch::Rejected(
                                    entries,
                                    "photo list pagination did not progress".into(),
                                ));
                            }
                            cursor = Some(next);
                        }
                        _ => {
                            finished = true;
                            break;
                        }
                    }
                }
                Err(PhotoApiError::EndpointNotFound) => {
                    return Ok(DeckFetch::Unsupported(entries));
                }
                Err(PhotoApiError::NoPhotos) => {
                    // NoPhotos is only a legitimate finish on the first page (empty pool).
                    // On a later page the sync is incomplete: carry the accumulated
                    // entries to the caller, which partial-syncs them (merge without
                    // deleting the un-fetched tail or stamping freshness) before
                    // aborting, instead of discarding the fetched pages.
                    if cursor.is_some() {
                        return Ok(DeckFetch::Rejected(
                            entries,
                            "photo list pagination ended early (incomplete sync)".into(),
                        ));
                    }
                    finished = true;
                    break;
                }
                Err(e) if e.is_throttle() => {
                    limiter.note_throttled_with(e.retry_after());
                    return Ok(DeckFetch::RateLimited(entries));
                }
                Err(e) if e.is_network() => {
                    tracing::warn!("photo API unreachable: {e}");
                    limiter.note_network_error();
                    return Ok(DeckFetch::Offline(entries));
                }
                Err(e) => return Ok(DeckFetch::Failed(entries, e)),
            }
        }
        // The page cap was exhausted with a cursor still pending: the list is truncated, and
        // syncing it as complete would permanently drop the un-fetched tail. Carry the
        // accumulated entries out (partial-synced by the caller before aborting) instead
        // of discarding every fetched page.
        if !finished {
            return Ok(DeckFetch::Rejected(
                entries,
                "photo list pagination truncated".into(),
            ));
        }
    }
    Ok(DeckFetch::Entries(entries))
}

enum DownloadStep {
    Cached {
        width: u32,
        height: u32,
    },
    RateLimited,
    Offline,
    Rejected {
        stale_url: bool,
    },
    /// Local filesystem failure promoting/securing this candidate (final path could
    /// not be cleared, kept-copy promotion rename failed, …): the candidate is
    /// skipped for this refill instead of aborting the whole refill, and the secured
    /// copy (if any) stays on disk for a later attempt.
    LocalFailure,
    /// A fresh network fetch would be needed but the daily download budget
    /// is spent (`downloads >= max_downloads` at the fetch gate). Kept /
    /// reusable candidates never reach this (they cost no download and are
    /// resolved before the gate).
    BudgetExhausted,
}

#[allow(clippy::too_many_arguments)]
async fn download_and_cache_photo<T: PhotoTransport>(
    client: &PhotoApiClient<T>,
    limiter: &SlidingRateLimiter,
    db: &Arc<Mutex<Connection>>,
    app_data_dir: &Path,
    photos_dir: &Path,
    meta: &ApiPhotoResponse,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
    downloads: &mut usize,
    max_downloads: usize,
) -> PhotoApiResult<DownloadStep> {
    let rel_path = format!("wallpapers/photos/{}.jpg", meta.id);
    let final_path = app_data_dir.join(&rel_path);
    static PART_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let part_path = photos_dir.join(format!(
        "{}-{}-{}.jpg.part",
        meta.id,
        std::process::id(),
        PART_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    // Drop guard: cancelling this future mid-download (timeout/shutdown) must not leak the
    // .part file. After a successful rename the path no longer exists, so removal is a no-op.
    struct PartGuard(std::path::PathBuf);
    impl PartGuard {
        /// Keeps the secured replacement file instead of deleting it on drop (used when the
        /// final path cannot be cleared and the `.part` is the only copy of the download).
        fn keep(&mut self) {
            self.0 = std::path::PathBuf::new();
        }
    }
    impl Drop for PartGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let mut part_guard = PartGuard(part_path.clone());

    // Reuse an existing final file only when it looks intact; a zero-byte or oversized
    // leftover (interrupted earlier attempt) is discarded and downloaded again.
    let reusable = match tokio::fs::metadata(&final_path).await {
        Ok(m) => m.is_file() && m.len() > 0 && m.len() <= MAX_IMAGE_BYTES as u64,
        Err(_) => false,
    };
    // A non-reusable leftover (zero-byte/oversized) is NOT deleted yet: it is only removed
    // once a replacement download has been secured (just before the rename below), so a
    // throttled/offline/rejected attempt leaves the previous file untouched.
    let mut skip_rename = false;
    // Reuse a secured replacement kept by an earlier attempt whose final-path removal
    // failed: verify it (non-empty, within the size cap, and exactly the API byte count
    // when the API reported one) and promote it onto the final path BEFORE spending a
    // re-download. A kept file that FAILS verification is not deleted yet: like the
    // non-reusable final leftover above, it is only removed once a replacement has
    // been secured, so a throttled/offline/rejected re-download leaves it untouched.
    let mut stale_kept: Vec<std::path::PathBuf> = Vec::new();
    let mut reused_kept = false;
    // Whether THIS call promoted a file onto the final path (kept-candidate
    // rename, or the fresh-download rename below): a kept promotion spends
    // no network bytes, and a
    // pre-existing reusable/usable final was NOT promoted by this call — the
    // insert-failure restoration gate must cover the former without moving
    // or deleting the latter.
    let mut promoted_final = false;
    // A verified kept candidate whose promotion rename failed: alternate
    // verified candidates are tried next, and if none promotes, the candidate
    // is skipped (LocalFailure) instead of falling through to a re-download
    // of bytes already secured on disk.
    let mut kept_promotion_failed = false;
    if !reusable {
        let candidates = kept_candidate_paths(photos_dir, &meta.id).await;
        for (idx, candidate) in candidates.iter().enumerate() {
            let Ok(m) = tokio::fs::metadata(candidate).await else {
                continue;
            };
            let verified = m.is_file()
                && m.len() > 0
                && m.len() <= MAX_IMAGE_BYTES as u64
                && (meta.bytes == 0 || m.len() == meta.bytes);
            if !verified {
                stale_kept.push(candidate.clone());
                continue;
            }
            let remove_final = if final_path.exists() {
                tokio::fs::remove_file(&final_path).await
            } else {
                Ok(())
            };
            if let Err(e) = remove_final {
                let existing_usable = match tokio::fs::metadata(&final_path).await {
                    Ok(m) => m.is_file() && m.len() > 0 && m.len() <= MAX_IMAGE_BYTES as u64,
                    Err(_) => false,
                };
                if existing_usable {
                    // The kept file appeared while a usable final landed: drop the
                    // duplicate kept copies (the replacement — the existing final —
                    // is already secured on disk) and cache that final as before.
                    let _ = tokio::fs::remove_file(candidate).await;
                    for stale in stale_kept.drain(..) {
                        let _ = tokio::fs::remove_file(&stale).await;
                    }
                    skip_rename = true;
                    break;
                }
                // Final still cannot be cleared: the secured replacement stays at
                // its kept name for the next attempt; skip this candidate instead
                // of aborting the whole refill.
                tracing::warn!(
                    id = %meta.id,
                    final_path = %final_path.display(),
                    kept = %candidate.display(),
                    err = %e,
                    "could not remove leftover photo; secured replacement kept, skipping candidate"
                );
                return Ok(DownloadStep::LocalFailure);
            }
            if skip_rename {
                break;
            }
            match tokio::fs::rename(candidate, &final_path).await {
                Ok(()) => {
                    reused_kept = true;
                    promoted_final = true;
                    // Kept-reuse is not a network fetch: it is never charged
                    // (charging happens only at a successful network fetch,
                    // below).
                    // Replacement secured at the final path: unverified/duplicate
                    // kept copies may now go (the promoted copy is the final).
                    for stale in stale_kept.drain(..) {
                        let _ = tokio::fs::remove_file(&stale).await;
                    }
                    for rest in &candidates[idx + 1..] {
                        let _ = tokio::fs::remove_file(rest).await;
                    }
                    break;
                }
                Err(e) => {
                    // Promotion failed: the kept file is still the only copy of
                    // the download; leave it in place and try the NEXT verified
                    // candidate (an alternate kept copy may promote cleanly).
                    // Only if no verified candidate promotes is this candidate
                    // skipped for this refill (see the post-loop gate below).
                    tracing::warn!(
                        id = %meta.id,
                        kept = %candidate.display(),
                        err = %e,
                        "could not promote kept photo replacement; keeping it and trying alternates"
                    );
                    kept_promotion_failed = true;
                }
            }
        }
        if kept_promotion_failed && !reused_kept && !skip_rename {
            // Every verified kept candidate failed to promote: the secured
            // bytes stay at their kept names for a later attempt. Skip this
            // candidate instead of spending a re-download on bytes already
            // on disk (they would charge at fetch and likely fail to promote
            // the same way).
            return Ok(DownloadStep::LocalFailure);
        }
    }
    if !reusable && !reused_kept && !skip_rename {
        // Daily-budget gate, AFTER the kept/reusable checks above: only a
        // fresh network fetch is gated, so a spent budget never blocks a
        // free kept-copy promotion or a usable final already on disk.
        if *downloads >= max_downloads {
            return Ok(DownloadStep::BudgetExhausted);
        }
        // Take the token right before the request.
        if !limiter.try_acquire() {
            return Ok(DownloadStep::RateLimited);
        }
        let downloaded = client
            .download_image_to(&meta.image_url, &part_path, MAX_IMAGE_BYTES as u64)
            .await;
        let _downloaded_bytes = match downloaded {
            Ok(bytes) => {
                limiter.note_success();
                // Charge the download ONCE, here at the successful network
                // fetch: the bytes are spent whatever local step fails next
                // (final-path removal, promotion rename, DB insert). Later
                // reuse of the secured kept copy charges 0, so the download
                // is counted exactly once across attempts — never double-
                // charged on reuse, never free on an insert failure.
                *downloads += 1;
                charge_photo_download(db);
                bytes
            }
            Err(e) if e.is_throttle() => {
                let _ = tokio::fs::remove_file(&part_path).await;
                limiter.note_throttled_with(e.retry_after());
                return Ok(DownloadStep::RateLimited);
            }
            Err(e) if e.is_network() => {
                let _ = tokio::fs::remove_file(&part_path).await;
                tracing::warn!("photo download failed: {e}");
                limiter.note_network_error();
                return Ok(DownloadStep::Offline);
            }
            // 403 / 404 / oversized / empty: this photo is unusable, the API is fine.
            Err(PhotoApiError::UnexpectedStatus(status)) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                tracing::warn!(id = %meta.id, status, "rejecting image download");
                return Ok(DownloadStep::Rejected {
                    stale_url: matches!(status, 403 | 404),
                });
            }
            Err(PhotoApiError::NoPhotos | PhotoApiError::Rejected(_)) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                tracing::warn!(id = %meta.id, "rejecting image download");
                return Ok(DownloadStep::Rejected { stale_url: false });
            }
            // A local `.part` write failure (disk full, locked target, …)
            // is a per-candidate local failure like the promotion/rename
            // failures below — it must not abort the whole refill (and
            // every later candidate) via `Err`.
            Err(PhotoApiError::Io(e)) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                tracing::warn!(
                    id = %meta.id,
                    err = %e,
                    "could not write downloaded photo to temporary file; skipping candidate"
                );
                return Ok(DownloadStep::LocalFailure);
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(e);
            }
        };

        // Replacement secured: now the non-reusable leftover may go (rename would replace
        // it on Unix, but remove first so Windows rename semantics match too).
        if !reusable && final_path.exists() {
            if let Err(e) = tokio::fs::remove_file(&final_path).await {
                // The remove failed (e.g. the leftover is locked on Windows, where the
                // rename below would then fail the whole refill). If the existing file is
                // in fact usable, keep it and drop the duplicate download; otherwise
                // propagate a distinct error and KEEP the secured replacement at
                // `part_path` for the next attempt instead of discarding it silently.
                let existing_usable = match tokio::fs::metadata(&final_path).await {
                    Ok(m) => m.is_file() && m.len() > 0 && m.len() <= MAX_IMAGE_BYTES as u64,
                    Err(_) => false,
                };
                if existing_usable {
                    tracing::warn!(
                        id = %meta.id,
                        path = %final_path.display(),
                        err = %e,
                        "could not remove leftover photo file; keeping the existing usable file"
                    );
                    skip_rename = true;
                    // The existing final was already on disk and was NOT
                    // promoted by this call (`promoted_final` stays false), so
                    // a later insert failure leaves it untouched. The dropped
                    // duplicate download was already charged at fetch time.
                    let _ = tokio::fs::remove_file(&part_path).await;
                    // The existing usable final is the secured replacement: stale
                    // kept copies are duplicates now and may go.
                    for stale in stale_kept.drain(..) {
                        let _ = tokio::fs::remove_file(&stale).await;
                    }
                } else {
                    // Move the secured replacement to a sweep-exempt `.jpg.kept` name:
                    // a leftover `.jpg.part` would be deleted by the next refill's
                    // sweep before it could be reused. `secure_kept_copy` tries the
                    // canonical kept name, then unique alternate kept names when a
                    // prior kept file cannot be removed/renamed onto. The `.part`
                    // guard is disarmed ONLY once the copy is secured at a kept
                    // name; if every rename fails the guard stays armed (its drop
                    // removes the stranded `.part`) rather than disarming first and
                    // leaking the only copy at a sweep-deleted name.
                    let kept_dest = secure_kept_copy(&part_path, photos_dir, &meta.id).await;
                    let secured = kept_dest != part_path;
                    tracing::warn!(
                        id = %meta.id,
                        path = %final_path.display(),
                        replacement = %kept_dest.display(),
                        secured,
                        err = %e,
                        "could not remove leftover photo file; keeping secured replacement"
                    );
                    if secured {
                        part_guard.keep();
                        // Replacement secured at its kept name: stale/unverified
                        // kept copies from earlier attempts may now go.
                        for stale in stale_kept.drain(..) {
                            if stale != kept_dest {
                                let _ = tokio::fs::remove_file(&stale).await;
                            }
                        }
                    }
                    // Fresh-download failure: already charged once at fetch
                    // (the network bytes are spent regardless of this local
                    // failure); do not charge again here.
                    return Ok(DownloadStep::LocalFailure);
                }
            }
        }
        // Commit order: rename into place first, insert the DB row next, and only then evict
        // — a failed rename/insert must not cost the user already-cached photos
        // (no eviction before commit). The download budget was already charged
        // once at fetch time above: the bytes were spent regardless of any
        // local failure that follows.
        if !skip_rename {
            match tokio::fs::rename(&part_path, &final_path).await {
                Ok(()) => {
                    promoted_final = true;
                    // Replacement secured at the final path: unverified kept
                    // copies from earlier attempts are duplicates now.
                    for stale in stale_kept.drain(..) {
                        let _ = tokio::fs::remove_file(&stale).await;
                    }
                }
                Err(e) => {
                    // Promotion rename failed: secure the download at a kept name
                    // (guard disarmed only once secured there) and skip this
                    // candidate instead of aborting the refill. Stale kept copies
                    // stay: no replacement was secured at the final path.
                    let kept_dest = secure_kept_copy(&part_path, photos_dir, &meta.id).await;
                    let secured = kept_dest != part_path;
                    tracing::warn!(
                        id = %meta.id,
                        final_path = %final_path.display(),
                        replacement = %kept_dest.display(),
                        secured,
                        err = %e,
                        "could not promote downloaded photo; keeping secured replacement and skipping candidate"
                    );
                    if secured {
                        part_guard.keep();
                    }
                    // Fresh-download failure: already charged once at fetch
                    // (see the fetch site) — the network bytes are gone
                    // either way, and charging here again would double-count
                    // the same download on its eventual kept-reuse success.
                    // Kept-reuse spends no network bytes and charges nothing,
                    // on failure or on the eventual reuse success.
                    return Ok(DownloadStep::LocalFailure);
                }
            }
        }
    }

    // EXIF-aware display size (axes swap for orientations 5-8), then API metadata, then
    // raw header size, then a 4K default.
    let inspect_path = final_path.clone();
    let inspected = tokio::task::spawn_blocking(move || inspect_display_dimensions(&inspect_path))
        .await
        .ok()
        .flatten();
    let (width, height) = inspected
        .or(match (meta.width, meta.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
            _ => None,
        })
        .or_else(|| {
            imagesize::size(&final_path)
                .ok()
                .map(|d| (d.width as u32, d.height as u32))
        })
        .unwrap_or((3840, 2160));

    let on_disk_bytes = tokio::fs::metadata(&final_path)
        .await
        .map(|m| m.len())
        .unwrap_or(meta.bytes);

    if let Err(err) = insert_cached(
        db,
        &NewCachedPhoto {
            id: meta.id.clone(),
            rel_path,
            album_slug: meta.album_slug.clone(),
            album_url: meta.album_url.clone(),
            featured: meta.featured,
            fallback_used: meta.fallback_used,
            width,
            height,
            bytes: on_disk_bytes,
            downloaded_at: now_ms(),
        },
    ) {
        if promoted_final {
            // Not committed: restore the final THIS call promoted (a fresh
            // download's rename, or a kept candidate promoted onto the final
            // path) to its kept name instead of deleting the only copy, so
            // the next attempt can re-promote it without a re-download. The
            // download was already charged once at fetch time (a kept
            // promotion charged nothing and its reuse stays free), so the
            // restored copy is never double-charged. A pre-existing final
            // (reusable, or the usable final kept when removal failed) was
            // not promoted by this call and is left untouched. Only when no
            // kept name could be secured at all does the file go (an
            // orphaned final with no DB row would burn cache budget forever).
            let kept_dest = secure_kept_copy(&final_path, photos_dir, &meta.id).await;
            if kept_dest == final_path {
                let _ = tokio::fs::remove_file(&final_path).await;
            }
        }
        return Err(err);
    }
    // Committed: any kept copies of this photo are duplicates of the final file
    // (e.g. left beside a reusable final). The replacement is secured at the final
    // path, so they may go rather than squatting outside the cache budget.
    for kept in kept_candidate_paths(photos_dir, &meta.id).await {
        let _ = tokio::fs::remove_file(&kept).await;
    }
    // No charge here: a fresh download was charged once at fetch time, and
    // kept/reusable reuse charges 0.
    // Evict after the commit: the new row is in place (and not itself evictable), and a
    // failed eviction only leaves the cache temporarily over its limit. Incoming bytes are
    // 0 here: the row just inserted already counts toward the current total, so passing
    // `on_disk_bytes` again would double-count it and evict one photo too many.
    if let Err(e) = evict_old_cached_files_preserving_history_unlocked(
        db,
        app_data_dir,
        0,
        max_cache_bytes,
        currently_displayed_ids,
    ) {
        tracing::warn!("photo cache eviction failed: {e}");
    }

    Ok(DownloadStep::Cached { width, height })
}

#[allow(clippy::too_many_arguments)]
async fn refill_queue_limited<T: PhotoTransport>(
    client: &PhotoApiClient<T>,
    limiter: &SlidingRateLimiter,
    db: &Arc<Mutex<Connection>>,
    app_data_dir: &Path,
    filter: &PhotoFilter,
    max_cache_bytes: u64,
    currently_displayed_ids: &[String],
    max_downloads: usize,
) -> PhotoApiResult<RefillOutcome> {
    if filter.matches_nothing() {
        return Ok(RefillOutcome::SmallPoolFullyQueued { unused_count: 0 });
    }
    // In-memory charges whose persistence failed earlier today are
    // authoritative: spend the caller's DB-derived budget only after them.
    let max_downloads = effective_max_downloads_with_floor_for(
        &unpersisted_key(db),
        max_downloads,
        cached_photos_for_floor(db, filter),
    );
    // Canonical-dedupe the slugs (mirror of the deck path): distinct
    // spellings of one album canonicalize to the same slug, and fetching
    // it twice per refill burns limiter budget for duplicate pages.
    // First occurrence wins, order preserved.
    let mut seen_slugs: HashSet<String> = HashSet::new();
    let slugs: Vec<String> = filter
        .album_slugs
        .iter()
        .filter_map(|s| parse_album_slug(s))
        .filter(|s| seen_slugs.insert(s.clone()))
        .collect();

    let photos_dir = app_data_dir.join("wallpapers").join("photos");
    tokio::fs::create_dir_all(&photos_dir).await?;
    sweep_stale_parts(&photos_dir).await;
    sweep_kept_files(&photos_dir, db, filter, currently_displayed_ids).await;

    let mut attempts = 0_usize;
    // One fetch-retry after a zero-requeue history reset (see Case B
    // below): the reset clears history even when no on-disk file is
    // requeued (evicted/no-row photos), making API photos newly
    // eligible — that outcome is not pool exhaustion.
    let mut did_zero_reset_retry = false;
    let mut consecutive_queue_dups = 0_usize;
    let mut queue_dups_total = 0_usize;
    let mut history_dups = 0_usize;
    let mut api_rejections = 0_usize;
    let mut local_failures = 0_usize;
    let mut downloads = 0_usize;
    // Held rejections (recorded by the deck path and by this path) must also keep the
    // random fallback from re-downloading a photo whose signed link keeps failing.
    let mut skipped_ids: HashSet<String> = held_rejections(app_data_dir).into_iter().collect();

    loop {
        let unused = unused_count(db, filter)?;
        if unused >= QUEUE_TARGET_UNUSED {
            return Ok(RefillOutcome::TargetReached {
                unused_count: unused,
            });
        }
        // No pre-fetch budget gate here: a spent budget must not block a
        // candidate that resolves from a kept copy inside
        // `download_and_cache_photo` at zero download cost (the kept checks
        // run BEFORE its budget gate). A candidate that does need a fresh
        // fetch hits that inner gate and reports the limit; the attempts
        // cap bounds the wasted fetches.
        if attempts >= MAX_REFILL_ATTEMPTS {
            // Case B: everything eligible was already shown.
            if history_dups > 0 && unused == 0 {
                if filter.auto_reset_history_on_exhaustion {
                    let after = reset_history(db, filter, currently_displayed_ids)?;
                    // `after` counts ON-DISK unused photos only. A reset
                    // that requeued nothing may still have cleared the
                    // history of evicted/no-row photos, making them
                    // newly eligible API photos: fetch again (once, with
                    // a fresh attempt budget) instead of conflating
                    // zero-on-disk-requeue with an exhausted pool. Only
                    // a second zero-requeue reset in the same refill is
                    // the exhausted small pool (see the deck path): keep
                    // the caller's quiet period instead of re-sweeping
                    // every rotation.
                    if after == 0 {
                        if !did_zero_reset_retry {
                            did_zero_reset_retry = true;
                            attempts = 0;
                            history_dups = 0;
                            consecutive_queue_dups = 0;
                            queue_dups_total = 0;
                            // The retry is a fresh fetch budget like the
                            // attempt reset above: rejections counted
                            // before the reset must not instantly trip
                            // the MAX_API_REJECTIONS gate at the retry's
                            // first loop top (attempts was exhausting the
                            // same pass that accumulated them).
                            api_rejections = 0;
                            continue;
                        }
                        return Ok(RefillOutcome::SmallPoolFullyQueued { unused_count: 0 });
                    }
                    return Ok(RefillOutcome::FilterExhaustedAndReset {
                        unused_count: after,
                    });
                }
                return Ok(RefillOutcome::FilterExhaustedHoldingLast);
            }
            // Case A: only queue / on-screen duplicates; resetting history would do nothing.
            if history_dups == 0 && queue_dups_total > 0 {
                return Ok(RefillOutcome::SmallPoolFullyQueued {
                    unused_count: unused,
                });
            }
            return Ok(RefillOutcome::RetryCapReached {
                unused_count: unused,
            });
        }
        if api_rejections >= MAX_API_REJECTIONS {
            return Ok(RefillOutcome::RetryCapReached {
                unused_count: unused,
            });
        }
        // Same explicit bound as the deck path (attempts already bound this
        // loop, but the local-failure skip-set gets its own cap value rather
        // than depending on attempt accounting staying aligned).
        if local_failures >= MAX_LOCAL_FAILURES {
            return Ok(RefillOutcome::RetryCapReached {
                unused_count: unused,
            });
        }
        if !limiter.try_acquire() {
            return Ok(RefillOutcome::RateLimitedOrBackedOff);
        }
        attempts += 1;

        let album = if slugs.is_empty() {
            None
        } else {
            Some(slugs[rand::random::<usize>() % slugs.len()].clone())
        };
        let query = RandomPhotoQuery {
            album,
            featured: filter.featured_only,
            width: filter.image_width,
        };
        let meta = match client.fetch_random(&query).await {
            Ok(meta) => {
                limiter.note_success();
                meta
            }
            Err(e) if e.is_throttle() => {
                limiter.note_throttled_with(e.retry_after());
                return Ok(RefillOutcome::RateLimitedOrBackedOff);
            }
            Err(e) if e.is_network() => {
                tracing::warn!("photo API unreachable: {e}");
                limiter.note_network_error();
                return Ok(RefillOutcome::Offline);
            }
            Err(
                PhotoApiError::NoPhotos
                | PhotoApiError::InvalidParameters
                | PhotoApiError::UnexpectedStatus(_)
                | PhotoApiError::Json(_)
                | PhotoApiError::Rejected(_),
            ) => {
                // A rejected photo/URL (including unsafe id/URL validation at the client
                // boundary): this photo is unusable, the API itself is fine.
                api_rejections += 1;
                continue;
            }
            Err(e) => return Err(e),
        };

        if !is_safe_photo_id(&meta.id) || !is_allowed_image_url(&meta.image_url) {
            tracing::warn!(id = %meta.id, "ignoring photo with unsafe id or imageUrl outside https://*.iantruongphotography.com");
            api_rejections += 1;
            continue;
        }

        if skipped_ids.contains(&meta.id) {
            // Held (or rejected earlier in this refill): do not download it again. A held
            // skip is NOT an API rejection: the API answered fine with a photo we already
            // know is unusable, so it must not count toward MAX_API_REJECTIONS (that cap
            // exists for API-side rejections). The refill is still bounded by
            // MAX_REFILL_ATTEMPTS above (`attempts` was already incremented for this
            // request), so held skips cannot spin forever either.
            continue;
        }

        // Every non-unique classification below is a duplicate of a cached
        // photo (by id): its album/featured metadata must still follow the
        // freshly fetched response, exactly like the deck path's
        // already-on-disk arm (`refresh_cached_photo_metadata` above).
        // Without this, a reclassified cached photo keeps its stale
        // album/featured forever: it never counts as new under the filter
        // it actually belongs to now. The UPDATE is a no-op when no cache
        // row exists (blacklist/orientation decided from the response).
        let refresh_dup_metadata = |meta: &ApiPhotoResponse| -> PhotoApiResult<()> {
            let conn = db.lock();
            refresh_cached_photo_metadata(
                &conn,
                &meta.id,
                &meta.album_slug,
                &meta.album_url,
                meta.featured,
            )?;
            Ok(())
        };
        match classify(db, &meta, filter, currently_displayed_ids)? {
            CandidateStatus::AlreadyInUnusedQueue => {
                refresh_dup_metadata(&meta)?;
                consecutive_queue_dups += 1;
                queue_dups_total += 1;
                // Small album (< 5 photos): every unseen photo is already queued on disk.
                if consecutive_queue_dups >= SMALL_ALBUM_EXIT_CONSECUTIVE_DUPS && history_dups == 0
                {
                    let unused_now = unused_count(db, filter)?;
                    return Ok(RefillOutcome::SmallPoolFullyQueued {
                        unused_count: unused_now,
                    });
                }
                continue;
            }
            CandidateStatus::AlreadyInHistory => {
                refresh_dup_metadata(&meta)?;
                consecutive_queue_dups = 0;
                history_dups += 1;
                continue;
            }
            CandidateStatus::Blacklisted | CandidateStatus::OrientationMismatch => {
                refresh_dup_metadata(&meta)?;
                consecutive_queue_dups = 0;
                continue;
            }
            CandidateStatus::UniqueAndUnseen => {
                consecutive_queue_dups = 0;
            }
        }

        match download_and_cache_photo(
            client,
            limiter,
            db,
            app_data_dir,
            &photos_dir,
            &meta,
            max_cache_bytes,
            currently_displayed_ids,
            &mut downloads,
            max_downloads,
        )
        .await?
        {
            DownloadStep::Cached { .. } => {}
            DownloadStep::RateLimited => return Ok(RefillOutcome::RateLimitedOrBackedOff),
            DownloadStep::Offline => return Ok(RefillOutcome::Offline),
            DownloadStep::Rejected { stale_url } => {
                // Record like the deck path so a twice-rejected photo is held back from
                // later refills (both paths), and skip it for the rest of this refill.
                // Like the deck arm: a first rejection on a stale (403/404)
                // link invalidates the deck, whose entries carry the same
                // dead signed URLs — discarding `stale_url` here left the
                // deck serving them until its next refresh.
                if note_rejection(app_data_dir, &meta.id) && stale_url {
                    let _ = invalidate_photo_deck(&db.lock(), &filter.deck_key());
                }
                skipped_ids.insert(meta.id.clone());
                api_rejections += 1;
                continue;
            }
            DownloadStep::BudgetExhausted => {
                return Ok(RefillOutcome::DailyLimitReached {
                    unused_count: unused,
                });
            }
            DownloadStep::LocalFailure => {
                // Local promotion/filesystem failure for this candidate only: skip
                // it for the rest of this refill and keep refilling others instead
                // of aborting via `?`. Attempts already counted bound the loop.
                local_failures += 1;
                tracing::warn!(
                    id = %meta.id,
                    local_failures,
                    "skipping photo after local promotion failure; continuing refill"
                );
                skipped_ids.insert(meta.id.clone());
                continue;
            }
        }
    }
}

#[cfg(test)]
mod rejection_tests {
    use super::*;

    #[test]
    fn a_photo_rejected_twice_is_held_back_per_data_folder() {
        let (a, b) = (Path::new("/data-a"), Path::new("/data-b"));
        assert!(
            note_rejection(a, "p1"),
            "first rejection refreshes the list"
        );
        assert!(held_rejections(a).is_empty());
        assert!(!note_rejection(a, "p1"));
        assert_eq!(held_rejections(a), ["p1"]);
        assert!(held_rejections(b).is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{FnTransport, HttpResponse};
    use crate::decoder::test_util::{make_jpeg, with_exif_orientation};
    use crate::{API_RANDOM_URL, RATE_LIMIT_WINDOW};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use truongpaper_core::{
        get_cached_photo, get_history_entry, history_count, mark_file_evicted, mark_photo_shown,
        SQLITE_SCHEMA_SQL,
    };

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "truongpaper-photoapi-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn new_db() -> Arc<Mutex<Connection>> {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SQLITE_SCHEMA_SQL).unwrap();
        Arc::new(Mutex::new(conn))
    }

    fn filter(albums: &[&str]) -> PhotoFilter {
        PhotoFilter {
            album_slugs: albums.iter().map(|s| s.to_string()).collect(),
            featured_only: false,
            required_orientation: None,
            auto_reset_history_on_exhaustion: true,
            image_width: None,
        }
    }

    fn meta_json(id: &str, slug: &str, w: u32, h: u32, bytes: u64) -> String {
        format!(
            r#"{{"albumSlug":"{slug}","albumUrl":"https://iantruongphotography.com/album/{slug}",
            "bytes":{bytes},"fallbackUsed":false,"featured":false,"height":{h},"id":"{id}",
            "imageUrl":"https://photos-api.iantruongphotography.com/v1/images/{id}","width":{w}}}"#
        )
    }

    #[derive(Default)]
    struct Counters {
        json: AtomicUsize,
        images: AtomicUsize,
        queries: Mutex<Vec<Vec<(String, String)>>>,
    }

    /// Fake API: `script(n)` answers the n-th `/v1/photos/random` call; every image download
    /// returns `image`.
    fn fake<S>(script: S, image: Vec<u8>) -> (impl PhotoTransport, Arc<Counters>)
    where
        S: Fn(usize) -> HttpResponse + Send + Sync + 'static,
    {
        let counters = Arc::new(Counters::default());
        let c = counters.clone();
        let t = FnTransport(move |url: &str, q: &[(&str, &str)]| {
            if url == API_RANDOM_URL {
                c.queries.lock().push(
                    q.iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                );
                let n = c.json.fetch_add(1, Ordering::SeqCst);
                Ok(script(n))
            } else {
                c.images.fetch_add(1, Ordering::SeqCst);
                Ok(HttpResponse {
                    status: 200,
                    body: image.clone(),
                    retry_after: None,
                })
            }
        });
        (t, counters)
    }

    fn seed_shown(db: &Arc<Mutex<Connection>>, dir: &Path, ids: &[&str], slug: &str, bytes: u64) {
        std::fs::create_dir_all(dir.join("wallpapers/photos")).unwrap();
        let mut conn = db.lock();
        for (i, id) in ids.iter().enumerate() {
            upsert_cached_photo(
                &conn,
                &NewCachedPhoto {
                    id: id.to_string(),
                    rel_path: format!("wallpapers/photos/{id}.jpg"),
                    album_slug: slug.into(),
                    album_url: format!("https://iantruongphotography.com/album/{slug}"),
                    featured: false,
                    fallback_used: false,
                    width: 100,
                    height: 50,
                    bytes,
                    downloaded_at: i as i64,
                },
            )
            .unwrap();
            std::fs::write(
                dir.join(format!("wallpapers/photos/{id}.jpg")),
                vec![0u8; bytes as usize],
            )
            .unwrap();
            mark_photo_shown(&mut conn, id).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn assert_send<T: Send>(_: &T) {}

    #[tokio::test]
    async fn fills_queue_to_target_with_exif_aware_orientation() {
        let dir = TempDir::new();
        let db = new_db();
        let landscape = make_jpeg(64, 48);
        let rotated = with_exif_orientation(&landscape, 6);
        let (t, counters) = fake(
            |n| HttpResponse::json(200, &meta_json(&format!("p{n}"), "alpha", 64, 48, 1000)),
            rotated,
        );
        let limiter = SlidingRateLimiter::new();

        let all = filter(&[]);
        let fut = refill_queue(&t, &limiter, &db, &dir.0, &all, 1 << 30, &[]);
        assert_send(&fut);
        let outcome = fut.await.unwrap();

        assert_eq!(outcome, RefillOutcome::TargetReached { unused_count: 5 });
        assert_eq!(counters.json.load(Ordering::SeqCst), 5);
        assert_eq!(counters.images.load(Ordering::SeqCst), 5);
        assert_eq!(
            limiter.remaining(),
            90 - 10,
            "JSON calls and downloads share the budget"
        );
        assert!(
            counters.queries.lock().iter().all(|q| q.is_empty()),
            "no-params request"
        );

        let conn = db.lock();
        let row = get_cached_photo(&conn, "p0").unwrap().unwrap();
        // API metadata said 64x48 but EXIF rotates the sensor buffer: stored as portrait.
        assert_eq!((row.width, row.height), (48, 64));
        assert_eq!(row.orientation, "portrait");
        assert!(row.file_present && row.last_shown_at.is_none());
        assert!(dir.0.join("wallpapers/photos/p0.jpg").exists());
        assert!(!dir.0.join("wallpapers/photos/p0.jpg.part").exists());
    }

    #[tokio::test]
    async fn kept_replacement_is_reused_instead_of_redownloading() {
        let dir = TempDir::new();
        let db = new_db();
        let photos_dir = dir.0.join("wallpapers/photos");
        std::fs::create_dir_all(&photos_dir).unwrap();
        let jpeg = make_jpeg(64, 48);
        // Non-reusable zero-byte final leftover + a secured kept replacement whose size
        // matches the API byte count exactly.
        std::fs::write(photos_dir.join("kept1.jpg"), b"").unwrap();
        std::fs::write(kept_part_path(&photos_dir, "kept1"), &jpeg).unwrap();
        // Any image download at all would fail the test (the transport returns JSON).
        let (t, counters) = fake(
            |_| HttpResponse::json(500, "{}"),
            b"should-not-be-downloaded".to_vec(),
        );
        let client = PhotoApiClient::new(&t);
        let limiter = SlidingRateLimiter::new();
        let meta = ApiPhotoResponse {
            id: "kept1".into(),
            album_slug: "alpha".into(),
            album_url: "https://iantruongphotography.com/album/alpha".into(),
            image_url: "https://photos-api.iantruongphotography.com/v1/images/kept1".into(),
            width: Some(64),
            height: Some(48),
            bytes: jpeg.len() as u64,
            featured: false,
            fallback_used: false,
        };
        let mut downloads = 0usize;
        let step = download_and_cache_photo(
            &client,
            &limiter,
            &db,
            &dir.0,
            &photos_dir,
            &meta,
            1 << 30,
            &[],
            &mut downloads,
            usize::MAX,
        )
        .await
        .unwrap();
        assert!(matches!(step, DownloadStep::Cached { .. }));
        assert_eq!(
            counters.images.load(Ordering::SeqCst),
            0,
            "kept replacement must be promoted, not re-downloaded"
        );
        assert_eq!(
            downloads, 0,
            "kept reuse spends no network fetch and must not charge the download budget"
        );
        assert_eq!(std::fs::read(photos_dir.join("kept1.jpg")).unwrap(), jpeg);
        assert!(!kept_part_path(&photos_dir, "kept1").exists());
        // The sweep must not delete a kept replacement either (other-photo case covered
        // by the .kept suffix never matching the `.jpg.part` sweep).
        std::fs::write(kept_part_path(&photos_dir, "other"), &jpeg).unwrap();
        sweep_stale_parts(&photos_dir).await;
        assert!(kept_part_path(&photos_dir, "other").exists());
    }

    #[tokio::test]
    async fn sends_album_and_featured_parameters() {
        let dir = TempDir::new();
        let db = new_db();
        let (t, counters) = fake(
            |n| HttpResponse::json(200, &meta_json(&format!("q{n}"), "alpha-1", 64, 48, 10)),
            make_jpeg(8, 8),
        );
        let mut f = filter(&["https://iantruongphotography.com/album/Alpha-1"]);
        f.featured_only = true;
        let limiter = SlidingRateLimiter::new();
        refill_queue(&t, &limiter, &db, &dir.0, &f, 1 << 30, &[])
            .await
            .unwrap();
        let q = counters.queries.lock()[0].clone();
        assert_eq!(
            q,
            vec![
                ("album".into(), "alpha-1".into()),
                ("featured".into(), "true".into())
            ]
        );
    }

    #[tokio::test]
    async fn no_requests_when_queue_already_full() {
        let dir = TempDir::new();
        let db = new_db();
        {
            let conn = db.lock();
            std::fs::create_dir_all(dir.0.join("wallpapers/photos")).unwrap();
            for i in 0..5 {
                let id = format!("x{i}");
                std::fs::write(dir.0.join(format!("wallpapers/photos/{id}.jpg")), b"x").unwrap();
                upsert_cached_photo(
                    &conn,
                    &NewCachedPhoto {
                        id: id.clone(),
                        rel_path: format!("wallpapers/photos/{id}.jpg"),
                        album_slug: "a".into(),
                        album_url: "u".into(),
                        featured: false,
                        fallback_used: false,
                        width: 2,
                        height: 1,
                        bytes: 1,
                        downloaded_at: i,
                    },
                )
                .unwrap();
            }
        }
        let (t, counters) = fake(|_| HttpResponse::json(500, ""), vec![]);
        let out = refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&[]),
            1 << 30,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::TargetReached { unused_count: 5 });
        assert_eq!(counters.json.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn small_album_exits_after_four_consecutive_queue_duplicates() {
        let dir = TempDir::new();
        let db = new_db();
        // Album with exactly two photos: a, b, then a/b forever.
        let (t, counters) = fake(
            |n| {
                let id = if n % 2 == 0 { "a" } else { "b" };
                HttpResponse::json(200, &meta_json(id, "tiny-1", 64, 48, 100))
            },
            make_jpeg(64, 48),
        );
        let limiter = SlidingRateLimiter::new();
        let out = refill_queue(
            &t,
            &limiter,
            &db,
            &dir.0,
            &filter(&["tiny-1"]),
            1 << 30,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::SmallPoolFullyQueued { unused_count: 2 });
        // 2 unique downloads + 4 consecutive duplicates; far fewer than 12 attempts.
        assert_eq!(counters.json.load(Ordering::SeqCst), 6);
        assert_eq!(counters.images.load(Ordering::SeqCst), 2);
        assert_eq!(
            history_count(&db.lock()).unwrap(),
            0,
            "history must not be reset"
        );
    }

    #[tokio::test]
    async fn single_photo_album_on_screen_is_not_downloaded_or_reset() {
        let dir = TempDir::new();
        let db = new_db();
        seed_shown(&db, &dir.0, &["only"], "solo-1", 10);
        let (t, counters) = fake(
            |_| HttpResponse::json(200, &meta_json("only", "solo-1", 100, 50, 10)),
            make_jpeg(8, 8),
        );
        let displayed = vec!["only".to_string()];
        let out = refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&["solo-1"]),
            1 << 30,
            &displayed,
        )
        .await
        .unwrap();
        // The on-screen photo counts as queued: 4 duplicates, no history reset, no download.
        assert_eq!(out, RefillOutcome::SmallPoolFullyQueued { unused_count: 0 });
        assert_eq!(counters.images.load(Ordering::SeqCst), 0);
        assert_eq!(history_count(&db.lock()).unwrap(), 1);
    }

    #[tokio::test]
    async fn exhausted_filter_resets_history_except_on_screen_photo() {
        let dir = TempDir::new();
        let db = new_db();
        seed_shown(&db, &dir.0, &["a", "b", "c"], "trio-1", 10);
        let (t, counters) = fake(
            |n| {
                let id = ["a", "b", "c"][n % 3];
                HttpResponse::json(200, &meta_json(id, "trio-1", 100, 50, 10))
            },
            make_jpeg(8, 8),
        );
        let displayed = vec!["c".to_string()];
        let out = refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&["trio-1"]),
            1 << 30,
            &displayed,
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            RefillOutcome::FilterExhaustedAndReset { unused_count: 2 }
        );
        assert_eq!(
            counters.json.load(Ordering::SeqCst),
            12,
            "uses the full 12 attempts"
        );
        assert_eq!(
            counters.images.load(Ordering::SeqCst),
            0,
            "zero downloads: cached files requeued"
        );
        let conn = db.lock();
        assert!(get_history_entry(&conn, "a").unwrap().is_none());
        assert!(get_history_entry(&conn, "c").unwrap().is_some());
    }

    #[tokio::test]
    async fn exhausted_filter_holds_when_auto_reset_disabled() {
        let dir = TempDir::new();
        let db = new_db();
        seed_shown(&db, &dir.0, &["a", "b"], "duo-1", 10);
        let (t, _) = fake(
            |n| HttpResponse::json(200, &meta_json(["a", "b"][n % 2], "duo-1", 100, 50, 10)),
            make_jpeg(8, 8),
        );
        let mut f = filter(&["duo-1"]);
        f.auto_reset_history_on_exhaustion = false;
        let out = refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &f,
            1 << 30,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::FilterExhaustedHoldingLast);
        assert_eq!(history_count(&db.lock()).unwrap(), 2);
    }

    #[tokio::test]
    async fn evicted_history_photo_is_not_redownloaded() {
        let dir = TempDir::new();
        let db = new_db();
        seed_shown(&db, &dir.0, &["gone"], "x-1", 10);
        std::fs::remove_file(dir.0.join("wallpapers/photos/gone.jpg")).unwrap();
        mark_file_evicted(&db.lock(), "gone").unwrap();
        let (t, counters) = fake(
            |n| {
                let id = if n < 3 {
                    "gone".to_string()
                } else {
                    format!("fresh{n}")
                };
                HttpResponse::json(200, &meta_json(&id, "x-1", 64, 48, 10))
            },
            make_jpeg(64, 48),
        );
        let out = refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&[]),
            1 << 30,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::TargetReached { unused_count: 5 });
        assert_eq!(counters.images.load(Ordering::SeqCst), 5);
        assert!(
            !get_cached_photo(&db.lock(), "gone")
                .unwrap()
                .unwrap()
                .file_present
        );
    }

    #[tokio::test]
    async fn throttle_response_starts_backoff_and_blocks_next_refill() {
        let dir = TempDir::new();
        let db = new_db();
        let (t, counters) = fake(|_| HttpResponse::json(503, ""), vec![]);
        let limiter = SlidingRateLimiter::new();
        let out = refill_queue(&t, &limiter, &db, &dir.0, &filter(&[]), 1 << 30, &[])
            .await
            .unwrap();
        assert_eq!(out, RefillOutcome::RateLimitedOrBackedOff);
        assert_eq!(limiter.consecutive_failures(), 1);
        assert!(limiter.cooldown_remaining().is_some());
        // Second call is refused locally without touching the network.
        let out = refill_queue(&t, &limiter, &db, &dir.0, &filter(&[]), 1 << 30, &[])
            .await
            .unwrap();
        assert_eq!(out, RefillOutcome::RateLimitedOrBackedOff);
        assert_eq!(counters.json.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn image_download_403_rejects_that_photo_without_throttling() {
        let dir = TempDir::new();
        let db = new_db();
        let (t, counters) = {
            let c = Arc::new(Counters::default());
            let c2 = c.clone();
            (
                FnTransport(move |url: &str, _: &[(&str, &str)]| {
                    Ok(if url == API_RANDOM_URL {
                        let n = c2.json.fetch_add(1, Ordering::SeqCst);
                        HttpResponse::json(200, &meta_json(&format!("p{n}"), "a-1", 64, 48, 10))
                    } else {
                        c2.images.fetch_add(1, Ordering::SeqCst);
                        HttpResponse::json(403, "")
                    })
                }),
                c,
            )
        };
        let limiter = SlidingRateLimiter::new();
        let out = refill_queue(&t, &limiter, &db, &dir.0, &filter(&[]), 1 << 30, &[])
            .await
            .unwrap();
        assert_eq!(out, RefillOutcome::RetryCapReached { unused_count: 0 });
        assert!(limiter.cooldown_remaining().is_none(), "no global throttle");
        assert_eq!(limiter.consecutive_failures(), 0);
        assert_eq!(counters.images.load(Ordering::SeqCst), MAX_API_REJECTIONS);
        assert!(get_cached_photo(&db.lock(), "p0").unwrap().is_none());
        assert!(!dir.0.join("wallpapers/photos/p0.jpg.part").exists());
    }

    #[tokio::test]
    async fn image_download_429_honours_retry_after() {
        let dir = TempDir::new();
        let db = new_db();
        let t = FnTransport(|url: &str, _: &[(&str, &str)]| {
            Ok(if url == API_RANDOM_URL {
                HttpResponse::json(200, &meta_json("p", "a-1", 64, 48, 10))
            } else {
                HttpResponse {
                    status: 429,
                    body: vec![],
                    retry_after: Some(Duration::from_secs(90)),
                }
            })
        });
        let limiter = SlidingRateLimiter::new();
        let out = refill_queue(&t, &limiter, &db, &dir.0, &filter(&[]), 1 << 30, &[])
            .await
            .unwrap();
        assert_eq!(out, RefillOutcome::RateLimitedOrBackedOff);
        assert!(limiter.cooldown_remaining().unwrap() > Duration::from_secs(80));
    }

    #[tokio::test]
    async fn network_error_goes_offline_with_cooldown_and_no_hot_loop() {
        let dir = TempDir::new();
        let db = new_db();
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let t = FnTransport(move |_: &str, _: &[(&str, &str)]| {
            c.fetch_add(1, Ordering::SeqCst);
            Err(PhotoApiError::Transport("dns".into()))
        });
        let limiter = SlidingRateLimiter::new();
        let out = refill_queue(&t, &limiter, &db, &dir.0, &filter(&[]), 1 << 30, &[])
            .await
            .unwrap();
        assert_eq!(out, RefillOutcome::Offline);
        assert!(limiter.is_offline());
        assert!(limiter.cooldown_remaining().is_some());
        let out = refill_queue(&t, &limiter, &db, &dir.0, &filter(&[]), 1 << 30, &[])
            .await
            .unwrap();
        assert_eq!(out, RefillOutcome::RateLimitedOrBackedOff);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "second call stays local");
    }

    #[tokio::test]
    async fn failed_download_does_not_evict_cached_photos() {
        let dir = TempDir::new();
        let db = new_db();
        seed_shown(&db, &dir.0, &["old1", "old2"], "x-1", 1000);
        let t = FnTransport(|url: &str, _: &[(&str, &str)]| {
            Ok(if url == API_RANDOM_URL {
                HttpResponse::json(200, &meta_json("big", "x-1", 64, 48, 1000))
            } else {
                HttpResponse::json(500, "")
            })
        });
        refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&[]),
            2000,
            &[],
        )
        .await
        .unwrap();
        let conn = db.lock();
        assert!(
            get_cached_photo(&conn, "old1")
                .unwrap()
                .unwrap()
                .file_present
        );
        assert!(dir.0.join("wallpapers/photos/old1.jpg").exists());
    }

    #[tokio::test]
    async fn oversized_download_is_rejected_and_leaves_no_part_file() {
        let dir = TempDir::new();
        let db = new_db();
        let (t, _) = fake(
            |n| HttpResponse::json(200, &meta_json(&format!("p{n}"), "a-1", 64, 48, 10)),
            vec![1; 64],
        );
        let client = PhotoApiClient::new(&t);
        let photos = dir.0.join("wallpapers/photos");
        std::fs::create_dir_all(&photos).unwrap();
        let err = client
            .download_image_to(
                "https://photos-api.iantruongphotography.com/v1/images/x",
                &photos.join("x.jpg.part"),
                32,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PhotoApiError::Rejected(_)));
        assert!(!photos.join("x.jpg.part").exists());
        drop(db);
    }

    #[tokio::test]
    async fn exhausted_local_budget_makes_no_requests() {
        let dir = TempDir::new();
        let db = new_db();
        let (t, counters) = fake(|_| HttpResponse::json(500, ""), vec![]);
        let limiter = SlidingRateLimiter::with_limits(0, RATE_LIMIT_WINDOW);
        let out = refill_queue(&t, &limiter, &db, &dir.0, &filter(&[]), 1 << 30, &[])
            .await
            .unwrap();
        assert_eq!(out, RefillOutcome::RateLimitedOrBackedOff);
        assert_eq!(counters.json.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn budget_running_out_mid_refill_stops_before_download() {
        let dir = TempDir::new();
        let db = new_db();
        let (t, counters) = fake(
            |n| HttpResponse::json(200, &meta_json(&format!("p{n}"), "a-1", 64, 48, 10)),
            make_jpeg(64, 48),
        );
        // 3 slots: json+image (p0), json+image (p1) would need 4.
        let limiter = SlidingRateLimiter::with_limits(3, RATE_LIMIT_WINDOW);
        let out = refill_queue(&t, &limiter, &db, &dir.0, &filter(&[]), 1 << 30, &[])
            .await
            .unwrap();
        assert_eq!(out, RefillOutcome::RateLimitedOrBackedOff);
        assert_eq!(counters.json.load(Ordering::SeqCst), 2);
        assert_eq!(counters.images.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn repeated_404_gives_up_without_burning_all_attempts() {
        let dir = TempDir::new();
        let db = new_db();
        let (t, counters) = fake(
            |_| HttpResponse::json(404, r#"{"error":"no_photos"}"#),
            vec![],
        );
        let out = refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&["nope-1"]),
            1 << 30,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::RetryCapReached { unused_count: 0 });
        assert_eq!(counters.json.load(Ordering::SeqCst), MAX_API_REJECTIONS);
    }

    #[tokio::test]
    async fn unsafe_ids_and_insecure_urls_are_rejected() {
        let dir = TempDir::new();
        let db = new_db();
        let bad_id = r#"{"albumSlug":"a","albumUrl":"u","bytes":1,"fallbackUsed":false,"featured":false,
            "id":"../../evil","imageUrl":"https://img.test/x","width":1,"height":1}"#;
        let http_url = r#"{"albumSlug":"a","albumUrl":"u","bytes":1,"fallbackUsed":false,"featured":false,
            "id":"fine","imageUrl":"http://img.test/x","width":1,"height":1}"#;
        let (t, counters) = fake(
            move |n| HttpResponse::json(200, if n % 2 == 0 { bad_id } else { http_url }),
            make_jpeg(8, 8),
        );
        let out = refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&[]),
            1 << 30,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::RetryCapReached { unused_count: 0 });
        assert_eq!(counters.images.load(Ordering::SeqCst), 0);
        assert!(is_safe_photo_id("e95f46a6b4d6b9b772df7c79"));
        assert!(!is_safe_photo_id("a/b") && !is_safe_photo_id("") && !is_safe_photo_id("a.b"));
    }

    #[tokio::test]
    async fn orientation_mismatches_are_skipped_before_download() {
        let dir = TempDir::new();
        let db = new_db();
        let (t, counters) = fake(
            |n| HttpResponse::json(200, &meta_json(&format!("l{n}"), "a-1", 4000, 3000, 10)),
            make_jpeg(8, 8),
        );
        let mut f = filter(&[]);
        f.required_orientation = Some("portrait".into());
        let out = refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &f,
            1 << 30,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::RetryCapReached { unused_count: 0 });
        assert_eq!(counters.json.load(Ordering::SeqCst), MAX_REFILL_ATTEMPTS);
        assert_eq!(counters.images.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn undecodable_image_falls_back_to_api_metadata_dimensions() {
        let dir = TempDir::new();
        let db = new_db();
        let (t, _) = fake(
            |n| HttpResponse::json(200, &meta_json(&format!("z{n}"), "a-1", 3000, 4000, 10)),
            b"not a real jpeg".to_vec(),
        );
        refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&[]),
            1 << 30,
            &[],
        )
        .await
        .unwrap();
        let row = get_cached_photo(&db.lock(), "z0").unwrap().unwrap();
        assert_eq!(
            (row.width, row.height, row.orientation.as_str()),
            (3000, 4000, "portrait")
        );
    }

    #[tokio::test]
    async fn refill_evicts_shown_files_but_keeps_their_history() {
        let dir = TempDir::new();
        let db = new_db();
        seed_shown(&db, &dir.0, &["old1", "old2"], "x-1", 1000);
        let (t, _) = fake(
            |n| HttpResponse::json(200, &meta_json(&format!("n{n}"), "x-1", 64, 48, 1000)),
            make_jpeg(64, 48),
        );
        // Budget 2000 bytes: with 2000 cached, the first downloaded photo frees the oldest.
        refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&[]),
            2000,
            &[],
        )
        .await
        .unwrap();
        let conn = db.lock();
        assert!(
            !get_cached_photo(&conn, "old1")
                .unwrap()
                .unwrap()
                .file_present
        );
        assert!(!dir.0.join("wallpapers/photos/old1.jpg").exists());
        assert!(get_history_entry(&conn, "old1").unwrap().is_some());
        assert!(get_history_entry(&conn, "old2").unwrap().is_some());
    }

    #[test]
    fn effective_budget_preserves_cached_floor_over_backlog() {
        // The caller's budget carries the floor `max(remaining,
        // 3 - cached)`; backlog subtraction must exempt the floor
        // portion or >= 3 unpersisted charges on a capped day would
        // zero the budget and deadlock the backlog flush (which only
        // runs on a successful fetch the zeroed gate blocks).
        reset_unpersisted_downloads_for_tests();
        let set_backlog = |key: &str, n: u32| {
            UNPERSISTED_DOWNLOADS
                .lock()
                .insert(key.to_string(), (local_day(), n));
        };
        set_backlog("test-db-a", 5);
        let eff = |max: usize, cached: usize| {
            effective_max_downloads_with_floor_for("test-db-a", max, cached)
        };
        // Capped day, nothing cached: budget is exactly the floor (3).
        assert_eq!(eff(3, 0), 3);
        // Larger budget: ordinary subtraction wins above the floor.
        assert_eq!(eff(10, 0), 5);
        // Floor portion is capped by the caller's budget.
        assert_eq!(eff(2, 1), 2);
        assert_eq!(eff(0, 0), 0);
        // With >= 3 cached there is no floor to preserve.
        assert_eq!(eff(10, 3), 5);
        set_backlog("test-db-a", 20);
        assert_eq!(eff(10, 5), 0);
        assert_eq!(eff(3, 0), 3);
        // Keyed isolation: another database's backlog is untouched by
        // this key's charges (parallel refills/tests cannot pollute
        // each other through the shared ledger anymore).
        assert_eq!(
            effective_max_downloads_with_floor_for("test-db-b", 10, 0),
            10
        );
        assert_eq!(effective_max_downloads_with_floor(10, 0), 10);
        reset_unpersisted_downloads_for_tests();
    }

    #[test]
    fn refill_threshold_is_two() {
        assert!(needs_refill(0) && needs_refill(2));
        assert!(!needs_refill(3));
    }

    #[tokio::test]
    async fn invalid_filter_slugs_match_nothing_without_fetching() {
        let dir = TempDir::new();
        let db = new_db();
        let (t, counters) = fake(|_| HttpResponse::json(500, ""), vec![]);
        // Supplied-but-invalid slugs (incl. the Albums-with-none-enabled sentinel) match
        // nothing: no fetch, no widening to all photos, no error.
        let out = refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&["bad slug!"]),
            1,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::SmallPoolFullyQueued { unused_count: 0 });
        assert_eq!(counters.json.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn classify_wrapper_maps_queue_vs_history() {
        let db = new_db();
        let dir = TempDir::new();
        seed_shown(&db, &dir.0, &["seen"], "s-1", 5);
        {
            let conn = db.lock();
            upsert_cached_photo(
                &conn,
                &NewCachedPhoto {
                    id: "queued".into(),
                    rel_path: "wallpapers/photos/queued.jpg".into(),
                    album_slug: "s-1".into(),
                    album_url: "u".into(),
                    featured: false,
                    fallback_used: false,
                    width: 2,
                    height: 1,
                    bytes: 1,
                    downloaded_at: 9,
                },
            )
            .unwrap();
        }
        let resp = |id: &str| -> ApiPhotoResponse {
            serde_json::from_str(&meta_json(id, "s-1", 4000, 3000, 1)).unwrap()
        };
        let conn = db.lock();
        assert_eq!(
            classify_candidate_photo(&conn, &resp("queued"), None).unwrap(),
            CandidateStatus::AlreadyInUnusedQueue
        );
        assert_eq!(
            classify_candidate_photo(&conn, &resp("seen"), None).unwrap(),
            CandidateStatus::AlreadyInHistory
        );
        assert_eq!(
            classify_candidate_photo(&conn, &resp("fresh"), Some("portrait")).unwrap(),
            CandidateStatus::OrientationMismatch
        );
        assert_eq!(
            classify_candidate_photo(&conn, &resp("fresh"), Some("landscape")).unwrap(),
            CandidateStatus::UniqueAndUnseen
        );
    }

    #[tokio::test]
    async fn deck_refill_walks_every_featured_photo_once_then_reshuffles() {
        let dir = TempDir::new();
        let db = new_db();
        let img = make_jpeg(64, 48);
        let list_calls = Arc::new(AtomicUsize::new(0));
        let image_calls = Arc::new(AtomicUsize::new(0));
        let lc = list_calls.clone();
        let ic = image_calls.clone();
        let items_json: Vec<String> = (0..7)
            .map(|i| {
                format!(
                    r#"{{"albumSlug":"a","albumUrl":"https://iantruongphotography.com/album/a",
                    "bytes":100,"fallbackUsed":false,"featured":true,"height":48,"id":"f{i}",
                    "imageUrl":"https://photos-api.iantruongphotography.com/v1/images/f{i}","width":64}}"#
                )
            })
            .collect();
        let page0 = format!(
            r#"{{"items":[{}],"fallbackUsed":false,"nextCursor":"1"}}"#,
            items_json[..4].join(",")
        );
        let page1 = format!(
            r#"{{"items":[{}],"fallbackUsed":false,"nextCursor":null}}"#,
            items_json[4..].join(",")
        );
        let transport = FnTransport(move |url: &str, q: &[(&str, &str)]| {
            if url == crate::API_PHOTOS_URL {
                lc.fetch_add(1, Ordering::SeqCst);
                let has_cursor = q.iter().any(|(k, _)| *k == "cursor");
                Ok(HttpResponse::json(
                    200,
                    if has_cursor { &page1 } else { &page0 },
                ))
            } else {
                ic.fetch_add(1, Ordering::SeqCst);
                Ok(HttpResponse {
                    status: 200,
                    body: img.clone(),
                    retry_after: None,
                })
            }
        });
        let limiter = SlidingRateLimiter::new();
        let mut f = filter(&[]);
        f.featured_only = true;
        f.required_orientation = Some("landscape".into());

        // Pass 1: see all 7 featured photos with zero repeats.
        let mut pass1 = Vec::new();
        let mut displayed = Vec::new();
        for _ in 0..7 {
            let next = truongpaper_core::pop_next_queued_photo(&db.lock(), &dir.0, &f).unwrap();
            let id = match next {
                Some((id, _)) => id,
                None => {
                    refill_queue_with_deck(
                        &transport,
                        &limiter,
                        &db,
                        &dir.0,
                        &f,
                        1 << 30,
                        &displayed,
                        usize::MAX,
                        false,
                    )
                    .await
                    .unwrap();
                    truongpaper_core::pop_next_queued_photo(&db.lock(), &dir.0, &f)
                        .unwrap()
                        .expect("photo queued from deck")
                        .0
                }
            };
            mark_photo_shown(&mut db.lock(), &id).unwrap();
            displayed = vec![id.clone()];
            pass1.push(id);
        }
        let mut sorted1 = pass1.clone();
        sorted1.sort();
        assert_eq!(sorted1, ["f0", "f1", "f2", "f3", "f4", "f5", "f6"]);
        assert_eq!(
            list_calls.load(Ordering::SeqCst),
            2,
            "only 2 paginated list calls"
        );
        assert_eq!(
            image_calls.load(Ordering::SeqCst),
            7,
            "each photo downloaded once"
        );

        // Next refill sees exact exhaustion, resets history preserving displayed, zero downloads!
        let out = refill_queue_with_deck(
            &transport,
            &limiter,
            &db,
            &dir.0,
            &f,
            1 << 30,
            &displayed,
            usize::MAX,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            RefillOutcome::FilterExhaustedAndReset { unused_count: 6 }
        );
        assert_eq!(
            image_calls.load(Ordering::SeqCst),
            7,
            "reuses cached files with zero downloads"
        );

        // Pass 2: walks the remaining 6 without repeating the currently displayed photo.
        let mut pass2 = Vec::new();
        loop {
            let next = truongpaper_core::pop_next_queued_photo(&db.lock(), &dir.0, &f).unwrap();
            let Some((id, _)) = next else {
                break;
            };
            mark_photo_shown(&mut db.lock(), &id).unwrap();
            pass2.push(id);
        }
        assert_eq!(pass2.len(), 6);
        assert!(!pass2.contains(&displayed[0]));
    }

    #[tokio::test]
    async fn deck_fetch_limiter_trip_partial_syncs_accumulated_pages() {
        let dir = TempDir::new();
        let db = new_db();
        let f = filter(&["nature"]);
        let key = f.deck_key();
        // Seed a complete deck from an earlier era: a partial sync must
        // neither delete this un-fetched tail nor stamp freshness.
        {
            let mut conn = db.lock();
            sync_photo_deck(
                &mut conn,
                &key,
                &[DeckPhotoEntry {
                    id: "tail".into(),
                    album_slug: "nature".into(),
                    album_url: "https://iantruongphotography.com/album/nature".into(),
                    image_url: "https://photos-api.iantruongphotography.com/v1/images/tail".into(),
                    width: Some(64),
                    height: Some(48),
                    bytes: 100,
                    featured: false,
                    fallback_used: false,
                }],
                100,
            )
            .unwrap();
        }
        let img = make_jpeg(64, 48);
        let transport = FnTransport(move |url: &str, q: &[(&str, &str)]| {
            if url == crate::API_PHOTOS_URL {
                let has_cursor = q.iter().any(|(k, _)| *k == "cursor");
                let items = if has_cursor {
                    vec![meta_json("d2", "nature", 64, 48, 100)]
                } else {
                    vec![
                        meta_json("d0", "nature", 64, 48, 100),
                        meta_json("d1", "nature", 64, 48, 100),
                    ]
                };
                let next = if has_cursor { "null" } else { r#""1""# };
                Ok(HttpResponse::json(
                    200,
                    &format!(
                        r#"{{"items":[{}],"fallbackUsed":false,"nextCursor":{next}}}"#,
                        items.join(",")
                    ),
                ))
            } else {
                Ok(HttpResponse {
                    status: 200,
                    body: img.clone(),
                    retry_after: None,
                })
            }
        });
        // One request per window: page 0 lands, page 1 trips the limiter.
        let limiter = SlidingRateLimiter::with_limits(1, Duration::from_secs(300));
        let out = refill_queue_with_deck(
            &transport,
            &limiter,
            &db,
            &dir.0,
            &f,
            1 << 30,
            &[],
            usize::MAX,
            false,
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::RateLimitedOrBackedOff);
        let conn = db.lock();
        assert_eq!(
            photo_deck_count(&conn, &key).unwrap(),
            3,
            "partial pages merged alongside the un-fetched tail"
        );
        assert_eq!(
            photo_deck_refreshed_at(&conn, &key).unwrap(),
            Some(100),
            "partial sync must not stamp the deck fresh"
        );
        let tail_present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM photo_deck WHERE filter_key = ?1 AND photo_id = 'tail')",
                rusqlite::params![key],
                |r| r.get(0),
            )
            .unwrap();
        assert!(tail_present, "un-fetched tail entry preserved");
    }

    #[tokio::test]
    async fn deck_fetch_network_error_partial_syncs_accumulated_pages() {
        let dir = TempDir::new();
        let db = new_db();
        let f = filter(&["nature"]);
        let key = f.deck_key();
        {
            let mut conn = db.lock();
            sync_photo_deck(
                &mut conn,
                &key,
                &[DeckPhotoEntry {
                    id: "tail".into(),
                    album_slug: "nature".into(),
                    album_url: "https://iantruongphotography.com/album/nature".into(),
                    image_url: "https://photos-api.iantruongphotography.com/v1/images/tail".into(),
                    width: Some(64),
                    height: Some(48),
                    bytes: 100,
                    featured: false,
                    fallback_used: false,
                }],
                100,
            )
            .unwrap();
        }
        let img = make_jpeg(64, 48);
        let transport = FnTransport(move |url: &str, q: &[(&str, &str)]| {
            if url == crate::API_PHOTOS_URL {
                if q.iter().any(|(k, _)| *k == "cursor") {
                    return Err(PhotoApiError::Transport("connection dropped".into()));
                }
                let items = vec![
                    meta_json("d0", "nature", 64, 48, 100),
                    meta_json("d1", "nature", 64, 48, 100),
                ];
                Ok(HttpResponse::json(
                    200,
                    &format!(
                        r#"{{"items":[{}],"fallbackUsed":false,"nextCursor":"1"}}"#,
                        items.join(",")
                    ),
                ))
            } else {
                Ok(HttpResponse {
                    status: 200,
                    body: img.clone(),
                    retry_after: None,
                })
            }
        });
        let out = refill_queue_with_deck(
            &transport,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &f,
            1 << 30,
            &[],
            usize::MAX,
            false,
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::Offline);
        let conn = db.lock();
        assert_eq!(
            photo_deck_count(&conn, &key).unwrap(),
            3,
            "pages fetched before the network failure are partial-synced, tail kept"
        );
        assert_eq!(
            photo_deck_refreshed_at(&conn, &key).unwrap(),
            Some(100),
            "network partial sync must not stamp the deck fresh"
        );
    }

    #[tokio::test]
    async fn deck_fetch_pagination_failure_partial_syncs_before_aborting() {
        // Repeated cursor, early NoPhotos, and truncation all abort the
        // refill — but the pages fetched before the failure must be
        // partial-synced first (tail kept, no freshness stamp), not
        // discarded. Mirrors the throttle/network partial-sync tests.
        fn seed_tail(db: &Arc<Mutex<Connection>>, key: &str) {
            let mut conn = db.lock();
            sync_photo_deck(
                &mut conn,
                key,
                &[DeckPhotoEntry {
                    id: "tail".into(),
                    album_slug: "nature".into(),
                    album_url: "https://iantruongphotography.com/album/nature".into(),
                    image_url: "https://photos-api.iantruongphotography.com/v1/images/tail".into(),
                    width: Some(64),
                    height: Some(48),
                    bytes: 100,
                    featured: false,
                    fallback_used: false,
                }],
                100,
            )
            .unwrap();
        }
        let img = make_jpeg(64, 48);

        // Repeated cursor: page 2 hands back the page-1 cursor again.
        {
            let dir = TempDir::new();
            let db = new_db();
            let f = filter(&["nature"]);
            let key = f.deck_key();
            seed_tail(&db, &key);
            let img2 = img.clone();
            let transport = FnTransport(move |url: &str, q: &[(&str, &str)]| {
                if url == crate::API_PHOTOS_URL {
                    let items = if q.iter().any(|(k, _)| *k == "cursor") {
                        vec![meta_json("d2", "nature", 64, 48, 100)]
                    } else {
                        vec![
                            meta_json("d0", "nature", 64, 48, 100),
                            meta_json("d1", "nature", 64, 48, 100),
                        ]
                    };
                    Ok(HttpResponse::json(
                        200,
                        &format!(
                            r#"{{"items":[{}],"fallbackUsed":false,"nextCursor":"1"}}"#,
                            items.join(",")
                        ),
                    ))
                } else {
                    Ok(HttpResponse {
                        status: 200,
                        body: img2.clone(),
                        retry_after: None,
                    })
                }
            });
            let out = refill_queue_with_deck(
                &transport,
                &SlidingRateLimiter::new(),
                &db,
                &dir.0,
                &f,
                1 << 30,
                &[],
                usize::MAX,
                false,
            )
            .await;
            assert!(out.is_err(), "repeated cursor aborts the refill");
            let conn = db.lock();
            assert_eq!(
                photo_deck_count(&conn, &key).unwrap(),
                4,
                "pages before the repeated cursor are partial-synced, tail kept"
            );
            assert_eq!(
                photo_deck_refreshed_at(&conn, &key).unwrap(),
                Some(100),
                "repeated-cursor partial sync must not stamp the deck fresh"
            );
        }

        // Early NoPhotos: page 2 answers with an empty pool.
        {
            let dir = TempDir::new();
            let db = new_db();
            let f = filter(&["nature"]);
            let key = f.deck_key();
            seed_tail(&db, &key);
            let img2 = img.clone();
            let transport = FnTransport(move |url: &str, q: &[(&str, &str)]| {
                if url == crate::API_PHOTOS_URL {
                    if q.iter().any(|(k, _)| *k == "cursor") {
                        // 404 without the route-not-found marker maps to
                        // `NoPhotos` at the client boundary.
                        Ok(HttpResponse {
                            status: 404,
                            body: b"{}".to_vec(),
                            retry_after: None,
                        })
                    } else {
                        let items = vec![
                            meta_json("d0", "nature", 64, 48, 100),
                            meta_json("d1", "nature", 64, 48, 100),
                        ];
                        Ok(HttpResponse::json(
                            200,
                            &format!(
                                r#"{{"items":[{}],"fallbackUsed":false,"nextCursor":"1"}}"#,
                                items.join(",")
                            ),
                        ))
                    }
                } else {
                    Ok(HttpResponse {
                        status: 200,
                        body: img2.clone(),
                        retry_after: None,
                    })
                }
            });
            let out = refill_queue_with_deck(
                &transport,
                &SlidingRateLimiter::new(),
                &db,
                &dir.0,
                &f,
                1 << 30,
                &[],
                usize::MAX,
                false,
            )
            .await;
            assert!(out.is_err(), "early NoPhotos aborts the refill");
            let conn = db.lock();
            assert_eq!(
                photo_deck_count(&conn, &key).unwrap(),
                3,
                "pages before the early end are partial-synced, tail kept"
            );
            assert_eq!(
                photo_deck_refreshed_at(&conn, &key).unwrap(),
                Some(100),
                "early-end partial sync must not stamp the deck fresh"
            );
        }

        // Generic fetch failure: page 2 answers HTTP 418 (an
        // UnexpectedStatus, not a throttle/network status). The pages
        // fetched before it partial-sync exactly like the arms above,
        // and the ORIGINAL error propagates unchanged.
        {
            let dir = TempDir::new();
            let db = new_db();
            let f = filter(&["nature"]);
            let key = f.deck_key();
            seed_tail(&db, &key);
            let img2 = img.clone();
            let transport = FnTransport(move |url: &str, q: &[(&str, &str)]| {
                if url == crate::API_PHOTOS_URL {
                    if q.iter().any(|(k, _)| *k == "cursor") {
                        Ok(HttpResponse {
                            status: 418,
                            body: b"{}".to_vec(),
                            retry_after: None,
                        })
                    } else {
                        let items = vec![
                            meta_json("d0", "nature", 64, 48, 100),
                            meta_json("d1", "nature", 64, 48, 100),
                        ];
                        Ok(HttpResponse::json(
                            200,
                            &format!(
                                r#"{{"items":[{}],"fallbackUsed":false,"nextCursor":"1"}}"#,
                                items.join(",")
                            ),
                        ))
                    }
                } else {
                    Ok(HttpResponse {
                        status: 200,
                        body: img2.clone(),
                        retry_after: None,
                    })
                }
            });
            let out = refill_queue_with_deck(
                &transport,
                &SlidingRateLimiter::new(),
                &db,
                &dir.0,
                &f,
                1 << 30,
                &[],
                usize::MAX,
                false,
            )
            .await;
            assert!(
                matches!(out.unwrap_err(), PhotoApiError::UnexpectedStatus(418)),
                "the original generic error propagates unchanged"
            );
            let conn = db.lock();
            assert_eq!(
                photo_deck_count(&conn, &key).unwrap(),
                3,
                "pages before the generic failure are partial-synced, tail kept"
            );
            assert_eq!(
                photo_deck_refreshed_at(&conn, &key).unwrap(),
                Some(100),
                "generic-failure partial sync must not stamp the deck fresh"
            );
        }
    }

    #[tokio::test]
    async fn random_path_403_invalidates_deck_on_first_rejection() {
        let dir = TempDir::new();
        let db = new_db();
        let f = filter(&[]);
        let key = f.deck_key();
        {
            let mut conn = db.lock();
            sync_photo_deck(
                &mut conn,
                &key,
                &[DeckPhotoEntry {
                    id: "seed".into(),
                    album_slug: "a".into(),
                    album_url: "https://iantruongphotography.com/album/a".into(),
                    image_url: "https://photos-api.iantruongphotography.com/v1/images/seed".into(),
                    width: Some(64),
                    height: Some(48),
                    bytes: 100,
                    featured: false,
                    fallback_used: false,
                }],
                100,
            )
            .unwrap();
        }
        let n = Arc::new(AtomicUsize::new(0));
        let n_ref = n.clone();
        let transport = FnTransport(move |url: &str, _: &[(&str, &str)]| {
            Ok(if url == API_RANDOM_URL {
                let i = n_ref.fetch_add(1, Ordering::SeqCst);
                HttpResponse::json(200, &meta_json(&format!("p{i}"), "a", 64, 48, 10))
            } else {
                HttpResponse::json(403, "")
            })
        });
        let out = refill_queue(
            &transport,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &f,
            1 << 30,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::RetryCapReached { unused_count: 0 });
        let conn = db.lock();
        assert_eq!(
            photo_deck_refreshed_at(&conn, &key).unwrap(),
            None,
            "first 403 on the random path invalidates the deck like the deck arm"
        );
        assert_eq!(
            photo_deck_count(&conn, &key).unwrap(),
            1,
            "deck entries remain; only the freshness meta is invalidated"
        );
    }

    #[tokio::test]
    async fn deck_candidate_with_unsafe_id_is_skipped_before_path_build() {
        let dir = TempDir::new();
        let db = new_db();
        let f = filter(&[]);
        let key = f.deck_key();
        let entry = |id: &str| DeckPhotoEntry {
            id: id.into(),
            album_slug: "a".into(),
            album_url: "https://iantruongphotography.com/album/a".into(),
            image_url: format!("https://photos-api.iantruongphotography.com/v1/images/{id}"),
            width: Some(64),
            height: Some(48),
            bytes: 100,
            featured: false,
            fallback_used: false,
        };
        {
            let mut conn = db.lock();
            sync_photo_deck(
                &mut conn,
                &key,
                &[entry("../../evil"), entry("good")],
                now_ms(),
            )
            .unwrap();
        }
        let img = make_jpeg(64, 48);
        let list_calls = Arc::new(AtomicUsize::new(0));
        let lc = list_calls.clone();
        let transport = FnTransport(move |url: &str, _: &[(&str, &str)]| {
            if url == crate::API_PHOTOS_URL {
                lc.fetch_add(1, Ordering::SeqCst);
            }
            Ok(HttpResponse {
                status: 200,
                body: img.clone(),
                retry_after: None,
            })
        });
        let out = refill_queue_with_deck(
            &transport,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &f,
            1 << 30,
            &[],
            usize::MAX,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            list_calls.load(Ordering::SeqCst),
            0,
            "fresh deck: no list fetch"
        );
        assert!(
            dir.0.join("wallpapers/photos/good.jpg").exists(),
            "the valid candidate after the unsafe one is downloaded: {out:?}"
        );
        assert!(
            !dir.0.join("evil.jpg").exists() && !dir.0.join("wallpapers/evil.jpg").exists(),
            "unsafe id must never build a file path outside photos/"
        );
        assert_eq!(unused_count(&db, &f).unwrap(), 1);
    }

    #[tokio::test]
    async fn part_write_io_error_is_per_candidate_local_failure() {
        let dir = TempDir::new();
        let db = new_db();
        let img = make_jpeg(64, 48);
        let randoms = Arc::new(AtomicUsize::new(0));
        let images = Arc::new(AtomicUsize::new(0));
        let (r2, i2) = (randoms.clone(), images.clone());
        let transport = FnTransport(move |url: &str, _: &[(&str, &str)]| {
            if url == API_RANDOM_URL {
                let n = r2.fetch_add(1, Ordering::SeqCst);
                Ok(HttpResponse::json(
                    200,
                    &meta_json(&format!("p{n}"), "a", 64, 48, 100),
                ))
            } else if i2.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(PhotoApiError::Io(std::io::Error::other("disk full")))
            } else {
                Ok(HttpResponse {
                    status: 200,
                    body: img.clone(),
                    retry_after: None,
                })
            }
        });
        let out = refill_queue(
            &transport,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&[]),
            1 << 30,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            RefillOutcome::TargetReached { unused_count: 5 },
            "one I/O failure skips only its candidate; later candidates fill the queue"
        );
    }

    #[tokio::test]
    async fn deck_fetch_dedupes_canonical_album_slugs() {
        let dir = TempDir::new();
        let db = new_db();
        let img = make_jpeg(64, 48);
        let albums_seen = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let seen = albums_seen.clone();
        let transport = FnTransport(move |url: &str, q: &[(&str, &str)]| {
            if url == crate::API_PHOTOS_URL {
                if let Some((_, album)) = q.iter().find(|(k, _)| *k == "album") {
                    seen.lock().push((*album).to_string());
                }
                let page = format!(
                    r#"{{"items":[{}],"fallbackUsed":false,"nextCursor":null}}"#,
                    meta_json("d0", "nature", 64, 48, 100)
                );
                Ok(HttpResponse::json(200, &page))
            } else {
                Ok(HttpResponse {
                    status: 200,
                    body: img.clone(),
                    retry_after: None,
                })
            }
        });
        // Three spellings of one album + one other album: the deck fetch
        // must query each canonical slug once, first-seen order.
        let f = filter(&[
            "Nature",
            "https://iantruongphotography.com/album/nature/",
            "NATURE",
            "other",
        ]);
        let _ = refill_queue_with_deck(
            &transport,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &f,
            1 << 30,
            &[],
            usize::MAX,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            *albums_seen.lock(),
            vec!["nature".to_string(), "other".to_string()]
        );
    }

    #[tokio::test]
    async fn empty_deck_with_reset_requeueing_nothing_is_small_pool_not_reset() {
        // eligible == 0, unused == 0, auto-reset on: the reset requeues
        // nothing, so the outcome is the exhausted small pool (quiet
        // period), not FilterExhaustedAndReset { 0 } (which re-sweeps and
        // re-resets on every rotation forever).
        let dir = TempDir::new();
        let db = new_db();
        let transport = FnTransport(|url: &str, _q: &[(&str, &str)]| {
            if url == crate::API_PHOTOS_URL {
                Ok(HttpResponse::json(
                    200,
                    r#"{"items":[],"fallbackUsed":false,"nextCursor":null}"#,
                ))
            } else {
                Ok(HttpResponse {
                    status: 200,
                    body: make_jpeg(8, 8),
                    retry_after: None,
                })
            }
        });
        let out = refill_queue_with_deck(
            &transport,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&[]),
            1 << 30,
            &[],
            usize::MAX,
            false,
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::SmallPoolFullyQueued { unused_count: 0 });
    }

    #[tokio::test]
    async fn reset_requeueing_nothing_with_assignment_only_eligible_is_small_pool_not_reset() {
        // Eligible > 0 (the deck photo counts as eligible: the caller's
        // displayed snapshot is empty), but the history reset requeues
        // nothing because `monitor_assignments` preserves the assigned
        // photo's history inside the reset. That zero-requeue reset is
        // the exhausted small pool (quiet period), not
        // FilterExhaustedAndReset { 0 } (which would re-sweep/re-reset
        // every rotation) — exactly like the eligible == 0 guard.
        let dir = TempDir::new();
        let db = new_db();
        let (t, _) = deck_api(|_| 1);
        let f = filter(&[]);
        let _ = deck_refill(&t, &db, &dir.0, &f, &[]).await;
        mark_photo_shown(&mut db.lock(), "d0").unwrap();
        db.lock()
            .execute(
                "INSERT INTO monitor_assignments (monitor_id, source_json, current_photo_id, updated_at) \
                 VALUES (?1, ?2, ?3, 0)",
                rusqlite::params!["m1", "{}", "d0"],
            )
            .unwrap();
        let out = deck_refill(&t, &db, &dir.0, &f, &[]).await;
        assert_eq!(out, RefillOutcome::SmallPoolFullyQueued { unused_count: 0 });
    }

    #[tokio::test]
    async fn random_refill_zero_requeue_reset_retries_fetching_api_photos() {
        // History holds only an EVICTED photo (cache row gone): every
        // random fetch classifies AlreadyInHistory until attempts run
        // out, the reset clears that history but requeues zero ON-DISK
        // photos. That zero-requeue reset must not be conflated with an
        // exhausted pool: the same photo is now newly eligible from the
        // API and the retry fetches/downloads it.
        let dir = TempDir::new();
        let db = new_db();
        seed_shown(&db, &dir.0, &["old1"], "a", 100);
        {
            let conn = db.lock();
            conn.execute("DELETE FROM photos_cache WHERE id = 'old1'", [])
                .unwrap();
        }
        let _ = std::fs::remove_file(dir.0.join("wallpapers/photos/old1.jpg"));
        let img = make_jpeg(64, 48);
        let (t, _counters) = fake(
            |_| HttpResponse::json(200, &meta_json("old1", "a", 64, 48, 100)),
            img,
        );
        let out = refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&[]),
            1 << 30,
            &[],
        )
        .await
        .unwrap();
        // The retry downloaded old1 (now the single unused photo; every
        // further fetch is a queue dup of it) instead of reporting the
        // exhausted small pool at zero.
        assert_eq!(out, RefillOutcome::SmallPoolFullyQueued { unused_count: 1 });
        assert_eq!(unused_count(&db, &filter(&[])).unwrap(), 1);
    }

    #[tokio::test]
    async fn random_refill_zero_requeue_retry_resets_api_rejection_count() {
        // The first pass exhausts its attempts with history dups, and
        // its final MAX_API_REJECTIONS fetches are API rejections: at
        // the attempts-cap loop top the rejection count already sits
        // at the cap. The zero-requeue reset retry must reset that
        // count too (like the attempt budget), or its very first loop
        // top trips MAX_API_REJECTIONS and returns RetryCapReached
        // instead of fetching the newly eligible photo.
        let dir = TempDir::new();
        let db = new_db();
        seed_shown(&db, &dir.0, &["old1"], "a", 100);
        {
            let conn = db.lock();
            conn.execute("DELETE FROM photos_cache WHERE id = 'old1'", [])
                .unwrap();
        }
        let _ = std::fs::remove_file(dir.0.join("wallpapers/photos/old1.jpg"));
        let img = make_jpeg(64, 48);
        let (t, _counters) = fake(
            |n| {
                if n >= MAX_REFILL_ATTEMPTS - MAX_API_REJECTIONS && n < MAX_REFILL_ATTEMPTS {
                    HttpResponse::json(404, r#"{"error":"no_photos"}"#)
                } else {
                    HttpResponse::json(200, &meta_json("old1", "a", 64, 48, 100))
                }
            },
            img,
        );
        let out = refill_queue(
            &t,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&[]),
            1 << 30,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::SmallPoolFullyQueued { unused_count: 1 });
        assert_eq!(unused_count(&db, &filter(&[])).unwrap(), 1);
    }

    #[tokio::test]
    async fn sweep_kept_files_uses_fresh_row_classification_not_stale() {
        // The sweep must judge a kept file by the row's CURRENT
        // album/featured/favorite classification: a row refreshed to
        // the active filter (or favorited) after an earlier verdict
        // protects the kept copy instead of deleting it on the stale
        // classification.
        let dir = TempDir::new();
        let db = new_db();
        let photos_dir = dir.0.join("wallpapers/photos");
        std::fs::create_dir_all(&photos_dir).unwrap();
        {
            let conn = db.lock();
            upsert_cached_photo(
                &conn,
                &NewCachedPhoto {
                    id: "p1".into(),
                    rel_path: "wallpapers/photos/p1.jpg".into(),
                    album_slug: "nature".into(),
                    album_url: "https://iantruongphotography.com/album/nature".into(),
                    featured: false,
                    fallback_used: false,
                    width: 100,
                    height: 50,
                    bytes: 100,
                    downloaded_at: 1,
                },
            )
            .unwrap();
        }
        let kept = photos_dir.join("p1.jpg.kept");
        let city = filter(&["city"]);
        // Stale-era row (album nature) under a city filter: swept.
        std::fs::write(&kept, vec![0u8; 100]).unwrap();
        sweep_kept_files(&photos_dir, &db, &city, &[]).await;
        assert!(!kept.exists(), "filtered-out kept copy must be swept");
        // Row refreshed to the active album: the same kept copy is now
        // classification-current and must survive the next sweep.
        {
            let conn = db.lock();
            refresh_cached_photo_metadata(
                &conn,
                "p1",
                "city",
                "https://iantruongphotography.com/album/city",
                false,
            )
            .unwrap();
        }
        std::fs::write(&kept, vec![0u8; 100]).unwrap();
        sweep_kept_files(&photos_dir, &db, &city, &[]).await;
        assert!(
            kept.exists(),
            "refreshed-to-matching kept copy must survive"
        );
        // Favorited rows are protected even when filtered out again.
        {
            let conn = db.lock();
            refresh_cached_photo_metadata(
                &conn,
                "p1",
                "nature",
                "https://iantruongphotography.com/album/nature",
                false,
            )
            .unwrap();
            conn.execute(
                "UPDATE photos_cache SET is_favorite = 1 WHERE id = 'p1'",
                [],
            )
            .unwrap();
        }
        sweep_kept_files(&photos_dir, &db, &city, &[]).await;
        assert!(kept.exists(), "favorite kept copy must survive");
    }

    #[tokio::test]
    async fn sweep_kept_files_orientation_mismatch_keeps_young_sole_copy() {
        // An orientation mismatch (proven by dims, or unreadable from
        // the stored orientation string) must not delete the sole
        // secured kept copy: only album/featured membership (and the
        // aged-out per-file rule) reconcile kept copies here.
        let dir = TempDir::new();
        let db = new_db();
        let photos_dir = dir.0.join("wallpapers/photos");
        std::fs::create_dir_all(&photos_dir).unwrap();
        {
            let conn = db.lock();
            upsert_cached_photo(
                &conn,
                &NewCachedPhoto {
                    id: "p1".into(),
                    rel_path: "wallpapers/photos/p1.jpg".into(),
                    album_slug: "nature".into(),
                    album_url: "https://iantruongphotography.com/album/nature".into(),
                    featured: false,
                    fallback_used: false,
                    width: 100,
                    height: 50,
                    bytes: 100,
                    downloaded_at: 1,
                },
            )
            .unwrap();
        }
        let kept = photos_dir.join("p1.jpg.kept");
        std::fs::write(&kept, vec![0u8; 100]).unwrap();
        let mut portrait = filter(&[]);
        portrait.required_orientation = Some("portrait".to_string());
        sweep_kept_files(&photos_dir, &db, &portrait, &[]).await;
        assert!(
            kept.exists(),
            "landscape row under a portrait filter must keep its young sole kept copy"
        );
        // Unparseable stored orientation under a landscape filter: the
        // parse failing is unknown, not a mismatch.
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE photos_cache SET orientation = 'bogus' WHERE id = 'p1'",
                [],
            )
            .unwrap();
        }
        let mut landscape = filter(&[]);
        landscape.required_orientation = Some("landscape".to_string());
        sweep_kept_files(&photos_dir, &db, &landscape, &[]).await;
        assert!(
            kept.exists(),
            "unparseable stored orientation must not delete the sole kept copy"
        );
    }

    #[tokio::test]
    async fn deck_refill_falls_back_to_random_endpoint_when_list_route_missing() {
        let dir = TempDir::new();
        let db = new_db();
        let img = make_jpeg(64, 48);
        let n = Arc::new(AtomicUsize::new(0));
        let n_ref = n.clone();
        let transport = FnTransport(move |url: &str, _: &[(&str, &str)]| {
            if url == crate::API_PHOTOS_URL {
                Ok(HttpResponse::json(404, r#"{"error":"not_found"}"#))
            } else if url == API_RANDOM_URL {
                let i = n_ref.fetch_add(1, Ordering::SeqCst);
                Ok(HttpResponse::json(
                    200,
                    &meta_json(&format!("r{i}"), "a", 64, 48, 100),
                ))
            } else {
                Ok(HttpResponse {
                    status: 200,
                    body: img.clone(),
                    retry_after: None,
                })
            }
        });
        let out = refill_queue_with_deck(
            &transport,
            &SlidingRateLimiter::new(),
            &db,
            &dir.0,
            &filter(&[]),
            1 << 30,
            &[],
            usize::MAX,
            false,
        )
        .await
        .unwrap();
        assert_eq!(out, RefillOutcome::TargetReached { unused_count: 5 });
    }
    /// Fake `/v1/photos` listing `count(width)` landscape photos `d0..` on one page, counting
    /// list requests (with their query) and image downloads.
    fn deck_api<F>(count: F) -> (impl PhotoTransport, Arc<Counters>)
    where
        F: Fn(Option<&str>) -> usize + Send + Sync + 'static,
    {
        let counters = Arc::new(Counters::default());
        let c = counters.clone();
        let img = make_jpeg(64, 48);
        let t = FnTransport(move |url: &str, q: &[(&str, &str)]| {
            if url == crate::API_PHOTOS_URL {
                c.json.fetch_add(1, Ordering::SeqCst);
                c.queries.lock().push(
                    q.iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                );
                let width = q.iter().find(|(k, _)| *k == "width").map(|(_, v)| *v);
                let items: Vec<String> = (0..count(width))
                    .map(|i| meta_json(&format!("d{i}"), "a", 64, 48, 100))
                    .collect();
                let page = format!(
                    r#"{{"items":[{}],"fallbackUsed":false,"nextCursor":null}}"#,
                    items.join(",")
                );
                Ok(HttpResponse::json(200, &page))
            } else {
                c.images.fetch_add(1, Ordering::SeqCst);
                Ok(HttpResponse {
                    status: 200,
                    body: img.clone(),
                    retry_after: None,
                })
            }
        });
        (t, counters)
    }

    async fn deck_refill<T: PhotoTransport>(
        t: &T,
        db: &Arc<Mutex<Connection>>,
        dir: &Path,
        f: &PhotoFilter,
        displayed: &[String],
    ) -> RefillOutcome {
        refill_queue_with_deck(
            t,
            &SlidingRateLimiter::new(),
            db,
            dir,
            f,
            1 << 30,
            displayed,
            usize::MAX,
            false,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn deck_is_fetched_per_width_tier_without_redownloading_cached_photos() {
        let dir = TempDir::new();
        let db = new_db();
        // The 3840 list has one photo more than the 2560 one (a stand-in for any difference
        // between the tiers' lists).
        let (t, counters) = deck_api(|w| if w == Some("2560") { 4 } else { 5 });
        let mut f = filter(&[]);
        f.image_width = Some(2560);
        let out = deck_refill(&t, &db, &dir.0, &f, &[]).await;
        assert_eq!(out, RefillOutcome::SmallPoolFullyQueued { unused_count: 4 });
        assert_eq!(counters.json.load(Ordering::SeqCst), 1);
        assert_eq!(counters.images.load(Ordering::SeqCst), 4);
        assert_eq!(
            counters.queries.lock()[0],
            vec![("width".to_string(), "2560".to_string())]
        );
        assert_eq!(photo_deck_count(&db.lock(), "f=0;a=;w=2560").unwrap(), 4);

        // A bigger display: the list is fetched again at the new tier; the four photos already
        // on disk are not downloaded again (ids are the same in every tier), only the fifth.
        f.image_width = Some(3840);
        let out = deck_refill(&t, &db, &dir.0, &f, &[]).await;
        assert_eq!(out, RefillOutcome::TargetReached { unused_count: 5 });
        assert_eq!(counters.json.load(Ordering::SeqCst), 2);
        assert_eq!(
            counters.queries.lock()[1],
            vec![("width".to_string(), "3840".to_string())]
        );
        assert_eq!(counters.images.load(Ordering::SeqCst), 5);
        let conn = db.lock();
        assert_eq!(photo_deck_count(&conn, "f=0;a=;w=3840").unwrap(), 5);
        assert_eq!(
            photo_deck_count(&conn, "f=0;a=;w=2560").unwrap(),
            0,
            "the old tier's list is dropped"
        );
    }

    #[tokio::test]
    async fn a_new_cycle_shows_cached_photos_before_downloading_evicted_ones() {
        let dir = TempDir::new();
        let db = new_db();
        let (t, counters) = deck_api(|_| 10);
        let mut f = filter(&[]);
        f.image_width = Some(3840);

        // Pass 1: every photo downloaded once and shown.
        let mut displayed: Vec<String> = Vec::new();
        for _ in 0..10 {
            let next = truongpaper_core::pop_next_queued_photo(&db.lock(), &dir.0, &f).unwrap();
            let id = match next {
                Some((id, _)) => id,
                None => {
                    deck_refill(&t, &db, &dir.0, &f, &displayed).await;
                    truongpaper_core::pop_next_queued_photo(&db.lock(), &dir.0, &f)
                        .unwrap()
                        .expect("queued from the deck")
                        .0
                }
            };
            mark_photo_shown(&mut db.lock(), &id).unwrap();
            std::thread::sleep(Duration::from_millis(2));
            displayed = vec![id];
        }
        assert_eq!(counters.images.load(Ordering::SeqCst), 10);

        // The cache evicted three shown photos (not the one on screen).
        let evicted: Vec<String> = (0..10)
            .map(|i| format!("d{i}"))
            .filter(|id| id != &displayed[0])
            .take(3)
            .collect();
        for id in &evicted {
            std::fs::remove_file(dir.0.join(format!("wallpapers/photos/{id}.jpg"))).unwrap();
            mark_file_evicted(&db.lock(), id).unwrap();
        }

        // Auto-reset: the six photos still on disk come first, so nothing is downloaded now.
        let out = deck_refill(&t, &db, &dir.0, &f, &displayed).await;
        assert_eq!(
            out,
            RefillOutcome::FilterExhaustedAndReset { unused_count: 6 }
        );
        assert_eq!(counters.images.load(Ordering::SeqCst), 10, "no re-download");
        let order = next_deck_candidates(&db.lock(), &dir.0, &f, &displayed, 10).unwrap();
        assert_eq!(order.len(), 9);
        assert!(order[..6].iter().all(|c| c.already_on_disk));
        assert!(order[6..]
            .iter()
            .all(|c| !c.already_on_disk && evicted.contains(&c.entry.id)));

        // Showing the cached ones; the evicted photos are downloaded again only after them.
        let mut cached_pass = Vec::new();
        loop {
            let next = truongpaper_core::pop_next_queued_photo(&db.lock(), &dir.0, &f).unwrap();
            let Some((id, _)) = next else {
                break;
            };
            mark_photo_shown(&mut db.lock(), &id).unwrap();
            cached_pass.push(id);
        }
        assert_eq!(cached_pass.len(), 6);
        assert!(cached_pass.iter().all(|id| !evicted.contains(id)));
        deck_refill(&t, &db, &dir.0, &f, &[cached_pass[5].clone()]).await;
        assert_eq!(counters.images.load(Ordering::SeqCst), 13);
    }

    #[tokio::test]
    async fn deck_refill_adopts_on_disk_finals_without_cache_rows() {
        // Slice-97 needs_adopt leg: usable finals whose cache row is
        // missing (`file_present = 0` after eviction, or no row at
        // all) are adopted through the insert path — no re-download,
        // shuffle order + deck dims applied, queue refilled.
        let dir = TempDir::new();
        let db = new_db();
        let (t, counters) = deck_api(|_| 5);
        let f = filter(&[]);
        let out = deck_refill(&t, &db, &dir.0, &f, &[]).await;
        assert_eq!(out, RefillOutcome::TargetReached { unused_count: 5 });
        assert_eq!(counters.images.load(Ordering::SeqCst), 5);

        // Strand three finals: two evicted rows (files kept on disk),
        // one row deleted outright. The deck must re-adopt all three
        // from disk without any image download.
        for id in ["d0", "d1"] {
            mark_file_evicted(&db.lock(), id).unwrap();
        }
        db.lock()
            .execute("DELETE FROM photos_cache WHERE id = 'd2'", [])
            .unwrap();
        let out = deck_refill(&t, &db, &dir.0, &f, &[]).await;
        assert_eq!(out, RefillOutcome::TargetReached { unused_count: 5 });
        assert_eq!(
            counters.images.load(Ordering::SeqCst),
            5,
            "adoption spends no downloads"
        );
        let conn = db.lock();
        for id in ["d0", "d1", "d2"] {
            let row = get_cached_photo(&conn, id)
                .unwrap()
                .unwrap_or_else(|| panic!("{id} adopted with a cache row"));
            assert!(row.file_present, "{id} adopted as present");
            let shuffle: Option<i64> = conn
                .query_row(
                    "SELECT shuffle_order FROM photos_cache WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            let deck_order: i64 = conn
                .query_row(
                    "SELECT sort_order FROM photo_deck WHERE photo_id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                shuffle,
                Some(deck_order),
                "{id} carries the deck shuffle order after adoption"
            );
        }
    }

    #[tokio::test]
    async fn deck_refill_refresh_writes_inspected_dims_to_cache_row() {
        // Slice-97 adoption-parity, refresh leg: an already-usable
        // final whose cache row EXISTS takes the refresh shortcut —
        // the inspected dims must land on photos_cache as well as
        // photo_deck (inspect-first over the stale deck dims seeded
        // below), or queue consumers keep reading the stale axes; the
        // stored orientation column must follow those same dims.
        let dir = TempDir::new();
        let db = new_db();
        let (t, counters) = deck_api(|_| 5);
        let f = filter(&[]);
        let out = deck_refill(&t, &db, &dir.0, &f, &[]).await;
        assert_eq!(out, RefillOutcome::TargetReached { unused_count: 5 });
        assert_eq!(counters.images.load(Ordering::SeqCst), 5);

        // Corrupt both dimension stores AND the stored orientation, and
        // mark everything shown so the next refill must rescan the deck
        // through the already-usable refresh path (no downloads).
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE photos_cache SET width = 999, height = 888, orientation = 'portrait'",
                [],
            )
            .unwrap();
            conn.execute("UPDATE photo_deck SET width = 999, height = 888", [])
                .unwrap();
            conn.execute("UPDATE photos_cache SET last_shown_at = 1", [])
                .unwrap();
        }
        let out = deck_refill(&t, &db, &dir.0, &f, &[]).await;
        assert_eq!(out, RefillOutcome::TargetReached { unused_count: 5 });
        assert_eq!(
            counters.images.load(Ordering::SeqCst),
            5,
            "refresh spends no downloads"
        );
        let conn = db.lock();
        for id in ["d0", "d1", "d2", "d3", "d4"] {
            let row = get_cached_photo(&conn, id).unwrap().unwrap();
            assert_eq!(
                (row.width, row.height),
                (64, 48),
                "{id} cache row rewritten with inspected dims"
            );
            assert_eq!(
                row.orientation, "landscape",
                "{id} orientation column rewritten from the inspected dims"
            );
        }
    }
}
