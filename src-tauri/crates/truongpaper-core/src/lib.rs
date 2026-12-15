//! `truongpaper-core`: Shared SQLite WAL database schema, IPC models, and error types.

pub mod error;
pub mod models;
pub mod repo;

pub use error::{CoreError, CoreResult};
pub use models::*;
pub use repo::*;

use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use std::path::Path;

macro_rules! pragmas_sql {
    () => {
        r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
"#
    };
}

macro_rules! tables_sql {
    () => {
        r#"
CREATE TABLE IF NOT EXISTS photos_cache (
    id              TEXT PRIMARY KEY,
    file_path       TEXT NOT NULL,
    file_present    INTEGER NOT NULL DEFAULT 1,
    album_slug      TEXT NOT NULL,
    album_url       TEXT NOT NULL,
    featured        INTEGER NOT NULL,
    fallback_used   INTEGER NOT NULL DEFAULT 0,
    width           INTEGER NOT NULL,
    height          INTEGER NOT NULL,
    orientation     TEXT NOT NULL,
    bytes           INTEGER NOT NULL,
    is_favorite     INTEGER NOT NULL DEFAULT 0,
    downloaded_at   INTEGER NOT NULL,
    last_shown_at   INTEGER,
    shown_count     INTEGER NOT NULL DEFAULT 0,
    shuffle_order   INTEGER
);

CREATE TABLE IF NOT EXISTS photo_deck (
    filter_key      TEXT NOT NULL,
    photo_id        TEXT NOT NULL,
    album_slug      TEXT NOT NULL,
    album_url       TEXT NOT NULL,
    image_url       TEXT NOT NULL,
    width           INTEGER,
    height          INTEGER,
    bytes           INTEGER NOT NULL DEFAULT 0,
    featured        INTEGER NOT NULL DEFAULT 0,
    fallback_used   INTEGER NOT NULL DEFAULT 0,
    sort_order      INTEGER NOT NULL,
    PRIMARY KEY (filter_key, photo_id)
);

CREATE TABLE IF NOT EXISTS photo_deck_meta (
    filter_key      TEXT PRIMARY KEY,
    refreshed_at    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS photos_history (
    photo_id        TEXT PRIMARY KEY,
    album_slug      TEXT NOT NULL,
    featured        INTEGER NOT NULL,
    orientation     TEXT NOT NULL,
    first_shown_at  INTEGER NOT NULL,
    last_shown_at   INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS photos_blacklist (
    photo_id        TEXT PRIMARY KEY,
    album_slug      TEXT,
    hidden_at       INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS saved_albums (
    album_slug          TEXT PRIMARY KEY,
    title               TEXT NOT NULL,
    description         TEXT,
    category            TEXT,
    album_url           TEXT NOT NULL,
    cover_thumbnail_url TEXT,
    cover_blurhash      TEXT,
    image_count         INTEGER,
    is_enabled          INTEGER NOT NULL DEFAULT 1,
    added_at            INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS wallpaper_configs (
    wallpaper_id        TEXT PRIMARY KEY,
    workshop_id         TEXT,
    title               TEXT NOT NULL,
    wallpaper_type      TEXT NOT NULL,
    install_dir         TEXT NOT NULL,
    preview_path        TEXT,
    bytes               INTEGER NOT NULL DEFAULT 0,
    audio_reactive      INTEGER NOT NULL DEFAULT 0,
    user_properties_json TEXT NOT NULL DEFAULT '{}',
    adjustments_json    TEXT NOT NULL DEFAULT '{}',
    updated_at          INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS wallpaper_presets (
    preset_id           TEXT PRIMARY KEY,
    wallpaper_id        TEXT NOT NULL,
    preset_name         TEXT NOT NULL,
    user_properties_json TEXT NOT NULL,
    adjustments_json    TEXT NOT NULL,
    created_at          INTEGER NOT NULL,
    FOREIGN KEY (wallpaper_id) REFERENCES wallpaper_configs(wallpaper_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS playlists (
    playlist_id         TEXT PRIMARY KEY,
    name                TEXT NOT NULL,
    mode                TEXT NOT NULL,
    interval_seconds    INTEGER NOT NULL DEFAULT 900,
    items_json          TEXT NOT NULL DEFAULT '[]',
    updated_at          INTEGER NOT NULL,
    -- Optional own transition {"type": ..., "durationSeconds": ...}; '' follows the photo setting.
    transition_json     TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS monitor_assignments (
    monitor_id          TEXT PRIMARY KEY,
    source_json         TEXT NOT NULL,
    current_photo_id    TEXT,
    updated_at          INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS settings (
    key                 TEXT PRIMARY KEY,
    value_json          TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS wallpaper_favorites (
    wallpaper_id        TEXT PRIMARY KEY,
    added_at            INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS playlist_positions (
    monitor_id          TEXT PRIMARY KEY,
    playlist_id         TEXT NOT NULL,
    item_index          INTEGER NOT NULL DEFAULT 0,
    updated_at          INTEGER NOT NULL
);
"#
    };
}

macro_rules! indexes_sql {
    () => {
        r#"
CREATE INDEX IF NOT EXISTS idx_photos_unused_queue
    ON photos_cache (file_present, last_shown_at, orientation, featured, album_slug);

CREATE INDEX IF NOT EXISTS idx_photos_unused_fifo
    ON photos_cache (downloaded_at ASC)
    WHERE file_present = 1 AND last_shown_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_photos_history_filter
    ON photos_history (album_slug, featured, orientation);

CREATE INDEX IF NOT EXISTS idx_photo_deck_order
    ON photo_deck (filter_key, sort_order);
"#
    };
}

/// Full schema (pragmas, tables, indexes) for a database that is already at the current
/// version. Fresh in-memory databases use this directly; [`open_and_initialize_db`] migrates.
pub const SQLITE_SCHEMA_SQL: &str = concat!(pragmas_sql!(), tables_sql!(), indexes_sql!());
const PRAGMAS_SQL: &str = pragmas_sql!();
const TABLES_SQL: &str = tables_sql!();
const INDEXES_SQL: &str = indexes_sql!();

/// `PRAGMA user_version` written by this build. Version 1 is the original schema; version 2 adds
/// `wallpaper_favorites` and `playlist_positions`. All tables are `CREATE IF NOT EXISTS`, so
/// [`migrate`] upgrades a v1 database by re-running the table batch.
/// 3 adds `playlists.transition_json` (per-playlist transition).
/// 4 adds `photo_deck`, `photo_deck_meta` and `photos_cache.shuffle_order`.
pub const SCHEMA_VERSION: i64 = 4;

/// Every column of every table, primary keys included, with a definition
/// valid for `ALTER TABLE ... ADD COLUMN` (NOT NULL columns carry a
/// default). Primary-key columns deliberately carry only their plain
/// type/default here — `ADD COLUMN` cannot add a `PRIMARY KEY` column,
/// and a table created by `TABLES_SQL` already has its real key; this
/// list's job for them is presence verification in
/// `stamped_schema_is_intact`, with the heal path best-effort adding a
/// plain column only for a corrupt table that lost one. Used to upgrade
/// databases created by builds that predate a column.
const EXPECTED_COLUMNS: &[(&str, &str, &str)] = &[
    ("photos_cache", "id", "TEXT NOT NULL DEFAULT ''"),
    ("photos_cache", "file_path", "TEXT NOT NULL DEFAULT ''"),
    ("photos_cache", "file_present", "INTEGER NOT NULL DEFAULT 1"),
    ("photos_cache", "album_slug", "TEXT NOT NULL DEFAULT ''"),
    ("photos_cache", "album_url", "TEXT NOT NULL DEFAULT ''"),
    ("photos_cache", "featured", "INTEGER NOT NULL DEFAULT 0"),
    (
        "photos_cache",
        "fallback_used",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("photos_cache", "width", "INTEGER NOT NULL DEFAULT 0"),
    ("photos_cache", "height", "INTEGER NOT NULL DEFAULT 0"),
    (
        "photos_cache",
        "orientation",
        "TEXT NOT NULL DEFAULT 'landscape'",
    ),
    ("photos_cache", "bytes", "INTEGER NOT NULL DEFAULT 0"),
    ("photos_cache", "is_favorite", "INTEGER NOT NULL DEFAULT 0"),
    (
        "photos_cache",
        "downloaded_at",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("photos_cache", "last_shown_at", "INTEGER"),
    ("photos_cache", "shown_count", "INTEGER NOT NULL DEFAULT 0"),
    ("photos_cache", "shuffle_order", "INTEGER"),
    ("photo_deck", "filter_key", "TEXT NOT NULL DEFAULT ''"),
    ("photo_deck", "photo_id", "TEXT NOT NULL DEFAULT ''"),
    ("photo_deck", "album_slug", "TEXT NOT NULL DEFAULT ''"),
    ("photo_deck", "album_url", "TEXT NOT NULL DEFAULT ''"),
    ("photo_deck", "image_url", "TEXT NOT NULL DEFAULT ''"),
    ("photo_deck", "width", "INTEGER"),
    ("photo_deck", "height", "INTEGER"),
    ("photo_deck", "bytes", "INTEGER NOT NULL DEFAULT 0"),
    ("photo_deck", "featured", "INTEGER NOT NULL DEFAULT 0"),
    ("photo_deck", "fallback_used", "INTEGER NOT NULL DEFAULT 0"),
    ("photo_deck", "sort_order", "INTEGER NOT NULL DEFAULT 0"),
    ("photo_deck_meta", "filter_key", "TEXT NOT NULL DEFAULT ''"),
    (
        "photo_deck_meta",
        "refreshed_at",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("photos_history", "photo_id", "TEXT NOT NULL DEFAULT ''"),
    ("photos_history", "album_slug", "TEXT NOT NULL DEFAULT ''"),
    ("photos_history", "featured", "INTEGER NOT NULL DEFAULT 0"),
    (
        "photos_history",
        "orientation",
        "TEXT NOT NULL DEFAULT 'landscape'",
    ),
    (
        "photos_history",
        "first_shown_at",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "photos_history",
        "last_shown_at",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("photos_blacklist", "photo_id", "TEXT NOT NULL DEFAULT ''"),
    ("photos_blacklist", "album_slug", "TEXT"),
    (
        "photos_blacklist",
        "hidden_at",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("saved_albums", "album_slug", "TEXT NOT NULL DEFAULT ''"),
    ("saved_albums", "title", "TEXT NOT NULL DEFAULT ''"),
    ("saved_albums", "description", "TEXT"),
    ("saved_albums", "category", "TEXT"),
    ("saved_albums", "album_url", "TEXT NOT NULL DEFAULT ''"),
    ("saved_albums", "cover_thumbnail_url", "TEXT"),
    ("saved_albums", "cover_blurhash", "TEXT"),
    ("saved_albums", "image_count", "INTEGER"),
    ("saved_albums", "is_enabled", "INTEGER NOT NULL DEFAULT 1"),
    ("saved_albums", "added_at", "INTEGER NOT NULL DEFAULT 0"),
    (
        "wallpaper_configs",
        "wallpaper_id",
        "TEXT NOT NULL DEFAULT ''",
    ),
    ("wallpaper_configs", "workshop_id", "TEXT"),
    ("wallpaper_configs", "title", "TEXT NOT NULL DEFAULT ''"),
    (
        "wallpaper_configs",
        "wallpaper_type",
        "TEXT NOT NULL DEFAULT ''",
    ),
    (
        "wallpaper_configs",
        "install_dir",
        "TEXT NOT NULL DEFAULT ''",
    ),
    ("wallpaper_configs", "preview_path", "TEXT"),
    ("wallpaper_configs", "bytes", "INTEGER NOT NULL DEFAULT 0"),
    (
        "wallpaper_configs",
        "audio_reactive",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "wallpaper_configs",
        "user_properties_json",
        "TEXT NOT NULL DEFAULT '{}'",
    ),
    (
        "wallpaper_configs",
        "adjustments_json",
        "TEXT NOT NULL DEFAULT '{}'",
    ),
    (
        "wallpaper_configs",
        "updated_at",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("wallpaper_presets", "preset_id", "TEXT NOT NULL DEFAULT ''"),
    (
        "wallpaper_presets",
        "wallpaper_id",
        "TEXT NOT NULL DEFAULT ''",
    ),
    (
        "wallpaper_presets",
        "preset_name",
        "TEXT NOT NULL DEFAULT ''",
    ),
    (
        "wallpaper_presets",
        "user_properties_json",
        "TEXT NOT NULL DEFAULT '{}'",
    ),
    (
        "wallpaper_presets",
        "adjustments_json",
        "TEXT NOT NULL DEFAULT '{}'",
    ),
    (
        "wallpaper_presets",
        "created_at",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("playlists", "playlist_id", "TEXT NOT NULL DEFAULT ''"),
    ("playlists", "name", "TEXT NOT NULL DEFAULT ''"),
    ("playlists", "mode", "TEXT NOT NULL DEFAULT ''"),
    (
        "playlists",
        "interval_seconds",
        "INTEGER NOT NULL DEFAULT 900",
    ),
    ("playlists", "items_json", "TEXT NOT NULL DEFAULT '[]'"),
    ("playlists", "updated_at", "INTEGER NOT NULL DEFAULT 0"),
    ("playlists", "transition_json", "TEXT NOT NULL DEFAULT ''"),
    (
        "monitor_assignments",
        "monitor_id",
        "TEXT NOT NULL DEFAULT ''",
    ),
    (
        "monitor_assignments",
        "source_json",
        "TEXT NOT NULL DEFAULT '{}'",
    ),
    ("monitor_assignments", "current_photo_id", "TEXT"),
    (
        "monitor_assignments",
        "updated_at",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("settings", "key", "TEXT NOT NULL DEFAULT ''"),
    ("settings", "value_json", "TEXT NOT NULL DEFAULT 'null'"),
    (
        "wallpaper_favorites",
        "wallpaper_id",
        "TEXT NOT NULL DEFAULT ''",
    ),
    (
        "wallpaper_favorites",
        "added_at",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "playlist_positions",
        "monitor_id",
        "TEXT NOT NULL DEFAULT ''",
    ),
    (
        "playlist_positions",
        "playlist_id",
        "TEXT NOT NULL DEFAULT ''",
    ),
    (
        "playlist_positions",
        "item_index",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "playlist_positions",
        "updated_at",
        "INTEGER NOT NULL DEFAULT 0",
    ),
];

fn user_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
}

fn has_user_tables(conn: &Connection) -> rusqlite::Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        [],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

fn sqlite_io_error(err: std::io::Error) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
        Some(err.to_string()),
    )
}

/// Best-effort parent-directory sync after a rename (Unix): makes the rename itself
/// durable across a crash. Opening a directory is not portable (Windows has no
/// equivalent), so elsewhere this is a no-op — same shape as `commands::backup`.
fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// Whether `path` is a usable SQLite snapshot worth keeping as the migration
/// backup: a non-empty regular file with the SQLite header magic whose
/// `PRAGMA quick_check` reports `ok`, whose `PRAGMA user_version` equals the
/// expected pre-migration version, and that actually carries user tables.
/// A partial/corrupt pre-existing `.bak` (an interrupted publication from a
/// build without atomic publishing, a truncated copy, …) must not be trusted
/// by `exists()` alone — it would be kept forever as the "oldest snapshot"
/// while holding no usable data. The version/tables checks stop an intact
/// but unrelated/empty SQLite file (e.g. a freshly-opened empty database
/// renamed onto the backup path) from being trusted as the snapshot either.
fn backup_is_valid(path: &Path, expected_old_version: i64) -> bool {
    use std::io::Read as _;
    // Stat the file type BEFORE opening: opening a FIFO (or other
    // non-regular file placed at the backup path) can block indefinitely,
    // while `metadata` does not open the file at all.
    let Ok(stat) = std::fs::metadata(path) else {
        return false;
    };
    if !stat.file_type().is_file() || stat.len() == 0 {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 {
        return false;
    }
    let mut header = [0u8; 16];
    if file.read_exact(&mut header).is_err() || &header != b"SQLite format 3\0" {
        return false;
    }
    let Ok(conn) = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    let Ok(mut stmt) = conn.prepare("PRAGMA quick_check") else {
        return false;
    };
    let rows = stmt.query_map([], |r| r.get::<_, String>(0));
    let Ok(rows) = rows else {
        return false;
    };
    let mut saw_row = false;
    for row in rows {
        saw_row = true;
        if row.as_deref() != Ok("ok") {
            return false;
        }
    }
    if !saw_row {
        return false;
    }
    // The snapshot must be OF the pre-migration database: its stamped
    // `user_version` must be the version migration is about to upgrade
    // from, and it must carry user tables (an empty database quick-checks
    // clean but holds no data worth keeping).
    let Ok(version) = user_version(&conn) else {
        return false;
    };
    if version != expected_old_version {
        return false;
    }
    matches!(has_user_tables(&conn), Ok(true))
}

/// Deletes stale migration-backup temp siblings (`<db>.bak-v<N>.tmp-<pid>`)
/// left by a crashed/interrupted backup publication. Every pid-tagged temp
/// that is not this process's own is swept at startup: a temp is only ever
/// live between its copy and its rename within one `backup_before_migration`
/// call, so any other pid's temp is an orphan by construction (the app is
/// single-instance, and a racing publisher that loses its temp fails its
/// backup and retries on the next open). Best-effort: failures are ignored.
/// Best-effort permission repair over a planted tree so a removal can
/// proceed: a directory planted read-only (`r-x`/`r--`) wedges
/// `remove_dir_all` (its entries cannot be unlinked without write
/// permission on every directory in the path), and on Windows a
/// read-only file cannot be deleted either. Unix repairs modes to
/// owner-writable (`0700` dirs / `0600` files); other platforms clear
/// the read-only attribute. Symlinks are never followed (the link
/// itself needs no permission repair to unlink). Every failure is
/// ignored — this only ever enables the removal retry that follows.
fn repair_permissions_best_effort(path: &Path) {
    let mut stack = vec![path.to_path_buf()];
    while let Some(entry) = stack.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&entry) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = if meta.is_dir() { 0o700 } else { 0o600 };
            let _ = std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(mode));
        }
        #[cfg(not(unix))]
        {
            if meta.permissions().readonly() {
                let mut permissions = meta.permissions();
                permissions.set_readonly(false);
                let _ = std::fs::set_permissions(&entry, permissions);
            }
        }
        if meta.is_dir() {
            if let Ok(read_dir) = std::fs::read_dir(&entry) {
                for child in read_dir.flatten() {
                    stack.push(child.path());
                }
            }
        }
    }
}

/// Removes `path` (file, symlink, or directory tree), healing planted
/// permissions and retrying once when the first removal fails (see
/// [`repair_permissions_best_effort`]): a non-removable directory
/// planted at a backup/temp name must not wedge every later startup.
fn remove_path_healing(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    let remove = || {
        if meta.is_dir() && !meta.file_type().is_symlink() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        }
    };
    match remove() {
        Ok(()) => Ok(()),
        Err(err) => {
            repair_permissions_best_effort(path);
            match remove() {
                Ok(()) => Ok(()),
                Err(_) => Err(err),
            }
        }
    }
}

/// Removes one stale backup-temp path, healing a DIRECTORY planted at
/// the temp name (`remove_file` on a directory always fails, wedging
/// every later startup at the copy): real directories are removed
/// recursively (with permission repair when planted non-removable);
/// anything else (symlinks included — never followed, removed as the
/// link itself) goes through `remove_file`.
fn remove_stale_backup_temp(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => remove_path_healing(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn sweep_stale_backup_temps(db_path: &Path) {
    let Some(name) = db_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
    else {
        return;
    };
    let prefix = format!("{name}.bak-v");
    let dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let own_pid = std::process::id().to_string();
    for entry in entries.flatten() {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = file_name.strip_prefix(&prefix) else {
            continue;
        };
        let Some((_version, pid)) = rest.rsplit_once(".tmp-") else {
            continue;
        };
        if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) || pid == own_pid {
            continue;
        }
        let _ = remove_stale_backup_temp(&entry.path());
    }
}

/// Whether `backup` is a *distinct file* from the live database at
/// `db_path`: a backup path that is a symlink/junction onto the live
/// file (or a hard link to it) is not a snapshot at all — keeping it
/// as the "oldest valid backup" would let the migration overwrite
/// the very file the snapshot resolves to. Distinctness is canonical
/// path inequality, plus (where the platform exposes it) differing
/// file identity (Unix device/inode; Windows volume serial + file
/// index via `GetFileInformationByHandle`), which also catches the
/// hard-link spelling canonical paths cannot. When either path cannot
/// be canonicalized or statted, distinctness cannot be disproven and
/// the paths are treated as distinct (the pre-existing behavior for
/// odd layouts).
fn backup_is_distinct_from_live(backup: &Path, db_path: &Path) -> bool {
    paths_are_distinct_files(backup, db_path)
}

/// Whether `backup` is a *distinct file* from `other` (the identity
/// test behind [`backup_is_distinct_from_live`], reused for the
/// publication temp: a kept-backup recheck that resolves onto the
/// temp file itself — a symlink/hard link planted at the backup name
/// pointing at the fresh copy — would `remove_file(&tmp)` the very
/// file the backup name resolves to, leaving a dangling/no snapshot
/// while reporting the backup kept).
fn paths_are_distinct_files(backup: &Path, other: &Path) -> bool {
    if let (Ok(canon_backup), Ok(canon_other)) = (backup.canonicalize(), other.canonicalize()) {
        if canon_backup == canon_other {
            return false;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let (Ok(backup_meta), Ok(other_meta)) =
            (std::fs::metadata(backup), std::fs::metadata(other))
        {
            if backup_meta.dev() == other_meta.dev() && backup_meta.ino() == other_meta.ino() {
                return false;
            }
        }
    }
    #[cfg(windows)]
    {
        // Windows has no dev/ino in std metadata, and the canonical
        // compare above cannot see a hard link: two paths naming one
        // file on one volume. `GetFileInformationByHandle`'s
        // (volume serial, file index) pair is the Windows file
        // identity — equal pairs are the same file however spelled.
        if let (Some(backup_id), Some(other_id)) =
            (windows_file_identity(backup), windows_file_identity(other))
        {
            if backup_id == other_id {
                return false;
            }
        }
    }
    true
}

/// Stable file identity of `path` for the publication-temp revalidation
/// in [`backup_before_migration`]: `(device, inode)` on Unix, the
/// `(volume, file index)` pair on Windows, packed into two `u64`s.
/// `None` when the platform/metadata cannot name the file (the caller
/// then relies on the distinctness + validity rechecks alone).
fn backup_file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        let (volume, index) = windows_file_identity(path)?;
        Some((u64::from(volume), index))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// `(volume serial, file index)` for `path` via
/// `GetFileInformationByHandle`, or `None` when the file cannot be
/// opened or inspected (distinctness then just cannot be disproven,
/// mirroring the `metadata` fallbacks above).
#[cfg(windows)]
fn windows_file_identity(path: &Path) -> Option<(u32, u64)> {
    use std::os::windows::ffi::OsStrExt as _;

    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut std::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
        fn GetFileInformationByHandle(
            h_file: *mut std::ffi::c_void,
            lp_file_information: *mut u8,
        ) -> i32;
        fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
    }
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path living for
    // the call; the returned handle is closed on every path below.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle.is_null() || handle as isize == -1 {
        return None;
    }
    // BY_HANDLE_FILE_INFORMATION (52 bytes): file attributes (0),
    // three FILETIMEs (4, 12, 20), volume serial (28), file size
    // high/low (32, 36), link count (40), file index high/low (44, 48).
    // Reading the index at 32/36 would compare file *sizes* — two
    // distinct files of equal size would collide as one identity.
    let mut info = [0u8; 52];
    // SAFETY: `info` outlives the call and is sized for the struct.
    let ok = unsafe { GetFileInformationByHandle(handle, info.as_mut_ptr()) };
    // SAFETY: `handle` came from the CreateFileW above, closed once.
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return None;
    }
    let word = |offset: usize| {
        u32::from_le_bytes([
            info[offset],
            info[offset + 1],
            info[offset + 2],
            info[offset + 3],
        ])
    };
    let volume = word(28);
    let index = ((u64::from(word(44))) << 32) | u64::from(word(48));
    Some((volume, index))
}

/// Snapshot of the pre-migration database, published as `<db>.bak-v<old_version>`.
///
/// Errs (leaving no published backup, so the caller can retry on the next open)
/// when the WAL checkpoint cannot fold the WAL into the main file (error or
/// `busy > 0` — the main file alone would then be an incomplete snapshot), when
/// the copy/sync fails, or when publishing the temp file fails. The copy goes to
/// a temp sibling that is `sync_all`ed before the rename (and the parent
/// directory synced after it, best-effort) so a power loss cannot publish an
/// empty or partially-flushed snapshot as the kept oldest backup.
fn backup_before_migration(
    conn: &Connection,
    db_path: &Path,
    old_version: i64,
) -> rusqlite::Result<()> {
    let Some(name) = db_path.file_name() else {
        return Ok(());
    };
    let mut backup_name = name.to_os_string();
    backup_name.push(format!(".bak-v{old_version}"));
    let backup = db_path.with_file_name(backup_name);
    // Publication temp name, computed up front so every kept-snapshot
    // recheck below can also require distinctness from the temp file
    // itself (see `paths_are_distinct_files`).
    let mut tmp_name = backup.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".tmp-{}", std::process::id()));
    let tmp = db_path.with_file_name(tmp_name);
    // Distinct-file gate: a backup path resolving to the live DB
    // itself (symlink/hard link planted at the backup name) is never
    // a kept snapshot — it is replaced with a distinct copy by the
    // publication below instead of being kept and migrated over. The
    // same gate applies against the publication temp: a backup name
    // resolving onto the (possibly stale, same-pid) temp file would
    // be kept as a snapshot that temp cleanup/rename then destroys.
    if backup.exists()
        && backup_is_distinct_from_live(&backup, db_path)
        && paths_are_distinct_files(&backup, &tmp)
        && backup_is_valid(&backup, old_version)
    {
        // Distinctness rechecked immediately before the keep return: a
        // backup name swapped onto the live DB (or the temp) after the
        // gate above must not be kept as the snapshot.
        if backup_is_distinct_from_live(&backup, db_path) && paths_are_distinct_files(&backup, &tmp)
        {
            return Ok(()); // Keep the first (oldest) valid snapshot.
        }
    }
    // No complete snapshot yet: fold the WAL into the main file so a plain
    // file copy is a complete snapshot. (Checked AFTER the valid-backup
    // fast path above: a migration-pending reopen that already holds a
    // valid snapshot must not fail startup forever just because another
    // connection currently holds the WAL busy.)
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    if busy != 0 {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("wal_checkpoint(TRUNCATE) reported busy before migration backup".to_string()),
        ));
    }
    if backup.exists() {
        // A pre-existing `.bak` that fails validation (empty, bad header, or a
        // failed quick_check) is not a snapshot worth keeping: fall through
        // and replace it via the temp+rename publication below.
        tracing::warn!(
            "existing migration backup {} is invalid; replacing it",
            backup.display()
        );
    }
    // Copy via a temp sibling + rename: a failed/interrupted `fs::copy` straight to the
    // `.bak` name would leave a partial file that every later startup treats as the kept
    // oldest snapshot (the `exists()` check above). The temp file is never mistaken for
    // a backup, and the rename publishes the snapshot atomically.
    // Heal a directory planted at the temp name before copying into it
    // (a plain `remove_file` fails on directories and wedged the backup).
    // A removal failure aborts BEFORE the copy: copying onto a surviving
    // temp name would follow a planted symlink/hard link at that name
    // and overwrite its target (possibly the live DB itself) instead of
    // writing a fresh temp file.
    if let Err(err) = remove_stale_backup_temp(&tmp) {
        tracing::warn!(
            "could not remove stale database backup temp before migration backup: {err}"
        );
        return Err(sqlite_io_error(err));
    }
    if let Err(err) = std::fs::copy(db_path, &tmp) {
        tracing::warn!("could not back up database before migration: {err}");
        let _ = std::fs::remove_file(&tmp);
        return Err(sqlite_io_error(err));
    }
    // Flush the temp file's bytes before the rename so a crash cannot publish a
    // renamed-but-empty snapshot; failure deletes the temp and retries next open.
    let synced = std::fs::OpenOptions::new()
        .write(true)
        .open(&tmp)
        .map_err(sqlite_io_error)
        .and_then(|file| file.sync_all().map_err(sqlite_io_error));
    if let Err(err) = synced {
        tracing::warn!("could not sync database backup before migration: {err}");
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    // Validate the copied snapshot itself before it can be rename-published:
    // a torn/short copy (or one whose bytes were corrupted after the copy)
    // must never become the kept backup — once published, its stamped
    // `user_version` would suppress re-validation on later opens. Failing
    // here leaves no published backup, so the next open retries the prep.
    if !backup_is_valid(&tmp, old_version) {
        tracing::warn!("copied database backup before migration failed validation");
        let _ = std::fs::remove_file(&tmp);
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("copied migration backup failed quick_check".to_string()),
        ));
    }
    // Identity of the validated temp copy, captured now so the rename at
    // the end can revalidate that the temp still IS this file (a swap to
    // a symlink/hard link onto the live DB after validation must not be
    // rename-published as the backup).
    let tmp_identity = backup_file_identity(&tmp);
    if backup.exists()
        && backup_is_distinct_from_live(&backup, db_path)
        && paths_are_distinct_files(&backup, &tmp)
        && backup_is_valid(&backup, old_version)
    {
        // Distinctness rechecked immediately before removing the temp
        // and returning: a backup name swapped onto the temp after the
        // gate above would make `remove_file(&tmp)` delete the very
        // file the kept backup resolves to. On a failed recheck, fall
        // through to publication instead (no removal, no keep return).
        if backup_is_distinct_from_live(&backup, db_path) && paths_are_distinct_files(&backup, &tmp)
        {
            let _ = std::fs::remove_file(&tmp);
            return Ok(());
        }
    }
    // Replacing an invalid pre-existing backup: remove it first (a rename
    // onto an existing destination is not portable to Windows). A failure
    // here must not simply propagate: a directory (or other unremovable,
    // e.g. permission-planted, entry) at the backup path would make every
    // later launch fail at the rename instead of healing. Removal goes
    // through the permission-healing retry (`remove_path_healing`); if
    // the planted entry STILL cannot be removed, fall back to an
    // alternate backup filename suffix (`.alt1`, `.alt2`, …) and publish
    // there — an existing valid snapshot at an alternate name is kept as
    // the oldest backup instead of being overwritten — so the migration
    // itself is never wedged by the planted path. Only when every
    // alternate is also unremovable does the error propagate.
    let mut publish_target = backup.clone();
    if std::fs::symlink_metadata(&backup).is_ok() {
        if let Err(err) = remove_path_healing(&backup) {
            tracing::warn!(
                "could not remove invalid existing database backup {} ({err}); \
                 publishing the migration backup under an alternate name instead",
                backup.display()
            );
            let mut alternate: Option<std::path::PathBuf> = None;
            for suffix in 1..=8u32 {
                let mut candidate_name = backup.file_name().unwrap_or_default().to_os_string();
                candidate_name.push(format!(".alt{suffix}"));
                let candidate = db_path.with_file_name(candidate_name);
                match std::fs::symlink_metadata(&candidate) {
                    Err(_) => {
                        alternate = Some(candidate);
                        break;
                    }
                    Ok(_)
                        if backup_is_distinct_from_live(&candidate, db_path)
                            && paths_are_distinct_files(&candidate, &tmp)
                            && backup_is_valid(&candidate, old_version) =>
                    {
                        // A valid snapshot already published under this
                        // alternate name: keep it (oldest wins, exactly
                        // like the primary-name fast path above — including
                        // the distinct-from-live/-tmp gates, so an alternate
                        // name hard/symlinked to the live DB (or to the
                        // temp about to be removed) is never kept as the
                        // snapshot while the migration proceeds over it).
                        // Distinctness is rechecked immediately before
                        // removing the temp and returning, mirroring the
                        // primary-name keep sites: a swapped candidate
                        // aliasing the temp/live DB instead falls through
                        // to the removal/alternate handling below.
                        if backup_is_distinct_from_live(&candidate, db_path)
                            && paths_are_distinct_files(&candidate, &tmp)
                        {
                            let _ = std::fs::remove_file(&tmp);
                            return Ok(());
                        }
                        if remove_path_healing(&candidate).is_ok() {
                            alternate = Some(candidate);
                            break;
                        }
                    }
                    Ok(_) => {
                        if remove_path_healing(&candidate).is_ok() {
                            alternate = Some(candidate);
                            break;
                        }
                    }
                }
            }
            match alternate {
                Some(candidate) => publish_target = candidate,
                None => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(sqlite_io_error(err));
                }
            }
        }
    }
    // Revalidate the temp after every removal above, immediately before
    // the rename: it must still be the validated copy (same file
    // identity, still a regular file — never a swapped-in symlink whose
    // rename would publish a link onto the live DB), still distinct
    // from the live DB and from the publish target, and still valid. A
    // failed revalidation leaves no published backup (next open retries
    // the preparation) instead of publishing the swapped file.
    let tmp_revalidated = std::fs::symlink_metadata(&tmp)
        .is_ok_and(|meta| meta.file_type().is_file())
        && backup_file_identity(&tmp)
            .zip(tmp_identity)
            .is_none_or(|(now, captured)| now == captured)
        && backup_is_distinct_from_live(&tmp, db_path)
        && paths_are_distinct_files(&tmp, &publish_target)
        && backup_is_valid(&tmp, old_version);
    if !tmp_revalidated {
        tracing::warn!("database backup temp changed before publication; not publishing it");
        let _ = std::fs::remove_file(&tmp);
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("copied migration backup changed before publication".to_string()),
        ));
    }
    if let Err(err) = std::fs::rename(&tmp, &publish_target) {
        tracing::warn!("could not publish database backup before migration: {err}");
        let _ = std::fs::remove_file(&tmp);
        return Err(sqlite_io_error(err));
    }
    sync_parent_dir(&publish_target);
    Ok(())
}

/// Upgrades `conn` to [`SCHEMA_VERSION`]. A database with `user_version = 0` is either new or
/// created before versioning: missing tables are created, missing columns are added with
/// `ALTER TABLE ADD COLUMN` (guarded by `pragma_table_info`), then indexes are created and the
/// version is stamped, all in one transaction.
/// Every table the stamped schema (version [`SCHEMA_VERSION`]) must contain.
const EXPECTED_TABLES: &[&str] = &[
    "photos_cache",
    "photo_deck",
    "photo_deck_meta",
    "photos_history",
    "photos_blacklist",
    "saved_albums",
    "wallpaper_configs",
    "wallpaper_presets",
    "playlists",
    "monitor_assignments",
    "settings",
    "wallpaper_favorites",
    "playlist_positions",
];

/// The stamped-schema tables missing from `conn` (lowercased names),
/// for the full-scan check in [`stamped_schema_check`]: a missing table
/// is healable, but sections belonging to it must be skipped rather
/// than misread as identity defects (a missing table's missing PK
/// column is healable, its existing-table counterpart is not).
fn missing_stamped_tables(
    conn: &Connection,
) -> rusqlite::Result<std::collections::HashSet<String>> {
    let mut missing = std::collections::HashSet::new();
    for table in EXPECTED_TABLES {
        // Case-insensitive: SQLite identifiers are case-insensitive, so
        // a table created/named `PHOTOS_CACHE` satisfies every query
        // against `photos_cache` and must not fail the stamp check.
        let present: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1 COLLATE NOCASE",
            [*table],
            |r| r.get(0),
        )?;
        if present == 0 {
            missing.insert(table.to_ascii_lowercase());
        }
    }
    Ok(missing)
}

/// Whether every stamped-schema table exists in `conn` (a database
/// stamped at [`SCHEMA_VERSION`] whose tables were dropped/corrupted is
/// not the schema it claims to be).
#[allow(dead_code)]
fn stamped_schema_tables_exist(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(missing_stamped_tables(conn)?.is_empty())
}

/// Every index the stamped schema (version [`SCHEMA_VERSION`]) must contain,
/// as `(index name, owning table, index columns in order)` — mirroring
/// [`indexes_sql`].
const EXPECTED_INDEXES: &[(&str, &str, &[&str])] = &[
    (
        "idx_photos_unused_queue",
        "photos_cache",
        &[
            "file_present",
            "last_shown_at",
            "orientation",
            "featured",
            "album_slug",
        ],
    ),
    ("idx_photos_unused_fifo", "photos_cache", &["downloaded_at"]),
    (
        "idx_photos_history_filter",
        "photos_history",
        &["album_slug", "featured", "orientation"],
    ),
    (
        "idx_photo_deck_order",
        "photo_deck",
        &["filter_key", "sort_order"],
    ),
];

/// The primary key of every stamped-schema table, as
/// `(table, PK columns in key order)` — mirroring [`tables_sql`]. A
/// stamped table whose PK is missing or altered is an identity defect:
/// the heal path's `ADD COLUMN`/`CREATE TABLE IF NOT EXISTS` cannot
/// restore a primary key on an existing table, so `migrate` must fail
/// closed instead of stamping over it.
const EXPECTED_PRIMARY_KEYS: &[(&str, &[&str])] = &[
    ("photos_cache", &["id"]),
    ("photo_deck", &["filter_key", "photo_id"]),
    ("photo_deck_meta", &["filter_key"]),
    ("photos_history", &["photo_id"]),
    ("photos_blacklist", &["photo_id"]),
    ("saved_albums", &["album_slug"]),
    ("wallpaper_configs", &["wallpaper_id"]),
    ("wallpaper_presets", &["preset_id"]),
    ("playlists", &["playlist_id"]),
    ("monitor_assignments", &["monitor_id"]),
    ("settings", &["key"]),
    ("wallpaper_favorites", &["wallpaper_id"]),
    ("playlist_positions", &["monitor_id"]),
];

/// CHECK constraints the stamped schema is expected to carry, as
/// `(table, column)` — currently none: [`tables_sql`] and the
/// heal-path column definitions declare no `CHECK` anywhere, so any
/// `CHECK` clause spliced into a stamped table's stored definition
/// is an altered identity the heal path cannot rewrite in place.
const EXPECTED_CHECKS: &[(&str, &str)] = &[];

/// Verdict of the stamped-schema check (see [`stamped_schema_check`]).
enum SchemaIntact {
    /// Every table, column (name and type affinity), primary key,
    /// unique index and named index definition matches the stamp.
    Intact,
    /// Something is missing that the heal path can recreate in place
    /// (a table, a non-PK column via `ADD COLUMN`, a named index).
    Healable,
    /// A PK, unique index, column type affinity, or named-index
    /// definition is missing/wrong on an existing table — shapes the
    /// heal path cannot repair without rebuilding the table, so
    /// `migrate` fails closed with this description.
    IdentityDefect(String),
}

/// Whether a declared column `type` carries the affinity of the
/// expected definition's type (`TEXT`/`INTEGER` in
/// [`EXPECTED_COLUMNS`]): SQLite affinity rules — a declared type
/// containing `INT` has INTEGER affinity; one containing `CHAR`,
/// `CLOB` or `TEXT` has TEXT affinity.
fn type_affinity_matches(declared: &str, definition: &str) -> bool {
    let expected = definition.split_whitespace().next().unwrap_or_default();
    let declared = declared.to_ascii_uppercase();
    // SQLite affinity precedence: a type containing `INT` is INTEGER
    // affinity FIRST, ahead of any CHAR/CLOB/TEXT substring — a declared
    // `TEXTINT`/`CHARINT` column is an INTEGER column, so checking the
    // TEXT substrings for a TEXT expectation (without the INT precedence)
    // wrongly admitted it as TEXT.
    if declared.contains("INT") {
        expected.eq_ignore_ascii_case("INTEGER")
    } else if declared.contains("TEXT") || declared.contains("CHAR") || declared.contains("CLOB") {
        expected.eq_ignore_ascii_case("TEXT")
    } else if expected.eq_ignore_ascii_case("INTEGER") || expected.eq_ignore_ascii_case("TEXT") {
        false
    } else {
        true
    }
}

/// `(name, declared type, pk position, hidden flag, notnull flag,
/// default value)` for every column of `table` via
/// `PRAGMA table_xinfo` (`pk` is 0 for non-PK columns, else the
/// column's 1-based position in the primary key; `hidden` is 0 for a
/// normal column and non-zero for a hidden/generated one — the
/// stamped schema has none).
fn table_xinfo(
    conn: &Connection,
    table: &str,
) -> rusqlite::Result<Vec<(String, String, i64, i64, i64, Option<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT name, type, pk, hidden, \"notnull\", dflt_value FROM pragma_table_xinfo(?1)",
    )?;
    let rows = stmt.query_map([table], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, Option<String>>(5)?,
        ))
    })?;
    rows.collect()
}

