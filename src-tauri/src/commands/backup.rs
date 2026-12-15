//! `backup_export` / `backup_import`: one JSON file with the user's settings,
//! playlists, favorites and per-wallpaper customization. Wallpaper files, Steam account data and
//! secrets are never part of it.

use crate::db;
use crate::models::{IpcFitMode, Playlist, UniversalAdjustments, WallpaperPreset, WallpaperSource};
use crate::state::AppState;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, State};
use truongpaper_core::{now_ms, AppSettings, SavedAlbumRow, SavedAlbumUpsert};

pub const BACKUP_FORMAT: &str = "truongpaper-backup";
pub const BACKUP_VERSION: u32 = 1;
/// Largest backup file `backup_import` reads.
pub const MAX_BACKUP_BYTES: u64 = 10 * 1024 * 1024;
/// Largest playlist export `playlist_export` writes. The playlist importer
/// (frontend-owned) rejects files over 5 MiB, so capping the backend at the
/// old 10 MB wrote exports no importer would accept; export now stops at the
/// importer's limit with a clear error instead.
pub const MAX_PLAYLIST_EXPORT_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupSummary {
    pub settings: bool,
    /// The backup's hotkeys could not be applied (invalid/clashing) and were skipped while
    /// the rest of the settings applied. Only set when a hotkey field
    /// (`nextHotkey`/`pauseHotkey`) present in the backup was actually dropped.
    #[serde(default)]
    pub hotkeys_skipped: bool,
    /// The backup's launch-at-login entry could not be registered and was
    /// skipped while the rest of the settings applied. Only set when
    /// `launchAtLogin` present in the backup was actually dropped; distinct
    /// from `hotkeys_skipped` so the UI never reports dropped autostart as
    /// skipped shortcuts (or vice versa).
    #[serde(default)]
    pub autostart_skipped: bool,
    pub playlists: usize,
    pub favorites: usize,
    pub wallpapers: usize,
    pub missing_workshop_ids: Vec<String>,
    /// Monitors whose imported source could not be applied to the live display (the
    /// import itself committed; the display kept what it was showing). Empty on a fully
    /// applied import.
    #[serde(default)]
    pub refresh_failures: Vec<String>,
}

/// Per-collection import caps: a crafted ~10 MB backup must not insert ~100k rows while the
/// import transaction holds the DB lock.
const MAX_IMPORT_PLAYLISTS: usize = 1_000;
const MAX_IMPORT_PRESETS_PER_WALLPAPER: usize = 200;
const MAX_IMPORT_PRESETS_TOTAL: usize = 10_000;
const MAX_IMPORT_SOURCES: usize = 256;
const MAX_IMPORT_ALBUMS: usize = 10_000;
/// Per-field length caps for imported saved albums (bytes, like the other
/// import caps): a crafted ≤10 MB backup must not persist multi-MB
/// slug/title/description/category strings that then flow into every
/// PhotoStatus, the albums UI, and any re-export. Over-cap entries are
/// rejected fail-closed (skipped, tallied once) rather than truncated into
/// a different album. The stored album URL is rebuilt from the capped slug,
/// so capping the slug caps it too; cover URLs get their own cap below.
const MAX_IMPORT_ALBUM_SLUG_BYTES: usize = 256;
const MAX_IMPORT_ALBUM_TITLE_BYTES: usize = 512;
const MAX_IMPORT_ALBUM_CATEGORY_BYTES: usize = 256;
const MAX_IMPORT_ALBUM_DESCRIPTION_BYTES: usize = 8 * 1024;
const MAX_IMPORT_ALBUM_COVER_URL_BYTES: usize = 2048;
const MAX_IMPORT_FAVORITES: usize = 10_000;
/// Import caps for per-wallpaper property maps: wallpapers whose properties
/// are stored, properties kept per wallpaper (and per preset), and the
/// serialized blob size actually written.
const MAX_IMPORT_WALLPAPER_PROPERTIES: usize = 10_000;
const MAX_IMPORT_PROPERTIES_PER_WALLPAPER: usize = 1_000;
const MAX_IMPORT_PROPERTY_BLOB_BYTES: usize = 256 * 1024;

