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

/// Identity of one filesystem object for the open-side `project.json`
/// checks below (Unix `(dev, ino)`; Windows volume serial + file index
/// read from an open handle; length+mtime everywhere). Mirrors the Steam
/// scanner's identity checks. `std::os::windows::fs::MetadataExt` is NOT
/// used for the Windows pair: `file_index`/`volume_serial_number` live
/// behind the unstable `windows_by_handle` feature and do not compile on
/// stable Windows — `GetFileInformationByHandle` via the `windows` crate
/// is the stable route (see [`windows_by_handle`]).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectFileIdentity {
    len: u64,
    modified: Option<std::time::SystemTime>,
    /// Whether this identity describes a directory: a directory's
    /// length/mtime change as entries come and go inside it, so dir
    /// identity (see [`same_project_file_identity`]) ignores both and
    /// compares only the stable object identity (dev/inode, or
    /// volume/file-index + creation time on Windows).
    is_dir: bool,
    #[cfg(unix)]
    dev_ino: (u64, u64),
    #[cfg(windows)]
    vol_idx: Option<(u32, u64)>,
    /// Windows creation FILETIME (`MetadataExt::creation_time`, stable):
    /// a same-size/same-mtime replacement reusing a freed file index
    /// still carries a different creation time, so the fingerprint
    /// separates it where the timestamp is stable.
    #[cfg(windows)]
    creation: Option<u64>,
}

/// `(volume serial, file index)` of an opened file on Windows, from its
/// handle via the stable `windows` crate (`BY_HANDLE_FILE_INFORMATION`).
#[cfg(windows)]
fn windows_by_handle(file: &std::fs::File) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    let mut info = windows::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is a live opened handle owned by this scope; `info`
    // is a valid writable buffer for the call.
    unsafe {
        windows::Win32::Storage::FileSystem::GetFileInformationByHandle(
            windows::Win32::Foundation::HANDLE(file.as_raw_handle()),
            &mut info,
        )
    }
    .ok()?;
    let index = ((u64::from(info.nFileIndexHigh)) << 32) | u64::from(info.nFileIndexLow);
    Some((info.dwVolumeSerialNumber, index))
}

/// `(volume serial, file index)` for the object `path` currently names,
/// read from a freshly opened NO-FOLLOW handle (reparse-point open for
/// files, plus backup-semantics for directories — the same flags the
/// real open uses, so a swapped-in link opens as the link itself and
/// its identity cannot match a regular file/dir side). This is the
/// path-side counterpart of [`windows_by_handle`]: it exists so the
/// pre/post/dir comparisons actually compare the Windows pair instead
/// of passing both sides as `None`. A swap between the real open and
/// this probe is exactly what the comparison catches (the probe then
/// names a different object than the opened handle), never what it
/// blesses.
#[cfg(windows)]
fn windows_vol_idx_for_path(path: &Path, is_dir: bool) -> Option<(u32, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).custom_flags(
        FILE_FLAG_OPEN_REPARSE_POINT
            | if is_dir {
                FILE_FLAG_BACKUP_SEMANTICS
            } else {
                0
            },
    );
    let file = opts.open(path).ok()?;
    windows_by_handle(&file)
}

/// Identity of one side of the open-side checks: from `meta`, refined on
/// Windows by the `(volume serial, file index)` pair — from the opened
/// handle itself for the handle side (`GetFileInformationByHandle`, see
/// [`windows_by_handle`]), and from a no-follow probe handle for the
/// path-stat (pre/post/dir) sides (see [`windows_vol_idx_for_path`]),
/// so every Windows side carries a comparable pair. `meta` for a
/// handle side is the handle's own metadata, so its length/mtime also
/// come from the open handle.
fn project_file_identity(
    meta: &std::fs::Metadata,
    handle: Option<&std::fs::File>,
    path: Option<&Path>,
    is_dir: bool,
) -> ProjectFileIdentity {
    #[cfg(windows)]
    let vol_idx = handle
        .and_then(windows_by_handle)
        .or_else(|| path.and_then(|p| windows_vol_idx_for_path(p, is_dir)));
    #[cfg(windows)]
    let creation = {
        use std::os::windows::fs::MetadataExt;
        Some(meta.creation_time())
    };
    #[cfg(unix)]
    let dev_ino = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(windows))]
    let _ = (handle, path);
    ProjectFileIdentity {
        len: meta.len(),
        modified: meta.modified().ok(),
        is_dir,
        #[cfg(unix)]
        dev_ino,
        #[cfg(windows)]
        vol_idx,
        #[cfg(windows)]
        creation,
    }
}

/// Whether two identities prove the same filesystem object (see
/// [`ProjectFileIdentity`]). Directory identities ignore length and
/// mtime (both move as entries change inside the directory) and
/// compare only the stable object identity. On Windows, when both
/// sides carry a volume/index pair (or a creation time) they must
/// agree exactly; a missing pair on either side is not by itself a
/// mismatch, but the path-stat sides now probe for one (see
/// [`windows_vol_idx_for_path`]) so in practice both sides carry it.
fn same_project_file_identity(a: &ProjectFileIdentity, b: &ProjectFileIdentity) -> bool {
    if a.is_dir != b.is_dir {
        return false;
    }
    if !a.is_dir && (a.len != b.len || a.modified != b.modified) {
        return false;
    }
    #[cfg(unix)]
    if a.dev_ino != b.dev_ino {
        return false;
    }
    #[cfg(windows)]
    if let (Some(vol_a), Some(vol_b)) = (a.vol_idx, b.vol_idx) {
        if vol_a != vol_b {
            return false;
        }
    }
    #[cfg(windows)]
    if let (Some(created_a), Some(created_b)) = (a.creation, b.creation) {
        if created_a != created_b {
            return false;
        }
    }
    true
}

/// Opens `<install_dir>/project.json` only as a regular, non-symlink file
/// directly inside a non-symlink install dir, proved on the open side
/// (mirroring the scanner's `read_regular_file_capped_in`): a pre-open
/// `symlink_metadata` gate rejects a symlink/FIFO without opening it,
/// Unix opens `O_NOFOLLOW | O_NONBLOCK` (a swapped-in final symlink
/// fails the open; a FIFO opens non-blocking and is then refused by the
/// handle check), the opened handle plus post-open stat must be the
/// same regular file, and canonical-parent containment must hold across
/// the open. A plain metadata-then-`File::open` followed symlinks and
/// could block on (or read through) a swapped-in link/FIFO.
fn open_project_json_no_follow(path: &Path, install_dir: &Path) -> Option<std::fs::File> {
    let dir_pre = std::fs::symlink_metadata(install_dir).ok()?;
    if dir_pre.file_type().is_symlink() || !dir_pre.is_dir() {
        return None;
    }
    let pre_meta = std::fs::symlink_metadata(path).ok()?;
    if pre_meta.file_type().is_symlink() || !pre_meta.is_file() {
        return None;
    }
    let canon_dir_before = install_dir.canonicalize().ok()?;
    #[cfg(unix)]
    let file = {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            #[cfg(target_os = "macos")]
            let (nofollow, nonblock, cloexec) = (0x0100, 0x0004, 0x0100_0000);
            #[cfg(target_os = "linux")]
            let (nofollow, nonblock, cloexec) = (0x2_0000, 0x0800, 0x8_0000);
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(nofollow | nonblock | cloexec)
                .open(path)
                .ok()?
        }
        // Other Unix (BSDs): same no-follow/non-blocking discipline with
        // the BSD flag values — a plain `File::open` fallback would block
        // forever opening a swapped-in FIFO here.
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let (nofollow, nonblock) = (0x0100, 0x0004);
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(nofollow | nonblock)
                .open(path)
                .ok()?
        }
    };
    // Windows: open with `FILE_FLAG_OPEN_REPARSE_POINT` so a swapped-in
    // symlink/junction is opened *as the link itself* (never followed to
    // its target): the handle check below then refuses it by type, and
    // the post-open `symlink_metadata` recheck is the final-path fallback.
    // Identity still comes from the opened handle
    // (`GetFileInformationByHandle`, see `project_file_identity`).
    #[cfg(all(not(unix), windows))]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?
    };
    #[cfg(all(not(unix), not(windows)))]
    let file = std::fs::File::open(path).ok()?;
    let handle_meta = file.metadata().ok()?;
    if !handle_meta.is_file() || handle_meta.file_type().is_symlink() {
        return None;
    }
    let post_meta = std::fs::symlink_metadata(path).ok()?;
    if post_meta.file_type().is_symlink() || !post_meta.is_file() {
        return None;
    }
    let pre_id = project_file_identity(&pre_meta, None, Some(path), false);
    let handle_id = project_file_identity(&handle_meta, Some(&file), None, false);
    let post_id = project_file_identity(&post_meta, None, Some(path), false);
    if !same_project_file_identity(&pre_id, &post_id)
        || !same_project_file_identity(&handle_id, &post_id)
    {
        return None;
    }
    let dir_post = std::fs::symlink_metadata(install_dir).ok()?;
    let dir_pre_id = project_file_identity(&dir_pre, None, Some(install_dir), true);
    let dir_post_id = project_file_identity(&dir_post, None, Some(install_dir), true);
    if dir_post.file_type().is_symlink()
        || !dir_post.is_dir()
        || !same_project_file_identity(&dir_pre_id, &dir_post_id)
    {
        return None;
    }
    if install_dir.canonicalize().ok()? != canon_dir_before {
        return None;
    }
    let canon_path = path.canonicalize().ok()?;
    if canon_path.parent() != Some(canon_dir_before.as_path()) {
        return None;
    }
    Some(file)
}

