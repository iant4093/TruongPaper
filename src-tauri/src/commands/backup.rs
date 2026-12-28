//! `backup_export` / `backup_import`: one JSON file with the user's settings,
//! playlists, favorites and per-wallpaper customization. Wallpaper files, Steam account data and
//! secrets are never part of it.

use crate::db;
use crate::models::{IpcFitMode, Playlist, UniversalAdjustments, WallpaperPreset, WallpaperSource};
use crate::state::AppState;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, State};
use truongpaper_core::{now_ms, SavedAlbumRow, SavedAlbumUpsert};

pub const BACKUP_FORMAT: &str = "truongpaper-backup";
pub const BACKUP_VERSION: u32 = 1;
/// Largest backup file `backup_import` reads.
pub const MAX_BACKUP_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupSummary {
    pub settings: bool,
    pub playlists: usize,
    pub favorites: usize,
    pub wallpapers: usize,
    pub missing_workshop_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryIndexEntry {
    pub wallpaper_id: String,
    pub title: String,
    #[serde(default)]
    pub workshop_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedAlbumBackup {
    pub album_slug: String,
    pub title: String,
    pub album_url: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub cover_thumbnail_url: Option<String>,
    #[serde(default)]
    pub image_count: Option<u32>,
    #[serde(default = "default_true")]
    pub is_enabled: bool,
}

fn default_true() -> bool {
    true
}

/// The backup document. Every collection defaults to empty so older/partial files load.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Backup {
    pub format: String,
    pub version: u32,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub settings: Option<Value>,
    #[serde(default)]
    pub playlists: Vec<Playlist>,
    #[serde(default)]
    pub monitor_sources: BTreeMap<String, WallpaperSource>,
    #[serde(default)]
    pub favorites: Vec<String>,
    #[serde(default)]
    pub saved_albums: Vec<SavedAlbumBackup>,
    #[serde(default)]
    pub photo_favorites: Vec<String>,
    /// Photography's "Photos from" choice (stored apart from the settings object).
    #[serde(default)]
    pub photo_filter: Option<PhotoFilterBackup>,
    #[serde(default)]
    pub wallpaper_properties: BTreeMap<String, Map<String, Value>>,
    #[serde(default)]
    pub wallpaper_adjustments: BTreeMap<String, UniversalAdjustments>,
    #[serde(default)]
    pub wallpaper_presets: BTreeMap<String, Vec<WallpaperPreset>>,
    #[serde(default)]
    pub library_index: Vec<LibraryIndexEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhotoFilterBackup {
    pub mode: truongpaper_core::FilterMode,
    pub featured_only: bool,
}

fn album_backup(row: &SavedAlbumRow) -> SavedAlbumBackup {
    SavedAlbumBackup {
        album_slug: row.album_slug.clone(),
        title: row.title.clone(),
        album_url: row.album_url.clone(),
        description: row.description.clone(),
        category: row.category.clone(),
        cover_thumbnail_url: row.cover_thumbnail_url.clone(),
        image_count: row.image_count,
        is_enabled: row.is_enabled,
    }
}

fn s(err: impl std::fmt::Display) -> String {
    err.to_string()
}

const PENDING_WORKSHOP: &str = "backup_pending_workshop";

/// Only the missing items travel forward, never an entire second copy of
/// settings or playlists. The display value at import guards later choices.
#[derive(Serialize, Deserialize)]
struct PendingItem {
    entry: LibraryIndexEntry,
    favorite: bool,
    properties: Option<Map<String, Value>>,
    adjustments: Option<UniversalAdjustments>,
    presets: Vec<WallpaperPreset>,
    displays: BTreeMap<String, Option<WallpaperSource>>,
}

type PendingItems = BTreeMap<String, PendingItem>;

fn pending_items(conn: &Connection) -> Result<PendingItems, String> {
    Ok(truongpaper_core::get_setting(conn, PENDING_WORKSHOP)
        .map_err(s)?
        .unwrap_or_default())
}

/// A legacy display may appear only in the list of downloads still to come.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn pending_display_ids(
    conn: &Connection,
) -> truongpaper_core::CoreResult<HashSet<String>> {
    let pending =
        truongpaper_core::get_setting::<PendingItems>(conn, PENDING_WORKSHOP)?.unwrap_or_default();
    Ok(pending
        .into_values()
        .flat_map(|item| item.displays.into_keys())
        .collect())
}

/// Translate legacy Mac names before the connected-display check and before
/// creating deferred Workshop assignments. Explicit UUID entries take priority.
#[cfg(any(target_os = "macos", test))]
fn remap_backup_displays(backup: &mut Backup, renames: &[(String, String)]) {
    let mut captions = backup
        .settings
        .as_mut()
        .and_then(|s| s.get_mut("photoCaptionByMonitor"))
        .and_then(Value::as_object_mut);
    for (old, new) in renames {
        let twin = format!("{old} #2");
        if backup.monitor_sources.contains_key(&twin)
            || captions.as_ref().is_some_and(|map| map.contains_key(&twin))
        {
            continue;
        }
        if let Some(source) = backup.monitor_sources.remove(old) {
            backup.monitor_sources.entry(new.clone()).or_insert(source);
        }
        if let Some(map) = captions.as_mut() {
            if let Some(parts) = map.remove(old) {
                map.entry(new.clone()).or_insert(parts);
            }
        }
    }
}

/// The backup may have been imported with this panel disconnected. Move its
/// deferred choice in the same transaction as the saved fallback it guards.
pub(crate) fn migrate_pending_displays(
    conn: &Connection,
    renames: &[(String, String)],
) -> truongpaper_core::CoreResult<usize> {
    let Some(mut pending) = truongpaper_core::get_setting::<PendingItems>(conn, PENDING_WORKSHOP)?
    else {
        return Ok(0);
    };
    let mut moved = 0;
    for (old, new) in renames.iter().filter(|(old, new)| old != new) {
        let assigned = pending.values().any(|item| item.displays.contains_key(new))
            || conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM monitor_assignments WHERE monitor_id = ?1)",
                [new],
                |r| r.get::<_, bool>(0),
            )?;
        for item in pending.values_mut() {
            if let Some(previous) = item.displays.remove(old) {
                if !assigned {
                    item.displays.insert(new.clone(), previous);
                }
                moved += 1;
            }
        }
    }
    if moved > 0 {
        truongpaper_core::set_setting(conn, PENDING_WORKSHOP, &pending)?;
    }
    Ok(moved)
}