/// `(name, unique, origin, partial)` for every index on `table` via
/// `PRAGMA index_list` (`origin` is `c` for CREATE INDEX, `pk`/`u` for
/// a PK/UNIQUE-constraint autoindex; `partial` is 1 for a partial
/// index with a `WHERE` clause). `table` always comes from the const
/// expectations above, never user input (the pragma takes no bound
/// parameter).
fn index_list(conn: &Connection, table: &str) -> rusqlite::Result<Vec<(String, i64, String, i64)>> {
    let mut stmt = conn.prepare(&format!("PRAGMA index_list({table})"))?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<i64>>(4)?.unwrap_or(0),
        ))
    })?;
    rows.collect()
}

/// The column names of `index` in key order via
/// `PRAGMA index_xinfo`, compared in full (every key row counts):
/// expression columns (`cid = -2`, which have no name and read as
/// empty) are INCLUDED as an empty entry, so an index over an
/// expression never matches an expected plain-column list — skipping
/// them used to read `(lower(x))` as an empty/no-column index (or, in a
/// mixed index, as just its plain columns). Only the rowid
/// pseudo-column row (`cid = -1`, present on rowid-table autoindexes)
/// is skipped: it is not an indexed column.
fn index_columns(
    conn: &Connection,
    index: &str,
) -> rusqlite::Result<Vec<(String, i64, String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT cid, name, \"desc\", coll, key FROM pragma_index_xinfo(?1) ORDER BY seqno",
    )?;
    let rows = stmt.query_map([index], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            r.get::<_, i64>(2)?,
            r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            r.get::<_, i64>(4)?,
        ))
    })?;
    let mut columns = Vec::new();
    for row in rows {
        let (cid, name, desc, coll, key) = row?;
        if cid >= 0 || cid == -2 {
            columns.push((name, desc, coll, key));
        }
    }
    Ok(columns)
}

