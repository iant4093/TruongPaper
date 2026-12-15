//! Photo API and local photo cache IPC commands.
//!
//! The doc's inline types (`FilterMode`, `PhotoItem`, `SavedAlbum`, `PublicCatalogAlbum`,
//! `PhotoStatus`) and SQL helpers (`query_photo_item_by_id`,
//! `pick_cached_rotation_photo`, `evict_old_cached_files_preserving_history_unlocked`)
//! are provided by `truongpaper-photo-api` / `truongpaper-core` and reused here. Those helpers
//! bind every value as a SQL parameter instead of interpolating strings.

use crate::commands::monitor::{
    live_monitor_orientations, lock_monitor_applies, set_photo_host_source, validate_monitor_id,
    LiveMonitor,
};
use crate::host::WallpaperHost;
use crate::models::{
    IpcTransitionType, Playlist, PlaylistItem, WallpaperChangedPayload, WallpaperSource,
    EVENT_PHOTO_QUEUE_UPDATED, EVENT_WALLPAPER_CHANGED,
};
use crate::state::{AppState, SETTING_SKIP_MISMATCHED_ORIENTATION};
use parking_lot::Mutex;
use reqwest::Client;
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use truongpaper_core::AppSettings;
use truongpaper_photo_api::*;
use truongpaper_renderer::{RgbaImageData, MAX_PHOTO_TEXTURE_DIMENSION};

/// How many queued photos `photo_rotate_next` tries per monitor when decoding fails.
const MAX_DECODE_ATTEMPTS: usize = 3;

/// Photo applies currently in flight (refill/decode/show), process-wide. The host
/// exposes no in-flight apply count and photo applies bump no epoch while awaiting a
/// decode, so the updater drain (`wait_for_host_quiesce`) consults this counter
/// alongside the host epoch: a quiet epoch with photo applies still in flight is not
/// quiescence. Held via [`PhotoApplyGuard`] for the whole apply span.
static PHOTO_APPLIES_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Number of photo applies in flight right now (see [`PHOTO_APPLIES_IN_FLIGHT`]).
pub(crate) fn photo_applies_in_flight() -> usize {
    PHOTO_APPLIES_IN_FLIGHT.load(Ordering::SeqCst)
}

/// RAII registration of one in-flight photo apply; drops decrement the counter.
pub(crate) struct PhotoApplyGuard;

impl PhotoApplyGuard {
    pub(crate) fn new() -> Self {
        PHOTO_APPLIES_IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for PhotoApplyGuard {
    fn drop(&mut self) {
        PHOTO_APPLIES_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Generation of photo-command quiet-filter clears (manual refill /
/// retry / cache clear / blacklist-skip below), bumped by
/// [`clear_quiet_filters`]. A refill captures this at its start
/// alongside the settings budget generation
/// (`crate::commands::settings::quiet_filter_clear_generation`, whose
/// bump is settings-private): if a photo-command clear landed while
/// the refill was in flight, the refill's completion must not
/// re-insert the entry the clear just removed — the resurrected entry
/// would quiet-suppress refills for the whole (≤6 h) quiet period,
/// and on a manual refill only the first orientation pass is forced,
/// so the second pass would download nothing. Discarding the insert
/// when the generation advanced since the refill started is the
/// in-refill half of the settings path's generation-tagged deferred
/// clear, applied at the insert instead of behind the refill mutex.
static QUIET_FILTER_CLEAR_GENERATION: AtomicU64 = AtomicU64::new(0);

fn quiet_filter_clear_generation() -> u64 {
    QUIET_FILTER_CLEAR_GENERATION.load(Ordering::SeqCst)
}

/// Clears every quiet-filter entry and advances the clear generation
/// first, so an in-flight refill finishing afterwards discards its
/// quiet insert (see [`QUIET_FILTER_CLEAR_GENERATION`]) instead of
/// resurrecting a cleared entry.
fn clear_quiet_filters(state: &PhotoServiceState) {
    QUIET_FILTER_CLEAR_GENERATION.fetch_add(1, Ordering::SeqCst);
    state.quiet_filters.lock().clear();
}

/// The quiet-filter insert at a refill's completion (see the
/// generation docs on [`QUIET_FILTER_CLEAR_GENERATION`]): if a
/// photo-command clear landed while the refill was downloading
/// (`local_clear_generation` no longer current), the verdict is
/// stale — discard the insert (and skip the remove, which could
/// otherwise drop an entry a post-clear refill just inserted) so
/// the cleared filter is not resurrected for the quiet period. The
/// generation is re-checked UNDER the lock: the outer check and
/// the insert are not atomic, and holding the lock across the
/// re-check serializes against the clear's lock acquisition (its
/// generation bump precedes its lock attempt in
/// [`clear_quiet_filters`]), so either the re-check sees the bump
/// and skips, or the insert lands first and the clear then removes
/// it.
fn insert_quiet_filter_verdict(
    state: &PhotoServiceState,
    key: String,
    outcome: &PhotoApiResult<RefillOutcome>,
    refill_generation: u64,
    local_clear_generation: u64,
) {
    if quiet_filter_clear_generation() == local_clear_generation {
        let mut filters = state.quiet_filters.lock();
        if quiet_filter_clear_generation() == local_clear_generation {
            if let Some(quiet) = outcome.as_ref().ok().and_then(quiet_period) {
                filters.insert(key, (std::time::Instant::now() + quiet, refill_generation));
            } else if outcome.is_ok() {
                filters.remove(&key);
            }
        }
    }
}
/// Photos kept on disk per filter and display orientation before the daily download budget
/// applies (a new install or a new album is not stuck on one photo for a day).
const MIN_CACHED_PHOTOS: usize = 3;
/// How long automatic refills leave a filter alone after it had nothing new.
const QUIET_REFILL: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

/// After a refill whose downloads kept failing (stale image links, a server hiccup), wait this
/// long instead of [`QUIET_REFILL`]: there may well be new photos to get.
const QUIET_AFTER_FAILED_DOWNLOADS: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// How long automatic refills leave a filter alone after `outcome`; `None` to ask again.
fn quiet_period(outcome: &RefillOutcome) -> Option<std::time::Duration> {
    match outcome {
        RefillOutcome::FilterExhaustedHoldingLast | RefillOutcome::SmallPoolFullyQueued { .. } => {
            Some(QUIET_REFILL)
        }
        RefillOutcome::RetryCapReached { .. } => Some(QUIET_AFTER_FAILED_DOWNLOADS),
        _ => None,
    }
}

fn e(err: impl std::fmt::Display) -> String {
    err.to_string()
}

/// Removes a cached photo's final file and every sibling, retrying once
/// after a short settle. `true` only when the final *and* every sibling are
/// gone afterwards (see `truongpaper_core::remove_cached_photo_files`): a
/// `false` with the final gone means a preview/kept sibling survived (e.g.
/// briefly locked), and callers must not report success for it — they
/// restore the cache row so a later clear/eviction can retry the sibling
/// instead of orphaning it outside every budget forever.
fn remove_cached_photo_files_retry(path: &Path) -> bool {
    remove_cached_photo_files(path) || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        remove_cached_photo_files(path)
    }
}

/// Whether ANY of a cached photo's files (final, preview, preview
/// fingerprint, kept replacements) still occupies disk — the
/// side-effect-free counterpart of `remove_cached_photo_files`
/// returning `false`. Presence is `symlink_metadata`-based so a
/// dangling final/link still counts. Restore paths that re-mark
/// `file_present` after a failed eviction must consult this, not the
/// final's `exists()` alone: a surviving preview/kept sibling is
/// real bytes the restored row keeps accounted for.
fn cached_photo_any_file_present(path: &Path) -> bool {
    let present = |candidate: &Path| std::fs::symlink_metadata(candidate).is_ok();
    present(path)
        || present(&truongpaper_core::photo_preview_path(path))
        || present(&truongpaper_core::photo_preview_fingerprint_path(path))
        || truongpaper_core::photo_kept_sibling_paths(path)
            .iter()
            .any(|sibling| present(sibling))
}

/// Canonicalizes the longest existing ancestor of `path` and appends
/// the remaining tail with `.`/`..` resolved *physically* against that
/// canonical prefix (a `..` after a symlink component pops the link
/// target, not the lexical component). This is the confinement
/// resolution for a missing-root parent: a purely lexical collapse
/// (`<app>/wallpapers/link/../photos` == `<app>/wallpapers/photos`)
/// lets a `..` through a swapped-in junction pass the root equality
/// even though it physically resolves outside the cache root, and a
/// missing-final delete would then remove siblings outside the root.
/// With no existing ancestor at all the tail resolves lexically.
fn canonicalish_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut existing = path.to_path_buf();
    loop {
        if let Ok(canon) = existing.canonicalize() {
            let mut out = canon;
            if let Ok(rest) = path.strip_prefix(&existing) {
                for component in rest.components() {
                    match component {
                        Component::CurDir => {}
                        Component::ParentDir => {
                            out.pop();
                        }
                        other => out.push(other.as_os_str()),
                    }
                }
            }
            return out;
        }
        match existing.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => existing = parent.to_path_buf(),
            _ => break,
        }
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether `path` may be deleted as a cached photo: it must be a direct
/// child of the no-follow-walked cache root (the same confinement the
/// camera-settings sweep applies before its deletes). A stored path that
/// escapes the root (`../` rel paths, a swapped-in symlink) must never be
/// deleted on the strength of the DB row alone — callers treat `false`
/// exactly like a removal failure (row restored/kept, retried later).
///
/// A *missing* final file cannot pass the canonicalize-based check (there
/// is nothing to canonicalize), which used to loop forever: the row was
/// restored `file_present = 1` for a final that is already gone while its
/// preview/kept siblings stayed undeleted outside every budget. For a
/// missing final, mirror the core evictor's parent-canonical gate
/// (`is_confined_missing_cached_photo_path`): the canonical parent must
/// be exactly the canonical photos root and the path must carry a plain
/// filename, so the derived preview/`.fp`/`.kept` siblings (same parent,
/// names derived from that filename) are confined to the cache root even
/// though the final file itself is gone — deleting them then reports
/// success truthfully.
///
/// When the photos root itself is missing, the canonical root cannot be
/// built at all; a missing final whose parent is exactly the photos
/// root under canonical-ish resolution (existing prefix canonicalized,
/// `..` resolved physically — never a lexical collapse through a
/// junction) is then confined-empty (nothing exists to delete, so the
/// delete reports success instead of looping on a restore), while an
/// escaping parent is still refused.
fn confined_photo_delete(path: &Path, app_data_dir: &Path) -> bool {
    let root = crate::data_dir::photos_root(app_data_dir);
    if crate::photo_caption::is_confined_cache_path(path, &root) {
        return true;
    }
    // The final exists (even as a dangling symlink) but is unconfined:
    // never delete on the strength of the row alone.
    if std::fs::symlink_metadata(path).is_ok() {
        return false;
    }
    // Missing final: parent-canonical gate (mirrors the core evictor).
    let Some(parent) = path.parent() else {
        return false;
    };
    if path
        .file_name()
        .is_none_or(|n| n.is_empty() || n == ".." || n == ".")
    {
        return false;
    }
    // Canonical photos root without letting a swapped-in symlink
    // component below the app-data anchor redefine it (mirrors the core
    // evictor's `canonical_photos_root`): anchor canonicalized, then
    // each remaining component must be a real directory, not a link.
    let mut missing_root = false;
    let mut canonical_root: Option<PathBuf> = match std::fs::canonicalize(app_data_dir) {
        Ok(canon) => Some(canon),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            missing_root = true;
            None
        }
        Err(_) => return false,
    };
    if let Some(mut current) = canonical_root.clone() {
        for component in ["wallpapers", "photos"] {
            let next = current.join(component);
            match std::fs::symlink_metadata(&next) {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() || !metadata.is_dir() {
                        return false;
                    }
                    current = next;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    missing_root = true;
                    break;
                }
                Err(_) => return false,
            }
        }
        if !missing_root {
            canonical_root = Some(current);
        }
    }
    if missing_root {
        // The photos root itself is gone, so a confined final (and its
        // derived siblings) cannot exist either: deleting them is a
        // truthful no-op success instead of an endless restore loop.
        // Only a path whose parent *is* the photos root gets that
        // treatment — an escaping path is still refused, exactly as
        // when the root exists. The comparison is canonical-ish (the
        // longest existing prefix canonicalized, the tail's `..`
        // resolved physically against it), never purely lexical: a
        // lexical `link/../photos` collapse would pass for a parent
        // that physically resolves outside the root through a
        // junction, and the missing-final delete would remove
        // siblings outside the cache.
        return canonicalish_path(parent) == canonicalish_path(&root);
    }
    let Some(canonical_root) = canonical_root else {
        return false;
    };
    std::fs::canonicalize(parent).is_ok_and(|canon| canon == canonical_root)
}

/// Ids of eviction-candidate rows whose stored file path is NOT confined to
/// the photo cache (`confined_photo_delete` gate) while the file exists.
///
/// Command-side confinement for the delegated evictors: both
/// `photo_set_cache_limit` and the refill path hand eviction to the core
/// helper, whose plan selects rows from the DB alone. Passing these ids in
/// the evictor's never-evict (`currently_displayed`) set keeps unconfined
/// rows out of the evictable set before delegation, so their rows stay
/// `file_present = 1` (retryable later, and restored-by-construction) instead
/// of being claimed and deleted through a path outside the cache root.
/// Candidates mirror the evictor's own selection (present, non-favorite,
/// already shown, in history); a candidate whose file is simply gone is not
/// unconfined — deleting nothing and marking its row evicted is truthful, so
/// it is left evictable. The DB lock is held only for the row scan; the
/// per-file confinement checks (canonicalization) run after it is dropped.
/// A failed scan logs and yields no exclusions (the core evictor's own
/// confinement gate, and the post-eviction restore in
/// `photo_set_cache_limit`, remain as backstops) rather than failing the
/// caller's cache operation.
fn unconfined_evictable_photo_ids(db: &Arc<Mutex<Connection>>, app_data_dir: &Path) -> Vec<String> {
    let rows: Vec<(String, String)> = {
        let conn = db.lock();
        let mut stmt = match conn.prepare(
            "SELECT id, file_path FROM photos_cache
             WHERE file_present = 1 AND is_favorite = 0
               AND last_shown_at IS NOT NULL
               AND id IN (SELECT photo_id FROM photos_history)",
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                tracing::warn!("photo eviction confinement scan failed to prepare: {err}");
                return Vec::new();
            }
        };
        let collected =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
        match collected {
            Ok(rows) => match rows.collect::<Result<Vec<_>, _>>() {
                Ok(rows) => rows,
                Err(err) => {
                    tracing::warn!("photo eviction confinement scan failed: {err}");
                    return Vec::new();
                }
            },
            Err(err) => {
                tracing::warn!("photo eviction confinement scan failed: {err}");
                return Vec::new();
            }
        }
    };
    rows.into_iter()
        .filter(|(_, rel)| {
            let path = app_data_dir.join(rel);
            // Gone files need no confinement: eviction deletes nothing for
            // them. Anything present (incl. a symlink/dangling link, which
            // `symlink_metadata` still sees) must pass the gate.
            std::fs::symlink_metadata(&path).is_ok() && !confined_photo_delete(&path, app_data_dir)
        })
        .map(|(id, _)| id)
        .collect()
}

#[derive(Clone)]
pub struct PhotoServiceState {
    pub db: Arc<Mutex<Connection>>,
    pub app_data_dir: PathBuf,
    pub http: Client,
    pub limiter: Arc<SlidingRateLimiter>,
    pub is_refilling: Arc<AtomicBool>,
    pub refill_mutex: Arc<tokio::sync::Mutex<()>>,
    /// Held from picking a display's next photo until it is recorded as shown (not while
    /// downloading): displays whose timers fire together would otherwise both pick (and show)
    /// the same photo while the first one is still decoding.
    pub rotation_mutex: Arc<tokio::sync::Mutex<()>>,
    /// Filters whose last refill found nothing new to download, with when.
    /// Automatic refills skip them until the stored time ([`quiet_period`])
    /// instead of asking the API again after every photo. The `u64` stamps
    /// the quiet-filter generation current when that refill *started*
    /// (`crate::commands::settings::quiet_filter_clear_generation`), so a
    /// budget-change bump's deferred clear can drop exactly the pre-bump
    /// refills' entries even when they insert after the bump.
    pub quiet_filters: Arc<Mutex<HashMap<String, (std::time::Instant, u64)>>>,
    /// Shared with `AppState` (for `transitionUsed` and the cache budget mirror).
    pub settings: Arc<Mutex<AppSettings>>,
}

impl PhotoServiceState {
    pub fn new(
        db: Arc<Mutex<Connection>>,
        app_data_dir: PathBuf,
        http: Client,
        settings: Arc<Mutex<AppSettings>>,
    ) -> Self {
        Self {
            db,
            app_data_dir,
            http,
            limiter: Arc::new(SlidingRateLimiter::new()),
            is_refilling: Arc::new(AtomicBool::new(false)),
            quiet_filters: Arc::default(),
            refill_mutex: Arc::new(tokio::sync::Mutex::new(())),
            rotation_mutex: Arc::new(tokio::sync::Mutex::new(())),
            settings,
        }
    }

    /// `(mode, filter, max_cache_bytes, displayed_ids)` as in the doc.
    pub fn load_active_filter(
        &self,
        required_orientation: Option<String>,
    ) -> Result<(FilterMode, PhotoFilter, u64, Vec<String>), String> {
        let conn = self.db.lock();
        let (settings, filter, displayed) =
            truongpaper_photo_api::load_active_filter(&conn, required_orientation).map_err(e)?;
        Ok((
            settings.filter_mode,
            filter,
            settings.max_cache_bytes,
            displayed,
        ))
    }