/// A later explicit apply or Next wins even when it ends on the same source.
pub(crate) fn forget_pending_display(conn: &Connection, monitor_id: &str) {
    // Registration may already have removed the pending item while a favorite
    // was decoding. Invalidate its staged apply even for Photos → Photos.
    if let Some(count) = DISPLAY_COMMITS.lock().get_mut(monitor_id) {
        *count = count.wrapping_add(1);
    }
    let Ok(mut pending) = pending_items(conn) else {
        return;
    };
    let mut changed = false;
    for item in pending.values_mut() {
        changed |= item.displays.remove(monitor_id).is_some();
    }
    if changed {
        if let Err(err) = truongpaper_core::set_setting(conn, PENDING_WORKSHOP, &pending) {
            tracing::warn!("could not clear restored display choice: {err}");
        }
    }
}

/// Builds the backup from the database and the current settings (as JSON).
pub fn build_backup(conn: &Connection, settings: Value) -> Result<Backup, String> {
    let rows = db::list_wallpapers(conn)?;
    let mut backup = Backup {
        format: BACKUP_FORMAT.into(),
        version: BACKUP_VERSION,
        created_at: now_ms(),
        settings: Some(settings),
        playlists: db::list_playlists(conn)?,
        monitor_sources: db::monitor_sources(conn)?.into_iter().collect(),
        favorites: db::list_wallpaper_favorites(conn)?,
        saved_albums: truongpaper_core::list_saved_albums(conn)
            .map_err(s)?
            .iter()
            .map(album_backup)
            .collect(),
        photo_favorites: Vec::new(),
        photo_filter: truongpaper_core::load_photo_settings(conn)
            .ok()
            .map(|p| PhotoFilterBackup {
                mode: p.filter_mode,
                featured_only: p.featured_only,
            }),
        wallpaper_properties: BTreeMap::new(),
        wallpaper_adjustments: BTreeMap::new(),
        wallpaper_presets: BTreeMap::new(),
        library_index: Vec::new(),
    };
    let mut stmt = conn
        .prepare("SELECT id FROM photos_cache WHERE is_favorite = 1 ORDER BY id")
        .map_err(s)?;
    backup.photo_favorites = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(s)?
        .collect::<Result<_, _>>()
        .map_err(s)?;
    backup.photo_favorites.extend(
        truongpaper_core::get_setting::<Vec<String>>(
            conn,
            truongpaper_core::SETTING_PENDING_FAVORITES,
        )
        .map_err(s)?
        .unwrap_or_default(),
    );
    backup.photo_favorites.sort();
    backup.photo_favorites.dedup();
    let waiting = pending_items(conn)?;
    backup.favorites.retain(|id| !waiting.contains_key(id));
    for row in &rows {
        let id = row.wallpaper_id.clone();
        if waiting.contains_key(&id) {
            continue;
        }
        backup.library_index.push(LibraryIndexEntry {
            wallpaper_id: id.clone(),
            title: row.title.clone(),
            workshop_id: row.workshop_id.clone(),
        });
        let props = row.user_properties();
        if !props.is_empty() {
            backup.wallpaper_properties.insert(id.clone(), props);
        }
        let stored: Value = serde_json::from_str(&row.adjustments_json).unwrap_or(Value::Null);
        if stored.as_object().is_some_and(|o| !o.is_empty()) {
            backup
                .wallpaper_adjustments
                .insert(id.clone(), row.adjustments(IpcFitMode::Fill));
        }
        let presets = list_presets(conn, &id)?;
        if !presets.is_empty() {
            backup.wallpaper_presets.insert(id, presets);
        }
    }
    for (id, pending) in waiting {
        backup.library_index.push(pending.entry);
        if pending.favorite {
            backup.favorites.push(id.clone());
        }
        if let Some(props) = pending.properties {
            backup.wallpaper_properties.insert(id.clone(), props);
        }
        if let Some(adj) = pending.adjustments {
            backup.wallpaper_adjustments.insert(id.clone(), adj);
        }
        if !pending.presets.is_empty() {
            backup.wallpaper_presets.insert(id.clone(), pending.presets);
        }
        for (monitor, previous) in pending.displays {
            if backup.monitor_sources.get(&monitor) == previous.as_ref() {
                backup.monitor_sources.insert(
                    monitor,
                    WallpaperSource::Workshop {
                        wallpaper_id: id.clone(),
                    },
                );
            }
        }
    }
    Ok(backup)
}

pub(crate) fn list_presets(
    conn: &Connection,
    wallpaper_id: &str,
) -> Result<Vec<WallpaperPreset>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT preset_id, preset_name, user_properties_json, adjustments_json
             FROM wallpaper_presets WHERE wallpaper_id = ?1 ORDER BY created_at, preset_id",
        )
        .map_err(s)?;
    let rows = stmt
        .query_map([wallpaper_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(s)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(s)?;
    Ok(rows
        .into_iter()
        .map(|(preset_id, name, props, adj)| WallpaperPreset {
            preset_id,
            wallpaper_id: wallpaper_id.to_string(),
            name,
            properties: serde_json::from_str(&props).unwrap_or_default(),
            adjustments: UniversalAdjustments::from_stored_json(&adj, IpcFitMode::Fill),
        })
        .collect())
}

/// Parses and validates backup text (size cap, format, version).
pub fn parse_backup(text: &str) -> Result<Backup, String> {
    if text.len() as u64 > MAX_BACKUP_BYTES {
        return Err("Backup file is larger than 10 MB".into());
    }
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("Not a TruongPaper backup: {e}"))?;
    if value.get("format").and_then(Value::as_str) != Some(BACKUP_FORMAT) {
        return Err("Not a TruongPaper backup (unknown format)".into());
    }
    match value.get("version").and_then(Value::as_u64) {
        Some(v) if v == u64::from(BACKUP_VERSION) => {}
        Some(v) => return Err(format!("Unsupported backup version {v}")),
        None => return Err("Backup has no version".into()),
    }
    serde_json::from_value(value).map_err(|e| format!("Invalid backup: {e}"))
}

// A click can arrive after staging, or finish while a restore is queued
// behind its display lock. Track both without cancelling newer queued clicks.
static DISPLAY_COMMITS: parking_lot::Mutex<BTreeMap<String, u64>> =
    parking_lot::const_mutex(BTreeMap::new());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreTicket {
    requested: u64,
    committed: u64,
}

fn restore_ticket(monitor: &str) -> RestoreTicket {
    RestoreTicket {
        requested: crate::commands::monitor::apply_version(monitor),
        committed: *DISPLAY_COMMITS
            .lock()
            .entry(monitor.to_owned())
            .or_default(),
    }
}

/// Live displays are committed by apply_source only after launch succeeds.
/// Disconnected displays have no runtime and can be persisted immediately.
pub type AppliedSources = Vec<(String, WallpaperSource, Option<RestoreTicket>)>;