/// Settings key of the deferred backup customizations for wallpapers that
/// were not in the destination at import time: favorites, properties,
/// adjustments and presets keyed by wallpaper id (the deterministic
/// `workshop:<id>` id the download-missing flow recreates), plus monitor
/// sources naming a not-yet-present wallpaper. Recorded instead of
/// skipped (like photo pending favorites) and reapplied by
/// [`apply_pending_wallpaper_customizations`] once the wallpaper exists.
const SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS: &str = "backup_pending_wallpaper_customizations";
/// Distinct wallpapers/monitor sources kept in the pending record.
const MAX_PENDING_WALLPAPER_CUSTOMIZATIONS: usize = 10_000;
/// Largest serialized pending-customizations settings blob: the count
/// cap above bounds entries, not bytes — 10k entries with large
/// property maps/preset lists (or a record merged across several
/// imports) could otherwise grow the single settings row far past the
/// 10 MB backup-file cap. Deferred insertions are charged their
/// serialized size against this budget (starting from the loaded
/// record's size) and refused past it, tallied like the count cap.
const MAX_PENDING_SETTINGS_BLOB_BYTES: usize = 10 * 1024 * 1024;
/// Longest deferred-customization id (characters) admitted to staging:
/// workshop ids are short generated strings, so an overlong crafted key
/// is dropped (tallied like the other deferred caps) instead of being
/// persisted into the pending record where no generated id can match it.
const MAX_DEFERRED_ID_CHARS: usize = 256;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingWallpaperCustomization {
    #[serde(default)]
    favorite: bool,
    #[serde(default)]
    properties: Option<Map<String, Value>>,
    #[serde(default)]
    adjustments: Option<UniversalAdjustments>,
    #[serde(default)]
    presets: Vec<WallpaperPreset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingMonitorSource {
    source: WallpaperSource,
    /// The monitor's persisted source at import time (`None` = none): the
    /// pending source is only applied while the monitor still shows it, so
    /// a newer user choice made after the import is never overwritten.
    #[serde(default)]
    expected_current: Option<WallpaperSource>,
}

/// Whether a deferred monitor source's import-time snapshot still
/// matches the monitor's current source, for the supersede check.
/// The system-default `PhotoApi` source is *not* a user choice: the
/// scheduler creates/keeps a default PhotoApi row for unassigned
/// monitors, so `expected_current: None` must match a PhotoApi current
/// (and vice versa) as still-unassigned — otherwise a deferred source
/// recorded against an unassigned monitor was dropped as superseded
/// by a default row the scheduler created before the wallpaper
/// arrived. Any other divergence is a newer user choice and wins.
fn expected_current_matches(
    expected: Option<&WallpaperSource>,
    current: Option<&WallpaperSource>,
) -> bool {
    fn unassigned(source: Option<&WallpaperSource>) -> Option<&WallpaperSource> {
        match source {
            Some(WallpaperSource::PhotoApi) | None => None,
            Some(source) => Some(source),
        }
    }
    match (unassigned(expected), unassigned(current)) {
        (None, None) => true,
        (Some(left), Some(right)) => monitor_sources_canonically_equal(left, right),
        _ => false,
    }
}

/// The `expected_current` to record for a deferred source whose
/// import-time current source is `current`: a system-default PhotoApi
/// row normalizes to unassigned (`None`), matching
/// [`expected_current_matches`].
fn expected_current_for(current: Option<&WallpaperSource>) -> Option<WallpaperSource> {
    match current {
        Some(WallpaperSource::PhotoApi) | None => None,
        Some(source) => Some(source.clone()),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingWallpaperCustomizations {
    #[serde(default)]
    wallpapers: BTreeMap<String, PendingWallpaperCustomization>,
    #[serde(default)]
    monitor_sources: BTreeMap<String, PendingMonitorSource>,
}

/// Per-field adjustment salvage shared by the pending-customizations
/// load and [`parse_backup`]: strips only the bad adjustment fields
/// (null numerics/bools/enums, wrong-typed known fields, and a `fitMode`
/// string that is not a known [`IpcFitMode`] variant) so serde's
/// per-field defaults fill just those, and the entry — favorite,
/// properties, sibling presets — survives on its remaining fields. A
/// bogus `fitMode` *variant* previously passed the `is_string` check and
/// then failed the whole entry's deserialize, dropping everything.
fn salvage_adjustment_fields(adjustments: &mut Value) {
    // Only an object is salvaged here. A non-object value is left
    // untouched: at the pending-entry level `null` must stay `null`
    // (it deserializes to `None` — *no* customization — instead of
    // becoming `Some(defaults)`, which would apply adjustments the
    // user never stored), and callers handle the other non-object
    // shapes themselves. Required-field callers (presets, backup
    // adjustment entries) convert a non-object — `null` included —
    // to `{}` *before* calling, so serde's defaults fill it and the
    // preset/entry survives (see the call sites).
    if !adjustments.is_object() {
        return;
    }
    const NUMERIC_FIELDS: [&str; 10] = [
        "volume",
        "audioSensitivity",
        "playbackSpeed",
        "zoom",
        "offsetX",
        "offsetY",
        "brightness",
        "contrast",
        "saturation",
        "hueShift",
    ];
    if let Value::Object(fields) = adjustments {
        fields.retain(|key, value| {
            if value.is_null() {
                return false;
            }
            if NUMERIC_FIELDS.contains(&key.as_str()) {
                value.is_number()
            } else if key == "muted" {
                value.is_boolean()
            } else if key == "fitMode" {
                value.is_string()
                    && value.as_str().is_some_and(|s| {
                        serde_json::from_value::<IpcFitMode>(Value::String(s.to_string())).is_ok()
                    })
            } else {
                true
            }
        });
    }
}

fn load_pending_wallpaper_customizations(
    conn: &Connection,
) -> Result<PendingWallpaperCustomizations, String> {
    // Read the raw blob directly (get_setting maps any decode failure to
    // None, indistinguishable from absent): one malformed entry must not
    // empty the whole record silently — the next save would overwrite
    // the blob and permanently lose every salvageable entry. Absent is
    // the only case that means empty.
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS],
            |r| r.get(0),
        )
        .optional()
        .map_err(s)?;
    let Some(raw) = raw else {
        return Ok(PendingWallpaperCustomizations::default());
    };
    if let Ok(pending) = serde_json::from_str::<PendingWallpaperCustomizations>(&raw) {
        return Ok(pending);
    }
    // Tolerant salvage: clamp overflowing literals / drop deep subtrees
    // (shared tolerant parse), then parse each top-level entry on its
    // own so one malformed wallpaper/monitor entry drops alone.
    tracing::warn!(
        "stored pending wallpaper customizations do not parse strictly; \
         salvaging per entry"
    );
    let Some(Value::Object(mut obj)) = crate::models::tolerant_json_value(&raw) else {
        return Ok(PendingWallpaperCustomizations::default());
    };
    // Per-field adjustment salvage (before the per-entry parse below): a
    // legacy blob whose adjustment numerics were serialized as `null`
    // (non-finite values round-tripped through JSON) fails the strict
    // `f32` fields and used to drop the WHOLE wallpaper entry — favorite,
    // properties and every sibling preset with it. Strip only the bad
    // adjustment fields (null numerics/bools/enums, or wrong-typed known
    // fields) so serde's per-field defaults fill just those, and the entry
    // survives on its remaining fields. Preset adjustments get the same
    // treatment per preset (shared `salvage_adjustment_fields` above).
    if let Some(wallpapers) = obj.get_mut("wallpapers").and_then(Value::as_object_mut) {
        for entry in wallpapers.values_mut() {
            if let Some(entry_obj) = entry.as_object_mut() {
                // Entry adjustments are optional (`None` = no
                // customization): salvage a present *object* in place,
                // leave a missing key absent, and keep `null` as
                // `null` so it still reads as `None` (a non-object
                // wrong-type value likewise collapses to `null`/`None`
                // rather than a fabricated default customization or a
                // dropped entry).
                if let Some(adjustments) = entry_obj.get_mut("adjustments") {
                    if adjustments.is_object() {
                        salvage_adjustment_fields(adjustments);
                    } else {
                        *adjustments = Value::Null;
                    }
                }
                if let Some(presets) = entry_obj.get_mut("presets").and_then(Value::as_array_mut) {
                    for preset in presets.iter_mut() {
                        if let Some(preset_obj) = preset.as_object_mut() {
                            // Preset adjustments are required: insert
                            // `{}` when missing, and convert any
                            // non-object (a stored `null` included) to
                            // `{}` so the preset survives on defaults.
                            let adjustments = preset_obj
                                .entry("adjustments")
                                .or_insert_with(|| Value::Object(Map::new()));
                            if !adjustments.is_object() {
                                *adjustments = Value::Object(Map::new());
                            }
                            salvage_adjustment_fields(adjustments);
                        }
                    }
                }
            }
        }
    }
    // Per-preset tolerant parse: one malformed preset (missing a
    // required field, a mistyped name/adjustments) must drop ALONE,
    // not take its whole wallpaper entry (favorite/properties/
    // sibling presets) with it through `tolerant_entry_map` below.
    // Likewise per-field: a mistyped `favorite`/`properties` collapses
    // to its default instead of failing the entry parse.
    if let Some(wallpapers) = obj.get_mut("wallpapers").and_then(Value::as_object_mut) {
        for entry in wallpapers.values_mut() {
            let Some(entry_obj) = entry.as_object_mut() else {
                continue;
            };
            if entry_obj.get("favorite").is_some_and(|v| !v.is_boolean()) {
                entry_obj.remove("favorite");
            }
            if let Some(properties) = entry_obj.get_mut("properties") {
                if !properties.is_object() && !properties.is_null() {
                    *properties = Value::Null;
                }
            }
            // A non-array `presets` value — `null` included — salvages
            // to an empty list for THIS entry alone: left in place it
            // failed the whole entry's `Vec<WallpaperPreset>` parse,
            // dropping its favorite/properties/adjustments with it.
            // (`null` used to survive as "no customization", but the
            // entry field is a plain `Vec` with a serde default only
            // for a MISSING key — an explicit `null` failed the parse
            // exactly like any other non-array.)
            if entry_obj.get("presets").is_some_and(|v| !v.is_array()) {
                entry_obj.insert("presets".to_string(), Value::Array(Vec::new()));
            }
            if let Some(presets) = entry_obj.get_mut("presets").and_then(Value::as_array_mut) {
                presets.retain(|preset| {
                    serde_json::from_value::<WallpaperPreset>(preset.clone()).is_ok()
                });
            }
        }
    }
    let (wallpapers, dropped_wallpapers) =
        tolerant_entry_map::<PendingWallpaperCustomization>(obj.get("wallpapers"));
    let (monitor_sources, dropped_monitors) =
        tolerant_entry_map::<PendingMonitorSource>(obj.get("monitorSources"));
    if dropped_wallpapers + dropped_monitors > 0 {
        tracing::warn!(
            "pending wallpaper customizations salvage dropped {dropped_wallpapers} \
             wallpaper and {dropped_monitors} monitor-source entries"
        );
    }
    Ok(PendingWallpaperCustomizations {
        wallpapers,
        monitor_sources,
    })
}

fn save_pending_wallpaper_customizations(
    conn: &Connection,
    pending: &PendingWallpaperCustomizations,
) -> Result<(), String> {
    // Sanitize adjustments/presets before serializing (like every
    // write path): a non-finite value (e.g. an overflowing literal
    // salvaged into `f32::INFINITY` on load) serializes as JSON
    // `null`, and the next load's per-entry parse then drops the
    // whole entry instead of restoring it with defaults.
    let mut sanitized = pending.clone();
    for entry in sanitized.wallpapers.values_mut() {
        if let Some(adjustments) = &mut entry.adjustments {
            *adjustments = adjustments.clone().sanitized();
        }
        for preset in &mut entry.presets {
            preset.adjustments = preset.adjustments.sanitized();
        }
    }
    truongpaper_core::set_setting(conn, SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS, &sanitized)
        .map_err(s)
}

/// Serialized length of one pending-record entry value, for byte-budget
/// accounting (an unserializable value counts as infinitely large, so
/// it is refused rather than stored unaccounted).
fn json_blob_len<T: Serialize>(value: &T) -> usize {
    serde_json::to_string(value).map_or(usize::MAX, |blob| blob.len())
}

/// Serialized size of one pending wallpaper entry as stored in the
/// merged record (`"id":<entry>` plus the separator overhead the
/// per-insertion charges have always approximated with `+ 4`).
fn pending_wallpaper_entry_bytes(id: &str, entry: &PendingWallpaperCustomization) -> usize {
    id.len() + json_blob_len(entry) + 4
}

/// Merge-aware byte charge for staging one wallpaper field: `staged`
/// holds the merged-so-far entry per id (starting from the loaded
/// record's entry), and only the *delta* serialized size of applying
/// this field to it is charged against `pending_blob_bytes` — the
/// id/wrapper overhead is paid once per id (dedupe staging by id
/// across the favorite/properties/adjustments/presets collections),
/// and replacing a loaded entry's field charges (or credits) just
/// the size change, never the full entry again. Returns whether the
/// field fits the cap (and was charged + recorded in `staged`).
/// Canonical-key cache for [`charge_pending_wallpaper_field`], built
/// ONCE per import from the loaded pending record (the loaded record
/// is immutable for the import's duration, and `staged_*` entries are
/// only ever inserted by the charge fn itself, which keeps
/// `staged_by_canonical` in sync): canonical key -> map key, first
/// spelling wins (BTreeMap iteration order, matching the old linear
/// scans). Without it every charge re-canonicalized every loaded and
/// staged key — O(entries²) canonicalizations per import.
struct PendingChargeCache {
    loaded_by_canonical: HashMap<String, String>,
    staged_by_canonical: HashMap<String, String>,
}

impl PendingChargeCache {
    fn new(loaded: &PendingWallpaperCustomizations) -> Self {
        let mut loaded_by_canonical: HashMap<String, String> = HashMap::new();
        for key in loaded.wallpapers.keys() {
            loaded_by_canonical
                .entry(db::wallpaper_id_canonical_key(key))
                .or_insert_with(|| key.clone());
        }
        Self {
            loaded_by_canonical,
            staged_by_canonical: HashMap::new(),
        }
    }
}

fn charge_pending_wallpaper_field(
    pending_blob_bytes: &mut usize,
    loaded: &PendingWallpaperCustomizations,
    cache: &mut PendingChargeCache,
    staged: &mut BTreeMap<String, PendingWallpaperCustomization>,
    id: &str,
    apply_field: impl FnOnce(&mut PendingWallpaperCustomization),
) -> bool {
    // Canonical-key lookup (via the per-import cache above): the
    // loaded record may carry this wallpaper under a twin spelling
    // (padded/zero-padded), and the staged map is keyed by caller id —
    // an exact-only lookup missed the loaded entry, double-charging
    // the wrapper overhead and letting the field replace instead of
    // merge with it.
    let canonical = db::wallpaper_id_canonical_key(id);
    let staged_key = cache.staged_by_canonical.get(&canonical).cloned();
    let loaded_entry = cache
        .loaded_by_canonical
        .get(&canonical)
        .and_then(|key| loaded.wallpapers.get(key));
    let mut candidate = staged_key
        .as_ref()
        .and_then(|key| staged.get(key))
        .cloned()
        .or_else(|| loaded_entry.cloned())
        .unwrap_or_default();
    apply_field(&mut candidate);
    let new_bytes = pending_wallpaper_entry_bytes(id, &candidate);
    let old_bytes = match staged_key.as_ref().and_then(|key| staged.get(key)) {
        Some(current) => pending_wallpaper_entry_bytes(id, current),
        None => loaded_entry.map_or(0, |existing| pending_wallpaper_entry_bytes(id, existing)),
    };
    if new_bytes >= old_bytes {
        let delta = new_bytes - old_bytes;
        if pending_blob_bytes.saturating_add(delta) > MAX_PENDING_SETTINGS_BLOB_BYTES {
            return false;
        }
        *pending_blob_bytes += delta;
    } else {
        *pending_blob_bytes = pending_blob_bytes.saturating_sub(old_bytes - new_bytes);
    }
    staged.insert(id.to_string(), candidate);
    cache.staged_by_canonical.insert(canonical, id.to_string());
    true
}

/// Merge-aware byte charge for staging one pending monitor source:
/// same delta accounting as `charge_pending_wallpaper_field`, against
/// the loaded record's current source for that monitor (a re-staged
/// monitor replaces it at merge, so only the size change is charged).
fn charge_pending_monitor_source(
    pending_blob_bytes: &mut usize,
    loaded: &PendingWallpaperCustomizations,
    staged: &mut BTreeMap<String, PendingMonitorSource>,
    monitor_id: &str,
    source: PendingMonitorSource,
) -> bool {
    let entry_bytes = |value: &PendingMonitorSource| monitor_id.len() + json_blob_len(value) + 4;
    let new_bytes = entry_bytes(&source);
    let old_bytes = match staged.get(monitor_id) {
        Some(current) => entry_bytes(current),
        None => loaded
            .monitor_sources
            .get(monitor_id)
            .map_or(0, |existing| entry_bytes(existing)),
    };
    if new_bytes >= old_bytes {
        let delta = new_bytes - old_bytes;
        if pending_blob_bytes.saturating_add(delta) > MAX_PENDING_SETTINGS_BLOB_BYTES {
            return false;
        }
        *pending_blob_bytes += delta;
    } else {
        *pending_blob_bytes = pending_blob_bytes.saturating_sub(old_bytes - new_bytes);
    }
    staged.insert(monitor_id.to_string(), source);
    true
}

/// Trims a merged pending record back under
/// [`MAX_PENDING_SETTINGS_BLOB_BYTES`], dropping the greatest keys
/// first (the same deterministic order as the count trim) in batches
/// sized by the overage estimate — one serialization per batch, not
/// per dropped entry. Returns whether anything was dropped. The
/// per-insertion accounting in `apply_backup` should keep the merged
/// record under the cap already; this backstop covers a pre-loaded
/// record that was itself over the cap.
fn trim_pending_blob_to_cap(pending: &mut PendingWallpaperCustomizations) -> bool {
    let mut truncated = false;
    loop {
        let current = json_blob_len(pending);
        if current <= MAX_PENDING_SETTINGS_BLOB_BYTES {
            return truncated;
        }
        let needed = current - MAX_PENDING_SETTINGS_BLOB_BYTES;
        let mut freed = 0usize;
        while freed < needed {
            if let Some(id) = pending.wallpapers.keys().next_back().cloned() {
                if let Some(entry) = pending.wallpapers.remove(&id) {
                    freed += id.len() + json_blob_len(&entry) + 4;
                }
                truncated = true;
            } else if let Some(monitor_id) = pending.monitor_sources.keys().next_back().cloned() {
                if let Some(entry) = pending.monitor_sources.remove(&monitor_id) {
                    freed += monitor_id.len() + json_blob_len(&entry) + 4;
                }
                truncated = true;
            } else {
                break;
            }
        }
        if pending.wallpapers.is_empty() && pending.monitor_sources.is_empty() {
            return truncated;
        }
    }
}

/// Destination wallpaper spellings keyed by canonical id (trimmed, with
/// numeric workshop ids zero-stripped — the same convergence
/// `db::resolve_stored_wallpaper_id` applies): a backup/pending id
/// keyed by its canonical form finds the stored row even when that
/// row's own spelling is padded or zero-padded, and the mapped value
/// is the stored spelling direct writes must use.
fn existing_wallpaper_spellings(conn: &Connection) -> Result<BTreeMap<String, String>, String> {
    Ok(db::list_wallpapers(conn)?
        .into_iter()
        .map(|row| {
            (
                db::wallpaper_id_canonical_key(&row.wallpaper_id),
                row.wallpaper_id,
            )
        })
        .collect())
}

/// Whether two monitor sources name the same assignment canonically:
/// Workshop sources compare by canonical wallpaper-id key (trimmed,
/// numeric workshop ids zero-stripped), playlist sources by trimmed
/// playlist id, and the row-less kinds exactly. The pending-retry
/// idempotence check compares the *persisted resolved* source (stored
/// spelling) against the pending entry's source (import spelling) —
/// exact equality misses a retry that already persisted the resolved
/// spelling, and would drop it as superseded instead of materializing
/// it for live-apply.
/// Merges a canonical-twin pending entry (`loser`) into the winner
/// entry for the same wallpaper: the winner's fields stand, the loser
/// fills only its gaps — `favorite` is OR-ed, properties union by key
/// (winner's value wins a conflict), adjustments come from the loser
/// only when the winner has none, and presets append those the winner
/// does not already carry (by preset id). Two pending keys spelling
/// one wallpaper (a zero-padded twin beside the canonical key) must
/// collapse this way: applying only the first and leaving the twin
/// pending re-applied it on the next pass (double-counted, overwriting
/// the winner's fields), and staging a new deferral under the twin's
/// spelling split one wallpaper's customizations across two records.
fn merge_pending_loser_into_winner(
    winner: &mut PendingWallpaperCustomization,
    loser: PendingWallpaperCustomization,
) {
    winner.favorite |= loser.favorite;
    match (&mut winner.properties, loser.properties) {
        (Some(existing), Some(loser_props)) => {
            for (key, value) in loser_props {
                existing.entry(key).or_insert(value);
            }
        }
        (None, Some(loser_props)) => winner.properties = Some(loser_props),
        _ => {}
    }
    if winner.adjustments.is_none() {
        winner.adjustments = loser.adjustments;
    }
    if !loser.presets.is_empty() {
        for preset in loser.presets {
            if !winner
                .presets
                .iter()
                .any(|existing| existing.preset_id == preset.preset_id)
            {
                winner.presets.push(preset);
            }
        }
    }
}

/// Canonical-key cache for the pending wallpaper keys: canonical key
/// -> existing pending key, built ONCE per staging operation. The
/// staging merge looks every deferred id up here instead of scanning
/// (and re-canonicalizing) every pending key per entry — that scan
/// was O(deferred × pending) canonicalizations for one import. New
/// keys inserted by the merge are registered in the cache as they
/// land, so a later deferred twin of a just-inserted id still finds
/// the winner key.
fn pending_key_by_canonical(
    pending: &PendingWallpaperCustomizations,
) -> std::collections::HashMap<String, String> {
    let mut cache: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for key in pending.wallpapers.keys() {
        cache
            .entry(db::wallpaper_id_canonical_key(key))
            .or_insert_with(|| key.clone());
    }
    cache
}

/// The existing pending key canonically equal to `id`, if any (via
/// [`pending_key_by_canonical`]), plus `id`'s canonical key: a staging
/// merge for `id` must land on that key (the winner), not create a
/// second twin record beside it. Only `id` itself is canonicalized —
/// the pending keys were canonicalized once when the cache was built.
fn pending_canonical_wallpaper_key_cached(
    cache: &std::collections::HashMap<String, String>,
    id: &str,
) -> (String, String) {
    let canonical = db::wallpaper_id_canonical_key(id);
    let target = cache
        .get(&canonical)
        .cloned()
        .unwrap_or_else(|| id.to_string());
    (target, canonical)
}

fn monitor_sources_canonically_equal(a: &WallpaperSource, b: &WallpaperSource) -> bool {
    match (a, b) {
        (
            WallpaperSource::Workshop { wallpaper_id: left },
            WallpaperSource::Workshop {
                wallpaper_id: right,
            },
        ) => db::wallpaper_id_canonical_key(left) == db::wallpaper_id_canonical_key(right),
        (
            WallpaperSource::Playlist { playlist_id: left },
            WallpaperSource::Playlist { playlist_id: right },
        ) => left.trim() == right.trim(),
        (WallpaperSource::PhotoApi, WallpaperSource::PhotoApi)
        | (WallpaperSource::None, WallpaperSource::None) => true,
        _ => false,
    }
}

/// Reapplies backup customizations deferred by an earlier import for
/// wallpapers that were not yet in the destination, now that they exist
/// (the download-missing completion path: the Workshop download commit
/// calls `list_items`, and local imports/syncs call `upsert_local`, both
/// in `commands/library.rs`, which invoke this). Entries whose wallpaper
/// (or playlist, for a playlist source) still does not exist stay pending;
/// a pending monitor source whose monitor was changed after the import
/// (its current source no longer equals the import-time snapshot) is
/// dropped as superseded instead of overwriting the newer choice.
/// Returns how many entries were applied. Idempotent: a failure mid-pass
/// leaves the pending record unsaved, so a later call reapplies the same
/// writes (favorite/property/adjustment sets and preset
/// `INSERT OR IGNORE`s are all repeatable).
#[allow(dead_code)] // tests use the count-only form; production callers use `_with_sources`
pub(crate) fn apply_pending_wallpaper_customizations(conn: &Connection) -> Result<usize, String> {
    Ok(apply_pending_wallpaper_customizations_with_sources(conn)?.0)
}

/// Like [`apply_pending_wallpaper_customizations`], additionally returning
/// the monitor sources materialized by this pass (persisted now that their
/// wallpaper exists), so callers with a live host can apply them to the
/// displays instead of leaving the persisted change unshown (the rotation
/// scheduler never rotates a static Workshop source onto the display).
pub(crate) fn apply_pending_wallpaper_customizations_with_sources(
    conn: &Connection,
) -> Result<(usize, Vec<(String, WallpaperSource)>), String> {
    apply_pending_wallpaper_customizations_inner(conn, None)
}

/// [`apply_pending_wallpaper_customizations_with_sources`] restricted
/// to the given covered set of stored wallpaper ids: only pending
/// entries whose wallpaper resolves to a covered id are applied
/// (monitor-source materialization is unaffected — it carries its
/// own expected-current check). The library listing holds the write
/// targets of exactly its covered set under lock, so a wallpaper
/// that only became ready after that union was locked must not be
/// applied unguarded by this pass; it retries on the next listing.
pub(crate) fn apply_pending_wallpaper_customizations_covered(
    conn: &Connection,
    covered: &BTreeSet<String>,
) -> Result<(usize, Vec<(String, WallpaperSource)>), String> {
    apply_pending_wallpaper_customizations_inner(conn, Some(covered))
}

fn apply_pending_wallpaper_customizations_inner(
    conn: &Connection,
    covered: Option<&BTreeSet<String>>,
) -> Result<(usize, Vec<(String, WallpaperSource)>), String> {
    let mut pending = load_pending_wallpaper_customizations(conn)?;
    if pending.wallpapers.is_empty() && pending.monitor_sources.is_empty() {
        return Ok((0, Vec::new()));
    }
    let existing: BTreeMap<String, String> = existing_wallpaper_spellings(conn)?;
    let known_playlists: BTreeSet<String> = db::list_playlists(conn)?
        .into_iter()
        .map(|p| p.playlist_id)
        .collect();
    // Propagate: a DB error here must abort the reapply pass with the
    // pending record intact for retry. Reading it as "no sources" dropped
    // the deferred entries as superseded, or applied them over a newer
    // user choice the snapshot could no longer detect.
    let sources_before = db::monitor_sources(conn)?;
    let mut applied = 0usize;
    let mut changed = false;
    // Ready = the pending id resolves to a stored row. Resolution is
    // the canonical map above — the same winner spelling
    // `db::resolve_stored_wallpaper_id` returns for the canonical key
    // (the map is built from the deduped listing winners) — rather
    // than a per-id resolve call, whose miss scan would re-read every
    // config id for each not-yet-present pending id. Writes below use
    // that resolved stored spelling.
    // Group by canonical key: two pending keys spelling one wallpaper
    // (a zero-padded twin beside the canonical key) resolve to the same
    // stored row. The first key (map order) is the winner; its twins
    // are merged into it at apply time (see
    // `merge_pending_loser_into_winner`) and REMOVED with it, so a
    // twin never lingers to re-apply (double-count, overwriting the
    // winner's fields) on the next pass.
    let mut ready_groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for id in pending.wallpapers.keys() {
        let canonical_key = db::wallpaper_id_canonical_key(id);
        if let Some(stored_id) = existing.get(&canonical_key) {
            // Covered-only passes (see
            // `apply_pending_wallpaper_customizations_covered`) skip
            // wallpapers outside the caller's locked set.
            if covered.is_some_and(|covered| !covered.contains(stored_id)) {
                continue;
            }
            ready_groups
                .entry(canonical_key)
                .or_default()
                .push(id.clone());
        }
    }
    let mut ready_wallpapers: Vec<(String, String, Vec<String>)> = Vec::new();
    for (canonical_key, mut ids) in ready_groups {
        let stored_id = existing[&canonical_key].clone();
        let winner = ids.remove(0);
        ready_wallpapers.push((winner, stored_id, ids));
    }
    // Drop tallies for the cleaning/caps below, mirroring the direct
    // import path: reapply runs the same validation, so an over-cap or
    // oversized deferred entry must warn (once per category) instead
    // of vanishing silently.
    let mut dropped_invalid_properties = 0usize;
    let mut dropped_excess_properties = 0usize;
    let mut oversized_property_blobs = 0usize;
    let mut dropped_invalid_presets = 0usize;
    let mut dropped_excess_presets = 0usize;
    let mut dropped_invalid_preset_properties = 0usize;
    let mut dropped_excess_preset_properties = 0usize;
    let mut oversized_preset_blobs = 0usize;
    // Aggregate caps across the whole pass (the direct import path
    // enforces these totals too): per-wallpaper caps alone let a pending
    // record with many wallpapers/sources blow past the import totals.
    let mut applied_presets_total = 0usize;
    let mut dropped_excess_presets_total = 0usize;
    for (id, stored_id, twin_ids) in ready_wallpapers {
        let Some(mut entry) = pending.wallpapers.remove(&id) else {
            continue;
        };
        // Merge and remove every canonical twin of the applied winner
        // (see the grouping above): the twin's fields land on this
        // apply, and no twin key survives in the saved pending record.
        for twin_id in &twin_ids {
            if let Some(loser) = pending.wallpapers.remove(twin_id) {
                merge_pending_loser_into_winner(&mut entry, loser);
            }
        }
        changed = true;
        if entry.favorite {
            db::set_wallpaper_favorite(conn, &stored_id, true)?;
        }
        if let Some(props) = &entry.properties {
            // Same cleaning/caps as the direct import path.
            let mut clean: Map<String, Value> = Map::new();
            for (key, value) in props {
                if crate::models::validate_property_update(key, value).is_err() {
                    dropped_invalid_properties += 1;
                    continue;
                }
                let key = key.trim().to_string();
                if !clean.contains_key(&key) && clean.len() >= MAX_IMPORT_PROPERTIES_PER_WALLPAPER {
                    dropped_excess_properties += 1;
                    continue;
                }
                clean.insert(key, value.clone());
            }
            if !clean.is_empty() {
                let blob = serde_json::to_string(&clean).map_err(s)?;
                if blob.len() <= MAX_IMPORT_PROPERTY_BLOB_BYTES {
                    conn.execute(
                        "UPDATE wallpaper_configs SET user_properties_json = ?1, updated_at = ?2
                         WHERE wallpaper_id = ?3",
                        params![blob, now_ms(), stored_id],
                    )
                    .map_err(s)?;
                } else {
                    oversized_property_blobs += 1;
                }
            }
        }
        if let Some(adj) = &entry.adjustments {
            db::set_adjustments(conn, &stored_id, &adj.sanitized())?;
        }
        // Same per-preset validation/caps as the direct import path.
        let mut stored_presets = 0usize;
        // Presets skipped solely because the aggregate total cap is spent
        // stay PENDING (like over-cap monitor sources below): the entry
        // was already removed from the pending record at loop entry, so
        // without this remainder they would be consumed and lost even
        // though a later pass (after earlier entries are consumed) could
        // apply them under the cap.
        let mut pending_preset_remainder: Vec<WallpaperPreset> = Vec::new();
        for p in &entry.presets {
            let name = p.name.trim();
            let preset_id = p.preset_id.trim();
            if name.is_empty()
                || name.chars().count() > 128
                || preset_id.is_empty()
                || preset_id.chars().count() > 512
            {
                dropped_invalid_presets += 1;
                continue;
            }
            if stored_presets >= MAX_IMPORT_PRESETS_PER_WALLPAPER {
                dropped_excess_presets += 1;
                continue;
            }
            if applied_presets_total >= MAX_IMPORT_PRESETS_TOTAL {
                dropped_excess_presets_total += 1;
                pending_preset_remainder.push(p.clone());
                continue;
            }
            let mut clean_props: Map<String, Value> = Map::new();
            for (key, value) in &p.properties {
                if crate::models::validate_property_update(key, value).is_err() {
                    dropped_invalid_preset_properties += 1;
                    continue;
                }
                let key = key.trim().to_string();
                if !clean_props.contains_key(&key)
                    && clean_props.len() >= MAX_IMPORT_PROPERTIES_PER_WALLPAPER
                {
                    dropped_excess_preset_properties += 1;
                    continue;
                }
                clean_props.insert(key, value.clone());
            }
            let props_blob = serde_json::to_string(&clean_props).map_err(s)?;
            if props_blob.len() > MAX_IMPORT_PROPERTY_BLOB_BYTES {
                oversized_preset_blobs += 1;
                continue;
            }
            let inserted = conn
                .execute(
                    "INSERT OR IGNORE INTO wallpaper_presets
                        (preset_id, wallpaper_id, preset_name, user_properties_json,
                         adjustments_json, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        preset_id,
                        stored_id,
                        name,
                        props_blob,
                        serde_json::to_string(&p.adjustments.sanitized()).map_err(s)?,
                        now_ms(),
                    ],
                )
                .map_err(s)?;
            if inserted > 0 {
                stored_presets += 1;
                applied_presets_total += 1;
            }
        }
        if !pending_preset_remainder.is_empty() {
            // Retain only the over-cap presets as a fresh pending entry:
            // favorite/properties/adjustments above were already applied
            // this pass and must not replay (they are idempotent, but
            // re-crediting `applied` for them would misreport).
            pending.wallpapers.insert(
                id.clone(),
                PendingWallpaperCustomization {
                    favorite: false,
                    properties: None,
                    adjustments: None,
                    presets: pending_preset_remainder,
                },
            );
        }
        applied += 1;
    }
    // One warning per drop category, like the direct import tallies.
    if dropped_invalid_properties > 0 {
        tracing::warn!(
            "backup pending reapply: dropped {dropped_invalid_properties} invalid wallpaper properties"
        );
    }
    if dropped_excess_properties > 0 {
        tracing::warn!(
            "backup pending reapply: dropped {dropped_excess_properties} wallpaper properties over \
             the {MAX_IMPORT_PROPERTIES_PER_WALLPAPER}-per-wallpaper cap"
        );
    }
    if oversized_property_blobs > 0 {
        tracing::warn!(
            "backup pending reapply: skipped {oversized_property_blobs} wallpaper property sets \
             over the {MAX_IMPORT_PROPERTY_BLOB_BYTES}-byte blob cap"
        );
    }
    if dropped_invalid_presets > 0 {
        tracing::warn!("backup pending reapply: dropped {dropped_invalid_presets} invalid presets");
    }
    if dropped_excess_presets > 0 {
        tracing::warn!(
            "backup pending reapply: dropped {dropped_excess_presets} presets over the \
             {MAX_IMPORT_PRESETS_PER_WALLPAPER}-per-wallpaper cap"
        );
    }
    if dropped_invalid_preset_properties > 0 {
        tracing::warn!(
            "backup pending reapply: dropped {dropped_invalid_preset_properties} invalid preset properties"
        );
    }
    if dropped_excess_preset_properties > 0 {
        tracing::warn!(
            "backup pending reapply: dropped {dropped_excess_preset_properties} preset properties \
             over the {MAX_IMPORT_PROPERTIES_PER_WALLPAPER}-per-preset cap"
        );
    }
    if oversized_preset_blobs > 0 {
        tracing::warn!(
            "backup pending reapply: skipped {oversized_preset_blobs} presets over the \
             {MAX_IMPORT_PROPERTY_BLOB_BYTES}-byte property blob cap"
        );
    }
    if dropped_excess_presets_total > 0 {
        tracing::warn!(
            "backup pending reapply: {dropped_excess_presets_total} presets over the \
             {MAX_IMPORT_PRESETS_TOTAL}-preset total cap kept pending"
        );
    }
    let mut materialized_sources: Vec<(String, WallpaperSource)> = Vec::new();
    let mut applied_sources_total = 0usize;
    let mut dropped_excess_sources_total = 0usize;
    let ready_monitors: Vec<String> = pending.monitor_sources.keys().cloned().collect();
    for monitor_id in ready_monitors {
        let Some(entry) = pending.monitor_sources.get(&monitor_id).cloned() else {
            continue;
        };
        let source_ready = match &entry.source {
            WallpaperSource::Workshop { wallpaper_id } => {
                existing.contains_key(&db::wallpaper_id_canonical_key(wallpaper_id))
            }
            // Trimmed contains: `known_playlists` holds trimmed ids
            // (`playlist_from_row` sanitizes), so a padded pending
            // playlist id never matched exactly and stayed pending
            // forever despite its playlist existing.
            WallpaperSource::Playlist { playlist_id } => {
                known_playlists.contains(playlist_id.trim())
            }
            WallpaperSource::PhotoApi | WallpaperSource::None => true,
        };
        if !source_ready {
            continue;
        }
        // Aggregate source cap across this pass (see the preset total
        // above): past the cap the entry stays pending for a later pass
        // instead of being consumed here.
        if applied_sources_total >= MAX_IMPORT_SOURCES {
            dropped_excess_sources_total += 1;
            continue;
        }
        pending.monitor_sources.remove(&monitor_id);
        changed = true;
        // Idempotent retry: a previous pass may have persisted this
        // source (`set_monitor_source`, below) and then failed to save
        // the pending record, so on retry the persisted source already
        // *is* the entry's source while the pending record (still
        // present, just removed above) carried it here again. That is
        // materialized, not superseded: report it for live-apply
        // instead of dropping it against the import-time snapshot,
        // which the persisted source no longer matches.
        if sources_before
            .get(&monitor_id)
            .is_some_and(|persisted| monitor_sources_canonically_equal(persisted, &entry.source))
        {
            // Report the persisted (resolved) spelling, not the pending
            // entry's: live-apply rechecks the persisted source against
            // the materialized one, and a canonical-twin spelling would
            // fail that exact recheck.
            let persisted_source = sources_before
                .get(&monitor_id)
                .cloned()
                .unwrap_or_else(|| entry.source.clone());
            materialized_sources.push((monitor_id.clone(), persisted_source));
            applied += 1;
            applied_sources_total += 1;
            continue;
        }
        // Superseded check against the import-time snapshot: only apply
        // while the monitor still shows exactly what it showed then.
        if !expected_current_matches(
            entry.expected_current.as_ref(),
            sources_before.get(&monitor_id),
        ) {
            // Consumed (removed from pending above) without applying:
            // warn instead of vanishing silently, like the live-refresh
            // supersede path.
            tracing::warn!(
                "backup pending reapply: deferred source for monitor {monitor_id} was \
                 superseded by a newer choice; dropping it"
            );
            continue;
        }
        // Write the resolved stored spelling (a pending source keyed by
        // a trimmed/zero-padded id for a legacy padded row persists the
        // row's own spelling, so later exact lookups find it).
        let resolved_source = match &entry.source {
            WallpaperSource::Workshop { wallpaper_id } => existing
                .get(&db::wallpaper_id_canonical_key(wallpaper_id))
                .map(|stored_id| WallpaperSource::Workshop {
                    wallpaper_id: stored_id.clone(),
                })
                .unwrap_or_else(|| entry.source.clone()),
            other => other.clone(),
        };
        db::set_monitor_source(conn, &monitor_id, &resolved_source)?;
        materialized_sources.push((monitor_id.clone(), resolved_source));
        applied += 1;
        applied_sources_total += 1;
    }
    if dropped_excess_sources_total > 0 {
        tracing::warn!(
            "backup pending reapply: {dropped_excess_sources_total} deferred monitor \
             source(s) over the {MAX_IMPORT_SOURCES}-source total cap; kept pending"
        );
    }
    if changed {
        save_pending_wallpaper_customizations(conn, &pending)?;
    }
    Ok((applied, materialized_sources))
}

/// Stored wallpaper ids whose pending customizations are ready to apply
/// in the next [`apply_pending_wallpaper_customizations_with_sources`]
/// pass (their pending id resolves to an existing row), sorted and
/// deduped. Callers that mutate live wallpapers from that pass (the
/// library listing's reapply) lock these wallpapers' write targets
/// first, so the reapply cannot land underneath an in-flight apply's
/// stale snapshot or between a property write's DB commit and its
/// forward.
pub(crate) fn pending_ready_wallpaper_ids(conn: &Connection) -> Result<Vec<String>, String> {
    let pending = load_pending_wallpaper_customizations(conn)?;
    if pending.wallpapers.is_empty() {
        return Ok(Vec::new());
    }
    let existing = existing_wallpaper_spellings(conn)?;
    let mut ids: Vec<String> = pending
        .wallpapers
        .keys()
        .filter_map(|id| existing.get(&db::wallpaper_id_canonical_key(id)).cloned())
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// Monitor sources materialized by sync/import paths that run without an
/// `AppHandle` (conn-only upserts): queued here and live-applied by the next
/// listing/import completion that has one
/// ([`drain_pending_monitor_refresh`]), instead of staying persisted-but-
/// unshown until the next launch restore.
static PENDING_MONITOR_REFRESH: std::sync::Mutex<Vec<(String, WallpaperSource)>> =
    std::sync::Mutex::new(Vec::new());

pub(crate) fn queue_pending_monitor_refresh(sources: Vec<(String, WallpaperSource)>) {
    if sources.is_empty() {
        return;
    }
    if let Ok(mut queue) = PENDING_MONITOR_REFRESH.lock() {
        queue.extend(sources);
    }
}

/// Live-applies queued (and `extra`) materialized monitor sources whose
/// persisted source is not what the monitor currently shows: under the
/// monitor's apply lock, rechecks the persisted source is still the
/// materialized one (a newer user choice wins), the display is connected
/// and not span-shadowed, then applies through the host apply path. The
/// rotation scheduler alone never shows a newly persisted static Workshop
/// source, so without this the display keeps the old wallpaper indefinitely.
pub(crate) async fn drain_pending_monitor_refresh(
    app: &AppHandle,
    state: &AppState,
    extra: &[(String, WallpaperSource)],
) -> Result<(), String> {
    // Peek, do not take: the queue is only rewritten at the end with the
    // entries this pass could not finish (DB error, updater shutdown).
    // Taking up front lost the whole queue when the photo service was not
    // ready yet, and a silent `continue` on a DB error dropped the entry
    // without a trace.
    let queued_snapshot = PENDING_MONITOR_REFRESH
        .lock()
        .map(|queue| queue.clone())
        .unwrap_or_default();
    let mut queued = queued_snapshot.clone();
    queued.extend(extra.iter().cloned());
    if queued.is_empty() {
        return Ok(());
    }
    // Last source per monitor wins (a monitor materialized twice applies once).
    let mut by_monitor: BTreeMap<String, WallpaperSource> = BTreeMap::new();
    for (monitor_id, source) in queued {
        by_monitor.insert(monitor_id, source);
    }
    let sources: Vec<(String, WallpaperSource)> = by_monitor.into_iter().collect();
    let Some(photo) = app.try_state::<crate::commands::photo::PhotoServiceState>() else {
        // No photo service (early startup/tests): leave the queued entries
        // queued (and queue the caller's extras) for a later drain; the
        // sources also stay persisted and restore on launch/reconnect.
        if !extra.is_empty() {
            queue_pending_monitor_refresh(extra.to_vec());
        }
        return Err(
            "the photo service is not ready yet; the queued sources stay queued for a later drain"
                .to_string(),
        );
    };
    // Entries that must stay queued for a later drain, plus the first
    // failure this pass surfaces to the caller (a failed show, an
    // unverifiable persisted source, an updater-shutdown stop): the
    // queue keeps the entries for a later retry either way, but a
    // caller that specifically drained for a successor (playlist
    // delete) must learn its successor did not land instead of
    // reporting success over a display still showing the old source.
    let mut retained: Vec<(String, WallpaperSource)> = Vec::new();
    let mut first_error: Option<String> = None;
    for (idx, (monitor_id, source)) in sources.iter().enumerate() {
        // Apply lock first, then recheck connected/updater *inside* it:
        // both are sampled under the lock an apply must hold, so a
        // disconnect or the updater window opening while this pass waited
        // for the lock cannot be missed by stale pre-lock samples.
        let _apply = crate::commands::monitor::lock_monitor_apply(monitor_id).await;
        if crate::commands::updater::updater_shutdown_requested() {
            first_error.get_or_insert_with(|| {
                "the updater shutdown began before the queued sources could be shown".to_string()
            });
            retained.extend(sources[idx..].iter().cloned());
            break;
        }
        if !crate::commands::monitor::live_monitors(app)
            .iter()
            .any(|m| m.id == *monitor_id)
        {
            continue;
        }
        let still_persisted = match db::monitor_sources(&state.db.lock()) {
            // Canonical compare: the materialized source carries the
            // resolved stored spelling while the persisted row may
            // carry a trimmed twin spelling — exact equality read that
            // as superseded and dropped a live refresh.
            Ok(sources) => sources
                .get(monitor_id)
                .is_some_and(|persisted| monitor_sources_canonically_equal(persisted, source)),
            Err(err) => {
                // DB error is not "superseded": log and keep the entry
                // queued so a later drain retries it.
                tracing::warn!(
                    "backup: could not verify the persisted source for {monitor_id} ({err}); \
                     keeping its materialized source queued for a later drain"
                );
                first_error.get_or_insert_with(|| {
                    format!("could not verify the persisted source for {monitor_id}: {err}")
                });
                retained.push((monitor_id.clone(), source.clone()));
                continue;
            }
        };
        if !still_persisted {
            continue;
        }
        if state
            .host
            .monitor(monitor_id)
            .is_some_and(|rt| monitor_sources_canonically_equal(&rt.source, source))
        {
            continue;
        }
        if state.host.routed_entry_id(monitor_id) != *monitor_id {
            continue;
        }
        match crate::commands::monitor::apply_source(app, state, &photo, monitor_id, source).await {
            Ok(()) => crate::scheduler::note_manual_rotation(Some(monitor_id), true),
            Err(err) => {
                // Surface the failure AND keep the entry queued: the
                // persisted source still restores on the next
                // launch/reconnect, but a caller draining for a
                // successor must not report success while the display
                // still shows the old source, and the next drain
                // retries the show instead of having lost the intent.
                tracing::warn!(
                    "backup: materialized source for {monitor_id} is persisted but was not shown ({err}); keeping it queued for a later drain"
                );
                first_error.get_or_insert_with(|| {
                    format!("could not show the queued source for {monitor_id}: {err}")
                });
                retained.push((monitor_id.clone(), source.clone()));
            }
        }
    }
    // Rewrite the queue: retained entries (plus anything enqueued
    // concurrently during this pass) stay; every other peeked entry is
    // done (applied, superseded, already showing, shadowed, or its
    // monitor is gone — the persisted source restores on reconnect).
    if let Ok(mut queue) = PENDING_MONITOR_REFRESH.lock() {
        // Count-based rewrite: drop exactly the snapshot copies this
        // pass finished (snapshot multiplicity minus retained
        // multiplicity per entry). A set-based filter also dropped a
        // *concurrently re-enqueued duplicate* of a finished snapshot
        // entry — it matched `queued_snapshot`, so the new copy that
        // arrived during this pass was lost with the old one.
        let mut drops: Vec<((String, WallpaperSource), usize)> = Vec::new();
        for entry in &queued_snapshot {
            let retained_count = retained.iter().filter(|r| *r == entry).count();
            let snapshot_count = queued_snapshot.iter().filter(|s| *s == entry).count();
            if !drops.iter().any(|(e, _)| e == entry) {
                drops.push((entry.clone(), snapshot_count - retained_count));
            }
        }
        let mut next: Vec<(String, WallpaperSource)> = Vec::new();
        for entry in queue.iter() {
            if let Some((_, remaining)) = drops.iter_mut().find(|(e, _)| e == entry) {
                if *remaining > 0 {
                    *remaining -= 1;
                    continue;
                }
            }
            next.push(entry.clone());
        }
        for entry in &retained {
            if !next.contains(entry) {
                next.push(entry.clone());
            }
        }
        *queue = next;
    } else {
        first_error.get_or_insert_with(|| {
            "the pending monitor-refresh queue lock was poisoned; the queued sources stay queued"
                .to_string()
        });
    }
    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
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
    /// Cover blurhash paired with `cover_thumbnail_url`. Older backups
    /// lack it (and `added_at`); import then keeps the destination
    /// album's blurhash / stamps import time respectively.
    #[serde(default)]
    pub cover_blurhash: Option<String>,
    /// Original `saved_albums.added_at` (epoch ms), so a restore keeps
    /// the saved album order instead of re-stamping every album with
    /// import time (which collapsed the order to slug-alphabetical).
    #[serde(default)]
    pub added_at: Option<i64>,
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
        cover_blurhash: row.cover_blurhash.clone(),
        added_at: Some(row.added_at),
        image_count: row.image_count,
        is_enabled: row.is_enabled,
    }
}

fn s(err: impl std::fmt::Display) -> String {
    err.to_string()
}

/// Tolerant reader for the stored pending-photo-favorites list, shared by
/// the export read in [`build_backup`] and the import-side restore in
/// [`restore_photo_favorites`]: a strict `get_setting::<Vec<String>>`
/// loses *every* pending id when the blob is mixed-type (`["a", 42,
/// "b"]`) or carries an overflowing number literal, while the tolerant
/// parse keeps every string id (non-strings dropped, overflow literals
/// clamped / unparseable elements salvaged away by
/// [`crate::models::tolerant_json_value`]). Returns the salvaged ids,
/// whether the stored blob may be overwritten (`false` only when a
/// blob is present but is not a salvageable array at all, in which
/// case the raw value must be preserved untouched — see
/// `restore_photo_favorites`), and whether the raw blob differs from
/// the canonical serialization of the salvaged ids (a clean mixed
/// blob like `["a", 42, "b"]` salvages to `["a", "b"]` and must be
/// rewritten clean on import even when no id is added or normalized
/// away — comparing only the salvaged lists never saw the dirt).
fn load_pending_photo_favorite_ids(conn: &Connection) -> Result<(Vec<String>, bool, bool), String> {
    let raw_pending: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            params![truongpaper_core::SETTING_PENDING_FAVORITES],
            |r| r.get(0),
        )
        .optional()
        .map_err(s)?;
    let Some(raw) = raw_pending else {
        return Ok((Vec::new(), true, false));
    };
    let raw_dirty =
        |ids: &[String]| serde_json::to_string(ids).map_or(true, |canonical| canonical != raw);
    if let Ok(ids) = serde_json::from_str::<Vec<String>>(&raw) {
        let dirty = raw_dirty(&ids);
        return Ok((ids, true, dirty));
    }
    match crate::models::tolerant_json_value(&raw) {
        Some(Value::Array(items)) => {
            let ids: Vec<String> = items
                .iter()
                .filter_map(|item| item.as_str().map(String::from))
                .collect();
            let dirty = raw_dirty(&ids);
            Ok((ids, true, dirty))
        }
        _ => {
            // Unsalvageable blob (`overwrite_ok == false`): callers must
            // not silently treat this as "no pending favorites" — warn on
            // every load/export/restore path through this shared reader.
            // The raw value stays preserved untouched for the restore
            // path; an export simply carries no pending ids from it.
            tracing::warn!(
                "stored pending photo favorites blob is not a salvageable array; \
                 treating it as empty here and preserving the raw value untouched"
            );
            Ok((Vec::new(), false, true))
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
        // Tolerant per-row read (see `list_saved_albums_tolerant_full`):
        // the strict core list failed the whole export on one mistyped
        // row, losing every other album with it.
        saved_albums: list_saved_albums_tolerant_full(conn)
            .iter()
            .map(album_backup)
            .collect(),
        photo_favorites: Vec::new(),
        photo_filter: Some(truongpaper_core::load_photo_settings(conn).map_err(s)?).map(|p| {
            PhotoFilterBackup {
                mode: p.filter_mode,
                featured_only: p.featured_only,
            }
        }),
        wallpaper_properties: BTreeMap::new(),
        wallpaper_adjustments: BTreeMap::new(),
        wallpaper_presets: BTreeMap::new(),
        library_index: Vec::new(),
    };
    // Photo favorites: the `is_favorite` rows, unioned with the pending favorites (ids
    // favorited before their photo was downloaded on this machine — they exist only in
    // the pending list and would otherwise be lost by an export/import round trip).
    // Deduped (and trimmed) via the set; sorted by construction.
    let mut photo_favorites: BTreeSet<String> = BTreeSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT id FROM photos_cache WHERE is_favorite = 1 ORDER BY id")
            .map_err(s)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(s)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(s)?;
        photo_favorites.extend(
            rows.into_iter()
                .map(|id| id.trim().to_string())
                .filter(|id| !id.is_empty()),
        );
    }
    // Tolerant salvage read (see `load_pending_photo_favorite_ids`):
    // the strict `get_setting` read lost every pending id on a
    // mixed-type/overflow blob, even though the import-side restore
    // salvages the same blob fine.
    let (pending, _, _) = load_pending_photo_favorite_ids(conn)?;
    photo_favorites.extend(
        pending
            .into_iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty()),
    );
    backup.photo_favorites = photo_favorites.into_iter().collect();
    // One grouped scan for the whole export (see
    // `grouped_presets_by_key`): per-row `list_presets` rescanned the
    // presets table once per wallpaper.
    let presets_by_key = grouped_presets_by_key(conn)?;
    for row in &rows {
        let id = row.wallpaper_id.clone();
        backup.library_index.push(LibraryIndexEntry {
            wallpaper_id: id.clone(),
            title: row.title.clone(),
            workshop_id: row.workshop_id.clone(),
        });
        let props = row.user_properties();
        if !props.is_empty() {
            backup.wallpaper_properties.insert(id.clone(), props);
        }
        // Gate on the sanitizing reader (`row.adjustments` ->
        // `from_stored_json`, which neutralizes overflowing numeric
        // literals), not a raw `from_str` of the stored blob: one `1e999`
        // literal failed the whole-document parse and omitted the entire
        // adjustments entry even though every other field was readable.
        // An entry is stored iff the sanitized value differs from the
        // default (Fill fit), matching the old non-empty-object gate.
        let adjustments = row.adjustments(IpcFitMode::Fill);
        if adjustments != UniversalAdjustments::default() {
            backup.wallpaper_adjustments.insert(id.clone(), adjustments);
        }
        let presets = presets_by_key
            .get(&db::wallpaper_id_canonical_key(&id))
            .cloned()
            .unwrap_or_default();
        if !presets.is_empty() {
            backup.wallpaper_presets.insert(id, presets);
        }
    }
    // Deferred customizations for wallpapers not yet downloaded on this
    // machine exist only in the pending record: union them into the export
    // (like the pending photo favorites above), or a re-export before the
    // download lands would lose them permanently. Live rows/values already
    // exported win per field; pending entries fill only the gaps — except
    // pending monitor sources, which win over the live assignment only
    // while the live source still equals the entry's import-time
    // snapshot (see below).
    let pending_customizations = load_pending_wallpaper_customizations(conn)?;
    if !pending_customizations.wallpapers.is_empty()
        || !pending_customizations.monitor_sources.is_empty()
    {
        let mut known_ids: BTreeSet<String> = backup
            .library_index
            .iter()
            .map(|entry| entry.wallpaper_id.clone())
            .collect();
        // Union by resolved spelling: a pending id that is a canonical
        // twin (zero-padded numeric workshop id) of a live/exported row
        // must land on that row's exported spelling — keying the union
        // by the raw pending id exported the same wallpaper twice
        // (duplicate index entry, split property/preset maps).
        let mut resolved_by_canonical: BTreeMap<String, String> = backup
            .library_index
            .iter()
            .map(|entry| {
                (
                    db::wallpaper_id_canonical_key(&entry.wallpaper_id),
                    entry.wallpaper_id.clone(),
                )
            })
            .collect();
        // Canonical-key set (not raw spellings): a live favorite stored
        // under a twin spelling must still dedupe the resolved pending
        // favorite, or the export carries the same favorite twice.
        let mut favorite_keys: BTreeSet<String> = backup
            .favorites
            .iter()
            .map(|favorite| db::wallpaper_id_canonical_key(favorite))
            .collect();
        for (id, entry) in &pending_customizations.wallpapers {
            let resolved_id = resolved_by_canonical
                .get(&db::wallpaper_id_canonical_key(id))
                .cloned()
                .unwrap_or_else(|| id.clone());
            if entry.favorite && favorite_keys.insert(db::wallpaper_id_canonical_key(&resolved_id))
            {
                backup.favorites.push(resolved_id.clone());
            }
            if let Some(props) = &entry.properties {
                if !props.is_empty() {
                    // Union by property key (existing/live value wins a
                    // conflict): two pending canonical twins resolving
                    // to one exported id each contribute their keys —
                    // `or_insert` kept the first twin's whole map and
                    // dropped every key only the second twin carried.
                    let exported = backup
                        .wallpaper_properties
                        .entry(resolved_id.clone())
                        .or_default();
                    for (key, value) in props {
                        exported.entry(key.clone()).or_insert_with(|| value.clone());
                    }
                }
            }
            if let Some(adj) = &entry.adjustments {
                // Sanitize before export serialization (like every other
                // write path): a pending blob carrying non-finite values
                // (e.g. an overflowing literal salvaged into `f32::INFINITY`
                // on load) would serialize as JSON `null`, and the
                // import-side per-entry parse would then drop the whole
                // entry instead of restoring it with defaults.
                backup
                    .wallpaper_adjustments
                    .entry(resolved_id.clone())
                    .or_insert_with(|| adj.clone().sanitized());
            }
            if !entry.presets.is_empty() {
                // Merge pending presets with the live ones by preset id
                // (union, live wins on a duplicate id): `or_insert` used
                // to drop EVERY pending preset whenever the wallpaper
                // had any live preset, losing not-yet-applied presets.
                let live_presets = backup
                    .wallpaper_presets
                    .entry(resolved_id.clone())
                    .or_default();
                for mut preset in entry.presets.iter().cloned() {
                    preset.adjustments = preset.adjustments.sanitized();
                    if !live_presets
                        .iter()
                        .any(|live| live.preset_id == preset.preset_id)
                    {
                        live_presets.push(preset);
                    }
                }
            }
            if !known_ids.contains(&resolved_id) {
                // No live row (title unknown — the index entry's title is
                // not read on import; the workshop id is recovered from the
                // deterministic `workshop:<id>` key) so a later import can
                // still offer the missing download.
                known_ids.insert(resolved_id.clone());
                resolved_by_canonical.insert(
                    db::wallpaper_id_canonical_key(&resolved_id),
                    resolved_id.clone(),
                );
                backup.library_index.push(LibraryIndexEntry {
                    wallpaper_id: resolved_id.clone(),
                    title: String::new(),
                    workshop_id: resolved_id
                        .strip_prefix("workshop:")
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                });
            }
        }
        for (monitor_id, pending_source) in &pending_customizations.monitor_sources {
            // The deferred intended source wins over the live assignment
            // only while the live source is still the entry's import-time
            // snapshot (`expected_current`) — or there is no live
            // assignment at all: then the live source is the *old* source
            // the deferred source is meant to replace, so exporting it
            // would lose the intended source on re-export (`or_insert`
            // did exactly that: pending only filled monitors with no live
            // assignment at all). If the live source has diverged from
            // the snapshot, the user changed the monitor after the defer
            // and that later choice wins — exporting the stale pending
            // source would silently revert it on re-import.
            let live = backup.monitor_sources.get(monitor_id).cloned();
            let pending_wins = match &live {
                None => true,
                Some(live) => {
                    expected_current_matches(pending_source.expected_current.as_ref(), Some(live))
                }
            };
            if pending_wins {
                backup
                    .monitor_sources
                    .insert(monitor_id.clone(), pending_source.source.clone());
            }
            // Same missing-download synthesis as the pending wallpapers
            // above, for the source this export actually carries: a
            // pending-only Workshop source (no customization entry, no
            // live row) otherwise exports a monitor source naming a
            // wallpaper the index never mentions, so a later import
            // cannot offer its download. Title/workshop id follow the
            // pending-wallpaper form (`workshop:<id>` key).
            let effective_source = if pending_wins {
                Some(&pending_source.source)
            } else {
                live.as_ref()
            };
            if let Some(WallpaperSource::Workshop { wallpaper_id }) = effective_source {
                // Resolved spelling for the known-check (see the pending
                // wallpapers union above): a canonical twin of a live row
                // must not synthesize a duplicate index entry.
                let resolved_id = resolved_by_canonical
                    .get(&db::wallpaper_id_canonical_key(wallpaper_id))
                    .cloned()
                    .unwrap_or_else(|| wallpaper_id.clone());
                if known_ids.insert(resolved_id.clone()) {
                    resolved_by_canonical.insert(
                        db::wallpaper_id_canonical_key(&resolved_id),
                        resolved_id.clone(),
                    );
                    backup.library_index.push(LibraryIndexEntry {
                        wallpaper_id: resolved_id.clone(),
                        title: String::new(),
                        workshop_id: resolved_id
                            .strip_prefix("workshop:")
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                    });
                }
            }
        }
    }
    Ok(backup)
}