/// Parses `project.json` (tolerating a UTF-8 BOM). Oversized files are refused before reading,
/// and a non-object document (e.g. JSON `null`, an array, a bare string) is *unreadable*
/// (`None`), matching the crate-side scan: substituting an empty object would let a corrupt
/// document masquerade as a valid one with default metadata.
pub fn read_project_json(install_dir: &Path) -> Option<Value> {
    let path = install_dir.join("project.json");
    // Bounded, confined read: the file is opened no-follow inside its
    // install dir (see `open_project_json_no_follow`) and never more
    // than the cap + 1 byte is pulled into memory, so a file growing
    // between checks (TOCTOU) cannot exceed the cap either.
    use std::io::Read as _;
    let file = open_project_json_no_follow(&path, install_dir)?;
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
    value.is_object().then_some(value)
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

/// Largest accepted playlist name (characters), mirroring `save_playlist`.
pub const MAX_PLAYLIST_NAME_CHARS: usize = 128;

/// Sanitizes a scanned wallpaper title for storage: trimmed and capped at
/// the playlist-name bound, with an empty/whitespace title falling back
/// to the install folder name (the scanner's own title fallback), then
/// "Untitled". Storing the discovered title verbatim let a padded,
/// blank, or unbounded `project.json` title reach the library UI (and
/// every later re-save) unchecked.
fn sanitize_discovered_title(title: &str, install_dir: &str) -> String {
    let capped: String = title.trim().chars().take(MAX_PLAYLIST_NAME_CHARS).collect();
    if !capped.is_empty() {
        return capped;
    }
    let folder: String = Path::new(install_dir)
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(MAX_PLAYLIST_NAME_CHARS).collect())
        .unwrap_or_else(|| "Untitled".to_string());
    if folder.is_empty() {
        "Untitled".to_string()
    } else {
        folder
    }
}

/// Inserts or refreshes a scanned wallpaper. User properties and adjustments are preserved.
pub fn upsert_discovered(conn: &Connection, w: &DiscoveredWorkshopWallpaper) -> DbResult<()> {
    let title = sanitize_discovered_title(&w.title, &w.install_dir);
    // Trim-resolve first: a legacy row stored under a padded spelling
    // of this id is the same wallpaper, so the refresh updates that
    // winner row in place (preserving its user properties and
    // adjustments, which the UPDATE below never touches) instead of
    // inserting a trimmed twin beside it.
    if let Some(stored_id) = resolve_stored_wallpaper_id(conn, &w.wallpaper_id)? {
        conn.execute(
            "UPDATE wallpaper_configs SET
                workshop_id = ?1,
                title = ?2,
                wallpaper_type = ?3,
                install_dir = ?4,
                preview_path = ?5,
                bytes = ?6,
                audio_reactive = ?7,
                updated_at = ?8
             WHERE wallpaper_id = ?9",
            params![
                w.workshop_id,
                title,
                w.r#type,
                w.install_dir,
                w.preview_path,
                w.bytes.min(i64::MAX as u64) as i64,
                i32::from(w.audio_reactive),
                now_ms(),
                stored_id,
            ],
        )
        .map_err(e)?;
        return Ok(());
    }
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
            title,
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

/// Every stored favorite id, verbatim (for trim-equivalent favorite
/// matching in `list_wallpapers`/`get_wallpaper`/`set_wallpaper_favorite`).
fn wallpaper_favorite_ids(conn: &Connection) -> DbResult<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT wallpaper_id FROM wallpaper_favorites")
        .map_err(e)?;
    let ids = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(ids)
}

/// The canonical spelling of a numeric workshop id: `workshop:<digits>`
/// with leading zeros stripped (`workshop:00123` -> `workshop:123`, and
/// an all-zero id -> `workshop:0`). `None` for anything else — the
/// equivalence it backs applies *only* when both ids are numeric
/// workshop ids with the same canonical form, never across different
/// numeric ids or non-workshop spellings.
pub(crate) fn canonical_workshop_wallpaper_id(wallpaper_id: &str) -> Option<String> {
    let digits = wallpaper_id.trim().strip_prefix("workshop:")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let canonical = digits.trim_start_matches('0');
    Some(format!(
        "workshop:{}",
        if canonical.is_empty() { "0" } else { canonical }
    ))
}

/// The convergence key for a wallpaper id: its canonical numeric
/// workshop spelling when it has one, else its trimmed spelling. Two
/// stored spellings of one wallpaper (padded, or zero-padded) share a
/// key; distinct wallpapers never do.
pub(crate) fn wallpaper_id_canonical_key(wallpaper_id: &str) -> String {
    canonical_workshop_wallpaper_id(wallpaper_id).unwrap_or_else(|| wallpaper_id.trim().to_string())
}

/// Whether two wallpaper ids name the same wallpaper: trim-equivalent,
/// or both numeric workshop ids with the same canonical (zero-stripped)
/// form.
fn wallpaper_ids_equivalent(a: &str, b: &str) -> bool {
    a.trim() == b.trim()
        || canonical_workshop_wallpaper_id(a)
            .is_some_and(|canonical| Some(canonical) == canonical_workshop_wallpaper_id(b))
}

/// Winner rank of a stored spelling `id` against the CANONICAL target
/// key `canonical` (see [`wallpaper_id_canonical_key`]), shared by
/// [`sorted_wallpaper_ids_equivalent`] (the
/// `resolve_stored_wallpaper_id` ordering) and `list_wallpapers`' winner
/// pick so both choose the same row: the canonical spelling itself
/// (`workshop:1`) first — the workshop numeric canonical rank is
/// PRIMARY, ahead of a trim-equal exact spelling (`" workshop:1 "`)
/// and ahead of a canonical-only zero-padded match (`workshop:001`) —
/// then trim-equal, then canonical-only, each by length then
/// lexicographically. For non-workshop ids the canonical key is the
/// trimmed spelling, so this reduces to exact/trim-equal ordering.
/// (Ranking against the merely-trimmed input instead let a
/// zero-padded input's exact row (`workshop:001`) win resolve while
/// the listing picked the canonical row.)
fn wallpaper_id_winner_rank(id: &str, canonical: &str) -> (usize, usize, usize, String) {
    (
        usize::from(id != canonical),
        usize::from(id.trim() != canonical),
        id.len(),
        id.to_string(),
    )
}

/// `ids` filtered to those equivalent to `trimmed`, ordered by
/// [`wallpaper_id_winner_rank`] against the canonical key of
/// `trimmed` (canonical spelling first, then trim-equal, then
/// canonical-only zero-padded matches), each by length then
/// lexicographically — the same winner `list_wallpapers` picks.
fn sorted_wallpaper_ids_equivalent(mut ids: Vec<String>, trimmed: &str) -> Vec<String> {
    let canonical = wallpaper_id_canonical_key(trimmed);
    ids.retain(|id| wallpaper_ids_equivalent(id, trimmed));
    ids.sort_by(|a, b| {
        wallpaper_id_winner_rank(a, &canonical).cmp(&wallpaper_id_winner_rank(b, &canonical))
    });
    ids.dedup();
    ids
}

/// Stored favorite ids equivalent to `trimmed` (already trimmed —
/// trim-equivalent, or canonical numeric workshop twins), exact
/// spelling first.
fn stored_wallpaper_favorite_ids_equivalent(
    conn: &Connection,
    trimmed: &str,
) -> DbResult<Vec<String>> {
    Ok(sorted_wallpaper_ids_equivalent(
        wallpaper_favorite_ids(conn)?,
        trimmed,
    ))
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
    drop(stmt);
    // Dedupe trim-equivalent twins (`" workshop:1 "` legacy row + the
    // `"workshop:1"` row are ONE wallpaper): keep one winner per
    // trimmed id with exactly the playlist listing's winner ordering
    // (exact spelling, then byte length, then lexicographic — the row
    // `get_wallpaper`'s trim-resolving lookup picks), preserving the
    // SQL order among the winners.
    let mut winner_by_trimmed: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (idx, row) in rows.iter().enumerate() {
        // Convergence key: trimmed, plus canonical numeric workshop
        // form, so a zero-padded twin (`workshop:001`) dedupes with the
        // canonical row instead of listing as a second wallpaper.
        let key = wallpaper_id_canonical_key(&row.wallpaper_id);
        let challenger_wins = match winner_by_trimmed.get(&key) {
            None => true,
            Some(&incumbent_idx) => {
                // Same winner ordering as the resolve path
                // (`wallpaper_id_winner_rank`, keyed on the canonical
                // target): canonical spelling primary, then
                // trim-equal, then canonical-only.
                wallpaper_id_winner_rank(&row.wallpaper_id, &key)
                    < wallpaper_id_winner_rank(&rows[incumbent_idx].wallpaper_id, &key)
            }
        };
        if challenger_wins {
            winner_by_trimmed.insert(key, idx);
        }
    }
    let mut winner_indices: Vec<usize> = winner_by_trimmed.into_values().collect();
    winner_indices.sort_unstable();
    let mut winners: Vec<WallpaperRow> = winner_indices
        .into_iter()
        .map(|idx| rows[idx].clone())
        .collect();
    // `is_favorite` equivalent across spellings: the column's EXISTS
    // joins on the exact stored spelling, so a favorite stored under a
    // padded (or zero-padded) twin spelling would read as not-favorite
    // here. One favorites load, folded into a canonical-key set so each
    // row is an O(1) lookup instead of a fresh scan of every favorite.
    let favorite_keys: std::collections::HashSet<String> = wallpaper_favorite_ids(conn)?
        .iter()
        .map(|favorite| wallpaper_id_canonical_key(favorite))
        .collect();
    for row in &mut winners {
        row.is_favorite = favorite_keys.contains(&wallpaper_id_canonical_key(&row.wallpaper_id));
    }
    Ok(winners)
}