/// A defect description when `detailed` (from [`index_columns`]) does
/// not exactly match `expected` column names in order, or any entry
/// deviates from the stamped definitions: every stamped index is
/// ascending (`desc = 0`), `BINARY`-collated, and key-only (`key = 1`)
/// — a descending, collated (`COLLATE NOCASE`), or auxiliary-column
/// index with the right column names is a different index the heal
/// path cannot recreate in place.
fn index_columns_defect(
    index: &str,
    detailed: &[(String, i64, String, i64)],
    expected: &[String],
) -> Option<String> {
    let names: Vec<&str> = detailed
        .iter()
        .map(|(name, _, _, _)| name.as_str())
        .collect();
    if names.len() != expected.len()
        || names
            .iter()
            .zip(expected)
            .any(|(actual, expected)| !actual.eq_ignore_ascii_case(expected))
    {
        return Some(format!(
            "index {index} covers [{}], expected [{}]",
            names.join(", "),
            expected.join(", ")
        ));
    }
    for (name, desc, coll, key) in detailed {
        if *desc != 0 || !coll.eq_ignore_ascii_case("BINARY") || *key != 1 {
            return Some(format!(
                "index {index} column {name} has desc={desc} collation='{coll}' key={key}, \
                 expected an ascending BINARY key column"
            ));
        }
    }
    None
}