/// One preset row salvaged into wire shape (see the per-field salvage
/// note in [`grouped_presets_by_key`]).
fn preset_from_row(
    preset_id: String,
    resolved_id: &str,
    warn_wallpaper_id: &str,
    name: String,
    props: &str,
    adj: &str,
) -> WallpaperPreset {
    // Tolerant per-field salvage for the properties blob, like
    // the wallpaper-level `user_properties` reader: a strict
    // `from_str(...).unwrap_or_default()` emptied *every*
    // property when one field was malformed/overflowing/deep,
    // and the export (or the next preset write) then persisted
    // that empty map. Salvage the readable fields and warn.
    let properties = match serde_json::from_str::<Map<String, Value>>(props) {
        Ok(props) => props,
        Err(err) => {
            tracing::warn!(
                preset_id = %preset_id,
                wallpaper_id = %warn_wallpaper_id,
                "stored preset properties for {warn_wallpaper_id}/{preset_id} \
                 do not parse ({err}); salvaging per-field"
            );
            match crate::models::tolerant_json_value(props) {
                Some(Value::Object(props)) => props,
                _ => Map::new(),
            }
        }
    };
    WallpaperPreset {
        preset_id,
        wallpaper_id: resolved_id.to_string(),
        name,
        properties,
        // `from_stored_json` already sanitizes; the explicit
        // pass keeps the export guarantee obvious (a non-finite
        // here would serialize as `null` and drop the preset
        // entry on import).
        adjustments: UniversalAdjustments::from_stored_json(adj, IpcFitMode::Fill).sanitized(),
    }
}

/// Every preset in the table, grouped by canonical wallpaper key, from
/// ONE scan of `wallpaper_presets`. Export and the all-presets listing
/// used to call [`list_presets`] once per wallpaper, rescanning (and
/// re-salvaging) the whole table per call under the DB lock; an export
/// over N wallpapers paid N full scans. Grouping here pays one scan
/// per export/load operation, and each group resolves its stored
/// wallpaper spelling once.
fn grouped_presets_by_key(
    conn: &Connection,
) -> Result<BTreeMap<String, Vec<WallpaperPreset>>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT preset_id, wallpaper_id, preset_name, user_properties_json, adjustments_json
             FROM wallpaper_presets ORDER BY created_at, preset_id",
        )
        .map_err(s)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(s)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(s)?;
    drop(stmt);
    // Group by canonical key (trim/leading-zero convergence), keeping
    // the scan order (created_at, preset_id) inside each group.
    let mut groups: BTreeMap<String, Vec<(String, String, String, String, String)>> =
        BTreeMap::new();
    for (preset_id, stored_id, name, props, adj) in rows {
        let key = db::wallpaper_id_canonical_key(&stored_id);
        groups
            .entry(key)
            .or_default()
            .push((preset_id, stored_id, name, props, adj));
    }
    // ONE id-scan cache for every group's resolve: the winner
    // spellings come from a single deduped listing (the same winners
    // `resolve_stored_wallpaper_id` picks), instead of a full
    // `wallpaper_configs` scan per group.
    let stored_spellings = existing_wallpaper_spellings(conn)?;
    let mut out: BTreeMap<String, Vec<WallpaperPreset>> = BTreeMap::new();
    for (key, group_rows) in groups {
        // Resolve the stored wallpaper spelling from the shared
        // cache; fall back to the first stored preset spelling
        // trimmed when no wallpaper row resolves.
        let first_stored = group_rows[0].1.clone();
        let resolved_id = stored_spellings
            .get(&key)
            .cloned()
            .unwrap_or_else(|| first_stored.trim().to_string());
        let presets = group_rows
            .into_iter()
            .map(|(preset_id, stored_id, name, props, adj)| {
                preset_from_row(preset_id, &resolved_id, &stored_id, name, &props, &adj)
            })
            .collect();
        out.insert(key, presets);
    }
    Ok(out)
}

pub(crate) fn list_presets(
    conn: &Connection,
    wallpaper_id: &str,
) -> Result<Vec<WallpaperPreset>, String> {
    // Resolve the stored wallpaper id trim/leading-zero like preset
    // apply (`resolve_stored_wallpaper_id` via `require_wallpaper` in
    // `db::apply_preset`): the input may name a padded or zero-padded
    // twin of the stored row, and presets may themselves be stored
    // under any equivalent spelling. An exact `WHERE wallpaper_id = ?1`
    // missed every preset stored under a twin spelling. The grouped
    // scan caches per operation for the multi-wallpaper callers; this
    // single-wallpaper form keeps the one-scan behavior it had.
    let resolved_id = db::resolve_stored_wallpaper_id(conn, wallpaper_id)
        .map_err(s)?
        .unwrap_or_else(|| wallpaper_id.trim().to_string());
    let resolved_key = db::wallpaper_id_canonical_key(&resolved_id);
    let grouped = grouped_presets_by_key(conn)?;
    Ok(grouped
        .into_iter()
        .find_map(|(key, presets)| {
            if key == resolved_key {
                // Re-key each preset at the caller's resolved spelling:
                // the group's resolution came from a stored preset
                // spelling, which converges to the same row but may be
                // spelled differently than this call's resolution.
                Some(
                    presets
                        .into_iter()
                        .map(|mut preset| {
                            preset.wallpaper_id = resolved_id.clone();
                            preset
                        })
                        .collect(),
                )
            } else {
                None
            }
        })
        .unwrap_or_default())
}

/// Per-entry tolerant list parse: each array element is deserialized on its
/// own, malformed entries are skipped and tallied instead of rejecting the
/// whole backup (one corrupt playlist must not lose every other collection).
/// A field that is present but not an array counts as one skipped entry.
fn tolerant_entry_list<T: serde::de::DeserializeOwned>(value: Option<&Value>) -> (Vec<T>, usize) {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return (Vec::new(), 0);
    };
    let Some(entries) = value.as_array() else {
        return (Vec::new(), 1);
    };
    let mut out = Vec::with_capacity(entries.len());
    let mut skipped = 0usize;
    for entry in entries {
        match serde_json::from_value(entry.clone()) {
            Ok(parsed) => out.push(parsed),
            Err(_) => skipped += 1,
        }
    }
    (out, skipped)
}

/// Per-entry tolerant map parse over `value`'s object entries: a malformed
/// value is skipped (and tallied) without dropping its valid siblings. A
/// field present but not an object counts as one skipped entry.
fn tolerant_entry_map<T: serde::de::DeserializeOwned>(
    value: Option<&Value>,
) -> (BTreeMap<String, T>, usize) {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return (BTreeMap::new(), 0);
    };
    let Some(entries) = value.as_object() else {
        return (BTreeMap::new(), 1);
    };
    let mut out = BTreeMap::new();
    let mut skipped = 0usize;
    for (key, entry) in entries {
        match serde_json::from_value(entry.clone()) {
            Ok(parsed) => {
                out.insert(key.clone(), parsed);
            }
            Err(_) => skipped += 1,
        }
    }
    (out, skipped)
}

/// Clamps number literals that overflow `f64` (`1e999`, `-1e999`) to a
/// finite magnitude, string-aware so numbers inside quoted text are
/// untouched. Returns the rewritten text and how many literals were
/// clamped. `serde_json` rejects the whole document for one such
/// literal; clamping keeps every other entry parseable (the clamped
/// entry then flows through the usual per-entry validation/caps).
pub(crate) fn clamp_overflowing_number_literals(text: &str) -> (String, usize) {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut clamped = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push(b);
            i += 1;
            continue;
        }
        if b.is_ascii_digit() || (b == b'-' && bytes.get(i + 1).is_some_and(|n| n.is_ascii_digit()))
        {
            let start = i;
            i += 1;
            while i < bytes.len()
                && matches!(bytes[i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
            {
                i += 1;
            }
            let token = &text[start..i];
            // Overflow oracle is serde_json's own `Number` parser, not
            // std's: std parses correctly rounded, so a near-`f64::MAX`
            // literal (e.g. `17976931348623156225e289`) is finite via
            // std but rejected by serde_json's significand×10^exp
            // arithmetic — and it is serde_json that parses the whole
            // document, so a std-based check left such a literal
            // unclamped and the entry holding it was dropped whole.
            // Syntax-invalid tokens are left for the document parse to
            // reject (the salvage span parser drops those members).
            let overflow = crate::models::is_json_number_syntax(token)
                && match serde_json::from_str::<serde_json::Number>(token) {
                    Ok(number) => !number.as_f64().is_some_and(|v| v.is_finite()),
                    Err(_) => true,
                };
            if overflow {
                clamped += 1;
                out.extend_from_slice(if token.starts_with('-') {
                    b"-1e308"
                } else {
                    b"1e308"
                });
            } else {
                out.extend_from_slice(token.as_bytes());
            }
            continue;
        }
        out.push(b);
        i += 1;
    }
    (
        String::from_utf8(out).unwrap_or_else(|_| text.to_string()),
        clamped,
    )
}

/// Splits `inner` on commas at bracket depth zero (string-aware):
/// the element/member spans of one array/object level, for salvage
/// parsing when the level as a whole does not parse.
fn split_top_level_commas(inner: &str) -> Vec<&str> {
    let mut spans = Vec::new();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    let mut start = 0;
    for (i, ch) in inner.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                spans.push(&inner[start..i]);
                start = i + ch.len_utf8();
            }
            _ => {}
        }
    }
    spans.push(&inner[start..]);
    spans
}

/// Splits one object member span at its first depth-zero `:`.
fn split_object_member(member: &str) -> Option<(&str, &str)> {
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (i, ch) in member.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            ':' if depth == 0 => {
                let (key, rest) = member.split_at(i);
                return Some((key, &rest[1..]));
            }
            _ => {}
        }
    }
    None
}

/// Salvage-parses one JSON span that `serde_json` rejected as a whole
/// (over-deep nesting is the remaining whole-document failure after
/// number clamping): arrays/objects are split at their top level and
/// each element/member is salvaged recursively, dropping the entries
/// that still do not parse (tallied in `dropped`). The depth budget
/// bounds the recursion — a >budget-deep subtree is dropped whole
/// rather than recursed into. Legitimate backup nesting (root →
/// collection → entry → preset → properties) is far below it.
pub(crate) fn salvage_json_span(text: &str, depth: usize, dropped: &mut usize) -> Option<Value> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return Some(value);
    }
    if depth == 0 {
        *dropped += 1;
        return None;
    }
    if text.len() >= 2 && text.starts_with('[') && text.ends_with(']') {
        let mut out = Vec::new();
        for element in split_top_level_commas(&text[1..text.len() - 1]) {
            if let Some(value) = salvage_json_span(element, depth - 1, dropped) {
                out.push(value);
            }
        }
        return Some(Value::Array(out));
    }
    if text.len() >= 2 && text.starts_with('{') && text.ends_with('}') {
        let mut obj = Map::new();
        for member in split_top_level_commas(&text[1..text.len() - 1]) {
            if member.trim().is_empty() {
                continue;
            }
            let Some((key, value)) = split_object_member(member) else {
                *dropped += 1;
                continue;
            };
            let Ok(key) = serde_json::from_str::<String>(key.trim()) else {
                *dropped += 1;
                continue;
            };
            if let Some(value) = salvage_json_span(value, depth - 1, dropped) {
                obj.insert(key, value);
            }
        }
        return Some(Value::Object(obj));
    }
    *dropped += 1;
    None
}

/// Parses and validates backup text (size cap, format, version). The
/// top-level format/version stay strict, but each collection entry is
/// parsed tolerantly (see [`tolerant_entry_list`]/[`tolerant_entry_map`]):
/// malformed entries are skipped and tallied in one warning, never
/// rejecting the whole file.
pub fn parse_backup(text: &str) -> Result<Backup, String> {
    if text.len() as u64 > MAX_BACKUP_BYTES {
        return Err("Backup file is larger than 10 MB".into());
    }
    // Tolerate a UTF-8 BOM (exports edited/saved by Windows editors carry one);
    // `serde_json` rejects it, so strip exactly one leading BOM.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Whole-document parse first. One overflowing number (`1e999`) or
    // one >128-deep entry makes `serde_json` reject the *entire*
    // document, which would lose every other collection: fall back to
    // clamping overflowing literals, then to per-entry salvage parsing
    // (see `salvage_json_span`), tallying the dropped/clamped entries
    // with the other parse skips. Only a document with no salvageable
    // object at all is rejected here.
    let mut skipped = 0usize;
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(err) => {
            let (clamped, clamped_count) = clamp_overflowing_number_literals(text);
            match serde_json::from_str::<Value>(&clamped) {
                Ok(value) => {
                    skipped = clamped_count;
                    value
                }
                Err(_) => {
                    let mut dropped = clamped_count;
                    match salvage_json_span(&clamped, 32, &mut dropped) {
                        Some(value) => {
                            skipped = dropped;
                            value
                        }
                        None => {
                            return Err(format!("Not a TruongPaper backup: {err}"));
                        }
                    }
                }
            }
        }
    };
    if value.get("format").and_then(Value::as_str) != Some(BACKUP_FORMAT) {
        return Err("Not a TruongPaper backup (unknown format)".into());
    }
    match value.get("version").and_then(Value::as_u64) {
        Some(v) if v == u64::from(BACKUP_VERSION) => {}
        Some(v) => return Err(format!("Unsupported backup version {v}")),
        None => return Err("Backup has no version".into()),
    }
    // Per-field adjustment salvage (reusing the pending-load salvage):
    // one bad adjustment field (`null` numeric, bogus `fitMode` variant)
    // previously dropped the WHOLE wallpaper-adjustment entry / preset
    // in the tolerant parses below. Strip only the bad fields so serde
    // defaults fill just those and the entries survive.
    let mut value = value;
    if let Some(salvage_obj) = value.as_object_mut() {
        if let Some(adjustments) = salvage_obj
            .get_mut("wallpaperAdjustments")
            .and_then(Value::as_object_mut)
        {
            for entry in adjustments.values_mut() {
                // Required-field map values: a non-object (stored
                // `null` included) becomes `{}` so the entry survives
                // on defaults instead of dropping at parse.
                if !entry.is_object() {
                    *entry = Value::Object(Map::new());
                }
                salvage_adjustment_fields(entry);
            }
        }
        if let Some(by_wallpaper) = salvage_obj
            .get_mut("wallpaperPresets")
            .and_then(Value::as_object_mut)
        {
            for presets in by_wallpaper.values_mut() {
                if let Some(presets) = presets.as_array_mut() {
                    for preset in presets.iter_mut() {
                        if let Some(preset_obj) = preset.as_object_mut() {
                            // Required field: insert `{}` when missing
                            // and convert a non-object (stored `null`
                            // included) to `{}` (see the pending-load
                            // salvage above).
                            let adjustments = preset_obj
                                .entry("adjustments")
                                .or_insert_with(|| Value::Object(Map::new()));
                            if !adjustments.is_object() {
                                *adjustments = Value::Object(Map::new());
                            }
                            salvage_adjustment_fields(adjustments);
                        }
                    }
                }
            }
        }
    }
    let Some(obj) = value.as_object() else {
        return Err("Invalid backup: top level is not an object".into());
    };
    let get = |key: &str| obj.get(key);
    let (playlists, n) = tolerant_entry_list::<Playlist>(get("playlists"));
    skipped += n;
    let (monitor_sources, n) = tolerant_entry_map::<WallpaperSource>(get("monitorSources"));
    skipped += n;
    let (favorites, n) = tolerant_entry_list::<String>(get("favorites"));
    skipped += n;
    let (saved_albums, n) = tolerant_entry_list::<SavedAlbumBackup>(get("savedAlbums"));
    skipped += n;
    let (photo_favorites, n) = tolerant_entry_list::<String>(get("photoFavorites"));
    skipped += n;
    let (wallpaper_properties, n) =
        tolerant_entry_map::<Map<String, Value>>(get("wallpaperProperties"));
    skipped += n;
    let (wallpaper_adjustments, n) =
        tolerant_entry_map::<UniversalAdjustments>(get("wallpaperAdjustments"));
    skipped += n;
    // Presets nest a list per wallpaper: tolerate per preset, not just per key.
    let mut wallpaper_presets: BTreeMap<String, Vec<WallpaperPreset>> = BTreeMap::new();
    match get("wallpaperPresets").filter(|v| !v.is_null()) {
        None => {}
        Some(Value::Object(by_wallpaper)) => {
            for (key, presets) in by_wallpaper {
                let (parsed_presets, n) = tolerant_entry_list::<WallpaperPreset>(Some(presets));
                skipped += n;
                wallpaper_presets.insert(key.clone(), parsed_presets);
            }
        }
        Some(_) => skipped += 1,
    }
    let (library_index, n) = tolerant_entry_list::<LibraryIndexEntry>(get("libraryIndex"));
    skipped += n;
    // Scalar/singleton fields fall back to their defaults when malformed, on
    // the same tolerant terms (a bad `photoFilter` loses only the filter).
    let created_at = get("createdAt").and_then(Value::as_i64).unwrap_or(0);
    let settings = get("settings").filter(|v| !v.is_null()).cloned();
    let photo_filter = get("photoFilter").filter(|v| !v.is_null()).and_then(|v| {
        match serde_json::from_value::<PhotoFilterBackup>(v.clone()) {
            Ok(parsed) => Some(parsed),
            Err(_) => {
                skipped += 1;
                None
            }
        }
    });
    if skipped > 0 {
        tracing::warn!(
            "backup import: skipped {skipped} malformed entries while parsing the backup file"
        );
    }
    Ok(Backup {
        format: BACKUP_FORMAT.to_string(),
        version: BACKUP_VERSION,
        created_at,
        settings,
        playlists,
        monitor_sources,
        favorites,
        saved_albums,
        photo_favorites,
        photo_filter,
        wallpaper_properties,
        wallpaper_adjustments,
        wallpaper_presets,
        library_index,
    })
}

/// Per-row tolerant `saved_albums` list for the import-time snapshot:
/// decodes *only* the columns the snapshot actually reads
/// (`album_slug`, `cover_blurhash`, `added_at`), tolerantly per row.
/// The old all-columns decode dropped the whole row — losing its
/// blurhash/`added_at` fallback, which the upsert then wiped — for a
/// mistype in a column the snapshot never uses (`image_count`,
/// `is_enabled`, `title`, ...). Columns not selected keep their
/// defaults in the returned rows and are never read by the snapshot
/// caller. Skips are tallied and warned once.
fn list_saved_albums_tolerant(conn: &Connection) -> Vec<SavedAlbumRow> {
    list_saved_albums_tolerant_inner(conn, true, "backup import")
}

/// Per-row tolerant full `saved_albums` list for the export path in
/// [`build_backup`]: one mistyped row is skipped alone instead of
/// failing the whole export (the strict core list's behaviour).
fn list_saved_albums_tolerant_full(conn: &Connection) -> Vec<SavedAlbumRow> {
    list_saved_albums_tolerant_inner(conn, false, "backup export")
}