/// The stored `wallpaper_id` spelling `wallpaper_id` resolves to —
/// the winner by canonical-key rank (see
/// [`wallpaper_id_winner_rank`]: canonical numeric workshop spelling
/// primary over trim-equal exact), so resolve and `list_wallpapers`
/// always pick the same row for one wallpaper. (The wallpaper
/// counterpart of [`resolve_stored_playlist_id`].) The miss scan also
/// matches canonical numeric workshop twins (zero-padded rows,
/// `workshop:001` for `workshop:1` — only when both canonicalize
/// equal, see [`canonical_workshop_wallpaper_id`]), so padded and
/// zero-padded legacy rows converge on one winner row instead of
/// splitting reads/writes across spellings. The exact-trimmed probe
/// is the fast path only when the trimmed input IS its canonical key
/// (an exact hit is then the unbeatable rank winner, so hot lookups
/// against canonical rows stay single-query); a zero-padded input
/// falls through to the scan so the canonical row wins over the
/// input's own exact zero-padded twin.
pub(crate) fn resolve_stored_wallpaper_id(
    conn: &Connection,
    wallpaper_id: &str,
) -> DbResult<Option<String>> {
    let trimmed = wallpaper_id.trim();
    let exact: Option<String> = conn
        .query_row(
            "SELECT wallpaper_id FROM wallpaper_configs WHERE wallpaper_id = ?1",
            params![trimmed],
            |r| r.get(0),
        )
        .optional()
        .map_err(e)?;
    // Fast path only for a canonical input: an exact hit on a
    // zero-padded input (`workshop:001`) must NOT win over the
    // canonical row (`workshop:1`) or a trim-equal canonical twin —
    // fall through to the rank-ordered scan (see the doc above).
    if exact.is_some() && trimmed == wallpaper_id_canonical_key(trimmed) {
        return Ok(exact);
    }
    let mut stmt = conn
        .prepare("SELECT wallpaper_id FROM wallpaper_configs")
        .map_err(e)?;
    let ids = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(sorted_wallpaper_ids_equivalent(ids, trimmed)
        .into_iter()
        .next())
}

pub fn get_wallpaper(conn: &Connection, wallpaper_id: &str) -> DbResult<Option<WallpaperRow>> {
    let Some(stored_id) = resolve_stored_wallpaper_id(conn, wallpaper_id)? else {
        return Ok(None);
    };
    let mut row = conn
        .query_row(
            &format!("SELECT {WALLPAPER_COLUMNS} FROM wallpaper_configs WHERE wallpaper_id = ?1"),
            params![stored_id],
            wallpaper_row,
        )
        .optional()
        .map_err(e)?;
    if let Some(row) = &mut row {
        // Exact fast path first: the column's EXISTS already proved an
        // exact-spelling favorite, so the equivalent-spelling scan
        // (a full favorites load) runs only on a miss — a favorite
        // stored under a padded/zero-padded twin spelling of this id.
        if !row.is_favorite {
            let trimmed = row.wallpaper_id.trim().to_string();
            row.is_favorite = !stored_wallpaper_favorite_ids_equivalent(conn, &trimmed)?.is_empty();
        }
    }
    Ok(row)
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
    let trimmed_key = key.trim().to_string();
    // Sanitize the stored map on merge: normalize every key to its
    // trimmed spelling (dropping trim-twins — the exact spelling wins,
    // then the shorter raw key, then lexicographic, mirroring
    // `sorted_trim_eq_ids`) and drop invalid non-scalar entries
    // (null/object/array values the live property path refuses), so a
    // merge never perpetuates a padded duplicate beside the canonical
    // key or a value shape no reader accepts. The incoming key's
    // twins all drop (the validated new value replaces them below).
    let mut props: Map<String, Value> = Map::new();
    let mut winner_rank: std::collections::HashMap<String, (bool, usize, String)> =
        std::collections::HashMap::new();
    for (existing_key, existing_value) in row.user_properties() {
        if !matches!(
            existing_value,
            Value::String(_) | Value::Bool(_) | Value::Number(_)
        ) {
            continue;
        }
        let canonical = existing_key.trim().to_string();
        if canonical.is_empty() || canonical == trimmed_key {
            continue;
        }
        let rank = (
            existing_key.trim() != existing_key.as_str(),
            existing_key.len(),
            existing_key.clone(),
        );
        match winner_rank.get(&canonical) {
            Some(incumbent) if *incumbent <= rank => {}
            _ => {
                winner_rank.insert(canonical.clone(), rank);
                props.insert(canonical, existing_value);
            }
        }
    }
    props.insert(trimmed_key, value.clone());
    let json = serde_json::to_string(&props).map_err(e)?;
    conn.execute(
        "UPDATE wallpaper_configs SET user_properties_json = ?1, updated_at = ?2 WHERE wallpaper_id = ?3",
        // The resolved stored spelling: a trim-resolved row under a
        // padded legacy spelling must be updated by its actual PK.
        params![json, now_ms(), row.wallpaper_id],
    )
    .map_err(e)?;
    Ok(props)
}

pub fn set_adjustments(
    conn: &Connection,
    wallpaper_id: &str,
    adjustments: &UniversalAdjustments,
) -> DbResult<()> {
    let row = require_wallpaper(conn, wallpaper_id)?;
    let json = serde_json::to_string(adjustments).map_err(e)?;
    conn.execute(
        "UPDATE wallpaper_configs SET adjustments_json = ?1, updated_at = ?2 WHERE wallpaper_id = ?3",
        params![json, now_ms(), row.wallpaper_id],
    )
    .map_err(e)?;
    Ok(())
}

/// Runs `write` in this call's own transaction when `conn` is in
/// autocommit, or joins the caller's transaction under a SAVEPOINT
/// otherwise (the `save_playlist` pattern): `unchecked_transaction`
/// inside a caller's transaction fails to BEGIN, so tx-aware callers
/// (a backup import wrapping a whole apply) could not compose these
/// deletes. In the joined case the savepoint makes this call's writes
/// atomic on their own — a failure rolls back to the savepoint and
/// surfaces any rollback failure — while the caller's outer
/// commit/rollback still decides the savepoint's fate. `savepoint`
/// is always one of this module's literal names, never user input.
fn write_in_tx_or_savepoint<T>(
    conn: &Connection,
    savepoint: &str,
    write: impl FnOnce(&Connection) -> DbResult<T>,
) -> DbResult<T> {
    if conn.is_autocommit() {
        let tx = conn.unchecked_transaction().map_err(e)?;
        let out = write(&tx)?;
        tx.commit().map_err(e)?;
        Ok(out)
    } else {
        conn.execute_batch(&format!("SAVEPOINT {savepoint}"))
            .map_err(e)?;
        let rollback = |conn: &Connection| -> DbResult<()> {
            conn.execute_batch(&format!("ROLLBACK TO {savepoint}; RELEASE {savepoint}"))
                .map_err(e)
        };
        match write(conn) {
            Ok(out) => {
                if let Err(release_err) = conn
                    .execute_batch(&format!("RELEASE {savepoint}"))
                    .map_err(e)
                {
                    return Err(match rollback(conn) {
                        Ok(()) => release_err,
                        Err(rollback_err) => {
                            format!(
                                "{release_err} (rollback to savepoint also failed: {rollback_err})"
                            )
                        }
                    });
                }
                Ok(out)
            }
            Err(err) => Err(match rollback(conn) {
                Ok(()) => err,
                Err(rollback_err) => {
                    format!("{err} (rollback to savepoint also failed: {rollback_err})")
                }
            }),
        }
    }
}