#[derive(Default)]
struct RestoreContext {
    live: HashSet<String>,
    offline: HashSet<String>,
}

fn stage_source(
    conn: &Connection,
    monitor: &str,
    source: &WallpaperSource,
    connected: bool,
    applied: &mut AppliedSources,
) -> Result<(), String> {
    let version = if connected {
        Some(restore_ticket(monitor))
    } else {
        db::set_monitor_source(conn, monitor, source)?;
        None
    };
    applied.push((monitor.to_owned(), source.clone(), version));
    Ok(())
}

fn apply_wallpaper_data(
    conn: &Connection,
    id: &str,
    favorite: bool,
    properties: Option<&Map<String, Value>>,
    adjustments: Option<&UniversalAdjustments>,
    presets: &[WallpaperPreset],
) -> Result<(), String> {
    if favorite {
        db::set_wallpaper_favorite(conn, id, true)?;
    }
    if let Some(props) = properties {
        conn.execute(
            "UPDATE wallpaper_configs SET user_properties_json = ?1, updated_at = ?2
                 WHERE wallpaper_id = ?3",
            params![serde_json::to_string(props).map_err(s)?, now_ms(), id],
        )
        .map_err(s)?;
    }
    if let Some(adj) = adjustments {
        db::set_adjustments(conn, id, &adj.sanitized())?;
    }
    for p in presets {
        let name = p.name.trim();
        if name.is_empty() || name.len() > 128 || p.preset_id.is_empty() {
            continue;
        }
        conn.execute(
            "INSERT OR IGNORE INTO wallpaper_presets
                    (preset_id, wallpaper_id, preset_name, user_properties_json,
                     adjustments_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                p.preset_id,
                id,
                name,
                serde_json::to_string(&p.properties).map_err(s)?,
                serde_json::to_string(&p.adjustments.sanitized()).map_err(s)?,
                now_ms(),
            ],
        )
        .map_err(s)?;
    }
    Ok(())
}

/// Called in the same SQLite transaction as registration, for both Refresh
/// library and completed downloads. A failed replay leaves the item pending.
pub(super) fn restore_registered<'a>(
    conn: &Connection,
    ids: impl IntoIterator<Item = &'a str>,
    host: &crate::host::WallpaperHost,
) -> Result<AppliedSources, String> {
    let mut pending = pending_items(conn)?;
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let before = pending.len();
    let mut applied = Vec::new();
    for id in ids {
        let Some(item) = pending.remove(id) else {
            continue;
        };
        apply_wallpaper_data(
            conn,
            id,
            item.favorite,
            item.properties.as_ref(),
            item.adjustments.as_ref(),
            &item.presets,
        )?;
        let current = db::monitor_sources(conn)?;
        for (monitor, previous) in item.displays {
            if current.get(&monitor) == previous.as_ref() {
                let source = WallpaperSource::Workshop {
                    wallpaper_id: id.to_owned(),
                };
                stage_source(
                    conn,
                    &monitor,
                    &source,
                    // Restoring a saved volume can create a placeholder for an
                    // unplugged display. Only a real runtime has a generation.
                    host.monitor(&monitor).is_some_and(|rt| rt.generation != 0),
                    &mut applied,
                )?;
            }
        }
    }
    if pending.len() != before {
        truongpaper_core::set_setting(conn, PENDING_WORKSHOP, &pending).map_err(s)?;
    }
    Ok(applied)
}

/// Applies everything except settings. Returns the summary (`settings = false`) and the monitor
/// sources that were stored.
pub fn apply_backup(
    conn: &Connection,
    backup: &Backup,
) -> Result<(BackupSummary, AppliedSources), String> {
    apply_backup_in(conn, backup, &RestoreContext::default())
}

fn apply_backup_in(
    conn: &Connection,
    backup: &Backup,
    context: &RestoreContext,
) -> Result<(BackupSummary, AppliedSources), String> {
    let existing: BTreeSet<String> = db::list_wallpapers(conn)?
        .into_iter()
        .map(|r| r.wallpaper_id)
        .filter(|id| !context.offline.contains(id))
        .collect();
    let mut summary = BackupSummary::default();

    for p in &backup.playlists {
        match db::save_playlist(conn, p.clone()) {
            Ok(_) => summary.playlists += 1,
            Err(err) => tracing::warn!("backup import: playlist skipped: {err}"),
        }
    }
    let favorites: HashSet<_> = backup.favorites.iter().collect();
    for id in &existing {
        let favorite = favorites.contains(id);
        let props = backup.wallpaper_properties.get(id);
        let adj = backup.wallpaper_adjustments.get(id);
        let presets = backup
            .wallpaper_presets
            .get(id)
            .map_or(&[][..], Vec::as_slice);
        apply_wallpaper_data(conn, id, favorite, props, adj, presets)?;
        summary.favorites += usize::from(favorite);
        summary.wallpapers += usize::from(props.is_some() || adj.is_some());
    }

    let known_playlists: BTreeSet<String> = db::list_playlists(conn)?
        .into_iter()
        .map(|p| p.playlist_id)
        .collect();
    let mut applied_sources = Vec::new();
    for (monitor, source) in &backup.monitor_sources {
        let ok = match source {
            WallpaperSource::PhotoApi | WallpaperSource::None => true,
            WallpaperSource::Workshop { wallpaper_id } => existing.contains(wallpaper_id),
            WallpaperSource::Playlist { playlist_id } => known_playlists.contains(playlist_id),
        };
        if ok && !monitor.trim().is_empty() && monitor.len() <= 256 {
            stage_source(
                conn,
                monitor,
                source,
                context.live.contains(monitor),
                &mut applied_sources,
            )?;
        }
    }
    for album in &backup.saved_albums {
        if album.album_slug.is_empty() || album.album_url.is_empty() {
            continue;
        }
        truongpaper_core::upsert_saved_album(
            conn,
            &SavedAlbumUpsert {
                album_slug: album.album_slug.clone(),
                title: album.title.clone(),
                description: album.description.clone(),
                category: album.category.clone(),
                album_url: album.album_url.clone(),
                cover_thumbnail_url: album.cover_thumbnail_url.clone(),
                cover_blurhash: None,
                image_count: album.image_count,
                added_at: now_ms(),
            },
        )
        .map_err(s)?;
        let _ = truongpaper_core::set_album_enabled(conn, &album.album_slug, album.is_enabled);
    }
    for id in backup.photo_favorites.iter().take(10_000) {
        if !id.trim().is_empty() && id.len() <= 256 {
            truongpaper_core::restore_favorite(conn, id).map_err(s)?;
        }
    }
    if let Some(filter) = &backup.photo_filter {
        truongpaper_core::save_photo_filter(conn, filter.mode, filter.featured_only).map_err(s)?;
    }

    let current = db::monitor_sources(conn)?;
    let mut pending = pending_items(conn)?;
    pending.retain(|id, _| !existing.contains(id));
    for p in pending.values_mut() {
        p.displays
            .retain(|id, _| !backup.monitor_sources.contains_key(id));
    }
    let mut missing = BTreeSet::new();
    for entry in &backup.library_index {
        let id = &entry.wallpaper_id;
        let Some(workshop_id) = entry.workshop_id.as_ref().filter(|v| !v.trim().is_empty()) else {
            continue;
        };
        if existing.contains(id) || id != &format!("workshop:{workshop_id}") {
            continue;
        }
        missing.insert(workshop_id.clone());
        let displays = backup.monitor_sources.iter()
            .filter(|(m, src)| !m.trim().is_empty() && m.len() <= 256 &&
                matches!(src, WallpaperSource::Workshop { wallpaper_id } if wallpaper_id == id))
            .map(|(m, _)| (m.clone(), current.get(m).cloned())).collect();
        pending.insert(
            id.clone(),
            PendingItem {
                entry: entry.clone(),
                favorite: favorites.contains(id),
                properties: backup.wallpaper_properties.get(id).cloned(),
                adjustments: backup.wallpaper_adjustments.get(id).copied(),
                presets: backup
                    .wallpaper_presets
                    .get(id)
                    .cloned()
                    .unwrap_or_default(),
                displays,
            },
        );
    }
    truongpaper_core::set_setting(conn, PENDING_WORKSHOP, &pending).map_err(s)?;
    summary.missing_workshop_ids = missing.into_iter().collect();
    Ok((summary, applied_sources))
}