/// `sql` with `--` line comments and `/* … */` block comments removed
/// (each replaced by a single space), respecting single-quoted string
/// literals and quoted identifiers so comment markers inside them are
/// content, not comments. The definition parsers below (collation,
/// notnull/default shape, index predicates) must never see comment
/// text: a comment containing `COLLATE`, commas, or parens otherwise
/// reads as structure, and a comment between `COLLATE` and its name
/// broke the token-pair search.
fn strip_sql_comments(sql: &str) -> String {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '[' {
            // Bracket-quoted identifier: copy verbatim to the closing
            // `]` (SQLite has no escape inside `[...]`), so comment
            // markers or quotes inside the name are content.
            out.push(c);
            i += 1;
            while i < chars.len() {
                out.push(chars[i]);
                let ch = chars[i];
                i += 1;
                if ch == ']' {
                    break;
                }
            }
            continue;
        }
        if c == '\'' || c == '"' || c == '`' {
            // Copy the quoted run verbatim (doubled quote = escape).
            out.push(c);
            i += 1;
            while i < chars.len() {
                out.push(chars[i]);
                if chars[i] == c {
                    if chars.get(i + 1) == Some(&c) {
                        out.push(c);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c == '-' && chars.get(i + 1) == Some(&'-') {
            // Line comment: skip to (not including) the newline, which
            // the main loop then copies as ordinary whitespace.
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() {
                if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    i += 2;
                    break;
                }
                i += 1;
            }
            out.push(' ');
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// The top-level comma-separated chunks of a `CREATE TABLE` body
/// (comments stripped first; string literals and nested parens
/// respected), in definition order.
fn sql_body_chunks(body: &str) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    // Active quoted run's closing char (`'`/`"`/`` ` `` double to
    // escape; `[` closes at the first `]`): commas/parens inside a
    // quoted identifier are content, never chunk structure.
    let mut quote_close: Option<char> = None;
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(close) = quote_close {
            current.push(c);
            if c == close {
                if close != '[' && chars.peek() == Some(&c) {
                    current.push(chars.next().expect("peeked quote"));
                } else {
                    quote_close = None;
                }
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => {
                quote_close = Some(c);
                current.push(c);
            }
            '[' => {
                quote_close = Some(']');
                current.push(c);
            }
            '(' => {
                depth += 1;
                current.push(c);
            }
            ')' => {
                depth -= 1;
                current.push(c);
            }
            ',' if depth == 0 => {
                chunks.push(std::mem::take(&mut current));
            }
            _ => current.push(c),
        }
    }
    if !current.trim().is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Byte range `(open, close)` of the first parenthesized group in
/// `sql`, quote-aware (`'…'`, `"…"`, `` `…` `` and `[…]` runs are
/// skipped, so a paren inside a quoted identifier is never the body
/// opener/closer). `None` when no complete group exists.
fn matching_paren_range(sql: &str) -> Option<(usize, usize)> {
    #[derive(Clone, Copy, PartialEq)]
    enum Quote {
        Single,
        Double,
        Backtick,
        Bracket,
    }
    impl Quote {
        fn closes(self, c: char) -> bool {
            match self {
                Quote::Single => c == '\'',
                Quote::Double => c == '"',
                Quote::Backtick => c == '`',
                Quote::Bracket => c == ']',
            }
        }
        fn escapes_by_doubling(self) -> bool {
            self != Quote::Bracket
        }
    }
    let mut quote: Option<Quote> = None;
    let mut depth = 0i32;
    let mut open_at: Option<usize> = None;
    let mut iter = sql.char_indices().peekable();
    while let Some((at, c)) = iter.next() {
        if let Some(q) = quote {
            if q.closes(c) {
                if q.escapes_by_doubling() && matches!(iter.peek(), Some((_, next)) if *next == c) {
                    iter.next();
                } else {
                    quote = None;
                }
            }
            continue;
        }
        match c {
            '\'' => quote = Some(Quote::Single),
            '"' => quote = Some(Quote::Double),
            '`' => quote = Some(Quote::Backtick),
            '[' => quote = Some(Quote::Bracket),
            '(' => {
                if open_at.is_none() {
                    open_at = Some(at);
                }
                depth += 1;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return open_at.map(|open| (open, at));
                }
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

/// The `CREATE TABLE` body chunks of `sql` for one table: comments
/// stripped, body taken between the first `(` after the table name
/// and its matching `)`.
fn create_table_chunks(sql: &str, _table: &str) -> Vec<String> {
    let stripped = strip_sql_comments(sql);
    let Some((start, end)) = matching_paren_range(&stripped) else {
        return Vec::new();
    };
    if end <= start {
        return Vec::new();
    }
    sql_body_chunks(&stripped[start + 1..end])
}

/// Whatever follows the `CREATE TABLE … (…)` body in `sql` (comments
/// stripped): the table-option suffix (`STRICT`, `WITHOUT ROWID`, …).
fn create_table_suffix(sql: &str) -> Option<String> {
    let stripped = strip_sql_comments(sql);
    let (_open, close) = matching_paren_range(&stripped)?;
    Some(stripped[close + 1..].to_string())
}

/// The parenthesized body of the `CREATE TABLE [IF NOT EXISTS] <table>`
/// statement inside a multi-statement schema text (`TABLES_SQL`),
/// comments stripped. `None` when the table is not declared there.
fn stamped_table_body(schema_sql: &str, table: &str) -> Option<String> {
    let stripped = strip_sql_comments(schema_sql);
    let lower = stripped.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find("create table") {
        let at = search_from + rel;
        let after = &stripped[at + "create table".len()..];
        let mut tokens = after.split_whitespace();
        let mut first = tokens.next()?.to_string();
        if first.eq_ignore_ascii_case("if") {
            // `IF NOT EXISTS <name>`: skip both NOT and EXISTS.
            let _ = tokens.next();
            let _ = tokens.next();
            first = tokens.next()?.to_string();
        }
        let name = first.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']' | '('));
        if name.eq_ignore_ascii_case(table) {
            let paren = stripped[at..].find('(')?;
            let open_at = at + paren;
            // Matching close paren, string-literal aware (`''` inside a
            // literal is an escaped quote, handled by lookahead).
            let mut depth = 0i32;
            let mut in_str = false;
            let mut iter = stripped[open_at..].char_indices().peekable();
            while let Some((off, ch)) = iter.next() {
                if in_str {
                    if ch == '\'' {
                        if matches!(iter.peek(), Some((_, '\''))) {
                            iter.next();
                        } else {
                            in_str = false;
                        }
                    }
                    continue;
                }
                match ch {
                    '\'' => in_str = true,
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(stripped[open_at + 1..open_at + off].to_string());
                        }
                    }
                    _ => {}
                }
            }
            return None;
        }
        search_from = at + "create table".len();
    }
    None
}

/// Whether `chunk` declares column `column` (its first token, quote-
/// trimmed, case-insensitive) — constraint chunks (`PRIMARY KEY …`,
/// `FOREIGN KEY …`) never match a column name.
fn chunk_declares_column(chunk: &str, column: &str) -> bool {
    let Some(first) = chunk.trim_start().split_whitespace().next() else {
        return false;
    };
    let name = first.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
    name.eq_ignore_ascii_case(column)
}

/// Normalizes a `DEFAULT` expression text for shape comparison:
/// whitespace-collapsed (the schema's defaults are literals/numbers
/// without significant internal spacing).
fn normalize_default_expr(expr: &str) -> String {
    expr.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The `(notnull, default)` shape a column chunk declares: `NOT NULL`
/// outside string literals, and the `DEFAULT` expression (cut at the
/// next top-level constraint keyword or the chunk end). Used for both
/// the stamped `TABLES_SQL` definitions and the heal-path
/// `EXPECTED_COLUMNS` definitions, whose shapes are both accepted
/// (see [`stamped_schema_check`]).
fn column_shape_from_chunk(chunk: &str) -> (bool, Option<String>) {
    // Literal-blanked form for the NOT NULL token search.
    let mut cleaned = String::with_capacity(chunk.len());
    let mut in_literal = false;
    let mut lit_chars = chunk.chars().peekable();
    while let Some(c) = lit_chars.next() {
        if in_literal {
            if c == '\'' {
                if lit_chars.peek() == Some(&'\'') {
                    lit_chars.next();
                } else {
                    in_literal = false;
                }
            }
            cleaned.push(' ');
            continue;
        }
        if c == '\'' {
            in_literal = true;
            cleaned.push(' ');
        } else {
            cleaned.push(c);
        }
    }
    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    let notnull = tokens
        .windows(2)
        .any(|pair| pair[0].eq_ignore_ascii_case("NOT") && pair[1].eq_ignore_ascii_case("NULL"));
    // The DEFAULT expression in the original chunk: scan token-wise
    // (string-literal aware) for the keyword, then take the following
    // expression up to a top-level constraint keyword.
    let default = {
        let chars: Vec<char> = chunk.chars().collect();
        let mut expr: Option<String> = None;
        let mut i = 0usize;
        let mut in_str = false;
        while i < chars.len() {
            let c = chars[i];
            if in_str {
                if c == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    in_str = false;
                }
                i += 1;
                continue;
            }
            if c == '\'' {
                in_str = true;
                i += 1;
                continue;
            }
            if c.is_ascii_alphabetic() || c == '_' {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                if word.eq_ignore_ascii_case("DEFAULT") {
                    // Expression: from here to a top-level constraint
                    // keyword (or chunk end), depth/string aware.
                    let mut depth = 0i32;
                    let mut in_str2 = false;
                    let mut j = i;
                    let mut taken = String::new();
                    while j < chars.len() {
                        let cj = chars[j];
                        if in_str2 {
                            taken.push(cj);
                            if cj == '\'' {
                                if chars.get(j + 1) == Some(&'\'') {
                                    taken.push('\'');
                                    j += 2;
                                    continue;
                                }
                                in_str2 = false;
                            }
                            j += 1;
                            continue;
                        }
                        if depth == 0 && (cj.is_ascii_alphabetic() || cj == '_') {
                            let wstart = j;
                            while j < chars.len()
                                && (chars[j].is_ascii_alphanumeric() || chars[j] == '_')
                            {
                                j += 1;
                            }
                            let keyword: String = chars[wstart..j].iter().collect();
                            if matches!(
                                keyword.to_ascii_uppercase().as_str(),
                                "PRIMARY"
                                    | "REFERENCES"
                                    | "CHECK"
                                    | "UNIQUE"
                                    | "COLLATE"
                                    | "CONSTRAINT"
                                    | "GENERATED"
                            ) {
                                break;
                            }
                            taken.push_str(&keyword);
                            continue;
                        }
                        match cj {
                            '\'' => {
                                in_str2 = true;
                                taken.push(cj);
                            }
                            '(' => {
                                depth += 1;
                                taken.push(cj);
                            }
                            ')' => {
                                if depth == 0 {
                                    break;
                                }
                                depth -= 1;
                                taken.push(cj);
                            }
                            _ => taken.push(cj),
                        }
                        j += 1;
                    }
                    let normalized = normalize_default_expr(&taken);
                    expr = (!normalized.is_empty()).then_some(normalized);
                    break;
                }
                continue;
            }
            i += 1;
        }
        expr
    };
    (notnull, default)
}

/// The accepted `(notnull, default)` shapes for one stamped column:
/// the `TABLES_SQL` declaration and the heal-path `EXPECTED_COLUMNS`
/// definition (identical for most columns; the heal `ADD COLUMN`
/// forms carry explicit defaults the `CREATE TABLE` forms omit, and
/// a healed column must verify on the next stamp check).
fn expected_column_shapes(
    table: &str,
    column: &str,
    definition: &str,
) -> Vec<(bool, Option<String>)> {
    let mut shapes = Vec::new();
    if let Some(body) = stamped_table_body(TABLES_SQL, table) {
        for chunk in sql_body_chunks(&body) {
            if chunk_declares_column(&chunk, column) {
                shapes.push(column_shape_from_chunk(&chunk));
                break;
            }
        }
    }
    let expected_shape = column_shape_from_chunk(definition);
    if !shapes.contains(&expected_shape) {
        shapes.push(expected_shape);
    }
    shapes
}

/// The declared collation of `column` in `table`'s `CREATE TABLE`
/// definition (`None` when the column carries no explicit `COLLATE`
/// clause — the `BINARY` default — or cannot be located). SQLite
/// exposes no per-column collation pragma (`table_xinfo` has none;
/// `index_xinfo` covers only indexed columns), so this reads the
/// stored definition: split the body on top-level commas, match the
/// column chunk by name, and look for a `COLLATE` token outside
/// string literals. The stamped schema declares no `COLLATE` anywhere,
/// so any non-`BINARY` collation on an expected column is a defect.
fn declared_column_collation(
    conn: &Connection,
    table: &str,
    column: &str,
) -> rusqlite::Result<Option<String>> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1 COLLATE NOCASE",
            [table],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let Some(sql) = sql else {
        return Ok(None);
    };
    // Comments stripped first (`strip_sql_comments` via
    // `create_table_chunks`): a comment carrying parens/commas/a
    // `COLLATE` word, or sitting between `COLLATE` and its name, must
    // never read as definition structure.
    // First identifier of a definition chunk, quoted spellings
    // included (`[my col]`, `"title"`, `` `title` `` — a whitespace
    // split shreds a bracket-quoted name containing spaces).
    fn first_identifier(chunk: &str) -> Option<String> {
        let trimmed = chunk.trim_start();
        let mut chars = trimmed.chars();
        match chars.next()? {
            '[' => trimmed[1..].split(']').next().map(str::to_string),
            q @ ('"' | '`' | '\'') => {
                let mut name = String::new();
                let mut iter = chars.peekable();
                while let Some(c) = iter.next() {
                    if c == q {
                        if iter.peek() == Some(&q) {
                            iter.next();
                            name.push(q);
                            continue;
                        }
                        break;
                    }
                    name.push(c);
                }
                Some(name)
            }
            _ => {
                // Attached quoted/parenthesized type names are
                // delimiters, not part of the name (`title"TEXT"`,
                // `title(VARCHAR(10))`, `title[T]`): stop the token
                // at the first delimiter instead of trimming only
                // the token's ends.
                Some(
                    trimmed
                        .chars()
                        .take_while(|c| {
                            !c.is_whitespace()
                                && !matches!(
                                    c,
                                    ',' | '(' | ')' | ';' | '"' | '`' | '\'' | '[' | ']'
                                )
                        })
                        .collect::<String>(),
                )
                .filter(|name| !name.is_empty())
            }
        }
    }
    // The collation name following a bare `COLLATE` word outside any
    // quoted run or string literal, in every spelling: separated
    // (`COLLATE NOCASE`), attached (`COLLATE[NOCASE]`,
    // `COLLATE"NOCASE"`, `` COLLATE`NOCASE` ``, `COLLATE'NOCASE'`),
    // each name spelling quoted or bare. LAST wins: a column carrying
    // several COLLATE clauses takes its final one. A COLLATE inside
    // a DEFAULT expression (`DEFAULT ('x' COLLATE NOCASE)`) is an
    // expression collation, not the column's, and is skipped.
    // Operates on the chunk itself (single-quoted runs are skipped
    // as literals, except directly after COLLATE where the quoted
    // spelling names the collation).
    fn collate_name(cleaned: &str) -> Option<String> {
        let chars: Vec<char> = cleaned.chars().collect();
        let mut last: Option<String> = None;
        let mut i = 0usize;
        let mut depth = 0i32;
        let mut in_default = false;
        let mut default_depth = 0i32;
        // Consumes a quoted run starting at `i` (quote char `q`, close
        // `q` except `[` closes at `]`); doubled quotes escape inside
        // `"`/`` ` ``/`'` runs. Returns the quoted content.
        fn quoted_content(chars: &[char], i: &mut usize) -> String {
            let q = chars[*i];
            let close = if q == '[' { ']' } else { q };
            *i += 1;
            let mut name = String::new();
            while *i < chars.len() {
                let ch = chars[*i];
                *i += 1;
                if ch == close {
                    if close != ']' && chars.get(*i) == Some(&close) {
                        name.push(close);
                        *i += 1;
                        continue;
                    }
                    break;
                }
                name.push(ch);
            }
            name
        }
        while i < chars.len() {
            let c = chars[i];
            match c {
                '"' | '`' | '[' | '\'' => {
                    let _ = quoted_content(&chars, &mut i);
                    continue;
                }
                '(' => {
                    depth += 1;
                    i += 1;
                    continue;
                }
                ')' => {
                    depth -= 1;
                    if in_default && depth < default_depth {
                        in_default = false;
                    }
                    i += 1;
                    continue;
                }
                _ if c.is_ascii_alphabetic() || c == '_' => {}
                _ => {
                    i += 1;
                    continue;
                }
            }
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if word.eq_ignore_ascii_case("DEFAULT") {
                in_default = true;
                default_depth = depth;
                continue;
            }
            if in_default
                && depth == default_depth
                && [
                    "PRIMARY",
                    "NOT",
                    "NULL",
                    "UNIQUE",
                    "CHECK",
                    "REFERENCES",
                    "CONSTRAINT",
                    "GENERATED",
                    "AUTOINCREMENT",
                ]
                .iter()
                .any(|kw| word.eq_ignore_ascii_case(kw))
            {
                // The default expression ended at the next constraint.
                in_default = false;
                continue;
            }
            if !word.eq_ignore_ascii_case("COLLATE") {
                continue;
            }
            if in_default && depth > default_depth {
                // Expression collation inside the DEFAULT expression:
                // not the column's declared collation.
                continue;
            }
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            if i >= chars.len() {
                continue;
            }
            match chars[i] {
                '[' | '"' | '`' | '\'' => {
                    last = Some(quoted_content(&chars, &mut i));
                }
                _ => {
                    let name_start = i;
                    while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                        i += 1;
                    }
                    if name_start < i {
                        last = Some(chars[name_start..i].iter().collect());
                    }
                }
            }
        }
        last
    }
    for chunk in create_table_chunks(&sql, table) {
        let Some(name) = first_identifier(&chunk) else {
            continue;
        };
        if !name.eq_ignore_ascii_case(column) {
            continue;
        }
        // `collate_name` skips string literals itself (a `COLLATE`
        // word inside a default string never reads as a clause),
        // while still accepting the single-quoted collation-name
        // spelling after a bare COLLATE.
        return Ok(collate_name(&chunk));
    }
    Ok(None)
}

/// `(referenced table, from column, to column, on_delete, on_update,
/// match)` for every foreign key on `table` via
/// `PRAGMA foreign_key_list`.
fn foreign_key_list(
    conn: &Connection,
    table: &str,
) -> rusqlite::Result<Vec<(String, String, String, String, String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT \"table\", \"from\", \"to\", on_delete, on_update, \"match\" \
         FROM pragma_foreign_key_list(?1)",
    )?;
    let rows = stmt.query_map([table], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?.unwrap_or_default(),
            r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        ))
    })?;
    rows.collect()
}