/// Deletes the library row (presets cascade) and every monitor assignment pointing at it.
/// All four deletes run in one transaction: a failure part-way must not leave a dangling
/// monitor assignment (or a half-deleted row the caller cannot retry).
pub fn delete_wallpaper(conn: &Connection, wallpaper_id: &str) -> DbResult<Option<WallpaperRow>> {
    // Trim the argument once, symmetrically, for EVERY delete path below
    // (presets/favorites/configs and the monitor scrub): a padded arg
    // (`" workshop:1 "`) previously matched nothing in the exact-id
    // deletes while the monitor scrub compared trimmed — deleting the
    // assignment but stranding the row. Stored rows under a padded
    // spelling of the same id are scrubbed too (per-table id scan with a
    // Rust-side trim compare, mirroring the monitor scrub).
    let target_id = wallpaper_id.trim();
    // Trim-resolve through `get_wallpaper`'s Rust-trim scan — never SQL
    // `trim()`: SQLite's `trim(x)` folds only ASCII spaces, so a row
    // padded with a tab or a non-ASCII space (which Rust `str::trim`
    // removes, and which the read paths hand back trimmed) fell through
    // the SQL fallback and the delete returned no row for a folder it
    // then deleted below.
    let row = get_wallpaper(conn, target_id)?;
    // Tx-aware (see `write_in_tx_or_savepoint`): joins a caller's
    // transaction under a savepoint instead of failing to BEGIN one.
    write_in_tx_or_savepoint(conn, "truongpaper_delete_wallpaper", |tx: &Connection| {
        for table in [
            "wallpaper_presets",
            "wallpaper_favorites",
            "wallpaper_configs",
        ] {
            let ids: Vec<String> = {
                let mut stmt = tx
                    .prepare(&format!("SELECT wallpaper_id FROM {table}"))
                    .map_err(e)?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(e)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(e)?;
                rows
            };
            for stored_id in ids
                .into_iter()
                .filter(|id| wallpaper_ids_equivalent(id, target_id))
            {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE wallpaper_id = ?1"),
                    params![stored_id],
                )
                .map_err(e)?;
            }
        }
        // Match the parsed source rather than the exact stored JSON text: an assignment stored
        // with different key order/spacing (older build, manual edit) must still be cleaned up,
        // just like `monitor_sources` readers see it. The comparison trims both
        // sides (Rust `str::trim`, Unicode): a source persisted with a padded
        // workshop id (`" workshop:1 "`) must not survive the delete just
        // because the exact id spelling differs.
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
                .filter(|(_, json)| {
                    matches!(
                        WallpaperSource::from_stored_json(json),
                        WallpaperSource::Workshop { wallpaper_id: ref id }
                            if wallpaper_ids_equivalent(id, target_id)
                    )
                })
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
        Ok(())
    })?;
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
        let row = require_wallpaper(conn, wallpaper_id)?;
        // Twin check before inserting: `row.is_favorite` is already
        // the equivalent-spelling verdict (`get_wallpaper`'s exact
        // EXISTS, falling back to the equivalent scan), so a favorite
        // stored under any twin spelling (padded, zero-padded, or the
        // config row's own) means this wallpaper is already favorited
        // — skip instead of inserting a second twin row beside it
        // (`INSERT OR IGNORE` alone dedupes only the exact spelling).
        if row.is_favorite {
            return Ok(());
        }
        conn.execute(
            "INSERT OR IGNORE INTO wallpaper_favorites (wallpaper_id, added_at) VALUES (?1, ?2)",
            params![row.wallpaper_id, now_ms()],
        )
        .map_err(e)?;
    } else {
        // Trim-equivalent across ALL spellings: delete every favorite
        // row whose stored id trims to the argument's trimmed id (a
        // favorite may be stored under the config row's padded
        // spelling, the trimmed spelling, or both as twins). Resolve
        // errors propagate — swallowing a failed scan as "nothing to
        // delete" reported success while the favorite survived.
        for stored_id in stored_wallpaper_favorite_ids_equivalent(conn, wallpaper_id.trim())? {
            conn.execute(
                "DELETE FROM wallpaper_favorites WHERE wallpaper_id = ?1",
                params![stored_id],
            )
            .map_err(e)?;
        }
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
        // The resolved stored spelling (see `get_wallpaper`): the preset
        // row must join the config row it was snapshot from.
        wallpaper_id: row.wallpaper_id.clone(),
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
pub fn apply_preset(
    conn: &Connection,
    wallpaper_id: &str,
    preset_id: &str,
    default_fit: IpcFitMode,
) -> DbResult<()> {
    // The wallpaper row must exist (a preset orphaned by a manual/corrupt
    // delete must not read as a successful apply); the UPDATE rowcount
    // below is the second line of that check.
    let row = require_wallpaper(conn, wallpaper_id)?;
    // Trim-equivalent preset lookup: both ids compare Rust-trimmed
    // (exact spellings win), so a preset stored against a padded
    // wallpaper-id twin — or addressed by a padded preset id — still
    // resolves, mirroring `resolve_stored_wallpaper_id`. The winner
    // ordering is exact preset id, then exact wallpaper id, then
    // shorter, then lexicographic.
    let preset_trimmed = preset_id.trim();
    let wallpaper_trimmed = row.wallpaper_id.trim();
    let found: Option<(String, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT preset_id, wallpaper_id, user_properties_json, adjustments_json
                 FROM wallpaper_presets",
            )
            .map_err(e)?;
        let candidates = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        candidates
            .into_iter()
            .filter(|(pid, wid, _, _)| {
                pid.trim() == preset_trimmed && wallpaper_ids_equivalent(wid, &row.wallpaper_id)
            })
            .min_by_key(|(pid, wid, _, _)| {
                (
                    usize::from(pid.as_str() != preset_trimmed),
                    usize::from(wid.as_str() != wallpaper_trimmed),
                    pid.len(),
                    pid.clone(),
                    wid.clone(),
                )
            })
            .map(|(_, _, props, adjustments)| (props, adjustments))
    };
    let (props, adjustments) =
        found.ok_or_else(|| format!("Preset '{preset_id}' not found for '{wallpaper_id}'"))?;
    // Apply the salvaged/canonical forms, not the verbatim stored blobs:
    // a preset saved from a corrupt/legacy blob (overflowing literal,
    // deep subtree, out-of-range adjustment) copied verbatim would poison
    // the live row the same way. Properties go through the same tolerant
    // per-field salvage as the live reader; adjustments through
    // `from_stored_json` (+ sanitize), with a missing/invalid preset fit
    // falling back to the wallpaper's current fit rather than a global
    // default the preset never named.
    let clean_props: Map<String, Value> = match crate::models::tolerant_json_value(&props) {
        Some(Value::Object(props)) => props,
        Some(_) => {
            tracing::warn!(
                wallpaper_id = %wallpaper_id,
                preset_id = %preset_id,
                "stored preset properties are not an object; applying an empty set"
            );
            Map::new()
        }
        None => {
            tracing::warn!(
                wallpaper_id = %wallpaper_id,
                preset_id = %preset_id,
                "stored preset properties do not parse; applying an empty set"
            );
            Map::new()
        }
    };
    // The tolerant salvage above keeps any JSON value (objects, arrays,
    // nulls, overflowing numbers, overlong strings/keys) — copying that
    // verbatim into the live row would store properties the live
    // `set_user_property` path refuses. Filter through the same
    // `validate_property_update` rules (scalar string/number/bool,
    // 1–128-char trimmed key, bounded string/number), storing trimmed
    // keys, exactly like the backup import cleaning.
    let mut filtered_props: Map<String, Value> = Map::new();
    // Trimmed-key winner ranking (mirroring `set_user_property`'s
    // merge): when several stored keys trim to one canonical key,
    // the exact spelling wins, then the shorter raw key, then
    // lexicographic — never whichever the map happened to iterate
    // last.
    let mut winner_rank: std::collections::HashMap<String, (bool, usize, String)> =
        std::collections::HashMap::new();
    let mut dropped_preset_properties = 0usize;
    for (key, value) in clean_props {
        if crate::models::validate_property_update(&key, &value).is_err() {
            dropped_preset_properties += 1;
            continue;
        }
        let canonical = key.trim().to_string();
        let rank = (key.trim() != key.as_str(), key.len(), key.clone());
        match winner_rank.get(&canonical) {
            Some(incumbent) if *incumbent <= rank => {}
            _ => {
                winner_rank.insert(canonical.clone(), rank);
                filtered_props.insert(canonical, value);
            }
        }
    }
    if dropped_preset_properties > 0 {
        tracing::warn!(
            wallpaper_id = %wallpaper_id,
            preset_id = %preset_id,
            dropped = dropped_preset_properties,
            "dropped stored preset properties that fail live property validation"
        );
    }
    let clean_props = filtered_props;
    let props = serde_json::to_string(&clean_props).map_err(e)?;
    // Fallback fit for a preset adjustment blob with no/invalid fitMode:
    // the caller's effective settings default (threaded from the command
    // layer reading `default_fit_mode`), not a hardcoded `Fill` that
    // would silently override the user's configured default.
    let current_fit = row.adjustments(default_fit).fit_mode;
    let clean_adjustments =
        UniversalAdjustments::from_stored_json(&adjustments, current_fit).sanitized();
    let adjustments = serde_json::to_string(&clean_adjustments).map_err(e)?;
    let updated = conn
        .execute(
            "UPDATE wallpaper_configs
             SET user_properties_json = ?1, adjustments_json = ?2, updated_at = ?3
             WHERE wallpaper_id = ?4",
            params![props, adjustments, now_ms(), row.wallpaper_id],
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

/// Stored playlist ids that are trim-equivalent to `trimmed` (already
/// trimmed by the caller), exact spelling first. Read-sanitizing returns
/// the trimmed id (`playlist_from_row`), so every primary-key operation
/// must resolve through this canonical-equivalent scan instead of an
/// exact `playlist_id = ?` — a legacy padded row (`'  pl-1  '`) otherwise
/// stayed invisible to get/save/delete while the editor showed its
/// trimmed id.
///
/// The scan loads candidate ids and filter-matches them in Rust
/// (`str::trim`, full Unicode whitespace) instead of SQL `trim(x, chars)`:
/// SQLite's `trim` only folds the ASCII set it is handed, so a row padded
/// with a non-ASCII space (U+00A0, U+2003, …) — which the Rust
/// read-sanitizer trims away — stayed invisible to every SQL-trim path
/// while the editor showed its trimmed id. Ordering prefers the exact
/// stored spelling when both an exact and a padded row exist, then the
/// shorter, then lexicographic (mirroring the old SQL ordering).
fn resolve_playlist_pk_rows(conn: &Connection, trimmed: &str) -> DbResult<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT playlist_id FROM playlists")
        .map_err(e)?;
    let ids = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(sorted_trim_eq_ids(ids, trimmed))
}

/// Stored `playlist_positions.playlist_id` spellings trim-equivalent to
/// `trimmed` (same Rust-trim scan as [`resolve_playlist_pk_rows`], over the
/// positions table): position rows keyed by a padded spelling must migrate
/// or delete with their playlist exactly like the playlist row itself.
fn resolve_playlist_position_ids(conn: &Connection, trimmed: &str) -> DbResult<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT DISTINCT playlist_id FROM playlist_positions")
        .map_err(e)?;
    let ids = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    Ok(sorted_trim_eq_ids(ids, trimmed))
}

