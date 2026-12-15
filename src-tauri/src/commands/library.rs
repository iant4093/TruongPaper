//! Wallpaper library & preset commands: `library_list_wallpapers`, `library_delete_wallpaper`,
//! `wallpaper_save_preset`, `wallpaper_apply_preset`.

use crate::db::{self, WallpaperRow};
use crate::models::{IpcFitMode, IpcTransitionType, WallpaperItem, WallpaperPreset};
use crate::state::AppState;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tauri::{AppHandle, Manager, State};

/// Parsed `project.json` per wallpaper folder, validated by the file's mtime and size, so
/// `library_list_wallpapers` stops re-reading and re-parsing every file on each call. Entries
/// are dropped explicitly on import, delete, download and sync; the stat key also catches
/// edits made outside the app (Steam updates, the Workshop watcher).
#[derive(Default)]
pub struct LibraryCache {
    projects: Mutex<HashMap<PathBuf, CachedProject>>,
    /// Preview files already granted to the asset protocol scope.
    allowed_previews: Mutex<HashSet<PathBuf>>,
}

struct CachedProject {
    modified: Option<SystemTime>,
    len: u64,
    value: Value,
}

/// Folders with a wallpaper-folder removal in flight (refcounted by canonicalized
/// dir spelling). Registration happens under the DB lock together with the
/// owner/live-row recheck, before the guarded removal loop starts, and stays
/// registered until the loop finishes. Import/download commits check this set
/// under the same DB lock and refuse the folder while it is registered, which
/// closes the check-then-act window between the removal guard (which drops the
/// DB lock before `remove_dir_all`) and a recreate committing in between: a
/// commit either lands strictly before registration (the guard then sees the
/// live row and aborts) or is refused while the removal owns the folder.
static DELETING_DIRS: std::sync::LazyLock<Mutex<HashMap<String, usize>>> =
    std::sync::LazyLock::new(Default::default);

/// RAII registration in [`DELETING_DIRS`]; dropping unregisters.
struct DeletingDirGuard(String);

impl Drop for DeletingDirGuard {
    fn drop(&mut self) {
        unregister_wallpaper_deleting(&self.0);
    }
}

fn deleting_dir_key(dir: &str) -> String {
    canonical_or_lexical(Path::new(dir))
        .to_string_lossy()
        .into_owned()
}

fn register_wallpaper_deleting(dir: &str) -> DeletingDirGuard {
    let key = deleting_dir_key(dir);
    *DELETING_DIRS.lock().entry(key.clone()).or_default() += 1;
    DeletingDirGuard(key)
}

fn unregister_wallpaper_deleting(key: &str) {
    unregister_counted(&DELETING_DIRS, key);
}

fn register_counted(registry: &Mutex<HashMap<String, usize>>, dir: &str) -> String {
    let key = deleting_dir_key(dir);
    *registry.lock().entry(key.clone()).or_default() += 1;
    key
}

fn unregister_counted(registry: &Mutex<HashMap<String, usize>>, key: &str) {
    let mut entries = registry.lock();
    match entries.get_mut(key) {
        Some(count) if *count > 1 => *count -= 1,
        _ => {
            entries.remove(key);
        }
    }
}

fn counted_contains(registry: &Mutex<HashMap<String, usize>>, dir: &str) -> bool {
    registry
        .lock()
        .keys()
        .any(|registered| same_install_dir(registered, dir))
}

/// Folders with an import/download copy in flight (refcounted like
/// [`DELETING_DIRS`], but a *separate* registry: an importer registering in
/// the deleting-set itself would make every commit/sync check that consults
/// the set refuse its own folder). Registration spans the whole
/// copy/download until after the commit (see [`begin_wallpaper_import`]):
/// a delete starting meanwhile can remove the row/tombstone, but its
/// guarded file removal stands down while the destination is being written
/// (see `pending_delete_removal_guard`), and the commit refuses via the
/// completed-delete generation below if the delete completed during the
/// copy (tombstone already cleared, deleting-set already unregistered).
static IMPORTING_DIRS: std::sync::LazyLock<Mutex<HashMap<String, usize>>> =
    std::sync::LazyLock::new(Default::default);

/// RAII registration in [`IMPORTING_DIRS`]; dropping unregisters.
pub(crate) struct WallpaperImportGuard(String);

impl WallpaperImportGuard {
    /// Whether this guard's own registration covers `dir` (canonically):
    /// lets a commit tell its *own* importing registration apart from a
    /// foreign importer's when deciding whether an importing folder may
    /// be synced (its own commit must not skip the folder it holds).
    pub(crate) fn covers(&self, dir: &str) -> bool {
        same_install_dir(&self.0, dir)
    }
}

impl Drop for WallpaperImportGuard {
    fn drop(&mut self) {
        unregister_counted(&IMPORTING_DIRS, &self.0);
    }
}

/// Whether an import/download copy is in flight for `dir`.
pub(crate) fn wallpaper_importing_contains(dir: &str) -> bool {
    counted_contains(&IMPORTING_DIRS, dir)
}

/// Total importing registrations covering `dir` (canonically). Lets a
/// cleanup that registered its own cover tell a *foreign* import (count
/// beyond its own) from its own registration.
fn wallpaper_importing_count_covering(dir: &str) -> usize {
    IMPORTING_DIRS
        .lock()
        .iter()
        .filter(|(registered, _)| same_install_dir(registered, dir))
        .map(|(_, count)| *count)
        .sum()
}

/// Monotonic per-folder *completed*-delete generation, bumped only when a
/// delete's owned file removal succeeds (under the DB lock, at the
/// tombstone-clear step) — never when a delete merely starts or later
/// aborts/rolls back. An import/download snapshots it before its copy
/// starts ([`begin_wallpaper_import`]) and refuses its commit if it changed
/// meanwhile — including the case where the delete ran to completion during
/// the copy and left neither a tombstone nor a deleting-set registration to
/// refuse on. A delete still in flight is refused via the deleting-set
/// itself; bumping at start as well would make an aborted delete (row
/// removal failed, tombstone rolled back, row still live) permanently
/// refuse commits that started before it, even though nothing was deleted.
/// The bump is recorded at owned-removal success regardless of whether the
/// tombstone clear that follows succeeds: the files and the row are gone
/// either way (the sweep retries the clear), so a later commit must still
/// refuse rather than resurrect the folder. Each bump is also persisted
/// per-folder in the settings table (see
/// [`COMPLETED_DELETE_GENERATION_PREFIX`]) so the generation survives a
/// restart: Workshop backup markers record it, and comparing a
/// previous-process marker against a reset in-memory counter would both
/// delete a sole backup as "user-deleted" when nothing was deleted and
/// restore a backup the user really deleted. The in-memory map is seeded
/// from the persisted values at delete/import/download/sweep entry
/// ([`seed_completed_delete_generations`]).
static DELETE_GENERATIONS: std::sync::LazyLock<Mutex<HashMap<String, u64>>> =
    std::sync::LazyLock::new(Default::default);

/// Folders (canonical deleting-set keys) with a *completed* delete on
/// record, in this process or any previous one (seeded from the persisted
/// markers — see [`COMPLETED_DELETE_SEEN_PREFIX`]). Explicit presence in
/// this set — not `generation != 0` — is what proves a folder was deleted:
/// the generation wraps `u64::MAX + 1 == 0`, so a wrapped generation of 0
/// with a seen-marker/tombstone record is still a completed delete, while
/// generation 0 with no record is merely "never deleted".
static COMPLETED_DELETE_SEEN: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// Settings key prefix for the persisted completed-delete marker (value:
/// `true` under the folder's canonical deleting-set key). Written alongside
/// the generation by [`note_wallpaper_completed_delete`]; read back by
/// [`seed_completed_delete_generations`]. A persisted generation row also
/// seeds the seen-set (generation rows are only ever written on a completed
/// delete), so a pre-marker `0` generation still counts as deleted.
const COMPLETED_DELETE_SEEN_PREFIX: &str = "completed_delete_seen:";

fn completed_delete_seen_key(canonical_dir: &str) -> String {
    format!("{COMPLETED_DELETE_SEEN_PREFIX}{canonical_dir}")
}

/// Settings key prefix for the persisted per-folder completed-delete
/// generation (value: the generation `u64` under its canonical deleting-set
/// key). Written by [`note_wallpaper_completed_delete`] whenever the caller
/// holds a connection; read back by [`seed_completed_delete_generations`].
const COMPLETED_DELETE_GENERATION_PREFIX: &str = "completed_delete_gen:";

fn completed_delete_generation_key(canonical_dir: &str) -> String {
    format!("{COMPLETED_DELETE_GENERATION_PREFIX}{canonical_dir}")
}

