//! SQLite access for the tables `truongpaper-core` defines but does not wrap:
//! `wallpaper_configs`, `wallpaper_presets`, `playlists` and `monitor_assignments.source_json`.
//! All values are bound as parameters.

use crate::models::{
    IpcFitMode, Playlist, UniversalAdjustments, WallpaperItem, WallpaperPreset, WallpaperSource,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use truongpaper_core::now_ms;
use truongpaper_steam::DiscoveredWorkshopWallpaper;

pub type DbResult<T> = Result<T, String>;

fn e(err: impl std::fmt::Display) -> String {
    err.to_string()
}

/// Process-unique id with a readable prefix (`preset-<ms>-<n>`); no RNG dependency needed.
pub fn new_id(prefix: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "{prefix}-{}-{}",
        now_ms(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

// ---------------------------------------------------------------------------------------------
// wallpaper_configs
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct WallpaperRow {
    pub wallpaper_id: String,
    pub workshop_id: Option<String>,
    pub title: String,
    pub wallpaper_type: String,
    pub install_dir: String,
    pub preview_path: Option<String>,
    pub bytes: u64,
    pub audio_reactive: bool,
    pub user_properties_json: String,
    pub adjustments_json: String,
    pub is_favorite: bool,
}

impl WallpaperRow {
    pub fn user_properties(&self) -> Map<String, Value> {
        match serde_json::from_str(&self.user_properties_json) {
            Ok(props) => props,
            Err(err) => {
                // Never silently empty: the next property write merges
                // into this map and overwrites the blob, so returning
                // an empty map on a parse failure would permanently
                // lose every stored property. Salvage per-field like
                // adjustments (overflow literals clamped, deep/malformed
                // subtrees dropped by the span salvage) and warn, so
                // the surviving fields are what the next write keeps.
                tracing::warn!(
                    wallpaper_id = %self.wallpaper_id,
                    "stored user_properties for {} do not parse ({err}); \
                     salvaging per-field",
                    self.wallpaper_id
                );
                match crate::models::tolerant_json_value(&self.user_properties_json) {
                    Some(Value::Object(props)) => props,
                    _ => Map::new(),
                }
            }
        }
    }

    pub fn adjustments(&self, default_fit: IpcFitMode) -> UniversalAdjustments {
        UniversalAdjustments::from_stored_json(&self.adjustments_json, default_fit)
    }

    /// Builds the IPC item; `project_json` is read from `<install_dir>/project.json`.
    /// Returns `None` when the folder or its `project.json` is gone.
    pub fn to_item(&self, default_fit: IpcFitMode) -> Option<WallpaperItem> {
        let project_json = read_project_json(Path::new(&self.install_dir))?;
        Some(WallpaperItem {
            wallpaper_id: self.wallpaper_id.clone(),
            workshop_id: self.workshop_id.clone(),
            title: self.title.clone(),
            wallpaper_type: self.wallpaper_type.clone(),
            preview_path: self.preview_path.clone().unwrap_or_default(),
            install_dir: self.install_dir.clone(),
            bytes: self.bytes,
            audio_reactive: self.audio_reactive,
            // Application wallpapers only run on Windows; elsewhere the UI shows the
            // "Windows Only" badge.
            windows_only: !truongpaper_platform::is_wallpaper_type_supported_on_this_os(
                &self.wallpaper_type,
            ),
            project_json,
            user_properties: self.user_properties(),
            adjustments: self.adjustments(default_fit),
            is_favorite: self.is_favorite,
        })
    }
}

/// Largest accepted `project.json` (the local importer enforces the same cap).
pub const MAX_PROJECT_JSON_BYTES: u64 = 1024 * 1024;

/// Parses `project.json` (tolerating a UTF-8 BOM). Oversized files are refused before reading,
/// and a non-object document (e.g. JSON `null`) becomes an empty object so callers that index
/// `general`/`file` never dereference null.
pub fn read_project_json(install_dir: &Path) -> Option<Value> {
    let path = install_dir.join("project.json");
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_PROJECT_JSON_BYTES {
        tracing::warn!(
            "refusing oversized or non-file project.json at {} ({} bytes)",
            path.display(),
            meta.len()
        );
        return None;
    }
    // Bounded read: the metadata check above is only a fast path. The file could grow
    // between `metadata` and the read (TOCTOU), so never pull more than the cap + 1 byte
    // into memory and refuse if that extra byte is present.
    use std::io::Read as _;
    let file = std::fs::File::open(&path).ok()?;
    let mut raw = String::new();
    file.take(MAX_PROJECT_JSON_BYTES + 1)
        .read_to_string(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX_PROJECT_JSON_BYTES {
        tracing::warn!(
            "refusing oversized project.json at {} (grew past {} bytes while reading)",
            path.display(),
            MAX_PROJECT_JSON_BYTES
        );
        return None;
    }
    let value: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    Some(if value.is_object() {
        value
    } else {
        Value::Object(Map::new())
    })
}

/// App-owned wallpaper folders whose file deletion is still pending (crash/failure between the
/// DB-row delete and the folder removal). Retried at startup; listed items are hidden from the
/// library listing until their files are actually gone so they cannot resurrect via a sync.
pub fn pending_delete_dirs(conn: &Connection) -> DbResult<Vec<String>> {
    // A decode failure must surface as an error, not as "empty": `add_pending_delete_dir` /
    // `remove_pending_delete_dir` read-modify-write this list, and treating a corrupt entry
    // as empty would silently overwrite (lose) every still-pending folder in it. Absent
    // (no row) is the only case that means empty. The raw row is read directly because
    // `truongpaper_core::get_setting` deliberately maps decode failures to `None`, which
    // cannot distinguish corrupt from absent. Startup sweep callers that use
    // `unwrap_or_default` still degrade to doing nothing this launch.
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = 'pending_wallpaper_deletes'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(e)?;
    match raw {
        None => Ok(Vec::new()),
        Some(raw) => serde_json::from_str(&raw).map_err(e),
    }
}

pub fn add_pending_delete_dir(conn: &Connection, dir: &str) -> DbResult<()> {
    let mut dirs = pending_delete_dirs(conn)?;
    if !dirs.iter().any(|d| d == dir) {
        dirs.push(dir.to_string());
        truongpaper_core::set_setting(conn, "pending_wallpaper_deletes", &dirs).map_err(e)?;
    }
    Ok(())
}

pub fn remove_pending_delete_dir(conn: &Connection, dir: &str) -> DbResult<()> {
    let mut dirs = pending_delete_dirs(conn)?;
    dirs.retain(|d| d != dir);
    truongpaper_core::set_setting(conn, "pending_wallpaper_deletes", &dirs).map_err(e)
}

const WALLPAPER_COLUMNS: &str = "wallpaper_id, workshop_id, title, wallpaper_type, install_dir,
    preview_path, bytes, audio_reactive, user_properties_json, adjustments_json,
    EXISTS(SELECT 1 FROM wallpaper_favorites f WHERE f.wallpaper_id = wallpaper_configs.wallpaper_id)";

fn wallpaper_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<WallpaperRow> {
    Ok(WallpaperRow {
        wallpaper_id: r.get(0)?,
        workshop_id: r.get(1)?,
        title: r.get(2)?,
        wallpaper_type: r.get(3)?,
        install_dir: r.get(4)?,
        preview_path: r.get(5)?,
        bytes: r.get::<_, i64>(6)?.max(0) as u64,
        audio_reactive: r.get::<_, i64>(7)? != 0,
        user_properties_json: r.get(8)?,
        adjustments_json: r.get(9)?,
        is_favorite: r.get::<_, i64>(10)? != 0,
    })
}

/// Inserts or refreshes a scanned wallpaper. User properties and adjustments are preserved.
pub fn upsert_discovered(conn: &Connection, w: &DiscoveredWorkshopWallpaper) -> DbResult<()> {
    conn.execute(
        "INSERT INTO wallpaper_configs (
            wallpaper_id, workshop_id, title, wallpaper_type, install_dir, preview_path,
            bytes, audio_reactive, user_properties_json, adjustments_json, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '{}', '{}', ?9)
        ON CONFLICT(wallpaper_id) DO UPDATE SET
            workshop_id = excluded.workshop_id,
            title = excluded.title,
            wallpaper_type = excluded.wallpaper_type,
            install_dir = excluded.install_dir,
            preview_path = excluded.preview_path,
            bytes = excluded.bytes,
            audio_reactive = excluded.audio_reactive,
            updated_at = excluded.updated_at",
        params![
            w.wallpaper_id,
            w.workshop_id,
            w.title,
            w.r#type,
            w.install_dir,
            w.preview_path,
            w.bytes.min(i64::MAX as u64) as i64,
            i32::from(w.audio_reactive),
            now_ms(),
        ],
    )
    .map_err(e)?;
    Ok(())
}

pub fn list_wallpapers(conn: &Connection) -> DbResult<Vec<WallpaperRow>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {WALLPAPER_COLUMNS} FROM wallpaper_configs ORDER BY title COLLATE NOCASE, wallpaper_id"
        ))
        .map_err(e)?;
    let rows = stmt
        .query_map([], wallpaper_row)
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(rows)
}