fn list_saved_albums_tolerant_inner(
    conn: &Connection,
    snapshot_only: bool,
    context: &str,
) -> Vec<SavedAlbumRow> {
    let sql = if snapshot_only {
        "SELECT album_slug, cover_blurhash, added_at
         FROM saved_albums ORDER BY added_at, album_slug"
    } else {
        "SELECT album_slug, title, description, category, album_url, cover_thumbnail_url,
                cover_blurhash, image_count, is_enabled, added_at
         FROM saved_albums ORDER BY added_at, album_slug"
    };
    let mut stmt = match conn.prepare(sql) {
        Ok(stmt) => stmt,
        Err(err) => {
            tracing::warn!("{context}: saved-albums query failed ({err}); continuing without it");
            return Vec::new();
        }
    };
    let rows = match stmt.query_map([], |r| {
        if snapshot_only {
            Ok(SavedAlbumRow {
                album_slug: r.get(0)?,
                // Unused by the snapshot caller; defaults only.
                title: String::new(),
                description: None,
                category: None,
                album_url: String::new(),
                cover_thumbnail_url: None,
                cover_blurhash: r.get(1)?,
                image_count: None,
                is_enabled: true,
                added_at: r.get(2)?,
            })
        } else {
            Ok(SavedAlbumRow {
                album_slug: r.get(0)?,
                title: r.get(1)?,
                description: r.get(2)?,
                category: r.get(3)?,
                album_url: r.get(4)?,
                cover_thumbnail_url: r.get(5)?,
                cover_blurhash: r.get(6)?,
                image_count: r
                    .get::<_, Option<i64>>(7)?
                    .map(|v| v.clamp(0, u32::MAX as i64) as u32),
                is_enabled: r.get::<_, i64>(8)? != 0,
                added_at: r.get(9)?,
            })
        }
    }) {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!("{context}: saved-albums query failed ({err}); continuing without it");
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    let mut skipped = 0usize;
    for row in rows {
        match row {
            Ok(row) => out.push(row),
            Err(_) => skipped += 1,
        }
    }
    if skipped > 0 {
        tracing::warn!(
            "{context}: skipped {skipped} saved-album rows that did not decode \
             while reading existing albums"
        );
    }
    out
}

/// Monitor sources stored by an import, so the caller can refresh what is shown.
pub type AppliedSources = Vec<(String, WallpaperSource)>;

/// Applies everything except settings. Returns the summary (`settings = false`) and the monitor
/// sources that were stored.
pub fn apply_backup(
    conn: &Connection,
    backup: &Backup,
) -> Result<(BackupSummary, AppliedSources), String> {
    let existing: BTreeMap<String, String> = existing_wallpaper_spellings(conn)?;
    let mut summary = BackupSummary::default();
    // Customizations for wallpapers not yet in the destination are deferred
    // (recorded pending below, like photo pending favorites) instead of
    // skipped, and reapplied once the download-missing flow brings them in.
    // First consume any pending record from an earlier import whose
    // wallpapers have since arrived — this import's direct applies below
    // then correctly overwrite them with the newer backup's values.
    let (_, earlier_materialized) = apply_pending_wallpaper_customizations_with_sources(conn)?;
    let mut deferred_favorites: BTreeSet<String> = BTreeSet::new();
    let mut deferred_properties: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut deferred_adjustments: BTreeMap<String, UniversalAdjustments> = BTreeMap::new();
    let mut deferred_presets: BTreeMap<String, Vec<WallpaperPreset>> = BTreeMap::new();
    let mut deferred_presets_total = 0usize;
    let mut deferred_truncated = false;
    // Pending-blob byte budget: start from the loaded record's
    // serialized size and charge every deferred insertion below only
    // its merge *delta* (see `charge_pending_wallpaper_field` /
    // `charge_pending_monitor_source`), refusing (tallied like the
    // count cap) once the total would pass the cap — the count cap
    // alone let a merged record of large entries grow past the
    // backup-file cap. The loaded snapshot is retained so staging a
    // field for an id the loaded record already carries charges just
    // the serialized size change of that entry, and `staged_*` dedupes
    // the id/wrapper overhead across fields staged for the same id.
    let loaded_pending_at_start = load_pending_wallpaper_customizations(conn)?;
    // Canonical-key cache built once per import (see
    // `PendingChargeCache`): every deferred-field charge below looks
    // its loaded/staged entry up here instead of re-canonicalizing
    // every key.
    let mut pending_charge_cache = PendingChargeCache::new(&loaded_pending_at_start);
    let mut pending_blob_bytes = json_blob_len(&loaded_pending_at_start);
    let mut staged_wallpaper_entries: BTreeMap<String, PendingWallpaperCustomization> =
        BTreeMap::new();
    let mut staged_monitor_entries: BTreeMap<String, PendingMonitorSource> = BTreeMap::new();

    // Validate/dedupe before the cap: iterate all (bounded by the file-size
    // cap) and count only *distinct successfully saved* ids toward it, so
    // invalid or duplicate head entries cannot crowd out real playlists
    // behind them. Skip tallies warn once, never per entry.
    let mut applied_playlists: BTreeSet<String> = BTreeSet::new();
    let mut dropped_invalid_playlists = 0usize;
    let mut playlists_truncated = false;
    for p in &backup.playlists {
        // Dedupe before the save: a valid id already saved is skipped without
        // re-saving (a crafted backup repeating one id must not turn into
        // repeated upserts under the lock). The check uses the trimmed id
        // `save_playlist` stores; empty ids get a fresh server id per save
        // and are never deduped. An invalid first entry does not mark its id
        // seen, so a later valid entry with the same id is still processed.
        let dedupe_key = p.playlist_id.trim();
        if !dedupe_key.is_empty() && applied_playlists.contains(dedupe_key) {
            continue;
        }
        if applied_playlists.len() >= MAX_IMPORT_PLAYLISTS {
            playlists_truncated = true;
            break;
        }
        match db::save_playlist(conn, p.clone()) {
            // Count distinct applied ids: a backup repeating one playlist id must not
            // inflate the summary per save (nor consume a second cap slot).
            Ok(saved) => {
                if applied_playlists.insert(saved.playlist_id) {
                    summary.playlists += 1;
                }
            }
            Err(_) => dropped_invalid_playlists += 1,
        }
    }
    if dropped_invalid_playlists > 0 {
        tracing::warn!("backup import: dropped {dropped_invalid_playlists} invalid playlists");
    }
    if playlists_truncated {
        tracing::warn!(
            "backup import: playlists exceed the {MAX_IMPORT_PLAYLISTS} cap; importing the first {MAX_IMPORT_PLAYLISTS} valid distinct playlists"
        );
    }
    {
        // Dedupe + cap: a crafted backup repeating one id 100k times must not turn into
        // 100k DB writes (and a summary count of 100k favorites). The cap counts
        // only ids that exist in the destination (distinct, trimmed): counting
        // every distinct id would let 10k nonexistent ids at the head of the
        // list crowd out every real favorite behind them. Iteration stays
        // bounded by the import file-size cap, like the photo-favorites pass.
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut favorites_truncated = false;
        for raw_id in &backup.favorites {
            // Trim at lookup: an untrimmed id would never match a library row.
            let id = raw_id.trim();
            // Dedupe by canonical key: a zero-padded twin of an id
            // already seen is the same favorite (one apply, one count,
            // one deferral) — not a second distinct favorite.
            let seen_key = db::wallpaper_id_canonical_key(id);
            if id.is_empty() || seen.contains(&seen_key) {
                continue;
            }
            let Some(stored_id) = existing.get(&seen_key) else {
                // Not yet downloaded: defer the favorite instead of
                // dropping it (cap counts distinct deferred ids only).
                // Overlong deferred ids are dropped at staging (tallied
                // like the count/byte caps below): no generated
                // workshop id is ever this long, and persisting one
                // wastes a pending slot on an unmatchable key. The
                // seen-claim happens only AFTER this length check
                // passes, so an overlong raw spelling never claims
                // the canonical key against a later valid twin.
                if id.chars().count() > MAX_DEFERRED_ID_CHARS {
                    deferred_truncated = true;
                    continue;
                }
                // No seen-claim yet: it lands only after a SUCCESSFUL
                // charge below, so an over-budget padded twin (charged
                // by its longer spelling) never claims the canonical
                // key against a later valid twin that fits — the same
                // claim-after-charge order the properties pass uses.
                if deferred_favorites.len() >= MAX_PENDING_WALLPAPER_CUSTOMIZATIONS {
                    deferred_truncated = true;
                } else {
                    // Byte budget (see `pending_blob_bytes`): refuse
                    // past the pending-blob cap, tallied like the
                    // count cap. Merge-aware: only the delta against
                    // the loaded/staged entry for this id is charged.
                    if charge_pending_wallpaper_field(
                        &mut pending_blob_bytes,
                        &loaded_pending_at_start,
                        &mut pending_charge_cache,
                        &mut staged_wallpaper_entries,
                        id,
                        |entry| entry.favorite = true,
                    ) {
                        seen.insert(seen_key);
                        deferred_favorites.insert(id.to_string());
                    } else {
                        deferred_truncated = true;
                    }
                }
                continue;
            };
            seen.insert(seen_key);
            if summary.favorites >= MAX_IMPORT_FAVORITES {
                // Over-cap direct-apply entries are skipped, but scanning
                // CONTINUES: a later not-yet-present wallpaper must still
                // get its deferred staging above instead of being lost
                // behind the direct-apply cap (`break` here dropped it).
                favorites_truncated = true;
                continue;
            }
            db::set_wallpaper_favorite(conn, stored_id, true)?;
            summary.favorites += 1;
        }
        if favorites_truncated {
            tracing::warn!(
                "backup import: favorites exceed the {MAX_IMPORT_FAVORITES} cap; importing the first {MAX_IMPORT_FAVORITES}"
            );
        }
    }
    let mut touched = BTreeSet::new();
    // Property caps + batched warnings: a crafted backup could otherwise
    // carry ~100k property entries (or one giant map) and turn the import
    // into a per-entry warn storm + unbounded blob writes under the DB
    // lock. Only wallpapers actually stored count toward the entry cap;
    // invalid/excess/oversized drops are tallied and warned once each.
    let mut stored_property_wallpapers = 0usize;
    let mut dropped_invalid_properties = 0usize;
    let mut dropped_excess_properties = 0usize;
    let mut oversized_property_blobs = 0usize;
    let mut property_cap_reached = false;
    // Distinct *trimmed* ids only: whitespace-colliding keys (" id" / "id ")
    // are distinct map entries but one wallpaper — the first wins, and the
    // storage cap counts distinct trimmed ids, never raw entries.
    let mut seen_property_ids: BTreeSet<String> = BTreeSet::new();
    // Canonical keys already deferred above: a zero-padded twin of a
    // deferred id is the same pending wallpaper (first entry wins),
    // exactly like the direct path's canonical seen-set below.
    let mut deferred_property_keys: BTreeSet<String> = BTreeSet::new();
    for (raw_id, props) in &backup.wallpaper_properties {
        // Trimmed at lookup/storage: an untrimmed map key would never match a library row.
        let id = raw_id.trim();
        let canonical_key = db::wallpaper_id_canonical_key(id);
        let Some(stored_id) = existing.get(&canonical_key) else {
            // Defer raw (cleaning/caps re-run at reapply time); first
            // trimmed entry wins, like the direct path's stored rule.
            if id.is_empty() {
                continue;
            }
            if !deferred_property_keys.contains(&canonical_key) {
                if id.chars().count() > MAX_DEFERRED_ID_CHARS {
                    deferred_truncated = true;
                } else if deferred_properties.len() >= MAX_PENDING_WALLPAPER_CUSTOMIZATIONS {
                    deferred_truncated = true;
                } else if !props.is_empty() {
                    // Byte budget: a deferred property map is stored
                    // raw, so charge its serialized size here instead
                    // of letting the pending blob grow unchecked.
                    // Merge-aware delta (see
                    // `charge_pending_wallpaper_field`): the wrapper
                    // overhead is charged once per id, and replacing a
                    // loaded entry's properties charges only the size
                    // change.
                    if charge_pending_wallpaper_field(
                        &mut pending_blob_bytes,
                        &loaded_pending_at_start,
                        &mut pending_charge_cache,
                        &mut staged_wallpaper_entries,
                        id,
                        |entry| entry.properties = Some(props.clone()),
                    ) {
                        deferred_properties.insert(id.to_string(), props.clone());
                        deferred_property_keys.insert(canonical_key.clone());
                    } else {
                        deferred_truncated = true;
                    }
                }
            }
            continue;
        };
        // Seen is only recorded once this id is actually stored (below): an
        // entry whose cleaned properties come out empty, or whose blob is
        // oversized, must not mark the id seen — a later whitespace-colliding
        // entry for the same wallpaper may still carry valid properties.
        if seen_property_ids.contains(&canonical_key) {
            continue;
        }
        if stored_property_wallpapers >= MAX_IMPORT_WALLPAPER_PROPERTIES {
            // Skip this direct apply but keep scanning (see the favorites
            // pass): later not-present wallpapers still defer above.
            property_cap_reached = true;
            continue;
        }
        // Same scalar validation as the live property command: non-scalar values and
        // oversized keys from a crafted backup are dropped per entry (counted
        // here, warned once after the loop — never per entry under this lock).
        let mut clean: Map<String, Value> = Map::new();
        for (key, value) in props {
            if crate::models::validate_property_update(key, value).is_err() {
                dropped_invalid_properties += 1;
                continue;
            }
            // Store trimmed keys: an untrimmed key would never match a live property.
            let key = key.trim().to_string();
            if !clean.contains_key(&key) && clean.len() >= MAX_IMPORT_PROPERTIES_PER_WALLPAPER {
                dropped_excess_properties += 1;
                continue;
            }
            clean.insert(key, value.clone());
        }
        if clean.is_empty() {
            continue;
        }
        let blob = serde_json::to_string(&clean).map_err(s)?;
        if blob.len() > MAX_IMPORT_PROPERTY_BLOB_BYTES {
            oversized_property_blobs += 1;
            continue;
        }
        conn.execute(
            "UPDATE wallpaper_configs SET user_properties_json = ?1, updated_at = ?2
             WHERE wallpaper_id = ?3",
            params![blob, now_ms(), stored_id],
        )
        .map_err(s)?;
        touched.insert(canonical_key.clone());
        seen_property_ids.insert(canonical_key);
        stored_property_wallpapers += 1;
    }
    if dropped_invalid_properties > 0 {
        tracing::warn!(
            "backup import: dropped {dropped_invalid_properties} invalid wallpaper properties"
        );
    }
    if dropped_excess_properties > 0 {
        tracing::warn!(
            "backup import: dropped {dropped_excess_properties} wallpaper properties over \
             the {MAX_IMPORT_PROPERTIES_PER_WALLPAPER}-per-wallpaper cap"
        );
    }
    if oversized_property_blobs > 0 {
        tracing::warn!(
            "backup import: skipped {oversized_property_blobs} wallpaper property sets over \
             the {MAX_IMPORT_PROPERTY_BLOB_BYTES}-byte blob cap"
        );
    }
    if property_cap_reached {
        tracing::warn!(
            "backup import: wallpaper properties exceed the {MAX_IMPORT_WALLPAPER_PROPERTIES} \
             cap; importing the first {MAX_IMPORT_WALLPAPER_PROPERTIES}"
        );
    }
    {
        // Same distinct-trimmed-id entry cap as the property pass above:
        // whitespace-colliding keys dedupe to the first entry, and at most
        // MAX_IMPORT_WALLPAPER_PROPERTIES distinct wallpapers are written.
        let mut seen_adjustment_ids: BTreeSet<String> = BTreeSet::new();
        let mut deferred_adjustment_keys: BTreeSet<String> = BTreeSet::new();
        let mut stored_adjustments = 0usize;
        let mut adjustments_truncated = false;
        for (raw_id, adj) in &backup.wallpaper_adjustments {
            let id = raw_id.trim();
            let canonical_key = db::wallpaper_id_canonical_key(id);
            let Some(stored_id) = existing.get(&canonical_key) else {
                // A default/no-op adjustments entry is exempt (like an
                // empty properties map / empty preset list on their
                // deferral paths): it stages nothing and must not claim
                // the canonical key, or a later twin entry carrying
                // real adjustments for the same wallpaper is blocked.
                let sanitized = adj.clone().sanitized();
                if sanitized == UniversalAdjustments::default() {
                    continue;
                }
                if !id.is_empty()
                    && id.chars().count() <= MAX_DEFERRED_ID_CHARS
                    && !deferred_adjustment_keys.contains(&canonical_key)
                    && deferred_adjustments.len() < MAX_PENDING_WALLPAPER_CUSTOMIZATIONS
                {
                    // Sanitize before deferring (like the direct path's
                    // `set_adjustments` below): a non-finite/out-of-range
                    // f32 serializes as `null` into the pending record,
                    // and the whole record then fails to load, dropping
                    // every other deferred customization with it.
                    // Merge-aware delta charge (see the
                    // deferred-properties charge above).
                    if charge_pending_wallpaper_field(
                        &mut pending_blob_bytes,
                        &loaded_pending_at_start,
                        &mut pending_charge_cache,
                        &mut staged_wallpaper_entries,
                        id,
                        |entry| entry.adjustments = Some(sanitized.clone()),
                    ) {
                        deferred_adjustments.insert(id.to_string(), sanitized);
                        deferred_adjustment_keys.insert(canonical_key.clone());
                    } else {
                        deferred_truncated = true;
                    }
                } else if !id.is_empty() && !deferred_adjustment_keys.contains(&canonical_key) {
                    deferred_truncated = true;
                }
                continue;
            };
            // Seen is only recorded once this entry is actually stored
            // (below), and a default/no-op entry is exempt entirely
            // (like the properties pass's empty-cleaned exemption and
            // the presets pass's empty-list exemption): applying the
            // default here and claiming the canonical key would block a
            // later canonical-twin entry carrying real adjustments for
            // the same wallpaper.
            if seen_adjustment_ids.contains(&canonical_key) {
                continue;
            }
            let sanitized = adj.sanitized();
            if sanitized == UniversalAdjustments::default() {
                continue;
            }
            if stored_adjustments >= MAX_IMPORT_WALLPAPER_PROPERTIES {
                // Skip this direct apply but keep scanning (see the
                // favorites pass): later not-present wallpapers still
                // defer above.
                adjustments_truncated = true;
                continue;
            }
            db::set_adjustments(conn, stored_id, &sanitized)?;
            seen_adjustment_ids.insert(canonical_key.clone());
            touched.insert(canonical_key);
            stored_adjustments += 1;
        }
        if adjustments_truncated {
            tracing::warn!(
                "backup import: wallpaper adjustments exceed the {MAX_IMPORT_WALLPAPER_PROPERTIES} \
                 cap; importing the first {MAX_IMPORT_WALLPAPER_PROPERTIES} distinct wallpapers"
            );
        }
    }
    let mut presets_total = 0usize;
    // Preset caps count *valid distinct* presets only: invalid head entries
    // and duplicates (`INSERT OR IGNORE` no-ops) must not consume the
    // per-wallpaper or total slots ahead of real presets behind them.
    // Over-cap drops are tallied and warned once, after the loop.
    let mut preset_per_wallpaper_dropped = 0usize;
    let mut preset_total_cap_reached = false;
    // Direct-path presets skipped for an invalid name/id (the pending
    // path tallies the same drops separately above): warned once below
    // instead of vanishing silently.
    let mut dropped_invalid_direct_presets = 0usize;
    let mut dropped_invalid_preset_properties = 0usize;
    let mut dropped_excess_preset_properties = 0usize;
    let mut oversized_preset_blobs = 0usize;
    // Per-wallpaper preset counts keyed by *canonical* id, persisted across
    // map entries: whitespace/zero-pad-colliding keys for one wallpaper
    // share one counter, so the per-wallpaper cap cannot be reset by
    // re-spelling the key.
    let mut preset_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut deferred_preset_keys: BTreeSet<String> = BTreeSet::new();
    // Preset ids already stored (trimmed): duplicates are skipped before
    // the property cleaning/serialization below. Ids dropped by the caps or
    // by the blob check are not marked seen (see at the insert point).
    let mut seen_preset_ids: BTreeSet<String> = BTreeSet::new();
    for (raw_id, presets) in &backup.wallpaper_presets {
        let id = raw_id.trim();
        let canonical_key = db::wallpaper_id_canonical_key(id);
        let Some(stored_id) = existing.get(&canonical_key) else {
            // Defer raw (validation/caps re-run at reapply time); first
            // trimmed entry wins, total deferred presets capped.
            if !id.is_empty() && !deferred_preset_keys.contains(&canonical_key) {
                // Cap distinct pending *wallpapers*, not just preset count.
                // Each new distinct entry counts 1 toward
                // MAX_PENDING_WALLPAPER_CUSTOMIZATIONS (like the other
                // deferred collections) in addition to the
                // total-presets cap. An empty preset list stores no
                // entry at all (the same guard as deferred properties):
                // storing `[]` would block a later whitespace-twin entry
                // carrying real presets (first trimmed entry wins) and
                // would overwrite a stored list with `[]` at merge time.
                if id.chars().count() > MAX_DEFERRED_ID_CHARS
                    || deferred_presets.len() >= MAX_PENDING_WALLPAPER_CUSTOMIZATIONS
                    || deferred_presets_total + presets.len() > MAX_IMPORT_PRESETS_TOTAL
                {
                    deferred_truncated = true;
                } else if !presets.is_empty() {
                    // Sanitize each preset's adjustments before deferring
                    // (like the direct path's row write below): the same
                    // non-finite-f32 `null` poison must not be able to
                    // fail loading the whole pending record.
                    let sanitized_presets: Vec<WallpaperPreset> = presets
                        .iter()
                        .cloned()
                        .map(|mut p| {
                            p.adjustments = p.adjustments.sanitized();
                            p
                        })
                        .collect();
                    // Byte budget: merge-aware delta charge like the
                    // other deferred entries (see
                    // `charge_pending_wallpaper_field`).
                    if charge_pending_wallpaper_field(
                        &mut pending_blob_bytes,
                        &loaded_pending_at_start,
                        &mut pending_charge_cache,
                        &mut staged_wallpaper_entries,
                        id,
                        |entry| entry.presets = sanitized_presets.clone(),
                    ) {
                        deferred_presets_total += presets.len();
                        deferred_presets.insert(id.to_string(), sanitized_presets);
                        deferred_preset_keys.insert(canonical_key.clone());
                    } else {
                        deferred_truncated = true;
                    }
                }
            }
            continue;
        };
        for p in presets {
            // Validate before the caps: invalid entries (blank/overlong name,
            // empty/overlong preset id — the backend generates preset ids
            // server-side and bounds ids at 512 chars) never consume a
            // per-wallpaper or total slot ahead of valid presets behind them.
            let name = p.name.trim();
            let preset_id = p.preset_id.trim();
            if name.is_empty()
                || name.chars().count() > 128
                || preset_id.is_empty()
                || preset_id.chars().count() > 512
            {
                dropped_invalid_direct_presets += 1;
                continue;
            }
            if presets_total >= MAX_IMPORT_PRESETS_TOTAL {
                // Stop applying THIS wallpaper's presets but keep scanning
                // the remaining wallpapers (see the favorites pass): a
                // later not-present wallpaper must still get its deferred
                // presets staged above instead of being lost behind the
                // direct-apply total cap.
                preset_total_cap_reached = true;
                break;
            }
            let inserted_for_wallpaper = preset_counts.get(&canonical_key).copied().unwrap_or(0);
            if inserted_for_wallpaper >= MAX_IMPORT_PRESETS_PER_WALLPAPER {
                preset_per_wallpaper_dropped += 1;
                continue;
            }
            // Dedupe check before cleaning/serialization: a repeat of an id
            // already stored is skipped without re-cleaning it. The id is
            // only *marked* seen once this entry is actually stored (after
            // the blob check, at the insert below): an oversized-blob entry
            // must not consume the id for a later valid entry under another
            // wallpaper spelling that carries valid properties.
            if seen_preset_ids.contains(preset_id) {
                continue;
            }
            let mut clean_props: Map<String, Value> = Map::new();
            for (key, value) in &p.properties {
                if crate::models::validate_property_update(key, value).is_err() {
                    dropped_invalid_preset_properties += 1;
                    continue;
                }
                // Store trimmed keys, as in the live property update above.
                let key = key.trim().to_string();
                if !clean_props.contains_key(&key)
                    && clean_props.len() >= MAX_IMPORT_PROPERTIES_PER_WALLPAPER
                {
                    dropped_excess_preset_properties += 1;
                    continue;
                }
                clean_props.insert(key, value.clone());
            }
            let props_blob = serde_json::to_string(&clean_props).map_err(s)?;
            if props_blob.len() > MAX_IMPORT_PROPERTY_BLOB_BYTES {
                oversized_preset_blobs += 1;
                continue;
            }
            // Stored (or already present as an `INSERT OR IGNORE` no-op):
            // only now is the id marked seen for later repeats.
            seen_preset_ids.insert(preset_id.to_string());
            let inserted = conn
                .execute(
                    "INSERT OR IGNORE INTO wallpaper_presets
                        (preset_id, wallpaper_id, preset_name, user_properties_json,
                         adjustments_json, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        preset_id,
                        stored_id,
                        name,
                        props_blob,
                        serde_json::to_string(&p.adjustments.sanitized()).map_err(s)?,
                        now_ms(),
                    ],
                )
                .map_err(s)?;
            // Count (and mark the wallpaper touched) only for rows actually inserted:
            // `INSERT OR IGNORE` over an existing preset_id changes nothing.
            if inserted > 0 {
                presets_total += 1;
                *preset_counts.entry(canonical_key.clone()).or_insert(0) += 1;
                touched.insert(canonical_key.clone());
            }
        }
    }
    if preset_total_cap_reached {
        tracing::warn!(
            "backup import: preset cap of {MAX_IMPORT_PRESETS_TOTAL} reached; skipping the rest"
        );
    }
    if preset_per_wallpaper_dropped > 0 {
        tracing::warn!(
            "backup import: dropped {preset_per_wallpaper_dropped} presets over the \
             {MAX_IMPORT_PRESETS_PER_WALLPAPER}-per-wallpaper cap"
        );
    }
    if dropped_invalid_direct_presets > 0 {
        tracing::warn!(
            "backup import: skipped {dropped_invalid_direct_presets} presets with invalid \
             names/ids"
        );
    }
    if dropped_invalid_preset_properties > 0 {
        tracing::warn!(
            "backup import: dropped {dropped_invalid_preset_properties} invalid preset properties"
        );
    }
    if dropped_excess_preset_properties > 0 {
        tracing::warn!(
            "backup import: dropped {dropped_excess_preset_properties} preset properties over \
             the {MAX_IMPORT_PROPERTIES_PER_WALLPAPER}-per-preset cap"
        );
    }
    if oversized_preset_blobs > 0 {
        tracing::warn!(
            "backup import: skipped {oversized_preset_blobs} presets over the \
             {MAX_IMPORT_PROPERTY_BLOB_BYTES}-byte property blob cap"
        );
    }
    summary.wallpapers = touched.len();

    let known_playlists: BTreeSet<String> = db::list_playlists(conn)?
        .into_iter()
        .map(|p| p.playlist_id)
        .collect();
    let mut applied_sources = Vec::new();
    // Validate/dedupe before the cap: iterate all entries and count only
    // valid distinct monitors toward it, so invalid/duplicate head entries
    // cannot crowd out real sources behind them.
    let mut seen_monitors: BTreeSet<String> = BTreeSet::new();
    let mut sources_truncated = false;
    // Dropped-source tallies (warned once below): unknown-playlist and
    // empty-id sources land on no apply/defer path and previously
    // vanished without a trace.
    let mut dropped_unknown_playlist_sources = 0usize;
    let mut dropped_empty_source_ids = 0usize;
    // Valid sources skipped for a bad monitor key (empty/overlong), and
    // deferrals that failed for a bad key or the pending byte budget:
    // both previously vanished without a trace (the deferral `continue`
    // and the byte-budget `deferred_truncated` flag were untallied here).
    let mut dropped_bad_monitor_keys = 0usize;
    let mut dropped_failed_deferrals = 0usize;
    // Monitor sources naming a not-yet-present wallpaper defer like the
    // per-wallpaper customizations above, snapshot against the persisted
    // source each monitor shows at import time (superseded check at
    // reapply time in `apply_pending_wallpaper_customizations`).
    // Propagate: swallowing the error recorded `expected_current: None`
    // for monitors that do show a source, so the deferred entry later
    // mismatched (or matched wrongly) and was dropped/applied against the
    // wrong snapshot. Failing the import recording keeps the retry honest.
    let sources_before_import = db::monitor_sources(conn)?;
    let mut deferred_monitor_sources: BTreeMap<String, PendingMonitorSource> = BTreeMap::new();
    let mut seen_deferred_monitors: BTreeSet<String> = BTreeSet::new();
    for (monitor, source) in backup.monitor_sources.iter() {
        // Trim everywhere (mirroring the monitor-key trim below): an untrimmed inner
        // workshop/playlist id would never match a library row/playlist, and storing
        // it verbatim would leave a source no live lookup can resolve.
        let mut clean_source = match source {
            WallpaperSource::Workshop { wallpaper_id } => WallpaperSource::Workshop {
                wallpaper_id: wallpaper_id.trim().to_string(),
            },
            WallpaperSource::Playlist { playlist_id } => WallpaperSource::Playlist {
                playlist_id: playlist_id.trim().to_string(),
            },
            WallpaperSource::PhotoApi | WallpaperSource::None => source.clone(),
        };
        // Persist the resolved stored spelling for a workshop source
        // naming a legacy padded/zero-padded row (canonical lookup).
        let resolved_workshop_id = match &clean_source {
            WallpaperSource::Workshop { wallpaper_id } => existing
                .get(&db::wallpaper_id_canonical_key(wallpaper_id))
                .cloned(),
            _ => None,
        };
        if let Some(stored_id) = resolved_workshop_id {
            clean_source = WallpaperSource::Workshop {
                wallpaper_id: stored_id,
            };
        }
        let ok = match &clean_source {
            WallpaperSource::PhotoApi | WallpaperSource::None => true,
            WallpaperSource::Workshop { wallpaper_id } => {
                existing.contains_key(&db::wallpaper_id_canonical_key(wallpaper_id))
            }
            WallpaperSource::Playlist { playlist_id } => {
                known_playlists.contains(playlist_id.trim())
            }
        };
        // Store the trimmed id: an untrimmed key would never match a live monitor.
        // Whitespace-colliding keys (" M1" / "M1 ") dedupe to the first one applied.
        let monitor_id = monitor.trim();
        if !ok {
            match &clean_source {
                WallpaperSource::Playlist { playlist_id } if playlist_id.is_empty() => {
                    dropped_empty_source_ids += 1;
                }
                WallpaperSource::Playlist { .. } => {
                    dropped_unknown_playlist_sources += 1;
                }
                WallpaperSource::Workshop { wallpaper_id } if wallpaper_id.is_empty() => {
                    dropped_empty_source_ids += 1;
                }
                _ => {}
            }
            // Defer only a Workshop source naming a (trimmed, non-empty)
            // wallpaper that simply is not in the destination yet — an
            // unknown playlist stays dropped. First trimmed monitor wins;
            // applied + deferred together honor the sources cap.
            if let WallpaperSource::Workshop { wallpaper_id } = &clean_source {
                if !wallpaper_id.is_empty()
                    && wallpaper_id.chars().count() <= MAX_DEFERRED_ID_CHARS
                    && !monitor_id.is_empty()
                    && monitor_id.len() <= 256
                    && !seen_deferred_monitors.contains(monitor_id)
                    && !seen_monitors.contains(monitor_id)
                {
                    if applied_sources.len() + deferred_monitor_sources.len() >= MAX_IMPORT_SOURCES
                    {
                        sources_truncated = true;
                        dropped_failed_deferrals += 1;
                    } else {
                        // Byte budget: charge the deferred source entry
                        // like the other deferred collections (the ids
                        // alone were previously unchecked here).
                        let pending_source = PendingMonitorSource {
                            source: clean_source.clone(),
                            // A system-default PhotoApi row at import
                            // time is unassigned, not a user choice to
                            // snapshot (see `expected_current_for`).
                            expected_current: expected_current_for(
                                sources_before_import.get(monitor_id),
                            ),
                        };
                        // Merge-aware delta charge (see
                        // `charge_pending_monitor_source`).
                        if charge_pending_monitor_source(
                            &mut pending_blob_bytes,
                            &loaded_pending_at_start,
                            &mut staged_monitor_entries,
                            monitor_id,
                            pending_source.clone(),
                        ) {
                            seen_deferred_monitors.insert(monitor_id.to_string());
                            deferred_monitor_sources.insert(monitor_id.to_string(), pending_source);
                        } else {
                            deferred_truncated = true;
                            dropped_failed_deferrals += 1;
                        }
                    }
                } else if !wallpaper_id.is_empty()
                    && (monitor_id.is_empty()
                        || monitor_id.len() > 256
                        || wallpaper_id.chars().count() > MAX_DEFERRED_ID_CHARS)
                {
                    // Deferral failed on the monitor key itself (or an
                    // overlong deferred wallpaper id): tally it (with
                    // the bad-key count) instead of vanishing.
                    dropped_bad_monitor_keys += 1;
                    dropped_failed_deferrals += 1;
                }
            }
            continue;
        }
        if monitor_id.is_empty() || monitor_id.len() > 256 {
            // A valid source with a bad monitor key: tally + log below
            // instead of silently skipping it.
            dropped_bad_monitor_keys += 1;
            continue;
        }
        // First trimmed monitor wins across both paths: a valid twin sorted
        // after a deferred entry for the same monitor must not apply (the
        // deferred record would later materialize over it — "second wins").
        if seen_deferred_monitors.contains(monitor_id) {
            continue;
        }
        if !seen_monitors.insert(monitor_id.to_string()) {
            continue;
        }
        if applied_sources.len() + deferred_monitor_sources.len() >= MAX_IMPORT_SOURCES {
            // Skip this direct apply but keep scanning (see the favorites
            // pass): later entries still tally/defer-skip correctly
            // instead of vanishing unscanned behind the cap.
            sources_truncated = true;
            continue;
        }
        db::set_monitor_source(conn, monitor_id, &clean_source)?;
        applied_sources.push((monitor_id.to_string(), clean_source));
    }
    if sources_truncated {
        tracing::warn!(
            "backup import: monitor sources exceed the {MAX_IMPORT_SOURCES} cap; importing the first {MAX_IMPORT_SOURCES} valid distinct sources"
        );
    }
    if dropped_unknown_playlist_sources > 0 {
        tracing::warn!(
            "backup import: dropped {dropped_unknown_playlist_sources} monitor source(s) \
             naming unknown playlists"
        );
    }
    if dropped_empty_source_ids > 0 {
        tracing::warn!(
            "backup import: dropped {dropped_empty_source_ids} monitor source(s) with \
             empty wallpaper/playlist ids"
        );
    }
    if dropped_bad_monitor_keys > 0 {
        tracing::warn!(
            "backup import: dropped {dropped_bad_monitor_keys} monitor source(s) with \
             empty/overlong monitor keys"
        );
    }
    if dropped_failed_deferrals > 0 {
        tracing::warn!(
            "backup import: failed to defer {dropped_failed_deferrals} monitor \
             source(s) for not-yet-present wallpapers (bad monitor key or \
             pending-record budget/cap)"
        );
    }
    // Validate/dedupe before the cap: iterate all albums and count only
    // distinct valid slugs toward it. Skips are tallied and warned once —
    // a crafted backup with thousands of invalid slugs must not become a
    // per-slug warn storm under the DB lock.
    let mut seen_album_slugs: BTreeSet<String> = BTreeSet::new();
    // Validate/dedupe/cap first, then store in one bulk pass (see below):
    // a per-album upsert + set-enabled here re-scanned/re-sorted every
    // stored slug per album under the DB lock — O(n²) on a 10k-album
    // backup, hanging the import while blocking the DB.
    let mut pending_albums: Vec<(SavedAlbumUpsert, bool)> = Vec::new();
    // Destination albums snapshot (canonical slug -> row): an existing
    // album keeps its stored blurhash when the backup carries none (older
    // backups, or a cover-less entry), instead of the upsert wiping it
    // whenever the backup carries a cover URL. Keyed canonically so a
    // legacy non-canonical stored slug still matches. The row kept per
    // canonical slug is the one the bulk upsert will actually survive
    // on (mirroring `upsert_saved_albums_bulk`'s legacy merge, in the
    // same `added_at, album_slug` order): the exact-slug row when one
    // exists, otherwise the FIRST legacy twin (the one renamed onto the
    // canonical slug; later twins are deleted). A plain `collect()`
    // kept the LAST twin instead, pairing the backup cover with a
    // deleted twin's blurhash.
    let existing_albums: std::collections::HashMap<String, SavedAlbumRow> = {
        let mut by_canonical: std::collections::HashMap<String, SavedAlbumRow> =
            std::collections::HashMap::new();
        for row in list_saved_albums_tolerant(conn) {
            let key = truongpaper_core::parse_album_slug(&row.album_slug)
                .unwrap_or_else(|| row.album_slug.clone());
            if row.album_slug == key {
                // Exact-slug survivor: wins over every legacy twin,
                // whenever it appears in the scan.
                by_canonical.insert(key, row);
            } else {
                // First legacy twin wins (the rename survivor); later
                // twins never overwrite it.
                by_canonical.entry(key).or_insert(row);
            }
        }
        by_canonical
    };
    let mut invalid_album_slugs = 0usize;
    let mut overlong_album_entries = 0usize;
    let mut albums_truncated = false;
    for album in &backup.saved_albums {
        // Normalize/validate the slug; a malformed album is skipped, never stored with a
        // verbatim URL (the shell-open sink must only ever see the canonical album page).
        let Some(slug) = truongpaper_core::parse_album_slug(&album.album_slug) else {
            invalid_album_slugs += 1;
            continue;
        };
        // Length caps (see the `MAX_IMPORT_ALBUM_*` constants): an over-cap
        // slug/title/category/description — or a backup album URL far beyond
        // anything an export produces (the stored URL is rebuilt from the
        // capped slug regardless) — rejects the entry fail-closed. Checked
        // before dedupe/cap accounting so a rejected entry neither marks the
        // slug seen nor consumes a slot a later valid duplicate can use.
        let album_url_over_cap = album.album_url.len() > MAX_IMPORT_ALBUM_COVER_URL_BYTES;
        if slug.len() > MAX_IMPORT_ALBUM_SLUG_BYTES
            || album.title.len() > MAX_IMPORT_ALBUM_TITLE_BYTES
            || album
                .category
                .as_deref()
                .is_some_and(|c| c.len() > MAX_IMPORT_ALBUM_CATEGORY_BYTES)
            || album
                .description
                .as_deref()
                .is_some_and(|d| d.len() > MAX_IMPORT_ALBUM_DESCRIPTION_BYTES)
            || album_url_over_cap
        {
            overlong_album_entries += 1;
            continue;
        }
        if seen_album_slugs.contains(&slug) {
            continue;
        }
        if pending_albums.len() >= MAX_IMPORT_ALBUMS {
            albums_truncated = true;
            break;
        }
        let cover = album.cover_thumbnail_url.clone().filter(|url| {
            url.len() <= MAX_IMPORT_ALBUM_COVER_URL_BYTES
                && truongpaper_photo_api::is_allowed_image_url(url)
        });
        let existing_album = existing_albums.get(&slug);
        // Blurhash pairing: the backup's own (validated, capped like the
        // cover URL) wins; an existing destination album's blurhash is
        // kept when the backup carries none — including when the backup
        // carries a cover but no blurhash (older backups), which used to
        // wipe the destination blurhash through the upsert's cover branch.
        let cover_blurhash = album
            .cover_blurhash
            .clone()
            .filter(|h| !h.is_empty() && h.len() <= MAX_IMPORT_ALBUM_COVER_URL_BYTES)
            .or_else(|| existing_album.and_then(|row| row.cover_blurhash.clone()));
        // `added_at`: the backup's original timestamp (positive) restores
        // the saved order; missing/invalid stamps fall back to the
        // existing destination row's, then import time. (The upsert's
        // conflict path preserves a stored row's `added_at` regardless.)
        let added_at = album
            .added_at
            .filter(|v| *v > 0)
            .or_else(|| existing_album.map(|row| row.added_at))
            .unwrap_or_else(now_ms);
        // First occurrence wins (duplicates are skipped above). The bulk
        // store below applies the upsert and the enabled flag together per
        // album, so a stored album never transiently keeps a previous
        // enabled state.
        seen_album_slugs.insert(slug.clone());
        pending_albums.push((
            SavedAlbumUpsert {
                album_slug: slug.clone(),
                title: album.title.clone(),
                description: album.description.clone(),
                category: album.category.clone(),
                album_url: format!("https://iantruongphotography.com/album/{slug}"),
                cover_thumbnail_url: cover,
                cover_blurhash,
                image_count: album.image_count,
                added_at,
            },
            album.is_enabled,
        ));
    }
    // One snapshot + one prepared statement + primary-key writes for the
    // whole batch (see `upsert_saved_albums_bulk`), still inside the
    // import's DB lock/transaction. Entries the bulk store could not apply
    // are tallied as failed upserts, matching the per-album tally before.
    let stored_albums =
        truongpaper_core::upsert_saved_albums_bulk(conn, &pending_albums).map_err(s)?;
    let failed_album_upserts = pending_albums.len() - stored_albums;
    if invalid_album_slugs > 0 {
        tracing::warn!(
            "backup import: skipped {invalid_album_slugs} saved albums with invalid slugs"
        );
    }
    if overlong_album_entries > 0 {
        tracing::warn!(
            "backup import: skipped {overlong_album_entries} saved albums with overlong slug/title/description/category/url fields"
        );
    }
    if failed_album_upserts > 0 {
        tracing::warn!(
            "backup import: skipped {failed_album_upserts} saved albums whose upsert failed"
        );
    }
    if albums_truncated {
        tracing::warn!(
            "backup import: saved albums exceed the {MAX_IMPORT_ALBUMS} cap; importing the first {MAX_IMPORT_ALBUMS} valid distinct albums"
        );
    }
    // One transaction for the whole restore (the per-id form rewrites the pending
    // favorites JSON on every call — O(n²) on a large backup).
    // Trimmed at lookup: an untrimmed id would never match a cache row (or a pending id).
    // The 10k cap applies to *distinct valid* ids: iterate all (bounded by the import
    // file-size cap), trim/filter/dedupe first, then take — capping first would lose
    // favorites past 10k entries whenever the head of the list is duplicates,
    // whitespace or overlong ids.
    let mut seen_favorites: BTreeSet<String> = BTreeSet::new();
    let mut favorite_ids: Vec<String> = Vec::new();
    // Distinct-id cap (generous: a real library is orders of magnitude
    // smaller): bounds the dedupe set + batched restore work a crafted
    // backup can force, without the old blind 10k pre-cap below.
    const MAX_PHOTO_FAVORITE_IDS: usize = 200_000;
    let mut photo_favorites_truncated = false;
    for raw_id in &backup.photo_favorites {
        let id = raw_id.trim();
        if id.is_empty() || id.len() > 256 || !seen_favorites.insert(id.to_string()) {
            continue;
        }
        if favorite_ids.len() >= MAX_PHOTO_FAVORITE_IDS {
            photo_favorites_truncated = true;
            break;
        }
        // No 10k pre-cap here: the restore's own pending-favorites cap
        // (existing pendings included, with its truncation tally) governs
        // how many land — a blind 10k pre-cap would silently drop ids
        // past the cap even when the pending budget had room for them.
        favorite_ids.push(id.to_string());
    }
    if photo_favorites_truncated {
        tracing::warn!(
            "backup import: photo favorites exceed the {MAX_PHOTO_FAVORITE_IDS} distinct-id cap; \
             restoring the first {MAX_PHOTO_FAVORITE_IDS}"
        );
    }
    restore_photo_favorites(conn, &favorite_ids)?;
    if let Some(filter) = &backup.photo_filter {
        save_photo_filter_in(conn, filter)?;
    }

    // Missing workshop ids are reported only in canonical form (ASCII digits
    // with leading zeros stripped, 6–12 digits and non-zero — the same rule
    // `parse_workshop_id` applies), distinct and capped: a crafted backup
    // must not smuggle arbitrary strings (or an unbounded list) into the
    // summary the UI offers to re-download. Drops are tallied, warned once.
    const MAX_MISSING_WORKSHOP_IDS: usize = 10_000;
    let mut missing: Vec<String> = Vec::new();
    let mut seen_missing: BTreeSet<String> = BTreeSet::new();
    let mut dropped_missing_ids = 0usize;
    let mut missing_truncated = false;
    for entry in &backup.library_index {
        if existing.contains_key(&db::wallpaper_id_canonical_key(&entry.wallpaper_id)) {
            continue;
        }
        // Fallback: when `workshop_id` is `None`/invalid, parse the
        // `workshop:<digits>` spelling from `wallpaper_id` itself (the
        // deterministic key exported entries carry) instead of losing
        // the missing-download offer.
        let valid_digits = |candidate: &str| -> bool {
            let stripped = candidate.trim_start_matches('0');
            !candidate.is_empty()
                && candidate.bytes().all(|b| b.is_ascii_digit())
                && (6..=12).contains(&stripped.len())
        };
        let workshop_candidate = entry.workshop_id.as_ref().map(|v| v.trim().to_string());
        let wallpaper_digits = entry
            .wallpaper_id
            .trim()
            .strip_prefix("workshop:")
            .map(|digits| digits.trim().to_string());
        let candidate = workshop_candidate
            .as_deref()
            .filter(|candidate| valid_digits(candidate))
            .or_else(|| {
                wallpaper_digits
                    .as_deref()
                    .filter(|candidate| valid_digits(candidate))
            });
        let Some(trimmed) = candidate else {
            // An entry that attempted a workshop id (in either field)
            // but carried no valid one is tallied like before; a
            // purely local entry stays a silent skip.
            if entry.workshop_id.is_some() || wallpaper_digits.is_some() {
                dropped_missing_ids += 1;
            }
            continue;
        };
        let stripped = trimmed.trim_start_matches('0');
        // Candidate existence check: the entry's own `wallpaper_id`
        // spelling may not be the stored row's spelling (a local id
        // carrying a `workshop_id`), so also skip when the candidate
        // workshop id itself already exists in the destination —
        // otherwise it is reported missing and offered for re-download
        // although it is present.
        if existing.contains_key(&format!("workshop:{stripped}")) {
            continue;
        }
        if !seen_missing.insert(stripped.to_string()) {
            continue;
        }
        if missing.len() >= MAX_MISSING_WORKSHOP_IDS {
            missing_truncated = true;
            break;
        }
        missing.push(stripped.to_string());
    }
    if dropped_missing_ids > 0 {
        tracing::warn!(
            "backup import: dropped {dropped_missing_ids} missing workshop ids that are \
             not canonical numeric ids"
        );
    }
    if missing_truncated {
        tracing::warn!(
            "backup import: missing workshop ids exceed the {MAX_MISSING_WORKSHOP_IDS} cap; \
             reporting the first {MAX_MISSING_WORKSHOP_IDS}"
        );
    }
    summary.missing_workshop_ids = missing;
    // Merge this import's deferred customizations into the pending record
    // (newer backup wins per field; entries for wallpapers that arrived
    // meanwhile were already consumed at the top of this apply). Saved
    // inside the caller's transaction, so a rolled-back import records no
    // deferrals either.
    // The merge/trim below also runs when this import staged no
    // deferrals at all (every deferral refused at the staging caps
    // above) but the loaded record is already over a cap: gating the
    // trim backstop on non-empty staging made it unreachable in
    // exactly that case, leaving an over-cap record stored forever.
    let loaded_pending = load_pending_wallpaper_customizations(conn)?;
    let loaded_over_cap = loaded_pending.wallpapers.len() > MAX_PENDING_WALLPAPER_CUSTOMIZATIONS
        || loaded_pending.monitor_sources.len() > MAX_PENDING_WALLPAPER_CUSTOMIZATIONS
        || json_blob_len(&loaded_pending) > MAX_PENDING_SETTINGS_BLOB_BYTES;
    // A loaded pending source for a monitor this import directly
    // applied is superseded by the direct apply: the merge below
    // removes it, so the gate must also open when that removal is the
    // only pending-record change this import makes.
    let loaded_pending_for_applied = applied_sources
        .iter()
        .any(|(monitor_id, _)| loaded_pending.monitor_sources.contains_key(monitor_id));
    if !deferred_favorites.is_empty()
        || !deferred_properties.is_empty()
        || !deferred_adjustments.is_empty()
        || !deferred_presets.is_empty()
        || !deferred_monitor_sources.is_empty()
        || loaded_over_cap
        || loaded_pending_for_applied
    {
        let mut pending = loaded_pending;
        // Collapse canonical twins already in the loaded record at
        // staging time: merge each loser into the first key (map
        // order) for its canonical wallpaper and drop the loser key,
        // so the record saved below never carries two pending entries
        // for one wallpaper (see `merge_pending_loser_into_winner`).
        {
            let mut winner_by_canonical: BTreeMap<String, String> = BTreeMap::new();
            let mut loser_keys: Vec<String> = Vec::new();
            for key in pending.wallpapers.keys() {
                let canonical = db::wallpaper_id_canonical_key(key);
                match winner_by_canonical.get(&canonical) {
                    None => {
                        winner_by_canonical.insert(canonical, key.clone());
                    }
                    Some(_) => loser_keys.push(key.clone()),
                }
            }
            for loser_key in loser_keys {
                let canonical = db::wallpaper_id_canonical_key(&loser_key);
                let Some(winner_key) = winner_by_canonical.get(&canonical).cloned() else {
                    continue;
                };
                let Some(loser) = pending.wallpapers.remove(&loser_key) else {
                    continue;
                };
                if let Some(winner) = pending.wallpapers.get_mut(&winner_key) {
                    merge_pending_loser_into_winner(winner, loser);
                }
            }
        }
        // Enforce MAX_PENDING_WALLPAPER_CUSTOMIZATIONS on the merged record:
        // each deferred collection is capped separately above, so their
        // union (plus any loaded record) could exceed the distinct-wallpaper
        // cap. Updates to existing ids never grow the record; inserts of new
        // ids beyond the cap are dropped (deterministic iteration order).
        // Every field merge keys CANONICALLY: a deferred id whose
        // canonical twin already sits in the record merges into that
        // twin's key instead of creating a second pending entry.
        let mut merge_truncated = false;
        // Canonical-key cache built once for this merge (see
        // `pending_key_by_canonical`): each deferred entry below is one
        // hash probe instead of a full pending-keys scan re-canonicalizing
        // every key, and keys inserted by an earlier loop are registered
        // here as they land so a later twin still resolves to them.
        let mut pending_keys_by_canonical = pending_key_by_canonical(&pending);
        for id in &deferred_favorites {
            let (target, canonical) =
                pending_canonical_wallpaper_key_cached(&pending_keys_by_canonical, id);
            if pending.wallpapers.contains_key(&target)
                || pending.wallpapers.len() < MAX_PENDING_WALLPAPER_CUSTOMIZATIONS
            {
                pending_keys_by_canonical
                    .entry(canonical)
                    .or_insert_with(|| target.clone());
                pending.wallpapers.entry(target).or_default().favorite = true;
            } else {
                merge_truncated = true;
            }
        }
        for (id, props) in &deferred_properties {
            let (target, canonical) =
                pending_canonical_wallpaper_key_cached(&pending_keys_by_canonical, id);
            if pending.wallpapers.contains_key(&target)
                || pending.wallpapers.len() < MAX_PENDING_WALLPAPER_CUSTOMIZATIONS
            {
                pending_keys_by_canonical
                    .entry(canonical)
                    .or_insert_with(|| target.clone());
                pending.wallpapers.entry(target).or_default().properties = Some(props.clone());
            } else {
                merge_truncated = true;
            }
        }
        for (id, adj) in &deferred_adjustments {
            let (target, canonical) =
                pending_canonical_wallpaper_key_cached(&pending_keys_by_canonical, id);
            if pending.wallpapers.contains_key(&target)
                || pending.wallpapers.len() < MAX_PENDING_WALLPAPER_CUSTOMIZATIONS
            {
                pending_keys_by_canonical
                    .entry(canonical)
                    .or_insert_with(|| target.clone());
                pending.wallpapers.entry(target).or_default().adjustments = Some(adj.clone());
            } else {
                merge_truncated = true;
            }
        }
        for (id, presets) in &deferred_presets {
            let (target, canonical) =
                pending_canonical_wallpaper_key_cached(&pending_keys_by_canonical, id);
            // An empty deferred list never overwrites a stored one:
            // (older records could carry `[]` entries) merging it would
            // erase the existing presets with this import's empty list.
            if !presets.is_empty()
                && (pending.wallpapers.contains_key(&target)
                    || pending.wallpapers.len() < MAX_PENDING_WALLPAPER_CUSTOMIZATIONS)
            {
                pending_keys_by_canonical
                    .entry(canonical)
                    .or_insert_with(|| target.clone());
                pending.wallpapers.entry(target).or_default().presets = presets.clone();
            } else if !presets.is_empty() {
                merge_truncated = true;
            }
        }
        // Remove every loaded pending source for a monitor this import
        // directly applied: the direct apply supersedes the deferred
        // intent, and keeping the loaded entry would let a later
        // pending reapply revert the monitor off the imported choice.
        // (This import's own deferred sources are disjoint from its
        // directly applied monitors, so merging them below cannot
        // resurrect a removed entry.)
        for (monitor_id, _) in &applied_sources {
            pending.monitor_sources.remove(monitor_id);
        }
        for (monitor_id, source) in &deferred_monitor_sources {
            if pending.monitor_sources.contains_key(monitor_id)
                || pending.monitor_sources.len() < MAX_PENDING_WALLPAPER_CUSTOMIZATIONS
            {
                pending
                    .monitor_sources
                    .insert(monitor_id.clone(), source.clone());
            } else {
                merge_truncated = true;
            }
        }
        // A loaded record already over the cap (written before this check)
        // is trimmed deterministically (greatest keys dropped first).
        while pending.wallpapers.len() > MAX_PENDING_WALLPAPER_CUSTOMIZATIONS {
            let Some(last) = pending.wallpapers.keys().next_back().cloned() else {
                break;
            };
            pending.wallpapers.remove(&last);
            merge_truncated = true;
        }
        while pending.monitor_sources.len() > MAX_PENDING_WALLPAPER_CUSTOMIZATIONS {
            let Some(last) = pending.monitor_sources.keys().next_back().cloned() else {
                break;
            };
            pending.monitor_sources.remove(&last);
            merge_truncated = true;
        }
        // Byte cap backstop for the merged record (see
        // `trim_pending_blob_to_cap`): the per-insertion budget above
        // charges new entries against the loaded record's size, so this
        // only fires for a pre-loaded record already over the cap.
        if trim_pending_blob_to_cap(&mut pending) {
            merge_truncated = true;
        }
        if merge_truncated {
            deferred_truncated = true;
        }
        save_pending_wallpaper_customizations(conn, &pending)?;
    }
    if deferred_truncated {
        tracing::warn!(
            "backup import: deferred customizations for wallpapers not yet present \
             exceed the pending caps (count {MAX_PENDING_WALLPAPER_CUSTOMIZATIONS}, \
             blob {MAX_PENDING_SETTINGS_BLOB_BYTES} bytes); \
             importing the first entries that fit"
        );
    }
    // Earlier pending sources materialized at the top join this import's
    // refresh set (directly applied sources for the same monitor win — the
    // refresh loop would report the overwritten earlier one superseded).
    let applied_monitors: BTreeSet<&str> = applied_sources
        .iter()
        .map(|(monitor_id, _)| monitor_id.as_str())
        .collect();
    let mut all_sources: Vec<(String, WallpaperSource)> = earlier_materialized
        .into_iter()
        .filter(|(monitor_id, _)| !applied_monitors.contains(monitor_id.as_str()))
        .collect();
    all_sources.extend(applied_sources);
    Ok((summary, all_sources))
}

/// [`truongpaper_core::restore_favorites`] that can join a caller's transaction.
///
/// The core helper opens its own transaction (`unchecked_transaction` → `BEGIN`), which
/// fails with "cannot start a transaction within a transaction" when `apply_backup_atomic`
/// already holds the outer transaction. Inside a transaction (detected via
/// `is_autocommit`) the same writes are made on the passed connection so they
/// participate in — and roll back with — the outer transaction; in autocommit
/// the batch runs in its own transaction here, so pending-cap accounting and
/// the truncation warning happen on both paths.
fn restore_photo_favorites(conn: &Connection, favorite_ids: &[String]) -> Result<(), String> {
    // No early return for an empty import list: `restore_inner` still
    // normalizes the stored pending favorites (trim/dedupe/drop-empty) and
    // writes a dirty list back, so an import with no photo favorites cleans
    // the pending list instead of leaving the dirt for every later reader.
    // Mirrors core `restore_favorites` (MAX_PENDING_FAVORITES = 10_000 there),
    // including in autocommit (own transaction) so the pending-cap accounting
    // below — existing pending count included — and its truncation warning
    // apply on every path, not only inside a caller's transaction.
    const MAX_PENDING_FAVORITES: usize = 10_000;
    fn restore_inner(conn: &Connection, favorite_ids: &[String]) -> Result<usize, String> {
        // Tolerant load mirroring core `restore_favorites` (shared with
        // the export read — see `load_pending_photo_favorite_ids`):
        // `get_setting` maps an undecodable blob to empty, and
        // overwriting it below would silently discard ids a tolerant
        // parse could have salvaged (a JSON array with some non-string
        // entries). Salvage the string ids; when the blob cannot be
        // salvaged at all, preserve the raw value untouched (no
        // writeback this call).
        let (loaded_pending, pending_overwrite_ok, raw_blob_dirty) =
            load_pending_photo_favorite_ids(conn)?;
        // Blacklist set loaded ONCE for the whole restore (pending
        // normalization + favorite pass below): the per-id EXISTS probes
        // this replaces turned a large backup into thousands of
        // single-row queries under the import lock.
        let blacklisted_ids: BTreeSet<String> = {
            let mut stmt = conn
                .prepare("SELECT photo_id FROM photos_blacklist")
                .map_err(s)?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(s)?;
            rows.collect::<Result<BTreeSet<_>, _>>().map_err(s)?
        };
        // Normalize the existing pendings on load: trim, drop empties and
        // overlong ids, dedupe (whitespace-colliding entries are one photo).
        // A changed list is written back below even if no new id is added, so
        // the stored pending list is clean for every later reader.
        let mut seen_pending: BTreeSet<String> = BTreeSet::new();
        let mut pending: Vec<String> = Vec::new();
        for raw_id in &loaded_pending {
            let id = raw_id.trim();
            if id.is_empty() || id.len() > 256 || !seen_pending.insert(id.to_string()) {
                continue;
            }
            // Blacklisted pendings are dropped on load too (written back
            // via the dirty check below): a blacklisted photo must not
            // become a favorite through the pending mechanism either.
            if blacklisted_ids.contains(id) {
                continue;
            }
            pending.push(id.to_string());
        }
        // Dirty also when the raw blob is not the canonical
        // serialization of the salvaged list (a clean mixed blob):
        // normalization above only compares salvaged lists, so a
        // mixed blob whose string ids survive untouched would never
        // be rewritten clean for later readers.
        let mut pending_dirty = pending != loaded_pending || raw_blob_dirty;
        let mut dropped = 0usize;
        // Batched cache-row existence (chunked `IN`, well under SQLite's
        // variable limit): ids with a cache row are bulk-updated below;
        // ids without one fall into the pending list in input order.
        const FAVORITES_BATCH: usize = 500;
        let existing_ids: BTreeSet<String> = {
            let mut found: BTreeSet<String> = BTreeSet::new();
            for chunk in favorite_ids.chunks(FAVORITES_BATCH) {
                if chunk.is_empty() {
                    continue;
                }
                let marks = vec!["?"; chunk.len()].join(",");
                let sql = format!("SELECT id FROM photos_cache WHERE id IN ({marks})");
                let mut stmt = conn.prepare(&sql).map_err(s)?;
                let rows = stmt
                    .query_map(
                        rusqlite::params_from_iter(chunk.iter().map(|id| id.as_str())),
                        |r| r.get::<_, String>(0),
                    )
                    .map_err(s)?;
                for row in rows {
                    found.insert(row.map_err(s)?);
                }
            }
            found
        };
        for photo_id in favorite_ids {
            // A blacklisted photo is never restored as a favorite: skip
            // both the cache-row flag and the pending-favorites list
            // (parity with `photo_set_favorite`, which refuses to
            // favorite a blacklisted photo).
            if blacklisted_ids.contains(photo_id) {
                continue;
            }
            // Existing cache rows are bulk-updated after this loop
            // (their per-id `updated == 0` check is the existence set).
            if existing_ids.contains(photo_id) {
                continue;
            }
            if !seen_pending.contains(photo_id) {
                // The cap accounts the *existing* pending list (loaded above):
                // ids beyond it are truncated, tallied here and warned once by
                // the caller instead of being dropped silently.
                if pending.len() < MAX_PENDING_FAVORITES {
                    pending.push(photo_id.clone());
                    seen_pending.insert(photo_id.clone());
                    pending_dirty = true;
                } else {
                    dropped += 1;
                }
            }
        }
        // Bulk-update the existing, non-blacklisted cache rows in
        // chunked `IN` statements (one write per chunk, not per id).
        let existing_favorites: Vec<&String> = favorite_ids
            .iter()
            .filter(|id| existing_ids.contains(*id) && !blacklisted_ids.contains(*id))
            .collect();
        for chunk in existing_favorites.chunks(FAVORITES_BATCH) {
            if chunk.is_empty() {
                continue;
            }
            let marks = vec!["?"; chunk.len()].join(",");
            let sql = format!("UPDATE photos_cache SET is_favorite = 1 WHERE id IN ({marks})");
            conn.execute(
                &sql,
                rusqlite::params_from_iter(chunk.iter().map(|id| id.as_str())),
            )
            .map_err(s)?;
        }
        if pending_dirty && pending_overwrite_ok {
            truongpaper_core::set_setting(
                conn,
                truongpaper_core::SETTING_PENDING_FAVORITES,
                &pending,
            )
            .map_err(s)?;
        } else if pending_dirty && !pending_overwrite_ok {
            // Unsalvageable stored blob: the writeback is skipped to
            // preserve the raw value, so restored pending ids from this
            // import are not persisted either — say so instead of
            // silently losing them.
            tracing::warn!(
                "backup import: stored pending photo favorites blob is not salvageable; \
                 skipping the pending-favorites writeback and preserving the raw value"
            );
        }
        Ok(dropped)
    }
    let dropped = if conn.is_autocommit() {
        let tx = conn.unchecked_transaction().map_err(s)?;
        let dropped = restore_inner(&tx, favorite_ids)?;
        tx.commit().map_err(s)?;
        dropped
    } else {
        restore_inner(conn, favorite_ids)?
    };
    if dropped > 0 {
        tracing::warn!(
            "backup import: dropped {dropped} photo favorites over the \
             {MAX_PENDING_FAVORITES} pending-favorites cap (existing pending favorites count toward it)"
        );
    }
    Ok(())
}

/// [`truongpaper_core::save_photo_filter`] that can join a caller's transaction (see
/// [`restore_photo_favorites`]): inside a transaction both setting writes go straight to
/// the passed connection instead of opening a nested one.
fn save_photo_filter_in(conn: &Connection, filter: &PhotoFilterBackup) -> Result<(), String> {
    if conn.is_autocommit() {
        return truongpaper_core::save_photo_filter(conn, filter.mode, filter.featured_only)
            .map_err(s);
    }
    truongpaper_core::set_setting(conn, truongpaper_core::SETTING_FILTER_MODE, &filter.mode)
        .map_err(s)?;
    truongpaper_core::set_setting(
        conn,
        truongpaper_core::SETTING_FEATURED_ONLY,
        &filter.featured_only,
    )
    .map_err(s)
}

/// Applies a backup inside one transaction; any error rolls everything back.
pub fn apply_backup_atomic(
    conn: &Connection,
    backup: &Backup,
) -> Result<(BackupSummary, AppliedSources), String> {
    let tx = conn.unchecked_transaction().map_err(s)?;
    let applied = apply_backup(&tx, backup)?;
    tx.commit().map_err(s)?;
    Ok(applied)
}

/// How many `truongpaper.db.pre-import-*.bak` snapshots are kept.
const KEEP_PRE_IMPORT_BACKUPS: usize = 3;
const PRE_IMPORT_PREFIX: &str = "truongpaper.db.pre-import-";

/// Deletes all but the newest `keep` pre-import snapshots in `dir`, *by count*: newest
/// first (largest embedded timestamp, then newest mtime), keeping at most `keep` files.
/// `preserve` (the snapshot just created by the caller) is always kept and counts toward
/// `keep`: sorting by the embedded stamp alone would delete the fresh snapshot when the
/// wall clock steps backwards between imports, before the import it protects even runs.
pub fn prune_backups(dir: &Path, keep: usize, preserve: Option<&Path>) {
    // A bare relative snapshot filename has an empty parent (""): reading
    // "" fails silently and snapshots would accumulate in the cwd forever.
    // "." names that same directory as a real, readable path.
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut found: Vec<(i64, std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            // Stamp is the first `-`-separated segment (newer names append `-pid-counter`).
            let stamp = name
                .strip_prefix(PRE_IMPORT_PREFIX)?
                .strip_suffix(".bak")?
                .split('-')
                .next()?
                .parse::<i64>()
                .ok()?;
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            Some((stamp, modified, entry.path()))
        })
        .collect();
    found.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
    });
    // The preserved snapshot counts toward `keep` from the start (it may sort last on a
    // clock step): exactly `keep` files survive, the fresh one always among them.
    let mut kept =
        usize::from(preserve.is_some_and(|p| found.iter().any(|(_, _, path)| path.as_path() == p)));
    for (_, _, path) in found {
        let is_preserved = preserve.is_some_and(|p| p == path.as_path());
        if is_preserved || kept < keep {
            if !is_preserved {
                kept += 1;
            }
            continue;
        }
        let _ = std::fs::remove_file(path);
    }
}