/// Merges every persisted completed-delete generation into the in-memory map
/// (max wins, so seeding after a bump in this process is a no-op). Callers
/// hold the DB lock; a missing settings table or unreadable rows degrade to
/// the in-memory values only. Runs at the entry points that are about to
/// snapshot, bump, or compare generations (delete start, import/download
/// start, startup sweep) so a fresh process compares previous-process
/// backup markers against the persisted counter, never against 0.
pub(crate) fn seed_completed_delete_generations(conn: &rusqlite::Connection) {
    let rows: Vec<(String, u64)> = (|| {
        let mut stmt = conn.prepare(
            "SELECT key, value_json FROM settings WHERE substr(key, 1, length(?1)) = ?1",
        )?;
        let mapped = stmt.query_map([COMPLETED_DELETE_GENERATION_PREFIX], |r| {
            let key: String = r.get(0)?;
            let raw: String = r.get(1)?;
            Ok((key, raw))
        })?;
        let mut out = Vec::new();
        // Skip unreadable rows individually (like the seen-seed below)
        // instead of aborting the whole seed on the first bad
        // `value_json` and discarding every readable generation.
        for row in mapped.flatten() {
            let (key, raw) = row;
            let Some(dir) = key.strip_prefix(COMPLETED_DELETE_GENERATION_PREFIX) else {
                continue;
            };
            if let Ok(generation) = serde_json::from_str::<u64>(&raw) {
                out.push((dir.to_string(), generation));
            }
        }
        Ok::<_, rusqlite::Error>(out)
    })()
    .unwrap_or_default();
    // Explicit seen-markers (`true` only): a generation row above also seeds
    // the seen-set below, since generation rows are only written on a
    // completed delete — including a wrapped generation of 0.
    let seen_rows: Vec<String> = (|| {
        let mut stmt = conn.prepare(
            "SELECT key, value_json FROM settings WHERE substr(key, 1, length(?1)) = ?1",
        )?;
        let mapped = stmt.query_map([COMPLETED_DELETE_SEEN_PREFIX], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in mapped.flatten() {
            let (key, raw) = row;
            let is_true = serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if is_true {
                if let Some(dir) = key.strip_prefix(COMPLETED_DELETE_SEEN_PREFIX) {
                    out.push(dir.to_string());
                }
            }
        }
        Ok::<_, rusqlite::Error>(out)
    })()
    .unwrap_or_default();
    if rows.is_empty() && seen_rows.is_empty() {
        return;
    }
    {
        let mut generations = DELETE_GENERATIONS.lock();
        for (dir, generation) in &rows {
            let entry = generations.entry(dir.clone()).or_default();
            *entry = (*entry).max(*generation);
        }
    }
    {
        let mut seen = COMPLETED_DELETE_SEEN.lock();
        for (dir, _) in &rows {
            seen.insert(dir.clone());
        }
        for dir in seen_rows {
            seen.insert(dir);
        }
    }
}

/// Whether `dir` has a completed delete on record (this process, seeded
/// from persisted markers, or a wrapped generation): explicit seen-set /
/// generation-map presence, *not* `generation != 0` — a generation wrapped
/// from `u64::MAX` to 0 is still a completed delete, and generation 0 with
/// no record is "never deleted".
pub(crate) fn wallpaper_completed_delete_seen(dir: &str) -> bool {
    if COMPLETED_DELETE_SEEN
        .lock()
        .iter()
        .any(|registered| same_install_dir(registered, dir))
    {
        return true;
    }
    DELETE_GENERATIONS
        .lock()
        .keys()
        .any(|registered| same_install_dir(registered, dir))
}

/// Process-wide completed-delete counter (any folder), bumped alongside the
/// per-folder generation in [`note_wallpaper_completed_delete`]. Fallback
/// snapshot for imports whose destination was not planned ahead (and for
/// planned imports whose actual destination turned out different — the
/// source changed between planning and copying): the per-folder snapshot
/// cannot be taken for a folder not yet known, so such a commit refuses if
/// *any* delete completed during its copy (conservative: an unrelated
/// delete completing merely makes the import retry, never resurrect).
static COMPLETED_DELETE_GLOBAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Current completed-delete generation for `dir` (0 if no delete ever
/// completed for it in this process).
pub(crate) fn wallpaper_completed_delete_generation(dir: &str) -> u64 {
    // Max over every canonical-equivalent registration (mirroring the
    // bump's max-fold with the persisted generation): several spellings
    // of one folder can be registered, and `.find` returned whichever
    // enumeration reached first — possibly a stale lower generation
    // whose "unchanged" verdict let a commit resurrect the folder.
    DELETE_GENERATIONS
        .lock()
        .iter()
        .filter(|(registered, _)| same_install_dir(registered, dir))
        .map(|(_, generation)| *generation)
        .max()
        .unwrap_or(0)
}

/// Records a *completed* delete of `dir`: bumps its completed-delete
/// generation and the process-wide counter. Callers hold the DB lock (the
/// completion and its tombstone clear both do), which serializes the bump
/// against an importer's snapshot+commit checks under the same lock; pass
/// that connection (`Some`) to persist the new generation (see
/// [`COMPLETED_DELETE_GENERATION_PREFIX`]) — the persisted value is folded
/// in with `max` first, so the counter stays monotonic across restarts even
/// if this process never seeded. `None` (tests) keeps the in-memory bump
/// only.
/// Returns whether the bump is durable: `true` when there is no connection
/// to persist through, or the persisted generation was written (after
/// retries). `false` means persistence failed — callers must not clear the
/// pending-delete tombstone on that path (an in-memory-only generation would
/// reset at restart and let a later commit resurrect the folder unchecked);
/// the kept tombstone makes the startup sweep retry the persist + clear.
pub(crate) fn note_wallpaper_completed_delete(
    conn: Option<&rusqlite::Connection>,
    dir: &str,
) -> bool {
    let (key, inserted, equivalent_keys) = {
        let mut generations = DELETE_GENERATIONS.lock();
        // Max-fold over *every* canonical-equivalent spelling (mirroring
        // the getter): several spellings of one folder can be registered,
        // and bumping only the first `.find` hit raised a possibly stale
        // lower generation while the max entry — the one the getter
        // reports as "unchanged" against snapshots — never moved.
        let mut equivalent_keys: Vec<String> = generations
            .keys()
            .filter(|registered| same_install_dir(registered, dir))
            .cloned()
            .collect();
        if equivalent_keys.is_empty() {
            equivalent_keys.push(deleting_dir_key(dir));
        }
        let key = equivalent_keys
            .iter()
            .max_by_key(|equiv| generations.get(*equiv).copied().unwrap_or(0))
            .cloned()
            .unwrap_or_else(|| deleting_dir_key(dir));
        let mut current = equivalent_keys
            .iter()
            .map(|equiv| generations.get(equiv).copied().unwrap_or(0))
            .max()
            .unwrap_or(0);
        if let Some(conn) = conn {
            // Persisted equivalents that never entered this process's
            // in-memory map (written by an earlier process under a
            // different spelling of the same folder) must join the bump:
            // fold their persisted generations into the max AND persist
            // max+1 back to each spelling below, so no stale lower
            // persisted row survives for a later seed to resurrect.
            if let Ok(mut stmt) =
                conn.prepare("SELECT key FROM settings WHERE substr(key, 1, length(?1)) = ?1")
            {
                let persisted_keys: Vec<String> = stmt
                    .query_map([COMPLETED_DELETE_GENERATION_PREFIX], |r| {
                        r.get::<_, String>(0)
                    })
                    .map(|rows| rows.flatten().collect())
                    .unwrap_or_default();
                for persisted_key in persisted_keys {
                    let Some(persisted_dir) =
                        persisted_key.strip_prefix(COMPLETED_DELETE_GENERATION_PREFIX)
                    else {
                        continue;
                    };
                    if same_install_dir(persisted_dir, dir)
                        && !equivalent_keys.iter().any(|e| e == persisted_dir)
                    {
                        equivalent_keys.push(persisted_dir.to_string());
                    }
                }
            }
            for equiv in &equivalent_keys {
                if let Ok(Some(persisted)) = truongpaper_core::get_setting::<u64>(
                    conn,
                    &completed_delete_generation_key(equiv),
                ) {
                    current = current.max(persisted);
                }
            }
        }
        // Wrapping (defined in both debug and release builds, unlike `+`):
        // change detection is equality against a snapshot (`!=`), not a
        // monotonic `>` comparison, so a persisted `u64::MAX` generation
        // (corrupt or hand-edited settings) must wrap to 0 — saturating
        // would freeze it at MAX and a later completed delete would never
        // register as a change, resurrecting the deleted folder.
        let next = current.wrapping_add(1);
        // Every equivalent spelling rises to max+1 together, so no stale
        // lower entry survives for a later `.find`-style reader.
        for equiv in &equivalent_keys {
            generations.insert(equiv.clone(), next);
        }
        (key, next, equivalent_keys)
    };
    // Re-read so a concurrent bump landing in between is the value persisted;
    // fall back to the generation this call inserted rather than panicking if
    // the entry is somehow gone (the map never removes entries today, but
    // this path must not `expect` on any input-derived state).
    let generation = {
        let generations = DELETE_GENERATIONS.lock();
        equivalent_keys
            .iter()
            .filter_map(|equiv| generations.get(equiv).copied())
            .max()
            .unwrap_or(inserted)
    };
    let _ = &key;
    // Explicit completed-delete record for this folder, independent of the
    // generation value (which may wrap to 0): presence here — not
    // `generation != 0` — is what later proves the folder was deleted.
    for equiv in &equivalent_keys {
        COMPLETED_DELETE_SEEN.lock().insert(equiv.clone());
    }
    let persisted = if let Some(conn) = conn {
        let mut persisted = false;
        let mut last_err = None;
        for _attempt in 0..3 {
            // Generation and seen-marker travel together: either write
            // failing retries both (both writes are idempotent), and the
            // bump only counts as durable once both landed — a persisted
            // generation of 0 without its marker would otherwise read as
            // "never deleted" after a restart if the marker were the only
            // signal (the seeder also treats generation rows as seen, so
            // this is defense in depth, not the sole guard). Written for
            // every equivalent spelling, like the in-memory max-fold.
            let mut write_result = Ok(());
            for equiv in &equivalent_keys {
                write_result = truongpaper_core::set_setting(
                    conn,
                    &completed_delete_generation_key(equiv),
                    &generation,
                )
                .and_then(|()| {
                    truongpaper_core::set_setting(conn, &completed_delete_seen_key(equiv), &true)
                });
                if write_result.is_err() {
                    break;
                }
            }
            match write_result {
                Ok(()) => {
                    persisted = true;
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        if !persisted {
            tracing::warn!(
                "could not persist the completed-delete generation for {dir} \
                 ({last_err:?}); keeping its pending-delete tombstone for retry"
            );
        }
        persisted
    } else {
        true
    };
    COMPLETED_DELETE_GLOBAL.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    persisted
}

/// Current process-wide completed-delete counter (see
/// [`COMPLETED_DELETE_GLOBAL`]).
pub(crate) fn completed_delete_global_generation() -> u64 {
    COMPLETED_DELETE_GLOBAL.load(std::sync::atomic::Ordering::SeqCst)
}

/// Whether any delete completed (any folder) since `generation` was
/// snapshotted from [`completed_delete_global_generation`].
pub(crate) fn wallpaper_delete_global_changed_since(generation: u64) -> bool {
    completed_delete_global_generation() != generation
}

/// Whether a delete of `dir` *completed* since `generation` was snapshotted
/// (see [`DELETE_GENERATIONS`]). Aborted deletes never move this.
pub(crate) fn wallpaper_completed_delete_changed_since(dir: &str, generation: u64) -> bool {
    wallpaper_completed_delete_generation(dir) != generation
}

/// Registers `dir` as being imported/downloaded and returns the guard plus
/// the current *completed*-delete generation to snapshot. The caller must
/// hold the DB lock across this call (together with its deleting/importing
/// pre-check): a delete registers in the deleting-set under that same lock
/// and bumps its completed generation under it at completion, so the
/// snapshot cannot straddle a delete completing. Hold the guard until
/// after the commit (and any rollback/restore) has run.
pub(crate) fn begin_wallpaper_import(dir: &str) -> (WallpaperImportGuard, u64) {
    let key = register_counted(&IMPORTING_DIRS, dir);
    let generation = wallpaper_completed_delete_generation(dir);
    (WallpaperImportGuard(key), generation)
}

/// Prefix of the hidden aside folder [`library_import_local`] moves the previous
/// copy into before the import swap, so a commit refused by the deleting-set
/// (registered while the copy ran) can put the previous copy back instead of
/// leaving the just-swapped copy orphaned on disk. The `.truongpaper-backup-`
/// prefix keeps the aside out of the local-root scan (dot-folders are not
/// listed) and out of its `.previous`/stale-staging recovery rules.
fn import_backup_prefix(folder: &str) -> String {
    format!(".truongpaper-backup-{folder}-")
}

/// Sibling marker file recording when the aside at `aside` was created
/// (unix seconds, one line). The aside folder's own mtime must *not* be
/// used for staleness: a folder's mtime is when its contents last changed,
/// so an aside created seconds ago by renaming an old folder looks ancient
/// and a concurrent import's live aside could be cleaned up underneath it.
/// Written *before* the aside rename, so a live aside always has one.
fn import_backup_marker_path(aside: &Path) -> PathBuf {
    PathBuf::from(format!("{}.created", aside.display()))
}

/// Creation time recorded in the marker file at `marker` (`None` when the
/// file is missing/unreadable/unparseable — a legacy pre-marker aside).
fn import_backup_marker_time(marker: &Path) -> Option<SystemTime> {
    let text = std::fs::read_to_string(marker).ok()?;
    // First line only: the marker may carry a second origin-identity line
    // (see `write_import_backup_marker_with_origin`).
    let secs: u64 = text.lines().next()?.trim().parse().ok()?;
    // Checked: a corrupt marker with a huge value (`> i64::MAX` secs) would
    // overflow `SystemTime` and panic inside the import's blocking closure,
    // failing every import naming that folder until the sweep runs. Treat
    // overflow as invalid/`None` (fail closed, still sweepable).
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

/// The one Windows folder-identity scheme (`win:<volume>:<index>:<creation>`):
/// the volume+file-index read and its zeroed fallback share this shape,
/// so identity strings always compare field-for-field.
#[cfg(any(windows, test))]
fn format_windows_dir_identity(volume: u32, index: u64, creation: u64) -> String {
    format!("win:{volume}:{index}:{creation}")
}

/// Stable identity string of the folder at `path` (device/inode on Unix,
/// volume+file-index/creation on Windows, creation time elsewhere), for
/// recording an aside's origin folder in its marker file. Mtime-free:
/// a folder's mtime changes whenever its contents change, so an
/// mtime-bearing identity read the *same* origin folder as a different
/// one after any entry was added/removed inside it.
fn dir_identity_string(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        return Some(format!("{}:{}", meta.dev(), meta.ino()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        let creation = meta.creation_time();
        // Volume serial + file index from a no-follow handle (mirrors
        // `db.rs::windows_by_handle`/`windows_vol_idx_for_path`): the
        // stable object identity, creation time separating a reused
        // file index after the original folder is replaced.
        let vol_idx = {
            use std::os::windows::fs::OpenOptionsExt as _;
            use std::os::windows::io::AsRawHandle as _;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
            opts.open(path).ok().and_then(|file| {
                let mut info =
                    windows::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION::default();
                // SAFETY: `file` is a live opened handle owned by this
                // scope; `info` is a valid writable buffer.
                unsafe {
                    windows::Win32::Storage::FileSystem::GetFileInformationByHandle(
                        windows::Win32::Foundation::HANDLE(file.as_raw_handle()),
                        &mut info,
                    )
                }
                .ok()
                .map(|()| {
                    let index =
                        ((u64::from(info.nFileIndexHigh)) << 32) | u64::from(info.nFileIndexLow);
                    (info.dwVolumeSerialNumber, index)
                })
            })
        };
        return Some(match vol_idx {
            Some((volume, index)) => format_windows_dir_identity(volume, index, creation),
            // Unified scheme: one `win:` shape with zeroed
            // volume/index when the handle read failed, instead of a
            // second `win-creation:` scheme the same folder's other
            // reads never match.
            None => format_windows_dir_identity(0, 0, creation),
        });
    }
    #[cfg(not(any(unix, windows)))]
    {
        let nanos = meta
            .created()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return Some(format!("creation:{nanos}"));
    }
}

/// Origin-folder identity recorded in the aside's marker file (second
/// line), when present.
fn import_backup_origin_identity(aside: &Path) -> Option<String> {
    import_backup_origin_identity_checked(aside).ok().flatten()
}

/// Fallible form of [`import_backup_origin_identity`]: a marker that is
/// PRESENT but unreadable (permission, non-UTF-8 bytes, a planted
/// directory) is an `Err`, distinct from an absent/legacy markerless
/// aside (`Ok(None)`). The stranded-aside evidence reads fail closed
/// on the `Err` (leave every aside for a later sweep) instead of
/// reading "unknown origin" as "origin is not this folder".
fn import_backup_origin_identity_checked(aside: &Path) -> Result<Option<String>, String> {
    let marker = import_backup_marker_path(aside);
    match std::fs::read_to_string(&marker) {
        Ok(text) => Ok(text
            .lines()
            .nth(1)
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!(
            "could not read the import-backup marker for {}: {err}",
            aside.display()
        )),
    }
}

/// Creation time of the aside at `aside`, from its marker file.
fn import_backup_created_at(aside: &Path) -> Option<SystemTime> {
    import_backup_marker_time(&import_backup_marker_path(aside))
}

/// Records `aside`'s creation time in its marker file.
#[cfg(test)]
fn write_import_backup_marker(aside: &Path) {
    write_import_backup_marker_with_origin(aside, Some(aside)).expect("test aside marker write");
}

/// As [`write_import_backup_marker`], plus the identity of `origin` (the
/// previous-copy folder being moved aside to `aside`) on a second marker
/// line, so the startup sweep can tell the original folder from a
/// swapped-in refused copy at the destination (see `sweep_import_asides`).
/// Fallible: the aside rename must not proceed without its marker (a
/// markerless aside reads as a stale/legacy leftover and can be swept
/// or restored over the wrong folder), so the caller aborts the rename
/// on error (fail closed) instead of best-effort logging here.
fn write_import_backup_marker_with_origin(
    aside: &Path,
    origin: Option<&Path>,
) -> std::io::Result<()> {
    let elapsed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "system time before epoch")
        })?;
    let mut content = format!("{}\n", elapsed.as_secs());
    if let Some(identity) = origin.and_then(dir_identity_string) {
        content.push_str(&identity);
        content.push('\n');
    }
    let marker = import_backup_marker_path(aside);
    match std::fs::write(&marker, content) {
        Ok(()) => Ok(()),
        Err(err) => {
            tracing::warn!(
                "could not record the creation time of the import aside {}: {err}",
                aside.display()
            );
            Err(err)
        }
    }
}

/// Sibling discard marker for an aside that must *never* be restored: the
/// completed-delete rollback removes both copies, and if that removal fails
/// (locked files) or the app crashes mid-removal, the leftover aside must
/// not be renamed back over the missing destination by
/// [`sweep_import_asides`] — that would resurrect the folder the user
/// deleted, with no tombstone left to sweep it. Written *before* the
/// removal attempt, so a crash during it still leaves the instruction.
fn import_backup_discard_marker_path(aside: &Path) -> PathBuf {
    PathBuf::from(format!("{}.discard", aside.display()))
}

fn write_import_backup_discard_marker(aside: &Path) {
    let marker = import_backup_discard_marker_path(aside);
    if let Err(err) = std::fs::write(&marker, "discard\n") {
        tracing::warn!(
            "could not record the discard marker for the import aside {}: {err}",
            aside.display()
        );
    }
}

/// The wallpaper folder an aside name denotes: strips the
/// `.truongpaper-backup-` prefix and the trailing `-restore-<ms>-<n>`
/// segment [`db::new_id`] appended, leaving the local folder slug.
fn import_backup_folder(name: &str) -> Option<String> {
    let rest = name.strip_prefix(".truongpaper-backup-")?;
    let folder = rest.rsplit_once("-restore-")?.0;
    (!folder.is_empty()).then(|| folder.to_string())
}

/// Removes the swapped-in folder at `new_dir` and renames the aside copy back
/// to `dest` (the previous import). Best effort with loud logs: the caller is
/// already on a refusal/error path, and a failed restore leaves the aside
/// folder for the next import of the same folder to clean up. The restore
/// runs under importing-set cover for both paths (registered here for the
/// duration, in addition to any guard the caller already holds), so a
/// delete's guarded removal stands down while the previous copy is being
/// put back instead of deleting the folder mid-restore; the caller's DB
/// lock is *not* held across the filesystem work itself.
/// Retried folder removal for refusal/import-error rollbacks: `true` when the
/// folder is gone. A single best-effort attempt leaves a locked swapped-in
/// copy behind to be rediscovered as an orphan; callers tombstone the folder
/// on `false` so sync/listings cannot resurrect it while it lingers.
fn remove_dir_all_retry(path: &Path) -> bool {
    remove_dir_all_with_retry_guarded(
        path,
        DELETE_RETRY_DELAYS,
        |p| std::fs::remove_dir_all(p),
        || Ok(()),
    )
    .is_ok()
}

/// Guarded removal of a refused import's *actual* destination (the
/// import-error cleanup at the `Err` arm of the copy uses the same
/// guard): re-run before every attempt, after the caller registered its
/// own importing cover for `path` (so a covering count above 1 means a
/// foreign import owns the folder now) and with a live-row probe — a
/// concurrent committed import's folder must be preserved, not deleted
/// from under its live row. `Err("foreign-import")` / `Err("live-row")`
/// mean "leave it, and do not tombstone it"; any other `Err` is a
/// removal failure the caller tombstones. The caller must exempt its
/// own planned destination (whose pre-existing live row denotes the
/// previous copy, not this refused one) by using the blind retry there,
/// exactly like the error-path cleanup.
fn remove_refused_import_dir(
    path: &Path,
    db: &std::sync::Arc<Mutex<rusqlite::Connection>>,
) -> Result<(), String> {
    let path_str = path.to_string_lossy().into_owned();
    let guard_db = std::sync::Arc::clone(db);
    remove_dir_all_with_retry_guarded(
        path,
        DELETE_RETRY_DELAYS,
        |p| std::fs::remove_dir_all(p),
        move || {
            if wallpaper_importing_count_covering(&path_str) > 1 {
                return Err("foreign-import".to_string());
            }
            let conn = guard_db.lock();
            match live_row_dirs_covering(&conn, &path_str) {
                Ok(rows) if rows.is_empty() => Ok(()),
                Ok(_) => Err("live-row".to_string()),
                Err(err) => Err(format!("live-row-check-failed: {err}")),
            }
        },
    )
}

/// Records a pending-delete tombstone for `dir` (best effort, logged): the
/// startup sweep retries the folder removal and clears the tombstone once it
/// is gone (or a verified live row licenses keeping the folder).
fn tombstone_dir_best_effort(db: &std::sync::Arc<Mutex<rusqlite::Connection>>, dir: &Path) {
    // Retried like the folder removals it complements (3 attempts): a single
    // transient failure (locked DB) would otherwise lose the tombstone and
    // let sync resurrect the stranded folder.
    let mut last_err = None;
    for attempt in 0..3 {
        let result = {
            let conn = db.lock();
            // Clearing the live-row marker in the same critical section
            // is load-bearing: a marker covering `dir` asserts "the
            // folder here is the live row's own copy", which makes the
            // startup sweep treat it as never-pending an aside restore
            // — licensing a refused copy at `dest` (clearing its
            // tombstone, discarding the previous-copy aside as
            // superseded) instead of keeping the tombstone so the
            // restore can retry. Tombstoning means the copy here is
            // refused/stranded, so no live-row license may survive it.
            // The override clear is part of this attempt's success
            // condition (not best-effort): if it fails, the tombstone
            // add must not read as success either — a surviving marker
            // licenses the sweep to keep this folder as the live row's
            // copy, so the whole attempt retries (see the loop below).
            clear_live_row_overrides_canonical(&conn, &dir.to_string_lossy()).and_then(|()| {
                db::add_pending_delete_dir(&conn, &dir.to_string_lossy()).map_err(|e| e.to_string())
            })
        };
        match result {
            Ok(()) => return,
            Err(err) => {
                last_err = Some(err);
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(25 * (attempt + 1)));
                }
            }
        }
    }
    tracing::warn!(
        "could not tombstone {} after a failed import rollback: {}",
        dir.display(),
        last_err.unwrap_or_default()
    );
}

/// Per-destination outcome of [`restore_import_backup`]: callers tombstone
/// only the folders whose restore actually failed (the planned `dest` is
/// not tombstoned when the previous copy verifiably landed there even
/// though the swapped-in `new_dir` could not be removed, and vice versa).
struct ImportRestoreOutcome {
    /// The previous copy is verifiably in place at `dest`: either the
    /// aside rename landed there, or the aside was already gone with
    /// nothing left at `dest` to resurrect.
    dest_restored: bool,
    /// The swapped-in copy at `new_dir` is gone.
    new_dir_cleared: bool,
    /// The swapped-in folder at `new_dir` turned out to be owned by a
    /// concurrent committed import (foreign importing cover or a live
    /// row), so its removal stood down: the folder stays in place and
    /// must NOT be tombstoned by the caller.
    new_dir_preserved: bool,
}

/// Restores the aside copy at `dest`, removing the swapped-in folder at
/// `new_dir` first. On a partial failure the caller tombstones the
/// stranded folder(s) (per [`ImportRestoreOutcome`]) so sync cannot
/// resurrect the refused copy while the aside/lock situation is retried
/// by the startup sweep.
fn restore_import_backup(
    new_dir: &Path,
    dest: &Path,
    backup: &Path,
    db: &std::sync::Arc<Mutex<rusqlite::Connection>>,
) -> ImportRestoreOutcome {
    let _dest_cover = register_wallpaper_importing(dest);
    let _new_dir_cover = (new_dir != dest).then(|| register_wallpaper_importing(new_dir));
    // Starts false even when `new_dir == dest`: the shared removal below
    // is attempted and may fail, leaving the refused copy at `dest` — it
    // only counts as cleared once that removal is verified (`dest` gone).
    let mut new_dir_cleared = false;
    let mut new_dir_preserved = false;
    if new_dir != dest {
        // Actual ≠ planned: the folder at `new_dir` may be a concurrent
        // committed import's copy by now — remove it under the same
        // foreign-import/live-row guard the error-path cleanup uses
        // instead of blindly deleting it. (When `new_dir == dest` this
        // call's own planned destination is exempt, like the error
        // path: the pre-existing live row denotes the previous copy
        // being restored, not the refused one.)
        match remove_refused_import_dir(new_dir, db) {
            Ok(()) => new_dir_cleared = true,
            Err(reason) if reason == "foreign-import" || reason == "live-row" => {
                new_dir_preserved = true;
                tracing::warn!(
                    "import rollback: leaving {} in place ({reason}); \
                     a concurrent committed import owns it",
                    new_dir.display()
                );
            }
            Err(reason) => {
                tracing::warn!(
                    "could not remove the swapped-in import {} while restoring {} ({reason})",
                    new_dir.display(),
                    dest.display()
                );
            }
        }
    }
    if !remove_dir_all_retry(dest) {
        tracing::warn!(
            "could not remove {} while restoring the previous import {}",
            dest.display(),
            backup.display()
        );
    }
    // When `new_dir == dest` the removal above cleared both names at once.
    if new_dir == dest && std::fs::symlink_metadata(dest).is_err() {
        new_dir_cleared = true;
    }
    let mut rename_landed = false;
    if backup.exists() {
        // Never rename over a folder the removal could not take: the rename
        // would fail anyway (Windows) or nest/replace (Unix), leaving the
        // aside the only copy of the previous import. Leaving it in place
        // lets the startup sweep restore it once `dest` is gone.
        if std::fs::symlink_metadata(dest).is_ok() {
            tracing::warn!(
                "leaving the previous import {} aside: {} could not be removed",
                backup.display(),
                dest.display()
            );
        } else {
            match std::fs::rename(backup, dest) {
                Ok(()) => {
                    rename_landed = true;
                    let _ = std::fs::remove_file(import_backup_marker_path(backup));
                }
                Err(err) => {
                    tracing::warn!(
                        "could not restore the previous import {} to {}: {err}",
                        backup.display(),
                        dest.display()
                    );
                }
            }
        }
    }
    let dest_restored =
        rename_landed || (!backup.exists() && std::fs::symlink_metadata(dest).is_err());
    ImportRestoreOutcome {
        dest_restored,
        new_dir_cleared,
        new_dir_preserved,
    }
}

fn register_wallpaper_importing(dir: &Path) -> WallpaperImportGuard {
    WallpaperImportGuard(register_counted(&IMPORTING_DIRS, &dir.to_string_lossy()))
}

/// Whether a folder removal is in flight for `dir` (canonically; see [`DELETING_DIRS`]).
pub(crate) fn wallpaper_deleting_contains(dir: &str) -> bool {
    DELETING_DIRS
        .lock()
        .keys()
        .any(|registered| same_install_dir(registered, dir))
}

/// Removal guard shared by the pre-registration check and every guarded attempt:
/// this call must still own the tombstone and no live row may denote the folder.
/// An import/download copy in flight for the folder also stands the removal
/// down (the tombstone stays for the startup sweep): deleting files under a
/// running copy would just be overwritten by the swap, and the importer's
/// commit refuses via the delete generation in that case.
fn pending_delete_removal_guard(
    conn: &rusqlite::Connection,
    pending_dir: &str,
    delete_token: &str,
) -> Result<(), String> {
    if wallpaper_importing_contains(pending_dir) {
        return Err(
            "Removed from library but deleting files was skipped: the folder \
             is being imported or downloaded"
                .to_string(),
        );
    }
    if pending_delete_owner_token(conn, pending_dir).as_deref() != Some(delete_token) {
        return Err(
            "Removed from library but deleting files was skipped: the pending \
             delete is no longer owned by this call"
                .to_string(),
        );
    }
    match live_row_dirs_covering(conn, pending_dir) {
        Ok(rows) if rows.is_empty() => Ok(()),
        Ok(_) => Err(
            "Removed from library but deleting files was skipped: the folder is live again"
                .to_string(),
        ),
        Err(err) => Err(format!(
            "Removed from library but deleting files was skipped: \
             could not verify the folder has no live row: {err}"
        )),
    }
}

impl LibraryCache {
    /// Parsed `project.json` of `install_dir`, from the cache while the file is unchanged.
    pub fn project_json(&self, install_dir: &Path) -> Option<Value> {
        let path = install_dir.join("project.json");
        let meta = std::fs::metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > db::MAX_PROJECT_JSON_BYTES {
            tracing::warn!(
                "refusing oversized or non-file project.json at {} ({} bytes)",
                path.display(),
                meta.len()
            );
            return None;
        }
        let (modified, len) = (meta.modified().ok(), meta.len());
        if let Some(hit) = self.projects.lock().get(install_dir) {
            if hit.modified == modified && hit.len == len {
                return Some(hit.value.clone());
            }
        }
        let value = db::read_project_json(install_dir)?;
        // The metadata check above is only a fast path (TOCTOU): `db::read_project_json`
        // reads bounded (cap + 1) and refuses oversize, so oversize is `None` here too.
        // Re-stat after the read and only cache when the file was stable across it —
        // otherwise the cached `(mtime, len)` key would describe different bytes than the
        // cached value.
        let after = std::fs::metadata(&path).ok()?;
        if after.len() > db::MAX_PROJECT_JSON_BYTES
            || after.len() != len
            || after.modified().ok() != modified
        {
            // Unstable across the read: don't cache it under a stat key that describes
            // different bytes, but the parsed value itself is still usable this once.
            return Some(value);
        }
        self.projects.lock().insert(
            install_dir.to_path_buf(),
            CachedProject {
                modified,
                len,
                value: value.clone(),
            },
        );
        Some(value)
    }

    /// Forgets one wallpaper folder (import, delete, download).
    pub fn invalidate(&self, install_dir: &Path) {
        self.projects.lock().remove(install_dir);
    }

    /// Forgets everything (library sync, filesystem watcher events).
    pub fn invalidate_all(&self) {
        self.projects.lock().clear();
    }

    /// Drops entries of folders that are no longer in the library.
    fn retain_dirs(&self, keep: &HashSet<&str>) {
        self.projects
            .lock()
            .retain(|dir, _| dir.to_str().is_some_and(|d| keep.contains(d)));
        // Prune preview grants for folders that did not survive either:
        // a stale `allowed_previews` entry would keep a deleted
        // wallpaper's preview "granted" for the process lifetime (and
        // grow the set unboundedly across imports/deletes). Preview
        // paths live under their install dir, so keep only entries
        // under a surviving dir.
        self.allowed_previews
            .lock()
            .retain(|preview| keep.iter().any(|dir| preview.starts_with(Path::new(dir))));
    }

    /// `true` the first time `preview` is seen, so scope grants happen once per file.
    fn mark_preview_allowed(&self, preview: &Path) -> bool {
        self.allowed_previews.lock().insert(preview.to_path_buf())
    }

    /// Whether `preview` was already granted this process (see
    /// [`Self::mark_preview_allowed`]): a peek that lets repeat listings skip
    /// the per-item `is_file`/canonicalize validation entirely.
    fn is_preview_allowed(&self, preview: &Path) -> bool {
        self.allowed_previews.lock().contains(preview)
    }

    /// Forgets the local dedup entry so a later listing can re-grant. Tauri's asset scope
    /// has no "un-allow": `forbid_file` would revoke, but irreversibly for this process
    /// (a re-imported wallpaper reusing the same preview path could then never be granted
    /// again until restart). Grants are therefore kept exact-file and image-type-only (see
    /// `library_list_wallpapers`) instead of forbidding on forget.
    fn forget_preview(&self, preview: &Path) {
        self.allowed_previews.lock().remove(preview);
    }

    /// Same as `WallpaperRow::to_item`, with a cached `project.json`.
    pub fn item(&self, row: &WallpaperRow, default_fit: IpcFitMode) -> Option<WallpaperItem> {
        let project_json = self.project_json(Path::new(&row.install_dir))?;
        Some(WallpaperItem {
            wallpaper_id: row.wallpaper_id.clone(),
            workshop_id: row.workshop_id.clone(),
            title: row.title.clone(),
            wallpaper_type: row.wallpaper_type.clone(),
            preview_path: row.preview_path.clone().unwrap_or_default(),
            install_dir: row.install_dir.clone(),
            bytes: row.bytes,
            audio_reactive: row.audio_reactive,
            windows_only: !truongpaper_platform::is_wallpaper_type_supported_on_this_os(
                &row.wallpaper_type,
            ),
            project_json,
            user_properties: row.user_properties(),
            adjustments: row.adjustments(default_fit),
            is_favorite: row.is_favorite,
        })
    }
}

fn default_fit(state: &AppState) -> IpcFitMode {
    IpcFitMode::from_setting(&state.settings.lock().default_fit_mode)
}

/// Lists library rows whose folder still has a readable `project.json`.
pub async fn list_items(
    app: Option<&AppHandle>,
    state: &AppState,
) -> Result<Vec<WallpaperItem>, String> {
    // Snapshot rows, tombstones and live-row-override dirs under the DB lock, then do
    // the canonicalized comparisons *outside* it: `tombstone_covers` canonicalizes
    // (filesystem syscalls) per row/pending pair, and holding the SQLite mutex across
    // that stalls every other DB user for the whole library.
    let mut materialized_sources: Vec<(String, crate::models::WallpaperSource)> = Vec::new();
    // The pending reapply below writes wallpaper rows (favorite /
    // properties / adjustments / presets) — run it under those
    // wallpapers' write locks (monitor apply locks), in sorted-id
    // order, so it cannot land underneath an in-flight apply's stale
    // snapshot or between a property/preset write's DB commit and
    // its forward to the live wallpaper. The locks are held across
    // the snapshot block under the DB lock (monitor-then-DB order,
    // matching every other writer) and dropped before the live
    // drain below, which takes the apply locks itself.
    // Union-acquire once + re-peek until stable: locking per ready id
    // double-locked any monitor shared by two ready wallpapers (a
    // self-deadlock on the non-reentrant apply mutex), and ids that
    // became ready WHILE waiting on the first locks went unguarded.
    // Each round peeks the ready set, unions every ready id's write
    // targets, and (only if the peeked set or its targets grew past
    // what the held guards cover) releases and re-acquires the full
    // union in sorted order — the `lock_wallpaper_write_targets`
    // release-and-retry pattern, across ids.
    let mut _pending_write_locks: Vec<tokio::sync::OwnedMutexGuard<()>> = Vec::new();
    let mut locked_ready_ids: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let mut locked_targets: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    loop {
        let peeked_ids: Vec<String> = {
            let conn = state.db.lock();
            match crate::commands::backup::pending_ready_wallpaper_ids(&conn) {
                Ok(ids) => ids,
                Err(err) => {
                    tracing::warn!("could not peek pending backup customizations: {err}");
                    Vec::new()
                }
            }
        };
        let mut targets: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for ready_id in &peeked_ids {
            targets.extend(crate::commands::monitor::wallpaper_write_targets(
                state, ready_id,
            ));
        }
        let ids_stable = peeked_ids.iter().all(|id| locked_ready_ids.contains(id));
        let targets_stable = targets.iter().all(|t| locked_targets.contains(t));
        if ids_stable && targets_stable {
            break;
        }
        drop(_pending_write_locks);
        _pending_write_locks =
            crate::commands::monitor::lock_monitor_applies(targets.iter().map(|s| s.as_str()))
                .await;
        locked_ready_ids = peeked_ids.into_iter().collect();
        locked_targets = targets;
    }
    let (rows, pending, override_dirs): (Vec<db::WallpaperRow>, Vec<String>, Vec<String>) = {
        let conn = state.db.lock();
        // Download-missing completion path: a Workshop download (or sync)
        // upserts its row and then lists through here, so deferred backup
        // customizations for that wallpaper reapply now (like photo
        // pending favorites on photo arrival) instead of being lost.
        // Best effort: a failure keeps the pending record for the next
        // listing and must not fail the listing itself.
        // Covered-only: the union-lock loop above re-peeked until the
        // ready set and its write-targets were stable under the held
        // guards, and only that covered set (`locked_ready_ids`) is
        // applied here. A wallpaper that became ready between the
        // final peek and this snapshot block is NOT in the covered
        // set — applying it here would write it without holding its
        // monitors' apply locks; it retries on the next listing,
        // where the loop locks it in.
        match crate::commands::backup::apply_pending_wallpaper_customizations_covered(
            &conn,
            &locked_ready_ids,
        ) {
            Ok((_, sources)) => materialized_sources = sources,
            Err(err) => {
                tracing::warn!("could not reapply pending backup customizations: {err}")
            }
        }
        let pending = db::pending_delete_dirs(&conn)?;
        let override_dirs = live_row_override_dirs_snapshot(&conn);
        let rows = db::list_wallpapers(&conn)?;
        (rows, pending, override_dirs)
    };
    drop(_pending_write_locks);
    // Live-apply monitor sources materialized by this listing (or queued by
    // a conn-only upsert since the last listing) whose wallpaper now exists:
    // they are persisted above, but the display still shows the old source
    // and the rotation scheduler never rotates a static Workshop source
    // onto it. Best effort and lock-free here (refresh takes the apply/DB
    // locks itself); app-less callers leave the queue for the next listing.
    if let Some(app) = app {
        if let Err(err) = crate::commands::backup::drain_pending_monitor_refresh(
            app,
            state,
            &materialized_sources,
        )
        .await
        {
            // Best-effort here: the listing still returns the persisted
            // rows, and the failed refresh stays queued for the next
            // listing's drain.
            tracing::warn!("library listing could not drain every pending monitor refresh: {err}");
        }
    }
    // A folder whose deletion is still pending must not resurrect via a sync.
    // Canonicalized comparison: a verbatim tombstone path must still match. A
    // live-row override (a failed delete rollback that could not clear its
    // tombstone) exempts the still-live row from hiding.
    let mut rows: Vec<db::WallpaperRow> = rows
        .into_iter()
        .filter(|r| {
            !tombstone_covers(&pending, &r.install_dir)
                || override_dirs
                    .iter()
                    .any(|dir| same_install_dir(dir, &r.install_dir))
        })
        .collect();
    // Re-check liveness by dir after releasing the snapshot lock: a row deleted (or a
    // folder re-imported under a different dir) while the canonicalization above ran
    // must not be listed from the stale snapshot. Exact-dir membership only — no
    // canonicalization under this second lock either.
    {
        let conn = state.db.lock();
        let live_dirs: HashSet<String> = db::list_wallpapers(&conn)?
            .into_iter()
            .map(|row| row.install_dir)
            .collect();
        rows.retain(|r| live_dirs.contains(&r.install_dir));
    }
    let fit = default_fit(state);
    let cache = state.library.clone();
    let mut items: Vec<WallpaperItem> = tokio::task::spawn_blocking(move || {
        let keep: HashSet<&str> = rows.iter().map(|r| r.install_dir.as_str()).collect();
        cache.retain_dirs(&keep);
        rows.iter().filter_map(|r| cache.item(r, fit)).collect()
    })
    .await
    .map_err(|e| e.to_string())?;
    // Re-verify liveness by id (and dir) *after* the blocking project.json read:
    // a row deleted (or re-imported under a different dir) while the read ran
    // must not be listed from the stale snapshot taken before it.
    let (live, pending_after, override_after) = {
        let conn = state.db.lock();
        let live: HashMap<String, String> = db::list_wallpapers(&conn)?
            .into_iter()
            .map(|row| (row.wallpaper_id, row.install_dir))
            .collect();
        // Re-snapshot tombstones too: a delete that began (tombstone
        // recorded) while the blocking read ran is not in the pre-read
        // `pending` snapshot, and filtering only on live rows would list
        // the just-tombstoned folder. Snapshot under the lock, then
        // filter after releasing it — `tombstone_covers` canonicalizes
        // (filesystem syscalls), which must not run under the DB lock.
        let pending_after = db::pending_delete_dirs(&conn)?;
        let override_after = live_row_override_dirs_snapshot(&conn);
        (live, pending_after, override_after)
    };
    items.retain(|item| {
        live.get(&item.wallpaper_id) == Some(&item.install_dir)
            && (!tombstone_covers(&pending_after, &item.install_dir)
                || override_after
                    .iter()
                    .any(|dir| same_install_dir(dir, &item.install_dir)))
    });
    // Final tombstone re-snapshots immediately before returning: a delete
    // that recorded its tombstone in the window after the snapshot above
    // (while the retain's canonicalized comparisons ran) must still hide
    // the folder from this listing. Snapshot under the lock, filter after
    // releasing it (same discipline as the pass above). Two passes: the
    // second pass's snapshot is taken AFTER the first pass's retain
    // canonicalization loop, and filters again post-retain, so a tombstone
    // recorded during either canonicalization window is caught.
    for _snapshot_pass in 0..2 {
        let (live_final, pending_final, override_final) = {
            let conn = state.db.lock();
            let live_final: HashMap<String, String> = db::list_wallpapers(&conn)?
                .into_iter()
                .map(|row| (row.wallpaper_id, row.install_dir))
                .collect();
            let pending_final = db::pending_delete_dirs(&conn)?;
            let override_final = live_row_override_dirs_snapshot(&conn);
            (live_final, pending_final, override_final)
        };
        items.retain(|item| {
            live_final.get(&item.wallpaper_id) == Some(&item.install_dir)
                && (!tombstone_covers(&pending_final, &item.install_dir)
                    || override_final
                        .iter()
                        .any(|dir| same_install_dir(dir, &item.install_dir)))
        });
    }
    Ok(items)
}

/// `<app_data>/wallpapers/local`: copies made by `library_import_local`.
pub fn local_dir(state: &AppState) -> PathBuf {
    state.app_data_dir.join("wallpapers").join("local")
}

/// Stores an imported item. It has no Workshop id, so `workshop_id` stays NULL.
pub fn upsert_local(
    conn: &rusqlite::Connection,
    item: &truongpaper_steam::local_sync::DiscoveredWorkshopWallpaper,
) -> Result<(), String> {
    // Single transaction for both writes: two autocommits could leave
    // the row carrying the discovered workshop id if the NULL-ing UPDATE
    // failed after the upsert landed. Inside a caller's transaction the
    // batch joins it instead of failing to BEGIN inside one.
    let write_both = |conn: &rusqlite::Connection| -> Result<(), String> {
        db::upsert_discovered(conn, item)?;
        // NULL the workshop id on the row `upsert_discovered` actually
        // stored/refreshed: it resolves a canonical/trim twin to the
        // stored spelling (`resolve_stored_wallpaper_id`), so keying
        // this UPDATE by the discovered spelling missed that row (a
        // padded/zero-padded twin kept its workshop id) and left the
        // local row classified as a Workshop row. Resolve the same way
        // here; fall back to the discovered spelling only when no
        // stored row resolves (the INSERT spelling).
        let stored_id = db::resolve_stored_wallpaper_id(conn, &item.wallpaper_id)
            .map_err(|e| e.to_string())?
            .unwrap_or_else(|| item.wallpaper_id.clone());
        conn.execute(
            "UPDATE wallpaper_configs SET workshop_id = NULL WHERE wallpaper_id = ?1",
            [&stored_id],
        )
        .map_err(|e| e.to_string())?;
        // Live-row marker INSIDE the same transaction, before commit:
        // writing it after the commit (the import caller's post-commit
        // step) left a crash window where the row was live in the DB but
        // unmarked, so a still-standing pending-delete tombstone hid it
        // from listings and the startup sweep could delete its folder.
        // Inside the transaction the row and its marker commit together.
        set_live_row_override(conn, &item.install_dir)?;
        Ok(())
    };
    if conn.is_autocommit() {
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        write_both(&tx)?;
        tx.commit().map_err(|e| e.to_string())?;
    } else {
        write_both(conn)?;
    }
    // Local import/sync commit path (download-missing completion for local
    // items): reapply any deferred backup customizations for the row just
    // upserted. Best effort like the listing hook — the pending record
    // survives a failure and retries on the next list/upsert.
    match crate::commands::backup::apply_pending_wallpaper_customizations_with_sources(conn) {
        Ok((_, sources)) => crate::commands::backup::queue_pending_monitor_refresh(sources),
        Err(err) => {
            tracing::warn!("could not reapply pending backup customizations: {err}")
        }
    }
    Ok(())
}

/// `true` when `child` resolves to a path strictly inside `parent` (symlinks resolved).
pub fn is_strictly_within(child: &Path, parent: &Path) -> bool {
    match (child.canonicalize(), parent.canonicalize()) {
        (Ok(c), Ok(p)) => c != p && c.starts_with(&p),
        _ => false,
    }
}

/// `true` when `child` resolves (symlinks resolved) to an immediate subfolder of `parent`.
pub fn is_direct_child(child: &Path, parent: &Path) -> bool {
    match (child.canonicalize(), parent.canonicalize()) {
        (Ok(c), Ok(p)) => c.parent() == Some(p.as_path()),
        _ => false,
    }
}

/// Whether two install-dir strings denote the same folder: canonicalized when both exist
/// (so a verbatim `.../wallpapers/local/x/../x` tombstone still matches the row's path),
/// exact-string otherwise.
fn same_install_dir(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    canonical_or_lexical(Path::new(a)) == canonical_or_lexical(Path::new(b))
}

/// Canonicalizes the longest existing ancestor of `path` and appends the remaining tail
/// with `.`/`..` resolved lexically. Unlike a plain `canonicalize`, this also answers for
/// a folder that is already gone (its parent still exists), so a verbatim tombstone for a
/// deleted folder still compares equal to the row's path form.
fn canonical_or_lexical(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    loop {
        if let Ok(canon) = existing.canonicalize() {
            let mut out = canon;
            if let Ok(rest) = path.strip_prefix(&existing) {
                for component in rest.components() {
                    match component {
                        std::path::Component::CurDir => {}
                        std::path::Component::ParentDir => {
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
    // No existing ancestor at all (relative path in a missing directory): lexical only.
    // A leading `..` of a relative path is preserved, never eaten:
    // `out.pop()` on an empty (or leading-`..`) stack silently ate it,
    // so `../wallpapers/x` resolved to `wallpapers/x` and falsely
    // matched the parent it actually escapes (mirroring
    // `lexical_normalized_path`). An absolute path's `..` at its root
    // still clamps there.
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                let last_is_normal = matches!(
                    out.components().last(),
                    Some(std::path::Component::Normal(_))
                );
                if last_is_normal {
                    out.pop();
                } else if !out.has_root() {
                    // Relative path with nothing (or only leading
                    // `..`) to climb from: preserve the escape.
                    out.push("..");
                }
                // Absolute path at its root: `..` clamps there.
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether any pending-delete tombstone covers `install_dir` (see [`same_install_dir`]).
pub(crate) fn tombstone_covers(pending: &[String], install_dir: &str) -> bool {
    pending.iter().any(|d| same_install_dir(d, install_dir))
}

/// Removes the pending-delete entry/entries denoting `dir`, comparing canonically
/// ([`same_install_dir`]): the DB-level remover is exact-string, so clearing with a
/// differently-spelled path (e.g. a recreated folder's canonical form vs the verbatim
/// tombstone) would silently leave the tombstone behind and keep the live item hidden.
pub(crate) fn clear_pending_delete_dir(
    conn: &rusqlite::Connection,
    dir: &str,
) -> Result<(), String> {
    let pending = db::pending_delete_dirs(conn)?;
    let mut matched = false;
    for entry in &pending {
        if same_install_dir(entry, dir) {
            db::remove_pending_delete_dir(conn, entry)?;
            // The tombstone is gone, so its delete-owner token (see
            // `pending_delete_owner_token`) must not survive it. Cleared
            // canonically: the token key may be stored under a different
            // spelling than the tombstone entry (e.g. a pre-move path), like
            // the live-row markers.
            clear_pending_delete_owner_tokens_canonical(conn, entry);
            matched = true;
        }
    }
    if !matched {
        // Preserve the old exact-string behaviour (a no-op retain) for a dir that was
        // never tombstoned under any spelling.
        db::remove_pending_delete_dir(conn, dir)?;
    }
    Ok(())
}

/// [`clear_pending_delete_dir`] with a bounded retry loop, for the delete-rollback path
/// where leaving the tombstone behind would hide (and endanger) a still-live row.
fn clear_pending_delete_dir_with_retry(
    conn: &rusqlite::Connection,
    dir: &str,
) -> Result<(), String> {
    let mut last_err = String::new();
    for _ in 0..3 {
        match clear_pending_delete_dir(conn, dir) {
            Ok(()) => return Ok(()),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

/// Marker distinguishing a *live* row whose pending-delete tombstone could not be cleared
/// (failed delete rollback): listings must not hide that row and the startup sweep must
/// not delete its folder. Stored per-dir as a boolean setting (there is no delete-setting
/// API; `false` clears). Cleared once the tombstone clear eventually succeeds, and at the
/// start of a fresh delete attempt for the same folder.
const LIVE_ROW_OVERRIDE_PREFIX: &str = "pending_delete_live_row:";

fn live_row_override_key(dir: &str) -> String {
    format!("{LIVE_ROW_OVERRIDE_PREFIX}{dir}")
}

/// All live-row-override setting *keys* whose dir suffix denotes `dir` (canonically):
/// the app-data move rewrites rows and tombstones but not marker keys, so an exact-key
/// lookup misses a marker stored under the pre-move spelling. The sweep additionally
/// checks live-row existence directly (defense in depth); this scan keeps listings and
/// the marker check itself spelling-insensitive.
fn live_row_override_keys_covering(conn: &rusqlite::Connection, dir: &str) -> Vec<String> {
    live_row_override_entries(conn)
        .into_iter()
        .filter(|(_, suffix)| same_install_dir(suffix, dir))
        .map(|(key, _)| key)
        .collect()
}

/// `(setting key, dir suffix)` for every live-row-override marker currently set
/// (`true`), under any spelling. Empty on any read failure (callers treat a missing
/// marker as "no override", the pre-existing behaviour of the per-dir check).
fn live_row_override_entries(conn: &rusqlite::Connection) -> Vec<(String, String)> {
    // Tolerant form for the listing callers (unchanged behaviour): a
    // failed prepare/query reads as no markers, a single undecodable
    // row is skipped alone. The sweep's evidence reads use the strict
    // checked form below instead.
    let mut stmt = match conn
        .prepare("SELECT key, value_json FROM settings WHERE substr(key, 1, length(?1)) = ?1")
    {
        Ok(stmt) => stmt,
        Err(_) => return Vec::new(),
    };
    let rows = stmt
        .query_map([LIVE_ROW_OVERRIDE_PREFIX], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .ok();
    let Some(rows) = rows else {
        return Vec::new();
    };
    rows.flatten()
        .filter_map(|(key, value_json)| {
            let is_true = serde_json::from_str::<Value>(&value_json)
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            is_true
                .then(|| {
                    key.strip_prefix(LIVE_ROW_OVERRIDE_PREFIX)
                        .map(str::to_string)
                })
                .flatten()
                .map(|suffix| (key, suffix))
        })
        .collect()
}

/// Fallible form of [`live_row_override_entries`]: a failed prepare,
/// query, row decode, or marker-value parse is an `Err` instead of an
/// empty list. The stranded-aside evidence reads fail closed on the
/// `Err` (leave every aside) instead of reading "unreadable override
/// markers" as "no override present".
fn live_row_override_entries_checked(
    conn: &rusqlite::Connection,
) -> Result<Vec<(String, String)>, String> {
    let mut stmt = conn
        .prepare("SELECT key, value_json FROM settings WHERE substr(key, 1, length(?1)) = ?1")
        .map_err(|err| err.to_string())?;
    let rows = stmt
        .query_map([LIVE_ROW_OVERRIDE_PREFIX], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|err| err.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        let (key, value_json) = row.map_err(|err| err.to_string())?;
        let Some(suffix) = key.strip_prefix(LIVE_ROW_OVERRIDE_PREFIX) else {
            continue;
        };
        let suffix = suffix.to_string();
        let value: Value = serde_json::from_str(&value_json).map_err(|err| err.to_string())?;
        if value.as_bool() == Some(true) {
            out.push((key, suffix));
        }
    }
    Ok(out)
}

/// [`live_row_override_keys_covering`] with read failures surfaced
/// (see [`live_row_override_entries_checked`]).
fn live_row_override_keys_covering_checked(
    conn: &rusqlite::Connection,
    dir: &str,
) -> Result<Vec<String>, String> {
    Ok(live_row_override_entries_checked(conn)?
        .into_iter()
        .filter(|(_, suffix)| same_install_dir(suffix, dir))
        .map(|(key, _)| key)
        .collect())
}

/// Dir suffixes of every live-row-override marker currently set — the snapshot
/// [`list_items`] canonicalizes against outside the DB lock.
fn live_row_override_dirs_snapshot(conn: &rusqlite::Connection) -> Vec<String> {
    live_row_override_entries(conn)
        .into_iter()
        .map(|(_, suffix)| suffix)
        .collect()
}

/// Clears every live-row-override marker denoting `dir`, under any
/// spelling. Fallible: a failed marker write (or a covering marker
/// still set afterwards) is an `Err`, never silently swallowed —
/// callers that tombstone a folder on top of this clear (see
/// `tombstone_dir_best_effort`) must keep retrying while the marker
/// that licenses keeping the folder still stands.
fn clear_live_row_overrides_canonical(
    conn: &rusqlite::Connection,
    dir: &str,
) -> Result<(), String> {
    let mut first_err: Option<String> = None;
    for key in live_row_override_keys_covering(conn, dir) {
        if let Err(err) = truongpaper_core::set_setting(conn, &key, &false) {
            first_err.get_or_insert_with(|| err.to_string());
        }
    }
    if let Err(err) = clear_live_row_override(conn, dir) {
        first_err.get_or_insert(err);
    }
    if !live_row_override_keys_covering(conn, dir).is_empty() {
        first_err.get_or_insert_with(|| {
            format!("live-row override marker for {dir} is still set after clearing it")
        });
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Live `wallpaper_configs` rows whose `install_dir` denotes `dir` (canonically).
/// The sweep uses this as defense in depth: a still-live row must never have its
/// folder deleted, whatever happened to its marker key. Errors propagate (fail
/// closed): an unreadable row list must never be read as "no live row", which would
/// license deleting a live folder (sweep) or clearing its tombstone (rollback).
fn live_row_dirs_covering(conn: &rusqlite::Connection, dir: &str) -> Result<Vec<String>, String> {
    Ok(db::list_wallpapers(conn)?
        .into_iter()
        .map(|row| row.install_dir)
        .filter(|row_dir| same_install_dir(row_dir, dir))
        .collect())
}

fn set_live_row_override(conn: &rusqlite::Connection, dir: &str) -> Result<(), String> {
    truongpaper_core::set_setting(conn, &live_row_override_key(dir), &true)
        .map_err(|e| e.to_string())
}

fn clear_live_row_override(conn: &rusqlite::Connection, dir: &str) -> Result<(), String> {
    truongpaper_core::set_setting(conn, &live_row_override_key(dir), &false)
        .map_err(|e| e.to_string())
}

/// Owner token of a pending delete, stored per-dir like the live-row marker: the unique
/// token of the delete call that owns clearing the tombstone. Concurrent duplicate
/// deletes generate distinct tokens; only the call whose token is stored may clear the
/// tombstone, so the loser of the row-delete race cannot clear the winner's tombstone
/// (which would let a sync resurrect the folder, or skip the startup sweep if the
/// winner then crashes before removing the files). An empty/absent value means no
/// recorded owner (legacy tombstone).
const PENDING_DELETE_OWNER_PREFIX: &str = "pending_delete_owner:";

fn pending_delete_owner_key(dir: &str) -> String {
    format!("{PENDING_DELETE_OWNER_PREFIX}{dir}")
}

fn pending_delete_owner_token(conn: &rusqlite::Connection, dir: &str) -> Option<String> {
    truongpaper_core::get_setting::<String>(conn, &pending_delete_owner_key(dir))
        .ok()
        .flatten()
        .filter(|token| !token.is_empty())
}

fn set_pending_delete_owner_token(
    conn: &rusqlite::Connection,
    dir: &str,
    token: &str,
) -> Result<(), String> {
    truongpaper_core::set_setting(conn, &pending_delete_owner_key(dir), &token)
        .map_err(|e| e.to_string())
}

fn clear_pending_delete_owner_token(conn: &rusqlite::Connection, dir: &str) -> Result<(), String> {
    truongpaper_core::set_setting(conn, &pending_delete_owner_key(dir), &"")
        .map_err(|e| e.to_string())
}

/// `(setting key, dir suffix)` for every pending-delete-owner token key currently
/// stored, under any spelling (see [`live_row_override_entries`]).
fn pending_delete_owner_entries(conn: &rusqlite::Connection) -> Vec<(String, String)> {
    let mut stmt =
        match conn.prepare("SELECT key FROM settings WHERE substr(key, 1, length(?1)) = ?1") {
            Ok(stmt) => stmt,
            Err(_) => return Vec::new(),
        };
    let rows = stmt
        .query_map([PENDING_DELETE_OWNER_PREFIX], |r| r.get::<_, String>(0))
        .ok();
    let Some(rows) = rows else {
        return Vec::new();
    };
    rows.flatten()
        .filter_map(|key| {
            key.strip_prefix(PENDING_DELETE_OWNER_PREFIX)
                .map(str::to_string)
                .map(|suffix| (key.clone(), suffix))
        })
        .collect()
}

/// Clears every pending-delete-owner token denoting `dir`, under any spelling:
/// the token key suffix is not rewritten by an app-data move (mirroring the
/// live-row markers), so an exact-key clear by the tombstone's spelling would
/// leave a token behind for a tombstone that is already gone.
fn clear_pending_delete_owner_tokens_canonical(conn: &rusqlite::Connection, dir: &str) {
    for (key, suffix) in pending_delete_owner_entries(conn) {
        if same_install_dir(&suffix, dir) {
            let _ = truongpaper_core::set_setting(conn, &key, &"");
        }
    }
    let _ = clear_pending_delete_owner_token(conn, dir);
}

/// Rolls back the tombstone recorded before a delete whose row removal then failed, so the
/// still-live row is not left hidden by it — but the tombstone is only *cleared* when this
/// call owns it (`delete_token` is the stored owner, or the tombstone had no recorded
/// owner and is adopted here). A concurrent duplicate delete that won the row race claims
/// ownership at its row deletion, so the loser's rollback is a no-op when no live row
/// remains; a non-owner with a still-live row sets the marker instead of clearing. On
/// clear failure (after bounded retries) the live-row override marker is recorded instead
/// and a loud combined error is returned.
fn rollback_pending_delete(
    conn: &rusqlite::Connection,
    pending_dir: &str,
    delete_token: &str,
) -> Result<(), String> {
    // Nothing to restore when no live row denotes the folder (a concurrent winner
    // deleted it and owns the tombstone) — clearing or marking then would cancel
    // the winner's pending deletion. A list failure proves nothing either way:
    // fail closed — keep the tombstone, protect the possibly-live row with the
    // marker (best effort), and surface the error instead of clearing anything.
    match live_row_dirs_covering(conn, pending_dir) {
        Ok(rows) if rows.is_empty() => return Ok(()),
        Ok(_) => {}
        Err(err) => {
            let marker_note = match set_live_row_override(conn, pending_dir) {
                Ok(()) => {
                    "the folder is marked so a live row stays visible and unswept".to_string()
                }
                Err(marker_err) => {
                    format!("could not even record the live-row marker ({marker_err})")
                }
            };
            tracing::error!(
                "could not verify live rows for {pending_dir} while rolling back its \
                 pending delete: {err}; {marker_note}"
            );
            return Err(format!(
                "could not verify whether {pending_dir} still has a live row ({err}); {marker_note}"
            ));
        }
    }
    let own = match pending_delete_owner_token(conn, pending_dir).as_deref() {
        Some(token) => token == delete_token,
        // No recorded owner (legacy/crashed delete): adopt the tombstone so this
        // rollback can clear it instead of leaving the still-live row hidden with
        // no marker — the sweep would otherwise delete its folder.
        None => match set_pending_delete_owner_token(conn, pending_dir, delete_token) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!("could not adopt pending-delete ownership for {pending_dir}: {err}");
                false
            }
        },
    };
    if !own {
        // A foreign delete owns the tombstone: never clear it here, but protect the
        // still-live row with the marker so listings keep showing it (and the sweep
        // re-checks the live row directly) until the owner's outcome lands.
        if let Err(err) = set_live_row_override(conn, pending_dir) {
            tracing::warn!("could not record live-row marker for {pending_dir} on rollback: {err}");
        }
        return Ok(());
    }
    match clear_pending_delete_dir_with_retry(conn, pending_dir) {
        Ok(()) => {
            // The tombstone is gone, so a pre-existing live-row override marker
            // (from an earlier failed rollback) is stale: clear it too. Left
            // behind, it would exempt this folder's refused-copy handling and
            // hide it from listings, and the startup aside sweep would treat
            // the marker as proof the folder at the destination is the live
            // row's own copy and discard the previous copy's aside instead
            // of restoring it.
            let _ = clear_live_row_overrides_canonical(conn, pending_dir);
            Ok(())
        }
        Err(clear_err) => {
            let marker_note = match set_live_row_override(conn, pending_dir) {
                Ok(()) => "the live row is marked so it stays visible and its folder is not swept"
                    .to_string(),
                Err(err) => format!("could not even record the live-row marker ({err})"),
            };
            tracing::error!(
                "could not clear pending delete for {pending_dir} after failed row deletion: \
                 {clear_err}; {marker_note}"
            );
            Err(format!(
                "could not clear its pending-delete record ({clear_err}); {marker_note}"
            ))
        }
    }
}

/// Claims pending-delete ownership at `dir` (owner token, then tombstone) with
/// a bounded retry for a transient DB write failure. Callers on the delete
/// path must treat an `Err` here as fatal to the removal (fail closed): a
/// missing claim at the folder's final path leaves that folder with no
/// tombstone, so the next sync would resurrect it at the moved location
/// while the removal guard stands down on the token check.
fn claim_pending_delete_with_retry(
    conn: &rusqlite::Connection,
    dir: &str,
    delete_token: &str,
) -> Result<(), String> {
    let mut last_err = String::new();
    for _ in 0..3 {
        match set_pending_delete_owner_token(conn, dir, delete_token)
            .and_then(|()| db::add_pending_delete_dir(conn, dir))
        {
            Ok(()) => return Ok(()),
            Err(err) => last_err = err.to_string(),
        }
    }
    Err(last_err)
}

/// `path` without a Windows verbatim prefix (`\\?\`, `\\.\`, `//?/` forms,
/// including the `\\?\UNC\` spelling): canonical install dirs carry the
/// verbatim prefix while roots built from the app-data dir do not, so a
/// purely lexical comparison between the two spellings never matches (a
/// gone imported-local folder was never recognized as under the local root,
/// and its tombstone was never cleared as recovery-dead).
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    // General mixed-separator parse (Windows verbatim spellings are
    // case-insensitive and separator-mixed forms occur in the wild):
    //   sep sep ('?' | '.') sep ["UNC" sep] rest
    // where every `sep` is independently `\` or `/`. The fixed-prefix
    // spellings this replaces missed mixes like `\\?/UNC\`,
    // `//?\UNC/` and `\/ ?\` forms entirely.
    let chars: Vec<char> = text.chars().collect();
    let is_sep = |c: char| matches!(c, '\\' | '/');
    if chars.len() < 4
        || !is_sep(chars[0])
        || !is_sep(chars[1])
        || !matches!(chars[2], '?' | '.')
        || !is_sep(chars[3])
    {
        return path.to_path_buf();
    }
    let rest: String = chars[4..].iter().collect();
    if chars[2] == '?' {
        // UNC: the `UNC` keyword (any case) must be delimited (or end
        // the path). Every UNC spelling becomes the plain UNC
        // spelling `\\srv\share\…` — the forward-slash form
        // `//srv/share` never compared equal to a backslash-built
        // root under lexical (string) comparisons.
        let rest_chars: Vec<char> = rest.chars().collect();
        let keyword: String = rest_chars.iter().take(3).collect();
        if keyword.eq_ignore_ascii_case("UNC") && (rest_chars.len() == 3 || is_sep(rest_chars[3])) {
            let after: String = rest_chars[3..].iter().skip_while(|c| is_sep(**c)).collect();
            return PathBuf::from(format!(r"\\{}", after.replace('/', r"\")));
        }
    }
    PathBuf::from(rest)
}

/// Lexically normalized spelling of `path` (verbatim prefix stripped,
/// `.` dropped, `..` resolved against the preceding normal component).
/// Leading `..` segments of a *relative* path are preserved, never
/// dropped: `out.pop()` on an empty/leading-`..` stack silently ate
/// them, so `../wallpapers/x` normalized to `wallpapers/x` and falsely
/// matched a `wallpapers` parent it actually escapes. An absolute
/// path's `..` at the root still clamps at the root (it cannot climb
/// above it).
fn lexical_normalized_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let path = strip_verbatim_prefix(path);
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let last_is_normal = matches!(out.components().last(), Some(Component::Normal(_)));
                if last_is_normal {
                    out.pop();
                } else if !out.has_root() {
                    // Relative path with nothing (or only leading
                    // `..`) to climb from: preserve the escape.
                    out.push("..");
                }
                // Absolute path at its root: `..` clamps there.
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Lexical (no filesystem access) "strictly inside `parent`", resolving `.`/`..` textually:
/// for paths that no longer exist, where canonicalization cannot answer.
fn lexically_within(child: &Path, parent: &Path) -> bool {
    let (child, parent) = (
        lexical_normalized_path(child),
        lexical_normalized_path(parent),
    );
    child != parent && child.starts_with(&parent)
}

/// Lexical direct-child check (see [`lexically_within`]).
fn lexically_direct_child(child: &Path, parent: &Path) -> bool {
    let (child, parent) = (
        lexical_normalized_path(child),
        lexical_normalized_path(parent),
    );
    child.parent() == Some(parent.as_path())
}

/// `true` for preview files that are actually images. The asset-protocol grant in
/// [`library_list_wallpapers`] is exact-file, but without a type check a `preview_path`
/// pointing at e.g. an `.exe`/`.html` inside the wallpaper folder would also be granted.
fn is_preview_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "tga"
            )
        })
}

/// Grants the asset-protocol scope for every listed item's preview image.
/// Shared by `library_list_wallpapers` and the Steam local-folder sync path
/// (`steam_sync_local_folders`): newly discovered wallpapers returned by a
/// sync must have their previews granted too, or they show broken thumbnails
/// until a later list/restart grants them.
pub(crate) fn grant_preview_asset_scope(
    app: &AppHandle,
    state: &AppState,
    items: &[WallpaperItem],
) {
    let scope = app.asset_protocol_scope();
    for item in items {
        let preview = Path::new(&item.preview_path);
        // Fast path: already granted this process — skip the `is_file` stat
        // and the `is_strictly_within` canonicalization that every listing
        // otherwise repeats for every item.
        if state.library.is_preview_allowed(preview) {
            continue;
        }
        // Local Steam installs live outside app data. Grant only a real preview image
        // within its wallpaper directory, never the whole Steam library or a symlink escape.
        // Validate first and mark only on success, so a missing/invalid preview (or a failed
        // grant) is retried on the next listing instead of being remembered as done.
        if preview.as_os_str().is_empty()
            || !preview.is_file()
            || !is_preview_image_path(preview)
            || !is_strictly_within(preview, Path::new(&item.install_dir))
            || !state.library.mark_preview_allowed(preview)
        {
            continue;
        }
        if let Err(err) = scope.allow_file(preview) {
            state.library.forget_preview(preview);
            tracing::warn!(
                "cannot allow wallpaper preview {}: {err}",
                preview.display()
            );
        }
    }
}

#[tauri::command]
pub async fn library_list_wallpapers(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<WallpaperItem>, String> {
    let items = list_items(Some(&app), &state).await?;
    grant_preview_asset_scope(&app, &state, &items);
    Ok(items)
}

/// Identity snapshot of one local-root child taken before an import copy:
/// directory mtime/creation time everywhere plus dev/inode on Unix. Used on
/// the import error path to tell "this folder is still the pre-import copy"
/// apart from "a copy was swapped in during the failed import" (identity
/// changed), which a name-only snapshot cannot distinguish.
#[derive(Debug, Clone, PartialEq)]
struct DirSnapshotIdentity {
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn dir_snapshot_identity(path: &Path) -> Option<DirSnapshotIdentity> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(DirSnapshotIdentity {
        modified: meta.modified().ok(),
        created: meta.created().ok(),
        #[cfg(unix)]
        dev: {
            use std::os::unix::fs::MetadataExt as _;
            meta.dev()
        },
        #[cfg(unix)]
        ino: {
            use std::os::unix::fs::MetadataExt as _;
            meta.ino()
        },
    })
}

/// Copies a Wallpaper Engine item folder (with `project.json`) or a video file
/// (.mp4/.webm/.mov/.mkv) into the app's local library and returns the new item (`local:<slug>`).
#[tauri::command]
pub async fn library_import_local(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
) -> Result<WallpaperItem, String> {
    let root = local_dir(&state);
    let source = PathBuf::from(path);
    // Create the local root before planning: the planner canonicalizes it and
    // yields `None` while it does not exist yet, which would leave even a
    // valid first import unplanned (no importing registration and no
    // per-folder completed-delete snapshot for its destination — see the
    // global-counter fallback at the commit). `import_local` creates the
    // root anyway; creating it here only makes the destination known ahead.
    let _ = std::fs::create_dir_all(&root);
    // Re-importing the item currently on screen replaces its folder: release (and later
    // restore) its files first, like the Workshop download path — Windows cannot rename a
    // folder with open/memory-mapped files.
    let planned_id =
        truongpaper_steam::local_import::planned_local_import_id_in(&source, Some(&root));
    // A folder removal in flight owns its destination: refuse *before* releasing
    // the showing copy or copying anything over it. The check runs under the DB
    // lock, the same lock a delete holds while it registers in the deleting-set
    // at its start and a commit holds while it checks the set, so the planned
    // destination is judged against a registration state that cannot change
    // underneath the check itself. (A removal registering after this check —
    // while the copy below runs — is caught by the commit check under the DB
    // lock, and the previous copy is restored then; see below.)
    let planned_folder = planned_id
        .as_deref()
        .and_then(|id| id.strip_prefix("local:"))
        .map(str::to_string);
    // Importing registration + completed-delete-generation snapshot, taken
    // under the DB lock together with the refusal checks and held for the
    // whole copy/aside/commit span (released when this command returns,
    // after every rollback/restore below): a delete completing during the
    // copy (tombstone cleared, deleting-set unregistered) still refuses the
    // commit via the generation, and a delete starting meanwhile stands
    // its file removal down while the destination is being written. When
    // no destination is planned ahead, there is no folder to register, so
    // a process-wide completed-delete snapshot is taken under the DB lock
    // instead and the commit refuses on *any* completed delete since (see
    // there) — with the root created above, an unplanned destination now
    // means the source did not validate at planning time, so this is only
    // a safety net for a source that changed into validity mid-copy.
    let mut import_guard: Option<WallpaperImportGuard> = None;
    let mut import_generation: u64 = 0;
    let mut import_completed_global: u64 = 0;
    if let Some(folder) = &planned_folder {
        let dest = root.join(folder);
        let dest_string = dest.to_string_lossy().into_owned();
        let refused = {
            let _conn = state.db.lock();
            seed_completed_delete_generations(&_conn);
            if wallpaper_deleting_contains(&dest_string) {
                Some("That wallpaper is being deleted; please try importing it again in a moment")
            } else if wallpaper_importing_contains(&dest_string) {
                Some("That wallpaper is already being imported; please try again in a moment")
            } else {
                let (guard, generation) = begin_wallpaper_import(&dest_string);
                import_guard = Some(guard);
                import_generation = generation;
                import_completed_global = completed_delete_global_generation();
                None
            }
        };
        if let Some(message) = refused {
            return Err(message.to_string());
        }
    } else {
        let _conn = state.db.lock();
        seed_completed_delete_generations(&_conn);
        import_completed_global = completed_delete_global_generation();
    }
    let showing = match &planned_id {
        Some(id) => release_wallpaper_files(&app, &state, id).await,
        None => Vec::new(),
    };
    // Move the previous copy of the planned destination aside *before* the
    // import swap, so a commit refused by the deleting-set (registered while
    // the copy ran) can remove the just-swapped folder and restore the
    // previous one instead of stranding the new copy as an orphan the delete
    // never owned (`import_local`'s own swap deletes its aside copy on
    // success, so the previous copy would otherwise be unrecoverable by the
    // time the commit check runs). The staging-validation swap inside
    // `import_local` cannot be interposed from here, so this aside — created
    // and restored on this command's own paths, never by path after a
    // refusal — is the restore mechanism. The move itself runs on the
    // blocking worker with the copy, while the importing registration taken
    // above (before the release and this move) still covers the destination.
    // A stale aside from a crashed earlier import of the same folder is
    // cleaned up first (best effort, by creation marker age).
    let planned_dest = planned_folder.as_ref().map(|folder| root.join(folder));
    // String form captured before `root` moves into the blocking closure
    // below, for the commit's destination-match check.
    let planned_dest_string = planned_dest
        .as_ref()
        .map(|dest| dest.to_string_lossy().into_owned());
    let backup_folder = planned_folder.clone();
    let backup_root = root.clone();
    // Snapshot of the local root's children *and their identities* before
    // the copy, plus clones of source/root for the error path: if
    // `import_local` fails after its swap (the staged copy installed, then
    // unreadable), the *actual* destination is captured inside the
    // blocking closure from the source state `import_local` itself starts
    // from (never replanned from the source after the failure, when it may
    // have changed again), and this snapshot proves whether a copy was
    // actually swapped in there: a folder that did not exist before, or
    // whose identity changed since the snapshot, holds this call's
    // installed copy and is removed on the error path; a pre-existing
    // folder with an unchanged identity was never touched (pre-swap
    // failure) and stays (it may be a live row's copy, or a concurrent
    // import's destination).
    // A failed snapshot must not read as an empty pre-import folder:
    // `swapped_in` (in the blocking closure below) treats a folder with
    // no snapshot entry as newly swapped in, so an unreadable root would
    // attribute every child it later error-cleans to this import and
    // could delete a pre-existing folder it never touched. Fail closed
    // instead: on snapshot failure the import error path deletes nothing
    // by snapshot attribution (like the DB snapshot's `snap_failed`).
    // Import start, for the cleanup attribution's positive-evidence
    // rule (see `swapped_in` in the blocking closure below): a folder
    // whose pre-import identity snapshot failed counts as swapped in
    // only when its current identity shows activity at/after this.
    let import_started_at = SystemTime::now();
    let (preexisting_local_children, preexisting_snapshot_failed): (
        HashMap<String, Option<DirSnapshotIdentity>>,
        bool,
    ) = match std::fs::read_dir(&root) {
        Ok(entries) => {
            let mut children = HashMap::new();
            let mut failed = false;
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        children.insert(
                            entry.file_name().to_string_lossy().into_owned(),
                            dir_snapshot_identity(&entry.path()),
                        );
                    }
                    Err(_) => failed = true,
                }
            }
            (children, failed)
        }
        Err(err) => {
            tracing::warn!(
                "import could not snapshot the local folder {} ({err}); \
                 the error path will not delete by snapshot attribution this pass",
                root.display()
            );
            (HashMap::new(), true)
        }
    };
    let preexisting_for_cleanup = preexisting_local_children.clone();
    // Closure-shared aside state: published the moment the previous copy is
    // moved aside, so a panic/JoinError in the blocking closure (which
    // discards its return tuple) still leaves the error path below able to
    // restore that previous copy in-session. Without it the aside is lost
    // to the error path, and the startup sweep would then discard it as
    // superseded once the swap landed — losing the previous copy for good.
    let shared_backup: std::sync::Arc<Mutex<Option<(PathBuf, PathBuf)>>> =
        std::sync::Arc::new(Mutex::new(None));
    let shared_backup_in_closure = std::sync::Arc::clone(&shared_backup);
    // Stranded-restorable snapshot for the stale-aside cleanup inside the
    // blocking closure below (which has no DB connection): a tombstone
    // covering the destination plus a live row denoting it (and no
    // live-row override) is the startup sweep's stranded-restore criteria.
    // Judged under the DB lock here, before the copy starts.
    let (snap_tombstone, snap_live_row, snap_override, snap_failed) = match &planned_dest {
        Some(dest) => {
            let dest_string = dest.to_string_lossy().into_owned();
            let conn = state.db.lock();
            // Fail closed: a DB read error must not read as "no tombstone /
            // no live row" — that disabled the stranded protection below
            // and let the stale cleanup delete an aside that is the sole
            // copy behind a refused destination. On error `snap_failed`
            // skips the stale cleanup for this whole pass instead.
            let tombstone = db::pending_delete_dirs(&conn)
                .map(|pending| tombstone_covers(&pending, &dest_string));
            let live_row = live_row_dirs_covering(&conn, &dest_string).map(|rows| !rows.is_empty());
            let failed = tombstone.is_err() || live_row.is_err();
            if failed {
                tracing::warn!(
                    "import of {} could not snapshot the stranded-aside state; \
                     skipping stale-aside cleanup this pass",
                    dest_string
                );
            }
            (
                tombstone.unwrap_or(false),
                live_row.unwrap_or(false),
                !live_row_override_keys_covering(&conn, &dest_string).is_empty(),
                failed,
            )
        }
        None => (false, false, false, false),
    };
    let join_result = tokio::task::spawn_blocking(move || {
        let mut backup: Option<(PathBuf, PathBuf)> = None;
        if let (Some(folder), Some(dest)) = (&backup_folder, &planned_dest) {
            let prefix = import_backup_prefix(folder);
            if let Ok(entries) = std::fs::read_dir(&backup_root) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    // Exact folder match: parse the folder between the known
                    // prefix and the `-restore-` suffix instead of a prefix
                    // match, which would also clean up (delete!) asides of a
                    // longer folder name — importing `a` matching aside names
                    // for `a-b` and removing its live aside.
                    if import_backup_folder(&name).as_deref() != Some(folder.as_str()) {
                        continue;
                    }
                    // Staleness is judged by the aside's *creation marker*,
                    // never the folder mtime (a just-renamed old folder
                    // looks ancient by mtime — see
                    // `import_backup_marker_path`). Only stale asides go:
                    // a fresh one may belong to a concurrent import of the
                    // same folder still in flight. A markerless (legacy)
                    // aside is left for the startup sweep, which runs in a
                    // fresh process where no import can be live.
                    let stale = import_backup_created_at(&entry.path()).is_some_and(|created| {
                        SystemTime::now()
                            .duration_since(created)
                            .is_ok_and(|age| age > Duration::from_secs(3600))
                    });
                    // Never clean up when the destination is missing: a failed
                    // earlier restore may have left this aside as the *sole*
                    // copy of the folder a live row denotes, and deleting it
                    // here — before this import's own aside-move below can
                    // restore anything — would lose that copy permanently.
                    // The aside stays for the startup sweep / a retry once a
                    // destination exists again for it to be superseded by.
                    // Never clean up a stranded-restorable aside (the
                    // startup sweep's criteria, snapshotted above): it may
                    // be the sole good copy behind a refused destination,
                    // and deleting it here — then failing this re-import —
                    // would lose that copy for good. Skip it; the sweep
                    // restores/discards it in a fresh process.
                    let stranded_restorable =
                        snap_tombstone && snap_live_row && !snap_override && {
                            let dest_identity = dir_identity_string(dest);
                            match import_backup_origin_identity(&entry.path()) {
                                Some(origin) => dest_identity.as_deref() != Some(origin.as_str()),
                                None => true,
                            }
                        };
                    if stale
                        && !snap_failed
                        && !stranded_restorable
                        && std::fs::symlink_metadata(dest).is_ok()
                    {
                        // Only drop the aside's markers once the aside
                        // itself is confirmed gone: deleting the markers
                        // after a failed `remove_dir_all` (locked files)
                        // left a markerless unmarked aside behind, which
                        // later reads treated as a fresh restore candidate
                        // instead of a stale leftover. Mirrors the
                        // committed-cleanup gate in the startup sweep.
                        if std::fs::remove_dir_all(entry.path()).is_ok()
                            || std::fs::symlink_metadata(entry.path()).is_err()
                        {
                            let _ = std::fs::remove_file(import_backup_marker_path(&entry.path()));
                            let _ = std::fs::remove_file(import_backup_discard_marker_path(
                                &entry.path(),
                            ));
                        } else {
                            tracing::warn!(
                                "stale import aside {} could not be removed; \
                                 retaining its markers for a later cleanup",
                                entry.path().display()
                            );
                        }
                    }
                }
            }
            if std::fs::symlink_metadata(dest).is_ok() {
                let aside = backup_root.join(format!("{}{}", prefix, db::new_id("restore")));
                // Creation marker first, then the move: the destination is
                // already covered by this import's importing registration
                // (taken before the copy/aside span), so no delete removal
                // can interpose in the aside-move window. The marker also
                // records `dest`'s identity (the aside's origin folder).
                // Fail closed: a marker write failure aborts the aside
                // rename — a markerless aside would be misread by the
                // sweep as a legacy/stale leftover (restorable over
                // the wrong folder, or deletable as superseded) and
                // the in-session restore could not attribute it.
                match write_import_backup_marker_with_origin(&aside, Some(dest)) {
                    Ok(()) => match std::fs::rename(dest, &aside) {
                        Ok(()) => {
                            backup = Some((dest.clone(), aside.clone()));
                            *shared_backup_in_closure.lock() = Some((dest.clone(), aside.clone()));
                        }
                        Err(err) => {
                            let _ = std::fs::remove_file(import_backup_marker_path(&aside));
                            tracing::warn!(
                                "could not move the previous import {} aside before re-import: {err}",
                                dest.display()
                            );
                        }
                    },
                    Err(err) => {
                        let _ = std::fs::remove_file(import_backup_marker_path(&aside));
                        tracing::warn!(
                            "could not record the import aside marker for {} ({err}); \
                             aborting the aside move before re-import",
                            dest.display()
                        );
                    }
                }
            }
        }
        // Capture the folder `import_local` will install into from the
        // source state at copy start (the same state it derives its own
        // destination folder from, immediately below) — never replanned
        // from the source after a failure, when the source may have
        // changed again and yield a different folder than the one swapped.
        let captured_folder =
            truongpaper_steam::local_import::planned_local_import_id_in(&source, Some(&root))
                .and_then(|id| id.strip_prefix("local:").map(str::to_string));
        let result = truongpaper_steam::local_import::import_local(&source, &root);
        // On failure, the actual cleanup destination is that captured
        // folder — but only when a copy was actually swapped in there:
        // it did not exist before this import, or its identity differs
        // from the pre-import snapshot. An unchanged pre-existing folder
        // was never touched (pre-swap failure: a live row's copy or a
        // concurrent import's destination) and is left alone.
        let actual_cleanup_dest = if result.is_err() {
            let swapped_in = |folder: &str| -> bool {
                if preexisting_snapshot_failed {
                    // Unknown, not swapped: fail closed (see the snapshot
                    // construction above) rather than treating every
                    // folder as this call's installed copy.
                    return false;
                }
                match preexisting_for_cleanup.get(folder) {
                    None => true,
                    Some(Some(before)) => {
                        dir_snapshot_identity(&root.join(folder)).is_some_and(|now| &now != before)
                    }
                    // The pre-import identity snapshot for this folder
                    // itself failed (unknown, not "unchanged"): reading
                    // it as untouched leaked a failed import's swapped
                    // copy in place forever, but reading it as swapped
                    // blindly exempted an untouched pre-existing
                    // folder from the ownership rechecks below (the
                    // planned-destination blind-delete exemption).
                    // Require POSITIVE swap evidence instead: the
                    // folder exists now with an identity created or
                    // modified at/after this import started.
                    Some(None) => {
                        dir_snapshot_identity(&root.join(folder)).is_some_and(|now| {
                            [now.created, now.modified]
                                .into_iter()
                                .flatten()
                                .any(|t| t >= import_started_at)
                        })
                    }
                }
            };
            // The captured folder is the cleanup destination only when
            // a copy was actually swapped in *there* (it exists now
            // and is new/identity-changed vs the snapshot). Otherwise
            // fall back to the actual swapped-in child by snapshot
            // diff — but only when the captured folder cannot be an
            // untouched pre-existing folder (no captured folder, or
            // the captured folder is now missing, e.g. aside-moved
            // while a mid-copy source change swapped into a
            // differently-planned folder): an unchanged existing
            // captured folder proves a pre-swap failure, and no other
            // changed sibling is attributed to this call. Several
            // changed children cannot be attributed — clean none.
            let captured_swapped = match &captured_folder {
                Some(folder) => {
                    swapped_in(folder) && std::fs::symlink_metadata(root.join(folder)).is_ok()
                }
                None => false,
            };
            if captured_swapped {
                captured_folder.as_ref().map(|folder| root.join(folder))
            } else {
                let captured_missing = match &captured_folder {
                    Some(folder) => std::fs::symlink_metadata(root.join(folder)).is_err(),
                    None => true,
                };
                if !captured_missing {
                    None
                } else {
                    let mut changed: Vec<String> = Vec::new();
                    if let Ok(entries) = std::fs::read_dir(&root) {
                        for entry in entries.flatten() {
                            let name = entry.file_name().to_string_lossy().into_owned();
                            // Every dot-prefixed child is a recovery/temp
                            // aside, never a swapped-in library folder
                            // (local discovery excludes dot folders):
                            // `.truongpaper-backup-*` import asides,
                            // `.import-*` staging, and Steam's
                            // `.<folder>.previous` install asides. The
                            // `.previous` aside must never be attributed
                            // here — it can be the sole "changed" child
                            // after an aside move, and deleting it would
                            // destroy the recovery copy.
                            if name.starts_with('.')
                                || !entry.file_type().is_ok_and(|kind| kind.is_dir())
                            {
                                continue;
                            }
                            if swapped_in(&name) {
                                changed.push(name);
                            }
                        }
                    }
                    if changed.len() == 1 {
                        Some(root.join(changed.pop().expect("one changed child")))
                    } else {
                        None
                    }
                }
            }
        } else {
            None
        };
        (backup, actual_cleanup_dest, result)
    })
    .await;
    let (import_backup, captured_actual_cleanup_dest, found) = match join_result {
        Ok((backup, actual_cleanup_dest, result)) => (
            backup,
            actual_cleanup_dest,
            result.map_err(|e| e.to_string()),
        ),
        Err(join_err) => {
            // Panic/cancellation in the blocking closure: recover the aside
            // tuple it published to shared state before dying, so the error
            // path below can still restore the previous copy in-session.
            let recovered_backup = shared_backup.lock().clone();
            tracing::warn!(
                "import copy task failed ({join_err}); recovered aside state: {}",
                recovered_backup.is_some()
            );
            (recovered_backup, None, Err(join_err.to_string()))
        }
    };
    let found = match found {
        Ok(found) => found,
        Err(err) => {
            // Put the previous copy back (and drop any partial swap) before
            // re-showing: `import_local` never got to commit, so the folder on
            // disk must again be the one the existing row denotes. The actual
            // destination captured at copy start (see the blocking closure)
            // is removed too, but only when a copy was actually swapped in
            // there (new folder, or identity changed from the pre-import
            // snapshot) — an untouched pre-existing folder stays. Removals
            // that ultimately fail leave a tombstone so the stranded copy
            // cannot be rediscovered by a sync.
            let actual_cleanup_dest = captured_actual_cleanup_dest.clone();
            let planned_dest_for_cleanup = planned_dest_string.clone().map(PathBuf::from);
            let backup_for_cleanup = import_backup.clone();
            let cleanup_db = std::sync::Arc::clone(&state.db);
            let failed_dirs = tokio::task::spawn_blocking(move || {
                let mut failed: Vec<PathBuf> = Vec::new();
                let dest_restored = match &backup_for_cleanup {
                    Some((dest, backup)) => {
                        let outcome = restore_import_backup(dest, dest, backup, &cleanup_db);
                        if !outcome.dest_restored {
                            failed.push(dest.clone());
                        }
                        outcome.dest_restored
                    }
                    // No aside to restore from: nothing was verifiably
                    // restored at the planned destination, so a swapped-in
                    // copy there (the actual cleanup destination) must be
                    // removed (and tombstoned on failure) like any other.
                    None => false,
                };
                if let Some(actual) = actual_cleanup_dest {
                    // Never remove the just-restored planned destination
                    // (only when the previous copy was verifiably restored
                    // there); when the restore failed, `dest` is already in
                    // `failed` for tombstoning and the actual copy goes too
                    // only if it is a different folder.
                    let is_restored_planned =
                        dest_restored && planned_dest_for_cleanup.as_ref() == Some(&actual);
                    // The diff-attributed folder may not be this call's copy
                    // at all: a concurrent different-folder import swapping
                    // in meanwhile looks identical in the snapshot diff, and
                    // deleting its folder would leave its committed row
                    // dangling. Skip the removal when the folder is owned by
                    // another in-flight import (`IMPORTING_DIRS`) or already
                    // has a live row. This call's own planned destination is
                    // exempt from both checks: its importing registration is
                    // this call's guard (held until this command returns),
                    // and the planned row is the pre-existing row the
                    // restore-failure path above already accounts for.
                    let actual_str = actual.to_string_lossy().into_owned();
                    let is_own_planned = planned_dest_for_cleanup.as_ref().is_some_and(|planned| {
                        same_install_dir(&planned.to_string_lossy(), &actual_str)
                    });
                    if !is_restored_planned {
                        // Cover the destination with an importing
                        // registration for the whole removal span: a
                        // concurrent same-destination import checks the
                        // importing set and refuses instead of swapping its
                        // copy in during the retry backoff (which the blind
                        // retry would then delete from under its live row).
                        let _actual_cover = register_wallpaper_importing(&actual);
                        // Ownership/live-row is rechecked before EVERY
                        // attempt (the guarded retry re-runs the guard
                        // after each backoff sleep), not once up front.
                        // A live-row read *error* is distinguished from a
                        // proven live row: deletes fail closed in both
                        // cases, but only the proven-live/foreign cases
                        // leave the folder untombstoned (it belongs to a
                        // live row/another import); an unverifiable check
                        // tombstones the stranded copy below.
                        let guard_db = std::sync::Arc::clone(&cleanup_db);
                        let guard_actual_str = actual_str.clone();
                        let removal = remove_dir_all_with_retry_guarded(
                            &actual,
                            DELETE_RETRY_DELAYS,
                            |p| std::fs::remove_dir_all(p),
                            move || {
                                if is_own_planned {
                                    return Ok(());
                                }
                                // More than our own cover (1) covering this
                                // folder: a foreign import owns it now.
                                if wallpaper_importing_count_covering(&guard_actual_str) > 1 {
                                    return Err("foreign-import".to_string());
                                }
                                let conn = guard_db.lock();
                                match live_row_dirs_covering(&conn, &guard_actual_str) {
                                    Ok(rows) if rows.is_empty() => Ok(()),
                                    Ok(_) => Err("live-row".to_string()),
                                    Err(err) => Err(format!("live-row-check-failed: {err}")),
                                }
                            },
                        );
                        match removal {
                            Ok(()) => {}
                            Err(reason) if reason == "foreign-import" || reason == "live-row" => {
                                tracing::warn!(
                                    "import error cleanup: leaving {} in place ({reason})",
                                    actual.display()
                                );
                            }
                            Err(reason) => {
                                tracing::warn!(
                                    "import error cleanup: could not remove {} ({reason}); \
                                     tombstoning the stranded copy",
                                    actual.display()
                                );
                                failed.push(actual);
                            }
                        }
                    }
                }
                failed
            })
            .await
            .unwrap_or_default();
            for dir in &failed_dirs {
                tombstone_dir_best_effort(&state.db, dir);
            }
            // The release above switched showing monitors to photos: put them back even
            // though the import failed, instead of leaving them released.
            if let Some(id) = &planned_id {
                reapply_wallpaper(&app, &state, id, &showing).await;
            }
            return Err(err);
        }
    };
    // Upsert *before* reapplying: reapplying first would re-show from the stale pre-import
    // row. The tombstone clear is part of the commit: if it fails, the error is propagated
    // (after putting the released monitors back) instead of silently leaving the new item
    // hidden by its own pending-delete record.
    let fit = default_fit(&state);
    let mut refused_deleting = false;
    let mut refused_delete_completed = false;
    // Set only once the upsert itself has landed: a commit error before
    // that point (the upsert failing) leaves no live row denoting the
    // swapped-in copy, so it rolls back like a refusal below; errors
    // after it (live-row marker / tombstone clear / re-read) keep the
    // swapped folder under its live row.
    let mut commit_upserted = false;
    // Post-commit failures (live-row marker, tombstone clear, re-read),
    // surfaced separately at the end (after the aside cleanup and
    // reapply): they must not abort the commit path before the tombstone
    // clear / aside cleanup below, or the aside cleanup would be skipped —
    // leaving a committed live row hidden by its pre-existing tombstone
    // (no marker) until a sweep/retry, and the aside in place.
    let mut post_commit_errors: Vec<String> = Vec::new();
    let outcome = {
        let conn = state.db.lock();
        (|| {
            // A removal registered while the copy above ran owns this folder:
            // refuse the commit (no upsert, no tombstone clear) so the imported
            // copy cannot resurrect a row the in-flight delete is removing.
            // A delete that *completed* during the copy (tombstone cleared,
            // deleting-set unregistered) is caught by the completed-delete
            // generation snapshot taken before the copy — the set alone would
            // miss it; aborted deletes do not move that generation, so they
            // never refuse a commit that started before them. When the actual
            // destination matches the planned one the per-folder snapshot is
            // precise; an unplanned (or, via a mid-copy source change,
            // differently-planned) destination has no per-folder snapshot, so
            // the process-wide completed-delete counter taken at the same
            // moment is the fallback (conservatively refusing also on an
            // unrelated folder's completed delete — the import retries).
            let dest_matches_planned = planned_dest_string
                .as_deref()
                .is_some_and(|dest| same_install_dir(dest, &found.install_dir));
            let generation_changed = if import_guard.is_some() && dest_matches_planned {
                wallpaper_completed_delete_changed_since(&found.install_dir, import_generation)
            } else {
                wallpaper_delete_global_changed_since(import_completed_global)
            };
            // Also check the *planned* destination: when the actual destination
            // differs (the source changed mid-copy), a delete registered for the
            // planned folder during the copy must still refuse this commit —
            // the actual-folder check alone would miss it (the global generation
            // fallback only covers deletes that already completed).
            let planned_deleting = planned_dest_string
                .as_deref()
                .is_some_and(|dest| wallpaper_deleting_contains(dest));
            if wallpaper_deleting_contains(&found.install_dir)
                || planned_deleting
                || generation_changed
            {
                refused_deleting = true;
                // Completed (vs still in flight): the per-folder generation
                // moved — only a completed delete bumps it (persisted before
                // any tombstone clear, regardless of that clear's outcome),
                // so the bump alone proves completion; requiring the
                // tombstone to already be gone would miss a completed
                // delete whose clear failed/never ran and let the rollback
                // below restore the previous copy over it, resurrecting
                // the deleted folder. The deleting-set registration is
                // likewise not required to be gone: the delete holds it
                // until its function returns, after the bump, so in that
                // final window the registration is still present while the
                // delete is already complete. Only the per-folder snapshot
                // proves *this* folder completed — a global-counter change
                // may be an unrelated folder's delete, and the rollback
                // below must not throw away the planned folder's aside
                // copy on that suspicion alone. Decides the rollback below
                // (a completed delete keeps no copy).
                // Also when the source changed mid-copy (actual ≠ planned):
                // the snapshot generation belongs to the *planned* folder,
                // so a completed delete of the planned folder proves
                // completion just as directly — checking only the actual
                // folder missed it and the rollback below restored the
                // previous (planned) copy over the refused one, resurrecting
                // the folder the user deleted while the deleted files
                // lingered for the session. Both copies are discarded then.
                refused_delete_completed = import_guard.is_some()
                    && ((dest_matches_planned
                        && wallpaper_completed_delete_changed_since(
                            &found.install_dir,
                            import_generation,
                        ))
                        || planned_dest_string.as_deref().is_some_and(|planned| {
                            wallpaper_completed_delete_changed_since(planned, import_generation)
                        }));
                return Err(
                    "That wallpaper is being deleted; please try importing it again in a moment"
                        .to_string(),
                );
            }
            upsert_local(&conn, &found)?;
            commit_upserted = true;
            // The upserted row is live now, so mark it *before* attempting the tombstone
            // clear: if the clear fails, the marker keeps the row visible in listings and
            // its folder out of the startup sweep instead of leaving a live row
            // tombstoned. A successful (re)import into this folder is a legit recreate:
            // clear any pending-delete tombstone for it (canonically: the tombstone may
            // be stored under a different spelling than the recreated folder), or the
            // new item stays hidden by `list_items`, and the marker goes with it.
            if let Err(err) = set_live_row_override(&conn, &found.install_dir) {
                tracing::warn!(
                    "import committed {} but could not record its live-row marker: {err}",
                    found.install_dir
                );
                post_commit_errors
                    .push(format!("its live-row marker could not be recorded: {err}"));
            }
            // Cleared regardless of the marker outcome above: the marker only
            // protects the row while the tombstone stands, and the error is
            // surfaced (logged above, returned at the end) without skipping
            // this clear or the aside cleanup on the committed path. A clear
            // failure is likewise captured (not `?`): the commit already
            // landed, so the aside cleanup and reapply below must still run
            // and the error is surfaced at the end. The marker is only
            // cleared when the tombstone actually went away — while it
            // stands, the marker is the live row's protection.
            let tombstone_cleared = match clear_pending_delete_dir(&conn, &found.install_dir) {
                Ok(()) => true,
                Err(err) => {
                    tracing::warn!(
                        "import committed {} but could not clear its pending-delete \
                             record: {err}",
                        found.install_dir
                    );
                    post_commit_errors.push(format!(
                        "its pending-delete record could not be cleared: {err}"
                    ));
                    false
                }
            };
            if tombstone_cleared {
                let _ = clear_live_row_overrides_canonical(&conn, &found.install_dir);
            }
            // A re-read failure after the upsert likewise defers to the end
            // (captured, row treated as unreadable below) instead of
            // skipping the aside cleanup on the committed path.
            match db::get_wallpaper(&conn, &found.wallpaper_id) {
                Ok(row) => Ok(row),
                Err(err) => {
                    post_commit_errors.push(format!(
                        "the imported wallpaper could not be re-read: {err}"
                    ));
                    Ok(None)
                }
            }
        })()
    };
    let row = match outcome {
        Ok(row) => row,
        Err(err) => {
            if refused_deleting || !commit_upserted {
                // The swap already landed before this refusal (or before
                // the upsert failed — a non-refusal commit error with no
                // live row denoting the new copy): remove the
                // just-imported copy and restore the previous folder moved
                // aside above, instead of leaving the new copy orphaned on
                // disk (no row was upserted). Errors after the upsert
                // (e.g. the tombstone clear) keep the swapped folder: a
                // live row denotes the new copy.
                // Exception: a delete that *completed* during the copy owns
                // the outcome outright — restoring the previous copy would
                // resurrect the very folder the user deleted (with no
                // tombstone left to sweep it), so both copies go.
                if refused_delete_completed {
                    let (new_dir, backup) = (
                        PathBuf::from(&found.install_dir),
                        import_backup.as_ref().map(|(_, backup)| backup.clone()),
                    );
                    // Retried removals; a new copy that still cannot be
                    // removed is tombstoned below (its delete already
                    // completed, so no live row denotes it) so a sync cannot
                    // resurrect it, while the deferred aside keeps its
                    // discard marker for the startup sweep.
                    // Actual ≠ planned: guard the removal like the
                    // error-path cleanup (a concurrent committed import
                    // owning the actual folder keeps it, untombstoned).
                    // This call's own planned destination stays exempt
                    // (blind retry), as in the error path.
                    let planned_for_guard = import_backup
                        .as_ref()
                        .map(|(dest, _)| dest.clone())
                        .or_else(|| planned_dest_string.clone().map(PathBuf::from));
                    let guard_db = std::sync::Arc::clone(&state.db);
                    let failed_dirs = tokio::task::spawn_blocking(move || {
                        let dest_cover = register_wallpaper_importing(&new_dir);
                        let mut failed = Vec::new();
                        let is_own_planned = planned_for_guard.as_ref().is_some_and(|planned| {
                            same_install_dir(&planned.to_string_lossy(), &new_dir.to_string_lossy())
                        });
                        if is_own_planned {
                            if !remove_dir_all_retry(&new_dir) {
                                failed.push(new_dir.clone());
                            }
                        } else {
                            match remove_refused_import_dir(&new_dir, &guard_db) {
                                Ok(()) => {}
                                Err(reason)
                                    if reason == "foreign-import" || reason == "live-row" =>
                                {
                                    tracing::warn!(
                                        "import refusal rollback: leaving {} in place \
                                         ({reason}); a concurrent committed import owns it",
                                        new_dir.display()
                                    );
                                }
                                Err(reason) => {
                                    tracing::warn!(
                                        "import refusal rollback: could not remove {} \
                                         ({reason}); tombstoning the stranded copy",
                                        new_dir.display()
                                    );
                                    failed.push(new_dir.clone());
                                }
                            }
                        }
                        if let Some(backup) = &backup {
                            // Discard marker first: if this removal fails
                            // (locked) or the app crashes here, the startup
                            // sweep must discard the leftover aside instead
                            // of resurrecting the deleted folder from it.
                            write_import_backup_discard_marker(backup);
                            if remove_dir_all_retry(backup) {
                                let _ = std::fs::remove_file(import_backup_marker_path(backup));
                                let _ =
                                    std::fs::remove_file(import_backup_discard_marker_path(backup));
                            }
                        }
                        drop(dest_cover);
                        failed
                    })
                    .await
                    .unwrap_or_default();
                    for dir in &failed_dirs {
                        tombstone_dir_best_effort(&state.db, dir);
                    }
                } else if let Some((dest, backup)) = &import_backup {
                    let (new_dir, dest, backup) = (
                        PathBuf::from(&found.install_dir),
                        dest.clone(),
                        backup.clone(),
                    );
                    let (new_dir_for_tombstone, dest_for_tombstone) =
                        (new_dir.clone(), dest.clone());
                    let restore_db = std::sync::Arc::clone(&state.db);
                    let outcome = tokio::task::spawn_blocking(move || {
                        restore_import_backup(&new_dir, &dest, &backup, &restore_db)
                    })
                    .await
                    .unwrap_or(ImportRestoreOutcome {
                        dest_restored: false,
                        new_dir_cleared: false,
                        new_dir_preserved: false,
                    });
                    // Per-destination tombstoning: only a folder whose
                    // restore actually failed is tombstoned (the refused
                    // copy still lingering at `new_dir`, or the planned
                    // destination the previous copy could not be restored
                    // over). A verified live row for the planned folder
                    // makes the startup sweep clear the tombstone again
                    // (and restore the aside) instead of deleting it.
                    // A preserved folder belongs to a concurrent committed
                    // import: never tombstone it (the sweep would chase a
                    // live row's folder).
                    if !outcome.new_dir_cleared && !outcome.new_dir_preserved {
                        tombstone_dir_best_effort(&state.db, &new_dir_for_tombstone);
                    }
                    if !outcome.dest_restored && dest_for_tombstone != new_dir_for_tombstone {
                        tombstone_dir_best_effort(&state.db, &dest_for_tombstone);
                    }
                } else {
                    // No previous copy was set aside (first import, or the
                    // aside move failed): still remove the refused copy so it
                    // cannot be rediscovered as an orphan. The importing
                    // cover (registered for the actual destination, known
                    // only now) keeps a starting delete's guarded removal
                    // standing down while the refused copy is taken away.
                    let new_dir = PathBuf::from(&found.install_dir);
                    // Actual ≠ planned: guard under the same
                    // foreign-import/live-row check as the error-path
                    // cleanup; a preserved folder is left untombstoned.
                    // This call's own planned destination stays exempt.
                    let planned_for_guard = planned_dest_string.clone().map(PathBuf::from);
                    let guard_db = std::sync::Arc::clone(&state.db);
                    let removal = tokio::task::spawn_blocking(move || {
                        let dest_cover = register_wallpaper_importing(&new_dir);
                        let is_own_planned = planned_for_guard.as_ref().is_some_and(|planned| {
                            same_install_dir(&planned.to_string_lossy(), &new_dir.to_string_lossy())
                        });
                        let result = if is_own_planned {
                            if remove_dir_all_retry(&new_dir) {
                                Ok(())
                            } else {
                                Err("remove-failed".to_string())
                            }
                        } else {
                            remove_refused_import_dir(&new_dir, &guard_db)
                        };
                        drop(dest_cover);
                        result
                    })
                    .await
                    .unwrap_or_else(|_| Err("remove-task-failed".to_string()));
                    match removal {
                        Ok(()) => {}
                        Err(reason) if reason == "foreign-import" || reason == "live-row" => {
                            tracing::warn!(
                                "import refusal rollback: leaving {} in place ({reason}); \
                                 a concurrent committed import owns it",
                                found.install_dir
                            );
                        }
                        Err(_) => {
                            tombstone_dir_best_effort(
                                &state.db,
                                &PathBuf::from(&found.install_dir),
                            );
                        }
                    }
                }
            }
            reapply_wallpaper(&app, &state, &found.wallpaper_id, &showing).await;
            return Err(err);
        }
    };
    // Committed: the aside copy of the previous import is no longer needed.
    if let Some((planned_dest, backup)) = &import_backup {
        let planned_dest = planned_dest.clone();
        let backup = backup.clone();
        let actual_dest = found.install_dir.clone();
        let db = std::sync::Arc::clone(&state.db);
        let _ = tokio::task::spawn_blocking(move || {
            // Actual destination differs from the planned one (the source
            // changed between planning and copying): the aside holds the
            // *planned* folder's previous copy, which a still-live row may
            // denote. Deleting it here would destroy that copy from under
            // its row; restore it to the planned destination instead
            // (in-process below when that destination is missing). When the
            // destinations match, the live row denotes the just-imported
            // copy and the aside is the superseded previous one.
            let planned_string = planned_dest.to_string_lossy().into_owned();
            if !same_install_dir(&actual_dest, &planned_string) {
                let live_denotes_planned = {
                    let conn = db.lock();
                    // Fail closed on a read error: keep the copy.
                    live_row_dirs_covering(&conn, &planned_string)
                        .map(|rows| !rows.is_empty())
                        .unwrap_or(true)
                };
                if live_denotes_planned {
                    // Restore the planned copy immediately, in-process, when
                    // the planned destination is currently missing (the
                    // aside move took it and nothing recreated it): waiting
                    // for the startup sweep would leave the live row pointing
                    // at a missing folder until the next launch. When the
                    // destination exists (something recreated it) or the
                    // rename fails, leave the aside (marker included) for
                    // the sweep instead of displacing whatever is there.
                    if std::fs::symlink_metadata(&planned_dest).is_err() {
                        match std::fs::rename(&backup, &planned_dest) {
                            Ok(()) => {
                                let _ =
                                    std::fs::remove_file(import_backup_marker_path(&backup));
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "could not restore the planned import {} to {} in-process ({err}); leaving it for the startup sweep",
                                    backup.display(),
                                    planned_dest.display()
                                );
                            }
                        }
                    }
                    return;
                }
            }
            if let Err(err) = std::fs::remove_dir_all(&backup) {
                if backup.exists() {
                    tracing::warn!(
                        "import committed but removing the previous copy {} failed: {err}",
                        backup.display()
                    );
                }
            }
            // Only drop the marker once the aside is actually gone: an
            // unconditional removal after a failed `remove_dir_all` left
            // the surviving aside unmarked, so the startup sweep could
            // not tell it was a committed import's previous copy.
            if std::fs::symlink_metadata(&backup).is_err() {
                let _ = std::fs::remove_file(import_backup_marker_path(&backup));
            }
        })
        .await;
    }
    reapply_wallpaper(&app, &state, &found.wallpaper_id, &showing).await;
    // Deferred monitor sources materialized by the upsert above (queued by
    // `upsert_local`, which runs without an `AppHandle`) go live now.
    if let Err(err) =
        crate::commands::backup::drain_pending_monitor_refresh(&app, &state, &[]).await
    {
        // Best-effort post-commit bookkeeping: the import committed and
        // the source is persisted; the failed refresh stays queued for
        // the next drain instead of failing the import.
        tracing::warn!("import could not drain every pending monitor refresh: {err}");
    }
    state.library.invalidate(Path::new(&found.install_dir));
    // The commit (row, tombstone clear, aside cleanup, reapply) all landed;
    // only post-commit bookkeeping (live-row marker / tombstone clear /
    // re-read) failed. Surface that separately now instead of aborting
    // before the clear/cleanup above.
    if !post_commit_errors.is_empty() {
        return Err(format!("Imported, but {}.", post_commit_errors.join("; ")));
    }
    row.and_then(|r| state.library.item(&r, fit))
        .ok_or_else(|| "The imported wallpaper could not be read".to_string())
}

/// Removes the wallpaper from the library. Files are deleted only for items TruongPaper
/// downloaded or imported itself (`<app_data>/wallpapers/workshop/<id>` or a direct child of
/// `<app_data>/wallpapers/local`); folders owned by a local Steam install are left for Steam.
#[tauri::command]
pub async fn library_delete_wallpaper(
    app: AppHandle,
    state: State<'_, AppState>,
    wallpaper_id: String,
) -> Result<(), String> {
    // Record the pending folder deletion *before* switching monitors off or touching the
    // row: if recording fails, abort here with everything intact (monitors still showing
    // the wallpaper, row present). If file removal then fails (or the app exits), the
    // startup sweep retries it and the folder cannot resurrect. This tombstones *every*
    // folder, including Steam-managed ones (whose files are left for Steam below): without
    // a record a sync would rediscover the folder and resurrect the library row the user
    // just deleted. The sweep keeps non-owned tombstones (it only deletes files for
    // app-owned folders) and sync/listings honor them.
    // Unique owner token for this delete call: only the call whose token ends up stored
    // (at tombstone creation below, or claimed by the row-deletion winner) may clear the
    // tombstone, so a concurrent duplicate delete cannot clear the winner's tombstone.
    let delete_token = db::new_id("pending-delete");
    // Register the folder in the deleting-set at delete start, under the same
    // DB lock as the tombstone/token writes below and *before* the row
    // deletion and `switch_monitors_off`: an import/download/sync commit
    // checks the set under this lock, so registering here (rather than only
    // at the removal loop, after the row is gone and monitors are switched)
    // closes the whole window in which a commit could recreate the folder
    // being deleted. Held in this outer binding so every abort path (the
    // `?`s below, a lost row-deletion race) unregisters by RAII drop, and the
    // normal path keeps it until after the tombstone clear at the end.
    let mut _deleting_registration: Option<DeletingDirGuard> = None;
    // Registration for the row's *final* path, taken when the returned row
    // (below) shows a sync moved the folder between the preamble snapshot
    // above and the row deletion: the tombstone/guard must bind the final
    // path the removal actually targets, or the moved-to folder has no
    // tombstone and the next sync resurrects it.
    let mut _deleting_registration_final: Option<DeletingDirGuard> = None;
    let mut pending_dir = {
        let conn = state.db.lock();
        seed_completed_delete_generations(&conn);
        let row = db::get_wallpaper(&conn, &wallpaper_id)?
            .ok_or_else(|| format!("Wallpaper '{wallpaper_id}' is not in the library"))?;
        _deleting_registration = Some(register_wallpaper_deleting(&row.install_dir));
        // No completed-delete generation bump here: registration in the
        // deleting-set (same lock) is the in-flight signal import/download
        // commits refuse on, and the completed generation moves only when
        // this delete's owned removal actually completes (below) — an
        // aborted delete that rolls back must not refuse commits that
        // started before it.
        // Claim ownership when this call creates the tombstone (the token is stored
        // *before* the tombstone is added, so a token-write failure aborts with
        // everything intact, and a concurrent duplicate that finds the tombstone
        // already present never overwrites the creator's token), and also adopt a
        // pre-existing tombstone that has no recorded owner (legacy/crashed delete):
        // without an owner this retry could neither clear the tombstone on success
        // nor roll it back on failure. All under this lock, so concurrent duplicates
        // serialize and only the first adopts.
        let already_pending = db::pending_delete_dirs(&conn)?
            .iter()
            .any(|d| same_install_dir(d, &row.install_dir));
        if !already_pending || pending_delete_owner_token(&conn, &row.install_dir).is_none() {
            set_pending_delete_owner_token(&conn, &row.install_dir, &delete_token)?;
        }
        db::add_pending_delete_dir(&conn, &row.install_dir).map_err(|err| {
            tracing::error!(
                "could not record pending delete for {}: {err}",
                row.install_dir
            );
            format!(
                "Could not record the pending deletion for '{}': {err}",
                row.install_dir
            )
        })?;
        // Only now that the token and tombstone writes have succeeded may a fresh
        // attempt supersede any live-row override an earlier failed rollback left
        // behind: from here on the tombstone must hide/sweep normally again.
        // Cleared canonically: an exact-spelling clear would miss a marker stored
        // under a pre-move spelling (the sweep/listings detect markers canonically).
        // Clearing it before the fallible writes above would, on their failure,
        // strip the protection from a still-live row whose delete just aborted.
        let _ = clear_live_row_overrides_canonical(&conn, &row.install_dir);
        row.install_dir.clone()
    };
    // Delete the row *first*, before switching monitors off or scrubbing playlists:
    // those two are not rollback-able (a scrubbed playlist entry and a switched-away
    // monitor cannot be restored from the tombstone alone), so if the row removal fails
    // the only rollback needed is clearing the tombstone, with everything else intact.
    // (The tombstone above still prevents a concurrent sync from resurrecting the folder
    // in the window before the row goes; once the row is gone, a sync cannot recreate it
    // while the switch/scrub below runs, and an apply read of the row simply fails.)
    let row = {
        let conn = state.db.lock();
        // Final-path rebind *before* the row goes, under this same lock: a
        // sync may have moved the row (and its folder) between the preamble
        // snapshot and this lock acquisition, and the tombstone/guard must
        // bind the folder the removal actually targets. Rebinding here —
        // rather than from the already-deleted returned row — means a claim
        // failure aborts fail-closed with the row and folder still
        // consistent (row live at the final path, both tombstone claims
        // rolled back), instead of proceeding unguarded past a deleted row
        // with only the old-path tombstone (the removal guard would stand
        // down on the token check, and the next sync would resurrect the
        // moved folder). The lock is held across the read and the deletion
        // below, so the returned row cannot diverge from this read.
        match db::get_wallpaper(&conn, &wallpaper_id) {
            Err(err) => {
                return Err(
                    match rollback_pending_delete(&conn, &pending_dir, &delete_token) {
                        Ok(()) => err,
                        Err(rollback_err) => format!("{err}; {rollback_err}"),
                    },
                );
            }
            Ok(None) => {
                return Err(
                    match rollback_pending_delete(&conn, &pending_dir, &delete_token) {
                        Ok(()) => {
                            format!("Wallpaper '{wallpaper_id}' is not in the library")
                        }
                        Err(rollback_err) => {
                            format!(
                                "Wallpaper '{wallpaper_id}' is not in the library; {rollback_err}"
                            )
                        }
                    },
                );
            }
            Ok(Some(pre_row)) if !same_install_dir(&pre_row.install_dir, &pending_dir) => {
                let old_pending_dir = pending_dir.clone();
                let old_owned_by_us = pending_delete_owner_token(&conn, &old_pending_dir)
                    .as_deref()
                    == Some(delete_token.as_str());
                _deleting_registration_final =
                    Some(register_wallpaper_deleting(&pre_row.install_dir));
                pending_dir = pre_row.install_dir.clone();
                if let Err(err) =
                    claim_pending_delete_with_retry(&conn, &pending_dir, &delete_token)
                {
                    // Abort fail-closed: the row is still live at the final
                    // path. Roll the final-path claim back (marking/clearing
                    // per ownership) and clear the superseded preamble
                    // tombstone when it is ours — its rollback would no-op
                    // (no live row denotes the old path any more).
                    let mut messages = vec![format!(
                        "Could not record the pending deletion for '{pending_dir}' \
                         (moved from '{old_pending_dir}'): {err}"
                    )];
                    if let Err(rollback_err) =
                        rollback_pending_delete(&conn, &pending_dir, &delete_token)
                    {
                        messages.push(rollback_err);
                    }
                    if old_owned_by_us {
                        if let Err(clear_err) = clear_pending_delete_dir(&conn, &old_pending_dir) {
                            messages.push(format!(
                                "could not clear its superseded pending-delete record \
                                 at {old_pending_dir}: {clear_err}"
                            ));
                        }
                    }
                    return Err(messages.join("; "));
                }
                // The preamble tombstone at the old path is cleared only when
                // this call owns it (its token is ours); a foreign owner's
                // tombstone (a concurrent duplicate's) is left for its
                // owner/sweep.
                if old_owned_by_us {
                    if let Err(err) = clear_pending_delete_dir(&conn, &old_pending_dir) {
                        tracing::warn!(
                            "deleted {pending_dir} but could not clear its superseded \
                             pending-delete record at {old_pending_dir}: {err}"
                        );
                    }
                }
            }
            Ok(Some(_)) => {}
        }
        match db::delete_wallpaper(&conn, &wallpaper_id) {
            Ok(Some(row)) => {
                // Defensive belt (unreachable while the pre-delete rebind
                // above holds this lock across read+delete): if the returned
                // row somehow diverged, claim the final path with the same
                // bounded retry and abort the removal on failure — never
                // proceed past a deleted row with no tombstone binding the
                // folder being removed.
                if !same_install_dir(&row.install_dir, &pending_dir) {
                    let old_pending_dir = pending_dir.clone();
                    _deleting_registration_final =
                        Some(register_wallpaper_deleting(&row.install_dir));
                    pending_dir = row.install_dir.clone();
                    if let Err(err) =
                        claim_pending_delete_with_retry(&conn, &pending_dir, &delete_token)
                    {
                        // The row is already deleted, so this is a
                        // post-row-deletion failure: bump the completed-
                        // delete generation (same lock) before returning,
                        // like the removal outcomes at the end of this
                        // function — otherwise an import/download that
                        // snapshotted the generation before this delete
                        // commits anyway and resurrects the folder. The
                        // tombstone stays for the startup sweep.
                        let _persisted = note_wallpaper_completed_delete(Some(&conn), &pending_dir);
                        return Err(format!(
                            "Deleted {old_pending_dir} (moved to {pending_dir}) but could \
                             not record its pending-delete ownership at the final path: \
                             {err}; the folder was left in place for the startup sweep"
                        ));
                    }
                }
                // This call won the row deletion, so it owns the tombstone from here:
                // claim the token (overwriting a concurrent creator's) and re-assert the
                // tombstone in case a loser's rollback cleared it. Fail closed (bounded
                // retry first) like the rebinds above: proceeding would run the
                // non-rollback-able switch/scrub below and only stand down later at
                // the removal guard's owner check — leaving monitors switched and
                // playlists scrubbed for a removal that never happens. Aborting here
                // keeps the preamble tombstone for the startup sweep with the folder
                // (and its files) untouched.
                if let Err(err) =
                    claim_pending_delete_with_retry(&conn, &pending_dir, &delete_token)
                {
                    tracing::error!(
                        "deleted {pending_dir} but could not claim its pending-delete ownership: {err}"
                    );
                    // Post-row-deletion failure: bump the completed-delete
                    // generation (same lock) before returning, like the
                    // removal outcomes at the end of this function —
                    // otherwise an import/download that snapshotted the
                    // generation before this delete resurrects the folder.
                    let _persisted = note_wallpaper_completed_delete(Some(&conn), &pending_dir);
                    return Err(format!(
                        "Deleted {pending_dir} but could not claim its pending-delete \
                         ownership: {err}; the folder was left in place for the startup sweep"
                    ));
                }
                row
            }
            Err(err) => {
                return Err(
                    match rollback_pending_delete(&conn, &pending_dir, &delete_token) {
                        Ok(()) => err,
                        Err(rollback_err) => format!("{err}; {rollback_err}"),
                    },
                );
            }
            Ok(None) => {
                // The row was already gone when this call's delete ran: a concurrent
                // duplicate delete won (this call's preamble found the row moments
                // earlier) and owns the tombstone. Never clear it here — that would
                // cancel the winner's pending folder deletion. Its stored owner token
                // is not ours, so the owner-checked rollback is a no-op in practice;
                // it runs for symmetry and stays a no-op.
                return Err(
                    match rollback_pending_delete(&conn, &pending_dir, &delete_token) {
                        Ok(()) => {
                            format!("Wallpaper '{wallpaper_id}' is not in the library")
                        }
                        Err(rollback_err) => {
                            format!(
                                "Wallpaper '{wallpaper_id}' is not in the library; {rollback_err}"
                            )
                        }
                    },
                );
            }
        }
    };
    // The row is gone: any live-row override is stale now (a leftover would make the
    // sweep skip this folder's pending deletion). Best effort with a loud log — failing
    // windows here must not be reported as a failed delete, the row is already deleted.
    {
        let conn = state.db.lock();
        // Canonical: a marker left under a different spelling would otherwise survive
        // and (with the sweep's verified-live-row rule) linger misleadingly.
        let _ = clear_live_row_overrides_canonical(&conn, &pending_dir);
    }
    let (switched, _captured, _switched_sources) =
        switch_monitors_off(&app, &state, &wallpaper_id, true).await;
    state.host.unmount_if(&wallpaper_id);

    let install_dir = PathBuf::from(&row.install_dir);
    // Recheck the row path at removal time, under the DB lock: the removal
    // below targets the returned row's `install_dir`, so the tombstone and
    // deleting-guard queried by the removal guard must bind that same path
    // (the row-deletion rebind above normally already did; this covers any
    // path that diverged since). Rebind here, before the removal clones
    // `pending_dir`, so every removal-path check keys on the final folder.
    {
        let conn = state.db.lock();
        if !same_install_dir(&row.install_dir, &pending_dir) {
            let old_pending_dir = pending_dir.clone();
            _deleting_registration_final = Some(register_wallpaper_deleting(&row.install_dir));
            pending_dir = row.install_dir.clone();
            // Fail closed like the row-deletion rebind: a failed claim here
            // aborts the removal (bounded retry first) instead of proceeding
            // toward the folder with no tombstone binding its final path.
            if let Err(err) = claim_pending_delete_with_retry(&conn, &pending_dir, &delete_token) {
                // Post-row-deletion failure (the row went earlier in this
                // call): bump the completed-delete generation (same lock)
                // before returning, like the removal outcomes at the end
                // of this function — otherwise an import/download that
                // snapshotted the generation before this delete
                // resurrects the folder. The tombstone stays.
                let _persisted = note_wallpaper_completed_delete(Some(&conn), &pending_dir);
                return Err(format!(
                    "Deleted {old_pending_dir} (moved to {pending_dir}) but could not \
                     rebind its pending-delete ownership at the final path: {err}; \
                     the folder was left in place for the startup sweep"
                ));
            }
        }
    }
    state.library.invalidate(&install_dir);
    if let Some(preview) = &row.preview_path {
        state.library.forget_preview(Path::new(preview));
    }
    let workshop_root = state.workshop_dir();
    let local_root = local_dir(&state);
    let owned = is_strictly_within(&install_dir, &workshop_root)
        || is_direct_child(&install_dir, &local_root);
    // The render thread releases the scene (and its mmap of scene.pkg) a moment after the
    // monitor switched; give it that moment before the first attempt.
    let first_delay = if switched {
        DELETE_SETTLE
    } else {
        Duration::ZERO
    };
    let db_for_removal = std::sync::Arc::clone(&state.db);
    let pending_dir_for_removal = pending_dir.clone();
    let delete_token_for_removal = delete_token.clone();
    // The deleting-set registration taken at delete start (above) is still
    // held here — before the removal loop and until after the tombstone clear
    // below — so an import committing while the guard drops the DB lock
    // before each `remove_dir_all` cannot recreate the folder being deleted.
    // Re-run the owner/live-row recheck under the DB lock before starting.
    let removed = if owned {
        let checked = {
            let conn = state.db.lock();
            pending_delete_removal_guard(&conn, &pending_dir, &delete_token)
        };
        match checked {
            Ok(()) => {
                match tokio::task::spawn_blocking(move || {
                    std::thread::sleep(first_delay);
                    // Re-verify ownership + liveness before *every* removal attempt
                    // (the guard runs inside the retry loop, including after each
                    // backoff sleep): this call must still own the tombstone and no
                    // live row may denote the folder again (a recreate / re-import
                    // during the settle+switch window, or during the retries
                    // themselves while Windows holds a file). Ownership or liveness
                    // changed underneath us → do not delete; the new owner (or the
                    // startup sweep, which re-checks live rows itself) handles the
                    // files. A live-row read failure also aborts (fail closed).
                    remove_dir_all_with_retry_guarded(
                        &install_dir,
                        DELETE_RETRY_DELAYS,
                        |p| std::fs::remove_dir_all(p),
                        || {
                            let conn = db_for_removal.lock();
                            if !wallpaper_deleting_contains(&pending_dir_for_removal) {
                                return Err(
                                    "Removed from library but deleting files was skipped: \
                                     the pending delete is no longer registered"
                                        .to_string(),
                                );
                            }
                            pending_delete_removal_guard(
                                &conn,
                                &pending_dir_for_removal,
                                &delete_token_for_removal,
                            )
                        },
                    )
                    .map_err(|e| {
                        if e.starts_with("Removed from library but deleting files was skipped") {
                            e
                        } else {
                            format!("Removed from library but deleting files failed: {e}")
                        }
                    })
                })
                .await
                {
                    Ok(result) => result,
                    Err(e) => Err(e.to_string()),
                }
            }
            Err(err) => Err(err),
        }
    } else {
        Ok(())
    };
    // `_deleting_registration` is released only after the tombstone clear
    // below has run (it lives until the end of this function); dropping it
    // here would reopen the folder to imports before its outcome is recorded.
    // Only clear the tombstone when the files were actually deleted (app-owned). For a
    // Steam-managed folder the files stay, so the tombstone must stay too, or the next
    // sync resurrects the row.
    if removed.is_ok() && owned {
        // Owner-checked clear: only the call that claimed the tombstone at its row
        // deletion may clear it (a concurrent duplicate's success/rollback must not).
        let conn = state.db.lock();
        // Completed-delete bump (same lock), recorded at owned-removal
        // success *before* the tombstone clear and regardless of its
        // outcome: the row and files are gone either way (a failed clear
        // leaves the tombstone for the startup sweep), so an
        // import/download that snapshotted the generation before this
        // delete must still refuse its commit instead of resurrecting
        // the folder — including when the clear itself fails. The bump
        // also runs when the owner token no longer matches (a concurrent
        // claim superseded ours after the files were removed): the row is
        // gone, so the completed generation must still move; only the
        // tombstone *clear* stays owner-checked.
        // A persistence failure must not clear the tombstone: the in-memory
        // generation alone would reset at restart, and the cleared tombstone
        // would let a later commit resurrect the folder unchecked. Keeping
        // the tombstone makes the startup sweep retry persist + clear.
        let persisted = note_wallpaper_completed_delete(Some(&conn), &pending_dir);
        if !persisted {
            tracing::warn!(
                "deleted {pending_dir} but its completed-delete generation could not be \
                 persisted; keeping its pending-delete record for the startup sweep"
            );
        } else if pending_delete_owner_token(&conn, &pending_dir).as_deref()
            == Some(delete_token.as_str())
        {
            if let Err(err) = clear_pending_delete_dir_with_retry(&conn, &pending_dir) {
                tracing::warn!(
                    "deleted {pending_dir} but could not clear its pending-delete record: {err}"
                );
            }
        }
    } else {
        // Every remaining outcome also removed the library row (this call
        // won the row deletion above; there is no rollback past that point):
        // a non-owned (Steam-managed) folder keeps its files and tombstone
        // by design, an importing stand-down skipped the files because an
        // import owns the destination right now, and an owned removal that
        // ultimately failed (locked files after the retries, or a guarded
        // stand-down) leaves the tombstone for the startup sweep. In all
        // cases the row this delete snapshotted against is gone, so an
        // import/download that snapshotted the generation before this
        // delete must still refuse its commit instead of resurrecting the
        // row (the importer clears the tombstone on commit). Bump under
        // the DB lock, like the owned-removal bump above; the tombstone
        // stays in all these cases.
        let conn = state.db.lock();
        // The tombstone stays in this branch either way; a persistence
        // failure is logged by the bump itself and retried by the sweep.
        let _persisted = note_wallpaper_completed_delete(Some(&conn), &pending_dir);
    }
    removed
}

/// Startup recovery for import asides (see [`import_backup_prefix`]): an
/// aside left by a crashed import is restored when its destination folder
/// is missing (the crash landed between the aside move and the swap, so the
/// previous copy is the folder the row denotes) and discarded when the
/// destination exists (the swap landed; the aside is the superseded copy)
/// or carries a discard marker (see [`import_backup_discard_marker_path`]:
/// a completed-delete rollback left it behind on purpose).
/// Runs only at startup, in a fresh process where no import can still own
/// an aside, so marker age does not gate it — the creation marker governs
/// the in-process stale cleanup instead. Runs *before* the pending-delete
/// sweep below, so a restored folder under a pending delete is then removed
/// by that sweep rather than resurrected after it.
///
/// Multiple retained asides for one folder are ONE recovery decision, not
/// independent per-aside restores: processed entry-by-entry, the
/// last-enumerated aside won — it could delete the just-restored good copy
/// at `dest` and rename its own (possibly uncommitted) copy over it, so the
/// live row ended up denoting the wrong content. Instead the newest valid
/// aside (discard-marked ones are never candidates; newest by creation
/// marker, markerless legacy asides oldest) is the only one restored, and
/// the others are deleted only after the destination has been validated
/// (present as a directory and, when the selected marker recorded an
/// origin identity, still that folder). A failed restore retains every
/// other aside for a later sweep.
fn sweep_import_asides(conn: &rusqlite::Connection, local_root: &Path) {
    let Ok(entries) = std::fs::read_dir(local_root) else {
        return;
    };
    // Group asides by the folder they belong to first (orphan-marker litter
    // cleared on the way): the recovery decision below is per folder.
    let mut by_folder: std::collections::BTreeMap<String, Vec<PathBuf>> =
        std::collections::BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if let Some(marker_target) = name.strip_suffix(".created") {
            // Orphan markers (aside already gone) are just litter.
            if !local_root.join(marker_target).exists() {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if let Some(marker_target) = name.strip_suffix(".discard") {
            // Orphan discard markers (aside already gone) are just litter.
            if !local_root.join(marker_target).exists() {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        let Some(folder) = import_backup_folder(&name) else {
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        by_folder.entry(folder).or_default().push(path);
    }
    for (folder, asides) in by_folder {
        let dest = local_root.join(folder);
        let _deleting = register_wallpaper_deleting(&dest.to_string_lossy());
        // Discard-marked asides are never restore candidates (explicit
        // completed-delete rollback instruction): remove them now and keep
        // them out of the newest-valid selection below.
        let mut candidates: Vec<PathBuf> = Vec::new();
        // A discard-marked (superseded) aside whose removal fails this
        // sweep is still on disk: the destination must not be deleted to
        // restore over it (see the stranded check below) — it is retried
        // here on the next startup instead.
        let mut superseded_leftover = false;
        for path in asides {
            if std::fs::symlink_metadata(import_backup_discard_marker_path(&path)).is_ok() {
                if std::fs::remove_dir_all(&path).is_ok()
                    || std::fs::symlink_metadata(&path).is_err()
                {
                    let _ = std::fs::remove_file(import_backup_marker_path(&path));
                    let _ = std::fs::remove_file(import_backup_discard_marker_path(&path));
                } else {
                    superseded_leftover = true;
                }
                continue;
            }
            candidates.push(path);
        }
        if candidates.is_empty() {
            continue;
        }
        // Newest valid aside first: creation-marker time (a markerless
        // legacy aside sorts oldest), path as a deterministic tie-break.
        candidates.sort_by(|a, b| {
            let created_a = import_backup_created_at(a).unwrap_or(SystemTime::UNIX_EPOCH);
            let created_b = import_backup_created_at(b).unwrap_or(SystemTime::UNIX_EPOCH);
            created_b.cmp(&created_a).then_with(|| b.cmp(a))
        });
        let selected = candidates[0].clone();
        let others: Vec<PathBuf> = candidates[1..].to_vec();
        // Whether `dest` verifiably holds the folder just renamed there:
        // present as a directory and, when the selected aside's marker
        // recorded its origin folder's identity, still that same folder
        // (the rename preserves it; anything else landing there fails).
        let dest_validated = |aside: &Path| -> bool {
            std::fs::symlink_metadata(&dest).is_ok_and(|meta| meta.is_dir())
                && match import_backup_origin_identity(aside) {
                    Some(origin) => dir_identity_string(&dest).as_deref() == Some(origin.as_str()),
                    None => true,
                }
        };
        // Discards `paths`, returning whether *every* one is gone. Each
        // aside is discard-marked *before* its removal attempt: if that
        // removal fails (locked files), the leftover is a marked
        // superseded aside — never a restore candidate on the next sweep —
        // so it is retried as a discard rather than being renamed over a
        // validated destination (which would revert the folder to the
        // older aside's content).
        let discard_asides = |paths: &[PathBuf]| -> bool {
            let mut all_discarded = true;
            for path in paths {
                write_import_backup_discard_marker(path);
                if std::fs::remove_dir_all(path).is_ok() || std::fs::symlink_metadata(path).is_err()
                {
                    let _ = std::fs::remove_file(import_backup_marker_path(path));
                    let _ = std::fs::remove_file(import_backup_discard_marker_path(path));
                } else {
                    all_discarded = false;
                }
            }
            all_discarded
        };
        if std::fs::symlink_metadata(&dest).is_ok() {
            // Distinguish a tombstoned stranded destination from a
            // legitimately swapped-in copy: when a tombstone covers
            // `dest` *and* a live row still denotes it, the folder at
            // `dest` is normally the refused copy a failed rollback could
            // not restore over (the live row is the previous copy's), so
            // the selected aside is restored OVER it (dest removed first)
            // instead of being discarded as superseded. Two identity
            // checks keep a legitimately committed copy at `dest` from
            // being mistaken for that refused copy: a live-row override
            // marker covering `dest` (set by a commit whose tombstone
            // clear failed, which asserts the folder at `dest` is the live
            // row's own copy), any candidate aside marker's recorded
            // origin identity matching `dest` itself (the folder at
            // `dest` *is* the original copy an aside was made from), and
            // no superseded discard-marked aside left over from an earlier
            // validated decision. Any read failure leaves every aside for
            // a later sweep.
            let dest_string = dest.to_string_lossy().into_owned();
            let (stranded, _stranded_except_leftover) = match (
                db::pending_delete_dirs(conn),
                live_row_dirs_covering(conn, &dest_string),
            ) {
                (Ok(pending), Ok(live_rows)) => {
                    // Identity check against *every* candidate aside, not
                    // just the selected one: if `dest` is the recorded
                    // origin folder of any aside for this folder, it is a
                    // validated/original copy, not a refused swapped-in
                    // one — deleting it to install an older aside would
                    // revert a validated restore. Every evidence read
                    // here fails closed: an unreadable destination
                    // identity, an unreadable candidate marker, or an
                    // unreadable override-marker scan leaves every aside
                    // for a later sweep instead of reading "unknown" as
                    // "not the origin / no override" and deleting a
                    // validated destination copy to install an aside.
                    let Some(dest_identity) = dir_identity_string(&dest) else {
                        tracing::warn!(
                            "startup sweep could not read the destination identity for aside {}; \
                             leaving the asides for a later sweep",
                            selected.display()
                        );
                        continue;
                    };
                    let mut candidate_origins: Vec<Option<String>> =
                        Vec::with_capacity(candidates.len());
                    let mut evidence_failed = false;
                    for aside in &candidates {
                        match import_backup_origin_identity_checked(aside) {
                            Ok(origin) => candidate_origins.push(origin),
                            Err(err) => {
                                tracing::warn!(
                                    "startup sweep could not read the origin evidence for aside {} ({err}); \
                                     leaving the asides for a later sweep",
                                    aside.display()
                                );
                                evidence_failed = true;
                                break;
                            }
                        }
                    }
                    if evidence_failed {
                        continue;
                    }
                    let dest_is_origin = candidate_origins
                        .iter()
                        .any(|origin| origin.as_deref() == Some(dest_identity.as_str()));
                    let override_present = match live_row_override_keys_covering_checked(
                        conn,
                        &dest_string,
                    ) {
                        Ok(keys) => !keys.is_empty(),
                        Err(err) => {
                            tracing::warn!(
                                    "startup sweep could not read the live-row override markers for aside {} ({err}); \
                                     leaving the asides for a later sweep",
                                    selected.display()
                                );
                            continue;
                        }
                    };
                    // Only delete the destination copy when *all*
                    // superseded (discard-marked) asides for this folder
                    // were discarded; while one remains, keep `dest` and
                    // let the next startup retry its discard.
                    let except_leftover = tombstone_covers(&pending, &dest_string)
                        && !live_rows.is_empty()
                        && !override_present
                        && !dest_is_origin;
                    (except_leftover && !superseded_leftover, except_leftover)
                }
                (Err(err), _) => {
                    tracing::warn!(
                        "startup sweep could not read pending deletes for aside {} ({err}); \
                         leaving it for a later sweep",
                        selected.display()
                    );
                    continue;
                }
                (_, Err(err)) => {
                    tracing::warn!(
                        "startup sweep could not verify live rows for aside {} ({err}); \
                         leaving it for a later sweep",
                        selected.display()
                    );
                    continue;
                }
            };
            if stranded {
                if remove_dir_all_retry(&dest) {
                    match std::fs::rename(&selected, &dest) {
                        Ok(()) => {
                            if dest_validated(&selected) {
                                let _ = std::fs::remove_file(import_backup_marker_path(&selected));
                                // The validated destination stays either
                                // way: superseded asides that could not be
                                // discarded are discard-marked by
                                // `discard_asides` and retried as discards
                                // on the next startup — never restored over
                                // this copy. The pending-delete tombstone
                                // likewise no longer defers on them (see
                                // `import_aside_still_pending_for_dir`).
                                if !discard_asides(&others) {
                                    tracing::warn!(
                                        "startup sweep restored aside {} over {} but could \
                                         not discard every superseded aside; keeping the \
                                         validated destination and retrying the discards \
                                         on the next startup",
                                        selected.display(),
                                        dest.display()
                                    );
                                }
                            } else {
                                tracing::warn!(
                                    "startup sweep restored aside {} over {} but could not \
                                     validate the destination; leaving the other asides \
                                     for a later sweep",
                                    selected.display(),
                                    dest.display()
                                );
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                "startup sweep could not restore the stranded import aside {} over {}: {err}",
                                selected.display(),
                                dest.display()
                            );
                        }
                    }
                } else {
                    tracing::warn!(
                        "startup sweep could not remove the stranded destination {} to restore aside {}; \
                         leaving the asides for a later sweep",
                        dest.display(),
                        selected.display()
                    );
                }
            } else if superseded_leftover {
                // A discard-marked leftover remained this sweep (its
                // removal failed above): retain every candidate for the
                // next sweep instead of discarding the newest previous
                // copy as superseded — the destination copy stays as-is
                // (no tombstone clear either: the pending sweep below
                // keeps the tombstone deferred while a non-discard-marked
                // candidate restore is still pending, see
                // `import_aside_still_pending_for_dir`), and the leftover's
                // discard is retried at the next startup. Retained
                // whenever a leftover blocks the group decision, not only
                // on the stranded path: discarding candidates while a
                // discard already failed once risks losing the newest
                // previous copy on a misjudged "legit dest" read.
                tracing::warn!(
                    "startup sweep keeps the import asides for {} and the destination \
                     as-is: a discard-marked leftover blocks the stranded restore and \
                     is retried on the next startup",
                    dest.display()
                );
            } else {
                // `dest` is present — the validated, legitimately
                // swapped-in copy — so every aside for this folder is
                // superseded and goes together.
                discard_asides(&candidates);
            }
        } else {
            // Never resurrect a deleted folder from its aside: a live row
            // denoting `dest` licenses the restore (the crash scenario this
            // sweep exists for — the aside *is* that row's folder); a
            // tombstone covering `dest`, or a completed-delete generation
            // for it with no live row, proves the user deleted the folder
            // and the asides are deleted-asides to discard (with their
            // markers), not to rename back into discoverable orphans. A
            // live-row read failure fails closed: leave the asides for a
            // later sweep.
            let dest_string = dest.to_string_lossy().into_owned();
            let live_rows = match live_row_dirs_covering(conn, &dest_string) {
                Ok(rows) => rows,
                Err(err) => {
                    tracing::warn!(
                        "startup sweep could not verify live rows for aside {} ({err}); \
                         leaving it for a later sweep",
                        selected.display()
                    );
                    continue;
                }
            };
            // A pending-delete read failure defers the sweep for this
            // folder (fail closed, keep the asides): reading it as "no
            // tombstone" could restore a deleted folder from an aside below.
            let pending_dirs = match db::pending_delete_dirs(conn) {
                Ok(pending) => pending,
                Err(err) => {
                    tracing::warn!(
                        "startup sweep could not read pending deletes for aside {} ({err}); \
                         leaving it for a later sweep",
                        selected.display()
                    );
                    continue;
                }
            };
            // Deleted is proven by tombstone presence or the explicit
            // completed-delete record — never by `generation != 0`: the
            // generation wraps `u64::MAX + 1 == 0`, so a wrapped 0 with a
            // tombstone/seen record is still a completed delete (reading
            // it as "never deleted" would restore the leftover aside and
            // resurrect the folder), while a bare generation of 0 with no
            // record is "never deleted".
            let deleted = live_rows.is_empty()
                && (tombstone_covers(&pending_dirs, &dest_string)
                    || wallpaper_completed_delete_seen(&dest_string));
            if deleted {
                discard_asides(&candidates);
                continue;
            }
            match std::fs::rename(&selected, &dest) {
                Ok(()) => {
                    if dest_validated(&selected) {
                        let _ = std::fs::remove_file(import_backup_marker_path(&selected));
                        // As in the stranded branch: the validated
                        // destination is kept even if a superseded aside
                        // could not be discarded — it stays discard-marked
                        // for the next startup's discard retry, and does
                        // not defer the tombstone (see
                        // `import_aside_still_pending_for_dir`).
                        if !discard_asides(&others) {
                            tracing::warn!(
                                "startup sweep restored aside {} to {} but could not \
                                 discard every superseded aside; keeping the validated \
                                 destination and retrying the discards on the next startup",
                                selected.display(),
                                dest.display()
                            );
                        }
                    } else {
                        tracing::warn!(
                            "startup sweep restored aside {} to {} but could not validate \
                             the destination; leaving the other asides for a later sweep",
                            selected.display(),
                            dest.display()
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        "startup sweep could not restore the import aside {} to {}: {err}",
                        selected.display(),
                        dest.display()
                    );
                }
            }
        }
    }
}

/// Whether an import aside for `dir` is still pending restore over the
/// folder at `dir`: an aside naming `dir`'s folder remains in `local_root`
/// after [`sweep_import_asides`] ran, and the folder at `dir` is not the
/// aside's recorded origin folder. That is the refused-copy state whose
/// restore failed (locked destination): the pending sweep must keep the
/// tombstone so a later sweep can retry the restore, instead of clearing
/// it for a live row denoting the refused copy. A live-row override
/// marker covering `dir` asserts the folder there is the live row's own
/// copy, so it never defers. A markerless-origin aside still pending is
/// unverifiable and defers (fail closed). Discard-marked asides are
/// superseded leftovers (a validated restore already replaced them; their
/// removal failed and is retried as a discard): they are not pending a
/// restore, so they never defer the tombstone — deferring kept the
/// tombstone alive until the next startup's stranded check deleted the
/// validated copy and installed the older aside over it.
fn import_aside_still_pending_for_dir(
    conn: &rusqlite::Connection,
    local_root: &Path,
    dir: &str,
) -> bool {
    // Only folders under the local root can have a pending aside there:
    // a same-named folder elsewhere (or a relative escaping spelling)
    // matched by bare folder name deferred the tombstone for an aside
    // belonging to a different folder entirely. The dir spelling is
    // canonicalized (longest existing ancestor + physical tail)
    // before the containment check: a stored dir spelled through a
    // symlinked root alias (or the root itself reached by a different
    // spelling) must still match, and a lexical escape must still
    // not — canonicalizing only one side read both wrong.
    let dir_path = Path::new(dir);
    let within_local_root = lexically_within(dir_path, local_root) || {
        let canonical_dir = canonical_or_lexical(dir_path);
        let canonical_root = canonical_or_lexical(local_root);
        canonical_dir != canonical_root && canonical_dir.starts_with(&canonical_root)
    };
    if !within_local_root {
        return false;
    }
    // Evidence reads fail closed (defer the tombstone): an unreadable
    // override-marker scan must not read as "no override" and let the
    // caller clear the tombstone over a folder an aside may still
    // restore over.
    match live_row_override_keys_covering_checked(conn, dir) {
        Ok(keys) if !keys.is_empty() => return false,
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(
                "startup sweep could not read the live-row override markers for '{dir}' ({err}); \
                 keeping its pending delete deferred"
            );
            return true;
        }
    }
    let Some(folder) = Path::new(dir).file_name() else {
        return false;
    };
    let folder = folder.to_string_lossy();
    // A read_dir failure other than a missing local root (no asides can
    // exist there) is unverifiable evidence: defer (fail closed)
    // instead of reading "could not list" as "no aside pending" and
    // clearing the tombstone.
    let entries = match std::fs::read_dir(local_root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
        Err(err) => {
            tracing::warn!(
                "startup sweep could not list the local root for '{dir}' ({err}); \
                 keeping its pending delete deferred"
            );
            return true;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                tracing::warn!(
                    "startup sweep could not read a local-root entry for '{dir}' ({err}); \
                     keeping its pending delete deferred"
                );
                return true;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        // Marker *files* are not asides: a leftover `.created`/`.discard`
        // marker whose aside folder is already gone names this folder too
        // (`import_backup_folder` strips the suffix the same way), and its
        // (absent) origin read as `None` → pending — deferring the
        // tombstone until marker removal succeeds even though only
        // discard-marked leftovers remain. Asides are directories.
        if name.ends_with(".created") || name.ends_with(".discard") {
            continue;
        }
        if import_backup_folder(&name).as_deref() != Some(folder.as_ref()) {
            continue;
        }
        // Folder match first (above), then the type read: an unreadable
        // type for a matching name is unverifiable — defer instead of
        // skipping a possible aside.
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {}
            Ok(_) => continue,
            Err(err) => {
                tracing::warn!(
                    "startup sweep could not read the type of entry {} for '{dir}' ({err}); \
                     keeping its pending delete deferred",
                    entry.path().display()
                );
                return true;
            }
        }
        // Superseded leftover: marked for discard after a validated
        // restore superseded it, so it is not pending a restore and must
        // not defer the tombstone (see the doc comment above).
        if std::fs::symlink_metadata(import_backup_discard_marker_path(&entry.path())).is_ok() {
            continue;
        }
        // Any-aside pending check: one matching aside whose recorded
        // origin IS this folder (already restored over it) must not
        // mask a second aside for the same folder that is still
        // pending restore — returning on the first match cleared the
        // tombstone for a live row while the later aside's restore
        // was still owed, again guessing the winner past the restored
        // copy. Keep scanning: pending if ANY matching aside is.
        let pending = match import_backup_origin_identity_checked(&entry.path()) {
            // An unreadable marker is unverifiable evidence: pending
            // (fail closed), exactly like a markerless origin.
            Err(_) => true,
            Ok(Some(origin)) => {
                dir_identity_string(Path::new(dir)).as_deref() != Some(origin.as_str())
            }
            Ok(None) => true,
        };
        if pending {
            return true;
        }
    }
    false
}

/// Retries the completed-delete generation persist for a tombstone
/// whose delete-time persist may have failed (the non-owned delete
/// branch leaves the tombstone and logs that the sweep retries it):
/// when neither the persisted generation nor its seen-marker exists
/// for this folder's canonical key, note the completed delete again
/// so the bump is durable. When the markers already persisted, this
/// is a no-op (re-noting would bump the generation on every startup
/// for tombstones that legitimately stay forever).
fn retry_completed_delete_persist(conn: &rusqlite::Connection, dir: &str) {
    let key = deleting_dir_key(dir);
    let persisted =
        truongpaper_core::get_setting::<u64>(conn, &completed_delete_generation_key(&key))
            .is_ok_and(|generation| generation.is_some())
            || truongpaper_core::get_setting::<bool>(conn, &completed_delete_seen_key(&key))
                .is_ok_and(|seen| seen == Some(true));
    if !persisted {
        let _ = note_wallpaper_completed_delete(Some(conn), dir);
    }
}

/// Startup sweep for [`db::pending_delete_dirs`]: retries folder removals that a crash or a
/// failed delete left behind, for app-owned folders only. Clears entries whose folder is gone.
/// Non-owned (Steam-managed) tombstones are *kept*: their files are Steam's to delete, and
/// the record is what stops a sync from resurrecting the deleted library row.
pub fn sweep_pending_deletes(conn: &rusqlite::Connection, app_data_dir: &Path) {
    seed_completed_delete_generations(conn);
    let workshop_root = crate::state::workshop_dir(app_data_dir);
    let local_root = app_data_dir.join("wallpapers").join("local");
    sweep_import_asides(conn, &local_root);
    let dirs = db::pending_delete_dirs(conn).unwrap_or_default();
    if dirs.is_empty() {
        return;
    }
    for dir in dirs {
        // Only a *verified* live row (a `wallpaper_configs` row denoting this folder
        // canonically) licenses clearing the tombstone and skipping the deletion: a
        // live-row marker alone must not — the marker is set best-effort on several
        // paths and cleared exact-spelling on others, so a stale marker (row deleted
        // afterwards, clear failed, pre-move spelling) would otherwise clear a real
        // tombstone (letting a sync resurrect the folder) and skip its deletion
        // forever. With a verified live row, retry clearing the tombstone (and the
        // marker, on success) and move on.
        // Fail closed on a list error: keep the tombstone for a later sweep instead
        // of reading "unreadable" as "no live row" and deleting a live folder (or
        // clearing a real tombstone below).
        let live_rows = match live_row_dirs_covering(conn, &dir) {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(
                    "startup sweep could not verify live rows for '{dir}' ({err}); \
                     keeping its pending delete for a later retry"
                );
                continue;
            }
        };
        if !live_rows.is_empty() {
            // Not when the folder is a refused copy whose restore from
            // its aside is still pending (see
            // `import_aside_still_pending_for_dir`): clearing here would
            // license that copy as the live row's folder and lose the
            // tombstone a later aside restore needs.
            if import_aside_still_pending_for_dir(conn, &local_root, &dir) {
                tracing::warn!(
                    "startup sweep keeps the pending delete for '{dir}': an import aside \
                     is still pending restore over the folder there"
                );
                continue;
            }
            match clear_pending_delete_dir(conn, &dir) {
                Ok(()) => {
                    let _ = clear_live_row_overrides_canonical(conn, &dir);
                    for live_dir in &live_rows {
                        let _ = clear_live_row_override(conn, live_dir);
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        "startup sweep could not clear the stale pending delete for live \
                         row '{dir}': {err}"
                    );
                }
            }
            continue;
        }
        let path = PathBuf::from(&dir);
        // Canonical containment is what authorizes deleting files: a lexical match alone
        // would let a symlinked/junctioned folder inside an owned root pass while its
        // canonical target lives outside, and `remove_dir_all` would delete the target.
        // Lexical containment is used only to recognize a folder that is already *gone*
        // (canonicalization cannot answer for it) so its tombstone can be cleared.
        let canonical_owned =
            is_strictly_within(&path, &workshop_root) || is_direct_child(&path, &local_root);
        // Only `NotFound` counts as gone: other metadata errors (permission, I/O)
        // must keep the tombstone for a later retry instead of clearing it and
        // abandoning a folder that is still there.
        let gone = match std::fs::symlink_metadata(&path) {
            Ok(_) => false,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
            Err(err) => {
                tracing::warn!(
                    "startup sweep could not stat '{dir}' ({err}); keeping its pending delete for a later retry"
                );
                continue;
            }
        };
        if gone {
            // Owned recognition for a gone folder: lexical containment
            // of the stored spelling, OR canonical-spelling containment
            // (`canonical_or_lexical` resolves the deepest existing
            // ancestor — the parent chain of a gone folder still
            // exists — so an alias/verbatim/case-spelled owned folder
            // is still recognized instead of stranding its tombstone
            // forever).
            let canonical_gone_owned = {
                let resolved = canonical_or_lexical(&path);
                let workshop = canonical_or_lexical(&workshop_root);
                let local = canonical_or_lexical(&local_root);
                (resolved != workshop && resolved.starts_with(&workshop))
                    || resolved.parent() == Some(local.as_path())
            };
            if lexically_within(&path, &workshop_root)
                || lexically_direct_child(&path, &local_root)
                || canonical_gone_owned
            {
                // The folder is already gone: this delete has completed, so
                // record it in the completed generation (same lock the
                // caller holds) before clearing the tombstone — an import
                // snapshotting before this sweep must still refuse.
                // Only a persisted generation may clear the tombstone: on
                // persistence failure keep it so a later sweep retries.
                if note_wallpaper_completed_delete(Some(conn), &dir) {
                    let _ = clear_pending_delete_dir(conn, &dir);
                    let _ = clear_live_row_overrides_canonical(conn, &dir);
                }
            } else {
                // Gone but not owned-recognized (a Steam-managed folder
                // Steam itself removed): the tombstone stays, but a
                // delete-time completed-delete persist that failed is
                // retried here like the existing-folder branch below.
                retry_completed_delete_persist(conn, &dir);
            }
            continue;
        }
        if !canonical_owned {
            // Steam-managed folder (or an owned-looking path that resolves outside the
            // owned roots): never delete its files here, and keep the tombstone so
            // syncs/listings continue to hide the deleted row (see `library_delete_wallpaper`).
            // The delete-time completed-delete persist is retried here
            // (its failure left the tombstone for exactly this sweep):
            // without it the generation is in-memory only and resets at
            // restart, letting a later import commit resurrect the row.
            retry_completed_delete_persist(conn, &dir);
            continue;
        }
        // Re-check immediately before deleting: a live row denoting this folder (by
        // canonical path) always wins over a tombstone. The guarded retry below
        // re-verifies before every attempt as well; a list error fails closed.
        match live_row_dirs_covering(conn, &dir) {
            Ok(rows) if rows.is_empty() => {}
            Ok(_) => continue,
            Err(err) => {
                tracing::warn!(
                    "startup sweep could not re-verify live rows for '{dir}' ({err}); \
                     keeping its pending delete for a later retry"
                );
                continue;
            }
        }
        // Register in the deleting-set for the removal (see `DELETING_DIRS`):
        // held across the guarded loop and its tombstone clear below.
        let _deleting = register_wallpaper_deleting(&dir);
        match remove_dir_all_with_retry_guarded(
            &path,
            DELETE_RETRY_DELAYS,
            |p| std::fs::remove_dir_all(p),
            || {
                if !wallpaper_deleting_contains(&dir) {
                    return Err(format!("'{dir}' is no longer registered as deleting"));
                }
                match live_row_dirs_covering(conn, &dir) {
                    Ok(rows) if rows.is_empty() => Ok(()),
                    Ok(_) => Err(format!("live row denotes '{dir}' again")),
                    Err(err) => Err(err),
                }
            },
        ) {
            Ok(()) => {
                // Removal succeeded: record the completed delete before the
                // (best-effort) tombstone clear, regardless of its outcome.
                // Only a persisted generation may clear the tombstone: on
                // persistence failure keep it so a later sweep retries.
                if note_wallpaper_completed_delete(Some(conn), &dir) {
                    let _ = clear_pending_delete_dir(conn, &dir);
                    let _ = clear_live_row_overrides_canonical(conn, &dir);
                }
            }
            Err(err) => {
                tracing::warn!("startup sweep could not finish deleting '{dir}': {err}");
            }
        }
    }
}

/// Time the render thread gets to drop a scene after its monitor switched away.
const DELETE_SETTLE: Duration = Duration::from_millis(250);
/// Waits between deletion attempts: Windows reports a sharing violation while the renderer or
/// a webview still holds a file of the wallpaper.
const DELETE_RETRY_DELAYS: &[Duration] = &[
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
];

/// Before an install replaces `wallpaper_id`'s folder: switches every monitor showing it to
/// photos and unmounts its files, then waits for the renderer to let go. Windows refuses to
/// rename a folder while a file inside it is open or memory-mapped. Returns the monitors to
/// give the wallpaper back to with [`reapply_wallpaper`], each with the host generation and
/// user-apply ticket captured *at switch time, under that monitor's apply lock* (see
/// [`switch_monitors_off`]): capturing them later (after the settle wait below) would
/// adopt a manual apply made during the settle as the "released" baseline and let the
/// restore clobber it, ticket check included.
pub(crate) async fn release_wallpaper_files(
    app: &AppHandle,
    state: &AppState,
    wallpaper_id: &str,
) -> Vec<(String, crate::models::WallpaperSource, u64, u64)> {
    // Each monitor's saved source (the wallpaper itself, or a playlist that is showing it).
    let saved = db::monitor_sources(&state.db.lock()).unwrap_or_default();
    let monitors: Vec<(String, crate::models::WallpaperSource)> = state
        .host
        .monitors_showing(wallpaper_id)
        .into_iter()
        .map(|(id, _)| {
            let source = saved.get(&id).cloned().unwrap_or_else(|| {
                crate::models::WallpaperSource::Workshop {
                    wallpaper_id: wallpaper_id.to_string(),
                }
            });
            (id, source)
        })
        .collect();
    let (switched, captured, switched_sources) =
        switch_monitors_off(app, state, wallpaper_id, false).await;
    state.host.unmount_if(wallpaper_id);
    if switched {
        tokio::time::sleep(DELETE_SETTLE).await;
    }
    // Union the release set captured above with the monitors
    // `switch_monitors_off` actually switched: it re-enumerates showing
    // monitors at its start, so a monitor that began showing the wallpaper
    // between the enumeration above and that re-enumeration was switched
    // off there but is absent here — without the union it would stay on
    // photos forever (its captured pair exists, but no release entry would
    // ever restore it). Switch-time sources win for monitors in both sets
    // (they are the sources the switch actually replaced).
    let mut release_set = monitors;
    for (id, source) in &switched_sources {
        if let Some(existing) = release_set.iter_mut().find(|(mid, _)| mid == id) {
            existing.1 = source.clone();
        } else {
            release_set.push((id.clone(), source.clone()));
        }
    }
    release_set
        .into_iter()
        .map(|(id, source)| {
            // Generation/ticket captured at switch time under the apply lock. A monitor
            // missing from the capture was not showing the wallpaper when its turn came
            // (it raced away): the `u64::MAX` sentinel can never match a live entry, so
            // [`reapply_wallpaper`] will leave it alone instead of restoring blindly.
            let (generation, ticket) = captured.get(&id).copied().unwrap_or((u64::MAX, u64::MAX));
            (id, source, generation, ticket)
        })
        .collect()
}

/// Gives each monitor its saved source back after [`release_wallpaper_files`].
pub(crate) async fn reapply_wallpaper(
    app: &AppHandle,
    state: &AppState,
    wallpaper_id: &str,
    monitors: &[(String, crate::models::WallpaperSource, u64, u64)],
) {
    let Some(photo) = app.try_state::<crate::commands::photo::PhotoServiceState>() else {
        return;
    };
    for (monitor_id, source, generation, ticket) in monitors {
        let _apply = crate::commands::monitor::lock_monitor_apply(monitor_id).await;
        // Only restore monitors still exactly in the state the release left them in: same
        // Photo API source, same host generation, and no user apply issued meanwhile. A
        // manual switch made during the (possibly long) reinstall — even back to the
        // Photo API the release itself chose — must not be clobbered.
        let still_released = state.host.monitor(monitor_id).is_some_and(|rt| {
            rt.source == crate::models::WallpaperSource::PhotoApi && rt.generation == *generation
        }) && crate::commands::monitor::apply_ticket(monitor_id) == *ticket;
        if !still_released {
            continue;
        }
        // Recheck the persisted source identity too: the release switch persisted
        // PhotoApi for this monitor, so a DB source that is no longer PhotoApi
        // means a newer choice landed meanwhile (even if the host runtime has
        // not caught up) and must not be overwritten with the stale saved
        // source. A DB read failure fails closed (no restore).
        let db_still_released = db::monitor_sources(&state.db.lock())
            .map(|sources| {
                sources.get(monitor_id).cloned().unwrap_or_default()
                    == crate::models::WallpaperSource::PhotoApi
            })
            .unwrap_or(false);
        if !db_still_released {
            continue;
        }
        if let Err(err) =
            crate::commands::monitor::apply_source(app, state, &photo, monitor_id, source).await
        {
            tracing::warn!("could not show the updated {wallpaper_id} on {monitor_id}: {err}");
        }
    }
}

/// Runs `op` again after each of [`DELETE_RETRY_DELAYS`] while it fails: Defender, the search
/// indexer and a closing webview hold files of a wallpaper for a short moment on Windows.
pub(crate) fn with_io_retry<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut delays = DELETE_RETRY_DELAYS.iter();
    loop {
        match op() {
            Ok(v) => return Ok(v),
            Err(err) => match delays.next() {
                Some(delay) => std::thread::sleep(*delay),
                None => return Err(err),
            },
        }
    }
}

/// Like [`remove_dir_all_with_retry`], but `guard` is re-run before *every* attempt
/// (including the first and every retry after a backoff sleep): an `Err` aborts the
/// removal immediately with that message instead of deleting. Used where a folder
/// must not be deleted once its ownership/live-row state changes underneath the
/// delete — the state can change during the retry sleeps themselves.
fn remove_dir_all_with_retry_guarded<F, G>(
    path: &Path,
    delays: &[Duration],
    remove: F,
    mut guard: G,
) -> Result<(), String>
where
    F: Fn(&Path) -> std::io::Result<()>,
    G: FnMut() -> Result<(), String>,
{
    let mut attempt = 0;
    loop {
        guard()?;
        match remove(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => match delays.get(attempt) {
                Some(delay) => {
                    std::thread::sleep(*delay);
                    attempt += 1;
                }
                None => return Err(err.to_string()),
            },
        }
    }
}

/// Retries `remove` on failure after each delay; a folder that is already gone counts as done.
/// Production callers use the guarded variant; this plain form remains for the retry tests.
#[cfg(test)]
fn remove_dir_all_with_retry<F>(path: &Path, delays: &[Duration], remove: F) -> std::io::Result<()>
where
    F: Fn(&Path) -> std::io::Result<()>,
{
    let mut attempt = 0;
    loop {
        match remove(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => match delays.get(attempt) {
                Some(delay) => {
                    std::thread::sleep(*delay);
                    attempt += 1;
                }
                None => return Err(err),
            },
        }
    }
}

/// Whether a persisted source re-read under a monitor's apply lock shows a
/// *different* wallpaper than the one being switched off. Only then is the
/// switch skipped: the persisted source no longer describes what is on
/// screen, so switching from it would clobber that newer choice. Every
/// other shape switches *from the re-read source* — a same-wallpaper
/// `Workshop` source, a `Playlist` source (the installed runtime already
/// proved, under the same lock, that this playlist is showing the target;
/// a playlist installed from a different source is a newer choice whose
/// own apply is what the switch must replace), `PhotoApi`/`None` (which
/// name no workshop wallpaper while the installed runtime proves the
/// target is on screen), and no persisted source / a failed re-read
/// (callers fall back to the direct workshop source). Skipping any of
/// those would leave the target on screen with no captured baseline, so
/// the caller's VFS unmount / file removal would run live under the
/// still-mounted runtime and never restore it.
fn re_read_source_shows_different_wallpaper(
    current_source: Option<&crate::models::WallpaperSource>,
    wallpaper_id: &str,
    installed_source: &crate::models::WallpaperSource,
    installed_wallpaper_id: Option<&str>,
) -> bool {
    use crate::models::WallpaperSource;
    match current_source {
        Some(WallpaperSource::Workshop {
            wallpaper_id: other,
        }) => other != wallpaper_id,
        Some(WallpaperSource::Playlist { playlist_id }) if matches!(installed_source, WallpaperSource::Playlist { playlist_id: installed } if installed == playlist_id) => {
            installed_wallpaper_id != Some(wallpaper_id)
        }
        _ => false,
    }
}

/// Moves every monitor showing `wallpaper_id` so nothing holds its files open. Returns
/// whether any monitor was switched, plus — per monitor this call actually switched,
/// under its apply lock — the `(generation, ticket)` pair captured *at that moment*, right
/// after its switch, and the pre-switch source that monitor was showing (in switch
/// order). A monitor found already moved when its turn comes gets *no*
/// captured pair (its newer apply must never become the release baseline; see the
/// in-loop comment). Callers restoring later ([`release_wallpaper_files`]) compare against
/// these to tell "still in the state the release left behind" from a manual apply made
/// during the settle/reinstall that followed; capturing the pair after the whole loop
/// would lose exactly that distinction. The returned sources let the caller union
/// this call's switch set with its own earlier enumeration (a monitor that
/// started showing between the two enumerations is switched here and must
/// still be restored). Failures are logged: the delete still goes ahead.
///
/// With `scrub_playlists` (a real delete, not a reinstall release), the wallpaper is first
/// removed from every playlist in the DB; monitors showing it *via a playlist* keep their
/// playlist source and are advanced to the next remaining playable item instead of being
/// permanently reassigned to the Photo API. Directly-showing monitors go to the Photo API.
/// Each monitor is re-checked under its apply lock, so a concurrent user apply is not clobbered.
async fn switch_monitors_off(
    app: &AppHandle,
    state: &AppState,
    wallpaper_id: &str,
    scrub_playlists: bool,
) -> (
    bool,
    HashMap<String, (u64, u64)>,
    Vec<(String, crate::models::WallpaperSource)>,
) {
    let showing = state.host.monitors_showing(wallpaper_id);
    let Some(photo) = app.try_state::<crate::commands::photo::PhotoServiceState>() else {
        return (false, HashMap::new(), Vec::new());
    };
    if scrub_playlists {
        match db::scrub_wallpaper_from_playlists(&state.db.lock(), wallpaper_id) {
            Ok(changed) if !changed.is_empty() => {
                crate::scheduler::invalidate_playlist_cache();
            }
            Ok(_) => {}
            Err(err) => tracing::warn!("could not scrub {wallpaper_id} from playlists: {err}"),
        }
    }
    let mut switched = false;
    let mut captured: HashMap<String, (u64, u64)> = HashMap::new();
    // Pre-switch source per switched monitor, in switch order (see the
    // return-value doc above): the source this switch replaced, re-read
    // under the monitor's apply lock below (authoritative — see there).
    let mut switched_sources: Vec<(String, crate::models::WallpaperSource)> = Vec::new();
    // `(generation, ticket)` of a monitor right now; only called while its apply lock is
    // held, so the pair is a consistent snapshot no apply of ours can straddle.
    let current_pair = |monitor_id: &str| {
        (
            state.host.monitor(monitor_id).map_or(0, |rt| rt.generation),
            crate::commands::monitor::apply_ticket(monitor_id),
        )
    };
    for (monitor_id, _) in showing {
        let _apply = crate::commands::monitor::lock_monitor_apply(&monitor_id).await;
        // Re-check under the lock: a newer user apply may have moved this monitor already.
        let installed = state.host.monitor(&monitor_id);
        let still_showing = installed
            .as_ref()
            .is_some_and(|rt| rt.wallpaper_id.as_deref() == Some(wallpaper_id));
        if !still_showing {
            // Already moved (by a newer user apply that landed while this
            // monitor waited on its apply lock, or disconnected): capture
            // *no* baseline. Recording the pair now would adopt that newer
            // apply — including an intervening PhotoApi switch — as the
            // release baseline, and `reapply_wallpaper` would restore the
            // stale saved source over the user's newer choice. Leaving the
            // monitor out of `captured` gives it the `(u64::MAX, u64::MAX)`
            // sentinel in `release_wallpaper_files`, which never restores.
            continue;
        }
        // Re-read this monitor's persisted source under its apply lock: it
        // is authoritative for the switch below. A manual apply of the
        // same wallpaper that landed after any earlier enumeration (while
        // this monitor waited on its lock) recorded a newer source choice,
        // and switching *from that current source* (not from a stale
        // snapshot) is exactly right: the monitor still shows the target
        // wallpaper (`still_showing` above), so it must still be switched
        // off it — releasing its files for the delete/remove behind this
        // call — whether the newer choice named it directly or via a
        // playlist. Skipping here instead would leave the wallpaper on
        // screen with no captured baseline, so the caller's VFS unmount
        // would never restore it and the file removal would run live
        // under the still-mounted runtime. Only a source naming a
        // *different* wallpaper is skipped: the persisted source no
        // longer describes what is on screen, so switching from it would
        // clobber that newer choice. A read failure falls back to the
        // direct workshop source (the `still_showing` check above already
        // proved the target is on screen) rather than skipping: switching
        // to PhotoApi is safe from either source shape.
        let current_source = match db::monitor_sources(&state.db.lock()) {
            Ok(sources) => sources.get(&monitor_id).cloned(),
            Err(err) => {
                tracing::warn!(
                    "could not re-read the source for {monitor_id} before switching \
                     it off {wallpaper_id}: {err}; falling back to the direct \
                     workshop source"
                );
                None
            }
        };
        if let Some(installed) = &installed {
            if re_read_source_shows_different_wallpaper(
                current_source.as_ref(),
                wallpaper_id,
                &installed.source,
                installed.wallpaper_id.as_deref(),
            ) {
                continue;
            }
        }
        // Still showing the target under the apply lock: record the exact
        // source being replaced (the current source, or the direct
        // workshop source when none was persisted) for the caller's
        // restore set.
        switched_sources.push((
            monitor_id.clone(),
            current_source
                .clone()
                .unwrap_or_else(|| crate::models::WallpaperSource::Workshop {
                    wallpaper_id: wallpaper_id.to_string(),
                }),
        ));
        let playlist_source = match &current_source {
            Some(src @ crate::models::WallpaperSource::Playlist { .. }) if scrub_playlists => {
                Some(src.clone())
            }
            _ => None,
        };
        let target = playlist_source
            .clone()
            .unwrap_or(crate::models::WallpaperSource::PhotoApi);
        match crate::commands::monitor::apply_source(app, state, &photo, &monitor_id, &target).await
        {
            Ok(()) => switched = true,
            Err(err) => {
                tracing::warn!("could not switch {monitor_id} off {wallpaper_id}: {err}");
                if playlist_source.is_some() {
                    // Nothing playable remains in the playlist: fall back to photos so the
                    // files can be released. A successful fallback is a switch too, so the
                    // caller applies the renderer settle delay before deleting files.
                    if crate::commands::monitor::apply_source(
                        app,
                        state,
                        &photo,
                        &monitor_id,
                        &crate::models::WallpaperSource::PhotoApi,
                    )
                    .await
                    .is_ok()
                    {
                        switched = true;
                    }
                }
            }
        }
        // Still under this monitor's apply lock: record the exact state this switch
        // left behind (failed switches record the pre-switch state, which no restore
        // will match because the wallpaper is still showing there).
        captured.insert(monitor_id.clone(), current_pair(&monitor_id));
    }
    (switched, captured, switched_sources)
}

/// Marks / unmarks any library wallpaper as a favorite.
#[tauri::command]
pub async fn library_set_favorite(
    state: State<'_, AppState>,
    wallpaper_id: String,
    favorite: bool,
) -> Result<(), String> {
    let conn = state.db.lock();
    db::set_wallpaper_favorite(&conn, &wallpaper_id, favorite)
}

#[tauri::command]
pub async fn wallpaper_save_preset(
    state: State<'_, AppState>,
    wallpaper_id: String,
    preset_name: String,
) -> Result<WallpaperPreset, String> {
    let fit = default_fit(&state);
    let conn = state.db.lock();
    db::save_preset(&conn, &wallpaper_id, &preset_name, fit)
}

#[tauri::command]
pub async fn wallpaper_apply_preset(
    state: State<'_, AppState>,
    wallpaper_id: String,
    preset_id: String,
) -> Result<(), String> {
    let fit = default_fit(&state);
    // Serialize with in-flight applies and property/adjustment writes for this
    // wallpaper (the `monitor_update_property`/`monitor_update_adjustments`
    // pattern): committing the preset unlocked and forwarding afterwards let
    // a concurrent apply install a stale snapshot, or a concurrent write land
    // between the commit and the forwards, leaving the live wallpaper showing
    // values the DB no longer holds.
    let (known_targets, mut _locks) =
        crate::commands::monitor::lock_wallpaper_write_targets(&state, &wallpaper_id).await;
    let (before, row) = {
        let conn = state.db.lock();
        let before = db::get_wallpaper(&conn, &wallpaper_id)?;
        db::apply_preset(&conn, &wallpaper_id, &preset_id, fit)?;
        (before, db::get_wallpaper(&conn, &wallpaper_id)?)
    };
    // Re-snapshot after the DB commit, as in the monitor write commands: an
    // apply that registered during the commit is locked now, before any
    // forward below, so its install cannot land after the forwards with the
    // pre-preset snapshot.
    let (locks, _reacquired) = crate::commands::monitor::lock_new_wallpaper_write_targets(
        &state,
        &wallpaper_id,
        known_targets,
        _locks,
    )
    .await;
    _locks = locks;
    if let Some(row) = row {
        // Still-ours recheck (mirroring the monitor write commands' reacquired
        // guard, applied before *each* forward): the row snapshot taken at
        // commit time is this apply's generation. If the DB no longer holds
        // exactly those adjustments+properties (a concurrent preset/write
        // committed during lock reacquisition or between the forwards), the
        // newer writer owns the live wallpaper and this stale forward aborts.
        let preset_snapshot_still_current = |state: &AppState| -> Result<bool, String> {
            let conn = state.db.lock();
            Ok(
                db::get_wallpaper(&conn, &wallpaper_id)?.is_some_and(|current| {
                    current.adjustments(fit) == row.adjustments(fit)
                        && current.user_properties() == row.user_properties()
                }),
            )
        };
        if !preset_snapshot_still_current(&state)? {
            return Ok(());
        }
        let transition = IpcTransitionType::from_setting(&state.settings.lock().transition_type);
        // Live wallpapers pick up the preset's adjustments and properties.
        crate::commands::monitor::forward_adjustments(
            &state,
            &wallpaper_id,
            &row.adjustments(fit),
            transition,
        );
        if !preset_snapshot_still_current(&state)? {
            return Ok(());
        }
        // A preset stores only the values it overrides; properties it does not mention go back
        // to their defaults. Send every property whose effective value changes, including
        // those, so the wallpaper on screen matches the inspector.
        let project = state
            .library
            .project_json(Path::new(&row.install_dir))
            .unwrap_or_default();
        let old_user = before.map(|b| b.user_properties()).unwrap_or_default();
        let changed = preset_property_changes(&project, &old_user, &row.user_properties());
        crate::commands::monitor::forward_properties(&state, &wallpaper_id, &changed).await;
        // Recheck after the final forward: a lock-free writer (e.g. a
        // pending-customization reapply that raced in during the
        // async property forward) may have superseded the preset
        // snapshot in the DB while the live wallpaper now shows the
        // preset values. Re-forward the now-current DB snapshot so
        // the live wallpaper matches the DB the newer writer owns,
        // with a generation recheck BETWEEN the corrective forwards
        // (a further write landing during the adjustments forward
        // must not let the stale properties forward land after it)
        // and AFTER them (bounded passes: a writer still churning
        // after the last pass settles with its own forwards/locks).
        // Scoped snapshots: the DB guard drops at block end, before
        // any await (a guard held across the forwards would make
        // this future non-Send).
        // The last-forwarded snapshot: the initial forward above sent
        // `before -> row`, so the live wallpaper shows `row`'s
        // properties. Each corrective pass diffs against what was
        // LAST forwarded (updated after every corrective forward),
        // not against the preset row again — a second pass re-diffing
        // `row -> current` would re-send the previous pass's delta
        // over whatever landed since.
        let mut last_forwarded_props = row.user_properties();
        for _corrective_pass in 0..3 {
            if preset_snapshot_still_current(&state)? {
                break;
            }
            let corrective = {
                let conn = state.db.lock();
                db::get_wallpaper(&conn, &wallpaper_id)?
                    .map(|current| (current.adjustments(fit), current.user_properties()))
            };
            let Some((current_adjustments, current_props)) = corrective else {
                break;
            };
            let transition =
                IpcTransitionType::from_setting(&state.settings.lock().transition_type);
            crate::commands::monitor::forward_adjustments(
                &state,
                &wallpaper_id,
                &current_adjustments,
                transition,
            );
            // Between-forwards generation recheck: the DB must still
            // hold exactly the corrective snapshot just forwarded.
            let still_corrective = {
                let conn = state.db.lock();
                db::get_wallpaper(&conn, &wallpaper_id)?.is_some_and(|current| {
                    current.adjustments(fit) == current_adjustments
                        && current.user_properties() == current_props
                })
            };
            if !still_corrective {
                continue;
            }
            let changed_now =
                preset_property_changes(&project, &last_forwarded_props, &current_props);
            crate::commands::monitor::forward_properties(&state, &wallpaper_id, &changed_now).await;
            last_forwarded_props = current_props.clone();
            // After-forwards recheck: settled only if the DB still
            // holds the corrective snapshot the live wallpaper now
            // shows; otherwise take another bounded pass.
            let settled = {
                let conn = state.db.lock();
                db::get_wallpaper(&conn, &wallpaper_id)?.is_some_and(|current| {
                    current.adjustments(fit) == current_adjustments
                        && current.user_properties() == current_props
                })
            };
            if settled {
                break;
            }
        }
    }
    Ok(())
}

/// Effective properties (project defaults plus saved values) that differ between `old_user`
/// and `new_user`, iterated over the *union* of both effective maps: a
/// property the preset drops (present in `before`, absent from `after`
/// because it has no project default and the preset does not store it)
/// must still forward a reset, or the live wallpaper keeps the old
/// override the inspector no longer shows. Absent-from-`after` keys
/// forward `null` (the reset signal: consumers fall back to the schema
/// default for a null/missing value). When `project` is unreadable
/// (the caller's empty default), the effective maps are just the stored
/// maps, so the union diff forwards resets for every previously-present
/// stored key the preset dropped.
fn preset_property_changes(
    project: &serde_json::Value,
    old_user: &serde_json::Map<String, serde_json::Value>,
    new_user: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    use crate::commands::monitor::effective_user_properties;
    let before = effective_user_properties(project, old_user);
    let after = effective_user_properties(project, new_user);
    let mut changed = serde_json::Map::new();
    for (key, value) in &before {
        if after.get(key) != Some(value) {
            changed.insert(
                key.clone(),
                after.get(key).cloned().unwrap_or(serde_json::Value::Null),
            );
        }
    }
    for (key, value) in &after {
        if !before.contains_key(key) {
            changed.insert(key.clone(), value.clone());
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_preset_resets_properties_it_does_not_store() {
        let project = json!({"general": {"properties": {
            "clouds": {"type": "bool", "value": true},
            "tint": {"type": "color", "value": "1 1 1"},
            "speed": {"type": "slider", "value": 1}
        }}});
        // Changed after the preset was saved: clouds off, a custom tint.
        let old = json!({"clouds": false, "tint": "1 0 0"});
        // The preset only set the speed.
        let new = json!({"speed": 2});
        let changed =
            preset_property_changes(&project, old.as_object().unwrap(), new.as_object().unwrap());
        assert_eq!(
            serde_json::Value::Object(changed),
            json!({"clouds": true, "tint": "1 1 1", "speed": 2})
        );
        // A stored override with no project default that the preset
        // drops still forwards a reset (null), instead of vanishing
        // from the after-map-only diff.
        let old = json!({"orphan": 5, "speed": 1});
        let new = json!({"speed": 2});
        let changed =
            preset_property_changes(&project, old.as_object().unwrap(), new.as_object().unwrap());
        assert_eq!(
            serde_json::Value::Object(changed),
            json!({"orphan": null, "speed": 2})
        );
        // Unreadable project.json (caller's empty default): the diff is
        // against the stored props keys, forwarding resets for every
        // previously-present key the preset dropped.
        let unreadable = serde_json::Value::Null;
        let old = json!({"a": 1, "b": 2});
        let new = json!({"b": 3, "c": 4});
        let changed = preset_property_changes(
            &unreadable,
            old.as_object().unwrap(),
            new.as_object().unwrap(),
        );
        assert_eq!(
            serde_json::Value::Object(changed),
            json!({"a": null, "b": 3, "c": 4})
        );
    }

    #[test]
    fn switch_off_skips_only_when_the_re_read_source_shows_a_different_wallpaper() {
        use crate::models::WallpaperSource as Source;
        let workshop = |id: &str| Source::Workshop {
            wallpaper_id: id.to_string(),
        };
        let playlist = |id: &str| Source::Playlist {
            playlist_id: id.to_string(),
        };
        // Same workshop wallpaper: switch from the re-read source.
        assert!(!re_read_source_shows_different_wallpaper(
            Some(&workshop("w1")),
            "w1",
            &workshop("w1"),
            Some("w1"),
        ));
        // Different workshop wallpaper: the newer choice owns the display.
        assert!(re_read_source_shows_different_wallpaper(
            Some(&workshop("w2")),
            "w1",
            &workshop("w1"),
            Some("w1"),
        ));
        // Playlist showing the target through the installed runtime: switch.
        assert!(!re_read_source_shows_different_wallpaper(
            Some(&playlist("p1")),
            "w1",
            &playlist("p1"),
            Some("w1"),
        ));
        // Same playlist installed but now showing a different item: skip.
        assert!(re_read_source_shows_different_wallpaper(
            Some(&playlist("p1")),
            "w1",
            &playlist("p1"),
            Some("w2"),
        ));
        // A re-read playlist that is not the installed source is a newer
        // choice not yet shown: switching replaces the target it still shows.
        assert!(!re_read_source_shows_different_wallpaper(
            Some(&playlist("p2")),
            "w1",
            &workshop("w1"),
            Some("w1"),
        ));
        // PhotoApi / None name no workshop wallpaper: switch (the installed
        // runtime proved the target is on screen under the same lock).
        assert!(!re_read_source_shows_different_wallpaper(
            Some(&Source::PhotoApi),
            "w1",
            &workshop("w1"),
            Some("w1"),
        ));
        assert!(!re_read_source_shows_different_wallpaper(
            Some(&Source::None),
            "w1",
            &workshop("w1"),
            Some("w1"),
        ));
        // No persisted source (or a failed re-read): switch from the fallback.
        assert!(!re_read_source_shows_different_wallpaper(
            None,
            "w1",
            &workshop("w1"),
            Some("w1"),
        ));
    }

    #[test]
    fn delete_retries_until_the_folder_is_free() {
        let calls = std::cell::Cell::new(0);
        let remove = |_: &Path| {
            calls.set(calls.get() + 1);
            if calls.get() < 3 {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            } else {
                Ok(())
            }
        };
        let delays = [Duration::ZERO; 4];
        assert!(remove_dir_all_with_retry(Path::new("x"), &delays, remove).is_ok());
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn delete_gives_up_after_the_last_delay() {
        let calls = std::cell::Cell::new(0);
        let remove = |_: &Path| {
            calls.set(calls.get() + 1);
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        };
        let delays = [Duration::ZERO; 2];
        assert!(remove_dir_all_with_retry(Path::new("x"), &delays, remove).is_err());
        assert_eq!(calls.get(), 3);
        // A folder that vanished meanwhile is success.
        let gone = |_: &Path| Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(remove_dir_all_with_retry(Path::new("x"), &delays, gone).is_ok());
    }

    #[test]
    fn guarded_delete_reruns_guard_per_attempt_and_honours_notfound() {
        // The production guarded remover: the guard re-runs before
        // *every* attempt (state can change during the retry sleeps).
        let delays = [Duration::ZERO; 4];
        let guard_calls = std::cell::Cell::new(0);
        let remove_calls = std::cell::Cell::new(0);
        let result = remove_dir_all_with_retry_guarded(
            Path::new("x"),
            &delays,
            |_: &Path| {
                remove_calls.set(remove_calls.get() + 1);
                if remove_calls.get() < 3 {
                    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                } else {
                    Ok(())
                }
            },
            || {
                guard_calls.set(guard_calls.get() + 1);
                Ok(())
            },
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(remove_calls.get(), 3);
        assert_eq!(
            guard_calls.get(),
            3,
            "guard ran before the first attempt and every retry"
        );

        // A guard refusal on a retry aborts *before* that attempt's
        // removal runs (the folder must not be deleted under changed
        // ownership/live-row state).
        let guard_calls = std::cell::Cell::new(0);
        let remove_calls = std::cell::Cell::new(0);
        let result = remove_dir_all_with_retry_guarded(
            Path::new("x"),
            &delays,
            |_: &Path| {
                remove_calls.set(remove_calls.get() + 1);
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            },
            || {
                guard_calls.set(guard_calls.get() + 1);
                if guard_calls.get() == 1 {
                    Ok(())
                } else {
                    Err("ownership changed".to_string())
                }
            },
        );
        assert_eq!(result, Err("ownership changed".to_string()));
        assert_eq!(guard_calls.get(), 2);
        assert_eq!(remove_calls.get(), 1, "no removal after the guard refused");

        // Already gone (NotFound) is success, with the guard run once.
        let guard_calls = std::cell::Cell::new(0);
        let result = remove_dir_all_with_retry_guarded(
            Path::new("x"),
            &delays,
            |_: &Path| Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            || {
                guard_calls.set(guard_calls.get() + 1);
                Ok(())
            },
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(guard_calls.get(), 1);
    }

    #[test]
    fn guarded_delete_gives_up_after_last_delay_with_guard_per_attempt() {
        let delays = [Duration::ZERO; 2];
        let guard_calls = std::cell::Cell::new(0);
        let remove_calls = std::cell::Cell::new(0);
        let result = remove_dir_all_with_retry_guarded(
            Path::new("x"),
            &delays,
            |_: &Path| {
                remove_calls.set(remove_calls.get() + 1);
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            },
            || {
                guard_calls.set(guard_calls.get() + 1);
                Ok(())
            },
        );
        assert!(result.is_err(), "{result:?}");
        // Two delays = three attempts, each preceded by the guard.
        assert_eq!(remove_calls.get(), 3);
        assert_eq!(guard_calls.get(), 3);
    }

    #[test]
    fn with_io_retry_retries_until_success() {
        // Direct test of the production retry helper (its delays are
        // the real DELETE_RETRY_DELAYS: two failures sleep 100+250ms).
        let calls = std::cell::Cell::new(0);
        let result = with_io_retry(|| {
            calls.set(calls.get() + 1);
            if calls.get() < 3 {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            } else {
                Ok(42)
            }
        });
        assert_eq!(result.unwrap(), 42);
        assert_eq!(calls.get(), 3);
        // Immediate success runs the op exactly once.
        let calls = std::cell::Cell::new(0);
        let result = with_io_retry(|| {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert!(result.is_ok());
        assert_eq!(calls.get(), 1);
    }

    fn project_dir(tag: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tp-libcache-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), body).unwrap();
        dir
    }

    #[test]
    fn project_json_is_cached_until_invalidated_or_changed() {
        let dir = project_dir("hit", r#"{"title":"a"}"#);
        let cache = LibraryCache::default();
        assert_eq!(cache.project_json(&dir), Some(json!({"title": "a"})));
        // Same size, preserved mtime: a hit does not touch the file contents.
        let path = dir.join("project.json");
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, r#"{"title":"b"}"#).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(cache.project_json(&dir), Some(json!({"title": "a"})), "hit");
        // Explicit invalidation (import / delete / download) re-reads it.
        cache.invalidate(&dir);
        assert_eq!(cache.project_json(&dir), Some(json!({"title": "b"})));
        // A changed size is noticed without any invalidation.
        std::fs::write(&path, r#"{"title":"longer"}"#).unwrap();
        assert_eq!(cache.project_json(&dir), Some(json!({"title": "longer"})));
        // invalidate_all clears everything; a deleted file yields None.
        cache.invalidate_all();
        assert!(cache.projects.lock().is_empty());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(cache.project_json(&dir), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn retain_dirs_drops_removed_folders() {
        let (a, b) = (project_dir("ra", "{}"), project_dir("rb", "{}"));
        let cache = LibraryCache::default();
        cache.project_json(&a);
        cache.project_json(&b);
        cache.retain_dirs(&HashSet::from([a.to_str().unwrap()]));
        assert_eq!(cache.projects.lock().len(), 1);
        assert!(!cache.is_preview_allowed(&a));
        assert!(cache.mark_preview_allowed(&a));
        assert!(cache.is_preview_allowed(&a), "peek sees the grant");
        assert!(!cache.mark_preview_allowed(&a), "granted once");
        assert!(
            cache.is_preview_allowed(&a),
            "peek does not consume the grant"
        );
        cache.forget_preview(&a);
        assert!(cache.mark_preview_allowed(&a));
        for d in [a, b] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn strictly_within_guards_deletion() {
        let root = std::env::temp_dir().join(format!("truongpaper-within-{}", std::process::id()));
        let child = root.join("123");
        std::fs::create_dir_all(&child).unwrap();
        assert!(is_strictly_within(&child, &root));
        assert!(!is_strictly_within(&root, &root));
        assert!(!is_strictly_within(&root.join("123/../.."), &root));
        assert!(!is_strictly_within(&std::env::temp_dir(), &root));
        assert!(!is_strictly_within(&root.join("missing"), &root));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn preview_grants_are_image_types_only() {
        for ok in [
            "preview.jpg",
            "preview.JPG",
            "preview.png",
            "preview.webp",
            "p.gif",
        ] {
            assert!(is_preview_image_path(Path::new(ok)), "{ok}");
        }
        for bad in [
            "evil.exe",
            "page.html",
            "preview",
            "preview.jpg.exe",
            "data.json",
        ] {
            assert!(!is_preview_image_path(Path::new(bad)), "{bad}");
        }
    }

    #[test]
    fn deleting_set_registration_is_canonical_and_refcounted() {
        let root = std::env::temp_dir()
            .join(format!("truongpaper-deleting-{}", std::process::id()))
            .join("item");
        let dotted = format!("{}/../item", root.parent().unwrap().display());
        assert!(!wallpaper_deleting_contains(&root.to_string_lossy()));
        let first = register_wallpaper_deleting(&dotted);
        let second = register_wallpaper_deleting(&root.to_string_lossy());
        assert!(wallpaper_deleting_contains(&root.to_string_lossy()));
        assert!(wallpaper_deleting_contains(&dotted));
        drop(first);
        assert!(
            wallpaper_deleting_contains(&root.to_string_lossy()),
            "refcounted: second registration still holds"
        );
        drop(second);
        assert!(!wallpaper_deleting_contains(&root.to_string_lossy()));
    }

    #[test]
    fn delete_generation_changes_on_completion_and_importing_guard_spans() {
        let root = std::env::temp_dir()
            .join(format!("truongpaper-gen-{}", std::process::id()))
            .join("item");
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
        std::fs::create_dir_all(&root).unwrap();
        let dotted = format!("{}/../item", root.display());
        let snapshot = wallpaper_completed_delete_generation(&root.to_string_lossy());
        assert!(!wallpaper_completed_delete_changed_since(
            &root.to_string_lossy(),
            snapshot
        ));
        let (guard, snapshotted) = begin_wallpaper_import(&root.to_string_lossy());
        assert_eq!(snapshotted, snapshot);
        assert!(wallpaper_importing_contains(&dotted));
        // Only a *completed* delete moves the generation an importer
        // snapshots (an aborted delete must not) — and with it the global
        // fallback counter for unplanned destinations.
        let global_snapshot = completed_delete_global_generation();
        note_wallpaper_completed_delete(None, &dotted);
        assert!(wallpaper_delete_global_changed_since(global_snapshot));
        assert!(
            wallpaper_completed_delete_changed_since(&root.to_string_lossy(), snapshot),
            "a delete completing during the copy (unregistered, tombstone cleared) \
             still refuses the commit via the generation"
        );
        drop(guard);
        assert!(!wallpaper_importing_contains(&root.to_string_lossy()));
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn import_aside_marker_records_creation_not_folder_mtime() {
        let root = std::env::temp_dir().join(format!("truongpaper-aside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let aside = root.join(".truongpaper-backup-folder-restore-1-0");
        std::fs::create_dir_all(&aside).unwrap();
        std::fs::write(aside.join("project.json"), "old").unwrap();
        // A fresh marker makes the aside fresh even though the folder itself
        // is old (its own mtime is the contents' last-change time).
        write_import_backup_marker(&aside);
        // Backdate the *folder* mtime (after the marker write, so the
        // marker is the only fresh timestamp): creation must still read
        // fresh from the marker, never from the folder's own mtime —
        // without the backdate this assertion passes for the wrong
        // reason on a just-created folder.
        #[cfg(unix)]
        {
            let old = SystemTime::now() - Duration::from_secs(7200);
            let dir_file = std::fs::File::open(&aside).unwrap();
            dir_file.set_modified(old).unwrap();
            let folder_mtime = std::fs::metadata(&aside).unwrap().modified().unwrap();
            assert!(
                SystemTime::now().duration_since(folder_mtime).unwrap() > Duration::from_secs(3600),
                "folder mtime backdated"
            );
        }
        let created = import_backup_created_at(&aside).expect("marker written");
        assert!(SystemTime::now().duration_since(created).unwrap() < Duration::from_secs(60));
        assert_eq!(
            import_backup_folder(".truongpaper-backup-my-folder-restore-42-3").as_deref(),
            Some("my-folder")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn startup_aside_sweep_restores_missing_dest_and_discards_superseded() {
        let root =
            std::env::temp_dir().join(format!("truongpaper-aside-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let local = root.join("wallpapers").join("local");
        std::fs::create_dir_all(&local).unwrap();
        // Crash between aside move and swap: dest gone, aside restored.
        let aside = local.join(".truongpaper-backup-gone-restore-1-0");
        std::fs::create_dir_all(&aside).unwrap();
        std::fs::write(aside.join("project.json"), "previous").unwrap();
        write_import_backup_marker(&aside);
        // Crash after swap: dest is the new copy, aside discarded.
        let dest = local.join("kept");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("project.json"), "new").unwrap();
        let stale_aside = local.join(".truongpaper-backup-kept-restore-2-1");
        std::fs::create_dir_all(&stale_aside).unwrap();
        std::fs::write(stale_aside.join("project.json"), "previous").unwrap();
        write_import_backup_marker(&stale_aside);
        let conn = crate::state::test_db();
        sweep_pending_deletes(&conn, &root);
        assert_eq!(
            std::fs::read_to_string(local.join("gone").join("project.json")).unwrap(),
            "previous"
        );
        assert!(!stale_aside.exists());
        assert_eq!(
            std::fs::read_to_string(dest.join("project.json")).unwrap(),
            "new"
        );
        assert!(
            !import_backup_marker_path(&aside).exists(),
            "marker removed after restore"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn startup_aside_sweep_picks_newest_aside_per_folder() {
        // Two retained asides for one folder are one recovery decision: the
        // newest valid aside is restored, the older is deleted only after
        // the destination validates. Processing them independently let the
        // last-enumerated aside win over the just-restored copy.
        let root =
            std::env::temp_dir().join(format!("truongpaper-aside-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let local = root.join("wallpapers").join("local");
        std::fs::create_dir_all(&local).unwrap();
        let older = local.join(".truongpaper-backup-multi-restore-9-9");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::write(older.join("project.json"), "older").unwrap();
        // Older creation marker (2 h ago) with its own origin identity.
        let old_secs = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 7200;
        std::fs::write(
            import_backup_marker_path(&older),
            format!("{old_secs}\n{}\n", dir_identity_string(&older).unwrap()),
        )
        .unwrap();
        let newer = local.join(".truongpaper-backup-multi-restore-1-0");
        std::fs::create_dir_all(&newer).unwrap();
        std::fs::write(newer.join("project.json"), "newer").unwrap();
        write_import_backup_marker(&newer);
        let conn = crate::state::test_db();
        sweep_pending_deletes(&conn, &root);
        assert_eq!(
            std::fs::read_to_string(local.join("multi").join("project.json")).unwrap(),
            "newer",
            "the newest valid aside must be the restored copy"
        );
        assert!(!older.exists(), "older aside deleted after dest validated");
        assert!(!newer.exists(), "selected aside renamed to dest");
        assert!(!import_backup_marker_path(&older).exists());
        assert!(!import_backup_marker_path(&newer).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn clear_pending_delete_clears_owner_token_under_other_spelling() {
        let root = std::env::temp_dir().join(format!("truongpaper-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("item")).unwrap();
        let conn = crate::state::test_db();
        let canonical = root.join("item").to_string_lossy().into_owned();
        let dotted = format!("{}/item/../item", root.display());
        db::add_pending_delete_dir(&conn, &dotted).unwrap();
        set_pending_delete_owner_token(&conn, &canonical, "tok").unwrap();
        clear_pending_delete_dir(&conn, &canonical).unwrap();
        assert!(db::pending_delete_dirs(&conn).unwrap().is_empty());
        assert_eq!(pending_delete_owner_token(&conn, &canonical), None);
        // The token key stored under the canonical spelling is gone too, as is
        // any key stored under the dotted spelling.
        set_pending_delete_owner_token(&conn, &dotted, "tok2").unwrap();
        db::add_pending_delete_dir(&conn, &canonical).unwrap();
        clear_pending_delete_dir(&conn, &dotted).unwrap();
        assert_eq!(pending_delete_owner_token(&conn, &dotted), None);
        assert_eq!(pending_delete_owner_token(&conn, &canonical), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn completed_delete_generation_persists_and_seeds() {
        let root = std::env::temp_dir()
            .join(format!("truongpaper-gen-persist-{}", std::process::id()))
            .join("item");
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
        std::fs::create_dir_all(&root).unwrap();
        let conn = crate::state::test_db();
        let dir = root.to_string_lossy().into_owned();
        note_wallpaper_completed_delete(Some(&conn), &dir);
        let generation = wallpaper_completed_delete_generation(&dir);
        assert!(generation >= 1);
        let persisted: Option<u64> = truongpaper_core::get_setting(
            &conn,
            &completed_delete_generation_key(&deleting_dir_key(&dir)),
        )
        .unwrap();
        assert_eq!(persisted, Some(generation));
        // A persisted value from a previous process seeds the in-memory map.
        let other = root.parent().unwrap().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let other_string = other.to_string_lossy().into_owned();
        truongpaper_core::set_setting(
            &conn,
            &completed_delete_generation_key(&deleting_dir_key(&other_string)),
            &41u64,
        )
        .unwrap();
        assert_eq!(wallpaper_completed_delete_generation(&other_string), 0);
        seed_completed_delete_generations(&conn);
        assert_eq!(wallpaper_completed_delete_generation(&other_string), 41);
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn completed_delete_generation_wraps_at_max_so_changes_still_register() {
        let root = std::env::temp_dir()
            .join(format!("truongpaper-gen-max-{}", std::process::id()))
            .join("item");
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
        std::fs::create_dir_all(&root).unwrap();
        let conn = crate::state::test_db();
        let dir = root.to_string_lossy().into_owned();
        // A corrupt/hand-edited persisted MAX must wrap, not freeze: equality
        // change detection against a MAX snapshot has to see the next delete.
        truongpaper_core::set_setting(
            &conn,
            &completed_delete_generation_key(&deleting_dir_key(&dir)),
            &u64::MAX,
        )
        .unwrap();
        seed_completed_delete_generations(&conn);
        assert_eq!(wallpaper_completed_delete_generation(&dir), u64::MAX);
        note_wallpaper_completed_delete(Some(&conn), &dir);
        assert_eq!(wallpaper_completed_delete_generation(&dir), 0);
        // Generation wrapped to 0, but the explicit completed-delete
        // record still proves the delete happened (never `generation != 0`).
        assert!(wallpaper_completed_delete_seen(&dir));
        let seen_marker: Option<bool> = truongpaper_core::get_setting(
            &conn,
            &completed_delete_seen_key(&deleting_dir_key(&dir)),
        )
        .unwrap();
        assert_eq!(seen_marker, Some(true));
        assert!(wallpaper_completed_delete_changed_since(&dir, u64::MAX));
        note_wallpaper_completed_delete(Some(&conn), &dir);
        assert!(wallpaper_completed_delete_changed_since(&dir, 0));
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn completed_delete_bump_max_folds_equivalent_spellings() {
        let root = std::env::temp_dir()
            .join(format!("truongpaper-gen-spellings-{}", std::process::id()))
            .join("item");
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
        std::fs::create_dir_all(&root).unwrap();
        let canonical = root.to_string_lossy().into_owned();
        let dotted = format!("{}/./item", root.parent().unwrap().display());
        // Two spellings of one folder at different generations: the bump
        // must raise the MAX (7 -> 8), not whichever spelling a `.find`
        // reaches first.
        DELETE_GENERATIONS.lock().insert(canonical.clone(), 3);
        DELETE_GENERATIONS.lock().insert(dotted.clone(), 7);
        note_wallpaper_completed_delete(None, &canonical);
        assert_eq!(wallpaper_completed_delete_generation(&canonical), 8);
        assert_eq!(wallpaper_completed_delete_generation(&dotted), 8);
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn startup_aside_sweep_honors_discard_marker() {
        let root =
            std::env::temp_dir().join(format!("truongpaper-aside-discard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let local = root.join("wallpapers").join("local");
        std::fs::create_dir_all(&local).unwrap();
        let aside = local.join(".truongpaper-backup-gone-restore-1-0");
        std::fs::create_dir_all(&aside).unwrap();
        std::fs::write(aside.join("project.json"), "previous").unwrap();
        write_import_backup_marker(&aside);
        write_import_backup_discard_marker(&aside);
        let conn = crate::state::test_db();
        sweep_pending_deletes(&conn, &root);
        assert!(!aside.exists(), "discarded aside is removed, not restored");
        assert!(
            !local.join("gone").exists(),
            "the deleted folder is not resurrected from the aside"
        );
        assert!(!import_backup_discard_marker_path(&aside).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn startup_aside_sweep_discards_deleted_aside_without_live_row() {
        let root =
            std::env::temp_dir().join(format!("truongpaper-aside-deleted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let local = root.join("wallpapers").join("local");
        std::fs::create_dir_all(&local).unwrap();
        // Tombstoned destination: the aside must be discarded, not restored.
        let aside = local.join(".truongpaper-backup-gone-restore-1-0");
        std::fs::create_dir_all(&aside).unwrap();
        std::fs::write(aside.join("project.json"), "previous").unwrap();
        write_import_backup_marker(&aside);
        let conn = crate::state::test_db();
        let dest = local.join("gone");
        db::add_pending_delete_dir(&conn, &dest.to_string_lossy()).unwrap();
        sweep_pending_deletes(&conn, &root);
        assert!(
            !aside.exists(),
            "tombstoned aside is discarded, not restored"
        );
        assert!(
            !dest.exists(),
            "the deleted folder is not resurrected from the aside"
        );
        assert!(!import_backup_marker_path(&aside).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn strip_verbatim_prefix_handles_mixed_separator_unc_spellings() {
        // Slice-97 direct legs: every separator mix of the UNC
        // verbatim prefix normalizes to plain `\\srv\share\…`.
        for spelling in [
            r"\\?\UNC\srv\share\dir",
            r"//?/UNC/srv/share/dir",
            r"\\?/UNC\srv\share\dir",
            r"//?\UNC/srv/share/dir",
            r"/\?/unc\srv\share\dir",
            r"\\?\UnC\srv/share\dir",
        ] {
            assert_eq!(
                strip_verbatim_prefix(Path::new(spelling)),
                PathBuf::from(r"\\srv\share\dir"),
                "{spelling}"
            );
        }
        // Plain verbatim mixes drop the prefix, rest verbatim.
        for (spelling, expected) in [
            (r"\\?\C:\Users\x", r"C:\Users\x"),
            ("//?/C:/Users/x", "C:/Users/x"),
            (r"\/.\C:\x", r"C:\x"),
            (r"C:\plain\path", r"C:\plain\path"),
            (r"\\srv\share\plain", r"\\srv\share\plain"),
        ] {
            assert_eq!(
                strip_verbatim_prefix(Path::new(spelling)),
                PathBuf::from(expected),
                "{spelling}"
            );
        }
        // The UNC keyword must be delimited: `UNCX` is a plain name.
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNCX\srv")),
            PathBuf::from(r"UNCX\srv")
        );
    }

    #[test]
    fn lexical_normalized_path_legs() {
        // Slice-97 direct legs: leading `..` of a relative path is
        // preserved (never eaten), absolute `..` clamps at the root,
        // `.` drops, and verbatim spellings normalize like plain ones.
        assert_eq!(
            lexical_normalized_path(Path::new("../wallpapers/x")),
            PathBuf::from("../wallpapers/x")
        );
        assert_eq!(
            lexical_normalized_path(Path::new("../../x")),
            PathBuf::from("../../x")
        );
        assert_eq!(
            lexical_normalized_path(Path::new("a/./b/../c")),
            PathBuf::from("a/c")
        );
        #[cfg(windows)]
        assert_eq!(
            lexical_normalized_path(Path::new(r"\\?\UNC\srv\share\a\..\b")),
            PathBuf::from(r"\\srv\share\b")
        );
        assert!(lexically_within(
            Path::new("root/sub/item"),
            Path::new("root/sub")
        ));
        assert!(!lexically_within(
            Path::new("root/sub/../escape"),
            Path::new("root/sub")
        ));
        assert!(!lexically_within(
            Path::new("../root/sub/item"),
            Path::new("root/sub")
        ));
        // Unified Windows identity scheme (fallback shares the shape).
        assert_eq!(format_windows_dir_identity(7, 42, 99), "win:7:42:99");
        assert_eq!(format_windows_dir_identity(0, 0, 99), "win:0:0:99");
    }

    #[test]
    fn canonical_or_lexical_resolves_gone_folders_and_preserves_leading_parent() {
        // Slice-97 legs: a folder that is already gone (deepest existing
        // ancestor canonicalized, tail appended) still compares equal
        // under a dotted spelling, and the no-existing-ancestor lexical
        // fallback preserves a leading `..` instead of eating it.
        let root =
            std::env::temp_dir().join(format!("truongpaper-canon-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("item")).unwrap();
        let gone = root.join("item").join("gone");
        let dotted = root.join("item").join("../item/gone");
        assert_eq!(
            canonical_or_lexical(&gone),
            root.canonicalize().unwrap().join("item").join("gone"),
            "gone folder resolves through its existing ancestor"
        );
        assert!(
            same_install_dir(&gone.to_string_lossy(), &dotted.to_string_lossy()),
            "a verbatim tombstone for a gone folder matches the dotted spelling"
        );
        // No existing ancestor anywhere (the first component is
        // missing, so even `missing/..` cannot canonicalize): lexical
        // resolution must keep the escape — `missing/../../escape`
        // climbs out of the missing component and one level above the
        // starting point.
        assert_eq!(
            canonical_or_lexical(Path::new("truongpaper-missing-xyz/../../escape")),
            PathBuf::from("../escape")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn retry_completed_delete_persist_backfills_once() {
        // Slice-97 leg: a completed-delete generation whose persist
        // failed at delete time is re-noted by the sweep retry — once,
        // not bumped again on every later sweep.
        let root =
            std::env::temp_dir().join(format!("truongpaper-retry-persist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let dir = root.join("item").to_string_lossy().into_owned();
        let conn = crate::state::test_db();
        let generation_key = completed_delete_generation_key(&deleting_dir_key(&dir));
        let seen_key = completed_delete_seen_key(&deleting_dir_key(&dir));
        let before: Option<u64> = truongpaper_core::get_setting(&conn, &generation_key).unwrap();
        assert_eq!(before, None, "no persisted generation before the retry");
        retry_completed_delete_persist(&conn, &dir);
        let persisted: Option<u64> = truongpaper_core::get_setting(&conn, &generation_key).unwrap();
        let seen: Option<bool> = truongpaper_core::get_setting(&conn, &seen_key).unwrap();
        assert!(
            persisted.is_some_and(|g| g >= 1),
            "retry persisted the generation"
        );
        assert_eq!(seen, Some(true), "retry persisted the seen marker");
        // A second sweep retry is a no-op: the persisted generation
        // stays put instead of bumping on every startup.
        retry_completed_delete_persist(&conn, &dir);
        let persisted_again: Option<u64> =
            truongpaper_core::get_setting(&conn, &generation_key).unwrap();
        assert_eq!(persisted_again, persisted, "second retry does not bump");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn direct_child_guards_local_deletion() {
        let root = std::env::temp_dir().join(format!("truongpaper-direct-{}", std::process::id()));
        let item = root.join("clip-1");
        std::fs::create_dir_all(item.join("nested")).unwrap();
        assert!(is_direct_child(&item, &root));
        assert!(!is_direct_child(&item.join("nested"), &root));
        assert!(!is_direct_child(&root, &root));
        assert!(!is_direct_child(&root.join("clip-1/.."), &root));
        assert!(!is_direct_child(&root.join("missing"), &root));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