pub fn get_wallpaper(conn: &Connection, wallpaper_id: &str) -> DbResult<Option<WallpaperRow>> {
    conn.query_row(
        &format!("SELECT {WALLPAPER_COLUMNS} FROM wallpaper_configs WHERE wallpaper_id = ?1"),
        params![wallpaper_id],
        wallpaper_row,
    )
    .optional()
    .map_err(e)
}

fn require_wallpaper(conn: &Connection, wallpaper_id: &str) -> DbResult<WallpaperRow> {
    get_wallpaper(conn, wallpaper_id)?
        .ok_or_else(|| format!("Wallpaper '{wallpaper_id}' is not in the library"))
}

/// Merges one `project.json` user property override.
pub fn set_user_property(
    conn: &Connection,
    wallpaper_id: &str,
    key: &str,
    value: &Value,
) -> DbResult<Map<String, Value>> {
    let row = require_wallpaper(conn, wallpaper_id)?;
    let mut props = row.user_properties();
    props.insert(key.trim().to_string(), value.clone());
    let json = serde_json::to_string(&props).map_err(e)?;
    conn.execute(
        "UPDATE wallpaper_configs SET user_properties_json = ?1, updated_at = ?2 WHERE wallpaper_id = ?3",
        params![json, now_ms(), wallpaper_id],
    )
    .map_err(e)?;
    Ok(props)
}

pub fn set_adjustments(
    conn: &Connection,
    wallpaper_id: &str,
    adjustments: &UniversalAdjustments,
) -> DbResult<()> {
    require_wallpaper(conn, wallpaper_id)?;
    let json = serde_json::to_string(adjustments).map_err(e)?;
    conn.execute(
        "UPDATE wallpaper_configs SET adjustments_json = ?1, updated_at = ?2 WHERE wallpaper_id = ?3",
        params![json, now_ms(), wallpaper_id],
    )
    .map_err(e)?;
    Ok(())
}

/// Deletes the library row (presets cascade) and every monitor assignment pointing at it.
/// All four deletes run in one transaction: a failure part-way must not leave a dangling
/// monitor assignment (or a half-deleted row the caller cannot retry).
pub fn delete_wallpaper(conn: &Connection, wallpaper_id: &str) -> DbResult<Option<WallpaperRow>> {
    let row = get_wallpaper(conn, wallpaper_id)?;
    let tx = conn.unchecked_transaction().map_err(e)?;
    tx.execute(
        "DELETE FROM wallpaper_presets WHERE wallpaper_id = ?1",
        params![wallpaper_id],
    )
    .map_err(e)?;
    tx.execute(
        "DELETE FROM wallpaper_favorites WHERE wallpaper_id = ?1",
        params![wallpaper_id],
    )
    .map_err(e)?;
    tx.execute(
        "DELETE FROM wallpaper_configs WHERE wallpaper_id = ?1",
        params![wallpaper_id],
    )
    .map_err(e)?;
    // Match the parsed source rather than the exact stored JSON text: an assignment stored
    // with different key order/spacing (older build, manual edit) must still be cleaned up,
    // just like `monitor_sources` readers see it.
    let target = WallpaperSource::Workshop {
        wallpaper_id: wallpaper_id.to_string(),
    };
    let stale: Vec<String> = {
        let mut stmt = tx
            .prepare("SELECT monitor_id, source_json FROM monitor_assignments")
            .map_err(e)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        rows.into_iter()
            .filter(|(_, json)| WallpaperSource::from_stored_json(json) == target)
            .map(|(id, _)| id)
            .collect()
    };
    for monitor_id in &stale {
        tx.execute(
            "DELETE FROM monitor_assignments WHERE monitor_id = ?1",
            params![monitor_id],
        )
        .map_err(e)?;
    }
    tx.commit().map_err(e)?;
    Ok(row)
}

// ---------------------------------------------------------------------------------------------
// wallpaper_favorites
// ---------------------------------------------------------------------------------------------

/// Marks / unmarks any library wallpaper as a favorite. Unknown ids are rejected.
pub fn set_wallpaper_favorite(
    conn: &Connection,
    wallpaper_id: &str,
    favorite: bool,
) -> DbResult<()> {
    if favorite {
        require_wallpaper(conn, wallpaper_id)?;
        conn.execute(
            "INSERT OR IGNORE INTO wallpaper_favorites (wallpaper_id, added_at) VALUES (?1, ?2)",
            params![wallpaper_id, now_ms()],
        )
        .map_err(e)?;
    } else {
        conn.execute(
            "DELETE FROM wallpaper_favorites WHERE wallpaper_id = ?1",
            params![wallpaper_id],
        )
        .map_err(e)?;
    }
    Ok(())
}

pub fn list_wallpaper_favorites(conn: &Connection) -> DbResult<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT wallpaper_id FROM wallpaper_favorites ORDER BY wallpaper_id")
        .map_err(e)?;
    let ids = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(ids)
}

// ---------------------------------------------------------------------------------------------
// wallpaper_presets
// ---------------------------------------------------------------------------------------------