/// Applies a backup inside one transaction; any error rolls everything back.
pub fn apply_backup_atomic(
    conn: &Connection,
    backup: &Backup,
) -> Result<(BackupSummary, AppliedSources), String> {
    apply_backup_atomic_in(conn, backup, &RestoreContext::default())
}

fn apply_backup_atomic_in(
    conn: &Connection,
    backup: &Backup,
    context: &RestoreContext,
) -> Result<(BackupSummary, AppliedSources), String> {
    let tx = conn.unchecked_transaction().map_err(s)?;
    let applied = apply_backup_in(&tx, backup, context)?;
    tx.commit().map_err(s)?;
    Ok(applied)
}

/// How many `truongpaper.db.pre-import-*.bak` snapshots are kept.
const KEEP_PRE_IMPORT_BACKUPS: usize = 3;
const PRE_IMPORT_PREFIX: &str = "truongpaper.db.pre-import-";

/// Deletes all but the newest `keep` pre-import snapshots in `dir` (newest = largest timestamp).
pub fn prune_backups(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut found: Vec<(i64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let stamp = name
                .strip_prefix(PRE_IMPORT_PREFIX)?
                .strip_suffix(".bak")?
                .parse::<i64>()
                .ok()?;
            Some((stamp, entry.path()))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in found.into_iter().skip(keep) {
        let _ = std::fs::remove_file(path);
    }
}

/// Snapshot of the live database next to it before an import rewrites it.
fn backup_database(conn: &Connection, dir: &Path) -> Result<PathBuf, String> {
    let target = dir.join(format!("{PRE_IMPORT_PREFIX}{}.bak", now_ms()));
    let _ = std::fs::create_dir_all(dir);
    conn.execute("VACUUM INTO ?1", [target.to_string_lossy().as_ref()])
        .map_err(|e| format!("Could not back up the database before import: {e}"))?;
    Ok(target)
}

fn write_export(target: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    if bytes.len() as u64 > MAX_BACKUP_BYTES {
        return Err(
            "The export exceeds the 10 MB import limit. Your previous file was kept.".into(),
        );
    }
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let write = || -> std::io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(target)?;
        Ok(())
    };
    write().map_err(|e| format!("Could not write {}: {e}", target.display()))
}

#[tauri::command]
pub async fn backup_export(
    state: State<'_, AppState>,
    path: String,
) -> Result<BackupSummary, String> {
    if path.trim().is_empty() {
        return Err("Choose a file for the backup".into());
    }
    let settings = serde_json::to_value(&*state.settings.lock()).map_err(s)?;
    let backup = {
        let conn = state.db.lock();
        build_backup(&conn, settings)?
    };
    let target = PathBuf::from(path);
    let summary = BackupSummary {
        settings: true,
        playlists: backup.playlists.len(),
        favorites: backup.favorites.len(),
        wallpapers: backup.library_index.len(),
        missing_workshop_ids: Vec::new(),
    };
    tokio::task::spawn_blocking(move || {
        let mut bytes = serde_json::to_vec_pretty(&backup).map_err(s)?;
        if bytes.len() as u64 > MAX_BACKUP_BYTES {
            bytes = serde_json::to_vec(&backup).map_err(s)?;
        }
        write_export(&target, &bytes)
    })
    .await
    .map_err(s)??;
    Ok(summary)
}

/// Every saved preset, keyed by wallpaper id.
#[tauri::command]
pub async fn wallpaper_list_presets(
    state: State<'_, AppState>,
) -> Result<BTreeMap<String, Vec<WallpaperPreset>>, String> {
    let conn = state.db.lock();
    list_all_presets(&conn)
}

pub(crate) fn list_all_presets(
    conn: &Connection,
) -> Result<BTreeMap<String, Vec<WallpaperPreset>>, String> {
    let mut stmt = conn
        .prepare("SELECT DISTINCT wallpaper_id FROM wallpaper_presets ORDER BY wallpaper_id")
        .map_err(s)?;
    let ids = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(s)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(s)?;
    let mut out = BTreeMap::new();
    for id in ids {
        let presets = list_presets(conn, &id)?;
        out.insert(id, presets);
    }
    Ok(out)
}

/// Writes a playlist export (built by the UI) to a file the user picked.
#[tauri::command]
pub async fn playlist_export(path: String, contents: String) -> Result<(), String> {
    check_playlist_export(&path, &contents)?;
    let target = PathBuf::from(path);
    tokio::task::spawn_blocking(move || write_export(&target, contents.as_bytes()))
        .await
        .map_err(s)?
}

fn check_playlist_export(path: &str, contents: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("Choose a file for the playlists".into());
    }
    if contents.len() as u64 > MAX_BACKUP_BYTES {
        return Err("Playlist export is larger than 10 MB".into());
    }
    let value: Value = serde_json::from_str(contents).map_err(|_| "Not a playlist export")?;
    if value.get("format").and_then(Value::as_str) != Some("truongpaper-playlists") {
        return Err("Not a playlist export".into());
    }
    Ok(())
}