/// The `WHERE` predicate of a stored index definition, normalized for
/// comparison (comments stripped, whitespace removed, keywords/
/// identifiers uppercased outside string literals): `None` for a full
/// index. The partial flag in `PRAGMA index_list` says only THAT a
/// predicate exists — dropping or altering its terms (keeping the
/// flag) changes which rows the index covers just as surely.
fn index_where_predicate(sql: &str) -> Option<String> {
    let stripped = strip_sql_comments(sql);
    // Find a top-level WHERE word (depth 0, outside literals).
    let chars: Vec<char> = stripped.chars().collect();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut in_str = false;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            if c == '\'' {
                if chars.get(i + 1) == Some(&'\'') {
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            '\'' => in_str = true,
            '(' => depth += 1,
            ')' => depth -= 1,
            _ if depth == 0 && (c.is_ascii_alphabetic() || c == '_') => {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                if word.eq_ignore_ascii_case("WHERE") {
                    let rest: String = chars[i..].iter().collect();
                    let predicate = rest.trim().trim_end_matches(';').trim();
                    return Some(normalize_sql_predicate(predicate));
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Whether `sql` contains `keyword` as a bare word outside string
/// literals and quoted identifiers (comments stripped first). Used
/// for the FK `MATCH` verification: SQLite's
/// `pragma_foreign_key_list` reports `match = NONE` even for a
/// declared `MATCH FULL` (verified), so the pragma alone cannot
/// distinguish the stamped shape from that mutation — the stored
/// definition text can.
fn contains_sql_keyword(sql: &str, keyword: &str) -> bool {
    let stripped = strip_sql_comments(sql);
    let chars: Vec<char> = stripped.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '[' {
            // Bracket-quoted identifier run: keyword-shaped content
            // inside it is a name, never a clause word.
            i += 1;
            while i < chars.len() && chars[i] != ']' {
                i += 1;
            }
            i += 1;
            continue;
        }
        if c == '\'' || c == '"' || c == '`' {
            i += 1;
            while i < chars.len() {
                if chars[i] == c {
                    if chars.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if word.eq_ignore_ascii_case(keyword) {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

/// Whether `sql` contains the two-word phrase `first second` as bare
/// words outside literals/quoted identifiers (comments stripped
/// first), with only whitespace between them — e.g. a primary key's
/// `ON CONFLICT …` clause, which the stamped schema never declares.
fn contains_sql_phrase(sql: &str, first: &str, second: &str) -> bool {
    let stripped = strip_sql_comments(sql);
    let chars: Vec<char> = stripped.chars().collect();
    let mut i = 0usize;
    let mut prev: Option<(String, usize)> = None; // (lowercased word, end index)
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' || c == '"' || c == '`' || c == '[' {
            let close = if c == '[' { ']' } else { c };
            i += 1;
            while i < chars.len() {
                let ch = chars[i];
                i += 1;
                if ch == close {
                    if close != ']' && chars.get(i) == Some(&close) {
                        i += 1;
                        continue;
                    }
                    break;
                }
            }
            prev = None;
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if word.eq_ignore_ascii_case(second) {
                if let Some((prev_word, prev_end)) = &prev {
                    let gap_is_whitespace =
                        chars[*prev_end..start].iter().all(|g| g.is_whitespace());
                    if prev_word.eq_ignore_ascii_case(first) && gap_is_whitespace {
                        return true;
                    }
                }
            }
            prev = Some((word, i));
            continue;
        }
        if !c.is_whitespace() {
            prev = None;
        }
        i += 1;
    }
    false
}

/// Normalizes a predicate fragment for equality comparison: comments
/// stripped, whitespace removed, and characters outside string
/// literals uppercased (string contents stay verbatim).
fn normalize_sql_predicate(predicate: &str) -> String {
    let stripped = strip_sql_comments(predicate);
    let mut out = String::with_capacity(stripped.len());
    let mut in_str = false;
    let mut chars = stripped.chars().peekable();
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    out.push(chars.next().expect("peeked quote"));
                } else {
                    in_str = false;
                }
            }
            continue;
        }
        if c == '\'' {
            in_str = true;
            out.push(c);
        } else if !c.is_whitespace() {
            out.push(c.to_ascii_uppercase());
        }
    }
    out
}

/// Whether a database stamped at [`SCHEMA_VERSION`] actually carries the
/// full stamped schema: every expected table, every [`EXPECTED_COLUMNS`]
/// column with the right type affinity, NOT NULL/DEFAULT shape and
/// (comment-stripped) collation, no extra columns, every primary key (via
/// `PRAGMA table_xinfo`'s `pk` positions *and* its unique `pk`-origin
/// index in `PRAGMA index_list`), no extra unique indexes or triggers on
/// stamped tables, every expected index with the right uniqueness,
/// origin, columns and (normalized) partial-index WHERE predicate
/// (`index_list` + `index_xinfo`), and the stamped foreign key including
/// its `ON UPDATE`/`MATCH` actions.
/// The stamp alone used to be trusted after only a table-presence
/// check, so a v4 database with a dropped column or index
/// (corruption, a partial manual edit) passed `migrate` untouched and
/// failed later queries instead. Missing tables/columns/indexes route
/// `migrate` into the heal path below (create missing tables, add
/// missing columns, recreate indexes, re-stamp); missing/altered
/// primary keys, unique indexes, column types or index definitions on
/// existing tables are [`SchemaIntact::IdentityDefect`] — the heal
/// path cannot restore those in place, so `migrate` fails closed.
fn stamped_schema_check(conn: &Connection) -> rusqlite::Result<SchemaIntact> {
    // Full scan: healable findings (missing tables/columns/indexes) are
    // *collected* in `healable` and scanning continues, so an identity
    // defect hiding behind an earlier healable gap is still found —
    // a defect wins over any healable present. (The old early returns
    // on the first healable gap let e.g. a missing index mask a wrong
    // index definition later in the list, and `migrate` then healed
    // and re-stamped over the defect.) A defect may still return
    // immediately once found: its verdict cannot change.
    let missing_tables = missing_stamped_tables(conn)?;
    let mut healable = !missing_tables.is_empty();
    // Primary keys + their unique autoindexes first: a defect here is
    // unhealable, and it outranks a merely-missing column (a missing
    // *PK* column is a defect, not an `ADD COLUMN` heal).
    for (table, pk_columns) in EXPECTED_PRIMARY_KEYS {
        if missing_tables.contains(&table.to_ascii_lowercase()) {
            continue;
        }
        let columns = table_xinfo(conn, table)?;
        for (position, expected) in pk_columns.iter().enumerate() {
            let position = position as i64 + 1;
            match columns
                .iter()
                .find(|(name, ..)| name.eq_ignore_ascii_case(expected))
            {
                Some((_, _, pk, _, _, _)) if *pk == position => {}
                Some((name, _, pk, _, _, _)) => {
                    return Ok(SchemaIntact::IdentityDefect(format!(
                        "table {table} primary key column {name} is at position {pk}, expected {position}"
                    )));
                }
                None => {
                    return Ok(SchemaIntact::IdentityDefect(format!(
                        "table {table} is missing its primary key column {expected}"
                    )));
                }
            }
        }
        // Exact PK membership + no hidden/generated columns: no column
        // outside the expected key may carry a `pk` position, and no
        // column of a stamped table may be hidden (`table_xinfo`
        // `hidden != 0` — the stamped schema has only normal columns;
        // a generated column alters reads/writes the heal path's
        // `ADD COLUMN` cannot undo).
        for (name, _, pk, hidden, _, _) in &columns {
            // No extra columns: the stamped schema's column list for
            // this table is exactly `EXPECTED_COLUMNS` — an added
            // column is an altered identity the heal path (which only
            // ever adds missing expected columns) cannot undo.
            if !EXPECTED_COLUMNS
                .iter()
                .any(|(t, c, _)| t.eq_ignore_ascii_case(table) && c.eq_ignore_ascii_case(name))
            {
                return Ok(SchemaIntact::IdentityDefect(format!(
                    "table {table} has an unexpected extra column {name}"
                )));
            }
            if *hidden != 0 {
                return Ok(SchemaIntact::IdentityDefect(format!(
                    "table {table} column {name} is hidden/generated (hidden={hidden}), \
                     expected a normal column"
                )));
            }
            if *pk > 0
                && !pk_columns
                    .iter()
                    .any(|expected| expected.eq_ignore_ascii_case(name))
            {
                return Ok(SchemaIntact::IdentityDefect(format!(
                    "table {table} column {name} unexpectedly carries primary key position {pk}"
                )));
            }
        }
        let indexes = index_list(conn, table)?;
        // No extra UNIQUE-constraint autoindex: the stamped schema
        // declares uniqueness only through primary keys (origin `pk`),
        // so an origin-`u` autoindex is an altered identity (a `UNIQUE`
        // column constraint added in place) the heal path cannot drop.
        if let Some((extra_name, _, _, _)) = indexes
            .iter()
            .find(|(_, _, origin, _)| origin.eq_ignore_ascii_case("u"))
        {
            return Ok(SchemaIntact::IdentityDefect(format!(
                "table {table} has an unexpected unique autoindex {extra_name} \
                 (origin 'u'); the stamped schema has no UNIQUE constraints"
            )));
        }
        // No extra unique indexes of any origin: expected indexes are
        // non-unique `CREATE INDEX`es (verified in the index loop
        // below) and uniqueness otherwise comes only from the PK
        // autoindex — a spliced `CREATE UNIQUE INDEX` on a stamped
        // table is an altered identity the heal path cannot drop.
        if let Some((extra_name, _, origin, _)) =
            indexes.iter().find(|(name, unique, origin, _)| {
                *unique == 1
                    && !origin.eq_ignore_ascii_case("pk")
                    && !EXPECTED_INDEXES.iter().any(|(n, t, _)| {
                        n.eq_ignore_ascii_case(name) && t.eq_ignore_ascii_case(table)
                    })
            })
        {
            return Ok(SchemaIntact::IdentityDefect(format!(
                "table {table} has an unexpected unique index {extra_name} \
                 (origin '{origin}'); the stamped schema has no unique indexes \
                 beyond primary keys"
            )));
        }
        // The PK's unique autoindex: origin `pk`, unique, non-partial,
        // covering exactly the expected columns in order (ascending,
        // BINARY, key-only — see `index_columns_defect`).
        let pk_index = indexes
            .into_iter()
            .find(|(_, _, origin, _)| origin.eq_ignore_ascii_case("pk"));
        match pk_index {
            Some((index_name, unique, _, partial)) if unique == 1 => {
                if partial != 0 {
                    return Ok(SchemaIntact::IdentityDefect(format!(
                        "table {table} primary key index {index_name} is partial, \
                         expected a full index"
                    )));
                }
                let indexed = index_columns(conn, &index_name)?;
                let expected: Vec<String> = pk_columns.iter().map(|c| c.to_string()).collect();
                if let Some(defect) = index_columns_defect(&index_name, &indexed, &expected) {
                    return Ok(SchemaIntact::IdentityDefect(format!(
                        "table {table} primary key index {index_name}: {defect}"
                    )));
                }
            }
            Some(_) => {
                return Ok(SchemaIntact::IdentityDefect(format!(
                    "table {table} primary key index is not unique"
                )));
            }
            None => {
                return Ok(SchemaIntact::IdentityDefect(format!(
                    "table {table} has no primary key index"
                )));
            }
        }
    }
    for (table, column, definition) in EXPECTED_COLUMNS {
        // Case-insensitive column-name match (see
        // `stamped_schema_tables_exist`), with the declared type's
        // affinity verified against the expected definition.
        let declared: Option<(String, i64, i64, Option<String>)> = conn
            .query_row(
                "SELECT type, hidden, \"notnull\", dflt_value \
                 FROM pragma_table_xinfo(?1) WHERE name = ?2 COLLATE NOCASE",
                [table, column],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?;
        match declared {
            // Collect and keep scanning (see the full-scan note above):
            // a later column/index defect still wins over this gap.
            None => healable = true,
            Some((_, hidden, _, _)) if hidden != 0 => {
                return Ok(SchemaIntact::IdentityDefect(format!(
                    "table {table} column {column} is hidden/generated \
                     (hidden={hidden}), expected a normal column"
                )));
            }
            Some((declared, _, _, _)) if !type_affinity_matches(&declared, definition) => {
                return Ok(SchemaIntact::IdentityDefect(format!(
                    "table {table} column {column} has type '{declared}', \
                     expected a {}-affinity type",
                    definition.split_whitespace().next().unwrap_or_default()
                )));
            }
            Some((_, _, notnull, ref dflt)) => {
                // NOT NULL / DEFAULT shape: must match the stamped
                // declaration (or the heal-path definition that
                // `ADD COLUMN` would have written — see
                // `expected_column_shapes`). A dropped NOT NULL or an
                // altered default changes insert semantics the heal
                // path cannot rewrite in place.
                let actual_shape = (notnull != 0, dflt.as_deref().map(normalize_default_expr));
                let expected_shapes = expected_column_shapes(table, column, definition);
                if !expected_shapes.contains(&actual_shape) {
                    return Ok(SchemaIntact::IdentityDefect(format!(
                        "table {table} column {column} has notnull={notnull} \
                         dflt_value={:?}, expected one of {expected_shapes:?}",
                        dflt
                    )));
                }
            }
        }
        // Column collation: the stamped schema declares none (the
        // BINARY default everywhere), so a declared non-BINARY
        // collation on an expected column (read from the stored
        // definition, see `declared_column_collation`) is an altered
        // identity the heal path cannot rewrite in place.
        if declared.is_some() {
            if let Some(collation) = declared_column_collation(conn, table, column)? {
                if !collation.eq_ignore_ascii_case("BINARY") {
                    return Ok(SchemaIntact::IdentityDefect(format!(
                        "table {table} column {column} has collation '{collation}', \
                         expected the BINARY default"
                    )));
                }
            }
        }
    }
    for (index, table, expected_columns) in EXPECTED_INDEXES {
        // `PRAGMA index_list` takes a table name, not a bound parameter;
        // both values come from the const list above, never user input.
        let found = index_list(conn, table)?
            .into_iter()
            .find(|(name, _, _, _)| name.eq_ignore_ascii_case(index));
        match found {
            None => healable = true,
            Some((actual_name, unique, origin, partial)) => {
                if unique != 0 || !origin.eq_ignore_ascii_case("c") {
                    return Ok(SchemaIntact::IdentityDefect(format!(
                        "index {index} on {table} has unique={unique} origin='{origin}', \
                         expected a non-unique CREATE INDEX"
                    )));
                }
                // Partial flag: `idx_photos_unused_fifo` is the one
                // stamped partial index (`WHERE file_present = 1 AND
                // last_shown_at IS NULL` in `indexes_sql`); dropping
                // its `WHERE` (or adding one to a full index) changes
                // which rows the index covers — a different index the
                // heal path's `CREATE INDEX IF NOT EXISTS` cannot fix.
                let expected_partial = i64::from(*index == "idx_photos_unused_fifo");
                if partial != expected_partial {
                    return Ok(SchemaIntact::IdentityDefect(format!(
                        "index {index} on {table} has partial={partial}, \
                         expected partial={expected_partial}"
                    )));
                }
                // The WHERE predicate itself, normalized: the partial
                // flag alone would pass an index whose predicate was
                // altered in place (`file_present = 0`, dropped terms)
                // while keeping partial=1.
                let expected_predicate = (*index == "idx_photos_unused_fifo")
                    .then(|| normalize_sql_predicate("file_present = 1 AND last_shown_at IS NULL"));
                let index_sql: Option<String> = conn
                    .query_row(
                        "SELECT sql FROM sqlite_master WHERE type = 'index' \
                         AND name = ?1 COLLATE NOCASE",
                        [actual_name.as_str()],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten();
                let actual_predicate = index_sql.as_deref().and_then(index_where_predicate);
                if actual_predicate != expected_predicate {
                    return Ok(SchemaIntact::IdentityDefect(format!(
                        "index {index} on {table} has WHERE predicate {actual_predicate:?}, \
                         expected {expected_predicate:?}"
                    )));
                }
                let indexed = index_columns(conn, &actual_name)?;
                let expected: Vec<String> =
                    expected_columns.iter().map(|c| c.to_string()).collect();
                if let Some(defect) = index_columns_defect(&actual_name, &indexed, &expected) {
                    return Ok(SchemaIntact::IdentityDefect(format!(
                        "index {index} on {table}: {defect}"
                    )));
                }
            }
        }
    }
    // Definition-text identity on every stamped table: no `CHECK`
    // constraint unless expected (none are), no `STRICT`/`WITHOUT ROWID`
    // table suffix (the stamped tables declare none — a STRICT suffix
    // changes type enforcement and a WITHOUT ROWID suffix changes the
    // rowid/PK storage the heal path cannot undo), and no primary-key
    // `ON CONFLICT` clause (the stamped PKs declare none — a conflict
    // resolution action changes insert semantics in place). All three
    // read from the stored definition text, outside literals/quoted
    // identifiers and comments (see `contains_sql_keyword`).
    for (table, _pk_columns) in EXPECTED_PRIMARY_KEYS {
        if missing_tables.contains(&table.to_ascii_lowercase()) {
            continue;
        }
        let table_sql: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1 COLLATE NOCASE",
                [table],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        let Some(table_sql) = table_sql else {
            continue;
        };
        if contains_sql_keyword(&table_sql, "CHECK")
            && !EXPECTED_CHECKS
                .iter()
                .any(|(expected_table, _column)| expected_table.eq_ignore_ascii_case(table))
        {
            return Ok(SchemaIntact::IdentityDefect(format!(
                "table {table} has a CHECK constraint; the stamped schema declares none"
            )));
        }
        if create_table_suffix(&table_sql)
            .is_some_and(|suffix| contains_sql_keyword(&suffix, "STRICT"))
        {
            return Ok(SchemaIntact::IdentityDefect(format!(
                "table {table} has a STRICT suffix; the stamped schema declares none"
            )));
        }
        if create_table_suffix(&table_sql)
            .is_some_and(|suffix| contains_sql_phrase(&suffix, "WITHOUT", "ROWID"))
        {
            return Ok(SchemaIntact::IdentityDefect(format!(
                "table {table} has a WITHOUT ROWID suffix; the stamped schema declares none"
            )));
        }
        if contains_sql_phrase(&table_sql, "ON", "CONFLICT") {
            return Ok(SchemaIntact::IdentityDefect(format!(
                "table {table} has an ON CONFLICT clause; the stamped schema declares none"
            )));
        }
        // Foreign keys are forbidden on every stamped table except
        // `wallpaper_presets` (verified below): a spliced FK changes
        // referential behavior the heal path cannot drop in place.
        if !table.eq_ignore_ascii_case("wallpaper_presets") {
            let fks = foreign_key_list(conn, table)?;
            if !fks.is_empty() {
                return Ok(SchemaIntact::IdentityDefect(format!(
                    "table {table} has an unexpected foreign key {fks:?}; \
                     the stamped schema declares foreign keys only on wallpaper_presets"
                )));
            }
        }
    }
    // Foreign-key identity: `wallpaper_presets` is the one stamped
    // table carrying a foreign key (`wallpaper_id` →
    // `wallpaper_configs(wallpaper_id) ON DELETE CASCADE`, see
    // `tables_sql`). A missing or altered FK silently drops the
    // cascade the preset cleanup relies on, and `ALTER TABLE` cannot
    // add one in place — fail closed like the other identity defects.
    if !missing_tables.contains("wallpaper_presets") {
        let fks = foreign_key_list(conn, "wallpaper_presets")?;
        // `ON UPDATE`/`MATCH` are part of the FK identity too: the
        // stamped declaration carries neither, so both must read the
        // pragma defaults (`NO ACTION` / `NONE`) — an altered
        // `ON UPDATE CASCADE` changes referential behavior the heal
        // path cannot rewrite.
        let fk_ok = fks.len() == 1
            && fks[0].0.eq_ignore_ascii_case("wallpaper_configs")
            && fks[0].1.eq_ignore_ascii_case("wallpaper_id")
            && fks[0].2.eq_ignore_ascii_case("wallpaper_id")
            && fks[0].3.eq_ignore_ascii_case("CASCADE")
            && fks[0].4.eq_ignore_ascii_case("NO ACTION")
            && fks[0].5.eq_ignore_ascii_case("NONE");
        // MATCH is verified against the stored definition text (the
        // pragma reports NONE even for `MATCH FULL`, see
        // `contains_sql_keyword`): the stamped FK declares none.
        let fk_sql: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' \
                 AND name = 'wallpaper_presets' COLLATE NOCASE",
                [],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        // `DEFERRABLE` / `INITIALLY DEFERRED` text is rejected the
        // same way (the pragma does not report deferral either): the
        // stamped FK declares neither, and a deferred FK changes
        // referential timing in place.
        let fk_ok = fk_ok
            && fk_sql.as_deref().is_none_or(|sql| {
                !contains_sql_keyword(sql, "MATCH")
                    && !contains_sql_keyword(sql, "DEFERRABLE")
                    && !contains_sql_keyword(sql, "INITIALLY")
            });
        if !fk_ok {
            return Ok(SchemaIntact::IdentityDefect(format!(
                "table wallpaper_presets foreign key is missing or altered \
                 ({:?}), expected wallpaper_id REFERENCES \
                 wallpaper_configs(wallpaper_id) ON DELETE CASCADE",
                fks
            )));
        }
    }
    // No triggers on stamped tables: the stamped schema declares
    // none, and a trigger silently intercepts writes the heal path
    // cannot observe or undo — an altered identity, fail closed.
    {
        let mut stmt =
            conn.prepare("SELECT name, tbl_name FROM sqlite_master WHERE type = 'trigger'")?;
        let triggers: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        for (trigger_name, tbl_name) in triggers {
            if EXPECTED_PRIMARY_KEYS
                .iter()
                .any(|(table, _)| table.eq_ignore_ascii_case(&tbl_name))
            {
                return Ok(SchemaIntact::IdentityDefect(format!(
                    "table {tbl_name} has an unexpected trigger {trigger_name}; \
                     the stamped schema has no triggers"
                )));
            }
        }
    }
    Ok(if healable {
        SchemaIntact::Healable
    } else {
        SchemaIntact::Intact
    })
}

/// Whether a database stamped at [`SCHEMA_VERSION`] actually carries the
/// full stamped schema (see [`stamped_schema_check`]): missing or
/// altered definitions of any kind read as not intact.
#[allow(dead_code)] // test/diagnostic wrapper; `migrate` uses the detailed check
fn stamped_schema_is_intact(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(matches!(stamped_schema_check(conn)?, SchemaIntact::Intact))
}

fn schema_version_error(message: String) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
        Some(message),
    )
}

pub fn migrate(conn: &mut Connection) -> rusqlite::Result<()> {
    let version = user_version(conn)?;
    if version > SCHEMA_VERSION {
        // A database from a NEWER build: refusing beats silently
        // "migrating" it backwards / stamping it with this build's
        // older schema assumptions.
        return Err(schema_version_error(format!(
            "database schema version {version} is newer than this build supports ({SCHEMA_VERSION})"
        )));
    }
    if version == SCHEMA_VERSION {
        match stamped_schema_check(conn)? {
            SchemaIntact::Intact => {
                // Stamped current *and* verified: every expected table,
                // column, primary key and index definition matches, so
                // the stamp can be trusted as-is.
                return Ok(());
            }
            SchemaIntact::IdentityDefect(defect) => {
                // Fail closed: a missing/altered primary key, unique
                // index, column type or index definition on an
                // existing table cannot be restored by the heal path
                // below (`ADD COLUMN` cannot add a primary key,
                // `CREATE TABLE IF NOT EXISTS` cannot fix an existing
                // table, `CREATE INDEX IF NOT EXISTS` cannot fix a
                // wrong-definition index), so healing would silently
                // re-stamp a schema that still is not the stamped one.
                return Err(schema_version_error(format!(
                    "database schema is stamped at version {SCHEMA_VERSION} but its \
                     identity definitions are missing or altered ({defect}); \
                     refusing to heal in place — restore the database from a \
                     backup or recreate it"
                )));
            }
            SchemaIntact::Healable => {}
        }
    }
    // Stamped current but the schema is not intact (missing table/column/
    // index): fall through to the heal path below — the transaction
    // re-creates missing tables, adds missing `EXPECTED_COLUMNS`, and
    // recreates indexes — rather than erroring on a healable database or
    // trusting a stamp its schema does not back.
    let tx = conn.transaction()?;
    tx.execute_batch(TABLES_SQL)?;
    for (table, column, definition) in EXPECTED_COLUMNS {
        // Case-insensitive presence (matching `stamped_schema_is_intact`):
        // a case-variant column must not be re-added under a second
        // spelling, which SQLite rejects as a duplicate.
        let present: i64 = tx.query_row(
            "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2 COLLATE NOCASE",
            [table, column],
            |r| r.get(0),
        )?;
        if present == 0 {
            tx.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} {definition}"
            ))?;
        }
    }
    tx.execute_batch(INDEXES_SQL)?;
    // Fail closed in this same session before stamping: re-run the full
    // stamped-schema check inside the heal transaction. A defect the
    // pre-heal scan could not see (an older-version database whose
    // existing tables carry altered PK/type/index definitions the heal
    // cannot repair in place) must abort here — dropping the
    // transaction unstamped — instead of being stamped over as if the
    // healed schema were the stamped one.
    match stamped_schema_check(&tx)? {
        SchemaIntact::Intact => {}
        SchemaIntact::Healable => {
            return Err(schema_version_error(format!(
                "database schema heal did not restore the stamped \
                 version {SCHEMA_VERSION} schema in this session; \
                 refusing to stamp it — restore the database from a \
                 backup or recreate it"
            )));
        }
        SchemaIntact::IdentityDefect(defect) => {
            return Err(schema_version_error(format!(
                "database schema identity definitions are missing or \
                 altered ({defect}); refusing to heal in place — \
                 restore the database from a backup or recreate it"
            )));
        }
    }
    tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
    tx.commit()
}

pub fn open_and_initialize_db(db_path: &Path) -> rusqlite::Result<Connection> {
    if let Some(parent) = db_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Orphaned migration-backup temps never publish; sweep them on every
    // open (not only when a migration is pending) so they cannot accumulate.
    sweep_stale_backup_temps(db_path);
    let mut conn = Connection::open(db_path)?;
    // Connection-level settings cannot run inside the migration transaction.
    conn.execute_batch(PRAGMAS_SQL)?;
    let version = user_version(&conn)?;
    if version < SCHEMA_VERSION && has_user_tables(&conn)? {
        // Propagated: without a complete pre-migration snapshot the migration
        // must not run; the database stays at the old version (and no partial
        // backup was published) so the next open retries the backup.
        backup_before_migration(&conn, db_path, version)?;
    }
    migrate(&mut conn)?;
    Ok(conn)
}

/// Upper bound for a non-zero rotation interval (24 h, the UI's largest preset). `0` keeps
/// its "never (manual only)" meaning; anything larger is clamped so a stored/IPC value
/// cannot overflow the scheduler's `checked_add` and silently never rotate.
pub const MAX_ROTATION_INTERVAL_SECONDS: u64 = 24 * 60 * 60;
/// Smallest accepted non-zero rotation interval (5 minutes — every rotation may
/// download a new photo, so shorter intervals are raised rather than honoured).
/// Mirrors `MIN_PHOTO_ROTATION_INTERVAL_SECONDS` in the app crate's `state.rs`.
pub const MIN_ROTATION_INTERVAL_SECONDS: u64 = 5 * 60;

/// Clamps a rotation interval: `0` preserved ("manual only"), non-zero values raised
/// to [`MIN_ROTATION_INTERVAL_SECONDS`] and capped at
/// [`MAX_ROTATION_INTERVAL_SECONDS`].
pub fn clamp_rotation_interval_seconds(seconds: u64) -> u64 {
    if seconds == 0 {
        0
    } else {
        seconds.clamp(MIN_ROTATION_INTERVAL_SECONDS, MAX_ROTATION_INTERVAL_SECONDS)
    }
}

fn de_rotation_interval<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(clamp_rotation_interval_seconds(u64::deserialize(
        deserializer,
    )?))
}