/// Filters `ids` to those Rust-trim-equivalent to `trimmed` and orders them
/// exact-spelling first, then by length, then lexicographically.
fn sorted_trim_eq_ids(mut ids: Vec<String>, trimmed: &str) -> Vec<String> {
    ids.retain(|id| id.trim() == trimmed);
    ids.sort_by(|a, b| {
        let exact = |id: &String| if id == trimmed { 0 } else { 1 };
        exact(a)
            .cmp(&exact(b))
            .then_with(|| a.len().cmp(&b.len()))
            .then_with(|| a.cmp(b))
    });
    ids.dedup();
    ids
}

/// [`resolve_playlist_pk_rows`] under its historical name.
fn stored_playlist_ids_trim_eq(conn: &Connection, trimmed: &str) -> DbResult<Vec<String>> {
    resolve_playlist_pk_rows(conn, trimmed)
}

/// The stored spelling `playlist_id` resolves to (trimmed input,
/// trim-equivalent stored row), or `None` — see
/// [`stored_playlist_ids_trim_eq`].
fn resolve_stored_playlist_id(conn: &Connection, playlist_id: &str) -> DbResult<Option<String>> {
    Ok(stored_playlist_ids_trim_eq(conn, playlist_id.trim())?
        .into_iter()
        .next())
}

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
    // Read-sanitize the id/name exactly like `save_playlist` (trim; name
    // capped at the save bound with an "Untitled" fallback for a blank
    // stored name) so a row handed to the editor is always one a re-save
    // accepts unchanged — verbatim padded/overlong/blank values broke
    // that invariant (the re-save either rejected the row or silently
    // persisted different values than the ones shown).
    let playlist_id = playlist_id.trim().to_string();
    let name: String = {
        let capped: String = name.trim().chars().take(MAX_PLAYLIST_NAME_CHARS).collect();
        if capped.is_empty() {
            "Untitled".to_string()
        } else {
            capped
        }
    };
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
    // Dedupe trim-equivalent rows (`" foo "` legacy row + `"foo"` row are
    // ONE playlist once `playlist_from_row` trims): keep one canonical
    // winner per trimmed id instead of listing the same playlist twice
    // under its trimmed id. The winner ordering is exactly
    // `sorted_trim_eq_ids`'s — exact spelling first, then byte length,
    // then lexicographic — so the row the listing shows is the row a
    // trim-resolving lookup (`get_playlist`) picks (the previous
    // char-count-then-query-order rule could pick a different twin).
    let mut winner_by_trimmed: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (idx, (raw_id, _, _, _, _, _)) in rows.iter().enumerate() {
        let trimmed = raw_id.trim();
        let challenger_wins = match winner_by_trimmed.get(trimmed) {
            None => true,
            Some(&incumbent_idx) => {
                let incumbent_raw = &rows[incumbent_idx].0;
                let rank =
                    |id: &String| (usize::from(id.trim() != id.as_str()), id.len(), id.clone());
                rank(raw_id) < rank(incumbent_raw)
            }
        };
        if challenger_wins {
            winner_by_trimmed.insert(trimmed.to_string(), idx);
        }
    }
    let mut winner_indices: Vec<usize> = winner_by_trimmed.into_values().collect();
    winner_indices.sort_unstable();
    let mut playlists: Vec<Playlist> = winner_indices
        .into_iter()
        .map(|idx| {
            let (playlist_id, name, mode, interval, items, transition) = rows[idx].clone();
            playlist_from_row(playlist_id, name, mode, interval, items, transition)
        })
        .collect();
    // Order by the *displayed* name — the trimmed name `playlist_from_row`
    // survived with, blank names shown as "Untitled" — not the raw stored
    // spelling the SQL `ORDER BY` saw (a padded `"  apple"` stored name
    // sorted before `"banana"` raw but displays after it trimmed; a blank
    // name sorted first raw but displays under "Untitled"). ASCII
    // case-folded to mirror the SQL `NOCASE` collation, playlist id as
    // the tiebreak.
    playlists.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.playlist_id.cmp(&b.playlist_id))
    });
    Ok(playlists)
}

/// The one playlist `playlist_id` names, by primary-key lookup: hot paths
/// (transition/rotation resolution, playlist-delete rechecks) run under the
/// global DB lock and must not load + parse every playlist's `items_json`
/// just to find one row. Only the matching row is read and sanitized
/// (via [`playlist_from_row`], exactly as [`list_playlists`] does).
pub fn get_playlist(conn: &Connection, playlist_id: &str) -> DbResult<Option<Playlist>> {
    // Canonical-equivalent resolution (see `stored_playlist_ids_trim_eq`):
    // the input is trimmed and matched against trim-equivalent stored
    // ids, exact spelling winning — an exact-PK lookup missed legacy
    // padded rows the read-sanitized listing hands back trimmed.
    let Some(stored_id) = resolve_stored_playlist_id(conn, playlist_id)? else {
        return Ok(None);
    };
    let row = conn
        .query_row(
            "SELECT playlist_id, name, mode, interval_seconds, items_json, transition_json
             FROM playlists WHERE playlist_id = ?1",
            params![stored_id],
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
    // Canonical-equivalent migration together with the upsert: a legacy
    // padded row for this (trimmed) id must be folded into the trimmed
    // row instead of surviving as a duplicate the upsert's exact-PK
    // conflict never touches. Positions pointing at a padded spelling
    // migrate to the trimmed id with it. In autocommit the batch runs in
    // its own transaction; inside a caller's transaction (backup import)
    // it joins that transaction instead of failing to BEGIN again inside
    // one — the caller's commit/rollback still decides atomicity.
    let items_json = serde_json::to_string(&playlist.items).map_err(e)?;
    let write = |conn: &Connection| -> DbResult<()> {
        for stored_id in stored_playlist_ids_trim_eq(conn, &playlist.playlist_id)? {
            if stored_id != playlist.playlist_id {
                conn.execute(
                    "DELETE FROM playlists WHERE playlist_id = ?1",
                    params![stored_id],
                )
                .map_err(e)?;
            }
        }
        for stored_id in resolve_playlist_position_ids(conn, &playlist.playlist_id)? {
            conn.execute(
                "UPDATE playlist_positions
                 SET playlist_id = ?1
                 WHERE playlist_id = ?2",
                params![playlist.playlist_id, stored_id],
            )
            .map_err(e)?;
        }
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
                items_json,
                now_ms(),
                transition_json,
            ],
        )
        .map_err(e)?;
        Ok(())
    };
    if conn.is_autocommit() {
        let tx = conn.unchecked_transaction().map_err(e)?;
        write(&tx)?;
        tx.commit().map_err(e)?;
    } else {
        // Joined transaction: wrap this call's writes in a SAVEPOINT so a
        // failure part-way (padded-row delete landed, upsert then failed)
        // rolls back to the savepoint instead of leaving partial writes
        // for the caller's transaction to commit. The caller's outer
        // commit/rollback still decides the savepoint's own fate.
        conn.execute_batch("SAVEPOINT truongpaper_save_playlist")
            .map_err(e)?;
        // Roll back to (and release) the savepoint, surfacing a rollback
        // failure instead of discarding it: a swallowed rollback error
        // left this call's partial writes in the caller's transaction
        // to be committed as if the save had succeeded.
        let rollback_savepoint = |conn: &Connection| -> DbResult<()> {
            conn.execute_batch(
                "ROLLBACK TO truongpaper_save_playlist; RELEASE truongpaper_save_playlist",
            )
            .map_err(e)
        };
        match write(conn) {
            Ok(()) => {
                if let Err(release_err) = conn
                    .execute_batch("RELEASE truongpaper_save_playlist")
                    .map_err(e)
                {
                    // RELEASE failed: the savepoint is still open with
                    // this call's writes inside the caller's transaction.
                    // Roll back to it so no partial save is committed,
                    // and surface the rollback error if that also fails.
                    return Err(match rollback_savepoint(conn) {
                        Ok(()) => release_err,
                        Err(rollback_err) => format!(
                            "{release_err} (rollback to savepoint also failed: {rollback_err})"
                        ),
                    });
                }
            }
            Err(err) => {
                return Err(match rollback_savepoint(conn) {
                    Ok(()) => err,
                    Err(rollback_err) => {
                        format!("{err} (rollback to savepoint also failed: {rollback_err})")
                    }
                });
            }
        }
    }
    Ok(playlist)
}