#[tauri::command]
pub async fn backup_import(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
) -> Result<BackupSummary, String> {
    let file = PathBuf::from(path);
    let text = tokio::task::spawn_blocking(move || {
        let len = std::fs::metadata(&file)
            .map_err(|e| format!("Could not read {}: {e}", file.display()))?
            .len();
        if len > MAX_BACKUP_BYTES {
            return Err("Backup file is larger than 10 MB".to_string());
        }
        std::fs::read_to_string(&file).map_err(|e| format!("Could not read the backup: {e}"))
    })
    .await
    .map_err(s)??;
    let backup = parse_backup(&text)?;
    #[cfg(target_os = "macos")]
    let backup = {
        let candidates = crate::commands::monitor::mac_legacy_monitor_ids(&app);
        let mut backup = backup;
        let settings = state.settings.lock();
        let conn = state.db.lock();
        let renames =
            crate::controls::mac_monitor_renames(&conn, &candidates, &settings).map_err(s)?;
        remap_backup_displays(&mut backup, &renames);
        backup
    };

    // The snapshot (VACUUM INTO) and the import both run off the async runtime; the import is
    // one transaction, so a failure part-way leaves the database as it was.
    let db = state.db.clone();
    let dir = state.app_data_dir.clone();
    let live = crate::commands::monitor::live_monitors(&app)
        .into_iter()
        .map(|m| m.id)
        .collect();
    let applied = {
        let backup = backup.clone();
        tokio::task::spawn_blocking(move || {
            // Rows may be temporarily offline. Reuse their settings on return,
            // but keep them eligible for Download missing until then.
            let rows = db::list_wallpapers(&db.lock())?;
            let offline = rows
                .into_iter()
                .filter(|row| {
                    row.workshop_id.is_some()
                        && !Path::new(&row.install_dir).join("project.json").is_file()
                })
                .map(|row| row.wallpaper_id)
                .collect();
            let conn = db.lock();
            backup_database(&conn, &dir)?;
            prune_backups(&dir, KEEP_PRE_IMPORT_BACKUPS);
            apply_backup_atomic_in(&conn, &backup, &RestoreContext { live, offline })
        })
        .await
        .map_err(s)??
    };
    let (mut summary, sources) = applied;
    crate::scheduler::invalidate_playlist_cache();

    // Settings go through the same merge + sanitize + persist path as `settings_update`; a
    // hotkey that is invalid or taken here must not discard the other settings.
    if let Some(Value::Object(settings)) = backup.settings.clone() {
        let mut applied = crate::commands::settings::settings_update(
            app.clone(),
            app.state(),
            Value::Object(settings.clone()),
        )
        .await;
        if applied.is_err() {
            let mut without_hotkeys = settings;
            without_hotkeys.remove("nextHotkey");
            without_hotkeys.remove("pauseHotkey");
            applied = crate::commands::settings::settings_update(
                app.clone(),
                app.state(),
                Value::Object(without_hotkeys),
            )
            .await;
        }
        match applied {
            Ok(()) => summary.settings = true,
            Err(err) => tracing::warn!("backup import: settings not applied: {err}"),
        }
    }

    refresh_restored_displays(&app, &state, sources).await;
    Ok(summary)
}