/// Snapshot candidates for `filename`, in preference order: next to the
/// live DB in `dir` normally, but `VACUUM INTO` binds the path as text,
/// so a non-UTF-8 app-data path (which `to_string_lossy` would corrupt
/// into a *different* path full of U+FFFD) must not be used verbatim.
/// Fall back to an ASCII-only snapshot directory under the system temp
/// dir, then the working directory — the cwd-joined form first so the
/// snapshot's parent is a real directory (`prune_backups` on that
/// parent works), then an explicit `./` form: a bare relative
/// filename's parent is "" and pruning "" silently did nothing,
/// accumulating snapshots in the cwd. Only UTF-8-valid joined paths
/// are candidates, and [`backup_database`] tries each in turn, so an
/// uncreatable primary directory (permission, a file in the way)
/// falls through to the next candidate instead of failing outright.
fn vacuum_snapshot_candidates(dir: &Path, filename: &str) -> Vec<PathBuf> {
    let mut candidates = vec![dir.join(filename)];
    if let Some(temp) = std::env::temp_dir().to_str() {
        candidates.push(
            PathBuf::from(temp)
                .join("truongpaper-snapshots")
                .join(filename),
        );
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(filename));
    }
    candidates.push(PathBuf::from(".").join(filename));
    candidates
        .into_iter()
        .filter(|path| path.to_str().is_some())
        .collect()
}