/// Removes a wallpaper from every playlist that contains it (used when the wallpaper is deleted
/// from the library, so rotations never land on a missing item). Playlists left empty are deleted
/// and their monitors fall back to the Photo API. Returns the ids of playlists that changed.
pub fn scrub_wallpaper_from_playlists(
    conn: &Connection,
    wallpaper_id: &str,
) -> DbResult<Vec<String>> {
    // Trimmed once: playlist items are read-sanitized to trimmed ids, so
    // a padded argument (`" workshop:1 "`) must compare trimmed or the
    // scrub misses every playlist the rotation would still land on.
    // Equivalence is the full wallpaper-id equivalence (trim *and*
    // canonical numeric workshop form), so a zero-padded item spelling
    // (`workshop:001`) scrubs too, at both sites below.
    let target_id = wallpaper_id.trim();
    let changed: Vec<Playlist> = list_playlists(conn)?
        .into_iter()
        .filter(|p| {
            p.items.iter().any(|item| {
                matches!(
                    item,
                    crate::models::PlaylistItem::Workshop { wallpaper_id: id }
                    if wallpaper_ids_equivalent(id, target_id)
                )
            })
        })
        .collect();
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let sources = monitor_sources(conn)?;
    // Tx-aware (see `write_in_tx_or_savepoint`): joins a caller's
    // transaction under a savepoint instead of failing to BEGIN one.
    write_in_tx_or_savepoint(conn, "truongpaper_scrub_playlists", |tx: &Connection| {
        let mut changed_ids = Vec::new();
        for mut playlist in changed {
            playlist.items.retain(|item| {
                !matches!(
                    item,
                    crate::models::PlaylistItem::Workshop { wallpaper_id: id }
                    if wallpaper_ids_equivalent(id, target_id)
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
                // Trim-equivalent matching throughout (see
                // `stored_playlist_ids_trim_eq`): `playlist.playlist_id` is
                // the read-sanitized trimmed id, while the stored row,
                // positions, and monitor sources may carry padded spellings.
                for (monitor_id, source) in &sources {
                    if matches!(
                        source,
                        WallpaperSource::Playlist { playlist_id: id }
                        if id.trim() == playlist.playlist_id
                    ) {
                        set_monitor_source(tx, monitor_id, &WallpaperSource::PhotoApi)?;
                    }
                }
                for stored_id in resolve_playlist_position_ids(tx, &playlist.playlist_id)? {
                    tx.execute(
                        "DELETE FROM playlist_positions WHERE playlist_id = ?1",
                        params![stored_id],
                    )
                    .map_err(e)?;
                }
                for stored_id in resolve_playlist_pk_rows(tx, &playlist.playlist_id)? {
                    tx.execute(
                        "DELETE FROM playlists WHERE playlist_id = ?1",
                        params![stored_id],
                    )
                    .map_err(e)?;
                }
            } else {
                let items_json = serde_json::to_string(&playlist.items).map_err(e)?;
                for stored_id in resolve_playlist_pk_rows(tx, &playlist.playlist_id)? {
                    tx.execute(
                        "UPDATE playlists SET items_json = ?1, updated_at = ?2
                             WHERE playlist_id = ?3",
                        params![items_json, now_ms(), stored_id],
                    )
                    .map_err(e)?;
                }
            }
        }
        Ok(changed_ids)
    })
}

/// Deletes a playlist. Monitors using it fall back to the Photo API (their persisted source is
/// rewritten); returns their ids so the caller can refresh what they show.
pub fn delete_playlist(conn: &Connection, playlist_id: &str) -> DbResult<Vec<String>> {
    // Canonical-equivalent: trim the input and match padded stored
    // spellings in monitor sources, positions, and the row itself (see
    // `stored_playlist_ids_trim_eq`).
    let playlist_id = playlist_id.trim();
    let affected: Vec<String> = monitor_sources(conn)?
        .into_iter()
        .filter(|(_, src)| {
            matches!(
                src,
                WallpaperSource::Playlist { playlist_id: id } if id.trim() == playlist_id
            )
        })
        .map(|(id, _)| id)
        .collect();
    // Rewires + deletes commit together: a mid-loop failure must not leave some monitors
    // persisted as PhotoApi while the playlist still exists. Tx-aware
    // (see `write_in_tx_or_savepoint`): joins a caller's transaction
    // under a savepoint instead of failing to BEGIN one.
    write_in_tx_or_savepoint(conn, "truongpaper_delete_playlist", |tx: &Connection| {
        for id in &affected {
            set_monitor_source(tx, id, &WallpaperSource::PhotoApi)?;
        }
        for stored_id in resolve_playlist_position_ids(tx, playlist_id)? {
            tx.execute(
                "DELETE FROM playlist_positions WHERE playlist_id = ?1",
                params![stored_id],
            )
            .map_err(e)?;
        }
        for stored_id in resolve_playlist_pk_rows(tx, playlist_id)? {
            tx.execute(
                "DELETE FROM playlists WHERE playlist_id = ?1",
                params![stored_id],
            )
            .map_err(e)?;
        }
        Ok(affected)
    })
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
        // Canonical trimmed id, matching the read-sanitized playlist id
        // callers compare positions against (see
        // `stored_playlist_ids_trim_eq`).
        .map(|(m, p, i)| (m, (p.trim().to_string(), i.max(0) as usize)))
        .collect())
}

pub fn save_playlist_position(
    conn: &Connection,
    monitor_id: &str,
    playlist_id: &str,
    index: usize,
) -> DbResult<()> {
    let playlist_id = playlist_id.trim();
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

/// The canonical (trimmed) form of a monitor source: playlist and workshop
/// ids persisted verbatim with padding (`" pl-1 "`) are unmatchable by the
/// trimmed lookups the scheduler/editor use, so both the read
/// ([`monitor_sources`]) and the write ([`set_monitor_source`]) paths in
/// this layer trim the id fields.
fn canonical_wallpaper_source(source: &WallpaperSource) -> WallpaperSource {
    match source {
        WallpaperSource::Workshop { wallpaper_id } => WallpaperSource::Workshop {
            wallpaper_id: wallpaper_id.trim().to_string(),
        },
        WallpaperSource::Playlist { playlist_id } => WallpaperSource::Playlist {
            playlist_id: playlist_id.trim().to_string(),
        },
        WallpaperSource::PhotoApi | WallpaperSource::None => source.clone(),
    }
}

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
        .map(|(id, json)| {
            (
                id,
                canonical_wallpaper_source(&WallpaperSource::from_stored_json(&json)),
            )
        })
        .collect())
}