    /// Fetches the full public catalog through the shared rate limiter: every
    /// page request acquires budget (`try_acquire`, which also refuses while a
    /// cooldown is running instead of fetching into it) and records its
    /// outcome (`note_success`/`note_throttled_with`/`note_network_error`), so
    /// a ≤50-page catalog walk is accounted like every queue path and the
    /// status budget never lies. A budget/cooldown refusal returns a
    /// throttled error (with the remaining cooldown as `retry_after`) without
    /// touching the network. Pagination mirrors
    /// `PhotoApiClient::fetch_full_catalog` exactly (cursor progress check,
    /// page cap), one page at a time via `fetch_catalog_page`.
    pub(crate) async fn fetch_full_catalog_limited(
        &self,
    ) -> Result<Vec<PublicCatalogAlbum>, PhotoApiError> {
        let client = PhotoApiClient::new(&self.http);
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: std::collections::HashSet<String> = std::collections::HashSet::new();
        for _ in 0..truongpaper_photo_api::client::MAX_CATALOG_PAGES {
            if !self.limiter.try_acquire() {
                return Err(PhotoApiError::RateLimited {
                    status: 429,
                    retry_after: self.limiter.cooldown_remaining(),
                });
            }
            let page = match client.fetch_catalog_page(cursor.as_deref()).await {
                Ok(page) => {
                    self.limiter.note_success();
                    page
                }
                Err(err) => {
                    if err.is_throttle() {
                        self.limiter.note_throttled_with(err.retry_after());
                    } else if err.is_network() {
                        self.limiter.note_network_error();
                    }
                    return Err(err);
                }
            };
            all.extend(page.items);
            match page.next_cursor {
                Some(next) if !next.is_empty() => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(PhotoApiError::Rejected(
                            "catalog pagination did not progress".into(),
                        ));
                    }
                    cursor = Some(next);
                }
                _ => return Ok(all),
            }
        }
        Err(PhotoApiError::Rejected(
            "catalog pagination truncated".into(),
        ))
    }

    /// Builds `PhotoStatus` synchronously (no I/O beyond SQLite).
    pub fn status(&self) -> Result<PhotoStatus, String> {
        // Single DB snapshot: the in-memory downloads-per-day limit is
        // read BEFORE taking the database lock (`settings_update`
        // holds the settings lock while it writes the database, so the
        // opposite order here could deadlock the app), then ONE lock
        // hold reads the active filter/settings AND every queue/count
        // below — the mode, filter, cache budget, persisted
        // featured-only flag and the queue they describe all come from
        // the same snapshot instead of straddling a settings rewrite
        // (`load_active_filter` used to lock/unlock separately, so a
        // filter change landing between it and the queue reads paired
        // the old filter with the new queue).
        let downloads_per_day = self.settings.lock().photo_downloads_per_day;
        let conn = self.db.lock();
        let (photo_settings, filter, _) =
            truongpaper_photo_api::load_active_filter(&conn, None).map_err(e)?;
        let mode = photo_settings.filter_mode;
        let max_cache_bytes = photo_settings.max_cache_bytes;
        let featured_only_persisted = photo_settings.featured_only;
        let unused_queue = list_unused_queue(&conn, &self.app_data_dir, &filter).map_err(e)?;
        let offline = self.limiter.is_offline();
        Ok(PhotoStatus {
            filter_mode: mode,
            featured_only: filter.featured_only,
            showing_cached_only: offline && unused_queue.is_empty(),
            offline,
            unused_queue,
            favorite_photos: list_favorite_photos(&conn, &self.app_data_dir).map_err(e)?,
            current_photo_by_monitor: current_photo_by_monitor(&conn, &self.app_data_dir)
                .map_err(e)?,
            cached_bytes: cached_bytes_total(&conn).map_err(e)?,
            max_cache_bytes,
            history_count: history_count(&conn).map_err(e)?,
            blacklist_count: blacklist_count(&conn).map_err(e)?,
            is_refilling: self.is_refilling.load(Ordering::Relaxed),
            rate_limit_remaining: self.limiter.remaining(),
            downloads_today: photo_downloads_on(&conn, &local_day()).unwrap_or(0),
            downloads_per_day,
            // Raw persisted preference (mode-independent), distinct from the
            // effective filter.featured_only above (round-8 cross-agent field).
            // From this snapshot's settings read above, not a second one.
            featured_only_persisted,
            album_titles: crate::photo_caption::all_album_titles(&conn),
        })
    }

    fn transition_used(&self) -> &'static str {
        IpcTransitionType::from_setting(&self.settings.lock().transition_type).as_str()
    }

    fn emit_status(&self, app: &AppHandle) {
        match self.status() {
            Ok(status) => {
                let _ = app.emit(EVENT_PHOTO_QUEUE_UPDATED, status);
            }
            Err(err) => {
                tracing::warn!("photo status could not be built for emit: {err}");
            }
        }
    }

    fn show_prepared(
        &self,
        app: &AppHandle,
        monitor_id: &str,
        item: &PhotoItem,
        decoded: Option<Arc<RgbaImageData>>,
    ) -> Result<(), String> {
        // Updater install window: gate here (the spawn point) as well as at the
        // commands' entries, register as an in-flight photo apply for the drain, and
        // bump the host epoch so the drain observes this apply. Re-checked below
        // immediately before `set_photo` (the shutdown can begin during the decode
        // that preceded this call, or during `set_photo_host_source`).
        crate::commands::updater::ensure_not_updater_shutdown()?;
        let _photo_guard = PhotoApplyGuard::new();
        if let Some(state) = app.try_state::<AppState>() {
            state.host.wake();
        }
        let (source, installed_transition) = if let Some(state) = app.try_state::<AppState>() {
            let (source, installed_transition) = set_photo_host_source(&state, monitor_id)?;
            set_host_caption(app, &state, item);
            let path = PathBuf::from(&item.file_path);
            crate::commands::updater::ensure_not_updater_shutdown()?;
            crate::accent::photo_shown(app, monitor_id, &path, decoded.as_deref());
            let decoded_keep = decoded.clone();
            let path_keep = path.clone();
            state.host.set_photo(monitor_id, path, decoded);
            // Install-time seq bump (round-9): closes the refresh stable-pair
            // window across `set_photo` (hosts agent's `photo_installed`).
            crate::accent::photo_installed(app, monitor_id, &path_keep, decoded_keep.as_deref());
            (source, Some(installed_transition))
        } else {
            (WallpaperSource::PhotoApi, None)
        };
        // Report the transition actually installed with the source (a
        // playlist's own transition when the persisted source is a playlist),
        // not the global setting: `set_photo_host_source` already resolved
        // it, and the global snapshot would misreport playlist shows.
        let _ = app.emit(
            EVENT_WALLPAPER_CHANGED,
            WallpaperChangedPayload {
                monitor_id,
                source: &source,
                current_item: Some(item),
                transition_used: installed_transition
                    .map(|transition| transition.as_str())
                    .unwrap_or_else(|| self.transition_used()),
            },
        );
        Ok(())
    }

    fn pop(
        &self,
        filter: &PhotoFilter,
        displayed: &[String],
        pool: RotationPhotoPool,
    ) -> Result<Option<PhotoItem>, String> {
        loop {
            let item = {
                let conn = self.db.lock();
                // Favorites / PreviouslyShown keep the last N shown photos out of the pick so
                // the same few never alternate; if that leaves nothing, retry without it.
                let mut excluded = displayed.to_vec();
                let recent = recent_shown_exclusions(&conn, filter, pool).map_err(e)?;
                excluded.extend(recent.iter().cloned());
                let mut item =
                    pick_cached_rotation_photo(&conn, &self.app_data_dir, filter, &excluded, pool)
                        .map_err(e)?;
                if item.is_none() && !recent.is_empty() {
                    item = pick_cached_rotation_photo(
                        &conn,
                        &self.app_data_dir,
                        filter,
                        displayed,
                        pool,
                    )
                    .map_err(e)?;
                }
                item
            };
            let Some(mut item) = item else {
                return Ok(None);
            };
            let Some((width, height)) = inspect_display_dimensions(Path::new(&item.file_path))
            else {
                return Ok(Some(item)); // The decoder will handle unreadable files.
            };
            let orientation = Orientation::from_dimensions(width, height);
            if item.width != Some(width)
                || item.height != Some(height)
                || filter
                    .orientation()
                    .is_some_and(|required| required != orientation)
            {
                self.db.lock().execute(
                    "UPDATE photos_cache SET width = ?1, height = ?2, orientation = ?3 WHERE id = ?4",
                    rusqlite::params![width, height, orientation.as_str(), item.id],
                ).map_err(e)?;
                item.width = Some(width);
                item.height = Some(height);
            }
            if filter
                .orientation()
                .is_none_or(|required| required == orientation)
            {
                return Ok(Some(item));
            }
        }
    }

    fn rotation_candidate(
        &self,
        filter: &PhotoFilter,
        displayed: &[String],
        prefer_favorite: bool,
    ) -> Result<Option<PhotoItem>, String> {
        self.rotation_candidate_with(filter, displayed, prefer_favorite)
    }

    /// Photo downloads a refill for `filter` may make now: `usize::MAX` when unlimited (`0`),
    /// otherwise what is left of today's budget or enough to have [`MIN_CACHED_PHOTOS`] on disk.
    /// Every refill (automatic rotation, manual Next, "Get new photos") goes through this, so
    /// once the budget is spent rotation shows photos already on disk.
    fn download_budget(&self, filter: &PhotoFilter) -> usize {
        let per_day = self.settings.lock().photo_downloads_per_day as usize;
        if per_day == 0 {
            return usize::MAX;
        }
        let conn = self.db.lock();
        let today = photo_downloads_on(&conn, &local_day()).unwrap_or(0) as usize;
        let cached = count_cached_for_filter(&conn, filter).unwrap_or(0);
        per_day
            .saturating_sub(today)
            .max(MIN_CACHED_PHOTOS.saturating_sub(cached))
    }

    /// Unseen photos first (or a favorite when `prefer_favorite` is set), without falling back
    /// to already-shown cache entries so rotation can refill unseen photos from the API first.
    fn fresh_rotation_candidate(
        &self,
        filter: &PhotoFilter,
        displayed: &[String],
        prefer_favorite: bool,
    ) -> Result<Option<PhotoItem>, String> {
        use RotationPhotoPool::{Favorites, Unused};
        for pool in [prefer_favorite.then_some(Favorites), Some(Unused)]
            .into_iter()
            .flatten()
        {
            if let Some(item) = self.pop(filter, displayed, pool)? {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }

    /// New photos first, then photos already on disk in a shuffled order, so rotation never
    /// runs dry while anything matching is cached.
    fn rotation_candidate_with(
        &self,
        filter: &PhotoFilter,
        displayed: &[String],
        prefer_favorite: bool,
    ) -> Result<Option<PhotoItem>, String> {
        use RotationPhotoPool::{Favorites, PreviouslyShown, Unused};
        for pool in [
            prefer_favorite.then_some(Favorites),
            Some(Unused),
            Some(PreviouslyShown),
            Some(Favorites),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(item) = self.pop(filter, displayed, pool)? {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }

    async fn refill(
        &self,
        filter: &PhotoFilter,
        max_cache_bytes: u64,
        displayed: &[String],
        force_deck_refresh: bool,
    ) -> PhotoApiResult<RefillOutcome> {
        let key = format!("{filter:?}");
        // Generation stamp captured at refill *start*: a refill already in
        // flight when a settings budget bump lands inserts its quiet entry
        // afterwards, but must carry the pre-bump generation so the
        // bump's deferred clear removes it (see settings.rs).
        let refill_generation = crate::commands::settings::quiet_filter_clear_generation();
        // Photo-command clear generation at refill start: a manual
        // refill/retry/cache-clear/blacklist-skip clear landing while
        // this refill downloads must win over this refill's completion
        // insert below (see `clear_quiet_filters`).
        let local_clear_generation = quiet_filter_clear_generation();
        if !force_deck_refresh {
            // Honor the settings generation stamp: an entry stamped
            // before a budget bump is stale even while the deferred
            // clear has not run yet (it is serialized behind in-flight
            // refills), so it must not quiet-suppress this refill.
            let quiet = self
                .quiet_filters
                .lock()
                .get(&key)
                .is_some_and(|(until, generation)| {
                    std::time::Instant::now() < *until
                        && *generation == crate::commands::settings::quiet_filter_clear_generation()
                });
            if quiet {
                return Ok(RefillOutcome::FilterExhaustedHoldingLast);
            }
        }
        let budget = self.download_budget(filter);
        // Command-side confinement for the delegated refill eviction: the
        // refill's internal evictor selects rows from the DB alone, so
        // unconfined eviction candidates join the never-evict (displayed) set
        // for this pass — their rows stay present instead of being claimed
        // and deleted through a path outside the cache root (see
        // `unconfined_evictable_photo_ids`).
        let mut displayed_with_unconfined = displayed.to_vec();
        let unconfined = unconfined_evictable_photo_ids(&self.db, &self.app_data_dir);
        if !unconfined.is_empty() {
            tracing::warn!(
                "photo refill: {} cached photo(s) point outside the photo cache; \
                 excluding them from this refill's eviction",
                unconfined.len()
            );
            displayed_with_unconfined.extend(unconfined);
        }
        let outcome = refill_queue_with_deck(
            &self.http,
            &self.limiter,
            &self.db,
            &self.app_data_dir,
            filter,
            max_cache_bytes,
            &displayed_with_unconfined,
            budget,
            force_deck_refresh,
        )
        .await;
        // Generation-check on insert (see
        // `insert_quiet_filter_verdict`): a clear landing while this
        // refill downloaded discards its quiet insert; the settings
        // budget bump's own deferred clear still governs entries
        // stamped with `refill_generation`.
        insert_quiet_filter_verdict(
            self,
            key,
            &outcome,
            refill_generation,
            local_clear_generation,
        );
        outcome
    }
}

/// Whether a display with `source` draws Photo API photos (unassigned displays default to the
/// Photo API; a playlist does when it has a photo item its mode plays).
fn source_shows_photos(source: Option<&WallpaperSource>, playlists: &[Playlist]) -> bool {
    match source {
        None | Some(WallpaperSource::PhotoApi) => true,
        Some(WallpaperSource::Playlist { playlist_id }) => playlists
            .iter()
            .find(|p| &p.playlist_id == playlist_id)
            .is_some_and(|p| {
                p.items.iter().any(|item| {
                    matches!(item, PlaylistItem::PhotoApiDraw)
                        && crate::scheduler::playlist_item_allowed(p.mode, item)
                })
            }),
        Some(WallpaperSource::Workshop { .. } | WallpaperSource::None) => false,
    }
}

/// Physical pixel sizes the downloaded photos must fill: every display that shows photos (all
/// displays when none does yet), or the union of all displays in span mode (one photo is
/// stretched across them).
pub(crate) fn photo_display_sizes(
    monitors: &[LiveMonitor],
    sources: &HashMap<String, WallpaperSource>,
    playlists: &[Playlist],
    span: bool,
) -> Vec<(u32, u32)> {
    if span && monitors.len() > 1 {
        let left = monitors.iter().map(|m| i64::from(m.x)).min().unwrap_or(0);
        let top = monitors.iter().map(|m| i64::from(m.y)).min().unwrap_or(0);
        let right = monitors
            .iter()
            .map(|m| i64::from(m.x) + i64::from(m.width))
            .max()
            .unwrap_or(0);
        let bottom = monitors
            .iter()
            .map(|m| i64::from(m.y) + i64::from(m.height))
            .max()
            .unwrap_or(0);
        let size = |v: i64| u32::try_from(v.max(0)).unwrap_or(u32::MAX);
        return vec![(size(right - left), size(bottom - top))];
    }
    let showing: Vec<(u32, u32)> = monitors
        .iter()
        .filter(|m| source_shows_photos(sources.get(&m.id), playlists))
        .map(|m| (m.width, m.height))
        .collect();
    if showing.is_empty() {
        monitors.iter().map(|m| (m.width, m.height)).collect()
    } else {
        showing
    }
}

/// Photo API JPEG width tier for the connected displays ([`photo_width_tier`]).
fn photo_width_for_displays(app: &AppHandle, state: &PhotoServiceState) -> u32 {
    let monitors = crate::desktop_host::live_monitors_cached(app);
    let (sources, playlists) = {
        let conn = state.db.lock();
        (
            crate::db::monitor_sources(&conn).unwrap_or_default(),
            crate::scheduler::cached_playlists(&conn).unwrap_or_default(),
        )
    };
    let span = crate::desktop_host::is_span_mode(&state.settings.lock().multi_monitor_mode);
    photo_width_tier(&photo_display_sizes(&monitors, &sources, &playlists, span))
}

/// Monitors that `photo_rotate_next` updates.
///
/// - `requested = Some(id)`: just that monitor (orientation from the live list, else landscape).
/// - Otherwise every live monitor whose source is `photo_api` (unassigned monitors default to
///   `photo_api`); without live monitors, assigned `photo_api` rows; finally `DISPLAY-1`.
pub fn select_rotation_targets(
    live: &[(String, bool)],
    assigned: &HashMap<String, WallpaperSource>,
    requested: Option<&str>,
) -> Vec<(String, bool)> {
    if let Some(id) = requested {
        let portrait = live
            .iter()
            .find(|(m, _)| m == id)
            .map(|(_, p)| *p)
            .unwrap_or(false);
        return vec![(id.to_string(), portrait)];
    }
    let is_photo = |id: &str| matches!(assigned.get(id), None | Some(WallpaperSource::PhotoApi));
    if !live.is_empty() {
        return live
            .iter()
            .filter(|(id, _)| is_photo(id))
            .cloned()
            .collect();
    }
    let mut rows: Vec<(String, bool)> = assigned
        .iter()
        .filter(|(_, s)| matches!(s, WallpaperSource::PhotoApi))
        .map(|(id, _)| (id.clone(), false))
        .collect();
    rows.sort();
    if rows.is_empty() && assigned.is_empty() {
        rows.push(("DISPLAY-1".to_string(), false));
    }
    rows
}

/// Decodes a photo for the desktop renderer *before* it is recorded in `photos_history`
/// (roadmap rule: history only after the desktop swap succeeds). Without an attached renderer
/// nothing is decoded and `Ok(None)` is returned (history is recorded as before).
pub(crate) fn decode_photo_for_display(
    renderer_attached: bool,
    path: &Path,
    max_display: Option<(u32, u32)>,
) -> Result<Option<Arc<RgbaImageData>>, String> {
    if !renderer_attached {
        return Ok(None);
    }
    // Shrunk to the display size before it is rotated and converted, so the full-size picture
    // exists only once, briefly.
    decode_photo_for_wgpu_fitted(path, MAX_PHOTO_TEXTURE_DIMENSION, |src| match max_display {
        Some(cap) => truongpaper_renderer::photo_display_target(src, cap),
        None => src,
    })
    .map(|image| {
        Some(Arc::new(RgbaImageData {
            width: image.width,
            height: image.height,
            pixels: image.rgba.into_raw(),
        }))
    })
    .map_err(|err| format!("photo {} could not be decoded: {err}", path.display()))
}

/// Takes a cached photo that failed to decode out of the unused queue (`file_present = 0`, the
/// same state as a cache eviction; `photos_history` is untouched) and returns its file for
/// deletion, so later rotations do not pick and decode it again. A later refill may download
/// it again, which replaces a truncated or corrupt download.
pub(crate) fn evict_undecodable_photo(
    conn: &Connection,
    item: &PhotoItem,
) -> Result<PathBuf, String> {
    truongpaper_core::mark_file_evicted(conn, &item.id).map_err(e)?;
    Ok(PathBuf::from(&item.file_path))
}

/// Whether `photo_id` is assigned to a monitor other than `monitor_id`.
fn photo_assigned_elsewhere(
    conn: &Connection,
    photo_id: &str,
    monitor_id: &str,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM monitor_assignments
         WHERE current_photo_id = ?1 AND monitor_id != ?2)",
        rusqlite::params![photo_id, monitor_id],
        |r| r.get(0),
    )
    .map_err(e)
}

/// The runtime a photo install on `monitor_id` replaced, read from the entry the install
/// actually lands on (the routed span source in span mode, not necessarily the target's
/// own entry — restoring the target entry's stale runtime onto the source would clobber
/// the source's previous photo with the wrong one). Deliberately *no* fallback to the
/// target entry when the routed span source has no entry yet: the install will create
/// that entry, so its previous runtime is `None`, and capturing the target's (e.g.
/// Web/App) runtime would make `unshow_photo` restore that runtime onto the target
/// while the shown photo stays installed on the span source. The target's own runtime
/// is untouched by a routed install, so `None` (clear the source entry) is correct.
fn routed_previous_runtime(
    app: &AppHandle,
    monitor_id: &str,
) -> Option<crate::host::MonitorRuntime> {
    let state = app.try_state::<AppState>()?;
    let routed = state.host.route_apply(monitor_id, true);
    // A generation-0 entry is a seeded placeholder (pause/volume seeding at
    // creation), never an installed runtime: treating it as "previous" would make
    // `unshow_photo` "restore" its defaults (Photo/None source fields) instead of
    // falling back to the DB-source restore, stranding the monitor classified under
    // the source this show installed. Treat it as no-previous.
    state.host.monitor(&routed).filter(|rt| rt.generation != 0)
}

/// Undoes a photo just installed by `show_prepared` when the post-show recheck found it
/// ineligible: clears the runtime this call installed (restoring the previous photo when
/// there was one) so an ineligible photo is not left on screen while the caller reports
/// failure/retry. The previous runtime *kind* is restored where there was one: a previous
/// photo comes back as that photo, a previous scene as its descriptor, and a previous
/// Web/Video/Application as its runtime entry (its window/process was torn down by the
/// install and is not revived, but the monitor is not misclassified as an empty photo
/// display invisible to recovery either). `Photo { path: None }` is only installed when
/// the restored source actually shows photos (PhotoApi/Playlist); a Workshop/None
/// source gets its proper `ActiveRuntime::None` runtime instead of being
/// misclassified as an empty photo display. No-op when the monitor no longer shows the
/// installed photo (a newer apply replaced it meanwhile).
///
/// Installs the empty fallback runtime for `source` after an unshow. `monitor_id`
/// is the logical target the checked install was for and `routed` the entry it
/// landed on. The install goes through the paired `set_source` + `set_runtime`
/// path (the same pairing every other apply uses) instead of a bare
/// `set_runtime` on the routed entry: a direct landing on the span source
/// triggers the host's landing restore, which reverts the source fields the
/// caller's paired `set_source` just installed (the restored source) back to
/// the fields that preceded the show. The paired fields are the ones the
/// caller just installed on the routed entry (read back as the snapshot), so
/// re-installing them under `source` keeps runtime and source fields coherent:
///
/// * PhotoApi/Playlist (`Photo { path: None }`, span-eligible): pair on the
///   logical target — `set_source(target)` routes its fields to the span
///   source (stashing the previous ones) and `set_runtime(target)` lands
///   there through the routed branch, which drains exactly that stash entry
///   and keeps the paired fields.
/// * Workshop/None (`ActiveRuntime::None`, not span-eligible): pair on the
///   routed entry itself — `set_source(routed)` is a direct write that
///   supersedes (drops) the pending routed stash entries, so the paired
///   `set_runtime(routed)` landing has nothing left to restore over the
///   fields just written, and the shown photo is cleared from the entry it
///   landed on instead of being stranded there.
fn install_unshow_fallback_runtime(
    host: &crate::host::WallpaperHost,
    monitor_id: &str,
    routed: &str,
    source: &WallpaperSource,
) {
    let (wallpaper_id, uniforms) = host
        .monitor(routed)
        .map(|rt| (rt.wallpaper_id, rt.uniforms))
        .unwrap_or_default();
    match source {
        WallpaperSource::PhotoApi | WallpaperSource::Playlist { .. } => {
            host.set_source(monitor_id, source.clone(), wallpaper_id, uniforms);
            host.set_runtime(
                monitor_id,
                crate::host::ActiveRuntime::Photo { path: None },
                crate::models::UniversalAdjustments::default(),
                false,
            );
        }
        WallpaperSource::Workshop { .. } | WallpaperSource::None => {
            host.set_source(routed, source.clone(), wallpaper_id, uniforms);
            host.set_runtime(
                routed,
                crate::host::ActiveRuntime::None,
                crate::models::UniversalAdjustments::default(),
                false,
            );
        }
    }
}
fn unshow_photo(
    app: &AppHandle,
    monitor_id: &str,
    previous: Option<&crate::host::MonitorRuntime>,
    shown_path: &Path,
    transition_used: &'static str,
) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let host = &state.host;
    let shows_shown = |active: &crate::host::ActiveRuntime| matches!(active, crate::host::ActiveRuntime::Photo { path: Some(p) } if p == shown_path);
    // Both checks are tied to the *routed* entry for this monitor, generation-stable
    // between one snapshot and a re-read: span routing draws the installed photo on
    // the span source's entry, not necessarily the target's, so a target-entry
    // coincidence (the same path legitimately showing there) must not license an
    // unshow when the install landed elsewhere, and a stale secondary entry (span
    // routing moved on, or its runtime was replaced after the snapshot) is not
    // where this install landed either. The routed entry showing the path is
    // sufficient on its own (`shown_here` when it is the target itself,
    // `shown_on_routed_elsewhere` when it is the span source): other entries
    // showing the same path do not veto it.
    let routed_at_check = host.route_apply(monitor_id, true);
    let routed_snapshot_generation = host
        .monitors_snapshot()
        .into_iter()
        .find(|(id, _)| id == &routed_at_check)
        .and_then(|(_, rt)| shows_shown(&rt.active).then_some(rt.generation));
    let routed_still_shows = routed_snapshot_generation.is_some_and(|generation| {
        host.route_apply(monitor_id, true) == routed_at_check
            && host
                .monitor(&routed_at_check)
                .is_some_and(|rt| rt.generation == generation && shows_shown(&rt.active))
    });
    let shown_here = routed_at_check == monitor_id && routed_still_shows;
    let shown_on_routed_elsewhere = routed_at_check != monitor_id && routed_still_shows;
    if !shown_here && !shown_on_routed_elsewhere {
        return;
    }
    let (restored_source, installed_transition) = match previous {
        Some(prev) => {
            host.set_source(
                monitor_id,
                prev.source.clone(),
                prev.wallpaper_id.clone(),
                prev.uniforms,
            );
            host.set_transition_secs(monitor_id, prev.transition_secs);
            match &prev.active {
                crate::host::ActiveRuntime::Photo { path: Some(p) } if p != shown_path => {
                    host.set_photo(monitor_id, p.clone(), None);
                }
                // Previous Web/Video/Application/Scene: restore that runtime kind (the
                // scene descriptor renders again; a webview/application entry at least
                // keeps the monitor classified as its wallpaper's, not as an empty
                // photo display no recovery path looks for).
                crate::host::ActiveRuntime::Webview { .. }
                | crate::host::ActiveRuntime::Scene(_)
                | crate::host::ActiveRuntime::Application { .. } => {
                    host.set_runtime(
                        monitor_id,
                        prev.active.clone(),
                        prev.adjustments,
                        prev.audio_reactive,
                    );
                }
                _ => {
                    install_unshow_fallback_runtime(
                        host,
                        monitor_id,
                        &routed_at_check,
                        &prev.source,
                    );
                }
            }
            // The restored source's own transition (a playlist's own effect
            // when the previous source is a playlist), matching the
            // transition_secs restored just above — not the caller's global
            // snapshot, which misreports playlist restores.
            let installed = crate::commands::monitor::transition_for(&state, &prev.source).0;
            (prev.source.clone(), Some(installed))
        }
        None => {
            // Restore the host source fields too: `show_prepared` installed the
            // *current* DB source on the (routed) entry (e.g. PhotoApi committed
            // just for this show), and leaving them in place would strand the
            // monitor classified under that source after the DB source is rolled
            // back to the previous one. `set_photo_host_source` re-reads the DB
            // source (callers roll the DB back before unshowing) and re-installs
            // it on the routed entry with the photo defaults.
            let (restored, installed) = set_photo_host_source(&state, monitor_id)
                .map(|(source, transition)| (source, Some(transition)))
                .unwrap_or((WallpaperSource::PhotoApi, None));
            install_unshow_fallback_runtime(host, monitor_id, &routed_at_check, &restored);
            (restored, installed)
        }
    };
    crate::accent::refresh(app);
    // Emit the restored current item, not a blanket `None`: when the
    // previous runtime was a photo that the unshow just put back on
    // screen, listeners must see that photo as current — `None` left the
    // restored display shown empty until some later refresh.
    let restored_item: Option<PhotoItem> = previous.and_then(|prev| {
        let crate::host::ActiveRuntime::Photo {
            path: Some(restored_path),
        } = &prev.active
        else {
            return None;
        };
        if restored_path.as_path() == shown_path {
            return None;
        }
        let conn = state.db.lock();
        let matches_restored = |item: &PhotoItem| Path::new(&item.file_path) == restored_path;
        restored_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| {
                query_photo_item_by_id(&conn, &state.app_data_dir, stem)
                    .ok()
                    .flatten()
            })
            .filter(matches_restored)
            .or_else(|| {
                current_photo_by_monitor(&conn, &state.app_data_dir)
                    .ok()
                    .and_then(|mut by_monitor| by_monitor.remove(monitor_id))
                    .flatten()
                    .filter(matches_restored)
            })
    });
    let _ = app.emit(
        EVENT_WALLPAPER_CHANGED,
        WallpaperChangedPayload::<PhotoItem> {
            monitor_id,
            source: &restored_source,
            current_item: restored_item.as_ref(),
            // The transition installed with the restored source (see the
            // match above); the caller's entry-time global snapshot is only
            // the fallback when no source could be re-installed.
            transition_used: installed_transition
                .map(|transition| transition.as_str())
                .unwrap_or(transition_used),
        },
    );
    // The unshow installs on the routed entry (span source in span mode), so the
    // empty-display retry check must look there too — the target's own entry may
    // never have held the photo (or may hold a stale empty runtime).
    let routed = host.route_apply(monitor_id, true);
    if matches!(
        host.monitor(&routed).map(|rt| rt.active),
        Some(crate::host::ActiveRuntime::Photo { path: None })
    ) {
        retry_empty_displays_later(app);
    }
}

/// [`evict_undecodable_photo`] plus the file removal (outside the SQLite mutex).
async fn drop_undecodable_photo(state: &PhotoServiceState, item: &PhotoItem) {
    use rusqlite::OptionalExtension as _;
    // A favorite stays: the failure may be passing (file briefly locked, disk error), and a
    // favorite would not come back on its own. It is only skipped for this rotation. The
    // `item` snapshot's flag can be stale by now (the user may have favorited it during the
    // decode), so re-check favorite/assigned under the DB lock — in the same critical
    // section as the eviction — and evict only if it is still neither.
    let evicted = {
        let conn = state.db.lock();
        let check: Result<(bool, bool), String> = (|| {
            let favorite = conn
                .query_row(
                    "SELECT is_favorite FROM photos_cache WHERE id = ?1",
                    rusqlite::params![item.id],
                    |r| r.get::<_, i32>(0),
                )
                .optional()
                .map_err(e)?
                .is_some_and(|v| v != 0);
            let assigned = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM monitor_assignments
                     WHERE current_photo_id = ?1)",
                    rusqlite::params![item.id],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(e)?;
            Ok((favorite, assigned))
        })();
        match check {
            Ok((true, _)) | Ok((_, true)) => return,
            Ok((false, false)) => evict_undecodable_photo(&conn, item),
            Err(err) => {
                tracing::warn!("could not re-check undecodable photo {}: {err}", item.id);
                return;
            }
        }
    };
    match evicted {
        Ok(path) => {
            let check_path = path.clone();
            // Confinement gate (mirroring the camera-settings sweep): a path
            // outside the cache root is never deleted; it reads as a removal
            // failure below, so the evicted row is restored instead.
            let removed = if confined_photo_delete(&path, &state.app_data_dir) {
                tokio::task::spawn_blocking(move || remove_cached_photo_files_retry(&path)).await
            } else {
                tracing::warn!(
                    "undecodable photo file {} is outside the photo cache; \
                     skipping its deletion and restoring its cache row",
                    path.display()
                );
                Ok(false)
            };
            // `Ok(false)` is a removal failure too: the final may be gone
            // while a preview/kept sibling survives, which the final-only
            // `exists()` check cannot see. Checking the returned bool (not
            // just the final path) keeps the sibling accounted for.
            if !matches!(removed, Ok(true)) || check_path.exists() {
                // Removal failed (locked file, permission, task panic, or a
                // surviving sibling): the row was already marked evicted, so
                // restore `file_present` instead of leaving orphaned bytes
                // on disk that the row claims are gone (the pattern
                // `photo_clear_cache` uses). The photo is skipped for this
                // rotation either way via `displayed_ids` at the call site.
                let conn = state.db.lock();
                match conn.execute(
                    "UPDATE photos_cache SET file_present = 1 WHERE id = ?1 AND file_present = 0",
                    rusqlite::params![item.id],
                ) {
                    Ok(0) => tracing::warn!(
                        "could not remove undecodable photo file {} (removal task failed: {}); \
                         its cache row was not in the evicted state, so nothing was restored",
                        check_path.display(),
                        removed.is_err()
                    ),
                    Ok(_) => tracing::warn!(
                        "could not remove undecodable photo file {} (removal task failed: {}); \
                         restored its cache row",
                        check_path.display(),
                        removed.is_err()
                    ),
                    Err(err) => tracing::warn!(
                        "could not remove undecodable photo file {} (removal task failed: {}); \
                         restoring its cache row also failed ({err}) — bytes remain on disk \
                         with the row claiming them gone, retained for a later sweep retry",
                        check_path.display(),
                        removed.is_err()
                    ),
                }
            }
        }
        Err(err) => tracing::warn!("could not evict undecodable photo {}: {err}", item.id),
    }
}

/// Setting set once [`drop_cached_photos_without_camera_settings`] has run.
const CAMERA_SETTINGS_REFRESH_FLAG: &str = "photo_camera_settings_refreshed";

/// Once only: the Photo API's screen-sized JPEGs carried no EXIF for a while, so photos
/// downloaded then have no camera settings caption. Their files are dropped like a cache
/// eviction (`file_present = 0`, `photos_history` untouched): unshown ones download again from
/// the deck and shown ones on the next pass, both now with camera settings. Favorites and
/// photos on screen keep their files. Returns how many files were dropped.
pub(crate) fn drop_cached_photos_without_camera_settings(
    db: &Arc<Mutex<Connection>>,
    app_data_dir: &Path,
) -> Result<usize, String> {
    let rows = {
        let conn = db.lock();
        if truongpaper_core::get_setting::<bool>(&conn, CAMERA_SETTINGS_REFRESH_FLAG)
            .map_err(e)?
            .unwrap_or(false)
        {
            return Ok(0);
        }
        let mut stmt = conn
            .prepare(
                "SELECT id, file_path FROM photos_cache WHERE file_present = 1 AND is_favorite = 0",
            )
            .map_err(e)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        rows
    };
    // The file reads happen outside the SQLite mutex. EXIF reads confine to the
    // real app-data photos root (not merely any `wallpapers/photos` suffix).
    let photos_root = crate::data_dir::photos_root(&app_data_dir);
    let stale: Vec<(String, PathBuf)> = rows
        .into_iter()
        .map(|(id, rel)| (id, app_data_dir.join(rel)))
        .filter(|(_, path)| {
            // Confinement is checked separately from the EXIF read:
            // `read_exif_line_in` returning `None` conflates "no EXIF"
            // with confinement-refused (a symlinked cache root, a stored
            // rel path escaping the root, a same-named file outside it).
            // Only a confined file with genuinely no EXIF line is stale;
            // an unconfined file is skipped here and re-checked before
            // any delete below, never dropped on the refused read alone.
            // `is_file`, not `exists`: a directory at the cache path would
            // be claimed below, fail removal every launch, restore the
            // flag, and repeat this sweep forever.
            path.is_file()
                && crate::photo_caption::is_confined_cache_path(path, &photos_root)
                && crate::photo_caption::read_exif_line_in(path, Some(&photos_root)).is_none()
        })
        .collect();
    let mut dropped = 0;
    let mut removal_failed = false;
    for (id, path) in stale {
        // Re-verify canonical containment immediately before claiming the
        // row for deletion: a path swapped (or a root component replaced
        // by a symlink) since the filter above must not be deleted, and
        // must not be claimed at all.
        if !crate::photo_caption::is_confined_cache_path(&path, &photos_root) {
            continue;
        }
        let claimed = {
            let conn = db.lock();
            if list_displayed_photo_ids(&conn).map_err(e)?.contains(&id) {
                false
            } else {
                conn.execute(
                    "UPDATE photos_cache SET file_present = 0
                     WHERE id = ?1 AND file_present = 1 AND is_favorite = 0",
                    rusqlite::params![id],
                )
                .map_err(e)?
                    > 0
            }
        };
        if claimed {
            // `false` covers a surviving preview/kept sibling even when the
            // final itself is gone — the final-only `exists()` check below
            // cannot see that, so gate on the removal result as well. The
            // containment re-check is part of the gate: a swap landing
            // between the claim above and this delete reads as a removal
            // failure (row restored, retry next launch) instead of
            // deleting whatever now sits at the path outside the root.
            let removed = crate::photo_caption::is_confined_cache_path(&path, &photos_root)
                && remove_cached_photo_files_retry(&path);
            if !removed || path.exists() {
                // Removal failed (locked file, permissions, surviving
                // sibling): restore the row and leave the once-flag unset
                // so the next launch retries instead of reusing the orphaned
                // EXIF-less file forever.
                removal_failed = true;
                let conn = db.lock();
                match conn.execute(
                    "UPDATE photos_cache SET file_present = 1 WHERE id = ?1 AND file_present = 0",
                    rusqlite::params![id],
                ) {
                    Ok(0) => tracing::warn!(
                        "could not remove stale photo file {} and its cache row was not \
                         in the evicted state, so nothing was restored; will retry next launch",
                        path.display()
                    ),
                    Ok(_) => tracing::warn!(
                        "could not remove stale photo file {}; will retry next launch",
                        path.display()
                    ),
                    Err(err) => tracing::warn!(
                        "could not remove stale photo file {} and restoring its cache row \
                         also failed ({err}); will retry next launch",
                        path.display()
                    ),
                }
                continue;
            }
            dropped += 1;
        }
    }
    if !removal_failed {
        truongpaper_core::set_setting(&db.lock(), CAMERA_SETTINGS_REFRESH_FLAG, &true)
            .map_err(e)?;
    }
    Ok(dropped)
}

async fn prepare_photo(
    host: Option<&Arc<WallpaperHost>>,
    item: &PhotoItem,
) -> Result<Option<Arc<RgbaImageData>>, String> {
    let attached = host.is_some_and(|h| h.live_renderer_attached());
    if !attached {
        return Ok(None);
    }
    let path = PathBuf::from(&item.file_path);
    let cap = host.and_then(|h| h.photo_decode_cap());
    tokio::task::spawn_blocking(move || decode_photo_for_display(true, &path, cap))
        .await
        .map_err(e)?
}

/// Decodes `path` on a blocking worker for the desktop renderer (keeps photo decodes off the
/// render thread). `None` without a renderer or on failure; the render thread then decodes the
/// path itself as a fallback.
pub(crate) async fn decode_for_desktop(
    host: &WallpaperHost,
    path: &Path,
) -> Option<Arc<RgbaImageData>> {
    if !host.live_renderer_attached() {
        return None;
    }
    let path = path.to_path_buf();
    let cap = host.photo_decode_cap();
    match tokio::task::spawn_blocking(move || decode_photo_for_display(true, &path, cap)).await {
        Ok(Ok(decoded)) => decoded,
        Ok(Err(err)) => {
            tracing::warn!("{err}");
            None
        }
        Err(err) => {
            tracing::warn!("photo decode task: {err}");
            None
        }
    }
}