/// Ensures the shared temp snapshot directory is a real, owner-only
/// (0700) directory: a pre-planted symlink, a non-directory, or a
/// group/other-accessible directory (planted by another local user,
/// or left at the old default mode by an earlier version and not
/// ours to tighten) is refused so the caller falls through to the
/// next snapshot candidate instead of writing through it.
fn ensure_private_snapshot_dir(parent: &Path) -> Result<(), String> {
    for _attempt in 0..2 {
        match std::fs::symlink_metadata(parent) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(format!(
                        "snapshot temp dir {} is not a real directory",
                        parent.display()
                    ));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    // Tighten a pre-existing directory to owner-only;
                    // a directory we do not own refuses the chmod (or
                    // stays accessible below) and is rejected.
                    let _ =
                        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
                    let mode = std::fs::metadata(parent)
                        .map_err(|e| format!("{}: {e}", parent.display()))?
                        .permissions()
                        .mode();
                    if mode & 0o077 != 0 {
                        return Err(format!(
                            "snapshot temp dir {} is not owner-only",
                            parent.display()
                        ));
                    }
                }
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut builder = std::fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt as _;
                    builder.mode(0o700);
                }
                match builder.create(parent) {
                    Ok(()) => return Ok(()),
                    // Raced creation by a concurrent snapshot: loop
                    // around and verify the winner's directory.
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(err) => {
                        return Err(format!("{}: {err}", parent.display()));
                    }
                }
            }
            Err(err) => return Err(format!("{}: {err}", parent.display())),
        }
    }
    Err(format!(
        "snapshot temp dir {} could not be verified",
        parent.display()
    ))
}

/// Snapshot of the live database next to it before an import rewrites it.
/// Claims a snapshot target path with an O_EXCL empty placeholder:
/// `VACUUM INTO` binds the path as text and would write through a
/// pre-planted symlink at the (predictable) snapshot name. `create_new`
/// refuses any pre-existing entry (symlink, file, …) and reserves the
/// name; SQLite accepts an existing *empty* file as the VACUUM INTO
/// target.
fn claim_snapshot_placeholder(target: &Path) -> Result<(), String> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
    {
        Ok(file) => {
            drop(file);
            Ok(())
        }
        Err(err) => Err(format!("{}: {err}", target.display())),
    }
}

fn backup_database(conn: &Connection, dir: &Path) -> Result<PathBuf, String> {
    // Unique suffix (pid + a process-wide counter): two imports in the same millisecond
    // previously collided on the bare `now_ms` name and the second `VACUUM INTO` failed.
    static SNAPSHOT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let unique = SNAPSHOT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let filename = format!(
        "{PRE_IMPORT_PREFIX}{}-{}-{unique}.bak",
        now_ms(),
        std::process::id()
    );
    // Try each candidate in turn: `create_dir_all` failure (or a
    // `VACUUM INTO` failure at that path) moves on to the next
    // candidate instead of aborting the import. The path is valid
    // UTF-8 by construction (`vacuum_snapshot_candidates`), so the
    // lossy conversion here is the identity. (SQLite accepts a bound
    // parameter for `VACUUM INTO`.)
    let temp_snapshot_dir = std::env::temp_dir().join("truongpaper-snapshots");
    let mut last_err: Option<String> = None;
    for target in vacuum_snapshot_candidates(dir, &filename) {
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            // The shared system-temp candidate must be an owner-only
            // (0700) directory (see `ensure_private_snapshot_dir`);
            // other candidates keep `create_dir_all`.
            let ensure_result = if parent == temp_snapshot_dir.as_path() {
                ensure_private_snapshot_dir(parent)
            } else {
                std::fs::create_dir_all(parent)
                    .map_err(|err| format!("{}: {err}", parent.display()))
            };
            if let Err(err) = ensure_result {
                last_err = Some(err);
                continue;
            }
        }
        // O_EXCL no-follow claim (see `claim_snapshot_placeholder`).
        if let Err(err) = claim_snapshot_placeholder(&target) {
            last_err = Some(err);
            continue;
        }
        match conn.execute("VACUUM INTO ?1", [target.to_str().unwrap_or_default()]) {
            Ok(_) => return Ok(target),
            Err(err) => {
                // A partial snapshot at a failed candidate must not be
                // mistaken for the backup (or collide with a retry).
                let _ = std::fs::remove_file(&target);
                last_err = Some(err.to_string());
            }
        }
    }
    Err(format!(
        "Could not back up the database before import: no snapshot path available{}",
        last_err
            .map(|err| format!(" (last failure: {err})"))
            .unwrap_or_default()
    ))
}

/// Writes `contents` to `target` atomically (temp sibling + rename), so an interrupted write
/// never truncates the previous backup/export file. The temp file is claimed with
/// `create_new` (O_EXCL): a pre-planted symlink at the predictable temp path is refused
/// instead of followed, and a collision just moves on to the next unique name.
pub fn write_file_atomic(target: &Path, contents: &str) -> Result<(), String> {
    use std::io::Write as _;
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for _attempt in 0..16 {
        let tmp = target.with_extension(format!(
            "tmp{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!("Could not write {}: {err}", target.display()));
            }
        };
        let write = (|| -> std::io::Result<()> {
            file.write_all(contents.as_bytes())?;
            // Flush the temp file's bytes before the rename, and sync the parent directory
            // after it (Unix), so a crash cannot leave an empty/renamed-but-lost file.
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, target)?;
            #[cfg(unix)]
            {
                // A bare relative target (`"backup.json"`) has an empty parent: fall
                // back to `"."` so the directory sync actually happens (opening ""
                // always fails and was silently skipped).
                let parent = target
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                if let Ok(dir) = std::fs::File::open(parent) {
                    let _ = dir.sync_all();
                }
            }
            Ok(())
        })();
        if write.is_err() {
            let _ = std::fs::remove_file(&tmp);
            return write.map_err(|e| format!("Could not write {}: {e}", target.display()));
        }
        return Ok(());
    }
    Err(format!(
        "Could not write {}: could not allocate a temp filename",
        target.display()
    ))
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
    let text = serde_json::to_string_pretty(&backup).map_err(s)?;
    // Same 10 MB cap the import enforces: refuse up front with a clear error instead
    // of writing a backup file no import here would ever accept.
    if text.len() as u64 > MAX_BACKUP_BYTES {
        return Err(format!(
            "Backup is larger than 10 MB ({} bytes); it would exceed the import limit, so it was not written",
            text.len()
        ));
    }
    let target = PathBuf::from(path);
    let summary = BackupSummary {
        settings: true,
        hotkeys_skipped: false,
        autostart_skipped: false,
        playlists: backup.playlists.len(),
        favorites: backup.favorites.len(),
        wallpapers: backup.library_index.len(),
        missing_workshop_ids: Vec::new(),
        refresh_failures: Vec::new(),
    };
    tokio::task::spawn_blocking(move || write_file_atomic(&target, &text))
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
    // One grouped scan for the whole listing (see
    // `grouped_presets_by_key`): one entry per canonical wallpaper,
    // keyed by the RESOLVED wallpaper id (the same id every preset in
    // the list carries — iterating every distinct stored spelling
    // would repeat the same resolved list under each twin key, and
    // keying by the first stored spelling mis-keyed the entry).
    let grouped = grouped_presets_by_key(conn)?;
    let mut out = BTreeMap::new();
    for (_key, presets) in grouped {
        let resolved_id = presets
            .first()
            .map(|preset| preset.wallpaper_id.clone())
            .unwrap_or_default();
        if !resolved_id.is_empty() {
            out.insert(resolved_id, presets);
        }
    }
    Ok(out)
}

/// Writes a playlist export (built by the UI) to a file the user picked.
#[tauri::command]
pub async fn playlist_export(path: String, contents: String) -> Result<(), String> {
    check_playlist_export(&path, &contents)?;
    let target = PathBuf::from(path);
    tokio::task::spawn_blocking(move || write_file_atomic(&target, &contents))
        .await
        .map_err(s)?
}

fn check_playlist_export(path: &str, contents: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("Choose a file for the playlists".into());
    }
    if contents.len() as u64 > MAX_PLAYLIST_EXPORT_BYTES {
        return Err(format!(
            "Playlist export is larger than 5 MB ({} bytes); the playlist importer accepts at most 5 MB, so it was not written",
            contents.len()
        ));
    }
    let value: Value = serde_json::from_str(contents).map_err(|_| "Not a playlist export")?;
    if value.get("format").and_then(Value::as_str) != Some("truongpaper-playlists") {
        return Err("Not a playlist export".into());
    }
    Ok(())
}

/// The backed-up settings fields that can actually apply, each validated on
/// its own (mirroring startup loading's per-field fallback in `load_settings`):
/// unknown keys are dropped, and a mistyped known-key field is dropped
/// individually instead of rejecting the whole settings section on every
/// `settings_update` attempt. Fields that are well-typed but semantically
/// fragile (unregistrable hotkeys, a failing launch-at-login registration)
/// survive this filter and are handled by the import's drop-set retries.
fn importable_settings_fields(
    current: &AppSettings,
    settings: &Map<String, Value>,
) -> (Map<String, Value>, BTreeSet<String>) {
    let known_keys: BTreeSet<String> = serde_json::to_value(current)
        .ok()
        .and_then(|v| v.as_object().map(|o| o.keys().cloned().collect()))
        .unwrap_or_default();
    let mut fallback = current.clone();
    let mut kept = Map::new();
    // Known keys dropped here for being mistyped (unknown keys are
    // ignored silently and never tallied): the caller folds these into
    // the summary's skipped-hotkey/autostart flags, which previously
    // reflected only the post-filter drop-set retries — a mistyped
    // `nextHotkey`/`launchAtLogin` reported as not skipped while its
    // current value silently stayed in place.
    let mut dropped_known: BTreeSet<String> = BTreeSet::new();
    for (key, value) in settings {
        if !known_keys.contains(key) {
            continue;
        }
        let mut single = Map::new();
        single.insert(key.clone(), value.clone());
        match crate::state::merge_settings_patch(&fallback, &Value::Object(single)) {
            Ok(next) => {
                fallback = next;
                kept.insert(key.clone(), value.clone());
            }
            Err(err) => {
                tracing::warn!("backup import: dropping mistyped settings field {key}: {err}");
                dropped_known.insert(key.clone());
            }
        }
    }
    (kept, dropped_known)
}