/// Snapshots the wallpaper's current properties + adjustments as a named preset.
pub fn save_preset(
    conn: &Connection,
    wallpaper_id: &str,
    preset_name: &str,
    default_fit: IpcFitMode,
) -> DbResult<WallpaperPreset> {
    let name = preset_name.trim();
    if name.is_empty() || name.chars().count() > 128 {
        return Err("Preset name must be 1-128 characters".into());
    }
    let row = require_wallpaper(conn, wallpaper_id)?;
    let preset = WallpaperPreset {
        preset_id: new_id("preset"),
        wallpaper_id: wallpaper_id.to_string(),
        name: name.to_string(),
        properties: row.user_properties(),
        adjustments: row.adjustments(default_fit),
    };
    conn.execute(
        "INSERT INTO wallpaper_presets
            (preset_id, wallpaper_id, preset_name, user_properties_json, adjustments_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            preset.preset_id,
            preset.wallpaper_id,
            preset.name,
            serde_json::to_string(&preset.properties).map_err(e)?,
            serde_json::to_string(&preset.adjustments).map_err(e)?,
            now_ms(),
        ],
    )
    .map_err(e)?;
    Ok(preset)
}

/// Copies a preset back onto its wallpaper.
pub fn apply_preset(conn: &Connection, wallpaper_id: &str, preset_id: &str) -> DbResult<()> {
    // The wallpaper row must exist (a preset orphaned by a manual/corrupt
    // delete must not read as a successful apply); the UPDATE rowcount
    // below is the second line of that check.
    require_wallpaper(conn, wallpaper_id)?;
    let found: Option<(String, String)> = conn
        .query_row(
            "SELECT user_properties_json, adjustments_json FROM wallpaper_presets
             WHERE preset_id = ?1 AND wallpaper_id = ?2",
            params![preset_id, wallpaper_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(e)?;
    let (props, adjustments) =
        found.ok_or_else(|| format!("Preset '{preset_id}' not found for '{wallpaper_id}'"))?;
    let updated = conn
        .execute(
            "UPDATE wallpaper_configs
             SET user_properties_json = ?1, adjustments_json = ?2, updated_at = ?3
             WHERE wallpaper_id = ?4",
            params![props, adjustments, now_ms(), wallpaper_id],
        )
        .map_err(e)?;
    if updated == 0 {
        return Err(format!("Wallpaper '{wallpaper_id}' is not in the library"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// playlists
// ---------------------------------------------------------------------------------------------

pub const MIN_PLAYLIST_INTERVAL_SECONDS: u64 = 10;
/// Largest playlist rotation interval (24 h, the UI's maximum preset).
pub const MAX_PLAYLIST_INTERVAL_SECONDS: u64 = 24 * 60 * 60;
/// Largest accepted playlist size. Far above any hand-built playlist, but bounds the
/// JSON blob and per-tick scans a malformed/hostile import can force.
pub const MAX_PLAYLIST_ITEMS: usize = 1000;
/// Largest accepted playlist / workshop item id (characters). Generated ids are a few
/// dozen characters; local-import ids embed a folder name, so this stays generous.
pub const MAX_PLAYLIST_ID_LEN: usize = 512;

/// One `playlists` row mapped to a [`Playlist`], with the same read-time
/// sanitizing [`list_playlists`] applies (shared so [`get_playlist`] parses
/// and sanitizes exactly one row the same way).
fn playlist_from_row(
    playlist_id: String,
    name: String,
    mode: String,
    interval: i64,
    items: String,
    transition: String,
) -> Playlist {
    // Corrupt rows are logged with their id instead of silently degrading: a
    // re-save from the editor would otherwise permanently overwrite the original
    // items/mode with the empty fallback.
    let mut mode: crate::models::PlaylistMode =
        match serde_json::from_value(Value::String(mode.clone())) {
            Ok(m) => m,
            Err(err) => {
                tracing::warn!(
                    playlist_id = %playlist_id,
                    mode = %mode,
                    "playlist has unreadable mode, treating as mixed: {err}"
                );
                Default::default()
            }
        };
    // Per-item salvage parse: one malformed item must not empty the whole
    // playlist (a re-save of the empty fallback would permanently lose
    // every valid item). Parse the blob tolerantly, then each element on
    // its own, dropping (and tallies-warn) only the malformed items.
    let mut items: Vec<crate::models::PlaylistItem> = {
        let parsed = serde_json::from_str::<Value>(&items)
            .ok()
            .or_else(|| crate::models::tolerant_json_value(&items));
        match parsed {
            Some(Value::Array(elements)) => {
                let mut kept = Vec::with_capacity(elements.len());
                let mut dropped = 0usize;
                for element in elements {
                    match serde_json::from_value::<crate::models::PlaylistItem>(element) {
                        Ok(item) => kept.push(item),
                        Err(_) => dropped += 1,
                    }
                }
                if dropped > 0 {
                    tracing::warn!(
                        playlist_id = %playlist_id,
                        "playlist items_json has {dropped} malformed item(s); \
                         keeping the {} valid item(s)",
                        kept.len()
                    );
                }
                kept
            }
            Some(_) => {
                tracing::warn!(
                    playlist_id = %playlist_id,
                    "playlist items_json is not an array, treating as empty"
                );
                Vec::new()
            }
            None => {
                tracing::warn!(
                    playlist_id = %playlist_id,
                    "playlist has unreadable items_json, treating as empty"
                );
                Vec::new()
            }
        }
    };
    let mut transition: Option<crate::models::PlaylistTransition> =
        match serde_json::from_str(&transition) {
            Ok(t) => t,
            Err(_) if transition.is_empty() => None,
            Err(err) => {
                tracing::warn!(
                    playlist_id = %playlist_id,
                    "playlist has unreadable transition_json, treating as none: {err}"
                );
                None
            }
        };
    // Sanitize at read (mirroring `save_playlist`) so a degraded/out-of-range row
    // handed to the editor or scheduler is already valid: re-saving it then persists
    // the same values instead of silently changing mode/transition/interval, and a
    // too-short interval cannot drive rotation faster than the minimum.
    if let Some(t) = transition.as_mut() {
        t.transition_type = crate::models::IpcTransitionType::from_setting(&t.transition_type)
            .as_str()
            .to_string();
        t.duration_seconds = if t.duration_seconds.is_finite() {
            t.duration_seconds.clamp(0.3, 3.0)
        } else {
            1.2
        };
    }
    // Read-sanitize the items with the tolerant variant of the
    // `save_playlist` validation (save rejects; read filters): trim
    // Workshop ids and drop blank/over-cap ones, cap the item count, and
    // fall back to Mixed mode when no surviving item is mode-allowed —
    // so the row handed to the editor/scheduler is already one a re-save
    // would accept unchanged (instead of items the save path rejects).
    {
        for item in &mut items {
            if let crate::models::PlaylistItem::Workshop { wallpaper_id } = item {
                *wallpaper_id = wallpaper_id.trim().to_string();
            }
        }
        let mut dropped_invalid = 0usize;
        items.retain(|item| {
            let invalid = matches!(
                item,
                crate::models::PlaylistItem::Workshop { wallpaper_id }
                    if wallpaper_id.is_empty()
                        || wallpaper_id.chars().count() > MAX_PLAYLIST_ID_LEN
            );
            if invalid {
                dropped_invalid += 1;
            }
            !invalid
        });
        if dropped_invalid > 0 {
            tracing::warn!(
                playlist_id = %playlist_id,
                "playlist has {dropped_invalid} item(s) with blank/over-long workshop \
                 ids; dropping them at read"
            );
        }
        if items.len() > MAX_PLAYLIST_ITEMS {
            tracing::warn!(
                playlist_id = %playlist_id,
                "playlist has {} items over the {MAX_PLAYLIST_ITEMS}-item cap; \
                 truncating at read",
                items.len()
            );
            items.truncate(MAX_PLAYLIST_ITEMS);
        }
        if !items.is_empty()
            && !items
                .iter()
                .any(|item| crate::scheduler::playlist_item_allowed(mode, item))
        {
            tracing::warn!(
                playlist_id = %playlist_id,
                "playlist mode allows none of its items; falling back to mixed at read"
            );
            mode = Default::default();
        }
    }
    let raw_interval = interval.max(0) as u64;
    Playlist {
        playlist_id,
        name,
        mode,
        interval_seconds: if raw_interval == 0 {
            0
        } else {
            raw_interval.clamp(MIN_PLAYLIST_INTERVAL_SECONDS, MAX_PLAYLIST_INTERVAL_SECONDS)
        },
        items,
        transition,
    }
}

pub fn list_playlists(conn: &Connection) -> DbResult<Vec<Playlist>> {
    let mut stmt = conn
        .prepare(
            "SELECT playlist_id, name, mode, interval_seconds, items_json, transition_json
             FROM playlists ORDER BY name COLLATE NOCASE, playlist_id",
        )
        .map_err(e)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(rows
        .into_iter()
        .map(|(playlist_id, name, mode, interval, items, transition)| {
            playlist_from_row(playlist_id, name, mode, interval, items, transition)
        })
        .collect())
}

/// The one playlist `playlist_id` names, by primary-key lookup: hot paths
/// (transition/rotation resolution, playlist-delete rechecks) run under the
/// global DB lock and must not load + parse every playlist's `items_json`
/// just to find one row. Only the matching row is read and sanitized
/// (via [`playlist_from_row`], exactly as [`list_playlists`] does).
pub fn get_playlist(conn: &Connection, playlist_id: &str) -> DbResult<Option<Playlist>> {
    let row = conn
        .query_row(
            "SELECT playlist_id, name, mode, interval_seconds, items_json, transition_json
             FROM playlists WHERE playlist_id = ?1",
            params![playlist_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .optional()
        .map_err(e)?;
    Ok(
        row.map(|(playlist_id, name, mode, interval, items, transition)| {
            playlist_from_row(playlist_id, name, mode, interval, items, transition)
        }),
    )
}

/// Upserts a playlist; assigns an id when empty and clamps the interval.
///
/// `interval_seconds == 0` is the "Never (manual only)" sentinel the scheduler honors; it is
/// preserved (only non-zero values are clamped to the 10 s minimum and the 24 h maximum, on the
/// returned struct as well as in storage). Playlists that can never play — no items, no item the
/// mode allows, or a blank Workshop id — are rejected here so import paths cannot persist them.
pub fn save_playlist(conn: &Connection, mut playlist: Playlist) -> DbResult<Playlist> {
    playlist.name = playlist.name.trim().to_string();
    if playlist.name.is_empty() || playlist.name.chars().count() > 128 {
        return Err("Playlist name must be 1-128 characters".into());
    }
    playlist.playlist_id = playlist.playlist_id.trim().to_string();
    if playlist.playlist_id.chars().count() > MAX_PLAYLIST_ID_LEN {
        return Err("Playlist id is too long".into());
    }
    if playlist.playlist_id.is_empty() {
        playlist.playlist_id = new_id("playlist");
    }
    if playlist.interval_seconds != 0 {
        playlist.interval_seconds = playlist
            .interval_seconds
            .clamp(MIN_PLAYLIST_INTERVAL_SECONDS, MAX_PLAYLIST_INTERVAL_SECONDS);
    }
    if playlist.items.is_empty() {
        return Err("Playlist must contain at least one item".into());
    }
    if playlist.items.len() > MAX_PLAYLIST_ITEMS {
        return Err(format!(
            "Playlist has too many items ({} > {MAX_PLAYLIST_ITEMS})",
            playlist.items.len()
        ));
    }
    for item in &mut playlist.items {
        if let crate::models::PlaylistItem::Workshop { wallpaper_id } = item {
            *wallpaper_id = wallpaper_id.trim().to_string();
            if wallpaper_id.is_empty() {
                return Err("Playlist Workshop items need a wallpaper id".into());
            }
            if wallpaper_id.chars().count() > MAX_PLAYLIST_ID_LEN {
                return Err("Playlist item id is too long".into());
            }
        }
    }
    if !playlist
        .items
        .iter()
        .any(|item| crate::scheduler::playlist_item_allowed(playlist.mode, item))
    {
        return Err("Playlist has no items its mode allows".into());
    }
    if let Some(t) = playlist.transition.as_mut() {
        t.transition_type = crate::models::IpcTransitionType::from_setting(&t.transition_type)
            .as_str()
            .to_string();
        t.duration_seconds = if t.duration_seconds.is_finite() {
            t.duration_seconds.clamp(0.3, 3.0)
        } else {
            1.2
        };
    }
    let transition_json = match &playlist.transition {
        Some(t) => serde_json::to_string(t).map_err(e)?,
        None => String::new(),
    };
    let mode = serde_json::to_value(playlist.mode).map_err(e)?;
    conn.execute(
        "INSERT INTO playlists (playlist_id, name, mode, interval_seconds, items_json, updated_at, transition_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(playlist_id) DO UPDATE SET
            name = excluded.name,
            mode = excluded.mode,
            interval_seconds = excluded.interval_seconds,
            items_json = excluded.items_json,
            updated_at = excluded.updated_at,
            transition_json = excluded.transition_json",
        params![
            playlist.playlist_id,
            playlist.name,
            mode.as_str().unwrap_or("mixed"),
            playlist.interval_seconds.min(i64::MAX as u64) as i64,
            serde_json::to_string(&playlist.items).map_err(e)?,
            now_ms(),
            transition_json,
        ],
    )
    .map_err(e)?;
    Ok(playlist)
}

/// Removes a wallpaper from every playlist that contains it (used when the wallpaper is deleted
/// from the library, so rotations never land on a missing item). Playlists left empty are deleted
/// and their monitors fall back to the Photo API. Returns the ids of playlists that changed.
pub fn scrub_wallpaper_from_playlists(
    conn: &Connection,
    wallpaper_id: &str,
) -> DbResult<Vec<String>> {
    let changed: Vec<Playlist> = list_playlists(conn)?
        .into_iter()
        .filter(|p| {
            p.items.iter().any(|item| {
                matches!(
                    item,
                    crate::models::PlaylistItem::Workshop { wallpaper_id: id }
                    if id == wallpaper_id
                )
            })
        })
        .collect();
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let sources = monitor_sources(conn)?;
    let tx = conn.unchecked_transaction().map_err(e)?;
    let mut changed_ids = Vec::new();
    for mut playlist in changed {
        playlist.items.retain(|item| {
            !matches!(
                item,
                crate::models::PlaylistItem::Workshop { wallpaper_id: id }
                if id == wallpaper_id
            )
        });
        changed_ids.push(playlist.playlist_id.clone());
        // Enforce the same invariant `save_playlist` rejects: a playlist whose remaining
        // items are all disallowed by its mode (e.g. WorkshopOnly left with only photo
        // draws) can never play, so it is deleted like an emptied one instead of being
        // persisted in an unplayable state.
        let unplayable = playlist.items.is_empty()
            || !playlist
                .items
                .iter()
                .any(|item| crate::scheduler::playlist_item_allowed(playlist.mode, item));
        if unplayable {
            for (monitor_id, source) in &sources {
                if matches!(
                    source,
                    WallpaperSource::Playlist { playlist_id: id }
                    if *id == playlist.playlist_id
                ) {
                    set_monitor_source(&tx, monitor_id, &WallpaperSource::PhotoApi)?;
                }
            }
            tx.execute(
                "DELETE FROM playlist_positions WHERE playlist_id = ?1",
                params![playlist.playlist_id],
            )
            .map_err(e)?;
            tx.execute(
                "DELETE FROM playlists WHERE playlist_id = ?1",
                params![playlist.playlist_id],
            )
            .map_err(e)?;
        } else {
            tx.execute(
                "UPDATE playlists SET items_json = ?1, updated_at = ?2 WHERE playlist_id = ?3",
                params![
                    serde_json::to_string(&playlist.items).map_err(e)?,
                    now_ms(),
                    playlist.playlist_id,
                ],
            )
            .map_err(e)?;
        }
    }
    tx.commit().map_err(e)?;
    Ok(changed_ids)
}

/// Deletes a playlist. Monitors using it fall back to the Photo API (their persisted source is
/// rewritten); returns their ids so the caller can refresh what they show.
pub fn delete_playlist(conn: &Connection, playlist_id: &str) -> DbResult<Vec<String>> {
    let affected: Vec<String> = monitor_sources(conn)?
        .into_iter()
        .filter(|(_, src)| {
            matches!(src, WallpaperSource::Playlist { playlist_id: id } if id == playlist_id)
        })
        .map(|(id, _)| id)
        .collect();
    // Rewires + deletes commit together: a mid-loop failure must not leave some monitors
    // persisted as PhotoApi while the playlist still exists.
    let tx = conn.unchecked_transaction().map_err(e)?;
    for id in &affected {
        set_monitor_source(&tx, id, &WallpaperSource::PhotoApi)?;
    }
    tx.execute(
        "DELETE FROM playlist_positions WHERE playlist_id = ?1",
        params![playlist_id],
    )
    .map_err(e)?;
    tx.execute(
        "DELETE FROM playlists WHERE playlist_id = ?1",
        params![playlist_id],
    )
    .map_err(e)?;
    tx.commit().map_err(e)?;
    Ok(affected)
}

// ---------------------------------------------------------------------------------------------
// playlist_positions (per-display rotation position, survives restarts)
// ---------------------------------------------------------------------------------------------

/// `monitor_id -> (playlist_id, item index)`.
pub fn load_playlist_positions(conn: &Connection) -> DbResult<HashMap<String, (String, usize)>> {
    let mut stmt = conn
        .prepare("SELECT monitor_id, playlist_id, item_index FROM playlist_positions")
        .map_err(e)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(rows
        .into_iter()
        .map(|(m, p, i)| (m, (p, i.max(0) as usize)))
        .collect())
}

pub fn save_playlist_position(
    conn: &Connection,
    monitor_id: &str,
    playlist_id: &str,
    index: usize,
) -> DbResult<()> {
    conn.execute(
        "INSERT INTO playlist_positions (monitor_id, playlist_id, item_index, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(monitor_id) DO UPDATE SET
            playlist_id = excluded.playlist_id,
            item_index = excluded.item_index,
            updated_at = excluded.updated_at",
        params![
            monitor_id,
            playlist_id,
            index.min(i64::MAX as usize) as i64,
            now_ms()
        ],
    )
    .map_err(e)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// monitor_assignments
// ---------------------------------------------------------------------------------------------

/// `monitor_id -> source` for every assigned monitor.
pub fn monitor_sources(conn: &Connection) -> DbResult<HashMap<String, WallpaperSource>> {
    let mut stmt = conn
        .prepare("SELECT monitor_id, source_json FROM monitor_assignments")
        .map_err(e)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(rows
        .into_iter()
        .map(|(id, json)| (id, WallpaperSource::from_stored_json(&json)))
        .collect())
}

/// Sets a monitor's source. Photo sources keep the current photo id; other sources clear it so
/// the photo becomes evictable.
pub fn set_monitor_source(
    conn: &Connection,
    monitor_id: &str,
    source: &WallpaperSource,
) -> DbResult<()> {
    let json = serde_json::to_string(source).map_err(e)?;
    let sql = if matches!(source, WallpaperSource::PhotoApi) {
        "INSERT INTO monitor_assignments (monitor_id, source_json, current_photo_id, updated_at)
         VALUES (?1, ?2, NULL, ?3)
         ON CONFLICT(monitor_id) DO UPDATE SET
            source_json = excluded.source_json, updated_at = excluded.updated_at"
    } else {
        "INSERT INTO monitor_assignments (monitor_id, source_json, current_photo_id, updated_at)
         VALUES (?1, ?2, NULL, ?3)
         ON CONFLICT(monitor_id) DO UPDATE SET
            source_json = excluded.source_json,
            current_photo_id = NULL,
            updated_at = excluded.updated_at"
    };
    conn.execute(sql, params![monitor_id, json, now_ms()])
        .map_err(e)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{PlaylistItem, PlaylistMode};
    use crate::state::test_db;
    use serde_json::json;

    fn discovered(id: &str, dir: &Path) -> DiscoveredWorkshopWallpaper {
        DiscoveredWorkshopWallpaper {
            wallpaper_id: format!("workshop:{id}"),
            workshop_id: id.into(),
            title: format!("Title {id}"),
            r#type: "scene".into(),
            preview_path: dir.join("preview.jpg").to_string_lossy().into_owned(),
            install_dir: dir.to_string_lossy().into_owned(),
            bytes: 42,
            audio_reactive: true,
            windows_only: false,
            project_json: json!({}),
        }
    }

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let d = std::env::temp_dir().join(format!(
                "truongpaper-app-db-{tag}-{}-{}",
                std::process::id(),
                new_id("t")
            ));
            std::fs::create_dir_all(&d).unwrap();
            TempDir(d)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn library_upsert_preserves_user_state_and_builds_items() {
        let conn = test_db();
        let dir = TempDir::new("lib");
        std::fs::write(
            dir.0.join("project.json"),
            "\u{feff}{\"title\":\"T\",\"type\":\"scene\",\"file\":\"scene.json\"}",
        )
        .unwrap();
        upsert_discovered(&conn, &discovered("1", &dir.0)).unwrap();
        set_user_property(&conn, "workshop:1", "speed", &json!(2)).unwrap();
        let adj = UniversalAdjustments {
            zoom: 1.25,
            ..Default::default()
        };
        set_adjustments(&conn, "workshop:1", &adj).unwrap();
        // Re-scan must not wipe user state.
        let mut again = discovered("1", &dir.0);
        again.title = "Renamed".into();
        upsert_discovered(&conn, &again).unwrap();

        let rows = list_wallpapers(&conn).unwrap();
        assert_eq!(rows.len(), 1);
        let item = rows[0].to_item(IpcFitMode::FitBlur).unwrap();
        assert_eq!(item.title, "Renamed");
        assert_eq!(item.user_properties["speed"], json!(2));
        assert_eq!(item.adjustments.zoom, 1.25);
        assert_eq!(item.project_json["file"], "scene.json");
        assert!(item.audio_reactive);
        assert!(set_user_property(&conn, "workshop:missing", "a", &json!(1)).is_err());

        // Missing project.json hides the row from the library listing.
        std::fs::remove_file(dir.0.join("project.json")).unwrap();
        assert!(rows[0].to_item(IpcFitMode::FitBlur).is_none());
    }

    #[test]
    fn windows_only_flags_application_items_off_windows() {
        let dir = TempDir::new("winonly");
        std::fs::write(dir.0.join("project.json"), "{\"title\":\"T\"}").unwrap();
        for (ty, expected) in [
            ("application", !cfg!(target_os = "windows")),
            ("Application", !cfg!(target_os = "windows")),
            ("scene", false),
            ("video", false),
            ("web", false),
        ] {
            let row = WallpaperRow {
                wallpaper_id: format!("workshop:{ty}"),
                workshop_id: None,
                title: "T".into(),
                wallpaper_type: ty.into(),
                install_dir: dir.0.to_string_lossy().into_owned(),
                preview_path: None,
                bytes: 0,
                audio_reactive: false,
                user_properties_json: "{}".into(),
                adjustments_json: "{}".into(),
                is_favorite: false,
            };
            let item = row.to_item(IpcFitMode::FitBlur).unwrap();
            assert_eq!(item.windows_only, expected, "{ty}");
        }
    }

    #[test]
    fn presets_snapshot_and_restore() {
        let conn = test_db();
        let dir = TempDir::new("preset");
        upsert_discovered(&conn, &discovered("7", &dir.0)).unwrap();
        set_user_property(&conn, "workshop:7", "color", &json!("1 0 0")).unwrap();
        let preset = save_preset(&conn, "workshop:7", " Red ", IpcFitMode::Fill).unwrap();
        assert_eq!(preset.name, "Red");
        assert_eq!(preset.properties["color"], json!("1 0 0"));
        assert_eq!(preset.adjustments.fit_mode, IpcFitMode::Fill);

        set_user_property(&conn, "workshop:7", "color", &json!("0 0 1")).unwrap();
        apply_preset(&conn, "workshop:7", &preset.preset_id).unwrap();
        let row = get_wallpaper(&conn, "workshop:7").unwrap().unwrap();
        assert_eq!(row.user_properties()["color"], json!("1 0 0"));
        assert!(apply_preset(&conn, "workshop:7", "nope").is_err());
        assert!(save_preset(&conn, "workshop:7", "  ", IpcFitMode::Fill).is_err());

        // Deleting the wallpaper removes presets and its monitor assignments.
        set_monitor_source(
            &conn,
            "A",
            &WallpaperSource::Workshop {
                wallpaper_id: "workshop:7".into(),
            },
        )
        .unwrap();
        assert!(delete_wallpaper(&conn, "workshop:7").unwrap().is_some());
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM wallpaper_presets", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        assert!(monitor_sources(&conn).unwrap().is_empty());
    }

    #[test]
    fn user_properties_salvage_per_field_instead_of_silent_empty() {
        let conn = test_db();
        let dir = TempDir::new("propssalvage");
        upsert_discovered(&conn, &discovered("9", &dir.0)).unwrap();
        let deep = "[".repeat(200) + &"]".repeat(200);
        conn.execute(
            "UPDATE wallpaper_configs SET user_properties_json = ?1 WHERE wallpaper_id = 'workshop:9'",
            [format!(
                r#"{{"speed":1e999,"color":"1 0 0","deep":{deep}}}"#
            )],
        )
        .unwrap();
        let row = get_wallpaper(&conn, "workshop:9").unwrap().unwrap();
        let props = row.user_properties();
        assert_eq!(props["color"], json!("1 0 0"), "valid sibling survives");
        assert_eq!(
            props["speed"].as_f64(),
            Some(1e308),
            "overflow literal is clamped, not fatal to the map"
        );
        // The next write merges over the salvaged map instead of
        // overwriting the whole blob with a single-property map.
        set_user_property(&conn, "workshop:9", "volume", &json!(0.5)).unwrap();
        let row = get_wallpaper(&conn, "workshop:9").unwrap().unwrap();
        assert_eq!(row.user_properties()["color"], json!("1 0 0"));
        assert_eq!(row.user_properties()["volume"], json!(0.5));
        let _ = std::fs::remove_dir_all(&dir.0);
    }

    #[test]
    fn playlists_round_trip() {
        let conn = test_db();
        let saved = save_playlist(
            &conn,
            Playlist {
                playlist_id: String::new(),
                name: " Evening ".into(),
                mode: PlaylistMode::Mixed,
                interval_seconds: 1,
                items: vec![
                    PlaylistItem::PhotoApiDraw,
                    PlaylistItem::Workshop {
                        wallpaper_id: "workshop:1".into(),
                    },
                ],
                transition: Some(crate::models::PlaylistTransition {
                    transition_type: "nonsense".into(),
                    duration_seconds: 9.0,
                }),
            },
        )
        .unwrap();
        assert!(saved.playlist_id.starts_with("playlist-"));
        // An unknown effect and an out-of-range length are cleaned up, and both survive a reload.
        let transition = saved.transition.clone().unwrap();
        assert_eq!(transition.transition_type, "liquid_glass");
        assert_eq!(transition.duration_seconds, 3.0);
        assert_eq!(
            get_playlist(&conn, &saved.playlist_id)
                .unwrap()
                .unwrap()
                .transition,
            Some(transition)
        );
        assert_eq!(saved.interval_seconds, MIN_PLAYLIST_INTERVAL_SECONDS);
        let mut renamed = saved.clone();
        renamed.name = "Night".into();
        renamed.mode = PlaylistMode::PhotosOnly;
        save_playlist(&conn, renamed).unwrap();
        let all = list_playlists(&conn).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "Night");
        assert_eq!(all[0].mode, PlaylistMode::PhotosOnly);
        assert_eq!(all[0].items, saved.items);
        assert!(get_playlist(&conn, &saved.playlist_id).unwrap().is_some());
        assert!(save_playlist(
            &conn,
            Playlist {
                playlist_id: String::new(),
                name: "".into(),
                mode: PlaylistMode::Mixed,
                interval_seconds: 60,
                items: vec![],
                transition: None,
            }
        )
        .is_err());
    }

    #[test]
    fn playlist_interval_zero_means_manual_only_and_survives_round_trip() {
        let conn = test_db();
        let mk = |interval: u64| Playlist {
            playlist_id: String::new(),
            name: "Manual".into(),
            mode: PlaylistMode::Mixed,
            interval_seconds: interval,
            items: vec![PlaylistItem::PhotoApiDraw],
            transition: None,
        };
        let saved = save_playlist(&conn, mk(0)).unwrap();
        assert_eq!(saved.interval_seconds, 0);
        assert_eq!(
            get_playlist(&conn, &saved.playlist_id)
                .unwrap()
                .unwrap()
                .interval_seconds,
            0
        );
        // Huge intervals clamp to the 24 h maximum on the returned struct too.
        let saved = save_playlist(&conn, mk(u64::MAX)).unwrap();
        assert_eq!(saved.interval_seconds, MAX_PLAYLIST_INTERVAL_SECONDS);
        assert_eq!(
            get_playlist(&conn, &saved.playlist_id)
                .unwrap()
                .unwrap()
                .interval_seconds,
            MAX_PLAYLIST_INTERVAL_SECONDS
        );
    }

    #[test]
    fn playlist_validation_rejects_unplayable_and_counts_characters() {
        let conn = test_db();
        // Empty items and mode-mismatched items can never play.
        let mut p = Playlist {
            playlist_id: String::new(),
            name: "Empty".into(),
            mode: PlaylistMode::Mixed,
            interval_seconds: 60,
            items: vec![],
            transition: None,
        };
        assert!(save_playlist(&conn, p.clone()).is_err());
        p.items = vec![PlaylistItem::Workshop {
            wallpaper_id: "  ".into(),
        }];
        assert!(save_playlist(&conn, p.clone()).is_err());
        p.mode = PlaylistMode::PhotosOnly;
        p.items = vec![PlaylistItem::Workshop {
            wallpaper_id: "workshop:1".into(),
        }];
        assert!(save_playlist(&conn, p).is_err());
        // 65 CJK characters are 195 bytes but well under the 128-character limit.
        let conn = test_db();
        let saved = save_playlist(
            &conn,
            Playlist {
                playlist_id: String::new(),
                name: "界".repeat(65),
                mode: PlaylistMode::Mixed,
                interval_seconds: 60,
                items: vec![PlaylistItem::PhotoApiDraw],
                transition: None,
            },
        )
        .unwrap();
        assert_eq!(saved.name.chars().count(), 65);
    }

    #[test]
    fn monitor_source_keeps_photo_only_for_photo_sources() {
        let conn = test_db();
        truongpaper_core::assign_photo_to_monitor(&conn, "A", "p1").unwrap();
        set_monitor_source(&conn, "A", &WallpaperSource::PhotoApi).unwrap();
        assert_eq!(
            truongpaper_core::list_displayed_photo_ids(&conn).unwrap(),
            vec!["p1".to_string()]
        );
        set_monitor_source(
            &conn,
            "A",
            &WallpaperSource::Playlist {
                playlist_id: "x".into(),
            },
        )
        .unwrap();
        assert!(truongpaper_core::list_displayed_photo_ids(&conn)
            .unwrap()
            .is_empty());
        assert_eq!(
            monitor_sources(&conn).unwrap()["A"],
            WallpaperSource::Playlist {
                playlist_id: "x".into()
            }
        );
    }

    fn add_row(conn: &Connection, id: &str) {
        conn.execute(
            "INSERT INTO wallpaper_configs (wallpaper_id, title, wallpaper_type, install_dir, updated_at)
             VALUES (?1, 'T', 'scene', '/x', 1)",
            [id],
        )
        .unwrap();
    }

    #[test]
    fn favorites_set_clear_and_cleanup_on_delete() {
        let conn = test_db();
        add_row(&conn, "workshop:1");
        assert!(set_wallpaper_favorite(&conn, "workshop:9", true).is_err());
        set_wallpaper_favorite(&conn, "workshop:1", true).unwrap();
        set_wallpaper_favorite(&conn, "workshop:1", true).unwrap();
        assert!(
            get_wallpaper(&conn, "workshop:1")
                .unwrap()
                .unwrap()
                .is_favorite
        );
        assert_eq!(list_wallpaper_favorites(&conn).unwrap().len(), 1);
        set_wallpaper_favorite(&conn, "workshop:1", false).unwrap();
        assert!(
            !get_wallpaper(&conn, "workshop:1")
                .unwrap()
                .unwrap()
                .is_favorite
        );
        set_wallpaper_favorite(&conn, "workshop:1", true).unwrap();
        delete_wallpaper(&conn, "workshop:1").unwrap();
        assert!(list_wallpaper_favorites(&conn).unwrap().is_empty());
    }

    #[test]
    fn playlist_delete_falls_back_to_photo_api_and_clears_positions() {
        let conn = test_db();
        let mk = |name: &str| Playlist {
            playlist_id: String::new(),
            name: name.into(),
            mode: PlaylistMode::Mixed,
            interval_seconds: 60,
            items: vec![PlaylistItem::PhotoApiDraw],
            transition: None,
        };
        let a = save_playlist(&conn, mk("A")).unwrap();
        let b = save_playlist(&conn, mk("B")).unwrap();
        assert_ne!(a.playlist_id, b.playlist_id);
        let src = |p: &Playlist| WallpaperSource::Playlist {
            playlist_id: p.playlist_id.clone(),
        };
        set_monitor_source(&conn, "M1", &src(&a)).unwrap();
        set_monitor_source(&conn, "M2", &src(&b)).unwrap();
        save_playlist_position(&conn, "M1", &a.playlist_id, 2).unwrap();
        assert_eq!(
            load_playlist_positions(&conn).unwrap()["M1"],
            (a.playlist_id.clone(), 2)
        );
        assert_eq!(
            delete_playlist(&conn, &a.playlist_id).unwrap(),
            vec!["M1".to_string()]
        );
        let sources = monitor_sources(&conn).unwrap();
        assert_eq!(sources["M1"], WallpaperSource::PhotoApi);
        assert_eq!(sources["M2"], src(&b));
        assert_eq!(list_playlists(&conn).unwrap().len(), 1);
        assert!(load_playlist_positions(&conn).unwrap().is_empty());
    }

    #[test]
    fn playlist_read_salvages_valid_items_and_sanitizes() {
        let conn = test_db();
        // One malformed item (Workshop without wallpaperId) between valid
        // ones, a blank-id item, and a mode (PhotosOnly) that allows none
        // of the surviving Workshop items.
        conn.execute(
            "INSERT INTO playlists (playlist_id, name, mode, interval_seconds, items_json, updated_at, transition_json)
             VALUES ('pl-salvage', 'Salvage', 'photos_only', 60, ?1, 1, '')",
            [r#"[{"kind":"workshop","wallpaperId":" workshop:1 "},{"kind":"workshop"},{"kind":"workshop","wallpaperId":"  "},{"kind":"photo_api_draw"}]"#],
        )
        .unwrap();
        let playlist = get_playlist(&conn, "pl-salvage").unwrap().unwrap();
        // Malformed + blank dropped, valid kept (id trimmed).
        assert_eq!(
            playlist.items,
            vec![
                PlaylistItem::Workshop {
                    wallpaper_id: "workshop:1".into()
                },
                PlaylistItem::PhotoApiDraw,
            ]
        );
        // PhotoApiDraw survives, so PhotosOnly still allows an item: no
        // mode fallback.
        assert_eq!(playlist.mode, PlaylistMode::PhotosOnly);

        // Mode allows none of the surviving items -> Mixed fallback,
        // items kept (not emptied).
        conn.execute(
            "INSERT INTO playlists (playlist_id, name, mode, interval_seconds, items_json, updated_at, transition_json)
             VALUES ('pl-mode', 'Mode', 'photos_only', 60, ?1, 1, '')",
            [r#"[{"kind":"workshop","wallpaperId":"workshop:2"}]"#],
        )
        .unwrap();
        let playlist = get_playlist(&conn, "pl-mode").unwrap().unwrap();
        assert_eq!(playlist.mode, PlaylistMode::Mixed);
        assert_eq!(playlist.items.len(), 1);

        // Over-cap item counts truncate at the cap on read.
        let many = vec!["{\"kind\":\"photo_api_draw\"}"; MAX_PLAYLIST_ITEMS + 5].join(",");
        conn.execute(
            "INSERT INTO playlists (playlist_id, name, mode, interval_seconds, items_json, updated_at, transition_json)
             VALUES ('pl-many', 'Many', 'mixed', 60, ?1, 1, '')",
            [format!("[{many}]")],
        )
        .unwrap();
        let playlist = get_playlist(&conn, "pl-many").unwrap().unwrap();
        assert_eq!(playlist.items.len(), MAX_PLAYLIST_ITEMS);
    }

    #[test]
    fn apply_preset_rejects_missing_wallpaper() {
        let conn = test_db();
        // No wallpaper row: error (not a silent ok), via the existence
        // check before the UPDATE (the FK on wallpaper_presets prevents
        // orphan presets in practice; the UPDATE rowcount check is the
        // backstop if one ever exists).
        assert!(apply_preset(&conn, "workshop:gone", "preset-x").is_err());
    }

    #[test]
    fn save_playlist_caps_items_and_id_lengths() {
        let conn = test_db();
        let base = Playlist {
            playlist_id: String::new(),
            name: "Caps".into(),
            mode: PlaylistMode::Mixed,
            interval_seconds: 60,
            items: vec![PlaylistItem::PhotoApiDraw],
            transition: None,
        };
        let mut too_many = base.clone();
        too_many.items = vec![PlaylistItem::PhotoApiDraw; MAX_PLAYLIST_ITEMS + 1];
        assert!(save_playlist(&conn, too_many).is_err());
        let mut long_pid = base.clone();
        long_pid.playlist_id = "p".repeat(MAX_PLAYLIST_ID_LEN + 1);
        assert!(save_playlist(&conn, long_pid).is_err());
        let mut long_item = base.clone();
        long_item.items = vec![PlaylistItem::Workshop {
            wallpaper_id: "w".repeat(MAX_PLAYLIST_ID_LEN + 1),
        }];
        assert!(save_playlist(&conn, long_item).is_err());
        assert!(save_playlist(&conn, base).is_ok());
    }

    #[test]
    fn scrub_deletes_playlist_left_with_only_mode_disallowed_items() {
        let conn = test_db();
        let saved = save_playlist(
            &conn,
            Playlist {
                playlist_id: String::new(),
                name: "WS only".into(),
                mode: PlaylistMode::WorkshopOnly,
                interval_seconds: 60,
                items: vec![
                    PlaylistItem::Workshop {
                        wallpaper_id: "workshop:1".into(),
                    },
                    PlaylistItem::PhotoApiDraw,
                ],
                transition: None,
            },
        )
        .unwrap();
        set_monitor_source(
            &conn,
            "M1",
            &WallpaperSource::Playlist {
                playlist_id: saved.playlist_id.clone(),
            },
        )
        .unwrap();
        let changed = scrub_wallpaper_from_playlists(&conn, "workshop:1").unwrap();
        assert_eq!(changed, vec![saved.playlist_id.clone()]);
        assert!(list_playlists(&conn).unwrap().is_empty());
        assert_eq!(
            monitor_sources(&conn).unwrap()["M1"],
            WallpaperSource::PhotoApi
        );
    }

    #[test]
    fn pending_delete_dirs_decode_error_is_not_empty() {
        let conn = test_db();
        truongpaper_core::set_setting(&conn, "pending_wallpaper_deletes", &"garbage".to_string())
            .unwrap();
        // Actually corrupt the stored JSON text itself.
        conn.execute(
            "UPDATE settings SET value_json = 'not json' WHERE key = 'pending_wallpaper_deletes'",
            [],
        )
        .unwrap();
        assert!(pending_delete_dirs(&conn).is_err());
        // Read-modify-write must refuse rather than overwrite the corrupt list.
        assert!(add_pending_delete_dir(&conn, "/somewhere").is_err());
    }

    #[test]
    fn list_playlists_clamps_interval_and_transition_at_read() {
        let conn = test_db();
        conn.execute(
            "INSERT INTO playlists (playlist_id, name, mode, interval_seconds, items_json, updated_at, transition_json)
             VALUES ('p1', 'Raw', 'mixed', 1, '[]', 1, ?1)",
            [r#"{"type":"nonsense","durationSeconds":99.0}"#],
        )
        .unwrap();
        let rows = list_playlists(&conn).unwrap();
        assert_eq!(rows[0].interval_seconds, MIN_PLAYLIST_INTERVAL_SECONDS);
        let t = rows[0].transition.clone().unwrap();
        assert_eq!(t.transition_type, "liquid_glass");
        assert_eq!(t.duration_seconds, 3.0);
    }

    #[test]
    fn delete_wallpaper_matches_assignment_by_parsed_source() {
        let conn = test_db();
        add_row(&conn, "workshop:1");
        // Same source, different JSON layout than `serde_json::to_string` produces.
        conn.execute(
            "INSERT INTO monitor_assignments (monitor_id, source_json, updated_at)
             VALUES ('A', '{ \"wallpaperId\" : \"workshop:1\", \"kind\" : \"workshop\" }', 1)",
            [],
        )
        .unwrap();
        delete_wallpaper(&conn, "workshop:1").unwrap();
        assert!(monitor_sources(&conn).unwrap().is_empty());
    }

    #[test]
    fn oversized_project_json_is_refused_by_bounded_read() {
        let dir = TempDir::new("bigproj");
        let mut big = String::from("{\"title\":\"");
        big.push_str(&"x".repeat((MAX_PROJECT_JSON_BYTES as usize) + 10));
        big.push_str("\"}");
        std::fs::write(dir.0.join("project.json"), big).unwrap();
        assert!(read_project_json(&dir.0).is_none());
    }
}