/// 1. `photo_get_status`
#[tauri::command]
pub async fn photo_get_status(state: State<'_, PhotoServiceState>) -> Result<PhotoStatus, String> {
    state.status()
}

/// 2. `photo_fetch_public_catalog`
#[tauri::command]
pub async fn photo_fetch_public_catalog(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
) -> Result<Vec<PublicCatalogAlbum>, String> {
    let albums = state.fetch_full_catalog_limited().await.map_err(e)?;
    remember_album_titles(&app, &albums);
    Ok(albums)
}

fn display_orientation(is_portrait: bool) -> Orientation {
    if is_portrait {
        Orientation::Portrait
    } else {
        Orientation::Landscape
    }
}

pub(crate) fn photo_matches_display(app: &AppHandle, monitor_id: &str, photo: &PhotoItem) -> bool {
    let is_portrait = live_monitor_orientations(app)
        .into_iter()
        .find(|(id, _)| id == monitor_id)
        .is_some_and(|(_, portrait)| portrait);
    inspect_display_dimensions(Path::new(&photo.file_path)).is_some_and(|(width, height)| {
        Orientation::from_dimensions(width, height) == display_orientation(is_portrait)
    })
}

/// Every monitor a manual photo action on `drawn_ids` must be noted for: the
/// drawn monitors themselves, each routed span source the draw landed on, and
/// every candidate monitor whose routed source is one of those sources (a
/// sibling displaying the same spanned runtime — a manual draw replaces what
/// it sees, so its scheduler plan is just as superseded). A candidate pinned
/// to its own Web/Video/Application runtime draws that runtime, not the
/// span source's, so it is not sharing the drawn runtime and is excluded.
/// Candidates are the caller's live-monitor ids plus every host-entry id.
fn manual_note_ids(
    host: Option<&WallpaperHost>,
    drawn_ids: &[String],
    candidate_ids: &[String],
) -> Vec<String> {
    let mut ids: Vec<String> = drawn_ids.to_vec();
    if let Some(host) = host {
        let drawn_sources: Vec<String> = drawn_ids
            .iter()
            .map(|id| host.route_apply(id, true))
            .collect();
        for source in &drawn_sources {
            if !ids.contains(source) {
                ids.push(source.clone());
            }
        }
        let mut candidates: Vec<String> = candidate_ids.to_vec();
        for (id, _) in host.monitors_snapshot() {
            if !candidates.contains(&id) {
                candidates.push(id);
            }
        }
        for candidate in candidates {
            if ids.contains(&candidate)
                || !drawn_sources.contains(&host.route_apply(&candidate, true))
            {
                continue;
            }
            let pinned = host
                .monitor(&candidate)
                .is_some_and(|rt| crate::desktop_host::span_unsupported(&rt.active));
            if !pinned {
                ids.push(candidate);
            }
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

/// Locks every monitor in [`manual_note_ids`] for `drawn_ids` (drawn monitors,
/// their routed span sources, and siblings sharing those sources) in stable
/// sorted order, re-snapshotting after locking: if routing gained a monitor
/// while waiting, the full union is released and re-acquired (the pattern in
/// `commands::monitor::lock_wallpaper_write_targets`), so the returned guards
/// cover the drawn runtime's every logical monitor and manual-generation
/// bumps made under them cannot race a sibling's scheduled draw. Returns the
/// locked ids together with the guards.
async fn lock_photo_action_monitors(
    host: Option<&WallpaperHost>,
    drawn_ids: &[String],
    candidate_ids: &[String],
) -> (Vec<String>, Vec<tokio::sync::OwnedMutexGuard<()>>) {
    let mut ids = manual_note_ids(host, drawn_ids, candidate_ids);
    loop {
        let guards = lock_monitor_applies(ids.iter().map(|s| s.as_str())).await;
        let refreshed = manual_note_ids(host, drawn_ids, candidate_ids);
        if refreshed.iter().all(|id| ids.contains(id)) {
            return (ids, guards);
        }
        // Union-grow, never shrink (mirroring
        // `lock_wallpaper_write_targets`): a monitor that entered the
        // routed set while waiting stays in the locked set even if a
        // later snapshot drops it, so a routing oscillation cannot make
        // the wait livelock or drop cover for it mid-acquisition. The
        // full union is released and re-acquired in sorted order above.
        for id in refreshed {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids.sort();
        ids.dedup();
        drop(guards);
    }
}

/// 3. `photo_rotate_next` (cloned or independent multi-monitor rotation).
#[tauri::command]
pub async fn photo_rotate_next(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
    monitor_id: Option<String>,
) -> Result<PhotoItem, String> {
    crate::commands::updater::ensure_not_updater_shutdown()?;
    if let Some(id) = &monitor_id {
        validate_monitor_id(id)?;
    }
    // Manual rotations bump their generation inside `rotate_photo_next` while it
    // still holds the monitors' apply locks (scheduler contract), so a waiting
    // cloned draw rechecks after acquiring the lock and sees the bump.
    rotate_photo_next(&app, &state, monitor_id.clone(), true).await
}

/// Whether the entry a rotation target actually draws holds a photo
/// runtime. The drawn entry is normally the routed (span-source) entry:
/// a `Photo` runtime there counts. When the routed entry is *entryless*
/// or present-but-`None`-active, the span source has nothing
/// span-eligible of its own installed, so the display draws its own
/// entry instead — an own `Photo` runtime then counts exactly like a
/// routed one (treating a present-but-`None` routed entry as not drawn-own
/// refused an explicit playlist rotation on a secondary drawing its own
/// photo under a `None`-active span source).
fn photo_runtime_on_drawn_entry(
    routed_entry: Option<&crate::host::MonitorRuntime>,
    own_entry: Option<&crate::host::MonitorRuntime>,
    routed_is_other: bool,
) -> bool {
    if routed_entry.is_some_and(|rt| matches!(rt.active, crate::host::ActiveRuntime::Photo { .. }))
    {
        return true;
    }
    let routed_missing_or_none = match routed_entry {
        None => true,
        Some(rt) => matches!(rt.active, crate::host::ActiveRuntime::None),
    };
    routed_is_other
        && routed_missing_or_none
        && own_entry.is_some_and(|rt| matches!(rt.active, crate::host::ActiveRuntime::Photo { .. }))
}

/// Body of [`photo_rotate_next`], shared with the rotation scheduler (which must not reset its
/// own timers through [`crate::scheduler::note_manual_rotation`]).
pub(crate) async fn rotate_photo_next(
    app: &AppHandle,
    state: &PhotoServiceState,
    monitor_id: Option<String>,
    manual: bool,
) -> Result<PhotoItem, String> {
    // Register from entry, before the apply-lock wait below: the updater drain must
    // observe this apply even while it is still queued behind another apply (the
    // per-monitor guards in `rotate_photo_targets`/`show_prepared` only start once
    // the lock is ours and the show is imminent).
    let _photo_guard = PhotoApplyGuard::new();
    let live = live_monitor_orientations(app);
    let assigned = crate::db::monitor_sources(&state.db.lock())?;
    let targets = select_rotation_targets(&live, &assigned, monitor_id.as_deref());
    let host = app.try_state::<AppState>().map(|s| Arc::clone(&s.host));
    let candidate_ids: Vec<String> = live.iter().map(|(id, _)| id.clone()).collect();
    let preselect_ids: Vec<String> = targets.iter().map(|(id, _)| id.clone()).collect();
    // Acquire every target in stable order, including clone-mode draws — plus
    // each target's routed span source and every sibling sharing that source
    // (see `lock_photo_action_monitors`): the drawn photo runtime lives on the
    // routed entry, so locking only the targets would let a concurrent apply
    // to the span source (or a sibling's scheduled draw) land between the
    // source re-read below and the show. Re-read the source after waiting: a
    // queued photo command must not overwrite a Workshop apply.
    let (locked_ids, _apply) =
        lock_photo_action_monitors(host.as_deref(), &preselect_ids, &candidate_ids).await;
    // Re-read the portrait flags now that the apply locks are held: the
    // entry-time live list can be stale by a monitor rotation/reconnect
    // that displaced the lock wait, and the flags drive each target's
    // `required_orientation` below. A target no longer in the live list
    // keeps its entry-time flag here and is dropped by the post-lock
    // liveness recheck in the filter below.
    let live_after_locks = live_monitor_orientations(app);
    let targets: Vec<(String, bool)> = targets
        .into_iter()
        .map(|(id, portrait)| {
            let refreshed = live_after_locks
                .iter()
                .find(|(live_id, _)| live_id == &id)
                .map(|(_, p)| *p)
                .unwrap_or(portrait);
            (id, refreshed)
        })
        .collect();
    let current = crate::db::monitor_sources(&state.db.lock())?;
    let targets: Vec<(String, bool)> = targets
        .into_iter()
        .filter(|(id, _)| {
            let source = current.get(id).cloned().unwrap_or_default();
            let unchanged = assigned.get(id).cloned().unwrap_or_default() == source;
            // A target pinned to its own Web/Video/Application runtime draws
            // that runtime on its own display, whatever the span source is
            // showing: check the target first. Without this, an explicit
            // playlist rotation would pass on the routed entry's photo runtime
            // and clobber the span source while the pinned display never
            // changes.
            let target_pinned = host.as_ref().is_some_and(|h| {
                h.monitor(id)
                    .is_some_and(|rt| crate::desktop_host::span_unsupported(&rt.active))
            });
            // In span mode the drawn photo runtime lives on the routed span-source
            // entry, not the target's own: check there (a target entry that never
            // held a photo would wrongly refuse a playlist rotation the span source
            // is already serving photos for, and vice versa).
            let photo_runtime = host.as_ref().is_some_and(|h| {
                let routed = h.route_apply(id, true);
                let routed_entry = h.monitor(&routed);
                let own_entry = h.monitor(id);
                // Entryless (or present-but-`None`-active) span source: the
                // routed entry has nothing span-eligible installed while
                // this secondary display still draws its own photo runtime.
                // The secondary's own Photo runtime then proves photos are
                // showing here, exactly like a routed Photo entry would
                // (see `photo_runtime_on_drawn_entry`).
                photo_runtime_on_drawn_entry(
                    routed_entry.as_ref(),
                    own_entry.as_ref(),
                    routed != *id,
                )
            });
            // Post-lock liveness recheck: a target that was live at entry
            // but disconnected while waiting for the apply locks must not
            // rotate on its stale host/DB state (the checks below can all
            // pass on entries left behind by the disconnect). Targets
            // that were never in the entry live list (explicit id, or the
            // no-live fallback rows) keep the entry-time behaviour.
            let was_live = live.iter().any(|(live_id, _)| live_id == id);
            let still_live = !was_live || live_after_locks.iter().any(|(live_id, _)| live_id == id);
            still_live
                && unchanged
                && !target_pinned
                && photo_rotation_allowed(&source, monitor_id.is_some(), photo_runtime)
        })
        .collect();
    // The entry-time live list (`live`, captured before the apply-lock
    // wait) travels with the targets: the post-decode recheck derives
    // `was_live` from it, so a display that disconnected while this
    // rotation waited on its locks still counts as having been live
    // (and is then refused by the recheck), instead of reading as
    // never-live from a post-wait capture.
    let (result, applied_ids) = rotate_photo_targets(app, state, targets, false, live, None).await;
    // Manual bump under the still-held apply locks (see `note_manual_rotation`):
    // a scheduler cloned draw waiting on these locks rechecks the generation
    // only after acquiring them, so it observes this bump and stands down. The
    // bump covers every monitor sharing a drawn runtime — the *applied*
    // monitors, their routed span sources, and siblings routed to the same
    // source — restricted to the monitors locked above for the
    // entry-time set (bumping a monitor whose lock neither we nor the
    // settle-time joiner acquisition below holds would race its draw's
    // generation recheck). It runs for the applied monitors even when
    // the rotation as a whole failed (partial failure): those monitors
    // did rotate manually, so their timers/generations must say so;
    // monitors that applied nothing are not bumped.
    if manual && !applied_ids.is_empty() {
        // Re-derive the note set at settle time from the CURRENT live
        // monitors: a hot-plug joiner that connected (sharing the
        // drawn spanned runtime) while this rotation ran is not in
        // the entry-time `candidate_ids`/`locked_ids`, but its
        // scheduler restore/plan must still be superseded by this
        // manual rotation — without the note it would redraw over
        // the manual photo. Joiners' apply locks are taken here
        // (bounded wait, mirroring the routed-lock acquisition in
        // `rotate_photo_for_locked_monitor`: holding the entry locks
        // while acquiring another monitor's lock out of sorted order
        // could deadlock against a sorted multi-lock acquisition, so
        // a timeout notes without the lock rather than parking —
        // the generation bump still supersedes its stamped plans).
        let settle_candidates: Vec<String> = live_monitor_orientations(app)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let settle_ids = manual_note_ids(host.as_deref(), &applied_ids, &settle_candidates);
        let mut _joiner_guards: Vec<tokio::sync::OwnedMutexGuard<()>> = Vec::new();
        for id in &settle_ids {
            if locked_ids.contains(id) {
                continue;
            }
            match tokio::time::timeout(
                std::time::Duration::from_secs(30),
                crate::commands::monitor::lock_monitor_apply(id),
            )
            .await
            {
                Ok(guard) => _joiner_guards.push(guard),
                Err(_) => {
                    tracing::warn!(
                        "photo rotation: display {id} joined during the rotation and \
                         stayed busy; noting its manual rotation without its apply lock"
                    );
                }
            }
        }
        for id in &settle_ids {
            crate::scheduler::note_manual_rotation(Some(id), false);
        }
    }
    result
}

/// Only called by `show_photo` while its caller holds this monitor's apply lock.
/// Also locks the monitor's routed span source (when it is a different
/// entry): the drawn runtime lives there in span mode, so a concurrent apply
/// to the source must not land between this draw's re-reads and its show.
/// The target lock itself is *not* re-acquired (the caller holds it; the
/// apply mutexes are non-reentrant) — only the routed entry is taken, after
/// the target, under a bounded wait: an unbounded wait could deadlock
/// against `lock_photo_action_monitors`' sorted-order acquisition when the
/// routed id sorts before the target, so a timeout refuses the draw instead
/// of parking forever. Routing is re-read after locking; if it moved, the
/// guard is dropped and the new routed entry is locked instead.
pub(crate) async fn rotate_photo_for_locked_monitor(
    app: &AppHandle,
    state: &PhotoServiceState,
    monitor_id: &str,
    mix_favorites: bool,
) -> Result<PhotoItem, String> {
    // Register from entry, before the routed-entry lock wait below (up to
    // ~120s across attempts): the updater drain must observe this apply
    // while it is still queued, exactly like `rotate_photo_next` and
    // `photo_apply_favorite`. Callers holding the target's apply lock (the
    // scheduler) create no guard of their own, so without this the drain
    // could see quiescence and begin teardown while this draw is queued.
    let _photo_guard = PhotoApplyGuard::new();
    // Entry-time live snapshot, captured BEFORE the routed-entry lock
    // wait below (which can park for up to ~120s across attempts): the
    // post-decode liveness recheck in `rotate_photo_targets` derives
    // `was_live` from this (like `rotate_photo_next`'s entry snapshot),
    // so a display that disconnects during the lock wait counts as
    // was-live-then-disconnected and is refused there — capturing the
    // list only after the wait would read it as never-live and show
    // the photo on a ghost entry.
    let entry_live = live_monitor_orientations(app);
    let host = app.try_state::<AppState>().map(|s| Arc::clone(&s.host));
    let mut _routed_apply: Option<tokio::sync::OwnedMutexGuard<()>> = None;
    let mut settled_routed: Option<String> = None;
    if let Some(host) = host.as_ref() {
        let mut settled = false;
        for _attempt in 0..4 {
            let routed = host.route_apply(monitor_id, true);
            if routed == monitor_id {
                settled_routed = Some(routed);
                settled = true;
                break;
            }
            match tokio::time::timeout(
                std::time::Duration::from_secs(30),
                crate::commands::monitor::lock_monitor_apply(&routed),
            )
            .await
            {
                Ok(guard) => {
                    if host.route_apply(monitor_id, true) == routed {
                        _routed_apply = Some(guard);
                        settled_routed = Some(routed);
                        settled = true;
                        break;
                    }
                    // Routing moved while waiting: drop and lock the new entry.
                }
                Err(_) => {
                    return Err(format!(
                        "display {routed} stayed busy; photo rotation for {monitor_id} skipped"
                    ));
                }
            }
        }
        if !settled {
            return Err(format!(
                "photo routing for {monitor_id} kept changing; rotation skipped"
            ));
        }
        // Pinned guard (mirroring the target filter in `rotate_photo_next`):
        // when this monitor keeps its own per-display Web/Application
        // runtime and the draw would land on a *different* routed span
        // entry, rotating here would clobber the span source's runtime
        // while this display keeps showing its pinned wallpaper — refuse
        // instead. When routing lands on this monitor itself (no span, or
        // the source is pinned/ineligible), the draw replaces its own
        // runtime, which is exactly what an explicit apply asks for, so it
        // proceeds.
        let routed = settled_routed.as_deref().unwrap_or(monitor_id);
        if routed != monitor_id
            && host
                .monitor(monitor_id)
                .is_some_and(|rt| crate::desktop_host::span_unsupported(&rt.active))
        {
            return Err(format!(
                "display {monitor_id} is showing a Web, video or application wallpaper; \
                 photo rotation would land on the span source instead"
            ));
        }
    }
    let live = live_monitor_orientations(app);
    let targets = select_rotation_targets(&live, &HashMap::new(), Some(monitor_id));
    // Hand the settled routed entry to the rotation: each group
    // rechecks its grouping-time routed entry against it, so a
    // routing change between settling (under `_routed_apply`) and
    // grouping refuses the draw instead of landing it on the new
    // routed entry, whose lock this caller never took.
    let expected_routed = settled_routed.map(|routed| (monitor_id.to_string(), routed));
    let (result, _applied_ids) = rotate_photo_targets(
        app,
        state,
        targets,
        mix_favorites,
        entry_live,
        expected_routed,
    )
    .await;
    result
}

/// Whether a cached row still matches `filter`, mirroring the SQL `filter_clause`
/// (featured / orientation / normalized album slugs). Used to re-validate a picked photo
/// after the decode window against the *current* filter.
fn cached_row_matches_filter(row: &CachedPhotoRow, filter: &PhotoFilter) -> bool {
    if filter.matches_nothing() {
        return false;
    }
    if filter.featured_only && !row.featured {
        return false;
    }
    if let Some(required) = filter.orientation() {
        // Mirror `filter_clause`: zero/unknown dimensions are UNKNOWN
        // orientation — a row stored with `width = 0`/`height = 0`
        // carries a derived/default orientation that must not exclude
        // it from either orientation's queue.
        let unknown_dims = row.width == 0 || row.height == 0;
        if !unknown_dims && row.orientation != required.as_str() {
            return false;
        }
    }
    if !filter.album_slugs.is_empty() {
        let Some(slug) = parse_album_slug(&row.album_slug) else {
            return false;
        };
        if !filter
            .album_slugs
            .iter()
            .filter_map(|s| parse_album_slug(s))
            .any(|s| s == slug)
        {
            return false;
        }
    }
    true
}

fn photo_rotation_allowed(source: &WallpaperSource, explicit: bool, photo_runtime: bool) -> bool {
    matches!(source, WallpaperSource::PhotoApi)
        || (explicit && photo_runtime && matches!(source, WallpaperSource::Playlist { .. }))
}

/// Rotates every target monitor, collecting per-monitor outcomes instead of
/// aborting on the first failure: a monitor whose pick/decode/show fails
/// records the first such error and the remaining monitors still rotate,
/// the status emit and refill below still run, and the caller learns both
/// the overall result and exactly which monitors applied (for manual-bump
/// coverage on a partial failure). The overall result is `Ok` when at
/// least one monitor applied (mirroring the post-show recording-error
/// pattern), else the first collected failure (or the no-photo message).
/// Reloads the skip-mismatched-orientation setting (default `true` when
/// unset): rotation reloads it at pick time, after decode, and again at
/// revalidation — like the featured filter — so a settings edit landing
/// during a refill/decode await is honored instead of the group-entry
/// snapshot carrying stale.
fn reload_skip_mismatched_setting(state: &PhotoServiceState) -> Result<bool, String> {
    let conn = state.db.lock();
    Ok(get_setting(&conn, SETTING_SKIP_MISMATCHED_ORIENTATION)
        .map_err(e)?
        .unwrap_or(true))
}

async fn rotate_photo_targets(
    app: &AppHandle,
    state: &PhotoServiceState,
    target_monitors: Vec<(String, bool)>,
    mix_favorites: bool,
    entry_live: Vec<(String, bool)>,
    // `(monitor, settled routed entry)` for the single-monitor locked
    // path (`rotate_photo_for_locked_monitor`): the caller settled
    // routing under that entry's apply lock, so a group whose
    // grouping-time routed entry differs must be refused below
    // rather than drawn onto an entry nobody locked.
    expected_routed: Option<(String, String)>,
) -> (Result<PhotoItem, String>, Vec<String>) {
    if target_monitors.is_empty() {
        return (
            Err("No monitor is showing the Photos API source".into()),
            Vec::new(),
        );
    }
    // Entry-time live list, supplied by the caller and captured at its
    // entry — before any lock wait, refill or decode await the caller
    // already went through: the post-decode liveness recheck below
    // derives `was_live` from this (like `rotate_photo_next`'s
    // entry-time fallback), NOT from `target_monitors` membership —
    // every carrier is a target by construction, so membership there
    // is always true and a target that was never live at entry
    // (explicit-id / no-live fallback rows) would wrongly count as
    // disconnected when it is simply absent from the post-decode live
    // list too. Capturing it here instead would miss a disconnect
    // that landed during the caller's routed-lock wait.
    let (_, _entry_filter, _entry_max_cache_bytes, mut displayed_ids) =
        match state.load_active_filter(None) {
            Ok(loaded) => loaded,
            Err(err) => return (Err(err), Vec::new()),
        };
    let host = app.try_state::<AppState>().map(|s| Arc::clone(&s.host));
    // Every display draws its own photo; "span" is a presentation mode handled by the renderer
    // (the source display's runtime is stretched), so there is no clone branch here.
    // Filter/limit/skip-mismatched are (re)loaded per group at the top of
    // the loop below (before any use), so the entry-time values are not
    // carried across groups.
    let mut base_filter: PhotoFilter;
    let mut max_cache_bytes: u64;
    let mut skip_mismatched: bool;
    let mut last_applied_item: Option<PhotoItem> = None;
    let mut applied_monitors: Vec<String> = Vec::new();
    let mut refill_needed = false;
    // First per-monitor failure (pick, candidate, show, or post-show
    // recording — see the sites below), collected instead of aborting the
    // rotation: reported only when nothing applied.
    let mut first_recording_error: Option<String> = None;

    // Group targets by their routed entry and draw once per routed entry:
    // span siblings share one drawn runtime on the routed source, so
    // drawing per target would decode/refill repeatedly and let the last
    // sibling's photo silently overwrite the earlier ones on the source
    // (each still recorded as applied). The first target per routed entry
    // (in caller order) carries the draw; sibling logical monitors sharing
    // the runtime are covered by the callers' manual-note expansion. A
    // target pinned to its own per-display runtime whose draw would land
    // on a different routed entry is skipped (same guard as in
    // `rotate_photo_for_locked_monitor`/`rotate_photo_next`): the draw
    // would clobber the span source while the pinned display never changes.
    // `(carrier monitor, carrier portrait?, routed entry)`. Members are
    // grouped per routed entry first, skipping pinned targets *without*
    // consuming the group's slot: a pinned first sibling must not block a
    // drawable sibling sharing the same routed runtime from carrying the
    // draw. The carrier is the routed entry's own monitor when it is among
    // the drawable members (its orientation is the shared runtime's need),
    // otherwise the first drawable member — never simply the first target
    // in caller order, whose portrait flag would drive
    // `required_orientation` when orientation skipping is on.
    let mut grouped_targets: Vec<(String, bool, String)> = Vec::new();
    let mut groups: Vec<(String, Vec<(String, bool)>)> = Vec::new();
    for (mid, is_portrait) in &target_monitors {
        let routed = host
            .as_ref()
            .map(|h| h.route_apply(mid, true))
            .unwrap_or_else(|| mid.clone());
        // Pin-check covers the target's own runtime AND, when the
        // routed entry is itself in this locked target set, that
        // entry's runtime: a sibling routed onto a pinned span source
        // that is part of this rotation would otherwise draw through
        // the group (carrier = the routed entry) and clobber the
        // source's pinned Web/video/application runtime.
        let routed_in_locked_set = target_monitors.iter().any(|(id, _)| id == &routed);
        let pinned_elsewhere = routed != *mid
            && host.as_ref().is_some_and(|h| {
                h.monitor(mid)
                    .is_some_and(|rt| crate::desktop_host::span_unsupported(&rt.active))
                    || (routed_in_locked_set
                        && h.monitor(&routed)
                            .is_some_and(|rt| crate::desktop_host::span_unsupported(&rt.active)))
            });
        if pinned_elsewhere {
            if first_recording_error.is_none() {
                first_recording_error = Some(format!(
                    "display {mid} is showing a Web, video or application wallpaper; \
                     photo rotation would land on the span source instead"
                ));
            }
            continue;
        }
        if let Some((_, members)) = groups.iter_mut().find(|(r, _)| r == &routed) {
            members.push((mid.clone(), *is_portrait));
        } else {
            groups.push((routed, vec![(mid.clone(), *is_portrait)]));
        }
    }
    for (routed, members) in &groups {
        let carrier = members
            .iter()
            .find(|(mid, _)| mid == routed)
            .unwrap_or(&members[0]);
        grouped_targets.push((carrier.0.clone(), carrier.1, routed.clone()));
    }

    for (mid, is_portrait, group_routed) in &grouped_targets {
        // Settled-vs-group routing recheck (single-monitor locked
        // path): the caller settled routing under the settled routed
        // entry's apply lock, but grouping re-derived routing here —
        // if it moved since settling, this group's draw would land
        // on the new routed entry, whose lock was never taken.
        // Refuse this group (collected like the other per-monitor
        // failures) instead of drawing unlocked.
        if let Some((expected_monitor, settled_routed)) = &expected_routed {
            if expected_monitor == mid && settled_routed != group_routed {
                let err = format!(
                    "photo routing for {mid} changed from {settled_routed} to \
                     {group_routed} before rotation; rotation skipped"
                );
                tracing::warn!("photo rotation for {mid}: {err}");
                if first_recording_error.is_none() {
                    first_recording_error = Some(err);
                }
                continue;
            }
        }
        // Register this monitor's whole refill/decode/show span as an in-flight photo
        // apply and bump the host epoch, so the updater drain observes the apply even
        // while it awaits a refill/decode that installs nothing yet.
        let _photo_guard = PhotoApplyGuard::new();
        if let Some(host) = host.as_ref() {
            host.wake();
        }
        // Reload filter/limit/skip-mismatched/displayed set per group:
        // earlier groups' refill/decode awaits can span a settings edit,
        // and carrying the entry-time snapshot across every group would
        // refill/pick/evict later monitors with a stale filter and limit
        // (the in-loop reload below only re-read at pick time, after the
        // refill had already downloaded for the stale filter).
        match state.load_active_filter(None) {
            Ok((_, fresh_filter, fresh_max_cache_bytes, fresh_displayed)) => {
                base_filter = fresh_filter;
                base_filter.image_width = Some(photo_width_for_displays(app, state));
                max_cache_bytes = fresh_max_cache_bytes;
                for id in fresh_displayed {
                    if !displayed_ids.contains(&id) {
                        displayed_ids.push(id);
                    }
                }
                let conn = state.db.lock();
                match get_setting(&conn, SETTING_SKIP_MISMATCHED_ORIENTATION).map_err(e) {
                    Ok(setting) => skip_mismatched = setting.unwrap_or(true),
                    Err(err) => {
                        tracing::warn!(
                            "photo rotation for {mid} failed to reload skip-mismatched: {err}"
                        );
                        if first_recording_error.is_none() {
                            first_recording_error = Some(err);
                        }
                        continue;
                    }
                }
            }
            Err(err) => {
                tracing::warn!("photo rotation for {mid} failed to reload its filter: {err}");
                if first_recording_error.is_none() {
                    first_recording_error = Some(err);
                }
                continue;
            }
        }
        // Refresh the carrier's portrait flag at group entry (like the
        // filter/limit reload above): earlier groups' awaits can span a
        // monitor rotation/resize, and the entry-time snapshot would
        // otherwise drive this group's required orientation AND its
        // refill downloads with the stale flag. (The pick-time refresh
        // below still re-reads after the refill await.)
        let group_is_portrait = live_monitor_orientations(app)
            .iter()
            .find(|(live_id, _)| live_id == mid)
            .map(|(_, portrait)| *portrait)
            .unwrap_or(*is_portrait);
        base_filter.required_orientation =
            skip_mismatched.then(|| display_orientation(group_is_portrait).as_str().into());

        // Keep the API queue first for manual Next and occasionally mix in a favorite
        // for automatic rotation. A low queue still triggers a background refill.
        let prefer_favorite = mix_favorites && rand::random::<u8>() < 64;
        // Downloads happen first, without the rotation lock: a slow refill for one display must
        // not hold up Next on another that has photos ready.
        refill_for_rotation(
            app,
            state,
            mid.as_str(),
            group_is_portrait,
            &base_filter,
            max_cache_bytes,
            &displayed_ids,
            prefer_favorite,
        )
        .await;
        // Pick, decode and record under the lock, reading what other displays show now.
        // Reload the *filter* here too, not just the on-screen ids: it may have changed
        // during the refill await above, and picking with the stale pre-refill filter
        // would show photos the user just filtered out.
        let _rotating = state.rotation_mutex.lock().await;
        let (_, mut active_filter, _, on_screen) = match state.load_active_filter(None) {
            Ok(loaded) => loaded,
            Err(err) => {
                tracing::warn!("photo rotation for {mid} failed to load its filter: {err}");
                if first_recording_error.is_none() {
                    first_recording_error = Some(err);
                }
                continue;
            }
        };
        active_filter.image_width = base_filter.image_width;
        active_filter.required_orientation = base_filter.required_orientation.clone();
        // Reload skip-mismatched at pick time (like the filter above):
        // a settings edit during the refill await must be honored here,
        // not just the group-entry snapshot. On a reload failure keep
        // the last value and surface the error instead of aborting.
        match reload_skip_mismatched_setting(state) {
            Ok(fresh) => skip_mismatched = fresh,
            Err(err) => {
                tracing::warn!(
                    "photo rotation for {mid} failed to reload skip-mismatched at pick: {err}"
                );
                if first_recording_error.is_none() {
                    first_recording_error = Some(err);
                }
            }
        }
        // Re-read the carrier's orientation after the refill await: a
        // monitor rotation during the refill would otherwise pick with
        // the stale pre-refill `required_orientation` above.
        if skip_mismatched {
            let portrait_now = live_monitor_orientations(app)
                .iter()
                .find(|(live_id, _)| live_id == mid)
                .map(|(_, portrait)| *portrait)
                .unwrap_or(*is_portrait);
            active_filter.required_orientation =
                Some(display_orientation(portrait_now).as_str().into());
        } else {
            active_filter.required_orientation = None;
        }
        for id in on_screen {
            if !displayed_ids.contains(&id) {
                displayed_ids.push(id);
            }
        }
        let mut item =
            match pick_for_rotation(state, &active_filter, &displayed_ids, prefer_favorite) {
                Ok(item) => item,
                Err(err) => {
                    tracing::warn!("photo rotation for {mid} failed to pick a photo: {err}");
                    if first_recording_error.is_none() {
                        first_recording_error = Some(err);
                    }
                    continue;
                }
            };

        let mut attempts = 0;
        while let Some(chosen) = item.take() {
            let decoded = match prepare_photo(host.as_ref(), &chosen).await {
                Ok(decoded) => decoded,
                Err(err) => {
                    // Not recorded as shown: the desktop never displayed it. Evicted so the
                    // next rotation does not pick it again.
                    tracing::warn!("{err}; skipping for {mid}");
                    drop_undecodable_photo(state, &chosen).await;
                    displayed_ids.push(chosen.id.clone());
                    attempts += 1;
                    if attempts < MAX_DECODE_ATTEMPTS {
                        // Reload the filter after the decode/drop awaits:
                        // a settings/filter edit landing during them must
                        // govern this replacement pick, not the stale
                        // pick-time filter (mirrors the pick-time reload).
                        match state.load_active_filter(None) {
                            Ok((_, fresh, _, fresh_displayed)) => {
                                active_filter = fresh;
                                active_filter.image_width =
                                    Some(photo_width_for_displays(app, state));
                                for id in fresh_displayed {
                                    if !displayed_ids.contains(&id) {
                                        displayed_ids.push(id);
                                    }
                                }
                                match reload_skip_mismatched_setting(state) {
                                    Ok(fresh_skip) => skip_mismatched = fresh_skip,
                                    Err(err) => {
                                        tracing::warn!(
                                            "photo rotation for {mid} failed to reload skip-mismatched for replacement: {err}"
                                        );
                                        if first_recording_error.is_none() {
                                            first_recording_error = Some(err);
                                        }
                                    }
                                }
                                if skip_mismatched {
                                    let portrait_now = live_monitor_orientations(app)
                                        .iter()
                                        .find(|(live_id, _)| live_id == mid)
                                        .map(|(_, portrait)| *portrait)
                                        .unwrap_or(*is_portrait);
                                    active_filter.required_orientation =
                                        Some(display_orientation(portrait_now).as_str().into());
                                } else {
                                    active_filter.required_orientation = None;
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "photo rotation for {mid} failed to reload its filter for replacement: {err}"
                                );
                                if first_recording_error.is_none() {
                                    first_recording_error = Some(err);
                                }
                                break;
                            }
                        }
                        item = match state.rotation_candidate(&active_filter, &displayed_ids, false)
                        {
                            Ok(candidate) => candidate,
                            Err(err) => {
                                if first_recording_error.is_none() {
                                    first_recording_error = Some(err);
                                }
                                break;
                            }
                        };
                    }
                    continue;
                }
            };
            // Reload skip-mismatched after the decode await too, then
            // re-read the carrier's orientation: a settings edit (or a
            // monitor rotation) during the decode must be reflected in
            // the revalidation filter below (which copies
            // `active_filter.required_orientation`), or a now-mismatched
            // (or now-allowed) photo would pass/fail the post-decode
            // eligibility check on a stale setting.
            match reload_skip_mismatched_setting(state) {
                Ok(fresh) => skip_mismatched = fresh,
                Err(err) => {
                    tracing::warn!(
                        "photo rotation for {mid} failed to reload skip-mismatched after decode: {err}"
                    );
                    if first_recording_error.is_none() {
                        first_recording_error = Some(err);
                    }
                }
            }
            if skip_mismatched {
                let portrait_now = live_monitor_orientations(app)
                    .iter()
                    .find(|(live_id, _)| live_id == mid)
                    .map(|(_, portrait)| *portrait)
                    .unwrap_or(*is_portrait);
                active_filter.required_orientation =
                    Some(display_orientation(portrait_now).as_str().into());
            } else {
                active_filter.required_orientation = None;
            }
            {
                // Revalidate after the decode window under ONE DB-lock scope: reload the
                // current filter from the same locked connection used for the eligibility
                // checks (blacklisted, evicted, assigned elsewhere), so the filter cannot
                // change between the reload and the checks. Nothing is committed here yet:
                // history/assignment are recorded only after the photo actually shows
                // (below), so a failed show never enters history.
                let eligible = {
                    let checked: Result<bool, String> = (|| {
                        let conn = state.db.lock();
                        let (_, mut post_filter, _) =
                            truongpaper_photo_api::load_active_filter(&conn, None).map_err(e)?;
                        post_filter.image_width = active_filter.image_width;
                        // Reload skip-mismatched at revalidation too, from
                        // this same locked connection: a settings edit
                        // landing after the post-decode reload above must
                        // still govern eligibility (and orientation is
                        // re-read live for the same reason).
                        let skip_now = get_setting(&conn, SETTING_SKIP_MISMATCHED_ORIENTATION)
                            .map_err(e)?
                            .unwrap_or(true);
                        post_filter.required_orientation = if skip_now {
                            let portrait_now = live_monitor_orientations(app)
                                .iter()
                                .find(|(live_id, _)| live_id == mid)
                                .map(|(_, portrait)| *portrait)
                                .unwrap_or(*is_portrait);
                            Some(display_orientation(portrait_now).as_str().into())
                        } else {
                            None
                        };
                        active_filter = post_filter;
                        let blacklisted: bool = conn
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM photos_blacklist WHERE photo_id = ?1)",
                                rusqlite::params![chosen.id],
                                |r| r.get(0),
                            )
                            .map_err(e)?;
                        Ok(get_cached_photo(&conn, &chosen.id)
                            .map_err(e)?
                            .is_some_and(|row| {
                                row.file_present && cached_row_matches_filter(&row, &active_filter)
                            })
                            && !blacklisted
                            && !current_photo_by_monitor(&conn, &state.app_data_dir)
                                .map_err(e)?
                                .values()
                                .flatten()
                                .any(|shown| shown.id == chosen.id))
                    })();
                    match checked {
                        Ok(eligible) => eligible,
                        Err(err) => {
                            // A revalidation DB failure reads as ineligible
                            // for this candidate (collected like the other
                            // per-monitor failures) instead of aborting the
                            // monitors that already applied.
                            tracing::warn!(
                                "photo {} could not be revalidated for {mid}: {err}",
                                chosen.id
                            );
                            if first_recording_error.is_none() {
                                first_recording_error = Some(err);
                            }
                            false
                        }
                    }
                };
                if !eligible {
                    tracing::warn!(
                        "{} became ineligible during decode; skipping for {mid}",
                        chosen.id
                    );
                    displayed_ids.push(chosen.id.clone());
                    attempts += 1;
                    if attempts < MAX_DECODE_ATTEMPTS {
                        item = match state.rotation_candidate(&active_filter, &displayed_ids, false)
                        {
                            Ok(candidate) => candidate,
                            Err(err) => {
                                if first_recording_error.is_none() {
                                    first_recording_error = Some(err);
                                }
                                break;
                            }
                        };
                    }
                    continue;
                }
            }
            // Recheck pinned/routed after the refill and decode awaits
            // (grouping ran before both): the user may have applied a
            // Web/video/application wallpaper to this display, or the span
            // routing may have changed, while the candidate decoded.
            // Showing now would land on the wrong runtime (or clobber a new
            // span source), so skip this monitor outright — the next
            // rotation regroups from the current routing.
            {
                let routed_now = host
                    .as_ref()
                    .map(|h| h.route_apply(mid, true))
                    .unwrap_or_else(|| mid.clone());
                let pinned_now = routed_now != *mid
                    && host.as_ref().is_some_and(|h| {
                        h.monitor(mid)
                            .is_some_and(|rt| crate::desktop_host::span_unsupported(&rt.active))
                    });
                // Monitor liveness, mirroring the favorite path: a display
                // live at rotation entry but disconnected during the
                // refill/decode must not show here — the install below
                // would resurrect a ghost entry (and count it shown).
                // A target never in the entry live list keeps entry-time
                // behaviour (`rotate_photo_next`'s fallback): `was_live`
                // comes from the entry-time live snapshot captured
                // above, not from target membership (always true for a
                // carrier, including never-live explicit/fallback
                // targets).
                let was_live = entry_live.iter().any(|(live_id, _)| live_id == mid);
                let disconnected = was_live
                    && !live_monitor_orientations(app)
                        .iter()
                        .any(|(live_id, _)| live_id == mid);
                if disconnected {
                    tracing::warn!(
                        "photo {} not shown on {mid}: the display disconnected during \
                         refill/decode; skipping until it reconnects",
                        chosen.id
                    );
                    if first_recording_error.is_none() {
                        first_recording_error = Some(format!(
                            "display {mid} disconnected while its photo was being prepared; \
                             photo rotation skipped it"
                        ));
                    }
                    displayed_ids.push(chosen.id.clone());
                    break;
                }
                if pinned_now || routed_now != *group_routed {
                    tracing::warn!(
                        "photo {} not shown on {mid}: its routing changed during \
                         refill/decode (routed {group_routed} -> {routed_now}); \
                         skipping until the next rotation regroups",
                        chosen.id
                    );
                    if first_recording_error.is_none() {
                        first_recording_error = Some(format!(
                            "display {mid} changed while its photo was being prepared; \
                             photo rotation skipped it"
                        ));
                    }
                    displayed_ids.push(chosen.id.clone());
                    break;
                }
            }
            // Show first; only a successful show is recorded as shown (history rule).
            // Capture the runtime being replaced so a post-show ineligibility verdict
            // can undo this show instead of leaving the photo on screen unrecorded.
            let previous_runtime = routed_previous_runtime(app, mid);
            let chosen_path = PathBuf::from(&chosen.file_path);
            if let Err(err) = state.show_prepared(app, mid, &chosen, decoded) {
                // Show failure on this monitor: collect it and move on to
                // the remaining monitors (status emit, refill and the
                // caller's manual bump for the monitors that did apply
                // still run) instead of aborting the whole rotation.
                tracing::warn!("photo {} failed to show on {mid}: {err}", chosen.id);
                if first_recording_error.is_none() {
                    first_recording_error = Some(err);
                }
                displayed_ids.push(chosen.id.clone());
                break;
            }
            let post_show: Result<bool, String> = (|| {
                // Record under one lock, re-checking eligibility at commit time (the show
                // took time): a photo blacklisted/evicted/filtered out — or assigned to
                // another display — meanwhile is not marked shown or assigned.
                let mut conn = state.db.lock();
                let (_, mut now_filter, _) =
                    truongpaper_photo_api::load_active_filter(&conn, None).map_err(e)?;
                now_filter.image_width = active_filter.image_width;
                // Reload skip-mismatched at commit too, from this same
                // locked connection (mirroring the post-decode
                // revalidation above): a settings edit landing during
                // the show must govern the recording eligibility, not
                // the stale pre-show `required_orientation` copy.
                let skip_now = get_setting(&conn, SETTING_SKIP_MISMATCHED_ORIENTATION)
                    .map_err(e)?
                    .unwrap_or(true);
                now_filter.required_orientation = if skip_now {
                    let portrait_now = live_monitor_orientations(app)
                        .iter()
                        .find(|(live_id, _)| live_id == mid)
                        .map(|(_, portrait)| *portrait)
                        .unwrap_or(*is_portrait);
                    Some(display_orientation(portrait_now).as_str().into())
                } else {
                    None
                };
                let blacklisted: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM photos_blacklist WHERE photo_id = ?1)",
                        rusqlite::params![chosen.id],
                        |r| r.get(0),
                    )
                    .map_err(e)?;
                let assigned_elsewhere = photo_assigned_elsewhere(&conn, &chosen.id, mid)?;
                let still_eligible = !blacklisted
                    && !assigned_elsewhere
                    && get_cached_photo(&conn, &chosen.id)
                        .map_err(e)?
                        .is_some_and(|row| {
                            row.file_present && cached_row_matches_filter(&row, &now_filter)
                        });
                if still_eligible {
                    // Assign + mark shown in ONE transaction (mirroring the favorite
                    // path): separate autocommit statements could land the assignment
                    // and then fail the history mark (or vice versa), leaving the
                    // photo assigned-but-never-shown (or shown-but-unassigned) while
                    // the error arm unshows it. The transaction makes both land
                    // together or neither.
                    let tx = conn.transaction().map_err(e)?;
                    assign_photo_to_monitor(&tx, mid, &chosen.id).map_err(e)?;
                    mark_photo_shown_in_transaction(&tx, &chosen.id).map_err(e)?;
                    tx.commit().map_err(e)?;
                }
                Ok(still_eligible)
            })();
            let still_eligible = match post_show {
                Ok(still_eligible) => still_eligible,
                Err(err) => {
                    // Post-show DB failure: unified with the ineligible path — unshow
                    // what was just installed instead of leaving the photo on screen
                    // unrecorded. Collect the failure and move on to the remaining
                    // monitors instead of returning here: an early `return` discarded
                    // photos already applied to earlier monitors and skipped the
                    // status emit, refill and timer reset below.
                    tracing::warn!(
                        "photo {} shown but recording failed on {mid}: {err}; unshowing it",
                        chosen.id
                    );
                    unshow_photo(
                        app,
                        mid,
                        previous_runtime.as_ref(),
                        &chosen_path,
                        state.transition_used(),
                    );
                    if first_recording_error.is_none() {
                        first_recording_error = Some(err);
                    }
                    displayed_ids.push(chosen.id.clone());
                    break;
                }
            };
            if !still_eligible {
                // Not recorded — and not left on screen either: undo the show (restoring
                // the previous photo where possible) and try the next candidate, so this
                // rotation neither displays nor reports an ineligible photo as applied.
                tracing::warn!(
                    "photo {} became ineligible after showing; unshowing it on {mid}",
                    chosen.id
                );
                unshow_photo(
                    app,
                    mid,
                    previous_runtime.as_ref(),
                    &chosen_path,
                    state.transition_used(),
                );
                displayed_ids.push(chosen.id.clone());
                attempts += 1;
                if attempts < MAX_DECODE_ATTEMPTS {
                    // Reload the filter after the show/unshow awaits: a
                    // settings/filter edit landing during them must
                    // govern this replacement pick, not the stale
                    // pick-time filter (mirrors the pick-time reload).
                    match state.load_active_filter(None) {
                        Ok((_, fresh, _, fresh_displayed)) => {
                            active_filter = fresh;
                            active_filter.image_width = Some(photo_width_for_displays(app, state));
                            for id in fresh_displayed {
                                if !displayed_ids.contains(&id) {
                                    displayed_ids.push(id);
                                }
                            }
                            match reload_skip_mismatched_setting(state) {
                                Ok(fresh_skip) => skip_mismatched = fresh_skip,
                                Err(err) => {
                                    tracing::warn!(
                                        "photo rotation for {mid} failed to reload skip-mismatched for replacement: {err}"
                                    );
                                    if first_recording_error.is_none() {
                                        first_recording_error = Some(err);
                                    }
                                }
                            }
                            if skip_mismatched {
                                let portrait_now = live_monitor_orientations(app)
                                    .iter()
                                    .find(|(live_id, _)| live_id == mid)
                                    .map(|(_, portrait)| *portrait)
                                    .unwrap_or(*is_portrait);
                                active_filter.required_orientation =
                                    Some(display_orientation(portrait_now).as_str().into());
                            } else {
                                active_filter.required_orientation = None;
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                "photo rotation for {mid} failed to reload its filter for replacement: {err}"
                            );
                            if first_recording_error.is_none() {
                                first_recording_error = Some(err);
                            }
                            break;
                        }
                    }
                    item = match state.rotation_candidate(&active_filter, &displayed_ids, false) {
                        Ok(candidate) => candidate,
                        Err(err) => {
                            if first_recording_error.is_none() {
                                first_recording_error = Some(err);
                            }
                            break;
                        }
                    };
                }
                continue;
            }
            displayed_ids.push(chosen.id.clone());
            applied_monitors.push(mid.clone());
            last_applied_item = Some(chosen);
        }
        refill_needed |= needs_deck_refill(
            &state.db.lock(),
            &state.app_data_dir,
            &active_filter,
            &displayed_ids,
            QUEUE_REFILL_THRESHOLD,
            QUEUE_TARGET_UNUSED,
        )
        .unwrap_or(false);
    }

    state.emit_status(app);
    if refill_needed {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Some(state) = app.try_state::<PhotoServiceState>() {
                if let Err(err) = trigger_refill(&app, &state, false, false).await {
                    log_trigger_refill_error(&err);
                }
            }
        });
    }

    let result = match last_applied_item {
        Some(item) => Ok(item),
        None => Err(first_recording_error.unwrap_or_else(no_other_photo_ready)),
    };
    (result, applied_monitors)
}