fn de_max_cache_bytes<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(clamp_max_cache_bytes(u64::deserialize(deserializer)?))
}

/// Transition-duration clamp mirroring [`AppSettings::sanitize`]:
/// finite values clamp to [0.3, 3.0], non-finite (overflow literals)
/// fall back to the 1.2 default.
fn clamp_transition_duration_seconds(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.3, 3.0)
    } else {
        1.2
    }
}

fn de_transition_duration_seconds<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(clamp_transition_duration_seconds(f32::deserialize(
        deserializer,
    )?))
}

/// Downloads-per-day clamp mirroring [`AppSettings::sanitize`]: `0`
/// (unlimited) preserved, positive values capped at the daily max.
fn clamp_photo_downloads_per_day(value: u32) -> u32 {
    if value == 0 {
        0
    } else {
        value.min(MAX_PHOTO_DOWNLOADS_PER_DAY)
    }
}

fn de_photo_downloads_per_day<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(clamp_photo_downloads_per_day(u32::deserialize(
        deserializer,
    )?))
}

/// Most per-monitor caption entries retained (realistic display counts are single digits).
pub const MAX_PHOTO_CAPTION_MONITORS: usize = 64;
/// Longest monitor id retained in `photo_caption_by_monitor`.
pub const MAX_PHOTO_CAPTION_KEY_CHARS: usize = 256;

/// Drops caption entries with empty/overlong/control-character keys and any beyond
/// [`MAX_PHOTO_CAPTION_MONITORS`], so an unbounded stored map cannot grow without limit.
/// Whitespace-only keys are dropped too: they are not real monitor ids, and counting
/// them would let junk entries exhaust the cap ahead of real ones. Keys are
/// trimmed first: a padded key (`" mon1 "`) kept verbatim is valid yet
/// unmatchable (lookups use the real monitor id) and would crowd the cap
/// ahead of real entries — padded/clean spellings of one id dedupe to a
/// single trimmed entry.
pub fn sanitize_photo_caption_by_monitor(
    map: std::collections::BTreeMap<String, PhotoCaptionParts>,
) -> std::collections::BTreeMap<String, PhotoCaptionParts> {
    let mut out: std::collections::BTreeMap<String, PhotoCaptionParts> =
        std::collections::BTreeMap::new();
    for (key, parts) in map {
        let key = key.trim().to_string();
        if key.is_empty()
            || key.chars().count() > MAX_PHOTO_CAPTION_KEY_CHARS
            || key.chars().any(char::is_control)
            || out.contains_key(&key)
        {
            continue;
        }
        out.insert(key, parts);
        if out.len() >= MAX_PHOTO_CAPTION_MONITORS {
            break;
        }
    }
    out
}

fn de_photo_caption_by_monitor<'de, D>(
    deserializer: D,
) -> Result<std::collections::BTreeMap<String, PhotoCaptionParts>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Visitor;
    struct CappedMap;
    impl<'de> Visitor<'de> for CappedMap {
        type Value = std::collections::BTreeMap<String, PhotoCaptionParts>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map of monitor id to caption parts")
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(std::collections::BTreeMap::new())
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(std::collections::BTreeMap::new())
        }
        // Array/scalar stored forms (a hand-edited or older-build blob)
        // read as an empty map instead of rejecting the whole
        // AppSettings: elements are consumed and discarded.
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut access: A,
        ) -> Result<Self::Value, A::Error> {
            while access.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(std::collections::BTreeMap::new())
        }
        fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
            Ok(std::collections::BTreeMap::new())
        }
        fn visit_i64<E: serde::de::Error>(self, _v: i64) -> Result<Self::Value, E> {
            Ok(std::collections::BTreeMap::new())
        }
        fn visit_u64<E: serde::de::Error>(self, _v: u64) -> Result<Self::Value, E> {
            Ok(std::collections::BTreeMap::new())
        }
        fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
            Ok(std::collections::BTreeMap::new())
        }
        fn visit_str<E: serde::de::Error>(self, _v: &str) -> Result<Self::Value, E> {
            Ok(std::collections::BTreeMap::new())
        }
        fn visit_string<E: serde::de::Error>(self, _v: String) -> Result<Self::Value, E> {
            Ok(std::collections::BTreeMap::new())
        }
        fn visit_bytes<E: serde::de::Error>(self, _v: &[u8]) -> Result<Self::Value, E> {
            Ok(std::collections::BTreeMap::new())
        }
        fn visit_byte_buf<E: serde::de::Error>(self, _v: Vec<u8>) -> Result<Self::Value, E> {
            Ok(std::collections::BTreeMap::new())
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut access: A,
        ) -> Result<Self::Value, A::Error> {
            let mut map = std::collections::BTreeMap::new();
            // Read the key first and only parse the value for keys that pass
            // the sanitize rules: `next_entry` parses values eagerly, so a
            // malformed part under a whitespace/control/overlong key (or past
            // the cap) rejected the whole settings object even though that
            // entry would have been dropped anyway. Invalid-key entries are
            // skipped via `IgnoredAny` so one bad part cannot discard the
            // valid monitors' captions (or, at load, every other setting).
            while let Some(key) = access.next_key::<String>()? {
                // Trim first (mirroring `sanitize_photo_caption_by_monitor`):
                // a padded key kept verbatim is unmatchable by the real
                // monitor id, and padded duplicates of one id must not
                // crowd the cap as separate entries.
                let trimmed = key.trim().to_string();
                let valid = map.len() < MAX_PHOTO_CAPTION_MONITORS
                    && !trimmed.is_empty()
                    && trimmed.chars().count() <= MAX_PHOTO_CAPTION_KEY_CHARS
                    && !trimmed.chars().any(char::is_control)
                    && !map.contains_key(&trimmed);
                if valid {
                    let value = access.next_value::<PhotoCaptionParts>()?;
                    map.insert(trimmed, value);
                } else {
                    let _ = access.next_value::<serde::de::IgnoredAny>()?;
                }
            }
            Ok(map)
        }
    }
    // `deserialize_any` so an explicit JSON `null` stored map reads as empty instead of
    // rejecting the whole settings object.
    deserializer.deserialize_any(CappedMap)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    #[serde(deserialize_with = "de_rotation_interval")]
    pub rotation_interval_seconds: u64,
    pub transition_type: String,
    #[serde(deserialize_with = "de_transition_duration_seconds")]
    pub transition_duration_seconds: f32,
    pub skip_mismatched_orientation: bool,
    pub default_fit_mode: String,
    pub exhaustion_auto_reset: bool,
    #[serde(deserialize_with = "de_max_cache_bytes")]
    pub max_photo_cache_bytes: u64,
    pub fps_cap: serde_json::Value,
    pub quality_preset: String,
    pub pause_on_fullscreen: bool,
    pub pause_on_maximized: bool,
    pub battery_policy: String,
    pub launch_at_login: bool,
    #[serde(default)]
    pub sync_lock_screen: bool,
    /// `"independent"` (each display has its own wallpaper) or `"span"` (one wallpaper across
    /// the union of all displays).
    #[serde(default = "default_multi_monitor_mode")]
    pub multi_monitor_mode: String,
    /// Global shortcut (Tauri accelerator) for "Next wallpaper"; empty = disabled.
    #[serde(default = "default_next_hotkey")]
    pub next_hotkey: String,
    /// Global shortcut (Tauri accelerator) for "Pause / Resume"; empty = disabled.
    #[serde(default = "default_pause_hotkey")]
    pub pause_hotkey: String,
    /// GPU that draws photos and scenes: `"auto"` (default: the GPU the displays are connected
    /// to), `"integrated"`, `"dedicated"`, or `"adapter:<name>"` for one specific adapter. A
    /// choice that is not present falls back to the next best GPU.
    #[serde(default = "default_render_gpu")]
    pub render_gpu: String,
    /// Windows: the primary display's wallpaper sets the Windows accent color from its
    /// `schemecolor` (Wallpaper Engine's "Adjust Windows color").
    #[serde(default = "default_adjust_windows_color")]
    pub adjust_windows_color: bool,
    /// Photos API: new photos downloaded per day at most (`0` = unlimited). Rotation reuses
    /// photos already on disk once the day's budget is spent.
    #[serde(
        default = "default_photo_downloads_per_day",
        deserialize_with = "de_photo_downloads_per_day"
    )]
    pub photo_downloads_per_day: u32,
    /// Photo caption: clock and date in the bottom-left corner.
    #[serde(default)]
    pub photo_show_time: bool,
    /// Photo caption: album name in the bottom-right corner.
    #[serde(default)]
    pub photo_show_album: bool,
    /// Photo caption: camera settings (EXIF) under the album name.
    #[serde(default)]
    pub photo_show_exif: bool,
    /// Photo caption per display (`monitor id -> parts`). A display without an entry uses
    /// `photo_show_time` / `photo_show_album` / `photo_show_exif`.
    #[serde(default, deserialize_with = "de_photo_caption_by_monitor")]
    pub photo_caption_by_monitor: std::collections::BTreeMap<String, PhotoCaptionParts>,
    /// Windows accent color while the primary display shows photos (with
    /// `adjust_windows_color` on): `""` leaves it alone, `"auto"` matches each photo, or a
    /// `"#rrggbb"` color.
    #[serde(default)]
    pub photo_scheme_color: String,
}

/// Which parts of the photo caption one display shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhotoCaptionParts {
    #[serde(default)]
    pub time: bool,
    #[serde(default)]
    pub album: bool,
    #[serde(default)]
    pub exif: bool,
}

pub const DEFAULT_PHOTO_DOWNLOADS_PER_DAY: u32 = 48;
pub const MAX_PHOTO_DOWNLOADS_PER_DAY: u32 = 50;

fn default_photo_downloads_per_day() -> u32 {
    DEFAULT_PHOTO_DOWNLOADS_PER_DAY
}

fn default_adjust_windows_color() -> bool {
    true
}

pub const DEFAULT_RENDER_GPU: &str = "auto";

fn default_render_gpu() -> String {
    DEFAULT_RENDER_GPU.into()
}

/// Windows adds Shift: AltGr is Ctrl+Alt there, so a Ctrl+Alt hotkey swallows AltGr+P on
/// keyboard layouts that type a character with it (Polish, some Nordic layouts).
#[cfg(not(target_os = "windows"))]
pub const DEFAULT_NEXT_HOTKEY: &str = "CmdOrCtrl+Alt+Right";
#[cfg(not(target_os = "windows"))]
pub const DEFAULT_PAUSE_HOTKEY: &str = "CmdOrCtrl+Alt+P";
#[cfg(target_os = "windows")]
pub const DEFAULT_NEXT_HOTKEY: &str = "CmdOrCtrl+Alt+Shift+Right";
#[cfg(target_os = "windows")]
pub const DEFAULT_PAUSE_HOTKEY: &str = "CmdOrCtrl+Alt+Shift+P";
/// Defaults of builds before the Windows change; [`LEGACY_HOTKEYS`] users get the new ones.
pub const LEGACY_HOTKEYS: (&str, &str) = ("CmdOrCtrl+Alt+Right", "CmdOrCtrl+Alt+P");

fn default_next_hotkey() -> String {
    DEFAULT_NEXT_HOTKEY.into()
}

fn default_pause_hotkey() -> String {
    DEFAULT_PAUSE_HOTKEY.into()
}

fn default_multi_monitor_mode() -> String {
    "independent".into()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            rotation_interval_seconds: 1800,
            transition_type: "liquid_glass".into(),
            transition_duration_seconds: 1.2,
            skip_mismatched_orientation: true,
            default_fit_mode: "fill".into(),
            exhaustion_auto_reset: true,
            max_photo_cache_bytes: DEFAULT_MAX_CACHE_BYTES,
            fps_cap: serde_json::json!(60),
            quality_preset: "high".into(),
            pause_on_fullscreen: true,
            pause_on_maximized: false,
            battery_policy: "pause_animations".into(),
            launch_at_login: false,
            sync_lock_screen: false,
            multi_monitor_mode: default_multi_monitor_mode(),
            next_hotkey: default_next_hotkey(),
            pause_hotkey: default_pause_hotkey(),
            render_gpu: default_render_gpu(),
            adjust_windows_color: default_adjust_windows_color(),
            photo_downloads_per_day: default_photo_downloads_per_day(),
            photo_show_time: false,
            photo_show_album: false,
            photo_show_exif: false,
            photo_caption_by_monitor: Default::default(),
            photo_scheme_color: String::new(),
        }
    }
}