/// Sets a monitor's source. Photo sources keep the current photo id; other sources clear it so
/// the photo becomes evictable.
pub fn set_monitor_source(
    conn: &Connection,
    monitor_id: &str,
    source: &WallpaperSource,
) -> DbResult<()> {
    let source = canonical_wallpaper_source(source);
    let json = serde_json::to_string(&source).map_err(e)?;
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

    #[test]
    fn dir_identity_ignores_length_and_mtime() {
        // A directory's len/mtime move as entries change inside it:
        // dir identity compares only the stable object identity, so
        // differing len/mtime still match — while a file identity
        // with the same differences (or a dir/file mix) does not.
        let now = std::time::SystemTime::now();
        let later = now + std::time::Duration::from_secs(60);
        let mut dir_a = ProjectFileIdentity {
            len: 4096,
            modified: Some(now),
            is_dir: true,
            #[cfg(unix)]
            dev_ino: (1, 2),
            #[cfg(windows)]
            vol_idx: Some((7, 42)),
            #[cfg(windows)]
            creation: Some(100),
        };
        #[allow(unused_mut)]
        let mut dir_b = dir_a.clone();
        dir_b.len = 8192;
        dir_b.modified = Some(later);
        assert!(same_project_file_identity(&dir_a, &dir_b));
        // File sides keep the len/mtime comparison.
        dir_a.is_dir = false;
        dir_b.is_dir = false;
        assert!(!same_project_file_identity(&dir_a, &dir_b));
        // Dir vs file never proves the same object.
        dir_b.is_dir = true;
        assert!(!same_project_file_identity(&dir_a, &dir_b));
    }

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
    fn set_user_property_merge_cleans_trim_twins_and_invalid_values() {
        let conn = test_db();
        let dir = TempDir::new("merge");
        upsert_discovered(&conn, &discovered("9", &dir.0)).unwrap();
        // Seed a messy stored map directly: padded twins of `speed`
        // (exact spelling present), a padded-only twin of `volume`
        // (shorter raw key wins), invalid non-scalar values, and a
        // twin of the incoming key.
        conn.execute(
            "UPDATE wallpaper_configs SET user_properties_json = ?1 WHERE wallpaper_id = 'workshop:9'",
            rusqlite::params![
                r#"{"speed":1,"  speed  ":99," speed":88,"  volume  ":0.7," volume":0.5,"nested":{"a":1},"arr":[1],"nothing":null," color ":5}"#
            ],
        )
        .unwrap();
        let merged = set_user_property(&conn, "workshop:9", " color ", &json!("red")).unwrap();
        // Exact `speed` spelling wins over its padded twins; the
        // shorter raw key wins `volume`; non-scalars drop; the
        // incoming trimmed key replaces its stored twin.
        assert_eq!(merged.get("speed"), Some(&json!(1)));
        assert_eq!(merged.get("volume"), Some(&json!(0.5)));
        assert_eq!(merged.get("color"), Some(&json!("red")));
        assert!(!merged.contains_key("nested"), "{merged:?}");
        assert!(!merged.contains_key("arr"), "{merged:?}");
        assert!(!merged.contains_key("nothing"), "{merged:?}");
        assert_eq!(merged.len(), 3, "{merged:?}");
        // Persisted form matches the returned merge.
        let stored = get_wallpaper(&conn, "workshop:9")
            .unwrap()
            .unwrap()
            .user_properties();
        assert_eq!(stored, merged);
    }

    #[test]
    fn discovered_title_is_trimmed_capped_and_falls_back_to_folder() {
        let conn = test_db();
        let dir = TempDir::new("title");
        let mut w = discovered("t1", &dir.0);
        w.title = "  Padded Title  ".into();
        upsert_discovered(&conn, &w).unwrap();
        assert_eq!(
            get_wallpaper(&conn, "workshop:t1").unwrap().unwrap().title,
            "Padded Title"
        );
        // Blank title falls back to the install folder name (the
        // scanner's fallback), capped at the playlist-name bound.
        let mut blank = discovered("t2", &dir.0);
        blank.title = "   ".into();
        upsert_discovered(&conn, &blank).unwrap();
        let fallback = get_wallpaper(&conn, "workshop:t2").unwrap().unwrap().title;
        assert!(!fallback.is_empty() && fallback.chars().count() <= 128);
        let mut long = discovered("t3", &dir.0);
        long.title = "x".repeat(500);
        upsert_discovered(&conn, &long).unwrap();
        assert_eq!(
            get_wallpaper(&conn, "workshop:t3")
                .unwrap()
                .unwrap()
                .title
                .chars()
                .count(),
            128
        );
    }

    #[test]
    fn playlist_read_sanitizes_name_and_id_like_save() {
        let conn = test_db();
        conn.execute(
            "INSERT INTO playlists (playlist_id, name, mode, interval_seconds, items_json, updated_at, transition_json)
             VALUES (?1, ?2, 'mixed', 60, '[{\"kind\":\"photo_api_draw\"}]', 1, '')",
            params!["  padded-id  ", format!("  {}  ", "n".repeat(200))],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO playlists (playlist_id, name, mode, interval_seconds, items_json, updated_at, transition_json)
             VALUES ('blank-name', '   ', 'mixed', 60, '[{\"kind\":\"photo_api_draw\"}]', 1, '')",
            [],
        )
        .unwrap();
        let all = list_playlists(&conn).unwrap();
        let padded = all.iter().find(|p| p.playlist_id == "padded-id").unwrap();
        assert_eq!(padded.name.chars().count(), 128);
        let blank = all.iter().find(|p| p.playlist_id == "blank-name").unwrap();
        assert_eq!(blank.name, "Untitled");
        // Both rows re-save cleanly now (the read values are save-valid).
        for p in [&padded, &blank] {
            let mut again = (*p).clone();
            again.items = vec![PlaylistItem::PhotoApiDraw];
            save_playlist(&conn, again).unwrap();
        }
    }

    #[test]
    fn padded_playlist_id_resolves_trim_equivalent_in_get_save_delete() {
        let conn = test_db();
        conn.execute(
            "INSERT INTO playlists (playlist_id, name, mode, interval_seconds, items_json, updated_at, transition_json)
             VALUES ('  pad-id  ', 'Padded', 'mixed', 60, '[{\"kind\":\"photo_api_draw\"}]', 1, '')",
            [],
        )
        .unwrap();
        save_playlist_position(&conn, "M1", "  pad-id  ", 0).unwrap();
        // Trimmed and padded lookups both resolve the padded stored row.
        for probe in ["pad-id", "  pad-id "] {
            let got = get_playlist(&conn, probe).unwrap().unwrap();
            assert_eq!(got.playlist_id, "pad-id");
        }
        // Saving the read-sanitized (trimmed) playlist migrates the
        // padded row instead of duplicating it.
        let mut again = get_playlist(&conn, "pad-id").unwrap().unwrap();
        again.name = "Renamed".into();
        save_playlist(&conn, again).unwrap();
        let all = list_playlists(&conn).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].playlist_id, "pad-id");
        assert_eq!(all[0].name, "Renamed");
        assert_eq!(
            load_playlist_positions(&conn).unwrap()["M1"].0,
            "pad-id",
            "position migrated to the trimmed id"
        );
        // Delete by a padded spelling removes the row and its position.
        delete_playlist(&conn, " pad-id ").unwrap();
        assert!(list_playlists(&conn).unwrap().is_empty());
        assert!(load_playlist_positions(&conn).unwrap().is_empty());
    }

    #[test]
    fn apply_preset_salvages_corrupt_blobs_instead_of_copying_verbatim() {
        let conn = test_db();
        let dir = TempDir::new("preset-salvage");
        upsert_discovered(&conn, &discovered("8", &dir.0)).unwrap();
        conn.execute(
            "INSERT INTO wallpaper_presets
                 (preset_id, wallpaper_id, preset_name, user_properties_json, adjustments_json, created_at)
             VALUES ('p-bad', 'workshop:8', 'Bad', ?1, ?2, 1)",
            [
                r#"{"color":"1 0 0","speed":1e999}"#.to_string(),
                r#"{"volume":9.0,"zoom":-5.0,"fitMode":"nonsense"}"#.to_string(),
            ],
        )
        .unwrap();
        apply_preset(&conn, "workshop:8", "p-bad", IpcFitMode::Fill).unwrap();
        let row = get_wallpaper(&conn, "workshop:8").unwrap().unwrap();
        // Stored live row is the canonical salvaged form, not the corrupt
        // verbatim blobs.
        assert!(row.user_properties_json.contains("\"color\""));
        let props: Value = serde_json::from_str(&row.user_properties_json).unwrap();
        assert!(props.is_object());
        let adj: Value = serde_json::from_str(&row.adjustments_json).unwrap();
        assert_eq!(adj["volume"], json!(1.0), "volume clamped into range");
        assert_eq!(adj["zoom"], json!(0.5), "zoom clamped into range");
    }

    #[cfg(unix)]
    #[test]
    fn project_json_symlink_is_refused() {
        let dir = TempDir::new("projsymlink");
        let outside = TempDir::new("projsymlink-out");
        std::fs::write(outside.0.join("project.json"), "{\"title\":\"evil\"}").unwrap();
        std::os::unix::fs::symlink(outside.0.join("project.json"), dir.0.join("project.json"))
            .unwrap();
        assert!(read_project_json(&dir.0).is_none());
        // A plain regular file still reads.
        std::fs::remove_file(dir.0.join("project.json")).unwrap();
        std::fs::write(dir.0.join("project.json"), "{\"title\":\"ok\"}").unwrap();
        assert_eq!(
            read_project_json(&dir.0).unwrap()["title"],
            serde_json::json!("ok")
        );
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
        apply_preset(&conn, "workshop:7", &preset.preset_id, IpcFitMode::Fill).unwrap();
        let row = get_wallpaper(&conn, "workshop:7").unwrap().unwrap();
        assert_eq!(row.user_properties()["color"], json!("1 0 0"));
        assert!(apply_preset(&conn, "workshop:7", "nope", IpcFitMode::Fill).is_err());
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
        assert!(apply_preset(&conn, "workshop:gone", "preset-x", IpcFitMode::Fill).is_err());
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
    fn unicode_padded_playlist_row_resolves_by_rust_trim() {
        // SQLite `trim(x, chars)` only folds ASCII whitespace; a row padded
        // with U+2003/U+00A0 must still resolve (get + delete) through the
        // Rust-trim scan, because the read-sanitizer trims with `str::trim`.
        let conn = test_db();
        let padded = "\u{2003}\u{00a0}pl-uni\u{2003}";
        conn.execute(
            "INSERT INTO playlist_positions (monitor_id, playlist_id, item_index, updated_at)
             VALUES ('M1', ?1, 0, 1)",
            [padded],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO playlists (playlist_id, name, mode, interval_seconds, items_json, updated_at, transition_json)
             VALUES (?1, 'Uni', 'mixed', 60, '[]', 1, '')",
            [padded],
        )
        .unwrap();
        let got = get_playlist(&conn, "pl-uni").unwrap();
        assert_eq!(got.map(|p| p.playlist_id), Some("pl-uni".to_string()));
        delete_playlist(&conn, "pl-uni").unwrap();
        assert!(get_playlist(&conn, "pl-uni").unwrap().is_none());
        let positions = load_playlist_positions(&conn).unwrap();
        assert!(positions.is_empty(), "padded position row deleted with it");
    }

    #[test]
    fn monitor_source_ids_trimmed_on_read_and_write() {
        let conn = test_db();
        set_monitor_source(
            &conn,
            "M1",
            &WallpaperSource::Workshop {
                wallpaper_id: "  workshop:1  ".into(),
            },
        )
        .unwrap();
        assert_eq!(
            monitor_sources(&conn).unwrap()["M1"],
            WallpaperSource::Workshop {
                wallpaper_id: "workshop:1".into()
            }
        );
        // A verbatim padded legacy row reads back trimmed too.
        conn.execute(
            "UPDATE monitor_assignments SET source_json = ?1 WHERE monitor_id = 'M1'",
            [r#"{"kind":"playlist","playlistId":"  pl-1 "}"#],
        )
        .unwrap();
        assert_eq!(
            monitor_sources(&conn).unwrap()["M1"],
            WallpaperSource::Playlist {
                playlist_id: "pl-1".into()
            }
        );
    }

    #[test]
    fn delete_wallpaper_matches_padded_assignment_source_id() {
        let conn = test_db();
        add_row(&conn, "workshop:1");
        conn.execute(
            "INSERT INTO monitor_assignments (monitor_id, source_json, updated_at)
             VALUES ('A', ?1, 1)",
            [r#"{"kind":"workshop","wallpaperId":"  workshop:1 "}"#],
        )
        .unwrap();
        delete_wallpaper(&conn, "workshop:1").unwrap();
        assert!(
            !monitor_sources(&conn).unwrap().contains_key("A"),
            "padded-id assignment must be cleaned up with the wallpaper"
        );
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

    #[test]
    fn zero_padded_workshop_rows_converge_and_favorite_twin_is_not_duplicated() {
        let conn = test_db();
        // A zero-padded legacy row is the same wallpaper as its
        // canonical numeric id: reads resolve to it, and a different
        // numeric id never does.
        add_row(&conn, "workshop:001");
        let row = get_wallpaper(&conn, "workshop:1").unwrap().unwrap();
        assert_eq!(row.wallpaper_id, "workshop:001");
        assert!(get_wallpaper(&conn, "workshop:2").unwrap().is_none());
        assert!(get_wallpaper(&conn, "workshop:0010").unwrap().is_none());
        // A favorite stored under the canonical spelling counts for
        // the padded row, and re-favoriting inserts no twin.
        conn.execute(
            "INSERT INTO wallpaper_favorites (wallpaper_id, added_at) VALUES ('workshop:1', 1)",
            [],
        )
        .unwrap();
        assert!(
            get_wallpaper(&conn, "workshop:001")
                .unwrap()
                .unwrap()
                .is_favorite
        );
        set_wallpaper_favorite(&conn, "workshop:001", true).unwrap();
        assert_eq!(list_wallpaper_favorites(&conn).unwrap(), vec!["workshop:1"]);
        // Unfavoriting by the canonical spelling removes the twin too.
        set_wallpaper_favorite(&conn, "workshop:1", false).unwrap();
        assert!(list_wallpaper_favorites(&conn).unwrap().is_empty());
    }

    #[test]
    fn apply_preset_drops_properties_that_fail_live_validation() {
        let conn = test_db();
        add_row(&conn, "workshop:1");
        conn.execute(
            "INSERT INTO wallpaper_presets
                 (preset_id, wallpaper_id, preset_name, user_properties_json, adjustments_json, created_at)
             VALUES ('p1', 'workshop:1', 'P', ?1, '{}', 1)",
            rusqlite::params![
                r#"{"speed":2,"nested":{"a":1},"arr":[1],"nothing":null,"":5,"long":"ok"}"#
            ],
        )
        .unwrap();
        apply_preset(&conn, "workshop:1", "p1", IpcFitMode::Fill).unwrap();
        let props = get_wallpaper(&conn, "workshop:1")
            .unwrap()
            .unwrap()
            .user_properties();
        assert_eq!(props.get("speed"), Some(&json!(2)));
        assert_eq!(props.get("long"), Some(&json!("ok")));
        assert!(!props.contains_key("nested"), "{props:?}");
        assert!(!props.contains_key("arr"), "{props:?}");
        assert!(!props.contains_key("nothing"), "{props:?}");
        assert!(!props.contains_key(""), "{props:?}");
    }

    #[test]
    fn apply_preset_trimmed_key_winner_is_exact_then_shorter() {
        let conn = test_db();
        add_row(&conn, "workshop:1");
        conn.execute(
            "INSERT INTO wallpaper_presets
                 (preset_id, wallpaper_id, preset_name, user_properties_json, adjustments_json, created_at)
             VALUES ('p1', 'workshop:1', 'P', ?1, '{}', 1)",
            rusqlite::params![
                r#"{"  speed  ":99,"speed":1," volume":0.9,"volume":0.5,"  volume ":0.7}"#
            ],
        )
        .unwrap();
        apply_preset(&conn, "workshop:1", "p1", IpcFitMode::Fill).unwrap();
        let props = get_wallpaper(&conn, "workshop:1")
            .unwrap()
            .unwrap()
            .user_properties();
        // Exact spelling wins `speed`; exact `volume` beats both
        // padded twins, whose shorter raw key would otherwise win.
        assert_eq!(props.get("speed"), Some(&json!(1)), "{props:?}");
        assert_eq!(props.get("volume"), Some(&json!(0.5)), "{props:?}");
        assert_eq!(props.len(), 2, "{props:?}");
    }

    #[test]
    fn trim_twins_upsert_list_favorite_and_preset_resolve() {
        let conn = test_db();
        let dir = TempDir::new("twins");
        // Legacy padded row: the discovered (trimmed) refresh must
        // update THIS row in place, preserving user properties.
        add_row(&conn, " workshop:1 ");
        set_user_property(&conn, "workshop:1", "speed", &json!(2)).unwrap();
        upsert_discovered(&conn, &discovered("1", &dir.0)).unwrap();
        let rows = list_wallpapers(&conn).unwrap();
        assert_eq!(rows.len(), 1, "no trimmed twin inserted: {rows:?}");
        assert_eq!(rows[0].wallpaper_id, " workshop:1 ");
        assert_eq!(rows[0].title, "Title 1");
        assert_eq!(rows[0].user_properties()["speed"], json!(2));
        // A second exact-spelled twin dedupes in the listing, exact
        // spelling winning (the `get_wallpaper` winner).
        add_row(&conn, "workshop:1");
        let rows = list_wallpapers(&conn).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].wallpaper_id, "workshop:1");
        // A favorite stored under the padded spelling counts for the
        // exact row, and clearing by any spelling removes every twin.
        conn.execute(
            "INSERT INTO wallpaper_favorites (wallpaper_id, added_at) VALUES (' workshop:1 ', 1)",
            [],
        )
        .unwrap();
        assert!(
            get_wallpaper(&conn, "workshop:1")
                .unwrap()
                .unwrap()
                .is_favorite
        );
        assert!(list_wallpapers(&conn).unwrap()[0].is_favorite);
        set_wallpaper_favorite(&conn, "  workshop:1 ", false).unwrap();
        assert!(list_wallpaper_favorites(&conn).unwrap().is_empty());
        assert!(
            !get_wallpaper(&conn, "workshop:1")
                .unwrap()
                .unwrap()
                .is_favorite
        );
        // Preset lookup trims both ids.
        conn.execute(
            "INSERT INTO wallpaper_presets
                 (preset_id, wallpaper_id, preset_name, user_properties_json, adjustments_json, created_at)
             VALUES (' p1 ', ' workshop:1 ', 'P', ?1, ?2, 1)",
            rusqlite::params![r#"{"speed":3}"#, "{}"],
        )
        .unwrap();
        apply_preset(&conn, "workshop:1", "p1", IpcFitMode::Fill).unwrap();
        assert_eq!(
            get_wallpaper(&conn, "workshop:1")
                .unwrap()
                .unwrap()
                .user_properties()["speed"],
            json!(3)
        );
    }

    #[test]
    fn playlist_and_wallpaper_deletes_join_a_caller_transaction() {
        let conn = test_db();
        add_row(&conn, "workshop:1");
        save_playlist(
            &conn,
            Playlist {
                playlist_id: "pl1".into(),
                name: "P".into(),
                mode: PlaylistMode::Mixed,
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
                playlist_id: "pl1".into(),
            },
        )
        .unwrap();
        // delete_playlist inside a caller transaction: visible there,
        // undone by the caller's rollback.
        let tx = conn.unchecked_transaction().unwrap();
        delete_playlist(&tx, "pl1").unwrap();
        assert!(get_playlist(&tx, "pl1").unwrap().is_none());
        tx.rollback().unwrap();
        assert!(get_playlist(&conn, "pl1").unwrap().is_some());
        // Same for the playlist scrub.
        let tx = conn.unchecked_transaction().unwrap();
        scrub_wallpaper_from_playlists(&tx, "workshop:1").unwrap();
        assert_eq!(get_playlist(&tx, "pl1").unwrap().unwrap().items.len(), 1);
        tx.rollback().unwrap();
        assert_eq!(get_playlist(&conn, "pl1").unwrap().unwrap().items.len(), 2);
        // And for the wallpaper delete.
        let tx = conn.unchecked_transaction().unwrap();
        delete_wallpaper(&tx, "workshop:1").unwrap();
        assert!(get_wallpaper(&tx, "workshop:1").unwrap().is_none());
        tx.rollback().unwrap();
        assert!(get_wallpaper(&conn, "workshop:1").unwrap().is_some());
    }
}