fn no_other_photo_ready() -> String {
    "No photo for this display yet. Try another photo source.".into()
}

/// Unseen photos first; a photo shown before only when a refill attempt
/// ([`refill_for_rotation`]) found no unseen one (offline, daily limit, or auto-reset off).
fn pick_for_rotation(
    state: &PhotoServiceState,
    filter: &PhotoFilter,
    displayed_ids: &[String],
    prefer_favorite: bool,
) -> Result<Option<PhotoItem>, String> {
    if let Some(item) = state.fresh_rotation_candidate(filter, displayed_ids, prefer_favorite)? {
        return Ok(Some(item));
    }
    state.rotation_candidate(filter, displayed_ids, prefer_favorite)
}

/// Downloads new photos when no unseen one is ready for `filter`. Errors are logged: rotation
/// then falls back to photos already on disk.
async fn refill_for_rotation(
    app: &AppHandle,
    state: &PhotoServiceState,
    monitor_id: &str,
    is_portrait: bool,
    filter: &PhotoFilter,
    // Entry-time limit snapshot: only a pre-lock hint now — the refill
    // itself re-reads filter/limits after the refill-mutex wait below.
    _entry_max_cache_bytes: u64,
    displayed_ids: &[String],
    prefer_favorite: bool,
) {
    // Counted as an in-flight photo apply (the updater drain must observe a refill
    // that downloads and installs nothing yet) and gated: this path calls
    // `state.refill` directly, bypassing `trigger_refill`'s updater gate, so it
    // needs its own — checked again after the refill-mutex wait below.
    let _photo_guard = PhotoApplyGuard::new();
    if crate::commands::updater::ensure_not_updater_shutdown().is_err() {
        return;
    }
    let fresh = |filter: &PhotoFilter, displayed: &[String]| {
        state
            .fresh_rotation_candidate(filter, displayed, prefer_favorite)
            .ok()
            .flatten()
            .is_some()
    };
    if fresh(filter, displayed_ids) {
        return;
    }
    // Offline only blocks refills until the (escalating) backoff runs out: otherwise a first
    // launch before the network is up would never download anything until "Retry now".
    let network_ok = !state.limiter.is_offline() || state.limiter.cooldown_remaining().is_none();
    let can_refill = network_ok
        && (state.download_budget(filter) > 0 || filter.auto_reset_history_on_exhaustion);
    if can_refill {
        let _refill = state.refill_mutex.lock().await;
        if crate::commands::updater::ensure_not_updater_shutdown().is_err() {
            return;
        }
        // Reload filter/limits/displayed AFTER the mutex wait: the wait
        // (and any refill ahead of us) can span a settings edit, and
        // refilling with the entry-time snapshot would download for a
        // filter the user just changed (budget/limit/displayed set
        // included). The caller's image width carries over, but the
        // skip-mismatched setting and the monitor's live orientation
        // are re-read here (mirroring the pick-time reload in
        // `rotate_photo_targets`): a settings edit or a monitor
        // rotation during the wait must not refill for the stale
        // entry orientation. Displayed ids union with the caller's set.
        let (effective_filter, effective_max_cache_bytes, effective_displayed) =
            match state.load_active_filter(None) {
                Ok((_, mut fresh_filter, fresh_max_cache_bytes, fresh_displayed)) => {
                    fresh_filter.image_width = filter.image_width.clone();
                    let skip_now = match reload_skip_mismatched_setting(state) {
                        Ok(fresh) => fresh,
                        Err(err) => {
                            tracing::warn!("photo refill failed to reload skip-mismatched: {err}");
                            filter.required_orientation.is_some()
                        }
                    };
                    fresh_filter.required_orientation = if skip_now {
                        let portrait_now = live_monitor_orientations(app)
                            .iter()
                            .find(|(live_id, _)| live_id == monitor_id)
                            .map(|(_, portrait)| *portrait)
                            .unwrap_or(is_portrait);
                        Some(display_orientation(portrait_now).as_str().into())
                    } else {
                        None
                    };
                    let mut displayed = displayed_ids.to_vec();
                    for id in fresh_displayed {
                        if !displayed.contains(&id) {
                            displayed.push(id);
                        }
                    }
                    (fresh_filter, fresh_max_cache_bytes, displayed)
                }
                Err(err) => {
                    tracing::warn!("photo refill failed to reload its filter: {err}");
                    return;
                }
            };
        if fresh(&effective_filter, &effective_displayed) {
            return;
        }
        // Re-check the refill gate against the reloaded filter/limiter
        // state: the pre-lock snapshot may have allowed a refill the
        // current budget no longer does (or vice versa — the pre-lock
        // gate already passed, so only the no-longer-allowed arm bites).
        let network_ok_now =
            !state.limiter.is_offline() || state.limiter.cooldown_remaining().is_none();
        let can_refill_now = network_ok_now
            && (state.download_budget(&effective_filter) > 0
                || effective_filter.auto_reset_history_on_exhaustion);
        if !can_refill_now {
            return;
        }
        if let Err(err) = state
            .refill(
                &effective_filter,
                effective_max_cache_bytes,
                &effective_displayed,
                false,
            )
            .await
        {
            tracing::warn!("photo refill failed: {err}");
        }
    }
}

/// Gives the host the caption of the photo about to be shown. Album titles that are not known
/// yet come from the public catalog, fetched once per run in the background.
pub(crate) fn set_host_caption(app: &AppHandle, state: &AppState, item: &PhotoItem) {
    // Nothing is drawn: skip the file read. Turning a caption on refreshes the photos on screen
    // ([`refresh_photo_captions`]).
    if !state.host.overlay_prefs().any() {
        return;
    }
    let path = PathBuf::from(&item.file_path);
    let known = crate::photo_caption::known_album_title(&state.db.lock(), &item.album_slug);
    let title_known = known.is_some();
    let photos_root = crate::data_dir::photos_root(&state.app_data_dir);
    let caption =
        crate::photo_caption::caption_for_in(&item.album_slug, known, &path, Some(&photos_root));
    state.host.set_photo_caption(path, caption);
    static CATALOG_FETCHED: AtomicBool = AtomicBool::new(false);
    if !title_known
        && !item.album_slug.is_empty()
        && state.host.overlay_prefs().album_anywhere()
        && !crate::commands::updater::updater_shutdown_requested()
        && !CATALOG_FETCHED.swap(true, Ordering::AcqRel)
    {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let Some(photo) = app.try_state::<PhotoServiceState>() else {
                return;
            };
            match photo.fetch_full_catalog_limited().await {
                Ok(albums) => remember_album_titles(&app, &albums),
                Err(err) => {
                    tracing::debug!("album titles unavailable: {err}");
                    // Do NOT reset `CATALOG_FETCHED` on error: that retried
                    // the full catalog (≤50 pages) on every subsequent show,
                    // ignoring the limiter cooldown the failed attempt just
                    // recorded. The cached failure stands for this run; the
                    // limited fetch itself also refuses during a cooldown.
                }
            }
        });
    }
}

/// Builds the captions of the photos on screen (after a caption setting was turned on).
pub(crate) fn refresh_photo_captions(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let current = {
        let conn = state.db.lock();
        current_photo_by_monitor(&conn, &state.app_data_dir).unwrap_or_default()
    };
    for item in current.into_values().flatten() {
        set_host_caption(app, &state, &item);
    }
}

/// Stores catalog titles and updates the captions already on screen.
fn remember_album_titles(app: &AppHandle, albums: &[PublicCatalogAlbum]) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    {
        let conn = state.db.lock();
        crate::photo_caption::store_album_titles(
            &conn,
            albums.iter().map(|a| (a.slug.as_str(), a.title.as_str())),
        );
    }
    let db = Arc::clone(&state.db);
    state
        .host
        .refresh_album_titles(|slug| crate::photo_caption::known_album_title(&db.lock(), slug));
    // Emit status so the frontend's `albumTitles` picks up the just-stored
    // titles now (both callers — the catalog fetch and the caption
    // background fetch — otherwise leave it slug-prettified until some
    // unrelated action emits a status).
    if let Some(photo) = app.try_state::<PhotoServiceState>() {
        photo.emit_status(app);
    }
}

/// 4. `photo_trigger_refill`
#[tauri::command]
pub async fn photo_trigger_refill(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
) -> Result<(), String> {
    // Asked for by the user: try again even where the last refill found nothing new.
    // Generation-bumping clear: an in-flight refill's quiet insert is
    // discarded on completion instead of resurrecting the entry (which
    // would quiet-suppress the second orientation pass — only the
    // first pass is forced).
    clear_quiet_filters(&state);
    trigger_refill(&app, &state, true, true).await
}

/// `photo_retry_now`: ends the offline / throttling backoff and refills right away.
#[tauri::command]
pub async fn photo_retry_now(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
) -> Result<(), String> {
    state.limiter.clear_backoff();
    clear_quiet_filters(&state);
    trigger_refill(&app, &state, true, true).await
}

/// Resets `is_refilling` on drop, so a panic/aborted refill task cannot leave the status
/// stuck on "refilling" — the manual store after the await was skipped on unwind.
struct RefillingGuard(Arc<AtomicBool>);