impl AppSettings {
    /// Applies the core-owned bounds that deserialization also enforces, for values built
    /// as struct literals (which bypass serde): transition-duration clamp (non-finite →
    /// default), rotation-interval cap, cache-budget clamp,
    /// per-monitor caption caps, and the canonical settings enums the app layer relies on —
    /// legacy spellings map to their canonical names (battery `"continue"` →
    /// `"continue_playing"`, never `"pause_animations"`; transition `"smooth_crossfade"` →
    /// `"crossfade"`, `"liquid_glass_morph"` → `"liquid_glass"`) and unknown values fall
    /// back to the documented defaults (`"pause_animations"` / `"liquid_glass"`, matching
    /// [`AppSettings::default`]) rather than to a behavior-changing value.
    pub fn sanitize(&mut self) {
        // Transition duration bounds, mirroring the app layer's renderer
        // clamp (`truongpaper_renderer::clamp_transition_duration`, which
        // state.rs applies on top): core has no renderer dependency, so
        // the same [0.3, 3.0] range and 1.2 default are spelled out here.
        // Without this bound a struct-literal or salvaged value (e.g. an
        // overflow literal deserialized as infinity) survived core
        // sanitize unbounded for core-only consumers.
        self.transition_duration_seconds = if self.transition_duration_seconds.is_finite() {
            self.transition_duration_seconds.clamp(0.3, 3.0)
        } else {
            1.2
        };
        self.rotation_interval_seconds =
            clamp_rotation_interval_seconds(self.rotation_interval_seconds);
        self.max_photo_cache_bytes = clamp_max_cache_bytes(self.max_photo_cache_bytes);
        // 0 means unlimited; positive values are capped (mirrors the app layer's
        // `sanitize_settings`, so core-only consumers cannot exceed the daily max).
        if self.photo_downloads_per_day > 0 {
            self.photo_downloads_per_day = self
                .photo_downloads_per_day
                .min(MAX_PHOTO_DOWNLOADS_PER_DAY);
        }
        self.photo_caption_by_monitor =
            sanitize_photo_caption_by_monitor(std::mem::take(&mut self.photo_caption_by_monitor));
        match self.battery_policy.as_str() {
            "continue" => self.battery_policy = "continue_playing".into(),
            "continue_playing" | "pause_animations" | "switch_to_photo" => {}
            _ => self.battery_policy = "pause_animations".into(),
        }
        match self.transition_type.as_str() {
            "smooth_crossfade" => self.transition_type = "crossfade".into(),
            "liquid_glass_morph" => self.transition_type = "liquid_glass".into(),
            "crossfade" | "blur_dissolve" | "liquid_glass" => {}
            _ => self.transition_type = "liquid_glass".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db_path(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "truongpaper-core-mig-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("truongpaper.db")
    }

    #[test]
    fn caption_deserializer_skips_malformed_values_under_invalid_keys() {
        // Malformed parts under keys the sanitize rules drop (whitespace,
        // control-char, overlong) must not reject the whole settings object:
        // the value is never parsed for those entries. A malformed part
        // under a *valid* key still rejects.
        let overlong = "x".repeat(MAX_PHOTO_CAPTION_KEY_CHARS + 1);
        let mut captions = serde_json::Map::new();
        captions.insert("   ".into(), serde_json::json!({"time": "yes"}));
        captions.insert("MON\tBAD".into(), serde_json::json!(42));
        captions.insert(overlong, serde_json::json!("nope"));
        captions.insert(
            "MONITOR-1".into(),
            serde_json::json!({"time": true, "album": false}),
        );
        let mut value = serde_json::to_value(AppSettings::default()).unwrap();
        value.as_object_mut().unwrap().insert(
            "photoCaptionByMonitor".into(),
            serde_json::Value::Object(captions),
        );
        let settings: AppSettings = serde_json::from_value(value).unwrap();
        let keys: Vec<&String> = settings.photo_caption_by_monitor.keys().collect();
        assert_eq!(keys, vec!["MONITOR-1"]);
        assert!(settings.photo_caption_by_monitor["MONITOR-1"].time);
        let mut bad = serde_json::to_value(AppSettings::default()).unwrap();
        bad.as_object_mut().unwrap().insert(
            "photoCaptionByMonitor".into(),
            serde_json::json!({"MONITOR-1": {"time": "yes"}}),
        );
        assert!(serde_json::from_value::<AppSettings>(bad).is_err());
    }

    #[test]
    fn caption_keys_are_trimmed_and_deduped_in_sanitize_and_deserialize() {
        let parts = PhotoCaptionParts {
            time: true,
            album: false,
            exif: false,
        };
        let mut map = std::collections::BTreeMap::new();
        map.insert("  MONITOR-1  ".to_string(), parts.clone());
        map.insert("MONITOR-1".to_string(), parts.clone());
        map.insert("MONITOR-2\t".to_string(), parts);
        let out = sanitize_photo_caption_by_monitor(map);
        let keys: Vec<&String> = out.keys().collect();
        assert_eq!(keys, vec!["MONITOR-1", "MONITOR-2"]);

        // Same normalization on the deserialize path (JSON object keys
        // are distinct as spelled, so both spellings arrive).
        let mut value = serde_json::to_value(AppSettings::default()).unwrap();
        value.as_object_mut().unwrap().insert(
            "photoCaptionByMonitor".into(),
            serde_json::json!({
                "  MONITOR-1  ": {"time": true, "album": false},
                "MONITOR-1": {"time": false, "album": true}
            }),
        );
        let settings: AppSettings = serde_json::from_value(value).unwrap();
        assert_eq!(settings.photo_caption_by_monitor.len(), 1);
        assert!(settings.photo_caption_by_monitor.contains_key("MONITOR-1"));
    }

    fn columns(conn: &Connection, table: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info(?1)")
            .unwrap();
        stmt.query_map([table], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn old_minimal_database_is_migrated_in_place() {
        let path = temp_db_path("old");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE photos_cache (id TEXT PRIMARY KEY, file_path TEXT NOT NULL);
                 INSERT INTO photos_cache VALUES ('a', 'wallpapers/photos/a.jpg');
                 CREATE TABLE settings (key TEXT PRIMARY KEY);",
            )
            .unwrap();
        }
        let conn = open_and_initialize_db(&path).unwrap();
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        for (table, column, _) in EXPECTED_COLUMNS {
            assert!(
                columns(&conn, table).iter().any(|c| c == column),
                "{table}.{column} missing after migration"
            );
        }
        let row = get_cached_photo(&conn, "a").unwrap().expect("row kept");
        assert_eq!(row.file_path, "wallpapers/photos/a.jpg");
        assert!(row.file_present && !row.is_favorite);
        assert_eq!(row.last_shown_at, None);
        // Normal queries work.
        let filter = PhotoFilter::default();
        assert_eq!(count_unused_in_queue(&conn, &filter).unwrap(), 1);
        set_favorite(&conn, "a", true).unwrap();
        assert!(list_favorite_photos(&conn, Path::new("/x")).unwrap().len() == 1);
        // The pre-migration snapshot exists and is untouched by the new columns.
        let backup = path.with_file_name("truongpaper.db.bak-v0");
        assert!(backup.exists());
        let old = Connection::open(&backup).unwrap();
        assert_eq!(columns(&old, "photos_cache").len(), 2);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn v1_database_migrates_to_v2_and_keeps_data() {
        let path = temp_db_path("v1");
        {
            // A v1 database: only the original tables exist.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE playlists (
                    playlist_id TEXT PRIMARY KEY, name TEXT NOT NULL, mode TEXT NOT NULL,
                    interval_seconds INTEGER NOT NULL DEFAULT 900,
                    items_json TEXT NOT NULL DEFAULT '[]', updated_at INTEGER NOT NULL);
                 INSERT INTO playlists (playlist_id, name, mode, updated_at) VALUES ('p', 'P', 'mixed', 1);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let conn = open_and_initialize_db(&path).unwrap();
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        assert!(columns(&conn, "playlists")
            .iter()
            .any(|c| c == "transition_json"));
        for table in ["wallpaper_favorites", "playlist_positions"] {
            assert!(!columns(&conn, table).is_empty(), "{table} missing");
        }
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM playlists", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        assert!(path.with_file_name("truongpaper.db.bak-v1").exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn invalid_preexisting_backup_is_replaced_and_valid_one_kept() {
        // Invalid (garbage) pre-existing .bak is replaced by a real snapshot.
        let path = temp_db_path("badbak");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE playlists (
                    playlist_id TEXT PRIMARY KEY, name TEXT NOT NULL, mode TEXT NOT NULL,
                    interval_seconds INTEGER NOT NULL DEFAULT 900,
                    items_json TEXT NOT NULL DEFAULT '[]', updated_at INTEGER NOT NULL);
                 INSERT INTO playlists (playlist_id, name, mode, updated_at) VALUES ('p', 'P', 'mixed', 1);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let backup = path.with_file_name("truongpaper.db.bak-v1");
        std::fs::write(&backup, b"garbage, not sqlite").unwrap();
        assert!(!backup_is_valid(&backup, 1));
        let conn = open_and_initialize_db(&path).unwrap();
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        assert!(
            backup_is_valid(&backup, 1),
            "invalid backup replaced via temp+rename"
        );
        let old = Connection::open(&backup).unwrap();
        let n: i64 = old
            .query_row("SELECT COUNT(*) FROM playlists", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());

        // A valid pre-existing .bak is the kept oldest snapshot, untouched.
        let path = temp_db_path("goodbak");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE playlists (
                    playlist_id TEXT PRIMARY KEY, name TEXT NOT NULL, mode TEXT NOT NULL,
                    interval_seconds INTEGER NOT NULL DEFAULT 900,
                    items_json TEXT NOT NULL DEFAULT '[]', updated_at INTEGER NOT NULL);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let backup = path.with_file_name("truongpaper.db.bak-v1");
        {
            let kept = Connection::open(&backup).unwrap();
            kept.execute_batch(
                "CREATE TABLE marker (x TEXT);
                 INSERT INTO marker VALUES ('kept');
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let kept_bytes = std::fs::read(&backup).unwrap();
        let conn = open_and_initialize_db(&path).unwrap();
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            kept_bytes,
            "valid backup kept"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_backup_to_live_db_is_replaced_with_a_distinct_copy() {
        let path = temp_db_path("linkbak");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE playlists (
                    playlist_id TEXT PRIMARY KEY, name TEXT NOT NULL, mode TEXT NOT NULL,
                    interval_seconds INTEGER NOT NULL DEFAULT 900,
                    items_json TEXT NOT NULL DEFAULT '[]', updated_at INTEGER NOT NULL);
                 INSERT INTO playlists (playlist_id, name, mode, updated_at) VALUES ('p', 'P', 'mixed', 1);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let backup = path.with_file_name("truongpaper.db.bak-v1");
        std::os::unix::fs::symlink(&path, &backup).unwrap();
        assert!(
            backup_is_valid(&backup, 1),
            "the symlink resolves to the valid live v1 file"
        );
        assert!(
            !backup_is_distinct_from_live(&backup, &path),
            "a backup resolving to the live DB is not a snapshot"
        );
        let conn = open_and_initialize_db(&path).unwrap();
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        // The backup path is now a distinct regular file holding the
        // pre-migration snapshot, not a link onto the migrated live DB.
        assert!(!backup.is_symlink());
        assert!(backup_is_distinct_from_live(&backup, &path));
        assert!(backup_is_valid(&backup, 1));
        let old = Connection::open(&backup).unwrap();
        assert_eq!(user_version(&old).unwrap(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_backup_to_temp_is_not_kept_as_the_snapshot() {
        // Slice-97 leg: the backup name is a symlink onto the publication
        // temp (`<db>.bak-v1.tmp-<pid>`) holding a valid stale v1
        // snapshot. The tmp-distinct gates must not keep it: keeping it
        // would report a snapshot that temp cleanup/rename then destroys
        // (and the keep-site `remove_file(&tmp)` would delete the very
        // file the backup resolves to). The publication below replaces
        // the alias with a distinct regular snapshot of the live v1 DB.
        let path = temp_db_path("linktmpbak");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE marker (x TEXT);
                 INSERT INTO marker VALUES ('live-v1');
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let dir = path.parent().unwrap();
        let tmp = dir.join(format!("truongpaper.db.bak-v1.tmp-{}", std::process::id()));
        {
            // A valid v1 snapshot planted at the temp name (stale).
            let stale = Connection::open(&tmp).unwrap();
            stale
                .execute_batch(
                    "CREATE TABLE marker (x TEXT);
                 INSERT INTO marker VALUES ('stale-tmp');
                 PRAGMA user_version = 1;",
                )
                .unwrap();
        }
        let backup = path.with_file_name("truongpaper.db.bak-v1");
        std::os::unix::fs::symlink(&tmp, &backup).unwrap();
        assert!(
            backup_is_valid(&backup, 1),
            "the alias resolves to the valid stale temp snapshot"
        );
        assert!(
            !paths_are_distinct_files(&backup, &tmp),
            "the backup alias resolves onto the temp itself"
        );
        let conn = open_and_initialize_db(&path).unwrap();
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        // The backup path is now a distinct regular file holding the
        // snapshot copied from the live DB — not the alias, not the
        // stale temp content, and the temp itself is gone (renamed).
        assert!(!backup.is_symlink());
        assert!(backup_is_distinct_from_live(&backup, &path));
        assert!(paths_are_distinct_files(&backup, &tmp));
        assert!(backup_is_valid(&backup, 1));
        assert!(!tmp.exists(), "publication temp was renamed, not kept");
        let old = Connection::open(&backup).unwrap();
        assert_eq!(user_version(&old).unwrap(), 1);
        let marker: String = old
            .query_row("SELECT x FROM marker", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            marker, "live-v1",
            "the kept snapshot is the live copy, not the stale temp the alias pointed at"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stamped_schema_intact_is_case_insensitive() {
        let path = temp_db_path("caseinsensitive");
        let conn = open_and_initialize_db(&path).unwrap();
        assert!(stamped_schema_is_intact(&conn).unwrap());
        // (A case-only *table* rename is rejected by SQLite itself, so
        // the table-name COLLATE check is exercised by the column and
        // index renames here plus the query form in the checker.)
        conn.execute_batch(
            "ALTER TABLE photos_cache RENAME COLUMN shuffle_order TO SHUFFLE_ORDER;
             DROP INDEX idx_photo_deck_order;
             CREATE INDEX IDX_PHOTO_DECK_ORDER ON photo_deck (filter_key, sort_order);",
        )
        .unwrap();
        assert!(
            stamped_schema_is_intact(&conn).unwrap(),
            "case-variant table/column/index names still satisfy the stamp"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn stale_backup_temps_are_swept_at_open() {
        let path = temp_db_path("sweep");
        {
            let _conn = open_and_initialize_db(&path).unwrap();
        }
        let dir = path.parent().unwrap();
        let stale = dir.join("truongpaper.db.bak-v0.tmp-999999");
        let own = dir.join(format!("truongpaper.db.bak-v0.tmp-{}", std::process::id()));
        let unrelated = dir.join("truongpaper.db.bak-v0.tmp-notapid");
        std::fs::write(&stale, b"x").unwrap();
        std::fs::write(&own, b"x").unwrap();
        std::fs::write(&unrelated, b"x").unwrap();
        {
            let _conn = open_and_initialize_db(&path).unwrap();
        }
        assert!(!stale.exists(), "other-pid temp swept");
        assert!(own.exists(), "own-pid temp kept");
        assert!(unrelated.exists(), "non-pid-tagged sibling untouched");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stamped_v4_with_missing_column_or_index_heals_instead_of_trusting_stamp() {
        let path = temp_db_path("stamped-heal");
        let mut conn = open_and_initialize_db(&path).unwrap();
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        // Corrupt the stamped schema in place: drop an expected index and
        // an expected column. The v4 stamp alone must not be trusted.
        conn.execute_batch(
            "DROP INDEX idx_photo_deck_order;
             ALTER TABLE photos_cache DROP COLUMN shuffle_order;",
        )
        .unwrap();
        assert!(!stamped_schema_is_intact(&conn).unwrap());
        migrate(&mut conn).unwrap();
        assert!(
            stamped_schema_is_intact(&conn).unwrap(),
            "healed schema verifies"
        );
        assert!(columns(&conn, "photos_cache")
            .iter()
            .any(|c| c == "shuffle_order"));
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_photo_deck_order'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "dropped index recreated by the heal path");
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn stamped_db_missing_pk_or_wrong_index_definition_fails_closed() {
        // Missing primary key on a stamped table: the heal path cannot
        // restore it in place, so migrate must error (clearly) instead
        // of re-stamping over it.
        let path = temp_db_path("stamped-nopk");
        let mut conn = Connection::open(&path).unwrap();
        conn.execute_batch(SQLITE_SCHEMA_SQL).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute_batch(
            "DROP TABLE wallpaper_presets;
             DROP TABLE wallpaper_configs;
             CREATE TABLE wallpaper_configs (
                 wallpaper_id TEXT NOT NULL,
                 workshop_id TEXT,
                 title TEXT NOT NULL,
                 wallpaper_type TEXT NOT NULL,
                 install_dir TEXT NOT NULL,
                 preview_path TEXT,
                 bytes INTEGER NOT NULL DEFAULT 0,
                 audio_reactive INTEGER NOT NULL DEFAULT 0,
                 user_properties_json TEXT NOT NULL DEFAULT '{}',
                 adjustments_json TEXT NOT NULL DEFAULT '{}',
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE wallpaper_presets (
                 preset_id TEXT PRIMARY KEY,
                 wallpaper_id TEXT NOT NULL,
                 preset_name TEXT NOT NULL,
                 user_properties_json TEXT NOT NULL,
                 adjustments_json TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 FOREIGN KEY (wallpaper_id) REFERENCES wallpaper_configs(wallpaper_id) ON DELETE CASCADE
             );
             PRAGMA user_version = 4;",
        )
        .unwrap();
        assert!(!stamped_schema_is_intact(&conn).unwrap());
        let err = migrate(&mut conn).unwrap_err();
        assert!(
            err.to_string().contains("identity definitions"),
            "clear fail-closed error: {err}"
        );
        drop(conn);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());

        // A named index present but covering the wrong columns is
        // likewise unhealable (`CREATE INDEX IF NOT EXISTS` cannot fix
        // it) and must fail closed rather than heal-stamp over it.
        let path = temp_db_path("stamped-badindex");
        let mut conn = open_and_initialize_db(&path).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_photo_deck_order;
             CREATE INDEX idx_photo_deck_order ON photo_deck (sort_order);",
        )
        .unwrap();
        assert!(!stamped_schema_is_intact(&conn).unwrap());
        let err = migrate(&mut conn).unwrap_err();
        assert!(
            err.to_string().contains("identity definitions"),
            "clear fail-closed error: {err}"
        );
        drop(conn);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn declared_collation_last_wins_and_skips_default_expressions() {
        // Round-52: LAST COLLATE wins, COLLATE inside a DEFAULT
        // expression is not the column's, single-quoted names and
        // attached quoted types parse.
        let declared = |ddl: &str| -> Option<String> {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!("CREATE TABLE t ({ddl});"))
                .unwrap();
            declared_column_collation(&conn, "t", "title").unwrap()
        };
        assert_eq!(
            declared("title TEXT COLLATE NOCASE COLLATE BINARY").as_deref(),
            Some("BINARY"),
            "last COLLATE wins"
        );
        assert_eq!(
            declared("title TEXT COLLATE BINARY COLLATE NOCASE").as_deref(),
            Some("NOCASE")
        );
        assert_eq!(
            declared("title TEXT DEFAULT ('x' COLLATE NOCASE)"),
            None,
            "DEFAULT-expression COLLATE is skipped"
        );
        assert_eq!(
            declared("title TEXT DEFAULT ('x' COLLATE NOCASE) COLLATE NOCASE").as_deref(),
            Some("NOCASE"),
            "a column COLLATE after the DEFAULT expression still counts"
        );
        assert_eq!(
            declared("title TEXT COLLATE 'NOCASE'").as_deref(),
            Some("NOCASE"),
            "single-quoted collation name"
        );
        assert_eq!(
            declared("'title' TEXT COLLATE NOCASE").as_deref(),
            Some("NOCASE"),
            "single-quoted column name"
        );
        assert_eq!(
            declared("title\"TEXT\" COLLATE NOCASE").as_deref(),
            Some("NOCASE"),
            "attached quoted type name"
        );
        assert_eq!(
            declared("title TEXT COLLATE\"NOCASE\"").as_deref(),
            Some("NOCASE"),
            "attached quoted collation name"
        );
        assert_eq!(declared("title TEXT"), None);
    }

    #[test]
    fn stamped_identity_mutations_slice97() {
        // Slice-97 legs: each identity mutation of a stamped v4 schema
        // must read as a defect (not intact, not merely healable).
        fn fresh() -> Connection {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(SQLITE_SCHEMA_SQL).unwrap();
            conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
                .unwrap();
            assert!(
                stamped_schema_is_intact(&conn).unwrap(),
                "baseline stamped schema intact"
            );
            conn
        }
        fn defect(conn: &Connection, what: &str) {
            assert!(
                matches!(
                    stamped_schema_check(conn).unwrap(),
                    SchemaIntact::IdentityDefect(_)
                ),
                "{what} must be an identity defect"
            );
            assert!(!stamped_schema_is_intact(conn).unwrap(), "{what}");
        }

        // Extra column.
        let conn = fresh();
        conn.execute_batch("ALTER TABLE photos_cache ADD COLUMN extra_note TEXT")
            .unwrap();
        defect(&conn, "extra column");

        // Extra unique index (origin `c`, unique=1) on a stamped table.
        let conn = fresh();
        conn.execute_batch("CREATE UNIQUE INDEX ux_file_path ON photos_cache (file_path)")
            .unwrap();
        defect(&conn, "extra unique index");

        // Trigger on a stamped table.
        let conn = fresh();
        conn.execute_batch(
            "CREATE TRIGGER trg_touch BEFORE INSERT ON photos_cache \
             BEGIN SELECT 1; END;",
        )
        .unwrap();
        defect(&conn, "trigger on stamped table");

        // NOT NULL dropped (shape vs both accepted declarations).
        let conn = fresh();
        conn.execute_batch(
            "ALTER TABLE photos_cache DROP COLUMN file_path;
             ALTER TABLE photos_cache ADD COLUMN file_path TEXT;",
        )
        .unwrap();
        defect(&conn, "notnull dropped");

        // DEFAULT altered on a column stamped without one.
        let conn = fresh();
        conn.execute_batch(
            "ALTER TABLE photos_cache DROP COLUMN shuffle_order;
             ALTER TABLE photos_cache ADD COLUMN shuffle_order INTEGER DEFAULT 7;",
        )
        .unwrap();
        defect(&conn, "default altered");

        // FK ON UPDATE altered (and MATCH, separately).
        for fk_tail in [
            "ON UPDATE CASCADE",
            "MATCH FULL",
            "DEFERRABLE INITIALLY DEFERRED",
        ] {
            let conn = fresh();
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            conn.execute_batch(&format!(
                "DROP TABLE wallpaper_presets;
                 CREATE TABLE wallpaper_presets (
                     preset_id TEXT PRIMARY KEY,
                     wallpaper_id TEXT NOT NULL,
                     preset_name TEXT NOT NULL,
                     user_properties_json TEXT NOT NULL,
                     adjustments_json TEXT NOT NULL,
                     created_at INTEGER NOT NULL,
                     FOREIGN KEY (wallpaper_id) REFERENCES wallpaper_configs(wallpaper_id)
                         ON DELETE CASCADE {fk_tail}
                 );"
            ))
            .unwrap();
            defect(&conn, &format!("FK {fk_tail}"));
        }

        // Partial-index predicate altered (partial flag stays 1).
        let conn = fresh();
        conn.execute_batch(
            "DROP INDEX idx_photos_unused_fifo;
             CREATE INDEX idx_photos_unused_fifo ON photos_cache (downloaded_at ASC)
                 WHERE file_present = 0 AND last_shown_at IS NULL;",
        )
        .unwrap();
        defect(&conn, "partial predicate altered");

        // Expected index mutated to UNIQUE (same name/columns).
        let conn = fresh();
        conn.execute_batch(
            "DROP INDEX idx_photo_deck_order;
             CREATE UNIQUE INDEX idx_photo_deck_order ON photo_deck (filter_key, sort_order);",
        )
        .unwrap();
        defect(&conn, "expected index made unique");

        // Origin-`u` autoindex: an expected column carrying UNIQUE
        // (table rebuilt — SQLite cannot ADD COLUMN UNIQUE in place).
        let conn = fresh();
        conn.execute_batch(
            "DROP TABLE settings;
             CREATE TABLE settings (
                 key TEXT PRIMARY KEY,
                 value_json TEXT NOT NULL UNIQUE
             );",
        )
        .unwrap();
        defect(&conn, "unique autoindex (origin u)");

        // CHECK constraint spliced into a stamped table.
        let conn = fresh();
        conn.execute_batch(
            "DROP TABLE playlists;
             CREATE TABLE playlists (
                 playlist_id TEXT PRIMARY KEY,
                 name TEXT NOT NULL CHECK (length(name) > 0),
                 mode TEXT NOT NULL,
                 interval_seconds INTEGER NOT NULL DEFAULT 900,
                 items_json TEXT NOT NULL DEFAULT '[]',
                 updated_at INTEGER NOT NULL,
                 transition_json TEXT NOT NULL DEFAULT ''
             );",
        )
        .unwrap();
        defect(&conn, "CHECK constraint");

        // Foreign key on a stamped table other than wallpaper_presets.
        let conn = fresh();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute_batch(
            "DROP TABLE playlist_positions;
             CREATE TABLE playlist_positions (
                 monitor_id TEXT PRIMARY KEY,
                 playlist_id TEXT NOT NULL,
                 item_index INTEGER NOT NULL DEFAULT 0,
                 updated_at INTEGER NOT NULL,
                 FOREIGN KEY (playlist_id) REFERENCES playlists(playlist_id) ON DELETE CASCADE
             );",
        )
        .unwrap();
        defect(&conn, "FK on non-presets table");

        // STRICT table suffix.
        let conn = fresh();
        conn.execute_batch(
            "DROP TABLE settings;
             CREATE TABLE settings (
                 key TEXT PRIMARY KEY,
                 value_json TEXT NOT NULL
             ) STRICT;",
        )
        .unwrap();
        defect(&conn, "STRICT suffix");

        // WITHOUT ROWID table suffix.
        let conn = fresh();
        conn.execute_batch(
            "DROP TABLE settings;
             CREATE TABLE settings (
                 key TEXT PRIMARY KEY,
                 value_json TEXT NOT NULL
             ) WITHOUT ROWID;",
        )
        .unwrap();
        defect(&conn, "WITHOUT ROWID suffix");

        // PK ON CONFLICT clause.
        let conn = fresh();
        conn.execute_batch(
            "DROP TABLE photos_history;
             CREATE TABLE photos_history (
                 photo_id TEXT PRIMARY KEY ON CONFLICT IGNORE,
                 album_slug TEXT NOT NULL,
                 featured INTEGER NOT NULL,
                 orientation TEXT NOT NULL,
                 first_shown_at INTEGER NOT NULL,
                 last_shown_at INTEGER NOT NULL
             );
             CREATE INDEX idx_photos_history_filter
                 ON photos_history (album_slug, featured, orientation);",
        )
        .unwrap();
        defect(&conn, "PK ON CONFLICT clause");

        // Non-BINARY collation in attached/quoted spellings, and on a
        // bracket-quoted column name.
        for spelling in [
            "COLLATE[NOCASE]",
            "COLLATE\"NOCASE\"",
            "COLLATE`NOCASE`",
            "COLLATE [NOCASE]",
        ] {
            let conn = fresh();
            conn.execute_batch(&format!(
                "ALTER TABLE wallpaper_configs DROP COLUMN title;
                 ALTER TABLE wallpaper_configs ADD COLUMN title TEXT NOT NULL {spelling};"
            ))
            .unwrap();
            defect(&conn, &format!("collation spelling {spelling}"));
        }
        let conn = fresh();
        conn.execute_batch(
            "ALTER TABLE wallpaper_configs DROP COLUMN title;
             ALTER TABLE wallpaper_configs ADD COLUMN [title] TEXT NOT NULL COLLATE NOCASE;",
        )
        .unwrap();
        defect(&conn, "collation on bracket-quoted column");
        // Bracket-quoted identifiers never read as comments/structure.
        let stripped = strip_sql_comments("[a--b] /*x*/ c");
        assert!(stripped.contains("[a--b]"), "{stripped}");
        assert_eq!(sql_body_chunks("[a,b] TEXT, c INTEGER").len(), 2);

        // Non-BINARY collation declared after a block comment.
        let conn = fresh();
        conn.execute_batch(
            "ALTER TABLE wallpaper_configs DROP COLUMN title;
             ALTER TABLE wallpaper_configs \
                 ADD COLUMN title TEXT NOT NULL COLLATE /*x*/ NOCASE;",
        )
        .unwrap();
        defect(&conn, "collation after comment");

        // Comment-only noise never reads as structure: a collation
        // word inside a comment is not a clause, and a comment inside
        // the partial predicate does not alter it.
        let conn = fresh();
        conn.execute_batch(
            "ALTER TABLE wallpaper_configs DROP COLUMN title;
             ALTER TABLE wallpaper_configs \
                 ADD COLUMN title TEXT NOT NULL /* , ( COLLATE NOCASE */;",
        )
        .unwrap();
        assert!(
            stamped_schema_is_intact(&conn).unwrap(),
            "comment text must not read as a collation clause"
        );
        let conn = fresh();
        conn.execute_batch(
            "DROP INDEX idx_photos_unused_fifo;
             CREATE INDEX idx_photos_unused_fifo ON photos_cache (downloaded_at ASC)
                 WHERE file_present = 1 /* live */ AND last_shown_at IS NULL;",
        )
        .unwrap();
        assert!(
            stamped_schema_is_intact(&conn).unwrap(),
            "comment inside the partial predicate must not alter it"
        );
    }

    #[test]
    fn reopening_is_idempotent_and_fresh_db_gets_no_backup() {
        let path = temp_db_path("fresh");
        {
            let conn = open_and_initialize_db(&path).unwrap();
            conn.execute(
                "INSERT INTO photos_cache (id, file_path, album_slug, album_url, featured,
                    width, height, orientation, bytes, downloaded_at)
                 VALUES ('a', 'p', 's', 'u', 0, 1, 1, 'landscape', 1, 1)",
                [],
            )
            .unwrap();
        }
        assert!(!path.with_file_name("truongpaper.db.bak-v0").exists());
        for _ in 0..2 {
            let conn = open_and_initialize_db(&path).unwrap();
            assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
            assert!(get_cached_photo(&conn, "a").unwrap().is_some());
        }
        assert!(!path.with_file_name("truongpaper.db.bak-v0").exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn sanitize_bounds_transition_duration_and_caption_scalars_read_empty() {
        // Non-finite durations fall back to the default; finite ones
        // clamp to the app range [0.3, 3.0].
        for (input, expected) in [
            (f32::INFINITY, 1.2),
            (f32::NAN, 1.2),
            (f32::NEG_INFINITY, 1.2),
            (99.0, 3.0),
            (0.0, 0.3),
            (1.5, 1.5),
        ] {
            let mut s = AppSettings {
                transition_duration_seconds: input,
                ..AppSettings::default()
            };
            s.sanitize();
            assert_eq!(s.transition_duration_seconds, expected, "{input}");
        }
        // Array/scalar caption blobs read as an empty map instead of
        // rejecting the whole settings object.
        for blob in [
            serde_json::json!(["MONITOR-1"]),
            serde_json::json!("MONITOR-1"),
            serde_json::json!(42),
            serde_json::json!(true),
        ] {
            let mut value = serde_json::to_value(AppSettings::default()).unwrap();
            value
                .as_object_mut()
                .unwrap()
                .insert("photoCaptionByMonitor".into(), blob);
            let settings: AppSettings = serde_json::from_value(value).unwrap();
            assert!(settings.photo_caption_by_monitor.is_empty());
        }
    }

    #[test]
    fn sanitize_canonicalizes_legacy_battery_and_transition() {
        // Legacy battery spelling maps to its canonical name, never to the
        // behavior-changing default.
        let mut s = AppSettings {
            battery_policy: "continue".into(),
            transition_type: "smooth_crossfade".into(),
            ..AppSettings::default()
        };
        s.sanitize();
        assert_eq!(s.battery_policy, "continue_playing");
        assert_eq!(s.transition_type, "crossfade");

        let mut s = AppSettings {
            battery_policy: "continue_playing".into(),
            transition_type: "liquid_glass_morph".into(),
            ..AppSettings::default()
        };
        s.sanitize();
        assert_eq!(s.battery_policy, "continue_playing");
        assert_eq!(s.transition_type, "liquid_glass");

        // Unknown values fall back to the documented defaults.
        let mut s = AppSettings {
            battery_policy: "bogus".into(),
            transition_type: "wipe".into(),
            ..AppSettings::default()
        };
        s.sanitize();
        assert_eq!(s.battery_policy, "pause_animations");
        assert_eq!(s.transition_type, "liquid_glass");

        // Canonical values are preserved.
        for (battery, transition) in [
            ("pause_animations", "blur_dissolve"),
            ("switch_to_photo", "crossfade"),
            ("continue_playing", "liquid_glass"),
        ] {
            let mut s = AppSettings {
                battery_policy: battery.into(),
                transition_type: transition.into(),
                ..AppSettings::default()
            };
            s.sanitize();
            assert_eq!(s.battery_policy, battery, "{battery}");
            assert_eq!(s.transition_type, transition, "{transition}");
        }

        // Daily photo-download cap: over-max positive values clamp to the max,
        // 0 (unlimited) and within-cap values are preserved.
        let mut s = AppSettings {
            photo_downloads_per_day: 10_000,
            ..AppSettings::default()
        };
        s.sanitize();
        assert_eq!(s.photo_downloads_per_day, MAX_PHOTO_DOWNLOADS_PER_DAY);
        let mut s = AppSettings {
            photo_downloads_per_day: 0,
            ..AppSettings::default()
        };
        s.sanitize();
        assert_eq!(s.photo_downloads_per_day, 0);
        let mut s = AppSettings {
            photo_downloads_per_day: 7,
            ..AppSettings::default()
        };
        s.sanitize();
        assert_eq!(s.photo_downloads_per_day, 7);
    }

    #[test]
    fn initializes_in_memory_sqlite_schema() {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(SQLITE_SCHEMA_SQL)
            .expect("execute schema batch");
    }
}