pub(super) async fn refresh_restored_displays(
    app: &AppHandle,
    state: &AppState,
    sources: AppliedSources,
) {
    if sources.is_empty() {
        return;
    }
    if let Some(photo) = app.try_state::<crate::commands::photo::PhotoServiceState>() {
        for (monitor_id, source, version) in sources {
            let Some(version) = version else { continue };
            let res = {
                let _apply = crate::commands::monitor::lock_monitor_apply(&monitor_id).await;
                if restore_ticket(&monitor_id) != version {
                    continue;
                }
                crate::commands::monitor::apply_source(app, state, &photo, &monitor_id, &source)
                    .await
            };
            if let Err(err) = res {
                tracing::debug!("backup import: {monitor_id} not refreshed: {err}");
                continue;
            }
            crate::scheduler::note_manual_rotation(Some(&monitor_id), true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{PlaylistItem, PlaylistMode};
    use crate::state::test_db;
    use serde_json::json;

    fn add_wallpaper(conn: &Connection, id: &str, workshop: Option<&str>) {
        conn.execute(
            "INSERT INTO wallpaper_configs (wallpaper_id, workshop_id, title, wallpaper_type,
                install_dir, updated_at) VALUES (?1, ?2, 'T', 'scene', '/x', 1)",
            params![id, workshop],
        )
        .unwrap();
    }

    fn playlist(id: &str) -> Playlist {
        Playlist {
            playlist_id: id.into(),
            name: "Mix".into(),
            mode: PlaylistMode::Mixed,
            interval_seconds: 60,
            items: vec![PlaylistItem::PhotoApiDraw],
            transition: None,
        }
    }

    #[test]
    fn round_trip_restores_user_state_and_reports_missing_items() {
        let src = test_db();
        add_wallpaper(&src, "workshop:1", Some("1"));
        add_wallpaper(&src, "workshop:2", Some("2"));
        db::set_wallpaper_favorite(&src, "workshop:1", true).unwrap();
        db::set_user_property(&src, "workshop:1", "speed", &json!(3)).unwrap();
        db::set_adjustments(
            &src,
            "workshop:1",
            &UniversalAdjustments {
                zoom: 1.5,
                ..Default::default()
            },
        )
        .unwrap();
        db::save_playlist(&src, playlist("pl1")).unwrap();
        db::set_monitor_source(
            &src,
            "M1",
            &WallpaperSource::Playlist {
                playlist_id: "pl1".into(),
            },
        )
        .unwrap();
        let backup = build_backup(&src, json!({"rotationIntervalSeconds": 120})).unwrap();
        let text = serde_json::to_string(&backup).unwrap();
        assert!(!text.to_lowercase().contains("password"));
        let parsed = parse_backup(&text).unwrap();
        assert_eq!(parsed.library_index.len(), 2);

        // Destination only has workshop:1.
        let dst = test_db();
        add_wallpaper(&dst, "workshop:1", Some("1"));
        let (summary, sources) = apply_backup(&dst, &parsed).unwrap();
        assert_eq!(summary.playlists, 1);
        assert_eq!(summary.favorites, 1);
        assert_eq!(summary.wallpapers, 1);
        assert_eq!(summary.missing_workshop_ids, vec!["2".to_string()]);
        assert_eq!(sources.len(), 1);
        let row = db::get_wallpaper(&dst, "workshop:1").unwrap().unwrap();
        assert!(row.is_favorite);
        assert_eq!(row.user_properties()["speed"], json!(3));
        assert!((row.adjustments(IpcFitMode::Fill).zoom - 1.5).abs() < 1e-6);
        assert_eq!(db::list_playlists(&dst).unwrap().len(), 1);
        assert!(db::monitor_sources(&dst).unwrap().contains_key("M1"));
    }

    #[test]
    fn photo_filter_and_favorites_survive_a_move_to_a_new_machine() {
        let photo = |id: &str| truongpaper_core::NewCachedPhoto {
            id: id.into(),
            rel_path: format!("photos/{id}.jpg"),
            album_slug: "a".into(),
            album_url: "https://iantruongphotography.com/album/a".into(),
            featured: false,
            fallback_used: false,
            width: 3000,
            height: 2000,
            bytes: 10,
            downloaded_at: 1,
        };
        let is_favorite = |conn: &Connection, id: &str| -> bool {
            conn.query_row(
                "SELECT is_favorite FROM photos_cache WHERE id = ?1",
                params![id],
                |r| r.get::<_, i32>(0),
            )
            .unwrap()
                == 1
        };
        let src = test_db();
        truongpaper_core::upsert_cached_photo(&src, &photo("p1")).unwrap();
        truongpaper_core::set_favorite(&src, "p1", true).unwrap();
        truongpaper_core::save_photo_filter(&src, truongpaper_core::FilterMode::Albums, true)
            .unwrap();
        let text = serde_json::to_string(&build_backup(&src, json!({})).unwrap()).unwrap();

        // A new machine: no photos downloaded yet.
        let dst = test_db();
        apply_backup(&dst, &parse_backup(&text).unwrap()).unwrap();
        let restored = truongpaper_core::load_photo_settings(&dst).unwrap();
        assert_eq!(restored.filter_mode, truongpaper_core::FilterMode::Albums);
        assert!(restored.featured_only);
        // The favorite applies when that photo is downloaded.
        truongpaper_core::upsert_cached_photo(&dst, &photo("p2")).unwrap();
        assert!(!is_favorite(&dst, "p2"));
        truongpaper_core::upsert_cached_photo(&dst, &photo("p1")).unwrap();
        assert!(is_favorite(&dst, "p1"));
    }

    #[test]
    fn old_mac_backup_resolves_connected_panels_before_staging_and_keeps_uuid_values() {
        let src = test_db();
        let id = "workshop:72";
        add_wallpaper(&src, id, Some("72"));
        let wanted = WallpaperSource::Workshop {
            wallpaper_id: id.into(),
        };
        for (display, source) in [
            ("Laptop", WallpaperSource::None),
            ("Desk", WallpaperSource::PhotoApi),
            ("MAC-desk", WallpaperSource::None),
            ("Dock", wanted.clone()),
            ("Twin", WallpaperSource::None),
            ("Twin #2", wanted.clone()),
        ] {
            db::set_monitor_source(&src, display, &source).unwrap();
        }
        let mut backup = build_backup(
            &src,
            json!({"photoCaptionByMonitor": {
                "Laptop": {"album": true}, "Desk": {"time": true}, "MAC-desk": {"exif": true},
                "Twin": {"album": true},
            }}),
        )
        .unwrap();
        remap_backup_displays(
            &mut backup,
            &[
                ("Laptop".into(), "MAC-laptop".into()),
                ("Desk".into(), "MAC-desk".into()),
                ("Dock".into(), "MAC-dock".into()),
                ("Twin".into(), "MAC-twin".into()),
            ],
        );
        let captions = &backup.settings.as_ref().unwrap()["photoCaptionByMonitor"];
        assert_eq!(captions["MAC-laptop"], json!({"album": true}));
        assert_eq!(captions["MAC-desk"], json!({"exif": true}));
        assert!(captions.get("Laptop").is_none() && captions.get("Desk").is_none());
        assert!(captions.get("Twin").is_some());
        assert_eq!(backup.monitor_sources["MAC-desk"], WallpaperSource::None);
        assert!(!backup.monitor_sources.contains_key("MAC-twin"));
        let conn = test_db();
        let context = RestoreContext {
            live: ["MAC-laptop".into(), "MAC-desk".into(), "MAC-dock".into()].into(),
            ..Default::default()
        };
        let (_, staged) = apply_backup_atomic_in(&conn, &backup, &context).unwrap();
        assert!(staged
            .iter()
            .any(|(m, _, v)| m == "MAC-laptop" && v.is_some()));
        let pending = pending_items(&conn).unwrap();
        assert!(pending[id].displays.contains_key("MAC-dock"));
        assert!(!pending[id].displays.contains_key("Dock"));
        assert!(crate::controls::mac_monitor_renames(
            &conn,
            &[("Twin".into(), "MAC-twin".into())],
            &Default::default(),
        )
        .unwrap()
        .is_empty());
        add_wallpaper(&conn, id, Some("72"));
        let host = crate::host::WallpaperHost::new();
        let restored = restore_registered(&conn, [id], &host).unwrap();
        assert!(restored.contains(&("MAC-dock".into(), wanted, None)));
    }

    #[test]
    fn mac_profile_resolves_an_unplugged_displays_controls_and_pending_restore_on_return() {
        use crate::controls;
        let src = test_db();
        let id = "workshop:73";
        add_wallpaper(&src, id, Some("73"));
        let wanted = WallpaperSource::Workshop {
            wallpaper_id: id.into(),
        };
        db::set_monitor_source(&src, "Dock", &wanted).unwrap();
        let backup = build_backup(&src, json!({})).unwrap();
        let conn = test_db();
        let mut settings = truongpaper_core::AppSettings::default();
        settings
            .photo_caption_by_monitor
            .entry("Dock".into())
            .or_default()
            .album = true;
        controls::persist_pause(&conn, Some("Dock"), true).unwrap();
        controls::persist_monitor_volume(&conn, "Dock", 0.0).unwrap();
        db::set_monitor_source(&conn, "Dock", &WallpaperSource::PhotoApi).unwrap();
        apply_backup_atomic(&conn, &backup).unwrap();
        let empty = controls::mac_monitor_renames(&conn, &[], &settings).unwrap();
        crate::migrate_display_settings(&conn, &mut settings, &empty).unwrap();
        assert!(pending_items(&conn).unwrap()[id]
            .displays
            .contains_key("Dock"));
        let panels = [("Dock".into(), "MAC-dock".into())];
        let renames = controls::mac_monitor_renames(&conn, &panels, &settings).unwrap();
        crate::migrate_display_settings(&conn, &mut settings, &renames).unwrap();
        assert!(settings.photo_caption_by_monitor["MAC-dock"].album);
        assert!(controls::load_pause(&conn).monitors["MAC-dock"]);
        assert_eq!(controls::load_monitor_volumes(&conn)["MAC-dock"], 0.0);
        assert_eq!(
            db::monitor_sources(&conn).unwrap()["MAC-dock"],
            WallpaperSource::PhotoApi
        );
        let pending = pending_items(&conn).unwrap();
        assert_eq!(
            pending[id].displays["MAC-dock"],
            Some(WallpaperSource::PhotoApi)
        );
        assert!(!pending[id].displays.contains_key("Dock"));
        add_wallpaper(&conn, id, Some("73"));
        let host = crate::host::WallpaperHost::new();
        restore_registered(&conn, [id], &host).unwrap();
        assert_eq!(db::monitor_sources(&conn).unwrap()["MAC-dock"], wanted);
        assert_eq!(
            crate::migrate_display_settings(&conn, &mut settings, &renames).unwrap(),
            0
        );
    }

    #[test]
    fn delayed_workshop_restore_and_reexport_preserve_user_data_and_newer_choices() {
        let id = "workshop:92";
        let src = test_db();
        add_wallpaper(&src, id, Some("92"));
        db::set_wallpaper_favorite(&src, id, true).unwrap();
        db::set_user_property(&src, id, "speed", &json!(3)).unwrap();
        db::set_adjustments(
            &src,
            id,
            &UniversalAdjustments {
                zoom: 1.5,
                ..Default::default()
            },
        )
        .unwrap();
        db::save_preset(&src, id, "Night", IpcFitMode::Fill).unwrap();
        let wanted = WallpaperSource::Workshop {
            wallpaper_id: id.into(),
        };
        for display in ["M", "Changed"] {
            db::set_monitor_source(&src, display, &wanted).unwrap();
        }
        truongpaper_core::restore_favorite(&src, "uncached").unwrap();
        let original = build_backup(&src, json!({})).unwrap();
        let first = test_db();
        let (report, applied) = apply_backup_atomic(&first, &original).unwrap();
        assert_eq!(report.missing_workshop_ids, ["92"]);
        assert!(applied.is_empty());
        db::set_monitor_source(&first, "Changed", &WallpaperSource::None).unwrap();

        let interim = build_backup(&first, json!({})).unwrap();
        assert_eq!(interim.monitor_sources["M"], wanted);
        assert_eq!(interim.monitor_sources["Changed"], WallpaperSource::None);
        assert_eq!(interim.photo_favorites, ["uncached"]);
        assert_eq!(interim.wallpaper_presets[id].len(), 1);
        assert_eq!(interim.favorites, [id]);
        add_wallpaper(&first, id, Some("92"));
        let host = crate::host::WallpaperHost::new();
        host.set_monitor_volume("M", 0.4);
        assert_eq!(host.monitor("M").unwrap().generation, 0);
        let restored = restore_registered(&first, [id], &host).unwrap();
        assert_eq!(restored, vec![("M".into(), wanted.clone(), None)]);
        assert!(restore_registered(&first, [id], &host).unwrap().is_empty());
        assert_eq!(
            db::monitor_sources(&first).unwrap()["Changed"],
            WallpaperSource::None
        );
        let after = build_backup(&first, json!({})).unwrap();
        assert_eq!(after.library_index.len(), 1);
        for exported in [interim, after] {
            let second = test_db();
            let parsed = parse_backup(&serde_json::to_string(&exported).unwrap()).unwrap();
            apply_backup_atomic(&second, &parsed).unwrap();
            add_wallpaper(&second, id, Some("92"));
            restore_registered(&second, [id], &host).unwrap();
            let row = db::get_wallpaper(&second, id).unwrap().unwrap();
            assert!(row.is_favorite);
            assert_eq!(row.user_properties()["speed"], 3);
            assert_eq!(row.adjustments(IpcFitMode::Fill).zoom, 1.5);
            assert_eq!(list_presets(&second, id).unwrap()[0].name, "Night");
            assert_eq!(db::monitor_sources(&second).unwrap()["M"], wanted);
            assert_eq!(
                build_backup(&second, json!({})).unwrap().photo_favorites,
                ["uncached"]
            );
        }
    }

    #[test]
    fn live_restore_waits_for_activation_and_manual_selection_cancels_delayed_restore() {
        let id = "workshop:77";
        let src = test_db();
        add_wallpaper(&src, id, Some("77"));
        let source = WallpaperSource::Workshop {
            wallpaper_id: id.into(),
        };
        db::set_monitor_source(&src, "A", &source).unwrap();
        let backup = build_backup(&src, json!({})).unwrap();
        let conn = test_db();
        add_wallpaper(&conn, id, Some("77"));
        db::set_monitor_source(&conn, "A", &WallpaperSource::PhotoApi).unwrap();
        conn.execute(
            "UPDATE monitor_assignments SET current_photo_id = 'old'",
            [],
        )
        .unwrap();
        let mut context = RestoreContext {
            live: HashSet::from(["A".to_owned()]),
            ..Default::default()
        };
        let (_, queued) = apply_backup_atomic_in(&conn, &backup, &context).unwrap();
        assert!(queued[0].2.is_some());
        assert_eq!(
            db::monitor_sources(&conn).unwrap()["A"],
            WallpaperSource::PhotoApi
        );
        assert_eq!(
            conn.query_row(
                "SELECT current_photo_id FROM monitor_assignments WHERE monitor_id='A'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "old"
        );
        context.offline.insert(id.into());
        let (summary, queued) = apply_backup_atomic_in(&conn, &backup, &context).unwrap();
        assert!(queued.is_empty());
        assert_eq!(summary.missing_workshop_ids, ["77"]);
        assert_eq!(
            build_backup(&conn, json!({})).unwrap().library_index.len(),
            1
        );
        let host = crate::host::WallpaperHost::new();
        host.ensure_photo_runtime("A");
        let queued = restore_registered(&conn, [id], &host).unwrap();
        assert!(queued[0].2.is_some());
        assert_eq!(
            db::monitor_sources(&conn).unwrap()["A"],
            WallpaperSource::PhotoApi
        );
        apply_backup_atomic_in(&conn, &backup, &context).unwrap();
        forget_pending_display(&conn, "A");
        assert!(restore_registered(&conn, [id], &host).unwrap().is_empty());
        assert_eq!(
            db::monitor_sources(&conn).unwrap()["A"],
            WallpaperSource::PhotoApi
        );
    }

    #[tokio::test]
    async fn workshop_restore_cannot_undo_a_favorite_already_decoding_at_registration() {
        let monitor = "restore-during-favorite";
        let id = "workshop:456";
        let src = test_db();
        add_wallpaper(&src, id, Some("456"));
        db::set_monitor_source(
            &src,
            monitor,
            &WallpaperSource::Workshop {
                wallpaper_id: id.to_owned(),
            },
        )
        .unwrap();
        let conn = test_db();
        let host = crate::host::WallpaperHost::new();
        host.ensure_photo_runtime(monitor);
        db::set_monitor_source(&conn, monitor, &WallpaperSource::PhotoApi).unwrap();
        apply_backup_atomic_in(
            &conn,
            &build_backup(&src, json!({})).unwrap(),
            &RestoreContext {
                live: HashSet::from([monitor.to_owned()]),
                ..Default::default()
            },
        )
        .unwrap();

        // A user has already picked a different photo while still on Photos.
        let click = crate::commands::monitor::take_apply_ticket(monitor);
        let guard = crate::commands::monitor::lock_monitor_apply(monitor).await;
        add_wallpaper(&conn, id, Some("456"));
        let staged = restore_registered(&conn, [id], &host).unwrap();
        let captured = staged[0].2.unwrap();
        assert_eq!(captured, restore_ticket(monitor));
        assert_eq!(captured.requested, click);
        truongpaper_core::assign_photo_to_monitor(&conn, monitor, "favorite").unwrap();
        forget_pending_display(&conn, monitor);
        drop(guard);
        let _apply = crate::commands::monitor::lock_monitor_apply(monitor).await;
        assert_ne!(captured, restore_ticket(monitor));
        assert_eq!(crate::commands::monitor::apply_version(monitor), click);
        assert_eq!(
            db::monitor_sources(&conn).unwrap()[monitor],
            WallpaperSource::PhotoApi
        );
        let before_next = restore_ticket(monitor);
        crate::commands::monitor::take_apply_ticket(monitor);
        assert_ne!(before_next, restore_ticket(monitor));
    }

    #[test]
    fn export_round_trips_at_the_limit_and_never_replaces_an_older_file_when_too_large() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("backup.json");
        let mut text = r#"{"format":"truongpaper-backup","version":1}"#.to_owned();
        text.push_str(&" ".repeat(MAX_BACKUP_BYTES as usize - text.len()));
        write_export(&path, text.as_bytes()).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(parse_backup(&saved).is_ok());
        text.push(' ');
        assert!(write_export(&path, text.as_bytes()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        assert!(parse_backup(&text).is_err());
    }

    #[test]
    fn monitor_sources_for_missing_wallpapers_are_skipped() {
        let dst = test_db();
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        b.monitor_sources.insert(
            "M".into(),
            WallpaperSource::Workshop {
                wallpaper_id: "workshop:9".into(),
            },
        );
        let (_, sources) = apply_backup(&dst, &b).unwrap();
        assert!(sources.is_empty());
        assert!(db::monitor_sources(&dst).unwrap().is_empty());
    }

    #[test]
    fn import_rejects_bad_format_version_and_oversize() {
        assert!(parse_backup("not json").is_err());
        assert!(parse_backup(r#"{"format":"other","version":1}"#).is_err());
        assert!(parse_backup(r#"{"format":"truongpaper-backup","version":2}"#).is_err());
        assert!(parse_backup(r#"{"format":"truongpaper-backup"}"#).is_err());
        let big = format!(
            r#"{{"format":"truongpaper-backup","version":1,"pad":"{}"}}"#,
            "a".repeat(MAX_BACKUP_BYTES as usize)
        );
        assert!(parse_backup(&big).unwrap_err().contains("10 MB"));
        assert!(parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).is_ok());
    }

    #[test]
    fn database_snapshot_is_written_before_import() {
        let conn = test_db();
        add_wallpaper(&conn, "workshop:1", None);
        let dir = std::env::temp_dir().join(format!("truongpaper-bk-{}", now_ms()));
        let file = backup_database(&conn, &dir).unwrap();
        assert!(file.is_file());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lists_presets_for_every_wallpaper() {
        let conn = test_db();
        add_wallpaper(&conn, "workshop:1", None);
        add_wallpaper(&conn, "workshop:2", None);
        assert!(list_all_presets(&conn).unwrap().is_empty());
        db::save_preset(&conn, "workshop:1", "A", IpcFitMode::Fill).unwrap();
        db::save_preset(&conn, "workshop:1", "B", IpcFitMode::Fill).unwrap();
        db::save_preset(&conn, "workshop:2", "C", IpcFitMode::Fill).unwrap();
        let all = list_all_presets(&conn).unwrap();
        assert_eq!(all["workshop:1"].len(), 2);
        assert_eq!(all["workshop:2"][0].name, "C");
    }

    #[test]
    fn playlist_export_checks_path_and_format() {
        let ok = r#"{"format":"truongpaper-playlists","version":1}"#;
        assert!(check_playlist_export("/tmp/x.json", ok).is_ok());
        assert!(check_playlist_export(" ", ok).is_err());
        assert!(check_playlist_export("/tmp/x.json", "nope").is_err());
        assert!(check_playlist_export("/tmp/x.json", r#"{"format":"other"}"#).is_err());
    }

    #[test]
    fn prune_keeps_only_the_newest_snapshots() {
        let dir = std::env::temp_dir().join(format!("truongpaper-prune-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        for stamp in [5, 10, 2, 99, 7] {
            std::fs::write(dir.join(format!("{PRE_IMPORT_PREFIX}{stamp}.bak")), b"x").unwrap();
        }
        std::fs::write(dir.join("truongpaper.db"), b"x").unwrap();
        prune_backups(&dir, 3);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec![
                "truongpaper.db".to_string(),
                format!("{PRE_IMPORT_PREFIX}10.bak"),
                format!("{PRE_IMPORT_PREFIX}7.bak"),
                format!("{PRE_IMPORT_PREFIX}99.bak"),
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_import_rolls_back_everything() {
        let dst = test_db();
        add_wallpaper(&dst, "workshop:1", Some("1"));
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        b.playlists.push(playlist("pl1"));
        b.wallpaper_presets.insert(
            "workshop:1".into(),
            vec![WallpaperPreset {
                preset_id: "p1".into(),
                wallpaper_id: "workshop:1".into(),
                name: "A".into(),
                properties: Map::new(),
                adjustments: UniversalAdjustments::default(),
            }],
        );
        // Make the preset insert (which runs after the playlist) fail.
        dst.execute_batch(
            "CREATE TRIGGER fail_preset BEFORE INSERT ON wallpaper_presets
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )
        .unwrap();
        assert!(apply_backup_atomic(&dst, &b).is_err());
        assert!(db::list_playlists(&dst).unwrap().is_empty());

        dst.execute_batch("DROP TRIGGER fail_preset").unwrap();
        apply_backup_atomic(&dst, &b).unwrap();
        assert_eq!(db::list_playlists(&dst).unwrap().len(), 1);
    }
}