impl Drop for RefillingGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// Logs a background refill failure: hard errors (DB/refill) at warn,
/// the updater-shutdown refusal at debug (expected while hosts are
/// being torn down, not a failure). Callers that already succeeded
/// their own command (toggle album, filter change, …) must not
/// swallow a hard refill error silently behind their `Ok`.
fn log_trigger_refill_error(err: &str) {
    if crate::commands::updater::updater_shutdown_requested() {
        tracing::debug!("photo refill skipped during updater shutdown: {err}");
    } else {
        tracing::warn!("photo refill failed: {err}");
    }
}

/// Body of [`photo_trigger_refill`] (callable without a `State` guard).
/// `wait` = explicit user request: queue behind a running refill instead of silently
/// dropping the request (background callers coalesce with `try_lock`).
pub(crate) async fn trigger_refill(
    app: &AppHandle,
    state: &PhotoServiceState,
    force_deck_refresh: bool,
    wait: bool,
) -> Result<(), String> {
    // Counted from entry (before the refill-mutex wait): a refill installs nothing
    // until it finishes, so without this the updater drain's epoch-quiet check
    // cannot see a refill still downloading/showing empty displays.
    let _photo_guard = PhotoApplyGuard::new();
    // Updater install window: a refill (manual, retry-task or rotation-spawned) must
    // not download photos or show them on empty displays while hosts are torn down.
    // Gating here covers every caller, including the detached retry task.
    crate::commands::updater::ensure_not_updater_shutdown()?;
    let _guard = if wait {
        state.refill_mutex.lock().await
    } else {
        match state.refill_mutex.try_lock() {
            Ok(guard) => guard,
            Err(_) => return Ok(()),
        }
    };
    state.is_refilling.store(true, Ordering::Relaxed);
    let refilling_guard = RefillingGuard(Arc::clone(&state.is_refilling));
    state.emit_status(app);

    let res = async {
        // Reload the filter, cache limit, displayed set and orientation
        // need on *every* pass: a pass downloads for a while, and a
        // filter/limit edit (or a monitor rotation/reconnect, or the
        // skip-mismatched setting flipped) landing during the first
        // pass must govern the next one instead of the stale values
        // captured before the loop. The deck refresh still happens at
        // most once, on the first pass that actually refills.
        let mut first = true;
        // Exactly one unfiltered pass must run whenever the loop is in
        // (or flips to) no-orientation-filtering mode: tracking that
        // pass explicitly (instead of breaking on the second loop
        // iteration) covers the flip landing mid-loop — e.g.
        // skip-mismatched turned off during the landscape filtered
        // pass, where the portrait iteration then took the unfiltered
        // `break` without ever downloading unfiltered.
        let mut unfiltered_done = false;
        for portrait in [false, true] {
            // Per-iteration gate: the updater window can open during an earlier
            // orientation's refill (or the refill-mutex wait above), and later
            // passes must not keep downloading into it.
            crate::commands::updater::ensure_not_updater_shutdown()?;
            let (_, mut filter, max_cache_bytes, displayed_ids) = state.load_active_filter(None)?;
            filter.image_width = Some(photo_width_for_displays(app, state));
            if state.settings.lock().skip_mismatched_orientation {
                let live = live_monitor_orientations(app);
                let needed =
                    live.is_empty() && !portrait || live.iter().any(|(_, p)| *p == portrait);
                if !needed {
                    continue;
                }
                filter.required_orientation =
                    Some(display_orientation(portrait).as_str().to_string());
            } else {
                // No orientation filtering: exactly one unfiltered
                // pass across the whole loop, on whichever iteration
                // first observes the setting off.
                filter.required_orientation = None;
                if unfiltered_done {
                    break;
                }
                unfiltered_done = true;
            }
            // Refresh the shared filter deck at most once across portrait/landscape passes.
            state
                .refill(
                    &filter,
                    max_cache_bytes,
                    &displayed_ids,
                    force_deck_refresh && first,
                )
                .await
                .map_err(e)?;
            first = false;
        }
        // Flip-off during the FINAL (portrait) pass: the loop above already
        // ended, so no iteration ever observed `skip_mismatched` off and
        // the unfiltered pass never ran. If orientation filtering is off
        // now and no unfiltered pass ran, run exactly one here (filter,
        // limit and displayed set reloaded fresh, like every pass).
        if !unfiltered_done && !state.settings.lock().skip_mismatched_orientation {
            crate::commands::updater::ensure_not_updater_shutdown()?;
            let (_, mut filter, max_cache_bytes, displayed_ids) = state.load_active_filter(None)?;
            filter.image_width = Some(photo_width_for_displays(app, state));
            filter.required_orientation = None;
            state
                .refill(
                    &filter,
                    max_cache_bytes,
                    &displayed_ids,
                    force_deck_refresh && first,
                )
                .await
                .map_err(e)?;
            first = false;
        }
        let _ = first;
        Ok(())
    }
    .await;

    // Drop before emitting, so the emitted status already reports `is_refilling = false`
    // (on unwind the guard still resets the flag, just without an emit).
    drop(refilling_guard);
    state.emit_status(app);
    if res.is_ok() {
        show_photos_on_empty_displays(app);
    }
    res
}

/// Photo displays still without a photo (nothing on disk when they were applied).
fn empty_photo_displays(app: &AppHandle) -> Vec<String> {
    let Some(state) = app.try_state::<AppState>() else {
        return Vec::new();
    };
    state
        .host
        .monitors_snapshot()
        .into_iter()
        .filter(|(id, rt)| {
            // A playlist showing photos keeps its `Playlist` source after a clear to an
            // empty runtime (see `photo_blacklist_and_skip`), so matching only `PhotoApi`
            // would never refill those displays.
            let stranded_empty = matches!(
                rt.source,
                WallpaperSource::PhotoApi | WallpaperSource::Playlist { .. }
            ) && rt.active == crate::host::ActiveRuntime::Photo { path: None };
            if !stranded_empty {
                return false;
            }
            // Exclude stranded entries: a `Photo { None }` entry whose own
            // display no longer draws it, decided by *drawn* attribution
            // (`routed_entry_id`, from the installed runtimes) — not the
            // apply-time `route_apply`, which treats a missing/`None`
            // span source as eligible for an incoming runtime. When this
            // entry's display draws a different span-source entry, it
            // draws that runtime (another photo, or the source's own
            // empty runtime — listed under the source's id), so this
            // entry is stale leftovers that must not keep the empty retry
            // loop alive or attract a recovery note. A missing or
            // `None`-active span source has nothing span-eligible to
            // draw, so the display draws this entry on its own and it
            // stays listed (a `None`-active source previously excluded
            // it here: the retry loop stopped and no recovery note ever
            // named the blank display until the next rotation).
            state.host.routed_entry_id(id) == *id
        })
        .map(|(id, _)| id)
        .collect()
}

/// After photos were downloaded: displays left empty (first start offline, cache cleared)
/// show one now instead of at their next rotation, which could be half an hour away or never
/// with manual rotation.
fn show_photos_on_empty_displays(app: &AppHandle) {
    // `empty_photo_displays` reports *host-entry* ids: in span mode the empty
    // photo runtime lives on the routed span source's entry, so the entry id
    // is the span source, not the logical display(s) left empty. The scheduler
    // tracks logical monitors, so note one logical monitor per empty routed
    // entry — the first (in candidate order) whose drawn runtime is that
    // entry, whose own source shows photos, and which is not pinned to a
    // per-display window — never the routed entry id as if it were the
    // disconnected display, and never
    // every sibling sharing the entry (they share one drawn runtime, so one
    // recovery note/draw covers them). An unrouted empty entry is its own
    // logical monitor, so it is noted as itself through the same mapping.
    let empty_entries = empty_photo_displays(app);
    if empty_entries.is_empty() {
        return;
    }
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let mut candidates: Vec<String> = live_monitor_orientations(app)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    for (id, _) in state.host.monitors_snapshot() {
        if !candidates.contains(&id) {
            candidates.push(id);
        }
    }
    // The candidate's *own* source decides whether it may be noted: only a
    // monitor whose own source shows photos (PhotoApi/Playlist) and which
    // is not pinned to its own per-display runtime gets the recovery note.
    // A sibling routed to the empty span source but showing its own
    // Workshop/Web runtime must not be noted as an empty photo display —
    // the scheduler would plan a photo draw for a display that is not
    // supposed to show photos. Candidates have no host entry yet fall back
    // to their persisted source (the scheduler plans from that).
    let own_db_sources = {
        let conn = state.db.lock();
        crate::db::monitor_sources(&conn).unwrap_or_default()
    };
    let mut noted_entries: Vec<String> = Vec::new();
    for logical_id in candidates {
        // Match by drawn attribution (`routed_entry_id` from the installed
        // runtimes), the same attribution `empty_photo_displays` lists by:
        // the empty entry this logical monitor draws is the drawn entry
        // itself. Under a missing or `None`-active span source the drawn
        // entry is the logical monitor's own (its stranded `Photo { None }`
        // entry is listed under its own id), and under a span-eligible
        // source it is the source's entry — no entryless special case is
        // needed, and a `None`-active source no longer strands the blank
        // display without a recovery note.
        let routed = state.host.routed_entry_id(&logical_id);
        let entry_id = if empty_entries.contains(&routed) {
            routed.clone()
        } else {
            continue;
        };
        if noted_entries.contains(&entry_id) {
            continue;
        }
        // Recovery eligibility reads the *drawn* entry's source: for a
        // routed secondary that is the span source's entry, not its own
        // (possibly stale) one. A secondary pinned to its own per-display
        // runtime still draws that runtime, so its own pin vetoes noting
        // regardless. Entryless displays fall back to their persisted
        // source, as before.
        let own = state.host.monitor(&logical_id);
        let own_pinned = own
            .as_ref()
            .is_some_and(|rt| crate::desktop_host::span_unsupported(&rt.active));
        let spanned = if routed != logical_id {
            state.host.monitor(&routed)
        } else {
            None
        };
        let shows_photos = !own_pinned
            && match spanned.as_ref().or(own.as_ref()) {
                Some(rt) => {
                    matches!(
                        rt.source,
                        WallpaperSource::PhotoApi | WallpaperSource::Playlist { .. }
                    ) && !crate::desktop_host::span_unsupported(&rt.active)
                }
                None => own_db_sources.get(&logical_id).is_some_and(|source| {
                    matches!(
                        source,
                        WallpaperSource::PhotoApi | WallpaperSource::Playlist { .. }
                    )
                }),
            };
        if shows_photos {
            crate::scheduler::note_monitor_disconnected(&logical_id);
            noted_entries.push(entry_id);
        }
    }
}

/// Total refill attempts one empty-display episode may make (20 s doubling
/// to 5 min ≈ the documented ~25 min): bound across every reschedule of the
/// episode, so a display that stays empty stops being retried instead of
/// looping forever at a fresh 20 s backoff.
const MAX_EMPTY_DISPLAY_RETRY_ATTEMPTS: u32 = 8;

/// A photo display was left empty because nothing could be downloaded: keep trying in the
/// background (20 s, then up to every 5 min, for about 25 min), so photos appear once the
/// network is up. One retry task at a time.
pub(crate) fn retry_empty_displays_later(app: &AppHandle) {
    retry_empty_displays_with_budget(app, 0, std::time::Duration::from_secs(20));
}

/// [`retry_empty_displays_later`] carrying the episode's spent attempt count
/// and next backoff across the post-loop reschedule below: both used to
/// reset unconditionally (fresh counter, 20 s), so the documented bounded
/// retry repeated indefinitely while any display stayed empty.
fn retry_empty_displays_with_budget(
    app: &AppHandle,
    attempts_used: u32,
    wait: std::time::Duration,
) {
    // Guard-id claim: `RUNNING` holds the owning task's guard id (0 =
    // idle), claimed with a CAS from 0. Losers NEVER touch `RUN_TOKEN` —
    // the previous publish-first scheme let every losing caller bump
    // (and CAS-restore) the token the winner's guard compared against,
    // racing the winner's own publication. Only the winner, after its
    // CAS swap, fetch_adds a fresh token; its guard clears `RUNNING`
    // only while both the guard id in `RUNNING` and the token in
    // `RUN_TOKEN` are still its own (CAS back to 0), so a predecessor's
    // drop can never clear a successor's claim and vice versa.
    static RUNNING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static RUN_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static NEXT_GUARD_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let guard_id = NEXT_GUARD_ID.fetch_add(1, Ordering::AcqRel) + 1;
    if RUNNING
        .compare_exchange(0, guard_id, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    // Winner only: publish a fresh token after claiming the guard id.
    let token = RUN_TOKEN.fetch_add(1, Ordering::AcqRel) + 1;
    // RAII (mirrors `RefillingGuard`): reset the flag on drop too, so a panic or an aborted
    // retry task cannot leave `RUNNING` stuck at its guard id and disable retries for the whole run.
    // The token+guard-id check keeps this task's guard from clearing a *successor* task's flag (the
    // post-loop recheck below may already have spawned one), and vice versa.
    struct RetryGuard(u64, u64);
    impl Drop for RetryGuard {
        fn drop(&mut self) {
            if RUN_TOKEN.load(Ordering::Acquire) == self.1 {
                let _ = RUNNING.compare_exchange(self.0, 0, Ordering::AcqRel, Ordering::Acquire);
            }
        }
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _guard = RetryGuard(guard_id, token);
        let mut attempts_used = attempts_used;
        let mut wait = wait;
        while attempts_used < MAX_EMPTY_DISPLAY_RETRY_ATTEMPTS {
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(std::time::Duration::from_secs(300));
            attempts_used += 1;
            if empty_photo_displays(&app).is_empty() {
                break;
            }
            if let Some(photo) = app.try_state::<PhotoServiceState>() {
                if let Err(err) = trigger_refill(&app, &photo, false, false).await {
                    log_trigger_refill_error(&err);
                }
            }
        }
        // Recheck after clearing RUNNING: a display that went empty during the final
        // window (after the loop's last empty check, while RUNNING was still ours)
        // would otherwise have its `retry_empty_displays_later` call swallowed by the
        // still-set flag and never retried. Clear first, then reschedule if any
        // display is still empty and the episode's attempt budget is not spent;
        // a racing new caller either wins the flag (its task handles it and ours
        // no-ops) or sees ours.
        // End-check by token + guard id: only still clear `RUNNING` when
        // both are still ours (CAS guard-id -> 0), then reschedule.
        if RUN_TOKEN.load(Ordering::Acquire) == token
            && RUNNING
                .compare_exchange(guard_id, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            if attempts_used < MAX_EMPTY_DISPLAY_RETRY_ATTEMPTS
                && !empty_photo_displays(&app).is_empty()
            {
                retry_empty_displays_with_budget(&app, attempts_used, wait);
            }
        }
    });
}

/// The saved-album row a re-add preserves authoritative fields from (and the
/// post-upsert re-read returns): a first-valid-per-field MERGE of the exact
/// canonical row (the merge survivor the upsert keeps — legacy spellings are
/// renamed onto it only when no canonical row exists, and deleted otherwise)
/// with every canonical-equivalent legacy row behind it. Picking the first
/// equivalent row unconditionally let an older legacy duplicate's fields
/// overwrite the canonical row's on a catalog miss, even though the merge
/// then deleted the legacy row and kept the canonical one; picking only the
/// canonical row symmetrically lost fields it left blank but a legacy twin
/// carried — hence the per-field merge below.
fn preservation_album_row(rows: &[SavedAlbumRow], slug: &str) -> Option<SavedAlbumRow> {
    // Candidate rows in merge order: the exact canonical row first
    // (the merge survivor), then canonical-equivalent legacy rows in
    // listed (oldest-first) order.
    let mut ordered: Vec<&SavedAlbumRow> = rows
        .iter()
        .filter(|row| {
            row.album_slug == slug || parse_album_slug(&row.album_slug).as_deref() == Some(slug)
        })
        .collect();
    if ordered.is_empty() {
        return None;
    }
    ordered.sort_by_key(|row| usize::from(row.album_slug != slug));
    let mut merged = ordered[0].clone();
    merged.album_slug = slug.to_string();
    // First-valid-per-field merge across canonical + legacy rows: a
    // blank/zero field on the canonical row falls through to the
    // first legacy row carrying a valid value, instead of losing the
    // field entirely to the survivor pick.
    let valid_text = |value: &Option<String>| {
        value
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .map(str::to_string)
    };
    if merged.title.trim().is_empty() {
        for row in &ordered {
            if !row.title.trim().is_empty() {
                merged.title = row.title.clone();
                break;
            }
        }
    }
    if valid_text(&merged.description).is_none() {
        for row in &ordered {
            if let Some(text) = valid_text(&row.description) {
                merged.description = Some(text);
                break;
            }
        }
    }
    if valid_text(&merged.category).is_none() {
        for row in &ordered {
            if let Some(text) = valid_text(&row.category) {
                merged.category = Some(text);
                break;
            }
        }
    }
    if merged.album_url.trim().is_empty() {
        for row in &ordered {
            if !row.album_url.trim().is_empty() {
                merged.album_url = row.album_url.clone();
                break;
            }
        }
    }
    let valid_cover = |value: &Option<String>| {
        value
            .as_deref()
            .filter(|url| truongpaper_photo_api::is_allowed_image_url(url))
            .map(str::to_string)
    };
    if valid_cover(&merged.cover_thumbnail_url).is_none() {
        for row in &ordered {
            if let Some(url) = valid_cover(&row.cover_thumbnail_url) {
                merged.cover_thumbnail_url = Some(url);
                break;
            }
        }
    }
    // The blurhash belongs to its cover: only inherit it from a row
    // carrying the merged cover (or, when no row carries a valid
    // cover, the first valid blurhash overall — the catalog-cover
    // caller path uses it only as a preserved-stored fallback).
    let merged_blurhash = {
        let from_cover_row = ordered.iter().find_map(|row| {
            if merged.cover_thumbnail_url.is_some()
                && row.cover_thumbnail_url != merged.cover_thumbnail_url
            {
                return None;
            }
            valid_text(&row.cover_blurhash)
        });
        from_cover_row
    };
    merged.cover_blurhash = merged_blurhash;
    if !merged.image_count.is_some_and(|count| count > 0) {
        for row in &ordered {
            if row.image_count.is_some_and(|count| count > 0) {
                merged.image_count = row.image_count;
                break;
            }
        }
    }
    Some(merged)
}

/// 5. `photo_add_album`
#[tauri::command]
pub async fn photo_add_album(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
    url_or_slug: String,
    display_name: Option<String>,
) -> Result<SavedAlbum, String> {
    let slug =
        parse_album_slug(&url_or_slug).ok_or_else(|| "Invalid album URL or slug".to_string())?;

    if !state.limiter.try_acquire() {
        return Err("Photo API request budget reached; try again in a few minutes".into());
    }
    let client = PhotoApiClient::new(&state.http);
    let sample = match client
        .fetch_random(&RandomPhotoQuery {
            album: Some(slug.clone()),
            // Metadata only (album URL, cover fallback): nothing is downloaded.
            ..Default::default()
        })
        .await
    {
        Ok(sample) => {
            state.limiter.note_success();
            sample
        }
        Err(err) => {
            // Record the outcome like every queue path, so the offline/throttle state the
            // status line shows reflects this attempt too.
            if err.is_throttle() {
                state.limiter.note_throttled_with(err.retry_after());
            } else if err.is_network() {
                state.limiter.note_network_error();
            }
            return Err(match err {
                PhotoApiError::NoPhotos | PhotoApiError::InvalidParameters => {
                    format!("Album '{slug}' not found or has no public photos")
                }
                other => other.to_string(),
            });
        }
    };

    // Through the limiter like the sample above (each catalog page acquires
    // budget and notes its outcome); a budget/cooldown refusal reads as a
    // catalog miss here and the stored-metadata preservation below applies.
    let catalog_entry = state
        .fetch_full_catalog_limited()
        .await
        .ok()
        .and_then(|items| items.into_iter().find(|a| a.slug == slug));

    let explicit_title = display_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    // The catalog title gets the same trim/filter as the explicit path: a
    // raw empty/whitespace catalog title would otherwise become the stored
    // `displayName` verbatim (a blank album), instead of the slug-pretty
    // fallback below.
    let catalog_title = catalog_entry.as_ref().and_then(|c| {
        let trimmed = c.title.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    });
    let mut title = explicit_title
        .clone()
        .or_else(|| catalog_title.clone())
        .unwrap_or_else(|| slug.replace('-', " "));
    // A disallowed (or empty) catalog cover falls back to the sample image;
    // a disallowed fallback yields `None` (the UI's own fallback), never
    // `Some("")` stored/returned as a broken cover URL.
    let catalog_cover_used = catalog_entry
        .as_ref()
        .is_some_and(|c| truongpaper_photo_api::is_allowed_image_url(&c.cover_thumbnail_url));
    let mut cover_thumb = catalog_entry
        .as_ref()
        .map(|c| c.cover_thumbnail_url.clone())
        .filter(|s| truongpaper_photo_api::is_allowed_image_url(s))
        .or_else(|| Some(sample.image_url.clone()))
        .filter(|s| truongpaper_photo_api::is_allowed_image_url(s));
    // The stored album URL is canonicalized to the slug: a server-supplied album_url is never
    // trusted verbatim for a later shell-open.
    let album_url = format!("https://iantruongphotography.com/album/{slug}");
    let mut description = catalog_entry.as_ref().map(|c| c.description.clone());
    let mut category = catalog_entry.as_ref().map(|c| c.category.clone());
    // The catalog blurhash belongs to the catalog cover only: when that
    // cover was empty/disallowed and the cover fell back to the sample
    // image, drop the blurhash instead of mispairing it with the sample
    // (mirrors the stored-cover branch below, which pairs blurhash to the
    // cover actually stored).
    // An empty catalog blurhash is no blurhash (`None`, never
    // `Some("")`): the preservation block below then keeps the stored
    // blurhash instead of the upsert overwriting it with an empty
    // string when the catalog cover itself is (re)stored.
    let mut cover_blurhash = if catalog_cover_used {
        catalog_entry
            .as_ref()
            .and_then(|c| (!c.cover_blurhash.trim().is_empty()).then(|| c.cover_blurhash.clone()))
    } else {
        None
    };
    let mut image_count = catalog_entry.as_ref().map(|c| c.image_count);
    let mut added_at = now_ms();
    // Whether this add changes the enabled album set (a brand-new album, or
    // a re-enabled one): only then may a stale quiet-filter verdict be
    // lifted below, exactly like `photo_toggle_album`'s refill.
    let mut enabled_set_changed = true;

    {
        let conn = state.db.lock();
        // Re-adding an existing album while the catalog fetch failed (or the
        // album is absent from it) must not overwrite the stored metadata
        // with slug/sample/`NULL` fallbacks: the `.ok()` above discards the
        // failure, so preserve the stored fields on a catalog miss (an
        // explicit `display_name` still wins for the title). The preservation
        // source is the exact canonical row (the merge survivor) when one
        // exists, else the oldest equivalent legacy row — see
        // `preservation_album_row`. The rows vec is kept alive for the
        // borrow; its fields are cloned/copied into the locals below.
        // Fail closed on a list error: `unwrap_or_default` treated an
        // unreadable albums table as "no existing album" and the upsert
        // below then overwrote any stored metadata with slug/sample/`NULL`
        // fallbacks. Treat the existing row as unknown instead: retry with
        // a targeted single-album read (same columns, this slug only); if
        // that also fails, abort WITHOUT upserting so stored metadata is
        // never overwritten on the strength of an unreadable snapshot.
        let existing_rows = match list_saved_albums(&conn) {
            Ok(rows) => rows,
            Err(list_err) => {
                tracing::warn!(
                    "photo_add_album: saved-albums list failed ({list_err}); \
                     falling back to a targeted read for {slug}"
                );
                // Fetch the candidate rows and let
                // `preservation_album_row` pick (exact canonical row,
                // else the oldest canonical-equivalent legacy-spelling
                // row): an exact-slug targeted read missed a stored row
                // under a legacy spelling (case/padding) and treated the
                // re-add as brand-new, overwriting its metadata.
                let targeted_rows = (|| -> Result<Vec<SavedAlbumRow>, rusqlite::Error> {
                    let mut stmt = conn.prepare(
                        "SELECT album_slug, title, description, category, album_url, \
                                cover_thumbnail_url, cover_blurhash, image_count, \
                                is_enabled, added_at \
                         FROM saved_albums \
                         ORDER BY added_at, album_slug",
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
                                image_count: r.get::<_, Option<i64>>(7)?.map(|n| n.max(0) as u32),
                                is_enabled: r.get::<_, i64>(8)? != 0,
                                added_at: r.get(9)?,
                            })
                        })?
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(rows)
                })();
                match targeted_rows {
                    Ok(rows) => rows,
                    Err(targeted_err) => {
                        return Err(format!(
                            "could not read stored album {slug} before re-adding it \
                             ({targeted_err}); leaving stored metadata untouched"
                        ));
                    }
                }
            }
        };
        let existing = preservation_album_row(&existing_rows, &slug);
        if let Some(existing) = &existing {
            enabled_set_changed = !existing.is_enabled;
            // Per-field preservation whenever the catalog value is empty —
            // not only on a wholesale catalog miss: a catalog HIT carrying
            // a blank title/description/category (or a zero count) must not
            // overwrite the stored field with the slug/sample fallback.
            // Only non-empty catalog values overwrite stored ones (an
            // explicit display name still wins for the title).
            if explicit_title.is_none()
                && catalog_title.is_none()
                && !existing.title.trim().is_empty()
            {
                title = existing.title.clone();
            }
            if description.as_deref().is_none_or(|d| d.trim().is_empty()) {
                description = existing.description.clone();
            }
            if category.as_deref().is_none_or(|c| c.trim().is_empty()) {
                category = existing.category.clone();
            }
            if image_count.is_none_or(|n| n == 0) {
                image_count = existing.image_count;
            }
            // Preserve the stored cover (and its blurhash, which belongs
            // to that cover) over the sample-image fallback whenever the
            // catalog cover was not used; pairing the stored blurhash with
            // the sample would be wrong.
            if !catalog_cover_used {
                if let Some(stored_cover) = existing
                    .cover_thumbnail_url
                    .clone()
                    .filter(|s| truongpaper_photo_api::is_allowed_image_url(s))
                {
                    cover_thumb = Some(stored_cover);
                    if cover_blurhash.is_none() {
                        cover_blurhash = existing.cover_blurhash.clone();
                    }
                }
            } else if cover_blurhash.is_none()
                && existing.cover_thumbnail_url.as_deref() == cover_thumb.as_deref()
            {
                // Catalog cover used but its blurhash was empty/absent:
                // preserve the stored blurhash rather than overwriting
                // it with `None`/`""` — but ONLY when the stored cover
                // IS the catalog cover: a blurhash belongs to its own
                // image, and pairing the stored blurhash with a
                // different catalog cover would render one image's
                // placeholder under another.
                cover_blurhash = existing
                    .cover_blurhash
                    .clone()
                    .filter(|b| !b.trim().is_empty());
            }
            // The upsert's conflict path preserves the stored `added_at`;
            // returning a fresh timestamp would misplace the album in the
            // frontend's sorted-by-addedAt order until reload.
            added_at = existing.added_at;
        }
        upsert_saved_album(
            &conn,
            &SavedAlbumUpsert {
                album_slug: slug.clone(),
                title: title.clone(),
                description,
                category,
                album_url: album_url.clone(),
                cover_thumbnail_url: cover_thumb.clone(),
                cover_blurhash,
                image_count,
                added_at,
            },
        )
        .map_err(e)?;
        // Return the authoritative stored values (also covers a legacy row
        // merged onto the canonical slug by the upsert): fresh catalog
        // counts were just stored, preserved ones stayed stored. The cover
        // is authoritative too: when both the catalog and sample covers
        // were disallowed, the upsert's COALESCE retained the stored cover
        // in the DB while the local `cover_thumb` stayed `None` — returning
        // the local value reported no cover for an album that has one
        // stored. A stored cover is returned only when it passes the same
        // allowlist `photo_list_albums` applies.
        if let Ok(rows) = list_saved_albums(&conn) {
            if let Some(stored) = preservation_album_row(&rows, &slug) {
                added_at = stored.added_at;
                image_count = stored.image_count;
                cover_thumb = stored
                    .cover_thumbnail_url
                    .clone()
                    .filter(|s| truongpaper_photo_api::is_allowed_image_url(s));
            }
        }
    }

    state.emit_status(&app);

    // Re-adding/enabling an album changes the enabled filter set: clear any
    // quiet (nothing-new) verdict and refill now, like `photo_toggle_album`
    // — otherwise a filter exhausted before the re-add keeps suppressing
    // downloads for up to the 6 h quiet period.
    if enabled_set_changed {
        if let Err(err) = photo_trigger_refill(app, state).await {
            log_trigger_refill_error(&err);
        }
    }

    Ok(SavedAlbum {
        album_slug: slug,
        title,
        album_url,
        is_enabled: true,
        cover_thumbnail_url: cover_thumb,
        image_count,
        added_at,
    })
}