#[tauri::command]
pub async fn backup_import(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
) -> Result<BackupSummary, String> {
    let file = PathBuf::from(path);
    let text = tokio::task::spawn_blocking(move || {
        // Bounded reader (cap + 1), not stat-then-read: a file growing after the stat (or
        // a FIFO/device reporting length 0) must still stop at the cap instead of being
        // pulled into memory without limit.
        use std::io::Read as _;
        let file = std::fs::File::open(&file)
            .map_err(|e| format!("Could not read {}: {e}", file.display()))?;
        let mut buf = Vec::new();
        file.take(MAX_BACKUP_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Could not read the backup: {e}"))?;
        if buf.len() as u64 > MAX_BACKUP_BYTES {
            return Err("Backup file is larger than 10 MB".to_string());
        }
        String::from_utf8(buf).map_err(|e| format!("Could not read the backup: {e}"))
    })
    .await
    .map_err(s)??;
    let backup = parse_backup(&text)?;

    // No settings pre-gate here: the previous precheck rejected the whole settings section
    // whenever the *merged* hotkeys were invalid — including when the backup carried no
    // hotkeys and the invalid ones were the current settings' — which meant the
    // drop-hotkey retries below never ran in exactly the cases they exist for. The retry
    // attempts after the DB import are the validation (each `settings_update` attempt is
    // atomic), and `summary.settings` is only set by an attempt that actually applied.

    // The snapshot (VACUUM INTO) and the import both run off the async runtime; the import is
    // one transaction, so a failure part-way leaves the database as it was.
    let db = state.db.clone();
    let dir = state.app_data_dir.clone();
    let applied = {
        let backup = backup.clone();
        tokio::task::spawn_blocking(move || {
            let conn = db.lock();
            let snapshot = backup_database(&conn, &dir)?;
            prune_backups(&dir, KEEP_PRE_IMPORT_BACKUPS, Some(&snapshot));
            // A non-UTF-8 app-data path puts the snapshot in the temp
            // fallback directory instead (see `vacuum_snapshot_candidates`): prune
            // there too, or those snapshots accumulate unbounded.
            // An empty parent (bare relative snapshot) means "." — pruning
            // "" would silently fail and accumulate cwd snapshots.
            let snapshot_dir = snapshot
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            if snapshot_dir != dir.as_path() {
                prune_backups(snapshot_dir, KEEP_PRE_IMPORT_BACKUPS, Some(&snapshot));
            }
            apply_backup_atomic(&conn, &backup)
        })
        .await
        .map_err(s)??
    };
    let (mut summary, sources) = applied;
    crate::scheduler::invalidate_playlist_cache();

    // Settings go through the same merge + sanitize + persist path as `settings_update`.
    // A hotkey that is invalid/taken here must not discard the other settings: retry
    // dropping each hotkey independently, then both. `summary.settings` is set only when a
    // non-empty set of *known* backed-up keys was actually applied — an empty or
    // unknown-keys-only section is a no-op and must not claim `settings = true`.
    match &backup.settings {
        Some(Value::Object(settings)) => {
            // Per-field degradation first (see `importable_settings_fields`):
            // a mistyped known-key field is dropped on its own here, so it
            // cannot make every `settings_update` attempt below reject the
            // whole section.
            let current_settings = (*state.settings.lock()).clone();
            let (effective, prefilter_dropped): (Map<String, Value>, BTreeSet<String>) =
                importable_settings_fields(&current_settings, settings);
            // Flags reflect pre-filter (mistyped-field) drops too, not
            // only the post-filter drop-set retries below: seed them
            // here (they also stand when nothing applies at all), and
            // OR the successful retry's drops in on top.
            summary.hotkeys_skipped = prefilter_dropped
                .iter()
                .any(|key| key == "nextHotkey" || key == "pauseHotkey");
            summary.autostart_skipped = prefilter_dropped.contains("launchAtLogin");
            if effective.is_empty() {
                tracing::warn!(
                    "backup import: settings section has no known keys; nothing applied"
                );
            } else {
                // Progressive degradation: hotkeys first (each independently,
                // then both), then the launch-at-login key — its OS
                // autostart registration can fail on its own (permission,
                // platform quirks) and `settings_update` rejects the WHOLE
                // update on that failure, so without dropping it too every
                // backed-up setting would be discarded even though only
                // the autostart entry failed. All subsets of the three
                // fragile keys are tried, most-trying first.
                let drop_sets: [&[&str]; 8] = [
                    &[],
                    &["pauseHotkey"],
                    &["nextHotkey"],
                    &["nextHotkey", "pauseHotkey"],
                    &["launchAtLogin"],
                    &["pauseHotkey", "launchAtLogin"],
                    &["nextHotkey", "launchAtLogin"],
                    &["nextHotkey", "pauseHotkey", "launchAtLogin"],
                ];
                let attempts: Vec<(String, Value, Vec<&str>)> = drop_sets
                    .iter()
                    .map(|dropped| {
                        let label = if dropped.is_empty() {
                            "full".to_string()
                        } else {
                            format!("without {}", dropped.join(" + "))
                        };
                        let mut s = effective.clone();
                        for key in *dropped {
                            s.remove(*key);
                        }
                        (label, Value::Object(s), dropped.to_vec())
                    })
                    .collect();
                let mut last_err = String::new();
                for (label, value, dropped) in attempts {
                    // A retry that dropped every effective key would send an empty object:
                    // applying it is a no-op and must not claim `settings = true`.
                    if value.as_object().is_some_and(|o| o.is_empty()) {
                        continue;
                    }
                    match crate::commands::settings::settings_update(
                        app.clone(),
                        app.state(),
                        value,
                    )
                    .await
                    {
                        Ok(()) => {
                            summary.settings = true;
                            // Report each skipped field accurately: only a
                            // dropped hotkey field counts as skipped hotkeys;
                            // a retry that dropped only launchAtLogin must
                            // surface as skipped autostart, not shortcuts.
                            summary.hotkeys_skipped |= dropped.iter().any(|key| {
                                (*key == "nextHotkey" || *key == "pauseHotkey")
                                    && effective.contains_key(*key)
                            });
                            summary.autostart_skipped |= dropped.contains(&"launchAtLogin")
                                && effective.contains_key("launchAtLogin");
                            if summary.hotkeys_skipped {
                                tracing::warn!(
                                    "backup import: settings applied {label}; the dropped hotkey(s) kept their current values"
                                );
                            }
                            if summary.autostart_skipped {
                                tracing::warn!(
                                    "backup import: settings applied {label}; the dropped \
                                     launch-at-login entry kept its current value"
                                );
                            }
                            break;
                        }
                        Err(err) => last_err = err,
                    }
                }
                if !summary.settings {
                    tracing::warn!("backup import: settings not applied: {last_err}");
                }
            }
        }
        Some(_) => {
            tracing::warn!("backup import: settings section is not an object; not applied");
        }
        None => {}
    }

    // Refresh connected displays whose source came from the backup. The manual-rotation
    // note (which restarts the display's timer from *now*) is recorded only for monitors
    // the refresh actually applied; failures are surfaced in the summary instead of a
    // debug log, since the display keeps showing its previous wallpaper.
    if let Some(photo) = app.try_state::<crate::commands::photo::PhotoServiceState>() {
        for (monitor_id, source) in sources {
            // Per-iteration updater gate (cf. `playlist_delete`): the
            // settings apply above can take long enough for the install
            // window to open, and churning through the remaining refreshes
            // would only fail spawn gates one by one and pile spurious
            // failures into the summary, delaying teardown. Bail cleanly:
            // the imported sources are already persisted, so each display
            // picks them up on the next launch/restore.
            if crate::commands::updater::updater_shutdown_requested() {
                tracing::warn!(
                    "backup import: updater shutdown in progress; stopping display \
                     refresh (imported sources are persisted)"
                );
                break;
            }
            // Connected-displays contract: only refresh displays that are
            // actually connected right now (same enumeration the rest of
            // the app uses). A disconnected display's imported source is
            // already persisted above; applying it here fails not-connected
            // (Web/Video) or creates phantom host entries (Scene/Photo)
            // for a display that is not there. It restores on reconnect.
            if !crate::commands::monitor::live_monitors(&app)
                .iter()
                .any(|m| m.id == monitor_id)
            {
                continue;
            }
            enum RefreshOutcome {
                Applied(Result<(), String>),
                Superseded,
                /// The persisted-source recheck itself failed (DB error):
                /// neither proven superseded nor safe to apply blind. The
                /// imported source stays persisted; the monitor is
                /// reported in `refresh_failures` and its materialized
                /// source is retained in the pending-refresh queue for a
                /// later drain instead of being dropped as superseded.
                Unverified(String),
                Shutdown,
                Disconnected,
                /// Span-shadowed secondary: its imported source is persisted,
                /// but what it draws is the span source's entry — refreshing
                /// it here would route onto that entry and fight the span
                /// source's own refresh (last in map order would win).
                Shadowed,
            }
            let outcome = {
                let _apply = crate::commands::monitor::lock_monitor_apply(&monitor_id).await;
                // In-lock connected recheck: the pre-lock enumeration above
                // is stale by the time this refresh holds the apply lock —
                // a disconnect queued behind the apply must not be applied
                // to (phantom host entry / wasted work for a gone display).
                // The imported source is already persisted, so skipping
                // leaves it to restore on reconnect, exactly like the
                // pre-lock disconnected case.
                if !crate::commands::monitor::live_monitors(&app)
                    .iter()
                    .any(|m| m.id == monitor_id)
                {
                    RefreshOutcome::Disconnected
                } else if crate::commands::updater::updater_shutdown_requested() {
                    // In-lock updater recheck: the window can open while this
                    // refresh waited on the apply lock. Bail without recording
                    // a failure for this display (see the per-iteration gate).
                    RefreshOutcome::Shutdown
                } else {
                    // Recheck under the apply lock: a user apply that landed after
                    // the import commit (while this refresh waited on the lock, or
                    // during the settings apply above) changed the persisted
                    // source, and refreshing the imported source now would silently
                    // overwrite that newer choice. Skip and report it as not
                    // refreshed (superseded) instead. A DB read failure is NOT
                    // superseded evidence: it skips the refresh rather than
                    // applying blind, but is reported/retained as unverified
                    // (see `RefreshOutcome::Unverified`) instead of
                    // misreporting the monitor as superseded.
                    let still_imported = match db::monitor_sources(&state.db.lock()) {
                        // Canonical compare (trimmed resolved spelling
                        // vs the persisted trimmed spelling): exact
                        // equality misread a twin-spelled persisted
                        // source as superseded.
                        Ok(sources) => Ok(sources.get(&monitor_id).is_some_and(|persisted| {
                            monitor_sources_canonically_equal(persisted, &source)
                        })),
                        Err(err) => Err(err.to_string()),
                    };
                    match still_imported {
                        Err(err) => RefreshOutcome::Unverified(err),
                        Ok(false) => RefreshOutcome::Superseded,
                        Ok(true) if state.host.routed_entry_id(&monitor_id) != *monitor_id => {
                            // Span-shadowed secondary (see `RefreshOutcome`):
                            // skip the live apply; the span source's own refresh
                            // drives the drawn entry, and this monitor's
                            // imported source is already persisted for when the
                            // span ends.
                            RefreshOutcome::Shadowed
                        }
                        Ok(true) => {
                            let res = crate::commands::monitor::apply_source(
                                &app,
                                &state,
                                &photo,
                                &monitor_id,
                                &source,
                            )
                            .await;
                            // Noted while the `_apply` guard is still held (scheduler
                            // contract: the generation bump must land before the lock is
                            // released, or a waiting scheduled draw could recheck the
                            // pre-bump generation and overwrite this refresh).
                            if res.is_ok() {
                                crate::scheduler::note_manual_rotation(Some(&monitor_id), true);
                            }
                            RefreshOutcome::Applied(res)
                        }
                    }
                }
            };
            match outcome {
                RefreshOutcome::Disconnected => {
                    tracing::warn!(
                        "backup import: {monitor_id} disconnected while its refresh \
                         waited on the apply lock; skipping the apply (its imported \
                         source is persisted and restores on reconnect)"
                    );
                }
                RefreshOutcome::Shutdown => {
                    tracing::warn!(
                        "backup import: updater shutdown in progress; stopping display \
                         refresh (imported sources are persisted)"
                    );
                    break;
                }
                RefreshOutcome::Shadowed => {
                    tracing::warn!(
                        "backup import: {monitor_id} is span-shadowed; skipping its \
                         refresh (its imported source is persisted and applies when \
                         the span ends; the span source's refresh drives the display)"
                    );
                }
                RefreshOutcome::Superseded => {
                    tracing::warn!(
                        "backup import: {monitor_id} was changed after the import \
                         committed; skipping its refresh (superseded)"
                    );
                    summary.refresh_failures.push(monitor_id);
                }
                RefreshOutcome::Unverified(err) => {
                    // DB error, not superseded evidence: log it, report
                    // the refresh failure, and retain the materialized
                    // source in the pending-refresh queue so a later
                    // drain retries it instead of dropping it.
                    tracing::warn!(
                        "backup import: {monitor_id} refresh not verified ({err}); \
                         keeping its imported source queued for a later retry"
                    );
                    queue_pending_monitor_refresh(vec![(monitor_id.clone(), source.clone())]);
                    summary.refresh_failures.push(monitor_id);
                }
                RefreshOutcome::Applied(Ok(())) => {}
                RefreshOutcome::Applied(Err(err)) => {
                    tracing::warn!(
                        "backup import: {monitor_id} not refreshed ({err}); \
                         it keeps its previous wallpaper"
                    );
                    summary.refresh_failures.push(monitor_id);
                }
            }
        }
    } else {
        // No photo service state (early/no-app context): the imported
        // sources are persisted but nothing live-applies them here —
        // queue them for the pending-refresh drain instead of
        // dropping them on the floor (the drain rechecks persisted
        // equality, connectivity and span-shadow before applying).
        queue_pending_monitor_refresh(sources.clone());
    }
    Ok(summary)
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
        add_wallpaper(&src, "workshop:100001", Some("100001"));
        add_wallpaper(&src, "workshop:100002", Some("100002"));
        db::set_wallpaper_favorite(&src, "workshop:100001", true).unwrap();
        db::set_user_property(&src, "workshop:100001", "speed", &json!(3)).unwrap();
        db::set_adjustments(
            &src,
            "workshop:100001",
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

        // Destination only has workshop:100001.
        let dst = test_db();
        add_wallpaper(&dst, "workshop:100001", Some("100001"));
        let (summary, sources) = apply_backup(&dst, &parsed).unwrap();
        assert_eq!(summary.playlists, 1);
        assert_eq!(summary.favorites, 1);
        assert_eq!(summary.wallpapers, 1);
        assert_eq!(summary.missing_workshop_ids, vec!["100002".to_string()]);
        assert_eq!(sources.len(), 1);
        let row = db::get_wallpaper(&dst, "workshop:100001").unwrap().unwrap();
        assert!(row.is_favorite);
        assert_eq!(row.user_properties()["speed"], json!(3));
        assert!((row.adjustments(IpcFitMode::Fill).zoom - 1.5).abs() < 1e-6);
        assert_eq!(db::list_playlists(&dst).unwrap().len(), 1);
        assert!(db::monitor_sources(&dst).unwrap().contains_key("M1"));
    }

    #[test]
    fn missing_candidate_existence_uses_the_candidate_spelling() {
        // Slice-97 leg: the missing-workshop report keys existence off
        // the CANDIDATE id's canonical spelling, not the entry's own
        // `wallpaper_id` spelling. A local-spelled entry carrying
        // `workshop_id` 100002 is NOT missing when the destination
        // holds that wallpaper under a zero-padded stored spelling;
        // a workshop-spelled entry with no `workshop_id` field still
        // reports its (zero-stripped) candidate as missing.
        let dst = test_db();
        add_wallpaper(&dst, "workshop:000100002", Some("100002"));
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        b.library_index.push(LibraryIndexEntry {
            wallpaper_id: "local:item-a".into(),
            title: "A".into(),
            workshop_id: Some("100002".into()),
        });
        b.library_index.push(LibraryIndexEntry {
            wallpaper_id: "workshop:000100003".into(),
            title: "B".into(),
            workshop_id: None,
        });
        let (summary, _) = apply_backup(&dst, &b).unwrap();
        assert_eq!(
            summary.missing_workshop_ids,
            vec!["100003".to_string()],
            "100002 exists under its candidate spelling; 100003 is reported stripped"
        );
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
    fn missing_wallpaper_customizations_defer_and_reapply_on_arrival() {
        let dst = test_db();
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        b.library_index.push(LibraryIndexEntry {
            wallpaper_id: "workshop:100002".into(),
            title: "T".into(),
            workshop_id: Some("100002".into()),
        });
        b.favorites = vec!["workshop:100002".into()];
        b.wallpaper_properties.insert(
            "workshop:100002".into(),
            [("speed".to_string(), json!(3))].into_iter().collect(),
        );
        b.wallpaper_adjustments.insert(
            "workshop:100002".into(),
            UniversalAdjustments {
                zoom: 1.5,
                ..Default::default()
            },
        );
        b.wallpaper_presets.insert(
            "workshop:100002".into(),
            vec![WallpaperPreset {
                preset_id: "p1".into(),
                wallpaper_id: "workshop:100002".into(),
                name: "A".into(),
                properties: Map::new(),
                adjustments: UniversalAdjustments::default(),
            }],
        );
        b.monitor_sources.insert(
            "M1".into(),
            WallpaperSource::Workshop {
                wallpaper_id: "workshop:100002".into(),
            },
        );
        let (summary, sources) = apply_backup(&dst, &b).unwrap();
        assert_eq!(
            summary.favorites, 0,
            "not applied before the wallpaper exists"
        );
        assert!(
            sources.is_empty(),
            "missing monitor source is deferred, not stored"
        );
        assert!(db::monitor_sources(&dst).unwrap().is_empty());
        let pending: PendingWallpaperCustomizations =
            truongpaper_core::get_setting(&dst, SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS)
                .unwrap()
                .unwrap();
        assert!(pending.wallpapers.contains_key("workshop:100002"));
        assert!(pending.monitor_sources.contains_key("M1"));

        // The download-missing flow delivers the wallpaper; the pending
        // record now reapplies (what `list_items`/`upsert_local` invoke).
        add_wallpaper(&dst, "workshop:100002", Some("100002"));
        assert_eq!(apply_pending_wallpaper_customizations(&dst).unwrap(), 2);
        let row = db::get_wallpaper(&dst, "workshop:100002").unwrap().unwrap();
        assert!(row.is_favorite);
        assert_eq!(row.user_properties()["speed"], json!(3));
        assert!((row.adjustments(IpcFitMode::Fill).zoom - 1.5).abs() < 1e-6);
        assert_eq!(list_presets(&dst, "workshop:100002").unwrap().len(), 1);
        assert_eq!(
            db::monitor_sources(&dst).unwrap().get("M1"),
            Some(&WallpaperSource::Workshop {
                wallpaper_id: "workshop:100002".into()
            })
        );
        // Consumed: a second pass applies nothing.
        assert_eq!(apply_pending_wallpaper_customizations(&dst).unwrap(), 0);
    }

    #[test]
    fn covered_set_gate_skips_uncovered_pending_entries() {
        // Slice-97 covered-set leg: a covered-only pass must not apply
        // a pending entry whose wallpaper is outside the caller's
        // locked covered set (it tries again on the next listing),
        // while an uncovered pass applies it normally.
        let dst = test_db();
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        b.library_index.push(LibraryIndexEntry {
            wallpaper_id: "workshop:100003".into(),
            title: "T".into(),
            workshop_id: Some("100003".into()),
        });
        b.favorites = vec!["workshop:100003".into()];
        apply_backup(&dst, &b).unwrap();
        add_wallpaper(&dst, "workshop:100003", Some("100003"));
        // Empty covered set: nothing applies, entry stays pending.
        let (applied, _) = apply_pending_wallpaper_customizations_covered(
            &dst,
            &std::collections::BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(applied, 0, "uncovered entry is not applied");
        assert!(
            !db::get_wallpaper(&dst, "workshop:100003")
                .unwrap()
                .unwrap()
                .is_favorite,
            "favorite not applied outside the covered set"
        );
        let pending: PendingWallpaperCustomizations =
            truongpaper_core::get_setting(&dst, SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS)
                .unwrap()
                .unwrap();
        assert!(
            pending.wallpapers.contains_key("workshop:100003"),
            "uncovered entry stays pending for the next listing"
        );
        // Covered set naming the wallpaper: applied and consumed.
        let covered: std::collections::BTreeSet<String> =
            ["workshop:100003".to_string()].into_iter().collect();
        let (applied, _) = apply_pending_wallpaper_customizations_covered(&dst, &covered).unwrap();
        assert_eq!(applied, 1);
        assert!(
            db::get_wallpaper(&dst, "workshop:100003")
                .unwrap()
                .unwrap()
                .is_favorite
        );
    }

    #[test]
    fn parse_salvages_a_backup_with_one_overflowing_number_and_one_deep_entry() {
        // `1e999` makes serde_json reject the whole document and a
        // 200-deep value exceeds its recursion limit: neither may lose
        // the rest of the backup.
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        let mut text = String::from(
            r#"{"format":"truongpaper-backup","version":1,"favorites":["w1"],"wallpaperProperties":{"w1":{"speed":1e999},"w2":{"deep":"#,
        );
        text.push_str(&deep);
        text.push_str("}}}");
        let backup = parse_backup(&text).unwrap();
        assert_eq!(backup.favorites, vec!["w1".to_string()]);
        let speed = backup.wallpaper_properties["w1"]["speed"]
            .as_f64()
            .expect("clamped to a finite number");
        assert!(speed.is_finite() && speed > 0.0, "got {speed}");
    }

    #[test]
    fn empty_deferred_presets_store_nothing_and_do_not_block_a_twin() {
        let preset = WallpaperPreset {
            preset_id: "p1".into(),
            wallpaper_id: "w1".into(),
            name: "A".into(),
            properties: Map::new(),
            adjustments: UniversalAdjustments::default(),
        };
        let dst = test_db();
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        // The whitespace twin sorting first carries an empty list: it
        // must not be stored (blocking the real entry behind it).
        b.wallpaper_presets.insert(" w1".into(), Vec::new());
        b.wallpaper_presets
            .insert("w1".into(), vec![preset.clone()]);
        apply_backup(&dst, &b).unwrap();
        let pending: PendingWallpaperCustomizations =
            truongpaper_core::get_setting(&dst, SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS)
                .unwrap()
                .unwrap();
        assert_eq!(pending.wallpapers["w1"].presets.len(), 1);

        // A later import whose list is empty must not overwrite the
        // stored presets with `[]`.
        let mut b2 = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        b2.wallpaper_presets.insert("w1".into(), Vec::new());
        apply_backup(&dst, &b2).unwrap();
        let pending: PendingWallpaperCustomizations =
            truongpaper_core::get_setting(&dst, SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS)
                .unwrap()
                .unwrap();
        let kept = &pending.wallpapers["w1"].presets;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].preset_id, preset.preset_id);
        assert_eq!(kept[0].name, preset.name);
    }

    #[test]
    fn deferred_favorites_props_presets_twins_claim_only_after_store() {
        // Slice-97 legs: a deferred entry's canonical key is claimed
        // only after the entry is actually staged — a rejected first
        // spelling (overlong favorite/preset id, empty properties map)
        // must not block its later valid twin from deferring, for
        // favorites, properties and presets alike.
        let dst = test_db();
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        let overlong = format!("workshop:{}100002", "0".repeat(300));
        b.favorites = vec![overlong.clone(), "workshop:100002".into()];
        // Whitespace twin sorting first carries an empty map: stored
        // nothing, claims nothing.
        b.wallpaper_properties
            .insert(" workshop:100002".into(), Map::new());
        b.wallpaper_properties.insert(
            "workshop:100002".into(),
            [("speed".to_string(), json!(3))].into_iter().collect(),
        );
        // Overlong twin sorting first is dropped at staging, claims
        // nothing against the valid twin behind it.
        let preset = |id: &str| WallpaperPreset {
            preset_id: id.into(),
            wallpaper_id: "workshop:100002".into(),
            name: "A".into(),
            properties: Map::new(),
            adjustments: UniversalAdjustments::default(),
        };
        b.wallpaper_presets
            .insert(overlong.clone(), vec![preset("p-overlong")]);
        b.wallpaper_presets
            .insert("workshop:100002".into(), vec![preset("p1")]);
        apply_backup(&dst, &b).unwrap();
        let pending: PendingWallpaperCustomizations =
            truongpaper_core::get_setting(&dst, SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS)
                .unwrap()
                .unwrap();
        let entry = &pending.wallpapers["workshop:100002"];
        assert!(entry.favorite, "the valid favorite twin deferred");
        assert_eq!(
            entry.properties.as_ref().unwrap()["speed"],
            json!(3),
            "the non-empty properties twin deferred"
        );
        assert_eq!(
            entry.presets.len(),
            1,
            "the valid presets twin deferred (not the overlong first spelling)"
        );
        assert_eq!(entry.presets[0].preset_id, "p1");
        // Arrival applies the whole deferred entry exactly once.
        add_wallpaper(&dst, "workshop:100002", Some("100002"));
        apply_pending_wallpaper_customizations(&dst).unwrap();
        let row = db::get_wallpaper(&dst, "workshop:100002").unwrap().unwrap();
        assert!(row.is_favorite);
        assert_eq!(row.user_properties()["speed"], json!(3));
        assert_eq!(list_presets(&dst, "workshop:100002").unwrap().len(), 1);
    }

    #[test]
    fn pending_blob_trim_drops_an_oversized_record_to_the_cap() {
        let mut props = Map::new();
        props.insert(
            "big".to_string(),
            Value::String("x".repeat(MAX_PENDING_SETTINGS_BLOB_BYTES + 1024)),
        );
        let mut pending = PendingWallpaperCustomizations::default();
        pending.wallpapers.insert(
            "w1".into(),
            PendingWallpaperCustomization {
                properties: Some(props),
                ..Default::default()
            },
        );
        assert!(trim_pending_blob_to_cap(&mut pending));
        assert!(pending.wallpapers.is_empty());
        assert!(json_blob_len(&pending) <= MAX_PENDING_SETTINGS_BLOB_BYTES);
    }

    #[test]
    fn pending_monitor_source_wins_over_live_on_export() {
        // Live source still equals the pending entry's import-time
        // snapshot: exporting the live (old) source would lose the
        // deferred intended source on re-export.
        let src = test_db();
        db::set_monitor_source(&src, "M1", &WallpaperSource::PhotoApi).unwrap();
        let mut pending = PendingWallpaperCustomizations::default();
        pending.monitor_sources.insert(
            "M1".into(),
            PendingMonitorSource {
                source: WallpaperSource::Workshop {
                    wallpaper_id: "workshop:100002".into(),
                },
                expected_current: Some(WallpaperSource::PhotoApi),
            },
        );
        save_pending_wallpaper_customizations(&src, &pending).unwrap();
        let backup = build_backup(&src, json!({})).unwrap();
        assert_eq!(
            backup.monitor_sources.get("M1"),
            Some(&WallpaperSource::Workshop {
                wallpaper_id: "workshop:100002".into()
            })
        );
    }

    #[test]
    fn diverged_live_monitor_source_wins_over_pending_on_export() {
        // The user changed the monitor after the defer (live != the
        // import-time snapshot): the newer live choice must export, not
        // the stale pending source.
        let src = test_db();
        db::set_monitor_source(
            &src,
            "M1",
            &WallpaperSource::Workshop {
                wallpaper_id: "workshop:200".into(),
            },
        )
        .unwrap();
        let mut pending = PendingWallpaperCustomizations::default();
        pending.monitor_sources.insert(
            "M1".into(),
            PendingMonitorSource {
                source: WallpaperSource::Workshop {
                    wallpaper_id: "workshop:100002".into(),
                },
                expected_current: Some(WallpaperSource::PhotoApi),
            },
        );
        save_pending_wallpaper_customizations(&src, &pending).unwrap();
        let backup = build_backup(&src, json!({})).unwrap();
        assert_eq!(
            backup.monitor_sources.get("M1"),
            Some(&WallpaperSource::Workshop {
                wallpaper_id: "workshop:200".into()
            })
        );
    }

    #[test]
    fn pending_load_salvages_valid_entries_from_a_malformed_blob() {
        // One malformed monitor entry (bad source shape) must not empty
        // the whole pending record: valid entries survive the load.
        let src = test_db();
        let raw = r#"{"wallpapers":{"workshop:1":{"favorite":true,"properties":{"speed":1}}} ,"monitorSources":{"M1":{"source":{"kind":"photo_api"}},"M2":{"source":{"kind":"nope_unknown"}}}}"#;
        src.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)",
            rusqlite::params![SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS, raw],
        )
        .unwrap();
        let loaded = load_pending_wallpaper_customizations(&src).unwrap();
        assert!(loaded.wallpapers["workshop:1"].favorite);
        assert!(
            loaded.monitor_sources.contains_key("M1"),
            "valid monitor entry survives: {:?}",
            loaded.monitor_sources.keys().collect::<Vec<_>>()
        );
        assert!(!loaded.monitor_sources.contains_key("M2"));
    }

    #[test]
    fn pending_load_salvages_null_adjustment_fields_per_field() {
        // A legacy blob whose adjustment numerics serialized as `null`
        // (non-finite round-trip) must not drop the whole wallpaper entry:
        // only the bad fields default, favorite/properties/presets survive.
        let src = test_db();
        let raw = r#"{"wallpapers":{"workshop:1":{"favorite":true,"properties":{"speed":1},"adjustments":{"volume":null,"zoom":1.5,"muted":null,"fitMode":null},"presets":[{"presetId":"p1","wallpaperId":"workshop:1","name":"P","properties":{},"adjustments":{"contrast":null,"saturation":1.25}}]}}}"#;
        src.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)",
            rusqlite::params![SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS, raw],
        )
        .unwrap();
        let loaded = load_pending_wallpaper_customizations(&src).unwrap();
        let entry = &loaded.wallpapers["workshop:1"];
        assert!(
            entry.favorite,
            "favorite survives the null-poisoned adjustments"
        );
        assert_eq!(entry.properties.as_ref().unwrap().len(), 1);
        let adj = entry.adjustments.unwrap();
        assert_eq!(adj.volume, 1.0, "null volume defaults per-field");
        assert_eq!(adj.zoom, 1.5, "valid zoom is kept");
        assert!(!adj.muted, "null muted defaults per-field");
        assert_eq!(entry.presets.len(), 1, "preset survives");
        assert_eq!(entry.presets[0].adjustments.contrast, 1.0);
        assert_eq!(entry.presets[0].adjustments.saturation, 1.25);
    }

    #[test]
    fn pending_load_null_entry_adjustments_stay_none_but_preset_null_defaults() {
        // Entry-level `adjustments: null` is *no customization*
        // (`None`), not a fabricated default set; a preset's null
        // adjustments (required field) salvage to `{}` defaults.
        let src = test_db();
        let raw = r#"{"wallpapers":{"workshop:1":{"favorite":true,"adjustments":null,"presets":[{"presetId":"p1","wallpaperId":"workshop:1","name":"P","properties":{},"adjustments":null}]},"workshop:2":{"favorite":true}}}"#;
        src.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)",
            rusqlite::params![SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS, raw],
        )
        .unwrap();
        let loaded = load_pending_wallpaper_customizations(&src).unwrap();
        let entry = &loaded.wallpapers["workshop:1"];
        assert!(entry.favorite, "entry survives its null adjustments");
        assert_eq!(entry.adjustments, None, "null stays None at entry level");
        assert_eq!(
            entry.presets.len(),
            1,
            "preset survives its null adjustments"
        );
        assert_eq!(
            entry.presets[0].adjustments,
            UniversalAdjustments::default().sanitized()
        );
        assert_eq!(loaded.wallpapers["workshop:2"].adjustments, None);
    }

    #[test]
    fn pending_load_salvages_null_presets_to_empty_list() {
        // `presets: null` salvages to `[]` for that entry alone: the
        // entry's favorite/properties survive (the plain-`Vec` field
        // has no `null` reading, unlike the optional adjustments).
        let src = test_db();
        let raw = r#"{"wallpapers":{"workshop:1":{"favorite":true,"properties":{"speed":1},"presets":null}}}"#;
        src.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)",
            rusqlite::params![SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS, raw],
        )
        .unwrap();
        let loaded = load_pending_wallpaper_customizations(&src).unwrap();
        let entry = &loaded.wallpapers["workshop:1"];
        assert!(entry.favorite, "entry survives its null presets");
        assert!(entry.presets.is_empty(), "null presets salvage to []");
        assert_eq!(entry.properties.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn pending_blob_charge_is_merge_aware_per_id() {
        // Loaded entry carries a large property map; staging a small
        // replacement credits the delta instead of charging the full
        // entry again, and a second field for a new id charges only
        // its delta over the already-charged wrapper.
        let mut big_props = Map::new();
        big_props.insert("big".to_string(), Value::String("x".repeat(512)));
        let mut loaded = PendingWallpaperCustomizations::default();
        loaded.wallpapers.insert(
            "w1".into(),
            PendingWallpaperCustomization {
                properties: Some(big_props),
                ..Default::default()
            },
        );
        let mut total = json_blob_len(&loaded);
        let mut cache = PendingChargeCache::new(&loaded);
        let mut staged: BTreeMap<String, PendingWallpaperCustomization> = BTreeMap::new();
        let small_props = Map::new();
        assert!(charge_pending_wallpaper_field(
            &mut total,
            &loaded,
            &mut cache,
            &mut staged,
            "w1",
            |entry| entry.properties = Some(small_props.clone()),
        ));
        assert!(
            total < json_blob_len(&loaded),
            "replacing the big map with a small one credits the delta: {total}"
        );
        // New id: first field pays id+wrapper+field, second field for
        // the same id pays only its own delta over the staged entry.
        let before = total;
        assert!(charge_pending_wallpaper_field(
            &mut total,
            &loaded,
            &mut cache,
            &mut staged,
            "w2",
            |entry| entry.favorite = true,
        ));
        let first_delta = total - before;
        let expected_first = pending_wallpaper_entry_bytes(
            "w2",
            &PendingWallpaperCustomization {
                favorite: true,
                ..Default::default()
            },
        );
        assert_eq!(first_delta, expected_first);
        let staged_w2_bytes = pending_wallpaper_entry_bytes("w2", &staged["w2"]);
        let mut fav_props = Map::new();
        fav_props.insert("a".to_string(), json!(1));
        assert!(charge_pending_wallpaper_field(
            &mut total,
            &loaded,
            &mut cache,
            &mut staged,
            "w2",
            |entry| entry.properties = Some(fav_props.clone()),
        ));
        let second_delta = total - before - first_delta;
        assert_eq!(
            second_delta + staged_w2_bytes,
            pending_wallpaper_entry_bytes("w2", &staged["w2"]),
            "second field charged only the delta over the staged entry"
        );
    }

    #[test]
    fn near_max_literal_is_clamped_by_the_serde_number_oracle() {
        // std's f64 parser accepts this literal as finite; serde_json
        // rejects it. The clamp oracle must follow serde_json.
        let (clamped, count) =
            clamp_overflowing_number_literals(r#"{"x":17976931348623156225e289}"#);
        assert_eq!(count, 1);
        assert!(serde_json::from_str::<Value>(&clamped).is_ok(), "{clamped}");
    }

    #[test]
    fn over_cap_loaded_pending_record_trims_even_with_no_staged_deferrals() {
        let dst = test_db();
        let mut pending = PendingWallpaperCustomizations::default();
        for n in 0..(MAX_PENDING_WALLPAPER_CUSTOMIZATIONS + 5) {
            pending
                .wallpapers
                .insert(format!("workshop:{n}"), Default::default());
        }
        save_pending_wallpaper_customizations(&dst, &pending).unwrap();
        // An import staging no deferrals at all must still run the
        // trim backstop on the loaded over-cap record.
        let b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        apply_backup(&dst, &b).unwrap();
        let stored: PendingWallpaperCustomizations =
            truongpaper_core::get_setting(&dst, SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS)
                .unwrap()
                .unwrap();
        assert_eq!(
            stored.wallpapers.len(),
            MAX_PENDING_WALLPAPER_CUSTOMIZATIONS
        );
    }

    #[test]
    fn deferred_monitor_source_does_not_overwrite_a_newer_choice() {
        let dst = test_db();
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        b.monitor_sources.insert(
            "M1".into(),
            WallpaperSource::Workshop {
                wallpaper_id: "workshop:9".into(),
            },
        );
        apply_backup(&dst, &b).unwrap();
        // The user chose something else after the import (a real
        // wallpaper source — a system-default PhotoApi row is not a
        // user choice and does not supersede; see the next test).
        db::set_monitor_source(
            &dst,
            "M1",
            &WallpaperSource::Workshop {
                wallpaper_id: "workshop:other".into(),
            },
        )
        .unwrap();
        add_wallpaper(&dst, "workshop:9", Some("9"));
        apply_pending_wallpaper_customizations(&dst).unwrap();
        assert_eq!(
            db::monitor_sources(&dst).unwrap().get("M1"),
            Some(&WallpaperSource::Workshop {
                wallpaper_id: "workshop:other".into()
            }),
            "superseded deferred source must not overwrite the newer choice"
        );
    }

    #[test]
    fn deferred_source_applies_over_a_scheduler_default_photoapi_row() {
        // Imported against an unassigned monitor (expected_current
        // None), then the scheduler created its default PhotoApi row
        // before the wallpaper arrived: that system-default row must
        // not supersede the deferred source.
        let dst = test_db();
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        b.monitor_sources.insert(
            "M1".into(),
            WallpaperSource::Workshop {
                wallpaper_id: "workshop:9".into(),
            },
        );
        apply_backup(&dst, &b).unwrap();
        db::set_monitor_source(&dst, "M1", &WallpaperSource::PhotoApi).unwrap();
        add_wallpaper(&dst, "workshop:9", Some("9"));
        let (_applied, materialized) =
            apply_pending_wallpaper_customizations_with_sources(&dst).unwrap();
        assert_eq!(
            db::monitor_sources(&dst).unwrap().get("M1"),
            Some(&WallpaperSource::Workshop {
                wallpaper_id: "workshop:9".into()
            }),
            "the deferred source applies over the default PhotoApi row"
        );
        assert_eq!(
            materialized,
            vec![(
                "M1".to_string(),
                WallpaperSource::Workshop {
                    wallpaper_id: "workshop:9".into()
                }
            )]
        );
    }

    #[test]
    fn reapply_treats_an_already_persisted_source_as_materialized_on_retry() {
        // A previous reapply pass persisted the deferred source but its
        // pending-record save failed, so the retry finds the persisted
        // source already equal to the entry's source (and the pending
        // record still present). That must materialize idempotently for
        // live-apply, not drop as superseded against the import-time
        // snapshot.
        let dst = test_db();
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        b.monitor_sources.insert(
            "M1".into(),
            WallpaperSource::Workshop {
                wallpaper_id: "workshop:9".into(),
            },
        );
        apply_backup(&dst, &b).unwrap();
        // Simulate the interrupted previous pass: source persisted, the
        // pending record survives (its save never landed).
        db::set_monitor_source(
            &dst,
            "M1",
            &WallpaperSource::Workshop {
                wallpaper_id: "workshop:9".into(),
            },
        )
        .unwrap();
        add_wallpaper(&dst, "workshop:9", Some("9"));
        let (_applied, materialized) =
            apply_pending_wallpaper_customizations_with_sources(&dst).unwrap();
        assert_eq!(
            materialized,
            vec![(
                "M1".to_string(),
                WallpaperSource::Workshop {
                    wallpaper_id: "workshop:9".into()
                }
            )],
            "retry must report the already-persisted source as materialized"
        );
        // And the pending record is consumed: a further pass is a no-op.
        assert_eq!(apply_pending_wallpaper_customizations(&dst).unwrap(), 0);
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
        // A UTF-8 BOM prefix (Windows-editor-saved exports) is tolerated.
        assert!(parse_backup("\u{feff}{\"format\":\"truongpaper-backup\",\"version\":1}").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_path_falls_back_when_the_app_data_dir_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let bad_dir = PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/bad-\xff-dir"));
        let path = vacuum_snapshot_candidates(&bad_dir, "snap.bak")
            .into_iter()
            .next()
            .expect("a fallback exists");
        assert!(
            path.to_str().is_some(),
            "the VACUUM INTO path must be valid UTF-8, got {path:?}"
        );
        assert!(path.ends_with("snap.bak"), "{path:?}");
        assert_ne!(
            path.parent(),
            Some(bad_dir.as_path()),
            "a non-UTF-8 app-data dir must not be used verbatim"
        );
        // The fallback's parent must be a real directory prune_backups can
        // read — never the empty parent of a bare relative filename.
        assert!(
            path.parent()
                .is_some_and(|parent| !parent.as_os_str().is_empty()),
            "fallback snapshot parent must be a real dir, got {path:?}"
        );
    }

    #[test]
    fn ensure_private_snapshot_dir_rejects_symlink_and_file_occupants() {
        // Slice-97 negatives: a symlinked or regular-file occupant at
        // the shared temp snapshot dir path must fail closed, never
        // be followed/tightened into a usable snapshot dir.
        let root = std::env::temp_dir().join(format!(
            "truongpaper-privdir-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            let real = root.join("real");
            std::fs::create_dir_all(&real).unwrap();
            let link = root.join("linked");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(
                ensure_private_snapshot_dir(&link).is_err(),
                "a symlinked snapshot dir must be rejected"
            );
        }
        let file = root.join("afile");
        std::fs::write(&file, b"x").unwrap();
        assert!(
            ensure_private_snapshot_dir(&file).is_err(),
            "a regular file at the snapshot dir path must be rejected"
        );
        // A missing dir is created owner-only on unix.
        let missing = root.join("fresh");
        ensure_private_snapshot_dir(&missing).unwrap();
        assert!(missing.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&missing).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o700,
                "fresh snapshot dir must be 0700: {mode:o}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn snapshot_placeholder_claim_refuses_preplanted_occupants() {
        // Slice-97 O_EXCL leg: the placeholder claim must refuse a
        // pre-planted symlink (without writing through it to its
        // target) and any existing file, and only an empty new file
        // is claimed.
        let root = std::env::temp_dir().join(format!(
            "truongpaper-snapclaim-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let victim = root.join("victim.txt");
        std::fs::write(&victim, b"keep me").unwrap();
        #[cfg(unix)]
        {
            let link = root.join("planted.bak");
            std::os::unix::fs::symlink(&victim, &link).unwrap();
            assert!(claim_snapshot_placeholder(&link).is_err());
            assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
        }
        assert!(claim_snapshot_placeholder(&victim).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
        let free = root.join("free.bak");
        claim_snapshot_placeholder(&free).unwrap();
        assert!(free.is_file());
        assert_eq!(std::fs::read(&free).unwrap().len(), 0);
        // Second claim on the same path refuses.
        assert!(claim_snapshot_placeholder(&free).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn database_snapshot_is_written_before_import() {
        let conn = test_db();
        add_wallpaper(&conn, "workshop:1", None);
        let dir = std::env::temp_dir().join(format!("truongpaper-bk-{}", now_ms()));
        let file = backup_database(&conn, &dir).unwrap();
        assert!(file.is_file());
        // Reopen the snapshot as a database and assert the seeded row
        // actually landed in it — an existing-but-empty/corrupt file
        // must not pass as a valid pre-import snapshot.
        let snapshot = Connection::open(&file).unwrap();
        let rows = db::list_wallpapers(&snapshot).unwrap();
        assert_eq!(rows.len(), 1, "snapshot holds the seeded row: {rows:?}");
        assert_eq!(rows[0].wallpaper_id, "workshop:1");
        assert_eq!(rows[0].title, "T");
        drop(snapshot);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn database_snapshot_falls_through_when_primary_dir_is_uncreatable() {
        // The primary snapshot dir is blocked by a regular file, so
        // `create_dir_all` fails there: the next candidate (the temp
        // snapshot dir) must be tried instead of failing the import.
        let conn = test_db();
        add_wallpaper(&conn, "workshop:1", None);
        let blocker = std::env::temp_dir().join(format!(
            "truongpaper-bk-blocker-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::write(&blocker, b"not a directory").unwrap();
        let file = backup_database(&conn, &blocker).unwrap();
        assert!(file.is_file(), "{file:?}");
        assert_ne!(file.parent(), Some(blocker.as_path()));
        let snapshot = Connection::open(&file).unwrap();
        assert_eq!(db::list_wallpapers(&snapshot).unwrap().len(), 1);
        drop(snapshot);
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(&blocker);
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
    fn list_all_presets_keys_by_resolved_wallpaper_id() {
        // Slice-97 canonical leg: a preset stored under a padded,
        // zero-padded twin spelling lists under the resolved
        // (`workshop:1`) id its presets carry — one entry, not keyed
        // by the stored twin spelling that sorts first.
        let conn = test_db();
        add_wallpaper(&conn, "workshop:1", None);
        add_wallpaper(&conn, " workshop:001 ", None);
        conn.execute(
            "INSERT INTO wallpaper_presets (preset_id, wallpaper_id, preset_name,
                user_properties_json, adjustments_json, created_at)
             VALUES ('pr1', ' workshop:001 ', 'A', '{}', '{}', 1)",
            [],
        )
        .unwrap();
        let all = list_all_presets(&conn).unwrap();
        assert_eq!(all.len(), 1, "{all:?}");
        assert!(
            all.contains_key("workshop:1"),
            "keys: {:?}",
            all.keys().collect::<Vec<_>>()
        );
        assert_eq!(all["workshop:1"].len(), 1);
        assert_eq!(all["workshop:1"][0].wallpaper_id, "workshop:1");
    }

    #[test]
    fn import_settings_drop_mistyped_fields_individually() {
        let settings = json!({
            "pauseOnMaximized": "yes",
            "rotationIntervalSeconds": 600,
            "unknownKey": 1,
            "nextHotkey": 5,
            "launchAtLogin": true,
            "photoCaptionByMonitor": {"MON": {"time": true}}
        })
        .as_object()
        .unwrap()
        .clone();
        let (kept, dropped) = importable_settings_fields(&AppSettings::default(), &settings);
        let mut keys: Vec<&str> = kept.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "launchAtLogin",
                "photoCaptionByMonitor",
                "rotationIntervalSeconds"
            ],
            "mistyped/unknown fields drop alone; well-typed fields survive"
        );
        // Mistyped known keys are tallied for the summary flags; the
        // unknown key is not.
        assert_eq!(
            dropped.iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["nextHotkey", "pauseOnMaximized"]
        );
    }

    #[test]
    fn playlist_export_checks_path_and_format() {
        let ok = r#"{"format":"truongpaper-playlists","version":1}"#;
        assert!(check_playlist_export("/tmp/x.json", ok).is_ok());
        assert!(check_playlist_export(" ", ok).is_err());
        assert!(check_playlist_export("/tmp/x.json", "nope").is_err());
        assert!(check_playlist_export("/tmp/x.json", r#"{"format":"other"}"#).is_err());
        // The 5 MiB export cap matches the frontend playlist importer's
        // limit: an over-cap export is refused even when well-formed.
        let over = format!(
            r#"{{"format":"truongpaper-playlists","pad":"{}"}}"#,
            "a".repeat(MAX_PLAYLIST_EXPORT_BYTES as usize)
        );
        let err = check_playlist_export("/tmp/x.json", &over).unwrap_err();
        assert!(err.contains("5 MB"), "{err}");
    }

    #[test]
    fn prune_keeps_only_the_newest_snapshots() {
        let dir = std::env::temp_dir().join(format!("truongpaper-prune-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        for stamp in [5, 10, 2, 99, 7] {
            std::fs::write(dir.join(format!("{PRE_IMPORT_PREFIX}{stamp}.bak")), b"x").unwrap();
        }
        std::fs::write(dir.join("truongpaper.db"), b"x").unwrap();
        prune_backups(&dir, 3, None);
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
    fn prune_never_deletes_the_just_created_snapshot_on_a_clock_step() {
        let dir = std::env::temp_dir().join(format!("truongpaper-prune-fresh-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        for stamp in [100, 200, 300] {
            std::fs::write(dir.join(format!("{PRE_IMPORT_PREFIX}{stamp}.bak")), b"x").unwrap();
        }
        // The fresh snapshot: the clock stepped backwards, so its stamp is the oldest.
        let fresh = dir.join(format!("{PRE_IMPORT_PREFIX}1-{}-0.bak", std::process::id()));
        std::fs::write(&fresh, b"x").unwrap();
        prune_backups(&dir, 2, Some(&fresh));
        assert!(
            fresh.is_file(),
            "fresh snapshot preserved despite oldest stamp"
        );
        assert!(
            dir.join(format!("{PRE_IMPORT_PREFIX}300.bak")).is_file(),
            "newest-by-stamp kept as the second of the two"
        );
        assert!(!dir.join(format!("{PRE_IMPORT_PREFIX}200.bak")).exists());
        assert!(!dir.join(format!("{PRE_IMPORT_PREFIX}100.bak")).exists());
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

    #[test]
    fn favorites_are_deduped_and_monitor_ids_trimmed_on_import() {
        let dst = test_db();
        add_wallpaper(&dst, "workshop:1", Some("1"));
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        b.favorites = vec![
            "workshop:1".into(),
            "workshop:1".into(),
            "workshop:1".into(),
        ];
        b.monitor_sources
            .insert("  M1  ".into(), WallpaperSource::PhotoApi);
        // Whitespace-colliding twin key: must not be applied a second time.
        b.monitor_sources.insert("M1".into(), WallpaperSource::None);
        let (summary, sources) = apply_backup(&dst, &b).unwrap();
        assert_eq!(summary.favorites, 1, "duplicates count once");
        assert_eq!(sources, vec![("M1".to_string(), WallpaperSource::PhotoApi)]);
        assert!(db::monitor_sources(&dst).unwrap().contains_key("M1"));
    }

    #[test]
    fn atomic_import_applies_photo_favorites_and_filter_inside_the_transaction() {
        // Regression: restore_favorites/save_photo_filter open their own transaction, which
        // cannot nest inside apply_backup_atomic's — the import must join the outer one.
        let dst = test_db();
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        b.photo_favorites = vec!["p1".into()];
        b.photo_filter = Some(PhotoFilterBackup {
            mode: truongpaper_core::FilterMode::Albums,
            featured_only: true,
        });
        let (_, sources) = apply_backup_atomic(&dst, &b).unwrap();
        assert!(sources.is_empty());
        let restored = truongpaper_core::load_photo_settings(&dst).unwrap();
        assert_eq!(restored.filter_mode, truongpaper_core::FilterMode::Albums);
        assert!(restored.featured_only);
        let pending: Vec<String> =
            truongpaper_core::get_setting(&dst, truongpaper_core::SETTING_PENDING_FAVORITES)
                .unwrap()
                .unwrap_or_default();
        assert_eq!(pending, vec!["p1".to_string()]);
    }

    #[test]
    fn duplicate_preset_insert_does_not_count_twice_but_marks_touched_once() {
        let dst = test_db();
        add_wallpaper(&dst, "workshop:1", Some("1"));
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        let preset = WallpaperPreset {
            preset_id: "p1".into(),
            wallpaper_id: "workshop:1".into(),
            name: "A".into(),
            properties: Map::new(),
            adjustments: UniversalAdjustments::default(),
        };
        b.wallpaper_presets
            .insert("workshop:1".into(), vec![preset.clone(), preset]);
        let (summary, _) = apply_backup(&dst, &b).unwrap();
        assert_eq!(
            summary.wallpapers, 1,
            "the inserted preset touches its wallpaper"
        );
        assert_eq!(list_presets(&dst, "workshop:1").unwrap().len(), 1);
    }

    #[test]
    fn favorites_cap_counts_only_ids_existing_in_the_destination() {
        let dst = test_db();
        add_wallpaper(&dst, "workshop:1", Some("1"));
        add_wallpaper(&dst, "workshop:2", Some("2"));
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        // More nonexistent ids than the cap, ahead of the real ones: they
        // must not consume cap slots.
        b.favorites = (0..MAX_IMPORT_FAVORITES + 5)
            .map(|i| format!("workshop:missing{i}"))
            .collect();
        b.favorites.push("workshop:1".into());
        b.favorites.push("workshop:2".into());
        let (summary, _) = apply_backup(&dst, &b).unwrap();
        assert_eq!(summary.favorites, 2);
        assert!(
            db::get_wallpaper(&dst, "workshop:1")
                .unwrap()
                .unwrap()
                .is_favorite
        );
        assert!(
            db::get_wallpaper(&dst, "workshop:2")
                .unwrap()
                .unwrap()
                .is_favorite
        );
    }

    #[test]
    fn preset_caps_ignore_invalid_head_entries() {
        let dst = test_db();
        add_wallpaper(&dst, "workshop:1", Some("1"));
        let mut b = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        let mut presets: Vec<WallpaperPreset> = (0..MAX_IMPORT_PRESETS_PER_WALLPAPER)
            .map(|i| WallpaperPreset {
                preset_id: format!("p{i}"),
                wallpaper_id: "workshop:1".into(),
                name: String::new(),
                properties: Map::new(),
                adjustments: UniversalAdjustments::default(),
            })
            .collect();
        presets.push(WallpaperPreset {
            preset_id: "p-valid".into(),
            wallpaper_id: "workshop:1".into(),
            name: "A".into(),
            properties: Map::new(),
            adjustments: UniversalAdjustments::default(),
        });
        b.wallpaper_presets.insert("workshop:1".into(), presets);
        let (summary, _) = apply_backup(&dst, &b).unwrap();
        assert_eq!(summary.wallpapers, 1);
        let stored = list_presets(&dst, "workshop:1").unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].name, "A");
    }

    #[test]
    fn saved_album_import_rejects_overlong_fields() {
        let dst = test_db();
        let album = |slug: String, title: String, description: Option<String>| SavedAlbumBackup {
            album_slug: slug,
            title,
            album_url: "https://iantruongphotography.com/album/x".into(),
            description,
            category: None,
            cover_thumbnail_url: None,
            cover_blurhash: None,
            added_at: None,
            image_count: None,
            is_enabled: true,
        };
        let mut backup = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        backup.saved_albums = vec![
            // Overlong title: rejected.
            album("big-title".into(), "t".repeat(600), None),
            // Overlong slug: rejected.
            album("a".repeat(300), "ok".into(), None),
            // Overlong description: rejected.
            album(
                "big-desc".into(),
                "ok".into(),
                Some("d".repeat(MAX_IMPORT_ALBUM_DESCRIPTION_BYTES + 1)),
            ),
            // Valid entries are still imported.
            album("ok-album".into(), "OK".into(), Some("fine".into())),
        ];
        apply_backup(&dst, &backup).unwrap();
        let rows = truongpaper_core::list_saved_albums(&dst).unwrap();
        let slugs: Vec<&str> = rows.iter().map(|r| r.album_slug.as_str()).collect();
        assert_eq!(slugs, vec!["ok-album"]);
        assert_eq!(rows[0].description.as_deref(), Some("fine"));
    }

    #[test]
    fn saved_album_import_preserves_added_at_and_dest_blurhash() {
        let dst = test_db();
        // Existing destination album with its own blurhash + added_at.
        truongpaper_core::upsert_saved_album(
            &dst,
            &SavedAlbumUpsert {
                album_slug: "kept".into(),
                title: "Kept".into(),
                description: None,
                category: None,
                album_url: "https://iantruongphotography.com/album/kept".into(),
                cover_thumbnail_url: Some("https://iantruongphotography.com/old.jpg".into()),
                cover_blurhash: Some("desthash".into()),
                image_count: None,
                added_at: 111,
            },
        )
        .unwrap();
        let mut backup = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        backup.saved_albums = vec![
            // Backup carries a cover but NO blurhash (older backup): the
            // destination blurhash must survive, not be wiped by the
            // upsert's cover branch.
            SavedAlbumBackup {
                album_slug: "kept".into(),
                title: "Kept".into(),
                album_url: "https://iantruongphotography.com/album/kept".into(),
                description: None,
                category: None,
                cover_thumbnail_url: Some("https://iantruongphotography.com/new.jpg".into()),
                cover_blurhash: None,
                added_at: Some(999),
                image_count: None,
                is_enabled: true,
            },
            // New album: exported added_at + blurhash round-trip.
            SavedAlbumBackup {
                album_slug: "fresh".into(),
                title: "Fresh".into(),
                album_url: "https://iantruongphotography.com/album/fresh".into(),
                description: None,
                category: None,
                cover_thumbnail_url: Some("https://iantruongphotography.com/f.jpg".into()),
                cover_blurhash: Some("backuphash".into()),
                added_at: Some(222),
                image_count: None,
                is_enabled: true,
            },
        ];
        apply_backup(&dst, &backup).unwrap();
        let rows = truongpaper_core::list_saved_albums(&dst).unwrap();
        let kept = rows.iter().find(|r| r.album_slug == "kept").unwrap();
        assert_eq!(kept.cover_blurhash.as_deref(), Some("desthash"));
        assert_eq!(kept.added_at, 111, "existing album keeps dest added_at");
        let fresh = rows.iter().find(|r| r.album_slug == "fresh").unwrap();
        assert_eq!(fresh.cover_blurhash.as_deref(), Some("backuphash"));
        assert_eq!(fresh.added_at, 222, "new album keeps backup added_at");
        // Order is the saved added_at order, not slug-alphabetical.
        assert_eq!(rows[0].album_slug, "kept");
        assert_eq!(rows[1].album_slug, "fresh");
    }

    #[test]
    fn saved_album_blurhash_fallback_comes_from_the_survivor_row() {
        // Survivor-consistent fallback: two legacy twins canonicalize
        // to `cape-horn` and no exact-slug row exists, so the bulk
        // upsert renames the FIRST legacy twin (in added_at order) onto
        // `cape-horn` and deletes the other. The blurhash kept for a
        // blurhash-less backup cover must be that survivor's — not the
        // deleted twin's (the old last-wins snapshot pairing).
        let dst = test_db();
        for (slug, hash, added_at) in [
            ("Cape-Horn", "first-legacy-hash", 100i64),
            ("CAPE-HORN", "second-legacy-hash", 200i64),
        ] {
            dst.execute(
                "INSERT INTO saved_albums (album_slug, title, album_url, \
                 cover_thumbnail_url, cover_blurhash, added_at) \
                 VALUES (?1, 'Legacy', ?2, NULL, ?3, ?4)",
                params![
                    slug,
                    format!("https://iantruongphotography.com/album/{slug}"),
                    hash,
                    added_at
                ],
            )
            .unwrap();
        }
        let mut backup = parse_backup(r#"{"format":"truongpaper-backup","version":1}"#).unwrap();
        backup.saved_albums = vec![SavedAlbumBackup {
            album_slug: "cape-horn".into(),
            title: "Cape Horn".into(),
            album_url: "https://iantruongphotography.com/album/cape-horn".into(),
            description: None,
            category: None,
            cover_thumbnail_url: Some("https://iantruongphotography.com/new.jpg".into()),
            cover_blurhash: None,
            added_at: None,
            image_count: None,
            is_enabled: true,
        }];
        apply_backup(&dst, &backup).unwrap();
        let rows = truongpaper_core::list_saved_albums(&dst).unwrap();
        assert_eq!(rows.len(), 1, "legacy twins merged into the canonical row");
        assert_eq!(rows[0].album_slug, "cape-horn");
        assert_eq!(
            rows[0].cover_blurhash.as_deref(),
            Some("first-legacy-hash"),
            "the blurhash comes from the rename-survivor twin"
        );
        assert_eq!(rows[0].added_at, 100, "the survivor row's added_at stands");
    }

    #[test]
    fn pending_photo_favorites_export_salvages_mixed_and_overflow_blobs() {
        let src = test_db();
        src.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![
                truongpaper_core::SETTING_PENDING_FAVORITES,
                r#"["p1",42,"p2",1e999,true]"#
            ],
        )
        .unwrap();
        let (ids, overwrite_ok, raw_dirty) = load_pending_photo_favorite_ids(&src).unwrap();
        assert_eq!(ids, vec!["p1".to_string(), "p2".to_string()]);
        assert!(overwrite_ok);
        assert!(
            raw_dirty,
            "the mixed raw blob is not the canonical serialization"
        );
        // And the export read keeps them (the strict `get_setting`
        // read used to lose every pending id here).
        let backup = build_backup(&src, json!({})).unwrap();
        assert_eq!(
            backup.photo_favorites,
            vec!["p1".to_string(), "p2".to_string()]
        );
    }

    #[test]
    fn list_presets_salvages_properties_per_field() {
        let conn = test_db();
        add_wallpaper(&conn, "workshop:1", Some("1"));
        conn.execute(
            "INSERT INTO wallpaper_presets (preset_id, wallpaper_id, preset_name,
                user_properties_json, adjustments_json, created_at)
             VALUES ('pr1', 'workshop:1', 'A', ?1, ?2, 1)",
            params![
                r#"{"speed":3,"big":1e999,"name":"x"}"#,
                r#"{"zoom":1e999,"volume":0.5}"#
            ],
        )
        .unwrap();
        let presets = list_presets(&conn, "workshop:1").unwrap();
        assert_eq!(presets.len(), 1);
        let preset = &presets[0];
        // The overflowing field is clamped, not fatal to its siblings.
        assert_eq!(preset.properties.get("speed"), Some(&json!(3)));
        assert_eq!(preset.properties.get("name"), Some(&json!("x")));
        assert!(preset
            .properties
            .get("big")
            .and_then(Value::as_f64)
            .is_some_and(|v| v.is_finite()));
        assert!(preset.adjustments.zoom.is_finite());
        assert!((preset.adjustments.volume - 0.5).abs() < 1e-6);
    }

    #[test]
    fn saved_albums_snapshot_skips_only_the_undecodable_row() {
        let conn = test_db();
        conn.execute(
            "INSERT INTO saved_albums (album_slug, title, album_url,
                cover_thumbnail_url, cover_blurhash, image_count, is_enabled, added_at)
             VALUES ('good', 'T', 'https://example.com/a', NULL, 'hash-good', 3, 1, 1)",
            [],
        )
        .unwrap();
        // Text in an INTEGER column: this row fails to decode.
        conn.execute(
            "INSERT INTO saved_albums (album_slug, title, album_url,
                cover_thumbnail_url, cover_blurhash, image_count, is_enabled, added_at)
             VALUES ('bad', 'T', 'https://example.com/b', NULL, 'hash-bad', 'not-a-number', 1, 2)",
            [],
        )
        .unwrap();
        // The strict list fails whole on the bad row…
        assert!(truongpaper_core::list_saved_albums(&conn).is_err());
        // …the snapshot reader decodes only slug/blurhash/added_at, so
        // the mistyped *unused* `image_count` column no longer drops
        // the row's blurhash fallback at all.
        let rows = list_saved_albums_tolerant(&conn);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].album_slug, "good");
        assert_eq!(rows[0].cover_blurhash.as_deref(), Some("hash-good"));
        assert_eq!(rows[1].album_slug, "bad");
        assert_eq!(rows[1].cover_blurhash.as_deref(), Some("hash-bad"));
        // The full (export) tolerant reader still decodes every column,
        // so it skips only the bad row — and the export succeeds with
        // the good album instead of failing whole.
        let full = list_saved_albums_tolerant_full(&conn);
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].album_slug, "good");
        let backup = build_backup(&conn, json!({})).unwrap();
        assert_eq!(backup.saved_albums.len(), 1);
        assert_eq!(backup.saved_albums[0].album_slug, "good");
    }

    #[test]
    fn pending_non_finite_adjustments_are_sanitized_on_export() {
        // A pending blob whose overflowing literals salvage into
        // non-finite `f32`s in memory: exported unsanitized they would
        // serialize as `null` and the import parse would drop the
        // whole entry; sanitized, they round-trip with defaults.
        let src = test_db();
        let raw = r#"{"wallpapers":{"workshop:100002":{"adjustments":{"zoom":1e308},"presets":[{"presetId":"p1","wallpaperId":"workshop:100002","name":"A","properties":{},"adjustments":{"volume":1e308}}]}},"monitorSources":{}}"#;
        src.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![SETTING_PENDING_WALLPAPER_CUSTOMIZATIONS, raw],
        )
        .unwrap();
        let backup = build_backup(&src, json!({})).unwrap();
        let adj = backup.wallpaper_adjustments["workshop:100002"];
        assert!(adj.zoom.is_finite(), "exported zoom must be sanitized");
        let preset = &backup.wallpaper_presets["workshop:100002"][0];
        assert!(
            preset.adjustments.volume.is_finite(),
            "exported preset volume must be sanitized"
        );
        // The serialized backup parses its entries back on import.
        let text = serde_json::to_string(&backup).unwrap();
        let parsed = parse_backup(&text).unwrap();
        assert!(parsed.wallpaper_adjustments.contains_key("workshop:100002"));
        assert!(parsed.wallpaper_presets.contains_key("workshop:100002"));
    }

    #[test]
    fn save_pending_sanitizes_adjustments_before_serializing() {
        // Non-finite adjustments serialize as `null` unsanitized, and
        // the next load's per-entry parse dropped the whole entry.
        // `save_pending_...` sanitizes first, so the stored blob
        // parses strictly and loads back finite.
        let dst = test_db();
        let mut pending = PendingWallpaperCustomizations::default();
        pending.wallpapers.insert(
            "w1".into(),
            PendingWallpaperCustomization {
                adjustments: Some(UniversalAdjustments {
                    zoom: f32::INFINITY,
                    ..Default::default()
                }),
                presets: vec![WallpaperPreset {
                    preset_id: "p1".into(),
                    wallpaper_id: "w1".into(),
                    name: "A".into(),
                    properties: Map::new(),
                    adjustments: UniversalAdjustments {
                        volume: f32::NEG_INFINITY,
                        ..Default::default()
                    },
                }],
                ..Default::default()
            },
        );
        save_pending_wallpaper_customizations(&dst, &pending).unwrap();
        let loaded = load_pending_wallpaper_customizations(&dst).unwrap();
        let entry = &loaded.wallpapers["w1"];
        assert!(entry.adjustments.as_ref().unwrap().zoom.is_finite());
        assert!(entry.presets[0].adjustments.volume.is_finite());
    }

    #[test]
    fn import_rewrites_a_clean_mixed_pending_favorites_blob() {
        // The salvaged ids survive normalization untouched, but the
        // raw blob (`42` in the list) is not the canonical
        // serialization — the import must rewrite it clean instead of
        // leaving the dirt for every later reader.
        let dst = test_db();
        dst.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![
                truongpaper_core::SETTING_PENDING_FAVORITES,
                r#"["p1",42,"p2"]"#
            ],
        )
        .unwrap();
        restore_photo_favorites(&dst, &[]).unwrap();
        let raw: String = dst
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                params![truongpaper_core::SETTING_PENDING_FAVORITES],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw, r#"["p1","p2"]"#);
    }
}