/// Canonical album slug for toggle/remove: the slug is normalized with the same parser the
/// add path uses (URLs, case, whitespace), never matched verbatim.
fn canonical_album_slug(input: &str) -> Result<String, String> {
    parse_album_slug(input).ok_or_else(|| "Invalid album slug".to_string())
}

/// Resolves a toggle/remove input to the *stored* slug of the saved row it
/// denotes: an exact stored-slug match first (the form `photo_list_albums`
/// returns), else canonical equivalence (any row whose stored slug parses
/// to the input's canonical slug). The core enable/remove helpers match
/// the stored slug exactly, so operating on the canonical parse alone
/// would miss legacy rows stored under a non-canonical spelling.
fn resolve_stored_album_slug(conn: &Connection, input: &str) -> Result<String, String> {
    let rows = list_saved_albums(conn).map_err(e)?;
    if let Some(row) = rows.iter().find(|row| row.album_slug == input) {
        return Ok(row.album_slug.clone());
    }
    let canonical = canonical_album_slug(input)?;
    rows.iter()
        .find(|row| parse_album_slug(&row.album_slug).as_deref() == Some(canonical.as_str()))
        .map(|row| row.album_slug.clone())
        .ok_or_else(|| format!("Album '{canonical}' is not saved"))
}

/// `photo_list_albums`: the saved albums, oldest first.
#[tauri::command]
pub async fn photo_list_albums(
    state: State<'_, PhotoServiceState>,
) -> Result<Vec<SavedAlbum>, String> {
    let conn = state.db.lock();
    let rows = list_saved_albums(&conn).map_err(e)?;
    Ok(rows
        .iter()
        .map(|row| {
            let mut album = SavedAlbum::from(row);
            // Canonicalize on read: legacy rows may carry a verbatim (even hostile)
            // `album_url`; rebuild it from the canonical slug instead of returning the
            // stored value to a shell-open sink. Unparseable slugs get no URL at all.
            // Return the *stored* slug, not the canonicalized parse: the
            // toggle/remove commands resolve the returned slug back to
            // the stored row (see `resolve_stored_album_slug`), so the
            // value the UI echoes matches the row it came from even for
            // legacy non-canonical stored spellings. Only the URL is
            // rebuilt (from the canonical parse when there is one).
            match parse_album_slug(&row.album_slug) {
                Some(slug) => {
                    album.album_url = format!("https://iantruongphotography.com/album/{slug}");
                }
                None => album.album_url = String::new(),
            }
            // Stored covers from legacy/crafted rows are only returned when
            // they pass the same allowlist the add path applies; anything
            // else becomes `None` (the UI fallback), never a verbatim URL.
            album.cover_thumbnail_url = album
                .cover_thumbnail_url
                .filter(|url| truongpaper_photo_api::is_allowed_image_url(url));
            album
        })
        .collect())
}

/// 6. `photo_toggle_album`
#[tauri::command]
pub async fn photo_toggle_album(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
    album_slug: String,
    enabled: bool,
) -> Result<(), String> {
    {
        let conn = state.db.lock();
        let slug = resolve_stored_album_slug(&conn, &album_slug)?;
        set_album_enabled(&conn, &slug, enabled).map_err(e)?;
    }
    if let Err(err) = photo_trigger_refill(app, state).await {
        log_trigger_refill_error(&err);
    }
    Ok(())
}

/// 7. `photo_remove_album`
#[tauri::command]
pub async fn photo_remove_album(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
    album_slug: String,
) -> Result<(), String> {
    let was_enabled = {
        let conn = state.db.lock();
        let slug = resolve_stored_album_slug(&conn, &album_slug)?;
        // Any-equivalent, not first-match: legacy twin rows stored
        // under equivalent spellings of this slug can sit beside the
        // resolved row, and an enabled twin anywhere in the equivalent
        // set means removing this album changes the enabled filter
        // set (the refill/quiet-clear below must fire). A find-first
        // on the exact resolved slug could miss it behind a disabled
        // twin listed first.
        let canonical = canonical_album_slug(&slug).ok();
        let was_enabled = list_saved_albums(&conn).map_err(e)?.iter().any(|row| {
            // Canonical-guard both sides: an unparseable slug has no
            // canonical form, and `None == None` against another
            // unparseable row's parse would count an unrelated enabled
            // twin as this album's. Require both parses `Some` and equal.
            let row_canonical = parse_album_slug(&row.album_slug);
            row.is_enabled
                && (row.album_slug == slug
                    || matches!((&canonical, &row_canonical), (Some(left), Some(right)) if left == right))
        });
        remove_saved_album(&conn, &slug).map_err(e)?;
        was_enabled
    };
    state.emit_status(&app);
    // Removing an enabled album changes the enabled filter set: clear any
    // quiet (nothing-new) verdict and refill now, like `photo_toggle_album`
    // — a later re-add must not inherit the stale exhausted-filter verdict
    // (and suppress downloads for up to the 6 h quiet period).
    if was_enabled {
        if let Err(err) = photo_trigger_refill(app, state).await {
            log_trigger_refill_error(&err);
        }
    }
    Ok(())
}

/// 8. `photo_set_filter`
#[tauri::command]
pub async fn photo_set_filter(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
    mode: FilterMode,
    featured_only: bool,
) -> Result<(), String> {
    {
        let conn = state.db.lock();
        save_photo_filter(&conn, mode, featured_only).map_err(e)?;
    }
    if let Err(err) = photo_trigger_refill(app, state).await {
        log_trigger_refill_error(&err);
    }
    Ok(())
}

/// 9. `photo_set_favorite`
#[tauri::command]
pub async fn photo_set_favorite(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
    photo_id: String,
    favorite: bool,
) -> Result<(), String> {
    {
        let conn = state.db.lock();
        // Fail loudly on a stale id instead of silently updating zero rows: the photo must
        // exist, and favoriting requires its file to actually be present (unfavoriting an
        // evicted photo is always allowed).
        let row = get_cached_photo(&conn, &photo_id)
            .map_err(e)?
            .ok_or_else(|| format!("Photo '{photo_id}' is not in the cache"))?;
        if favorite {
            // A blacklisted photo can never become a favorite, even if a
            // cache row with the file present reappeared (e.g. restored from
            // a backup) while its blacklist row survived. Unfavoriting is
            // always allowed.
            let blacklisted: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM photos_blacklist WHERE photo_id = ?1)",
                    rusqlite::params![photo_id],
                    |r| r.get(0),
                )
                .map_err(e)?;
            if blacklisted {
                return Err(format!(
                    "Photo '{photo_id}' is blacklisted; cannot favorite it"
                ));
            }
        }
        if favorite && !row.file_present {
            return Err(format!(
                "Photo '{photo_id}' is not downloaded; cannot favorite it"
            ));
        }
        set_favorite(&conn, &photo_id, favorite).map_err(e)?;
    }
    state.emit_status(&app);
    Ok(())
}

/// Explicitly reuses a pinned photo on one display, without drawing from the rotation pool.
#[tauri::command]
pub async fn photo_apply_favorite(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
    runtime: State<'_, AppState>,
    monitor_id: String,
    photo_id: String,
) -> Result<(), String> {
    crate::commands::updater::ensure_not_updater_shutdown()?;
    // Counted from entry, before the apply-lock wait and the decode below (the
    // guards in `show_prepared` only start at the show): the updater drain must
    // observe this whole apply span, not just its final install.
    let _photo_guard = PhotoApplyGuard::new();
    validate_monitor_id(&monitor_id)?;
    // Lock the target, its routed span source, and every sibling sharing that
    // source (see `lock_photo_action_monitors`): the favorite is drawn on the
    // routed entry in span mode, so locking only the target would let a
    // concurrent apply to the span source land between this apply's decode /
    // source commit and its show (or have its own draw clobbered by it).
    let favorite_candidates: Vec<String> = live_monitor_orientations(&app)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let (locked_ids, _apply) = lock_photo_action_monitors(
        Some(&*runtime.host),
        std::slice::from_ref(&monitor_id),
        &favorite_candidates,
    )
    .await;
    // The routed entry locked above: the favorite draws on this entry in span
    // mode, so routing must still land here after the decode window below —
    // a routing change during the decode would draw on an entry this apply
    // never locked (and recorded `previous_runtime`/source against the old
    // one). Rechecked against this capture right after the decode.
    let routed_at_lock = runtime.host.route_apply(&monitor_id, true);
    let item = {
        let conn = state.db.lock();
        let item = query_photo_item_by_id(&conn, &state.app_data_dir, &photo_id)
            .map_err(e)?
            .filter(|photo| photo.is_favorite && Path::new(&photo.file_path).is_file());
        item.ok_or("This favorite is no longer available on disk")?
    };
    let decoded = prepare_photo(Some(&runtime.host), &item).await?;
    if runtime.host.route_apply(&monitor_id, true) != routed_at_lock {
        return Err(format!(
            "Display {monitor_id} routing changed while the favorite was being prepared; \
             please try applying it again"
        ));
    }
    // Post-lock/pre-commit liveness recheck (mirroring `rotate_photo_next`):
    // a display live at entry but disconnected while this apply waited on
    // the apply locks / decoded must not commit its source or assignment
    // on stale state — the commit below would persist PhotoApi and assign
    // the favorite to a gone display (blocking the live display that
    // actually shows it via `assigned_elsewhere`). A target never in the
    // entry live list keeps entry-time behaviour.
    let was_live = favorite_candidates.contains(&monitor_id);
    let still_live = !was_live
        || live_monitor_orientations(&app)
            .iter()
            .any(|(live_id, _)| live_id == &monitor_id);
    if !still_live {
        return Err(format!(
            "Display {monitor_id} is no longer connected; please try applying the favorite again"
        ));
    }
    // The persisted source this apply is about to replace with PhotoApi, captured
    // before that commit so a failed show (or a post-show unshow) can roll the DB
    // source back instead of leaving PhotoApi persisted over a different display.
    let previous_db_source = crate::db::monitor_sources(&state.db.lock())?
        .remove(&monitor_id)
        .unwrap_or_default();
    // The assignment this apply is about to replace: a non-PhotoApi previous source
    // (e.g. a playlist showing a photo) keeps its `current_photo_id` only while the
    // source stays put — `set_monitor_source` clears it for non-PhotoApi sources, so
    // rolling the source back would clear it while `unshow_photo` restores that very
    // photo on screen (evictable while displayed, invisible to status). Captured here
    // so the rollback can put it back.
    // A query error here must surface rather than read as "no previous
    // assignment": swallowing it lost the assignment the rollback below
    // restores, leaving the previous photo unassigned while its source
    // was rolled back. Propagating aborts the favorite apply before any
    // commit, with the previous state intact.
    let previous_current_photo_id: Option<String> = {
        use rusqlite::OptionalExtension as _;
        let conn = state.db.lock();
        conn.query_row(
            "SELECT current_photo_id FROM monitor_assignments WHERE monitor_id = ?1",
            rusqlite::params![monitor_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(e)?
        .flatten()
    };
    let rollback_db_source = |_state: &PhotoServiceState| {
        // One DB lock + one transaction (single choke point in monitor.rs):
        // the backing-row existence check for the previous source, the
        // source write (falling back to PhotoApi when the row was deleted
        // while this favorite was being shown), and the previous
        // `current_photo_id` restore all land together or not at all. The
        // previous split scopes let a delete between the check and the
        // persist leave a dangling source persisted, and a delete between
        // the source write and the `current_photo_id` update leave the
        // restored assignment pointing at a source that was already gone.
        if let Err(err) = crate::commands::monitor::persist_monitor_source_checked_with_photo(
            &runtime,
            &monitor_id,
            &previous_db_source,
            previous_current_photo_id.as_deref(),
        ) {
            tracing::warn!(
                "favorite apply on {monitor_id}: could not roll its source back to \
                 {previous_db_source:?}: {err}"
            );
        }
    };
    // Pinned-target check before the source commit (mirroring the rotation
    // filter in `rotate_photo_next`): a target showing its own
    // Web/Video/Application runtime draws that per-display runtime whatever
    // the routed source would show, so committing PhotoApi here and then
    // showing the favorite would clobber the pinned wallpaper instead of
    // drawing on the target. Checked under the still-held apply locks,
    // immediately before the commit that persists PhotoApi.
    let target_pinned = runtime
        .host
        .monitor(&monitor_id)
        .is_some_and(|rt| crate::desktop_host::span_unsupported(&rt.active));
    if target_pinned {
        return Err(format!(
            "Display {monitor_id} is showing a Web, video or application wallpaper; \
             switch it to Photos before applying a favorite"
        ));
    }
    {
        let mut conn = state.db.lock();
        let tx = conn.transaction().map_err(e)?;
        let blacklisted: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM photos_blacklist WHERE photo_id = ?1)",
                rusqlite::params![photo_id],
                |r| r.get(0),
            )
            .map_err(e)?;
        let still_available = get_cached_photo(&tx, &photo_id)
            .map_err(e)?
            .is_some_and(|photo| photo.file_present && photo.is_favorite)
            && !blacklisted;
        if !still_available {
            return Err("This favorite is no longer available on disk".into());
        }
        // Re-checked in this transaction (after the decode window): a photo another
        // display is currently showing must not be silently stolen by this apply.
        use rusqlite::OptionalExtension as _;
        let assigned_elsewhere: String = tx
            .query_row(
                "SELECT monitor_id FROM monitor_assignments
                 WHERE current_photo_id = ?1 AND monitor_id != ?2 LIMIT 1",
                rusqlite::params![photo_id, monitor_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(e)?
            .unwrap_or_default();
        if !assigned_elsewhere.is_empty() {
            return Err(format!(
                "This favorite is already showing on another display ({assigned_elsewhere})"
            ));
        }
        crate::db::set_monitor_source(&tx, &monitor_id, &WallpaperSource::PhotoApi)?;
        tx.commit().map_err(e)?;
    }
    // Show first, record second (history rule): marking shown/assigning before a
    // successful show would leave history claiming a photo that never reached the screen
    // if `show_prepared` fails. Capture the replaced runtime so a failed post-show
    // recheck can undo the show instead of leaving an unavailable/elsewhere-assigned
    // favorite on screen while reporting success.
    let previous_runtime = routed_previous_runtime(&app, &monitor_id);
    let shown_path = PathBuf::from(&item.file_path);
    if let Err(err) = state.show_prepared(&app, &monitor_id, &item, decoded) {
        rollback_db_source(&state);
        return Err(err);
    }
    let recorded: Result<bool, String> = (|| {
        let mut conn = state.db.lock();
        let tx = conn.transaction().map_err(e)?;
        let blacklisted: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM photos_blacklist WHERE photo_id = ?1)",
                rusqlite::params![photo_id],
                |r| r.get(0),
            )
            .map_err(e)?;
        let still_available = get_cached_photo(&tx, &photo_id)
            .map_err(e)?
            .is_some_and(|photo| photo.file_present && photo.is_favorite)
            && !blacklisted;
        // The pre-show transaction checked assignment elsewhere; re-check it now too —
        // another display may have taken this favorite while ours was showing.
        let assigned_elsewhere = photo_assigned_elsewhere(&tx, &photo_id, &monitor_id)?;
        if still_available && !assigned_elsewhere {
            mark_photo_shown_in_transaction(&tx, &photo_id).map_err(e)?;
            assign_photo_to_monitor(&tx, &monitor_id, &photo_id).map_err(e)?;
            tx.commit().map_err(e)?;
            Ok(true)
        } else {
            Ok(false)
        }
    })();
    match recorded {
        Ok(true) => {}
        // Every post-show failure path unshows first (mirroring rotation): an
        // ineligible favorite or a DB error after the show must not leave the photo
        // on screen unrecorded while reporting failure, and the persisted PhotoApi
        // source committed before the show is rolled back either way.
        Ok(false) => {
            tracing::warn!(
                "favorite {photo_id} showed but became unavailable or assigned elsewhere \
                 before recording; unshowing it"
            );
            // Roll the DB back first: the no-previous unshow restores the host source
            // from the DB, so it must already hold the previous source again.
            rollback_db_source(&state);
            unshow_photo(
                &app,
                &monitor_id,
                previous_runtime.as_ref(),
                &shown_path,
                state.transition_used(),
            );
            // The unshow restored the previous display: refresh photo
            // status too, or it keeps showing the failed favorite (or
            // nothing) until an unrelated refresh.
            state.emit_status(&app);
            return Err("This favorite is no longer available on this display".into());
        }
        Err(err) => {
            tracing::warn!(
                "favorite {photo_id} showed but recording failed on {monitor_id}: {err}; unshowing it"
            );
            // DB rollback first (see the ineligible arm above).
            rollback_db_source(&state);
            unshow_photo(
                &app,
                &monitor_id,
                previous_runtime.as_ref(),
                &shown_path,
                state.transition_used(),
            );
            state.emit_status(&app);
            return Err(err);
        }
    }
    // Manual bump under the still-held apply locks, covering every monitor
    // sharing the drawn runtime (target, routed span source, siblings routed
    // to the same source) — mirroring `rotate_photo_next`'s settle: the
    // note set is RE-DERIVED at settle time from the CURRENT live
    // monitors, so a hot-plug joiner that connected (sharing the drawn
    // spanned runtime) while this favorite was being prepared is noted
    // too instead of redrawing over the manual favorite. Joiners'
    // apply locks are taken here (bounded 30s wait each, mirroring the
    // rotate settle: holding the entry locks while acquiring another
    // monitor's lock out of sorted order could deadlock against a
    // sorted multi-lock acquisition, so a timeout notes without the
    // lock rather than parking — the generation bump still supersedes
    // its stamped plans).
    let settle_candidates: Vec<String> = live_monitor_orientations(&app)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let settle_ids = manual_note_ids(
        Some(&*runtime.host),
        std::slice::from_ref(&monitor_id),
        &settle_candidates,
    );
    let mut _joiner_guards: Vec<tokio::sync::OwnedMutexGuard<()>> = Vec::new();
    for id in &settle_ids {
        if locked_ids.contains(id) {
            continue;
        }
        match tokio::time::timeout(
            std::time::Duration::from_secs(30),
            crate::commands::monitor::lock_monitor_apply(id),
        )
        .await
        {
            Ok(guard) => _joiner_guards.push(guard),
            Err(_) => {
                tracing::warn!(
                    "favorite apply for {photo_id}: display {id} joined during the apply \
                     and stayed busy; noting its manual rotation without its apply lock"
                );
            }
        }
    }
    for id in &settle_ids {
        crate::scheduler::note_manual_rotation(Some(id), true);
    }
    state.emit_status(&app);
    Ok(())
}

/// 10. `photo_blacklist_and_skip`
#[tauri::command]
pub async fn photo_blacklist_and_skip(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
    photo_id: String,
) -> Result<(), String> {
    crate::commands::updater::ensure_not_updater_shutdown()?;
    // Held for the whole command span (file removal, replacement
    // rotations, and the no-replacement clear install below): the
    // clear install at the tail runs *after* the failed rotation's own
    // guard has dropped, so without this entry guard the updater
    // drain could observe zero photo applies in flight and proceed to
    // teardown while this clear is still about to install.
    let _photo_guard = PhotoApplyGuard::new();
    // Trim once at entry: every use below (blacklist write, showing
    // lookup, file-stem fallback, assignment clear, cache-row restore)
    // keys off this one canonical spelling, so a padded caller id
    // cannot split the operations across spellings.
    let photo_id = photo_id.trim().to_string();
    // Photo paths shown *at entry*, before the blacklist write and every removal /
    // rotation await below. The no-replacement clear guard compares against these
    // (see there): an entry-time *generation* cannot be reused, because this call's
    // own rotation attempt (show + unshow on failure) bumps the routed entry's
    // generation even when it restores the blacklisted photo — a generation guard
    // would then refuse to clear the very photo it just put back.
    let mut photo_paths_at_entry: HashMap<String, PathBuf> = HashMap::new();
    if let Some(app_state) = app.try_state::<AppState>() {
        for (id, rt) in app_state.host.monitors_snapshot() {
            if let crate::host::ActiveRuntime::Photo { path: Some(path) } = rt.active {
                photo_paths_at_entry.insert(id, path);
            }
        }
    }
    let (file_to_delete, affected_monitors) = {
        let conn = state.db.lock();
        let path = blacklist_photo(&conn, &state.app_data_dir, &photo_id).map_err(e)?;
        let mut mons = monitors_showing_photo(&conn, &photo_id).map_err(e)?;
        // Union the DB assignments with the host entries that were showing
        // this photo at entry (`photo_paths_at_entry`, snapshot above): a
        // span-routed or entryless-assignment display can be drawing the
        // photo while its `monitor_assignments.current_photo_id` row is
        // missing/stale, and it must still get a replacement (or the clear
        // below) instead of leaving the blacklisted file on screen. With
        // no cache row there is no path to compare, so fall back to a
        // file-stem match on the photo id (the cache layout names files
        // by photo id).
        for (mid, shown_path) in &photo_paths_at_entry {
            let shows_blacklisted = match &path {
                Some(want) => shown_path == want,
                None => shown_path
                    .file_stem()
                    .is_some_and(|stem| stem == photo_id.as_str()),
            };
            if shows_blacklisted && !mons.contains(mid) {
                mons.push(mid.clone());
            }
        }
        // Clear the assignment in the same critical section: if no replacement photo is
        // available, no monitor may keep pointing at (and status-showing) the deleted photo.
        conn.execute(
            "UPDATE monitor_assignments SET current_photo_id = NULL WHERE current_photo_id = ?1",
            rusqlite::params![photo_id],
        )
        .map_err(e)?;
        (path, mons)
    };

    // Kept for the no-replacement clear guard below (the removal consumes its copy).
    let blacklisted_path = file_to_delete.clone();
    if let Some(path) = file_to_delete {
        let check_path = path.clone();
        // Confinement gate (mirroring the camera-settings sweep): a path
        // outside the cache root is never deleted; it reads as a removal
        // failure below, so the cache row is restored (the blacklist row
        // itself still applies either way).
        let removed = if confined_photo_delete(&path, &state.app_data_dir) {
            tokio::task::spawn_blocking(move || remove_cached_photo_files_retry(&path)).await
        } else {
            tracing::warn!(
                "photo_blacklist_and_skip: file {} is outside the photo cache; \
                 skipping its deletion",
                path.display()
            );
            Ok(false)
        };
        // `Ok(false)` (final gone, preview/kept sibling surviving) is a
        // failure the final-only `exists()` check cannot see — gate on the
        // removal result so the sibling stays accounted for and retryable.
        if !matches!(removed, Ok(true)) || check_path.exists() {
            // Removal failed: `blacklist_photo` already marked the file gone, so restore
            // `file_present` to keep the row accounting consistent with the bytes still
            // on disk. The blacklist row itself is untouched, so the photo still never
            // rotates back in; a later cache clear can retry the removal.
            let conn = state.db.lock();
            match conn.execute(
                "UPDATE photos_cache SET file_present = 1 WHERE id = ?1 AND file_present = 0",
                rusqlite::params![photo_id],
            ) {
                Ok(0) => tracing::warn!(
                    "photo_blacklist_and_skip: could not remove {} (removal task failed: {}); \
                     its cache row was not in the evicted state, so nothing was restored \
                     (blacklist still applies)",
                    check_path.display(),
                    removed.is_err()
                ),
                Ok(_) => tracing::warn!(
                    "photo_blacklist_and_skip: could not remove {} (removal task failed: {}); \
                     restored its cache row (blacklist still applies)",
                    check_path.display(),
                    removed.is_err()
                ),
                Err(err) => tracing::warn!(
                    "photo_blacklist_and_skip: could not remove {} (removal task failed: {}) \
                     and restoring its cache row also failed ({err}); bytes remain on disk \
                     with the row claiming them gone (blacklist still applies), retained \
                     for a later cache-clear retry",
                    check_path.display(),
                    removed.is_err()
                ),
            }
        }
    }

    // Group affected monitors by routed entry, one draw per entry: span
    // siblings share one drawn runtime on the routed source, so rotating
    // per affected monitor would draw repeatedly onto that source (each
    // sibling overwriting the last, with assignments for different
    // photos against the one runtime actually shown). The carrier is
    // the routed entry's own monitor when affected, else the first
    // affected member (mirroring `rotate_photo_targets` grouping).
    let mut routed_groups: Vec<(String, Vec<String>)> = Vec::new();
    for affected in &affected_monitors {
        let routed = app
            .try_state::<AppState>()
            .map(|state| state.host.route_apply(affected, true))
            .unwrap_or_else(|| affected.clone());
        if let Some((_, members)) = routed_groups.iter_mut().find(|(r, _)| r == &routed) {
            members.push(affected.clone());
        } else {
            routed_groups.push((routed, vec![affected.clone()]));
        }
    }
    let affected_carriers: Vec<String> = routed_groups
        .iter()
        .map(|(routed, members)| {
            members
                .iter()
                .find(|member| *member == routed)
                .cloned()
                .unwrap_or_else(|| members[0].clone())
        })
        .collect();

    let mut clear_error: Option<String> = None;
    for mid in affected_carriers {
        // Drawn-entry protection (mirroring the clear path's
        // `routed_entryless` guard below): when the display actually
        // draws through ANY routed entry on the span source (drawn
        // entry != this target's own entry — Scene, Photo, or any
        // other installed runtime), the blacklisted photo is not on
        // screen via this target — its own entry/assignment is stale
        // — and rotating would land a photo onto the span source,
        // overwriting whatever it displays. Skip the rotate (and its
        // quiet-filter consume) entirely for this carrier; the span
        // source's own carrier owns that drawn entry.
        if let Some(app_state) = app.try_state::<AppState>() {
            let drawn = app_state.host.routed_entry_id(&mid);
            if drawn != mid {
                continue;
            }
        }
        // This skip consumes a fallback draw attempt: clear the quiet
        // filters first (mirroring `photo_clear_cache`), or a filter quietly
        // exhausted by an earlier refill early-returns the rotation's refill
        // (and the empty-display retry behind it) for hours, leaving the
        // display empty until the quiet expiry or a manual action.
        // Generation-bumping clear, so an in-flight refill cannot
        // resurrect the entry on completion.
        clear_quiet_filters(&state);
        if photo_rotate_next(app.clone(), state.clone(), Some(mid.clone()))
            .await
            .is_err()
        {
            // No replacement arrived: clear the host runtime so the blacklisted photo is
            // not left on screen — but only under this monitor's apply lock and only if
            // the routed entry still shows the blacklisted photo. Re-reading the shown
            // path (instead of comparing entry-time generations) excludes this call's
            // own show+unshow attempts, which bump the generation even when they
            // restore the blacklisted photo; a newer user apply that installed
            // anything else also fails the check and is never clobbered to `None`.
            if let Some(app_state) = app.try_state::<AppState>() {
                // The clear below installs via `set_runtime(&mid, Photo{None})`,
                // which routes span-eligible runtimes to the span source: guard on
                // that routed entry, not the target's, which a spanned apply never
                // touches — and hold the target's, the *routed* entry's and every
                // sibling sharing that routed entry's apply locks (via
                // `lock_photo_action_monitors`, sorted/re-snapshotted) across the
                // check + clear, so an apply to the span source or a sibling's
                // scheduled draw cannot land between them and be clobbered.
                // Routing is re-read under the locks; if it moved since the
                // candidate was computed, drop the guards and retry with the
                // new routed entry. Bounded (like
                // `rotate_photo_for_locked_monitor`): a flapping dock that
                // keeps changing routing between the candidate snapshot and
                // the lock must not retry forever — after a few attempts we
                // give up and surface an error instead of parking.
                let mut settled = false;
                for _attempt in 0..4 {
                    let routed_candidate = app_state.host.route_apply(&mid, true);
                    let mut candidates: Vec<String> = live_monitor_orientations(&app)
                        .into_iter()
                        .map(|(id, _)| id)
                        .collect();
                    for (id, _) in app_state.host.monitors_snapshot() {
                        if !candidates.contains(&id) {
                            candidates.push(id);
                        }
                    }
                    let (_locked_ids, _apply) = lock_photo_action_monitors(
                        Some(&*app_state.host),
                        std::slice::from_ref(&mid),
                        &candidates,
                    )
                    .await;
                    let routed = app_state.host.route_apply(&mid, true);
                    if routed != routed_candidate {
                        continue;
                    }
                    // Check the routed entry *and* the target's own entry: the
                    // routed entry can be entryless (no runtime, or no photo
                    // path) while the target's own entry is the one still
                    // showing the blacklisted photo, and clearing only on the
                    // routed entry would leave it on screen. The primary want
                    // is the blacklisted file's path; the entry-time paths are
                    // fallbacks for a missing cache row, the routed one as
                    // before and the target's own only when the routed entry
                    // is entryless.
                    let shows = |id: &str, want: &Path| {
                        app_state.host.monitor(id).is_some_and(|rt| {
                            matches!(&rt.active, crate::host::ActiveRuntime::Photo { path: Some(p) } if p == want)
                        })
                    };
                    let expected_path = blacklisted_path
                        .as_ref()
                        .or_else(|| photo_paths_at_entry.get(&routed));
                    let routed_shows = expected_path.is_some_and(|want| shows(&routed, want));
                    // Routed-aware own-entry check: the target's own entry
                    // only counts as what's displayed when it is the entry
                    // actually drawn. `routed_entry_id` decides that from
                    // the installed runtimes (span source drawn only when
                    // span-eligible Photo/Scene and the target is not pinned
                    // per-display): a routed *Scene* (or Photo) entry is
                    // what's on screen, so a stale own entry still naming
                    // the blacklisted file must not trigger a clear that
                    // `set_runtime(&mid, ..)` would land on the routed entry
                    // — and wipe the displayed Scene. The own entry counts
                    // only when routing lands on the target itself or the
                    // routed entry draws nothing (missing / `None`-active),
                    // which is exactly when `routed_entry_id` falls back to
                    // the target.
                    let routed_entryless = app_state.host.routed_entry_id(&mid) == mid;
                    let own_shows = routed_entryless
                        && (blacklisted_path
                            .as_ref()
                            .is_some_and(|want| shows(&mid, want))
                            || (blacklisted_path.is_none()
                                && photo_paths_at_entry
                                    .get(&mid)
                                    .is_some_and(|want| shows(&mid, want))));
                    let still_shows_blacklisted = routed_shows || own_shows;
                    if still_shows_blacklisted {
                        // Pair the source fields with the runtime install
                        // (the `install_unshow_fallback_runtime` pattern
                        // every other clear uses) instead of a bare
                        // `set_runtime(&mid, Photo { path: None })`: a
                        // bare install routes to the span source without
                        // pairing, so the landing restore reverts the
                        // span entry's source fields and the empty
                        // runtime lands there unrecognized by
                        // `empty_photo_displays` (no recovery refill).
                        // The drawn entry's own source is the paired
                        // source — the routed entry's when it shows the
                        // blacklisted photo, the target's own entry's
                        // for the own-entry case — and for a
                        // photo-showing source the helper installs
                        // `Photo { path: None }`, which
                        // `empty_photo_displays` finds for recovery; a
                        // Workshop/None source gets its proper
                        // `ActiveRuntime::None` instead of being
                        // misclassified as an empty photo display.
                        let (drawn_entry, pair_source) = if routed_shows {
                            (
                                routed.clone(),
                                app_state
                                    .host
                                    .monitor(&routed)
                                    .map(|rt| rt.source)
                                    .unwrap_or_default(),
                            )
                        } else {
                            (
                                mid.clone(),
                                app_state
                                    .host
                                    .monitor(&mid)
                                    .map(|rt| rt.source)
                                    .unwrap_or_default(),
                            )
                        };
                        install_unshow_fallback_runtime(
                            &app_state.host,
                            &mid,
                            &drawn_entry,
                            &pair_source,
                        );
                        // Accent for the empty install: the accent API takes
                        // a `&Path` (no `None`-path variant), so the
                        // `photo_installed` equivalent for `Photo { None }`
                        // is an empty path with no decoded image — it still
                        // bumps `PHOTO_SEQ` unconditionally at install time
                        // (so any refresh pair straddling this clear re-reads
                        // and no color decoded from the blacklisted photo can
                        // land over the empty display) and claims no photo
                        // color. Without it, a queued broadcast from the
                        // blacklisted photo could land after the clear.
                        crate::accent::photo_installed(&app, &mid, Path::new(""), None);
                        // Tell listeners the blacklisted photo is gone: the
                        // clear installed `Photo { path: None }` but emitted
                        // nothing (unlike `unshow_photo`), so the frontend
                        // kept showing the blacklisted photo as current until
                        // an unrelated changed event repainted it. The source
                        // reported is the drawn entry's, with its transition.
                        let drawn_source = app_state
                            .host
                            .monitor(&app_state.host.routed_entry_id(&mid))
                            .map(|rt| rt.source)
                            .unwrap_or(WallpaperSource::PhotoApi);
                        let _ = app.emit(
                            EVENT_WALLPAPER_CHANGED,
                            WallpaperChangedPayload::<PhotoItem> {
                                monitor_id: &mid,
                                source: &drawn_source,
                                current_item: None,
                                transition_used: crate::commands::monitor::transition_for(
                                    &app_state,
                                    &drawn_source,
                                )
                                .0
                                .as_str(),
                            },
                        );
                        retry_empty_displays_later(&app);
                    }
                    settled = true;
                    break;
                }
                if !settled {
                    clear_error.get_or_insert_with(|| {
                        format!(
                            "photo routing for {mid} kept changing; could not clear the \
                             blacklisted photo from that display"
                        )
                    });
                }
            }
        }
    }

    state.emit_status(&app);
    match clear_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Restores `file_present = 1` for candidate rows this eviction
/// flipped to `file_present = 0` whose files are still on disk
/// (locked/failed removal), mirroring `photo_clear_cache`, instead
/// of leaving orphaned bytes the row claims are gone. The final's
/// `exists()` alone misses a surviving preview/kept sibling (final
/// removed, sibling locked): restore when ANY sibling survives
/// (`cached_photo_any_file_present`), so the bytes stay accounted
/// for and retryable.
///
/// The caller holds the DB lock across this call, and presence is
/// RE-PROBED at flip time under that lock (the scan, the probe and
/// the UPDATE are one locked span): a file removed between an
/// unlocked probe and the UPDATE must not be restored to
/// `file_present = 1`. `candidate_ids` scopes the restore to rows
/// this eviction claimed (see `photo_set_cache_limit`). Returns how
/// many rows were restored; a scan failure is an `Err` (the caller
/// surfaces it before any eviction error, as before).
fn restore_cache_eviction_survivors(
    conn: &Connection,
    app_data_dir: &Path,
    candidate_ids: &std::collections::HashSet<String>,
) -> Result<usize, String> {
    let flipped_after: Vec<(String, String)> = {
        let mut stmt = conn
            .prepare("SELECT id, file_path FROM photos_cache WHERE file_present = 0")
            .map_err(e)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(e)?;
        let mut flipped = Vec::new();
        for row in rows {
            match row {
                Ok((id, rel)) if candidate_ids.contains(&id) => flipped.push((id, rel)),
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        "photo_set_cache_limit: could not read an evicted row while restoring survivors ({err})"
                    );
                }
            }
        }
        flipped
    };
    let mut restored = 0usize;
    for (id, rel) in &flipped_after {
        // Flip-time re-probe under the caller's DB lock: a file that
        // vanished after the scan (removed by a concurrent pass
        // whose candidate this is not, or the evictor's own delayed
        // removal landing) must not be flipped back to present.
        if !cached_photo_any_file_present(&app_data_dir.join(rel)) {
            continue;
        }
        match conn.execute(
            // NOT EXISTS blacklist guard: a photo blacklisted while its
            // eviction removal was failing must not be flipped back to
            // present (it would re-enter rotation candidates).
            "UPDATE photos_cache SET file_present = 1 WHERE id = ?1 AND file_present = 0
             AND NOT EXISTS (SELECT 1 FROM photos_blacklist WHERE photo_id = ?1)",
            rusqlite::params![id],
        ) {
            Ok(0) => tracing::warn!(
                "photo_set_cache_limit: could not remove evicted photo file {rel}; \
                 its cache row was not in the evicted state (or it was blacklisted \
                 meanwhile), so nothing was restored"
            ),
            Ok(_) => {
                restored += 1;
                tracing::warn!(
                    "photo_set_cache_limit: could not remove evicted photo file {rel}; restored its cache row"
                );
            }
            Err(err) => tracing::warn!(
                "photo_set_cache_limit: could not remove evicted photo file {rel} \
                 and restoring its cache row also failed ({err}); bytes remain on \
                 disk with the row claiming them gone, retained for a later retry"
            ),
        }
    }
    Ok(restored)
}

/// 11. `photo_set_cache_limit`
#[tauri::command]
pub async fn photo_set_cache_limit(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
    max_bytes: u64,
) -> Result<(), String> {
    // Clamp once here: `save_max_cache_bytes` clamps for the DB, but the in-memory settings
    // mirror and the eviction below used the raw value, diverging from the stored budget.
    let max_bytes = truongpaper_core::clamp_max_cache_bytes(max_bytes);
    // DB write + in-memory mirror under one lock span (settings lock held
    // across the DB lock, the same ordering `settings_update` uses): a
    // concurrent settings update cannot re-mirror a stale value between
    // the save and the mirror assignment, and mirror readers never see
    // the new DB value paired with the old mirror (or vice versa).
    let displayed_ids = {
        let mut settings = state.settings.lock();
        let conn = state.db.lock();
        // Read the displayed ids BEFORE committing the new limit: the
        // read is fallible, and running it after `save_max_cache_bytes`
        // left the DB committed with the in-memory mirror still holding
        // the old limit when the read failed (DB and mirror diverged).
        // Reading first keeps a failure here side-effect free; once the
        // save lands, the mirror assignment below cannot fail.
        let displayed_ids = list_displayed_photo_ids(&conn).map_err(e)?;
        save_max_cache_bytes(&conn, max_bytes).map_err(e)?;
        settings.max_photo_cache_bytes = max_bytes;
        displayed_ids
    };

    // Command-side confinement before delegating to the core evictor: the
    // evictor selects rows from the DB alone, so unconfined eviction
    // candidates join the never-evict (displayed) set for this pass — their
    // rows stay present instead of being claimed and deleted through a path
    // outside the cache root (see `unconfined_evictable_photo_ids`). The
    // post-eviction restore below remains as a backstop for a path swapped
    // between this scan and the evictor's claim.
    let mut displayed_ids = displayed_ids;
    let unconfined = unconfined_evictable_photo_ids(&state.db, &state.app_data_dir);
    if !unconfined.is_empty() {
        tracing::warn!(
            "photo_set_cache_limit: {} cached photo(s) point outside the photo cache; \
             excluding them from this eviction",
            unconfined.len()
        );
        displayed_ids.extend(unconfined);
    }

    let db = Arc::clone(&state.db);
    let dir = state.app_data_dir.clone();
    // The evictor reports every claim it makes into this sink as it
    // lands, so the restore candidates below are CLAIMED-ONLY on
    // every outcome — including a part-failed eviction, where the
    // returned evicted list is lost to the `Err`. (The previous
    // pre-eviction present-row snapshot also matched rows a
    // concurrent pass claimed in the window, and this restore would
    // have flipped those back to present under the other pass.)
    let eviction_claimed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let claimed_sink = Arc::clone(&eviction_claimed);
    let evict_outcome = tokio::task::spawn_blocking(move || {
        truongpaper_core::evict_old_cached_files_preserving_history_unlocked_with_claimed(
            &db,
            &dir,
            0,
            max_bytes,
            &displayed_ids,
            &claimed_sink,
        )
    })
    .await;
    let claimed_only: std::collections::HashSet<String> =
        eviction_claimed.lock().iter().cloned().collect();
    // Restore candidates are ONLY rows this eviction claimed: on
    // success exactly the evictor's evicted set; on a part-failed
    // eviction (or a panicked task) the claimed-only sink above.
    // Rows a concurrent pass claimed in the window are never
    // restored here.
    let (candidate_ids, evict_error): (std::collections::HashSet<String>, Option<String>) =
        match &evict_outcome {
            Ok(Ok(evicted)) => (evicted.iter().cloned().collect(), None),
            Ok(Err(err)) => (claimed_only, Some(e(err))),
            Err(join_err) => (claimed_only, Some(e(join_err))),
        };
    // Restore pass — runs on every outcome, before propagating any
    // eviction error (see `restore_cache_eviction_survivors`): rows
    // this eviction claimed whose files survived a locked/failed
    // removal get their `file_present = 1` back instead of orphaning
    // their bytes. The caller holds the DB lock across the whole
    // restore, so the flip-time presence re-probe and the UPDATE are
    // atomic against this pass's own candidates.
    {
        let conn = state.db.lock();
        if let Err(err) =
            restore_cache_eviction_survivors(&conn, &state.app_data_dir, &candidate_ids)
        {
            tracing::warn!(
                "photo_set_cache_limit: could not scan evicted rows to restore survivors ({err})"
            );
            return Err(err);
        }
    }
    if let Some(err) = evict_error {
        return Err(err);
    }

    state.emit_status(&app);
    Ok(())
}

/// 12. `photo_clear_cache` (deletes non-favorite, non-displayed files; NEVER touches photos_history)
#[tauri::command]
pub async fn photo_clear_cache(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
) -> Result<(), String> {
    // User-asked cache clear: end any quiet (nothing-new) refill backoff so
    // the next rotation refills immediately instead of holding the stale
    // "nothing new" verdict over a just-emptied cache (mirrors
    // `photo_trigger_refill` / `photo_retry_now`). Generation-bumping
    // clear, so an in-flight refill cannot resurrect the entry.
    clear_quiet_filters(&state);
    let files_to_remove = {
        let conn = state.db.lock();
        let displayed_ids = list_displayed_photo_ids(&conn).map_err(e)?;
        plan_clear_cache(&conn, &state.app_data_dir, &displayed_ids).map_err(e)?
    };

    for (id, full_path) in files_to_remove {
        // Re-check under the DB lock immediately before deleting: the initial plan is
        // stale by now if the photo was favorited or assigned to a display meanwhile.
        // Claiming `file_present = 0` in the same guarded UPDATE makes check-and-claim
        // atomic against `photo_set_favorite`/assignment writers (both need this lock and
        // an evicted row is no longer a rotation candidate). Only claimed rows lose files.
        let claimed = {
            let conn = state.db.lock();
            conn.execute(
                "UPDATE photos_cache SET file_present = 0
                 WHERE id = ?1 AND file_present = 1 AND is_favorite = 0
                   AND id NOT IN (SELECT current_photo_id FROM monitor_assignments
                                  WHERE current_photo_id IS NOT NULL)",
                rusqlite::params![id],
            )
            .map_err(e)?
                > 0
        };
        if !claimed {
            continue;
        }
        let path = full_path.clone();
        // Confinement gate (mirroring the camera-settings sweep): a path
        // outside the cache root is never deleted; it reads as a removal
        // failure below, so the claimed row is restored and retried later.
        let removed = if confined_photo_delete(&path, &state.app_data_dir) {
            let db = Arc::clone(&state.db);
            let claimed_id = id.clone();
            tokio::task::spawn_blocking(move || {
                // Pre-delete recheck under the DB lock, held across the
                // deletion itself: the claim above guarded favorite /
                // displayed at claim time, but a favorite or assignment
                // landing between the claim and this blocking task's
                // run must still win — deleting under its feet would
                // remove a just-favorited (or just-displayed) photo's
                // files. Holding the lock across the removal makes the
                // recheck atomic against both writers (they need this
                // lock); a protected row skips the deletion and reads
                // as a removal failure below, so its claim is restored.
                let conn = db.lock();
                // Proceed only while the claim still holds exactly as
                // claimed: still evicted, still not a favorite, still
                // not displayed on any monitor.
                let still_claimed: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM photos_cache
                         WHERE id = ?1 AND file_present = 0 AND is_favorite = 0
                           AND id NOT IN (SELECT current_photo_id FROM monitor_assignments
                                          WHERE current_photo_id IS NOT NULL))",
                        rusqlite::params![claimed_id],
                        |r| r.get::<_, i64>(0),
                    )
                    .map(|exists| exists != 0)
                    .unwrap_or(false);
                if !still_claimed {
                    tracing::warn!(
                        "photo_clear_cache: skipping the deletion of {} — its claim no \
                         longer holds (favorited, displayed, or refilled after the claim)",
                        path.display()
                    );
                    return false;
                }
                remove_cached_photo_files_retry(&path)
            })
            .await
        } else {
            tracing::warn!(
                "photo_clear_cache: file {} is outside the photo cache; \
                 skipping its deletion",
                path.display()
            );
            Ok(false)
        };
        // `Ok(false)` means a preview/kept sibling survived even though the
        // final is gone — the final-only `exists()` check cannot see it, so
        // gate on the removal result too. Without this the sibling is
        // orphaned outside every budget while this clear reports success.
        if !matches!(removed, Ok(true)) || full_path.exists() {
            // Removal failed (locked file, permission, panic, surviving
            // sibling): restore the row like the camera-settings drop does,
            // instead of orphaning the bytes on disk with the row
            // permanently claiming the file is gone. The next clear retries it.
            let conn = state.db.lock();
            // Guarded on still-evicted: a refill/download that landed meanwhile has
            // already restored `file_present = 1` for the new bytes; an unguarded
            // restore here must not resurrect bytes this call failed to remove over
            // a row a concurrent writer now owns.
            match conn.execute(
                // NOT EXISTS blacklist guard (same as the eviction
                // restore above): a photo blacklisted meanwhile must
                // not be flipped back to present.
                "UPDATE photos_cache SET file_present = 1 WHERE id = ?1 AND file_present = 0
                 AND NOT EXISTS (SELECT 1 FROM photos_blacklist WHERE photo_id = ?1)",
                rusqlite::params![id],
            ) {
                Ok(0) => tracing::warn!(
                    "photo_clear_cache: could not remove {}; its cache row was not in the \
                     evicted state (or it was blacklisted meanwhile), so nothing was restored",
                    full_path.display()
                ),
                Ok(_) => tracing::warn!(
                    "photo_clear_cache: could not remove {}; restored its cache row",
                    full_path.display()
                ),
                Err(err) => tracing::warn!(
                    "photo_clear_cache: could not remove {} and restoring its cache row \
                     also failed ({err}); bytes remain on disk with the row claiming them \
                     gone, retained for the next clear retry",
                    full_path.display()
                ),
            }
        }
    }

    state.emit_status(&app);
    Ok(())
}

/// 13. `photo_reset_history` (one album or all, preserving on-screen ids; re-queues cached files)
#[tauri::command]
pub async fn photo_reset_history(
    app: AppHandle,
    state: State<'_, PhotoServiceState>,
    album_slug: Option<String>,
) -> Result<(), String> {
    let image_width = Some(photo_width_for_displays(&app, &state));
    {
        let mut conn = state.db.lock();
        let displayed_ids = list_displayed_photo_ids(&conn).map_err(e)?;
        let filter = PhotoFilter {
            album_slugs: album_slug.into_iter().collect(),
            featured_only: false,
            required_orientation: None,
            auto_reset_history_on_exhaustion: true,
            image_width,
        };
        reset_exhausted_filter_history(&mut conn, &filter, &displayed_ids).map_err(e)?;
    }

    if let Err(err) = photo_trigger_refill(app, state).await {
        log_trigger_refill_error(&err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_db;

    fn service() -> PhotoServiceState {
        PhotoServiceState::new(
            Arc::new(Mutex::new(test_db())),
            std::env::temp_dir().join("truongpaper-photo-cmd-test"),
            Client::new(),
            Arc::new(Mutex::new(AppSettings::default())),
        )
    }

    #[test]
    fn unconfined_evictable_ids_cover_only_existing_outside_cache_candidates() {
        let dir = std::env::temp_dir().join(format!(
            "truongpaper-photo-unconfined-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let photos = dir.join("wallpapers/photos");
        std::fs::create_dir_all(&photos).unwrap();
        std::fs::write(photos.join("confined.jpg"), b"x").unwrap();
        std::fs::write(dir.join("outside.jpg"), b"x").unwrap();

        let db = Arc::new(Mutex::new(test_db()));
        {
            let conn = db.lock();
            let insert = |id: &str, rel: String, favorite: i64| {
                conn.execute(
                    "INSERT INTO photos_cache (id, file_path, file_present, album_slug, \
                     album_url, featured, width, height, orientation, bytes, downloaded_at, \
                     last_shown_at, is_favorite) VALUES (?1, ?2, 1, 'a', 'u', 0, 10, 10, 'l', 1, 1, 1, ?3)",
                    rusqlite::params![id, rel, favorite],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO photos_history (photo_id, album_slug, featured, orientation, \
                     first_shown_at, last_shown_at) VALUES (?1, 'a', 0, 'l', 1, 1)",
                    rusqlite::params![id],
                )
                .unwrap();
            };
            insert("confined", "wallpapers/photos/confined.jpg".into(), 0);
            insert(
                "outside",
                dir.join("outside.jpg").to_string_lossy().into_owned(),
                0,
            );
            // A missing file deletes nothing: left evictable so its row can
            // be marked gone truthfully.
            insert("missing", "wallpapers/photos/missing.jpg".into(), 0);
            // A favorite is never an eviction candidate in the first place.
            insert(
                "fav-outside",
                dir.join("outside.jpg").to_string_lossy().into_owned(),
                1,
            );
        }

        assert_eq!(
            unconfined_evictable_photo_ids(&db, &dir),
            vec!["outside".to_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn eviction_survivor_restore_only_touches_claimed_candidates() {
        // Slice-97 leg: the extracted restore core runs before any
        // eviction error propagates in the command; here it is
        // exercised directly — a claimed candidate with surviving
        // bytes is restored, a claimed candidate whose file is gone
        // stays evicted, and an unclaimed flipped row (another
        // pass's claim) is never touched.
        let dir =
            std::env::temp_dir().join(format!("truongpaper-photo-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let photos = dir.join("wallpapers/photos");
        std::fs::create_dir_all(&photos).unwrap();
        std::fs::write(photos.join("survives.jpg"), b"x").unwrap();

        let conn = test_db();
        let insert = |id: &str, rel: &str, present: i64| {
            conn.execute(
                "INSERT INTO photos_cache (id, file_path, file_present, album_slug, \
                 album_url, featured, width, height, orientation, bytes, downloaded_at, \
                 last_shown_at, is_favorite) VALUES (?1, ?2, ?3, 'a', 'u', 0, 10, 10, 'l', 1, 1, 1, 0)",
                rusqlite::params![id, rel, present],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO photos_history (photo_id, album_slug, featured, orientation, \
                 first_shown_at, last_shown_at) VALUES (?1, 'a', 0, 'l', 1, 1)",
                rusqlite::params![id],
            )
            .unwrap();
        };
        insert("survives", "wallpapers/photos/survives.jpg", 0);
        insert("gone", "wallpapers/photos/gone.jpg", 0);
        insert("other-pass", "wallpapers/photos/survives.jpg", 0);

        let candidates: std::collections::HashSet<String> =
            ["survives".to_string(), "gone".to_string()]
                .into_iter()
                .collect();
        let restored = restore_cache_eviction_survivors(&conn, &dir, &candidates).unwrap();
        assert_eq!(restored, 1);
        let present = |id: &str| -> i64 {
            conn.query_row(
                "SELECT file_present FROM photos_cache WHERE id = ?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(present("survives"), 1, "claimed survivor restored");
        assert_eq!(present("gone"), 0, "claimed but file gone stays evicted");
        assert_eq!(present("other-pass"), 0, "unclaimed row is never restored");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confined_delete_treats_a_missing_photos_root_as_confined_empty() {
        let dir = std::env::temp_dir().join(format!(
            "truongpaper-photo-missing-root-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // No wallpapers/photos root at all: a missing final directly
        // under the (lexical) root is confined-empty (delete = no-op
        // success), while an escaping parent stays refused.
        let confined_missing = dir.join("wallpapers/photos/gone.jpg");
        assert!(confined_photo_delete(&confined_missing, &dir));
        let escaping = dir.join("wallpapers/photos/../../outside-gone.jpg");
        assert!(!confined_photo_delete(&escaping, &dir));
        let elsewhere = dir.join("elsewhere/gone.jpg");
        assert!(!confined_photo_delete(&elsewhere, &dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn confined_delete_refuses_dotdot_through_a_symlink_when_root_missing() {
        // `<app>/wallpapers/link/../photos` collapses lexically to the
        // photos root, but `link` is a symlink to a folder outside the
        // app dir, so physically the parent is `<outside>/../photos` —
        // outside the root. A missing-final delete there would remove
        // siblings outside the cache, so it must be refused.
        let dir = std::env::temp_dir().join(format!(
            "truongpaper-photo-symlink-dotdot-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("wallpapers")).unwrap();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        std::os::unix::fs::symlink(dir.join("outside"), dir.join("wallpapers/link")).unwrap();
        // No wallpapers/photos root: the canonical-ish branch applies.
        let through_link = dir.join("wallpapers/link/../photos/gone.jpg");
        assert!(!confined_photo_delete(&through_link, &dir));
        let plain = dir.join("wallpapers/photos/gone.jpg");
        assert!(confined_photo_delete(&plain, &dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_fetch_is_refused_by_an_exhausted_budget_without_network() {
        let mut svc = service();
        // Exhaust the window budget outright: the limited catalog fetch must
        // refuse locally (throttled) instead of walking up to 50 pages free.
        svc.limiter = Arc::new(SlidingRateLimiter::with_limits(
            0,
            std::time::Duration::from_secs(300),
        ));
        let err = tauri::async_runtime::block_on(svc.fetch_full_catalog_limited())
            .expect_err("exhausted budget must refuse the catalog fetch");
        assert!(err.is_throttle(), "expected throttled refusal, got {err}");

        // A running cooldown (after a network failure) is likewise respected:
        // refused with the remaining cooldown attached, no request made.
        let svc = service();
        svc.limiter.note_network_error();
        let err = tauri::async_runtime::block_on(svc.fetch_full_catalog_limited())
            .expect_err("cooldown must refuse the catalog fetch");
        assert!(err.is_throttle(), "expected throttled refusal, got {err}");
        assert!(
            err.retry_after().is_some(),
            "cooldown refusal must carry the remaining cooldown"
        );
    }

    #[test]
    fn preservation_row_prefers_the_exact_canonical_row_over_an_older_legacy_row() {
        fn row(slug: &str, title: &str, added_at: i64) -> SavedAlbumRow {
            SavedAlbumRow {
                album_slug: slug.to_string(),
                title: title.to_string(),
                description: None,
                category: None,
                album_url: String::new(),
                cover_thumbnail_url: None,
                cover_blurhash: None,
                image_count: None,
                is_enabled: true,
                added_at,
            }
        }
        // Legacy duplicate listed first (oldest): preservation must still
        // take the exact canonical row — the merge survivor.
        let rows = vec![
            row("Cape-Horn", "legacy title", 1),
            row("cape-horn", "canonical title", 2),
            row("other", "other", 0),
        ];
        let picked = preservation_album_row(&rows, "cape-horn").unwrap();
        assert_eq!(picked.album_slug, "cape-horn");
        assert_eq!(picked.title, "canonical title");
        // No canonical row: the first (oldest) equivalent legacy row wins —
        // it is the one the merge renames onto the canonical slug.
        let rows = vec![
            row("Cape-Horn", "older legacy", 1),
            row("CAPE-HORN", "newer legacy", 2),
        ];
        let picked = preservation_album_row(&rows, "cape-horn").unwrap();
        assert_eq!(picked.title, "older legacy");
        assert!(preservation_album_row(&rows, "nope").is_none());
    }

    #[test]
    fn preservation_row_merges_first_valid_per_field_across_spellings() {
        fn full_row(
            slug: &str,
            title: &str,
            description: Option<&str>,
            category: Option<&str>,
            album_url: &str,
            cover: Option<&str>,
            blurhash: Option<&str>,
            image_count: Option<u32>,
            added_at: i64,
        ) -> SavedAlbumRow {
            SavedAlbumRow {
                album_slug: slug.to_string(),
                title: title.to_string(),
                description: description.map(str::to_string),
                category: category.map(str::to_string),
                album_url: album_url.to_string(),
                cover_thumbnail_url: cover.map(str::to_string),
                cover_blurhash: blurhash.map(str::to_string),
                image_count,
                is_enabled: true,
                added_at,
            }
        }
        let cover = "https://photos-api.iantruongphotography.com/cover.jpg";
        let rows = vec![
            // Canonical survivor: title/description blank, count zero,
            // cover present with its own blurhash.
            full_row(
                "cape-horn",
                "  ",
                None,
                None,
                "",
                Some(cover),
                Some("hash-a"),
                Some(0),
                5,
            ),
            // Legacy twin: valid title/description/count, but a
            // different cover+blurhash that must not pair-split.
            full_row(
                "Cape-Horn",
                "Legacy Title",
                Some("legacy desc"),
                Some("nature"),
                "https://photos-api.iantruongphotography.com/album",
                Some("https://photos-api.iantruongphotography.com/other.jpg"),
                Some("hash-b"),
                Some(42),
                1,
            ),
        ];
        let merged = preservation_album_row(&rows, "cape-horn").unwrap();
        assert_eq!(merged.album_slug, "cape-horn");
        assert_eq!(merged.title, "Legacy Title");
        assert_eq!(merged.description.as_deref(), Some("legacy desc"));
        assert_eq!(merged.category.as_deref(), Some("nature"));
        assert_eq!(
            merged.album_url,
            "https://photos-api.iantruongphotography.com/album"
        );
        assert_eq!(merged.image_count, Some(42));
        // Cover stays the canonical row's, with ITS blurhash.
        assert_eq!(merged.cover_thumbnail_url.as_deref(), Some(cover));
        assert_eq!(merged.cover_blurhash.as_deref(), Some("hash-a"));
        // added_at is the canonical survivor's.
        assert_eq!(merged.added_at, 5);
        // No canonical row: the oldest legacy row leads the merge and
        // a blank cover there inherits the next twin's cover+blurhash
        // together.
        let rows = vec![
            full_row("CAPE-HORN", "Oldest", None, None, "", None, None, None, 1),
            full_row(
                "Cape-Horn",
                "Newer",
                Some("newer desc"),
                None,
                "",
                Some(cover),
                Some("hash-c"),
                Some(7),
                2,
            ),
        ];
        let merged = preservation_album_row(&rows, "cape-horn").unwrap();
        assert_eq!(merged.title, "Oldest");
        assert_eq!(merged.description.as_deref(), Some("newer desc"));
        assert_eq!(merged.cover_thumbnail_url.as_deref(), Some(cover));
        assert_eq!(merged.cover_blurhash.as_deref(), Some("hash-c"));
        assert_eq!(merged.image_count, Some(7));
        assert_eq!(merged.added_at, 1);
    }

    #[test]
    fn drawn_own_photo_counts_under_a_missing_or_none_active_span_source() {
        fn entry(active: crate::host::ActiveRuntime) -> crate::host::MonitorRuntime {
            crate::host::MonitorRuntime {
                active,
                ..Default::default()
            }
        }
        let own_photo = entry(crate::host::ActiveRuntime::Photo {
            path: Some(PathBuf::from("p.jpg")),
        });
        let none_active = entry(crate::host::ActiveRuntime::None);
        // Present-but-None-active routed entry: drawn-own.
        assert!(photo_runtime_on_drawn_entry(
            Some(&none_active),
            Some(&own_photo),
            true
        ));
        // Entryless routed entry: drawn-own (pre-existing case).
        assert!(photo_runtime_on_drawn_entry(None, Some(&own_photo), true));
        // Routed Photo entry: drawn via the span source.
        assert!(photo_runtime_on_drawn_entry(
            Some(&own_photo),
            Some(&none_active),
            true
        ));
        // Routed Scene entry: the display draws the scene, not its own
        // stale photo entry.
        let scene = entry(crate::host::ActiveRuntime::Scene(
            crate::host::SceneDescriptor {
                install_dir: PathBuf::new(),
                core_assets_dir: PathBuf::new(),
                scene_file: String::new(),
                content_revision: 0,
                user_properties_json: String::new(),
            },
        ));
        assert!(!photo_runtime_on_drawn_entry(
            Some(&scene),
            Some(&own_photo),
            true
        ));
        // No routed-other entry and no own photo: nothing drawn.
        assert!(!photo_runtime_on_drawn_entry(
            Some(&none_active),
            Some(&none_active),
            false
        ));
    }

    #[test]
    fn quiet_clear_bumps_generation_so_in_flight_refill_inserts_are_discarded() {
        let svc = service();
        svc.quiet_filters.lock().insert(
            "k".to_string(),
            (
                std::time::Instant::now() + QUIET_REFILL,
                crate::commands::settings::quiet_filter_clear_generation(),
            ),
        );
        // A refill that started before the clear captured this value;
        // after the clear it no longer matches, so its completion
        // insert is discarded instead of resurrecting the entry.
        let in_flight_capture = quiet_filter_clear_generation();
        clear_quiet_filters(&svc);
        assert!(quiet_filter_clear_generation() > in_flight_capture);
        assert_ne!(in_flight_capture, quiet_filter_clear_generation());
        assert!(svc.quiet_filters.lock().is_empty());
    }

    #[test]
    fn quiet_insert_from_a_refill_in_flight_during_clear_is_discarded() {
        // Slice-97 leg (through the prod insert helper): a refill
        // that captured its generation before a clear must not
        // resurrect the cleared entry when it completes, and its
        // non-quiet completion must not remove a post-clear entry.
        let svc = service();
        let key = "k".to_string();
        let settings_generation = crate::commands::settings::quiet_filter_clear_generation();
        let in_flight_capture = quiet_filter_clear_generation();
        clear_quiet_filters(&svc);
        insert_quiet_filter_verdict(
            &svc,
            key.clone(),
            &Ok(RefillOutcome::FilterExhaustedHoldingLast),
            settings_generation,
            in_flight_capture,
        );
        assert!(
            svc.quiet_filters.lock().is_empty(),
            "in-flight insert after the clear is discarded"
        );
        // A refill that started after the clear inserts normally...
        insert_quiet_filter_verdict(
            &svc,
            key.clone(),
            &Ok(RefillOutcome::FilterExhaustedHoldingLast),
            settings_generation,
            quiet_filter_clear_generation(),
        );
        assert!(svc.quiet_filters.lock().contains_key(&key));
        // ...and the stale in-flight refill's later non-quiet
        // completion does not remove that post-clear entry.
        insert_quiet_filter_verdict(
            &svc,
            key.clone(),
            &Ok(RefillOutcome::Offline),
            settings_generation,
            in_flight_capture,
        );
        assert!(
            svc.quiet_filters.lock().contains_key(&key),
            "stale completion must not drop the post-clear entry"
        );
    }

    #[test]
    fn a_filter_with_nothing_new_is_left_alone_by_automatic_refills() {
        let svc = service();
        let filter = PhotoFilter::default();
        svc.quiet_filters.lock().insert(
            format!("{filter:?}"),
            (
                std::time::Instant::now() + QUIET_REFILL,
                crate::commands::settings::quiet_filter_clear_generation(),
            ),
        );
        // Answered without touching the network.
        let outcome = tauri::async_runtime::block_on(svc.refill(&filter, 0, &[], false)).unwrap();
        assert_eq!(outcome, RefillOutcome::FilterExhaustedHoldingLast);
        assert_eq!(
            quiet_period(&RefillOutcome::FilterExhaustedHoldingLast),
            Some(QUIET_REFILL)
        );
        // Failed downloads (stale links) are tried again much sooner.
        assert_eq!(
            quiet_period(&RefillOutcome::RetryCapReached { unused_count: 0 }),
            Some(QUIET_AFTER_FAILED_DOWNLOADS)
        );
        assert_eq!(quiet_period(&RefillOutcome::Offline), None);
        assert_eq!(
            quiet_period(&RefillOutcome::DailyLimitReached { unused_count: 0 }),
            None
        );
    }

    #[test]
    fn photo_rotation_does_not_replace_workshop_or_playlist_scene() {
        let workshop = WallpaperSource::Workshop {
            wallpaper_id: "w".into(),
        };
        let playlist = WallpaperSource::Playlist {
            playlist_id: "p".into(),
        };
        assert!(!photo_rotation_allowed(&workshop, true, true));
        assert!(!photo_rotation_allowed(&playlist, true, false));
        assert!(!photo_rotation_allowed(&playlist, false, true));
        assert!(photo_rotation_allowed(&playlist, true, true));
        assert!(photo_rotation_allowed(
            &WallpaperSource::PhotoApi,
            false,
            false
        ));
    }

    #[test]
    fn status_reflects_filter_and_counters() {
        let svc = service();
        {
            let conn = svc.db.lock();
            save_photo_filter(&conn, FilterMode::Featured, false).unwrap();
            conn.execute("INSERT INTO photos_blacklist VALUES ('x', NULL, 1)", [])
                .unwrap();
            assign_photo_to_monitor(&conn, "DISPLAY-1", "missing").unwrap();
        }
        let status = svc.status().unwrap();
        assert_eq!(status.filter_mode, FilterMode::Featured);
        assert!(status.featured_only);
        assert_eq!(status.blacklist_count, 1);
        assert_eq!(status.history_count, 0);
        assert!(status.unused_queue.is_empty());
        assert_eq!(
            status.current_photo_by_monitor.get("DISPLAY-1"),
            Some(&None)
        );
        assert_eq!(status.rate_limit_remaining, RATE_LIMIT_MAX_REQUESTS);
        assert_eq!(status.max_cache_bytes, DEFAULT_MAX_CACHE_BYTES);

        let json = serde_json::to_value(&status).unwrap();
        for key in [
            "filterMode",
            "featuredOnly",
            "unusedQueue",
            "favoritePhotos",
            "currentPhotoByMonitor",
            "cachedBytes",
            "maxCacheBytes",
            "historyCount",
            "blacklistCount",
            "isRefilling",
            "rateLimitRemaining",
            "offline",
            "showingCachedOnly",
        ] {
            assert!(json.get(key).is_some(), "PhotoStatus missing {key}");
        }
    }

    #[test]
    fn rotation_targets() {
        let live = vec![("A".to_string(), false), ("B".to_string(), true)];
        let mut assigned = HashMap::new();
        assert_eq!(select_rotation_targets(&live, &assigned, None), live);
        assigned.insert(
            "A".to_string(),
            WallpaperSource::Workshop {
                wallpaper_id: "w".into(),
            },
        );
        assert_eq!(
            select_rotation_targets(&live, &assigned, None),
            vec![("B".to_string(), true)]
        );
        assert_eq!(
            select_rotation_targets(&live, &assigned, Some("B")),
            vec![("B".to_string(), true)]
        );
        assert_eq!(
            select_rotation_targets(&[], &assigned, Some("Z")),
            vec![("Z".to_string(), false)]
        );
        // Headless: fall back to assigned photo rows, then DISPLAY-1.
        assert!(select_rotation_targets(&[], &assigned, None).is_empty());
        assigned.insert("C".to_string(), WallpaperSource::PhotoApi);
        assert_eq!(
            select_rotation_targets(&[], &assigned, None),
            vec![("C".to_string(), false)]
        );
        assert_eq!(
            select_rotation_targets(&[], &HashMap::new(), None),
            vec![("DISPLAY-1".to_string(), false)]
        );
    }

    /// 1x1 RGBA PNG.
    const TINY_PNG: [u8; 70] = [
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 100, 96, 248, 95, 15,
        0, 2, 135, 1, 128, 235, 71, 186, 146, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    #[test]
    fn photo_rotation_repairs_cached_orientation_and_skips_a_mismatch() {
        let dir = std::env::temp_dir().join(format!(
            "truongpaper-photo-orientation-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("square.png"), TINY_PNG).unwrap();
        let mut state = service();
        state.app_data_dir = dir.clone();
        upsert_cached_photo(
            &state.db.lock(),
            &NewCachedPhoto {
                id: "square".into(),
                rel_path: "square.png".into(),
                album_slug: "album".into(),
                album_url: "https://example.com/album".into(),
                featured: true,
                fallback_used: false,
                width: 1,
                height: 2,
                bytes: TINY_PNG.len() as u64,
                downloaded_at: 1,
            },
        )
        .unwrap();
        let mut filter = PhotoFilter {
            required_orientation: Some("portrait".into()),
            ..Default::default()
        };
        assert!(state
            .rotation_candidate(&filter, &[], false)
            .unwrap()
            .is_none());
        filter.required_orientation = Some("landscape".into());
        let photo = state
            .rotation_candidate(&filter, &[], false)
            .unwrap()
            .unwrap();
        assert_eq!((photo.width, photo.height), (Some(1), Some(1)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn next_from_a_favorite_uses_fresh_photos_then_reuses_eligible_cache() {
        let dir = std::env::temp_dir().join(format!(
            "truongpaper-photo-favorite-rotation-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = service();
        state.app_data_dir = dir.clone();
        for (id, favorite, shown) in [
            ("current", true, true),
            ("favorite", true, true),
            ("cached", false, true),
            ("fresh", false, false),
        ] {
            let rel_path = format!("{id}.png");
            std::fs::write(dir.join(&rel_path), TINY_PNG).unwrap();
            let mut conn = state.db.lock();
            upsert_cached_photo(
                &conn,
                &NewCachedPhoto {
                    id: id.into(),
                    rel_path,
                    album_slug: "album".into(),
                    album_url: "https://example.com/album".into(),
                    featured: true,
                    fallback_used: false,
                    width: 1,
                    height: 1,
                    bytes: TINY_PNG.len() as u64,
                    downloaded_at: 1,
                },
            )
            .unwrap();
            if shown {
                mark_photo_shown(&mut conn, id).unwrap();
            }
            set_favorite(&conn, id, favorite).unwrap();
        }
        let mut filter = PhotoFilter {
            required_orientation: Some("landscape".into()),
            auto_reset_history_on_exhaustion: true,
            ..Default::default()
        };
        let mut displayed = vec!["current".into()];
        let pick = |filter: &PhotoFilter, displayed: &[String], prefer_favorite| {
            state
                .rotation_candidate(filter, displayed, prefer_favorite)
                .unwrap()
                .map(|photo| photo.id)
        };
        assert_eq!(pick(&filter, &displayed, false).as_deref(), Some("fresh"));
        assert_eq!(pick(&filter, &displayed, true).as_deref(), Some("favorite"));
        displayed.extend(["fresh".into(), "favorite".into()]);
        assert_eq!(pick(&filter, &displayed, false).as_deref(), Some("cached"));
        // Without "repeat", photos already on disk still rotate (only new downloads stop).
        filter.auto_reset_history_on_exhaustion = false;
        assert_eq!(pick(&filter, &displayed, false).as_deref(), Some("cached"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Seeds `n` shown favorite photos (`f00`..) with strictly increasing `last_shown_at`.
    fn seed_shown_favorites(state: &PhotoServiceState, dir: &Path, n: usize, favorite: bool) {
        for i in 0..n {
            let id = format!("f{i:02}");
            let rel_path = format!("{id}.png");
            std::fs::write(dir.join(&rel_path), TINY_PNG).unwrap();
            let mut conn = state.db.lock();
            upsert_cached_photo(
                &conn,
                &NewCachedPhoto {
                    id: id.clone(),
                    rel_path,
                    album_slug: "album".into(),
                    album_url: "https://example.com/album".into(),
                    featured: false,
                    fallback_used: false,
                    width: 1,
                    height: 1,
                    bytes: TINY_PNG.len() as u64,
                    downloaded_at: i as i64,
                },
            )
            .unwrap();
            mark_photo_shown(&mut conn, &id).unwrap();
            set_favorite(&conn, &id, favorite).unwrap();
            drop(conn);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn temp_state(tag: &str) -> (PhotoServiceState, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("truongpaper-photo-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = service();
        state.app_data_dir = dir.clone();
        (state, dir)
    }

    #[test]
    fn cached_photos_without_camera_settings_are_dropped_once() {
        let (state, dir) = temp_state("camera-settings");
        let exif = crate::photo_caption::tests::sample_exif();
        // Files live under the real cache layout (`wallpapers/photos/<id>.jpg`):
        // `read_exif_line` confines its opens to that layout.
        std::fs::create_dir_all(dir.join("wallpapers/photos")).unwrap();
        for (id, bytes) in [
            ("with-exif", exif.as_slice()),
            ("plain", TINY_PNG.as_slice()),
            ("favorite", TINY_PNG.as_slice()),
            ("on-screen", TINY_PNG.as_slice()),
        ] {
            let rel_path = format!("wallpapers/photos/{id}.jpg");
            std::fs::write(dir.join(&rel_path), bytes).unwrap();
            std::fs::write(photo_preview_path(&dir.join(&rel_path)), b"preview").unwrap();
            let conn = state.db.lock();
            upsert_cached_photo(
                &conn,
                &NewCachedPhoto {
                    id: id.into(),
                    rel_path,
                    album_slug: "album".into(),
                    album_url: "https://example.com/album".into(),
                    featured: false,
                    fallback_used: false,
                    width: 1,
                    height: 1,
                    bytes: bytes.len() as u64,
                    downloaded_at: 1,
                },
            )
            .unwrap();
        }
        {
            let conn = state.db.lock();
            set_favorite(&conn, "favorite", true).unwrap();
            assign_photo_to_monitor(&conn, "DISPLAY-1", "on-screen").unwrap();
        }

        assert_eq!(
            drop_cached_photos_without_camera_settings(&state.db, &dir),
            Ok(1)
        );
        let present = |id: &str| {
            state
                .db
                .lock()
                .query_row(
                    "SELECT file_present FROM photos_cache WHERE id = ?1",
                    [id],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
                == 1
        };
        assert!(!present("plain"));
        assert!(!dir.join("wallpapers/photos/plain.jpg").exists());
        assert!(!photo_preview_path(&dir.join("wallpapers/photos/plain.jpg")).exists());
        for kept in ["with-exif", "favorite", "on-screen"] {
            assert!(present(kept), "{kept}");
            assert!(
                dir.join(format!("wallpapers/photos/{kept}.jpg")).exists(),
                "{kept}"
            );
        }

        // Once only: a later start leaves photos without EXIF alone.
        assign_photo_to_monitor(&state.db.lock(), "DISPLAY-1", "with-exif").unwrap();
        assert_eq!(
            drop_cached_photos_without_camera_settings(&state.db, &dir),
            Ok(0)
        );
        assert!(present("on-screen"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_photos_outside_the_cache_root_are_not_dropped() {
        // Confinement-refused must not read as EXIF-less: a stored rel path
        // outside `wallpapers/photos` (same non-EXIF bytes) is skipped, its
        // row stays present, and the file outside the root survives.
        let (state, dir) = temp_state("camera-settings-unconfined");
        std::fs::create_dir_all(dir.join("wallpapers/photos")).unwrap();
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        let rel_path = "elsewhere/plain.jpg";
        std::fs::write(dir.join(rel_path), TINY_PNG).unwrap();
        {
            let conn = state.db.lock();
            upsert_cached_photo(
                &conn,
                &NewCachedPhoto {
                    id: "outside".into(),
                    rel_path: rel_path.into(),
                    album_slug: "album".into(),
                    album_url: "https://example.com/album".into(),
                    featured: false,
                    fallback_used: false,
                    width: 1,
                    height: 1,
                    bytes: TINY_PNG.len() as u64,
                    downloaded_at: 1,
                },
            )
            .unwrap();
        }
        assert_eq!(
            drop_cached_photos_without_camera_settings(&state.db, &dir),
            Ok(0)
        );
        let present: i64 = state
            .db
            .lock()
            .query_row(
                "SELECT file_present FROM photos_cache WHERE id = 'outside'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(present, 1, "unconfined rows are never claimed for dropping");
        assert!(
            dir.join(rel_path).exists(),
            "a file outside the cache root must not be deleted"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn favorites_do_not_repeat_within_the_recent_window() {
        let (state, dir) = temp_state("recent-window");
        seed_shown_favorites(&state, &dir, 5, true);
        let filter = PhotoFilter::default();
        // Rotate 12 times through 5 favorites, showing each pick like the real flow.
        let mut shown: Vec<String> = Vec::new();
        let mut displayed: Vec<String> = Vec::new();
        for _ in 0..12 {
            let item = state
                .rotation_candidate(&filter, &displayed, true)
                .unwrap()
                .expect("a favorite is always available");
            mark_photo_shown(&mut state.db.lock(), &item.id).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
            displayed = vec![item.id.clone()];
            shown.push(item.id);
        }
        // Pool of 5 -> window of 4: no id repeats within any 5 consecutive picks.
        for w in shown.windows(5) {
            let mut ids = w.to_vec();
            ids.sort();
            ids.dedup();
            assert_eq!(ids.len(), 5, "repeat inside window: {shown:?}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn small_pools_still_rotate() {
        let (state, dir) = temp_state("small-pool");
        seed_shown_favorites(&state, &dir, 2, true);
        let filter = PhotoFilter::default();
        let mut displayed = vec!["f01".to_string()];
        let mut picks = Vec::new();
        for _ in 0..4 {
            let item = state
                .rotation_candidate(&filter, &displayed, true)
                .unwrap()
                .expect("two favorites keep rotating");
            mark_photo_shown(&mut state.db.lock(), &item.id).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
            displayed = vec![item.id.clone()];
            picks.push(item.id);
        }
        assert_eq!(picks, ["f00", "f01", "f00", "f01"]);
        // A single favorite that is on screen is still served rather than emptying the pool.
        let (single, dir1) = temp_state("single-pool");
        seed_shown_favorites(&single, &dir1, 1, true);
        assert!(single
            .rotation_candidate(&filter, &[], true)
            .unwrap()
            .is_some());
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(dir1).unwrap();
    }

    #[test]
    fn daily_budget_applies_once_enough_photos_are_cached() {
        let (state, dir) = temp_state("daily-budget");
        let filter = PhotoFilter::default();
        assert_eq!(state.settings.lock().photo_downloads_per_day, 48);
        assert_eq!(state.download_budget(&filter), 48);
        {
            let conn = state.db.lock();
            for _ in 0..48 {
                record_photo_download(&conn, &local_day()).unwrap();
            }
        }
        // Budget spent, nothing on disk yet: still enough to have a few photos to rotate.
        assert_eq!(state.download_budget(&filter), MIN_CACHED_PHOTOS);
        seed_shown_favorites(&state, &dir, 2, false);
        assert_eq!(state.download_budget(&filter), 1);
        // With MIN_CACHED_PHOTOS on disk, Next and automatic rotation download nothing more
        // today and rotate through what is cached.
        seed_shown_favorites(&state, &dir, MIN_CACHED_PHOTOS, false);
        assert_eq!(state.download_budget(&filter), 0);
        assert!(state
            .rotation_candidate(&filter, &[], false)
            .unwrap()
            .is_some());
        // "Unlimited" stays available as an explicit choice.
        state.settings.lock().photo_downloads_per_day = 0;
        assert_eq!(state.download_budget(&filter), usize::MAX);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn monitor(id: &str, x: i32, width: u32, height: u32) -> LiveMonitor {
        LiveMonitor {
            id: id.into(),
            name: id.into(),
            width,
            height,
            x,
            y: 0,
            scale_factor: 1.0,
            is_primary: x == 0,
        }
    }

    #[test]
    fn width_tier_follows_the_displays_that_show_photos() {
        let photo_playlist = Playlist {
            playlist_id: "photos".into(),
            name: "Photos".into(),
            mode: crate::models::PlaylistMode::Mixed,
            interval_seconds: 600,
            items: vec![PlaylistItem::PhotoApiDraw],
            transition: None,
        };
        let workshop_only = Playlist {
            playlist_id: "scenes".into(),
            mode: crate::models::PlaylistMode::WorkshopOnly,
            ..photo_playlist.clone()
        };
        let playlists = [photo_playlist, workshop_only];
        let laptop = monitor("LAPTOP", 0, 3024, 1964); // HiDPI panel, physical pixels
        let portrait = monitor("SIDE", 3024, 1440, 2560);
        let wide = monitor("WIDE", 4464, 5120, 2160);
        let tier = |monitors: &[LiveMonitor], sources: &[(&str, WallpaperSource)], span| {
            let sources: HashMap<String, WallpaperSource> = sources
                .iter()
                .map(|(id, s)| (id.to_string(), s.clone()))
                .collect();
            photo_width_tier(&photo_display_sizes(monitors, &sources, &playlists, span))
        };
        let scene = WallpaperSource::Workshop {
            wallpaper_id: "w".into(),
        };
        let playlist = |id: &str| WallpaperSource::Playlist {
            playlist_id: id.into(),
        };

        assert_eq!(tier(&[], &[], false), 3840, "unknown displays");
        assert_eq!(tier(&[monitor("HD", 0, 1920, 1080)], &[], false), 2560);
        assert_eq!(tier(std::slice::from_ref(&laptop), &[], false), 3840);
        // A portrait display needs 1.5x its height: 3840.
        assert_eq!(
            tier(
                &[monitor("HD", 0, 1920, 1080), portrait.clone()],
                &[],
                false
            ),
            3840
        );
        // The 5K display shows a scene: only the photo displays count.
        let all = [laptop.clone(), portrait.clone(), wide.clone()];
        assert_eq!(tier(&all, &[], false), 5120);
        assert_eq!(tier(&all, &[("WIDE", scene.clone())], false), 3840);
        assert_eq!(tier(&all, &[("WIDE", playlist("photos"))], false), 5120);
        assert_eq!(tier(&all, &[("WIDE", playlist("scenes"))], false), 3840);
        // No display shows photos yet (a refill from the Photography page): all displays count.
        assert_eq!(
            tier(
                &[monitor("HD", 0, 1920, 1080)],
                &[("HD", scene.clone())],
                false
            ),
            2560
        );
        // Span: one photo across the union of the displays.
        let pair = [monitor("A", 0, 1920, 1080), monitor("B", 1920, 1920, 1080)];
        assert_eq!(
            photo_display_sizes(&pair, &HashMap::new(), &[], true),
            [(3840, 1080)]
        );
        assert_eq!(tier(&pair, &[], true), 3840);
        assert_eq!(tier(&pair, &[], false), 2560);
    }

    #[test]
    fn next_reuses_cached_photos_once_every_photo_was_shown() {
        // Every photo was shown and "repeat" is off: Next still shuffles what is on disk
        // instead of leaving the display empty (new downloads are limited per day).
        let (state, dir) = temp_state("reuse-cached");
        seed_shown_favorites(&state, &dir, 3, false);
        let filter = PhotoFilter {
            auto_reset_history_on_exhaustion: false,
            ..Default::default()
        };
        let displayed = vec!["f02".to_string()];
        let item = state
            .rotation_candidate(&filter, &displayed, false)
            .unwrap()
            .expect("a previously shown photo is reused");
        // The two most recent (f01, f02) are held back.
        assert_eq!(item.id, "f00");

        // Status reports offline + cached-only once a network error was recorded.
        assert!(!state.status().unwrap().offline);
        state.limiter.note_network_error();
        let status = state.status().unwrap();
        assert!(status.offline && status.showing_cached_only);
        state.limiter.note_success();
        assert!(!state.status().unwrap().offline);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn photos_are_decoded_before_history_only_when_the_renderer_is_attached() {
        let dir =
            std::env::temp_dir().join(format!("truongpaper-photo-decode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("ok.png");
        let bad = dir.join("bad.jpg");
        std::fs::write(&good, TINY_PNG).unwrap();
        std::fs::write(&bad, b"not a jpeg").unwrap();

        // No renderer: nothing is decoded, history is recorded as before.
        assert!(decode_photo_for_display(false, &bad, None)
            .unwrap()
            .is_none());
        assert!(
            decode_photo_for_display(false, &dir.join("missing.jpg"), None)
                .unwrap()
                .is_none()
        );

        // Renderer attached: decode first; a failure means "do not mark shown".
        let img = decode_photo_for_display(true, &good, None)
            .unwrap()
            .unwrap();
        assert_eq!((img.width, img.height), (1, 1));
        assert_eq!(img.pixels.len(), 4);
        assert!(decode_photo_for_display(true, &bad, None).is_err());
        assert!(decode_photo_for_display(true, &dir.join("missing.jpg"), None).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn undecodable_photos_leave_the_queue_without_entering_history() {
        let svc = service();
        let conn = svc.db.lock();
        upsert_cached_photo(
            &conn,
            &NewCachedPhoto {
                id: "corrupt".into(),
                rel_path: "photos/corrupt.jpg".into(),
                album_slug: "a".into(),
                album_url: "https://example.invalid/a".into(),
                featured: false,
                fallback_used: false,
                width: 1920,
                height: 1080,
                bytes: 10,
                downloaded_at: 1,
            },
        )
        .unwrap();
        let item = query_photo_item_by_id(&conn, &svc.app_data_dir, "corrupt")
            .unwrap()
            .unwrap();
        let unused = |conn: &Connection| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM photos_cache WHERE id = 'corrupt' AND file_present = 1",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(unused(&conn), 1);
        let path = evict_undecodable_photo(&conn, &item).unwrap();
        assert_eq!(path, PathBuf::from(&item.file_path));
        assert_eq!(unused(&conn), 0, "never popped again");
        let history: i64 = conn
            .query_row("SELECT COUNT(*) FROM photos_history", [], |r| r.get(0))
            .unwrap();
        assert_eq!(history, 0, "it was never shown");
    }
}
