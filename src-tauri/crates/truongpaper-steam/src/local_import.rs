//! Imports a local Wallpaper Engine item folder or a video file into the app's `local` root.
//!
//! The source is always copied (never moved or linked). Symlinks anywhere in the source are
//! rejected, and the copy is limited to [`MAX_IMPORT_BYTES`].

use crate::local_sync::{
    open_regular_file, read_item_dir, read_text_file_capped, DiscoveredWorkshopWallpaper,
};
use anyhow::{bail, ensure, Context, Result};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Largest source (sum of file sizes) that will be copied.
pub const MAX_IMPORT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 50_000;
const MAX_DEPTH: usize = 32;
const MAX_PROJECT_BYTES: u64 = 1024 * 1024;
pub const VIDEO_EXTENSIONS: [&str; 4] = ["mp4", "webm", "mov", "mkv"];
/// Wallpaper id prefix of imported items.
pub const LOCAL_ID_PREFIX: &str = "local:";

/// FNV-1a (32-bit), still used for test temp-dir names.
#[cfg(test)]
fn fnv1a(text: &str) -> u32 {
    text.bytes().fold(0x811c_9dc5u32, |hash, b| {
        (hash ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
}

/// 128-bit import identity: the first 16 bytes of SHA-256 over the canonical source
/// path, hex-encoded. (Two FNV-1a-64 hashes are not a 128-bit hash: their combined
/// collision resistance is far below the nominal width. SHA-256 truncated to 128 bits
/// keeps the previous folder-name length while being collision-resistant.)
///
/// Hashed from the path's BYTES, not a lossy string: two distinct paths
/// whose names differ only in invalid-UTF-8 bytes lossy-collapse to the
/// same `to_string_lossy()` text (replacement characters) and would
/// collide onto one local folder/id. Unix uses the raw `OsStr` bytes;
/// Windows uses the UTF-16 code units (`encode_wide`), which preserve
/// even unpaired surrogates losslessly; other platforms fall back to
/// the lossy UTF-8 bytes (their only spelling available in std).
fn import_hash128(canonical_source: &Path) -> String {
    use sha2::{Digest, Sha256};
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        canonical_source.as_os_str().as_bytes().to_vec()
    };
    #[cfg(windows)]
    let bytes = {
        let mut v = Vec::with_capacity(canonical_source.as_os_str().len() * 2);
        for unit in canonical_source.as_os_str().encode_wide() {
            v.extend_from_slice(&unit.to_le_bytes());
        }
        v
    };
    #[cfg(not(any(unix, windows)))]
    let bytes = canonical_source.to_string_lossy().as_bytes().to_vec();
    let digest = Sha256::digest(&bytes);
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

fn slugify(name: &str) -> String {
    let mut slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    slug.truncate(40);
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        "item".into()
    } else {
        slug
    }
}

/// `<slug>-<hash of the canonical source path>`: the same source always maps to the same item.
fn folder_name_for(name: &str, canonical_source: &Path) -> String {
    format!("{}-{}", slugify(name), import_hash128(canonical_source))
}

fn folder_for_source(canonical: &Path) -> String {
    let name = canonical
        .file_stem()
        .or_else(|| canonical.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    folder_name_for(&name, canonical)
}

/// The `local:<folder>` id `import_local(source)` would produce, without importing: callers
/// (the app layer) can release the currently-showing copy's files before the copy starts.
/// Validates like `import_local`'s prechecks (symlink, project.json for folders,
/// video type/size for files) so a path import would reject yields `None` here too,
/// instead of the caller releasing files for an import that then fails.
pub fn planned_local_import_id(source: &Path) -> Option<String> {
    planned_local_import_id_in(source, None)
}

/// [`planned_local_import_id`] with the destination local root: a source inside
/// (or containing) `local_root` yields `None`, mirroring `import_local`'s
/// own-library containment refusal, so callers never release files for an
/// import that will then be rejected.
pub fn planned_local_import_id_in(source: &Path, local_root: Option<&Path>) -> Option<String> {
    let meta = fs::symlink_metadata(source).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    let canonical = source.canonicalize().ok()?;
    if let Some(local_root) = local_root {
        let root = local_root.canonicalize().ok()?;
        if canonical.starts_with(&root) || root.starts_with(&canonical) {
            return None;
        }
    }
    if meta.is_dir() {
        let project = canonical.join("project.json");
        let project_meta = fs::symlink_metadata(&project).ok()?;
        if !project_meta.is_file() || project_meta.len() > MAX_PROJECT_BYTES {
            return None;
        }
        let raw = crate::local_sync::read_text_file_capped(&project, MAX_PROJECT_BYTES)?;
        let parsed: serde_json::Value =
            serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
        if !parsed.is_object() {
            return None;
        }
        // Mirror the staged-payload checks `import_local` runs before the swap
        // (payload containment inside the folder, regular non-empty file, video
        // container header): a project whose payload would fail there yields no
        // planned id, so callers never release files for an import that then fails.
        validate_staged_payload(&canonical, &parsed).ok()?;
        // Same tree limits as import (symlinks anywhere / oversize / too many entries).
        measure(&canonical, 0, &mut 0).ok()?;
    } else if meta.is_file() {
        if !is_video(&canonical) || meta.len() == 0 || meta.len() > MAX_IMPORT_BYTES {
            return None;
        }
        // Mirror the staged video-header check the copied file must pass.
        let ext = canonical
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !video_header_matches(&canonical, &ext).unwrap_or(false) {
            return None;
        }
    } else {
        return None;
    }
    Some(format!(
        "{LOCAL_ID_PREFIX}{}",
        folder_for_source(&canonical)
    ))
}

/// `DirEntry` kind with a `DT_UNKNOWN` metadata fallback: on
/// filesystems that report no directory-entry type (some network/
/// FUSE/exotic mounts), `entry.file_type()` yields a type that is
/// neither dir, file nor symlink, and treating that as "some other
/// file type" rejected every import from such a volume. When the
/// entry carries no kind at all, resolve it from `symlink_metadata`
/// (stat mode bits, never following the final link — a symlink still
/// resolves AS a symlink and is rejected by the callers' own checks).
fn entry_kind(entry: &fs::DirEntry) -> std::io::Result<fs::FileType> {
    let kind = entry.file_type()?;
    if kind.is_dir() || kind.is_file() || kind.is_symlink() {
        Ok(kind)
    } else {
        Ok(fs::symlink_metadata(entry.path())?.file_type())
    }
}

fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Walks `dir`, rejecting symlinks and enforcing the size/entry limits. Returns total bytes.
fn measure(dir: &Path, depth: usize, entries: &mut usize) -> Result<u64> {
    ensure!(depth <= MAX_DEPTH, "That folder is nested too deeply.");
    // Re-validate the directory itself (not just the parent's DirEntry
    // snapshot): a dir swapped to a symlink between the parent walk and
    // this recursion must fail here instead of being walked outside.
    let dir_meta = fs::symlink_metadata(dir)?;
    if dir_meta.file_type().is_symlink() {
        bail!("The folder contains a symbolic link, which cannot be imported.");
    }
    ensure!(
        dir_meta.is_dir(),
        "The folder changed while it was being measured."
    );
    let mut total = 0u64;
    for entry in fs::read_dir(dir).with_context(|| format!("Cannot read {}", dir.display()))? {
        let entry = entry?;
        *entries += 1;
        ensure!(*entries <= MAX_ENTRIES, "That folder has too many files.");
        let kind = entry_kind(&entry)?;
        if kind.is_symlink() {
            bail!("The folder contains a symbolic link, which cannot be imported.");
        }
        if kind.is_dir() {
            total += measure(&entry.path(), depth + 1, entries)?;
        } else if kind.is_file() {
            // Re-validate via the path itself (not the DirEntry snapshot)
            // and measure that object: a swapped-in symlink/non-regular
            // file fails closed instead of sizing its outside target.
            let meta = fs::symlink_metadata(entry.path())?;
            if meta.file_type().is_symlink() {
                bail!("The folder contains a symbolic link, which cannot be imported.");
            }
            ensure!(
                meta.is_file(),
                "The folder changed while it was being measured."
            );
            total += meta.len();
        } else {
            bail!("The folder contains a file type that cannot be imported.");
        }
        ensure!(
            total <= MAX_IMPORT_BYTES,
            "That folder is larger than 4 GB."
        );
    }
    Ok(total)
}

/// Copies one file counting bytes as they are written and aborting the moment the
/// running total passes [`MAX_IMPORT_BYTES`] — the cap is enforced during the copy,
/// not after a whole (possibly grown-since-measure) file has already landed.
///
/// The source is opened through [`open_regular_file`] (no-follow `O_NOFOLLOW`
/// where the platform supports it, handle- and identity-verified regular
/// file), so a symlink swapped in after the walk's `file_type` check cannot
/// redirect the copy outside the source tree; when `expected_parent` is
/// given (the canonical directory the walk is inside), the opened file's
/// canonical parent must still be exactly that directory. Reads then come
/// from the opened handle, so a later path swap cannot change the bytes.
/// The destination is `create_new`: it fails instead of truncating through
/// a planted symlink at the target path.
fn copy_file_counted(
    from: &Path,
    to: &Path,
    total: &mut u64,
    expected_parent: Option<&Path>,
) -> Result<()> {
    use std::io::{Read, Write};
    let mut src = open_regular_file(from)
        .ok_or_else(|| anyhow::anyhow!("The folder changed while it was being imported."))?;
    if let Some(parent) = expected_parent {
        let canon = from.canonicalize()?;
        ensure!(
            canon.parent() == Some(parent),
            "The folder changed while it was being imported."
        );
    }
    let mut dst = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = src.read(&mut buf)?;
        if read == 0 {
            break;
        }
        *total += read as u64;
        ensure!(
            *total <= MAX_IMPORT_BYTES,
            "That folder is larger than 4 GB."
        );
        dst.write_all(&buf[..read])?;
    }
    dst.flush()?;
    Ok(())
}

fn copy_tree(
    from: &Path,
    to: &Path,
    total: &mut u64,
    entries: &mut usize,
    depth: usize,
    expected_parent: Option<&Path>,
) -> Result<()> {
    // Mirror `measure`'s depth bound: the copy must not wander deeper than the
    // measured tree was allowed to be (a source swapped between measure and
    // copy could otherwise recurse unboundedly).
    ensure!(depth <= MAX_DEPTH, "That folder is nested too deeply.");
    // Re-validate this directory on entry (its `DirEntry` snapshot in the
    // parent walk is stale by now): it must still be a non-symlink dir, and
    // its canonical parent must still be exactly the canonical directory
    // the parent walk was in — a swapped-in symlink (or a parent component
    // swapped mid-copy) fails closed before anything is read through it.
    let from_meta = fs::symlink_metadata(from)?;
    if from_meta.file_type().is_symlink() {
        bail!("The folder contains a symbolic link, which cannot be imported.");
    }
    ensure!(
        from_meta.is_dir(),
        "The folder changed while it was being imported."
    );
    let canon_from = from.canonicalize()?;
    if let Some(parent) = expected_parent {
        ensure!(
            canon_from.parent() == Some(parent),
            "The folder changed while it was being imported."
        );
    }
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        *entries += 1;
        ensure!(*entries <= MAX_ENTRIES, "That folder has too many files.");
        // DirEntry::file_type is the type at walk time; each branch below
        // re-validates via the path/handle before following anything, so a
        // mid-copy swap (entry replaced by a symlink, dir or file) fails
        // closed instead of copying outside contents. `entry_kind` adds
        // the DT_UNKNOWN metadata fallback (see its doc).
        let kind = entry_kind(&entry)?;
        let target = to.join(entry.file_name());
        if kind.is_symlink() {
            bail!("The folder contains a symbolic link, which cannot be imported.");
        } else if kind.is_dir() {
            copy_tree(
                &entry.path(),
                &target,
                total,
                entries,
                depth + 1,
                Some(&canon_from),
            )?;
        } else if kind.is_file() {
            // Bytes are counted during the copy (not the earlier measure): a file
            // swapped or grown between measure and copy aborts mid-copy over the cap.
            copy_file_counted(&entry.path(), &target, total, Some(&canon_from))?;
        } else {
            bail!("The folder contains a file type that cannot be imported.");
        }
    }
    Ok(())
}

/// Serializes the install swap (`install`) with crash recovery in
/// `scan_local_root`: without one shared lock, a scan landing mid-swap (the
/// destination moved aside, the marker written, the staged copy not yet
/// renamed in) would "restore" the aside copy over the in-flight install
/// and remove the marker out from under it. `install` holds it from the
/// marker write through the finish/restore decision AND the deletion of
/// the superseded `.previous` copy (a concurrent same-folder install
/// reuses that aside path, so the deletion must stay serialized too);
/// `scan_local_root` holds it for its whole recovery pass.
fn install_lock() -> &'static parking_lot::Mutex<()> {
    static LOCK: std::sync::OnceLock<parking_lot::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| parking_lot::Mutex::new(()))
}

/// Unlinks a symlink itself (never its target): `remove_file` handles
/// file links (and on Unix, links of either target type); on Windows a
/// directory symlink/junction must go through `remove_dir`, which
/// removes the reparse point itself rather than following it (the same
/// fallback [`remove_dangling_link`] relies on). Only attempted when
/// `symlink_metadata` confirms the entry IS a symlink — a real directory
/// is never `remove_dir`'d here. Fails closed if both calls fail.
fn unlink_link_no_follow(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) => {
            if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
                && fs::remove_dir(path).is_ok()
            {
                Ok(())
            } else {
                Err(err)
            }
        }
    }
}

/// Removes a regular-file entry (file, symlink of either target type,
/// FIFO, …) without following it; a real directory is an error (callers
/// that mean to delete a tree use [`remove_entry_tree`]).
fn remove_file_no_follow(path: &Path) -> std::io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if meta.is_dir() && !meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::IsADirectory,
            "path is a directory",
        ));
    }
    if meta.file_type().is_symlink() {
        unlink_link_no_follow(path)
    } else {
        fs::remove_file(path)
    }
}

/// Removes whatever sits at `path` without following a final symlink:
/// a real directory tree via `remove_dir_all`; anything else (regular
/// file, symlink, FIFO, …) via unlink. A non-directory `.previous`
/// aside (planted file/FIFO/link) must be unlinkable this way —
/// `remove_dir_all` alone left it in place and every later
/// `rename(dest, aside)` failed on the occupied path.
fn remove_entry_tree(path: &Path) -> std::io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)
    } else if meta.file_type().is_symlink() {
        unlink_link_no_follow(path)
    } else {
        fs::remove_file(path)
    }
}

/// Removes a crash-marker entry at its exact path: a real (non-symlink)
/// directory planted at the marker path is removed as a tree — its
/// contents are untrusted, but the marker path lives inside the item
/// staging parent this code owns and the name is exactly the marker
/// name, so deleting that tree is the intended marker semantics;
/// anything else goes through [`remove_file_no_follow`] (never following
/// a final symlink). Without the directory arm, a stray
/// `.<folder>.installing` DIRECTORY made every reimport fail at marker
/// write and the orphan pass could never clear it. The non-symlink
/// check is on the entry itself (`symlink_metadata`), so a symlinked
/// directory is unlinked as a link, never traversed.
fn remove_marker_path(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => fs::remove_dir_all(path),
        Ok(_) => remove_file_no_follow(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Writes the crash marker without ever truncating through a symlink: any
/// existing entry is first unlinked WITHOUT following it (`remove_file`
/// on a symlink removes the link itself, never its target; a directory
/// symlink on Windows goes through `unlink_link_no_follow`'s
/// `remove_dir` fallback, which removes the reparse point itself; a
/// real directory at the exact marker path is removed as a tree via
/// [`remove_marker_path`]), then the marker is created with
/// `create_new` — a symlink planted in the unlink/create gap makes the
/// create fail instead of truncating its target.
fn write_marker_no_follow(marker: &Path) -> Result<()> {
    write_bytes_no_follow(marker, b"installing")
}

/// Same no-follow write as [`write_marker_no_follow`] with caller-supplied
/// contents (the core-assets filelist / bootstrap-complete marker in
/// `commands`): any existing entry is unlinked without following it, then
/// the file is created with `create_new`, so a planted symlink at the
/// destination is replaced by a regular file instead of truncating its
/// target.
pub(crate) fn write_bytes_no_follow(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write as _;
    remove_marker_path(path)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(contents)?;
    file.flush()?;
    Ok(())
}

/// Replaces `<local_root>/<folder>` with the staged copy and returns the
/// validated item. An earlier import is moved aside first and deleted only
/// after the new copy is in place AND `finish` has revalidated it: deleting
/// it in place could stop half way (a file still in use on screen on
/// Windows) and leave a broken wallpaper, and deleting the aside copy
/// before `finish` would lose the previous good copy on a post-swap
/// read/parse failure while reporting failure. On a `finish` failure the
/// broken new copy is removed and the previous copy restored (the marker
/// is cleared only after a successful restore). The whole swap — marker,
/// renames, finish/restore, and the superseded-copy deletion — runs under
/// [`install_lock`] so a concurrent `scan_local_root` recovery (or a
/// concurrent same-folder install reusing the `.previous` path) cannot
/// race it.
/// Removes a DANGLING symlink at `path` itself (never its target): `exists()`
/// is false for a dangling link, so dest handling keyed on `exists()` treats
/// the occupied path as absent and every later rename onto it fails. Returns
/// true when a dangling link was unlinked. A link whose target exists (live
/// dest) is left alone.
fn remove_dangling_link(path: &Path) -> bool {
    let is_dangling =
        fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) && !path.exists();
    if !is_dangling {
        return false;
    }
    // Unlink the link itself: `remove_file` for a file link, `remove_dir` as
    // the fallback for a directory link (Windows removes the reparse point
    // itself with `remove_dir`). Neither follows the link.
    if fs::remove_file(path).is_ok() {
        return true;
    }
    fs::remove_dir(path).is_ok()
}

/// Validates a folder name destined for `<local_root>/<folder>`: it must be
/// a single `Normal` path component (non-empty, no separators, no `.`/`..`,
/// no root/prefix) AND the joined destination must sit strictly inside
/// `local_root` (its parent is exactly `local_root`). Filename-derived
/// names are untrusted: `.previous` -> folder `""` joins to `local_root`
/// itself and `..previous` -> folder `".."` joins to its PARENT, so an
/// unvalidated recovery `remove_entry_tree(dest)` would delete the whole
/// library (or its parent) before restoring the aside copy. Returns `None`
/// for any such name; callers fail closed / skip the entry untouched.
/// Whether an ASCII-uppercased component stem is a Windows reserved
/// device name: `CON`/`PRN`/`AUX`/`NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`,
/// or the NT aliases `CONIN$`/`CONOUT$`/`CLOCK$`/`CONFIG$`.
fn is_windows_reserved_device_stem(stem_upper: &str) -> bool {
    // Reuse the VFS DOS fold (`fold_dos_char`) instead of a hand-rolled
    // digit map: superscript/subscript digits (`COM²`, `COM₁`, `LPT⁴`),
    // fullwidth forms (`ＣＯＭ１`), and compatibility letters/digits
    // (mathematical, circled, roman — first char of the expansion) all
    // fold to ASCII before the COMn/LPTn check. Other layers fold them,
    // so an unfolded check let `COM²`/`ＣＯＭ１` through as folder names
    // here while resolving as COM devices there. The caller folds the
    // whole component first (so dot/space separators fold too); this
    // in-stem fold keeps the predicate correct on any stem spelling.
    let normalized: String = stem_upper
        .chars()
        .map(truongpaper_we_formats::fold_dos_char)
        .collect::<String>()
        .to_uppercase();
    let stem_upper = normalized.as_str();
    matches!(
        stem_upper,
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$" | "CONFIG$"
    ) || (stem_upper.len() == 4
        && (stem_upper.starts_with("COM") || stem_upper.starts_with("LPT"))
        && stem_upper.as_bytes()[3].is_ascii_digit()
        && stem_upper.as_bytes()[3] != b'0')
}

fn validated_import_dest(local_root: &Path, folder: &str) -> Option<PathBuf> {
    if folder.is_empty() {
        return None;
    }
    // Windows path normalization strips trailing dots/spaces from every
    // component, so a component like `...`, `.. `, ` `, `foo.` or `foo `
    // aliases a DIFFERENT component (`..`, `.`, the empty/current
    // component, `foo`) on Windows while reading as an innocuous single
    // `Normal` component here. Reject any separator-delimited component
    // ending in `.`/` ` (or reducing to empty/`.`/`..` once the trailing
    // dots/spaces are stripped) before the host-component check below.
    // Fold the WHOLE folder FIRST with the shared VFS DOS fold
    // (`fold_dos_char`), then split into components: fullwidth and
    // compatibility spellings fold to their ASCII separators/junk
    // before any check below sees them — `ＣＯＭ１` (fullwidth
    // letters/digit), `CON` + ideographic space (U+3000 → ' ', trimmed
    // as trailing junk), `COM1。` (U+3002 → '.', the stem separator),
    // `COM1．txt` (fullwidth dot), and unicode tilde digits
    // (`foo~１`, `foo~₁`, `foo~①` → `foo~1`) must be judged exactly
    // like their ASCII forms, mirroring the VFS sanitize fold-first
    // order. Splitting BEFORE the fold missed separators that only
    // appear after it (`foo／..` — fullwidth solidus folds to `/`):
    // the folded component was judged whole, so its hidden sub-
    // components never saw the trailing-dot/empty/reserved checks.
    let folded_folder: String = folder
        .chars()
        .map(truongpaper_we_formats::fold_dos_char)
        .collect();
    for component in folded_folder.split(['/', '\\']) {
        let folded = component;
        // Any colon in a component aliases a Windows drive/device/ADS
        // stream (`CON:`, `COM1:foo`, `foo:bar` all resolve to the
        // device or a named stream instead of a folder): reject the
        // whole component, mirroring the VFS segment colon reject —
        // on the FOLDED component, so a fullwidth/skeleton colon
        // (`COM1：foo`) rejects too.
        if folded.contains(':') {
            return None;
        }
        if folded.ends_with(['.', ' ']) {
            return None;
        }
        let stripped = folded.trim_end_matches(['.', ' ']);
        if stripped.is_empty() || stripped == "." || stripped == ".." {
            return None;
        }
        // Windows reserved device names: a component whose stem (the
        // part before the first dot, trailing spaces stripped) is a
        // device name — CON/PRN/AUX/NUL/COM1-9/LPT1-9 or one of the
        // NT device aliases CONIN$/CONOUT$/CLOCK$/CONFIG$ — aliases
        // the device instead of a folder on Windows, extension forms
        // (`con.txt`, `NUL.$$$`) included. Case-insensitive.
        let stem = stripped
            .split('.')
            .next()
            .unwrap_or(stripped)
            .trim_end_matches(['.', ' ']);
        let stem_upper = stem.to_ascii_uppercase();
        if is_windows_reserved_device_stem(&stem_upper) {
            return None;
        }
        // Windows 8.3 short-name aliases (`NAME~1`, `LONGFI~12.txt`):
        // a component whose stem ends in `~` followed by digits can
        // alias a different (long) name under short-name generation,
        // so it must not be usable as a literal folder name either.
        if let Some(tilde) = stem.rfind('~') {
            let tail = &stem[tilde + 1..];
            if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
    }
    let mut components = Path::new(folder).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(name)), None) if name.to_str() == Some(folder) => {}
        _ => return None,
    }
    let dest = local_root.join(folder);
    if dest.parent() != Some(local_root) {
        return None;
    }
    Some(dest)
}

/// Rollback copies for a failed install swap, in restore order: the
/// copy moved aside from the current destination (primary), any
/// pre-existing stranded `.previous` copy kept untouched at the
/// canonical aside path, and any valid `.previous.new` temp copy
/// preserved through the swap. Whichever predecessor actually
/// validates (`finish`) goes first — a crashed earlier install
/// leaves a BROKEN dest (primary) beside the only GOOD copy stranded
/// at `.previous`, while a stale aside from a completed install sits
/// beside a VALID dest — so validity, not position, picks the restore
/// source. Input order breaks ties among equally-valid (or equally
/// invalid) candidates, falling back to primary-first.
fn rollback_candidates(candidates: Vec<PathBuf>, folder: &str) -> Vec<PathBuf> {
    let mut deduped: Vec<PathBuf> = Vec::new();
    for candidate in candidates {
        if !deduped.contains(&candidate) {
            deduped.push(candidate);
        }
    }
    let mut valid: Vec<PathBuf> = Vec::new();
    let mut invalid: Vec<PathBuf> = Vec::new();
    for candidate in deduped {
        if finish(&candidate, folder).is_ok() {
            valid.push(candidate);
        } else {
            invalid.push(candidate);
        }
    }
    valid.extend(invalid);
    valid
}

/// Restores a rollback copy onto `dest` after a failed swap: optionally
/// removes the broken new copy at `dest` first, then renames the first
/// candidate (in [`rollback_candidates`] order) that lands, deleting
/// any remaining candidates behind the restored one. Returns true when
/// `dest` holds a restored predecessor (or, with no candidates, when
/// the broken copy was removed / there was nothing to restore).
/// `what` prefixes the failure warnings ("import failed", "import
/// failed validation").
fn restore_rollback(
    dest: &Path,
    candidates: &[PathBuf],
    remove_dest_first: bool,
    what: &str,
) -> bool {
    if remove_dest_first {
        if let Err(err) = remove_entry_tree(dest) {
            tracing::warn!(
                "{what} and removing the broken new copy {} also failed: {err}",
                dest.display()
            );
            return false;
        }
    }
    for (idx, candidate) in candidates.iter().enumerate() {
        match fs::rename(candidate, dest) {
            Ok(()) => {
                for other in candidates.iter().skip(idx + 1) {
                    let _ = remove_entry_tree(other);
                }
                return true;
            }
            Err(err) => {
                tracing::warn!(
                    "{what} and restoring the previous copy {} also failed: {err}",
                    candidate.display()
                );
            }
        }
    }
    candidates.is_empty()
}

fn install(staging: &Path, local_root: &Path, folder: &str) -> Result<DiscoveredWorkshopWallpaper> {
    let _guard = install_lock().lock();
    let Some(dest) = validated_import_dest(local_root, folder) else {
        bail!("Invalid import folder name; refusing to install");
    };
    // A dangling symlink at dest occupies the name while `exists()` reports
    // it absent: without unlinking the link itself, the staging rename onto
    // it fails on every reimport. Do this BEFORE the marker/previous logic
    // (no marker has been written yet, so a failed unlink just fails the
    // install visibly with dest untouched).
    if fs::symlink_metadata(&dest).is_ok_and(|m| m.file_type().is_symlink())
        && !dest.exists()
        && !remove_dangling_link(&dest)
    {
        bail!(
            "A broken link occupies {} and could not be removed; delete it and import again",
            dest.display()
        );
    }
    // Crash marker written BEFORE the destination is moved aside: `scan_local_root`
    // may only restore a stranded `.previous` when the marker proves the delete was
    // ours (an interrupted install). Without it, a `.previous` left by a completed
    // install whose cleanup failed — and a destination the user later deleted on
    // purpose — is discarded, not resurrected.
    let marker = local_root.join(format!(".{folder}.installing"));
    // The marker write is CHECKED and aborts before the destination is moved
    // aside: without it, a crash mid-swap could not be told apart from a
    // user deletion, and the aside copy must never be stranded unmarked.
    let mut marker_written = false;
    let aside = local_root.join(format!(".{folder}.previous"));
    // Temp slot for the CURRENT dest when a `.previous` copy already sits
    // at the canonical aside path (a crashed earlier install left the
    // pair behind: broken dest + the only good copy at `aside`). The
    // current dest must NOT be renamed onto `aside` — that used to
    // require deleting the stranded copy BEFORE the replacement was
    // validated, losing the only good copy when this install then
    // failed. Instead the stranded copy stays untouched at `aside`
    // (where `scan_local_root` recovery expects it), the current dest
    // moves to this temp slot, and both are deleted only after the new
    // copy validates; a failure restores whichever predecessor
    // validates (`rollback_candidates`).
    let aside_new = local_root.join(format!(".{folder}.previous.new"));
    // Overflow temp slot, used only when a VALID copy sits in the
    // `.previous.new` slot and must be preserved through this swap
    // instead of being deleted unseen to free the slot (validity-first,
    // mirroring `scan_local_root` recovery): a crashed earlier swap can
    // strand the only good copy there while `.previous` holds a broken
    // one. The slot scan recovery never adopts is still safe here: it
    // is deleted once the new dest validates, and it joins the rollback
    // candidates (validity-first) if this swap fails.
    let aside_tmp = local_root.join(format!(".{folder}.previous.tmp"));
    let aside_tmp2 = local_root.join(format!(".{folder}.previous.tmp2"));
    let mut stranded_aside: Option<PathBuf> = None;
    // Unmarked `.previous` seen in the dest-absent branch below: not a
    // rollback candidate (no marker proves it ours), but a successful
    // install supersedes it, so it joins the success cleanup there.
    let mut unmarked_previous: Option<PathBuf> = None;
    // Valid temp-slot copies preserved untouched until the new dest
    // validates (or a rollback consumes them).
    let mut preserved_asides: Vec<PathBuf> = Vec::new();
    // Dest-absent + marker+aside pair (below): the preserved temp
    // copies are the NEWER stranded predecessors there (a crashed
    // later swap preserved them over the canonical aside), so the
    // rollback pool orders temp-before-canonical for tie-breaking.
    let mut rollback_temp_first = false;
    let previous = if dest.exists() {
        // Whether a marker already stood here BEFORE this install
        // wrote its own: a pre-existing marker is crash evidence
        // backing any valid preserved temp copies (see the
        // rename-failure marker handling below).
        let marker_pre_existed = fs::symlink_metadata(&marker).is_ok();
        write_marker_no_follow(&marker).context(
            "Could not mark the import in progress; the previous copy was left untouched",
        )?;
        marker_written = true;
        let stranded_present = fs::symlink_metadata(&aside).is_ok();
        if stranded_present {
            stranded_aside = Some(aside.clone());
        }
        // Validate the temp slots before touching any of them: a slot
        // holding a VALID copy is preserved (and offered as a rollback
        // candidate, validity-first) rather than deleted to free the
        // slot for the current dest. The dest moves into the first
        // slot that is absent or invalid (cleared first, as before);
        // the canonical stranded copy and dest itself stay put until
        // the rename.
        let temp_slots = [aside_new.clone(), aside_tmp.clone(), aside_tmp2.clone()];
        for slot in &temp_slots {
            if fs::symlink_metadata(slot).is_ok() && finish(slot, folder).is_ok() {
                preserved_asides.push(slot.clone());
            }
        }
        let dest_aside = if stranded_present {
            // Every temp slot holds a VALID preserved copy: fail
            // WITHOUT deleting any of them (the old fallback deleted
            // `.previous.tmp2` unseen to free its slot). The dest and
            // the marker stay untouched for the next attempt/scan.
            let Some(chosen) = temp_slots
                .iter()
                .find(|slot| !preserved_asides.contains(slot))
                .cloned()
            else {
                return Err(anyhow::anyhow!(
                    "all preserved recovery copies are valid and none could be freed without deleting a good copy; delete .{folder}.previous.tmp2 and import again"
                ))
                .context(
                    "Could not replace the earlier import. If it is on screen, switch to another wallpaper and import again",
                );
            };
            let _ = remove_entry_tree(&chosen);
            chosen
        } else {
            aside.clone()
        };
        if let Err(err) = fs::rename(&dest, &dest_aside) {
            // Dest was never moved aside. Clear our marker only when there
            // is no stranded copy: with one, the marker must survive so
            // the next scan can restore it over a broken dest (existing
            // recovery semantics) instead of stranding it unmarked.
            // Without one, a surviving marker would resurrect a stale
            // `.previous` if the user later deletes dest on purpose.
            // One exception: valid preserved temp copies backed by a
            // PRE-EXISTING marker (crash evidence from before this
            // attempt) keep the marker — clearing it would strand the
            // preserved copies unmarked and unrecoverable.
            let preserved_backed_by_preexisting_marker =
                marker_pre_existed && !preserved_asides.is_empty();
            if stranded_aside.is_none() && !preserved_backed_by_preexisting_marker {
                let _ = remove_marker_path(&marker);
            }
            return Err(err).context(
                "Could not replace the earlier import. If it is on screen, switch to another wallpaper and import again",
            );
        }
        Some(dest_aside)
    } else {
        // Dest absent, but a crashed prior swap may have left the
        // `.previous` + `.installing` pair behind with no scan since:
        // adopt the aside copy as `previous` (and the marker as ours)
        // instead of ignoring the pair. Leaving it in place meant a
        // successful install kept the stale aside+marker (cleanup below
        // requires `previous`/`marker_written`), and the next scan —
        // after the user deletes the new dest — would resurrect the
        // superseded aside copy. Adopted, the pair follows the normal
        // rules: restored on failure, cleared+removed on success.
        // A VALID `.previous.new` temp copy stranded beside it is
        // adopted the same way (validity-first, mirroring scan
        // recovery): preserved as a rollback candidate instead of
        // being ignored here and deleted unseen on success.
        let aside = local_root.join(format!(".{folder}.previous"));
        let marker_present = fs::symlink_metadata(&marker).is_ok();
        let aside_present = fs::symlink_metadata(&aside).is_ok();
        let pair_present = marker_present && aside_present;
        if !marker_present && aside_present {
            // Unmarked aside: superseded by a successful install (below),
            // but never a rollback candidate — without the marker there is
            // no proof a crashed install of ours left it.
            unmarked_previous = Some(aside.clone());
        }
        // Marker-gate the temp-slot preservation like the canonical aside
        // above: without a marker, a valid temp copy is a superseded
        // predecessor, not crash evidence — preserving it as a rollback
        // candidate would resurrect it over a failed reimport. (On success
        // the temp slots are deleted regardless, below.)
        if marker_present {
            for slot in [&aside_new, &aside_tmp, &aside_tmp2] {
                if fs::symlink_metadata(slot).is_ok() && finish(slot, folder).is_ok() {
                    preserved_asides.push((*slot).clone());
                }
            }
        }
        if pair_present {
            marker_written = true;
        } else if marker_present && !preserved_asides.is_empty() {
            // Marker + a valid temp copy but no canonical aside: the
            // marker is crash evidence for the preserved copy, so it
            // is ours to clear once this install resolves either way.
            marker_written = true;
        }
        if pair_present {
            rollback_temp_first = true;
            Some(aside)
        } else {
            None
        }
    };
    // Validity-first rollback pool: the copy this swap moved aside
    // (primary), the stranded `.previous`, and any preserved valid
    // temp-slot copies — in that input order for tie-breaking. In
    // the dest-absent+marker branch the temp copies come FIRST
    // (temp-before-canonical): they are the newer stranded
    // predecessors a crashed later swap preserved over the
    // canonical aside, so an equally-valid tie restores the temp
    // copy instead of the older canonical one.
    let rollback_vec = || {
        let mut cands: Vec<PathBuf> = Vec::new();
        if rollback_temp_first {
            cands.extend(preserved_asides.iter().cloned());
        }
        if let Some(p) = &previous {
            cands.push(p.clone());
        }
        if let Some(s) = &stranded_aside {
            cands.push(s.clone());
        }
        if !rollback_temp_first {
            cands.extend(preserved_asides.iter().cloned());
        }
        cands
    };
    if let Err(err) = fs::rename(staging, &dest) {
        // Restore the previous copy; only clear the crash marker when the
        // restore actually succeeded (or there was nothing to restore). On
        // restore failure the marker + `.previous` stay so the next
        // `scan_local_root` retries instead of discarding the only copy.
        let restored = restore_rollback(
            &dest,
            &rollback_candidates(rollback_vec(), folder),
            false,
            "import failed",
        );
        // Only OUR marker (written and checked above) may be cleared, and only
        // after a successful restore: a pre-existing marker from an earlier
        // interrupted install is crash evidence and stays for the next scan.
        if restored && marker_written {
            let _ = remove_marker_path(&marker);
        }
        return Err(err).context("Could not finish the import");
    }
    // New copy in place, but the previous copy and the crash marker stay
    // until `finish` revalidates the destination: a post-swap read/parse
    // failure restores the previous good copy instead of losing it.
    match finish(&dest, folder) {
        Ok(found) => {
            // Validated: the install is no longer "in progress".
            if marker_written {
                let _ = remove_marker_path(&marker);
            }
            // Hold the lock THROUGH the superseded-copy deletion below:
            // releasing it first lets a concurrent same-folder install
            // reuse the `.previous` path (`remove_dir_all` + `rename`
            // onto it) while this deletion is still racing it, and the
            // second install's rename then fails spuriously (or deletes
            // the wrong aside copy). The guard drops at return, after
            // the deletion has finished.
            // Validated: every superseded predecessor copy goes — the
            // aside the current dest vacated, any stranded `.previous`
            // kept untouched through the swap, and any stale temp-slot
            // copy. A failed cleanup leaves a hidden `.previous` folder
            // that the next scan retries (discarding it, since the
            // validated destination is present).
            let mut superseded: Vec<PathBuf> = Vec::new();
            if let Some(aside) = &previous {
                superseded.push(aside.clone());
            }
            if let Some(aside) = &stranded_aside {
                superseded.push(aside.clone());
            }
            if let Some(aside) = &unmarked_previous {
                if !superseded.contains(aside) {
                    superseded.push(aside.clone());
                }
            }
            for aside in preserved_asides.iter().cloned() {
                if !superseded.contains(&aside) {
                    superseded.push(aside);
                }
            }
            for slot in [&aside_new, &aside_tmp, &aside_tmp2] {
                if !superseded.contains(slot) {
                    superseded.push((*slot).clone());
                }
            }
            for aside in &superseded {
                if let Err(err) = remove_entry_tree(aside) {
                    tracing::warn!(
                        "import installed but removing the previous copy {} failed: {err}",
                        aside.display()
                    );
                }
            }
            Ok(found)
        }
        Err(finish_err) => {
            // Remove the broken new copy and put the previous good copy
            // back; only clear the marker after the restore succeeds (with
            // no previous copy, after the broken copy is removed). On
            // restore failure the marker + `.previous` stay so the next
            // `scan_local_root` retries the restore.
            let restored = restore_rollback(
                &dest,
                &rollback_candidates(rollback_vec(), folder),
                true,
                "import failed validation",
            );
            if restored && marker_written {
                let _ = remove_marker_path(&marker);
            }
            Err(finish_err)
        }
    }
}

/// Container-header sniff for a video payload: ISO-BMFF box type at bytes 4..8
/// (`ftyp`/`moov`/`free`/`skip`/`mdat`/`wide`) or EBML magic (WebM/Matroska). A
/// known extension pins the expected family; an unknown or missing extension must
/// still match one of the two families — a video-typed payload with no recognisable
/// container header is rejected regardless of how it is named.
fn video_header_matches(path: &Path, ext: &str) -> Result<bool> {
    use std::io::Read as _;
    let mut head = [0u8; 12];
    // Non-blocking, no-follow open via the shared regular-file pattern:
    // a FIFO swapped in after the caller's `is_file` check would hang a
    // plain blocking `File::open` forever, and a swapped-in symlink
    // would redirect the sniff outside the staged tree. A non-regular
    // or swapped path simply does not match (callers fail closed).
    let Some(mut f) = open_regular_file(path) else {
        return Ok(false);
    };
    // Fill the sniff buffer with a loop: a single `read` may return short
    // counts on SMB/NFS/FUSE mounts, and a valid BMFF header arriving in
    // <8-byte reads must not be rejected as unrecognised. `Interrupted`
    // retries are bounded so a pathological reader cannot spin here.
    let mut n = 0usize;
    let mut interrupted = 0usize;
    while n < head.len() {
        match f.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(m) => {
                n += m;
                interrupted = 0;
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted && interrupted < 32 => {
                interrupted += 1;
            }
            Err(err) => return Err(err.into()),
        }
    }
    let is_bmff = n >= 8
        && [
            b"ftyp".as_slice(),
            b"moov".as_slice(),
            b"free".as_slice(),
            b"skip".as_slice(),
            b"mdat".as_slice(),
            b"wide".as_slice(),
        ]
        .contains(&&head[4..8]);
    let is_ebml = n >= 4 && head[..4] == [0x1a, 0x45, 0xdf, 0xa3];
    Ok(match ext {
        "mp4" | "mov" => is_bmff,
        "webm" | "mkv" => is_ebml,
        _ => is_bmff || is_ebml,
    })
}

/// Spot-checks the STAGED payload named by the project's `file` field before
/// the install swap: the named path must stay INSIDE the staged dir (no absolute
/// path, no `..` or other escaping components, and no symlink resolving outside),
/// exist as a regular non-empty file, and a video payload must carry its
/// container header (see [`video_header_matches`]). A truncated or
/// swapped-mid-copy payload aborts here, with the previous good import untouched.
fn validate_staged_payload(staged: &Path, project: &serde_json::Value) -> Result<()> {
    let Some(file) = project
        .get("file")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    let rel = Path::new(file);
    ensure!(
        rel.is_relative()
            && rel.components().all(|c| matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )),
        "The staged copy's main file escapes the staged folder."
    );
    let payload = staged.join(rel);
    let meta =
        fs::symlink_metadata(&payload).context("The staged copy is missing its main file.")?;
    ensure!(
        meta.is_file() && !meta.file_type().is_symlink(),
        "The staged copy is missing its main file."
    );
    ensure!(meta.len() > 0, "The staged copy's main file is empty.");
    // Containment on canonical forms: a symlink inside the staged tree that
    // resolves outside it must not be followed out.
    let staged_canon = staged
        .canonicalize()
        .context("The staged copy is missing its main file.")?;
    let payload_canon = payload
        .canonicalize()
        .context("The staged copy is missing its main file.")?;
    ensure!(
        payload_canon.starts_with(&staged_canon),
        "The staged copy's main file escapes the staged folder."
    );
    // Trimmed like `read_item_dir` (local_sync) / the guest project
    // check: a padded `" video "` must still take the video branch
    // (and its header validation) instead of skipping it.
    let kind = project
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if kind == "video" {
        let ext = rel
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        ensure!(
            video_header_matches(&payload_canon, &ext)?,
            "The staged copy's video file does not look like a video."
        );
    }
    Ok(())
}

fn finish(dest: &Path, folder: &str) -> Result<DiscoveredWorkshopWallpaper> {
    let mut found =
        read_item_dir(dest, folder).context("The imported folder has no readable project.json")?;
    found.wallpaper_id = format!("{LOCAL_ID_PREFIX}{folder}");
    Ok(found)
}

/// Copies a Wallpaper Engine item folder or a video file into `<local_root>/<slug>-<hash>`.
pub fn import_local(source: &Path, local_root: &Path) -> Result<DiscoveredWorkshopWallpaper> {
    let meta = fs::symlink_metadata(source).context("That path does not exist.")?;
    ensure!(
        !meta.file_type().is_symlink(),
        "Symbolic links cannot be imported."
    );
    let canonical = source.canonicalize().context("That path does not exist.")?;
    fs::create_dir_all(local_root)?;
    let root = local_root.canonicalize()?;
    ensure!(
        !canonical.starts_with(&root) && !root.starts_with(&canonical),
        "Choose a wallpaper outside TruongPaper's own library folder."
    );
    let name = canonical
        .file_stem()
        .or_else(|| canonical.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let folder = folder_for_source(&canonical);
    let staging = tempfile::Builder::new()
        .prefix(".import-")
        .tempdir_in(&root)?;
    let staged = staging.path().join("item");

    if meta.is_dir() {
        let project = canonical.join("project.json");
        let project_meta =
            fs::symlink_metadata(&project).context("That folder has no project.json.")?;
        ensure!(
            project_meta.is_file() && project_meta.len() <= MAX_PROJECT_BYTES,
            "That folder has no usable project.json."
        );
        // Bounded by bytes actually read (cap+1): a file growing between the stat above
        // and the read cannot exceed the cap.
        let raw = read_text_file_capped(&project, MAX_PROJECT_BYTES)
            .context("project.json is not readable text.")?;
        let parsed: serde_json::Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .context("project.json is not valid JSON.")?;
        // Validate the object shape BEFORE any install swap below: a non-object JSON
        // document would otherwise replace the previous copy and only then be rejected.
        ensure!(parsed.is_object(), "project.json must be a JSON object.");
        measure(&canonical, 0, &mut 0)?;
        // Root copy must re-validate against the canonical parent captured
        // above: an ancestor swapped to a symlink between the canonicalize
        // and the copy (the measure window) would otherwise redirect the
        // copy outside the captured source.
        copy_tree(&canonical, &staged, &mut 0, &mut 0, 0, canonical.parent())?;
    } else if meta.is_file() {
        ensure!(
            is_video(&canonical),
            "Choose a folder with project.json or a .mp4, .webm, .mov or .mkv video."
        );
        ensure!(meta.len() > 0, "That video file is empty.");
        ensure!(
            meta.len() <= MAX_IMPORT_BYTES,
            "That video is larger than 4 GB."
        );
        let ext = canonical
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp4")
            .to_ascii_lowercase();
        let file_name = format!("{}.{ext}", slugify(&name));
        fs::create_dir_all(&staged)?;
        // Counted during the copy too: the pre-check measured the old size, a video
        // growing mid-copy must abort over the cap rather than land whole.
        // The canonical captured parent is passed as `expected_parent` for
        // the same ancestor-swap reason as the folder root copy above.
        copy_file_counted(
            &canonical,
            &staged.join(&file_name),
            &mut 0,
            canonical.parent(),
        )?;
        let project = serde_json::json!({ "type": "video", "file": file_name, "title": name });
        fs::write(
            staged.join("project.json"),
            serde_json::to_vec_pretty(&project)?,
        )?;
    } else {
        bail!("Choose a folder or a video file.");
    }

    // Re-validate the STAGED copy immediately before the swap: the source checks
    // above ran before the copy, and a copy that landed truncated/corrupt (disk
    // full mid-copy is caught, but a source swapped mid-copy is not) must never
    // replace the previous good import. Invalid staged project → abort here,
    // previous copy untouched.
    {
        let project = staged.join("project.json");
        let project_meta = fs::symlink_metadata(&project)
            .context("The staged copy has no usable project.json.")?;
        ensure!(
            project_meta.is_file() && project_meta.len() <= MAX_PROJECT_BYTES,
            "The staged copy has no usable project.json."
        );
        let raw = read_text_file_capped(&project, MAX_PROJECT_BYTES)
            .context("The staged copy has no usable project.json.")?;
        let parsed: serde_json::Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .context("The staged copy has no usable project.json.")?;
        ensure!(
            parsed.is_object(),
            "The staged copy has no usable project.json."
        );
        validate_staged_payload(&staged, &parsed)?;
    }
    // `install` revalidates the destination (`finish`) BEFORE deleting the
    // previous copy and restores that copy if validation fails.
    install(&staged, &root, &folder)
}

/// Newest mtime anywhere inside `dir`, or `None` when the walk cannot prove
/// staleness. A long-running import keeps touching files deep in its staging
/// tree while the staging root's own mtime stays at creation time, so the sweep
/// must judge staleness by the newest file, not the top-level directory.
///
/// The walk never follows symlinks (a planted link must not pull the sweep — or
/// mask a fresh file — outside the staging tree, and cyclic links cannot hang
/// it) and tracks the maximum mtime across the FULL walk: the old 2,000-visit
/// cap could miss the newest file of a large active import and sweep a staging
/// folder out from under a running import. Two cheap safeguards instead: an
/// early exit as soon as any entry is newer than `fresh_after` (staleness is
/// already disproven), and a generous hard cap (legit staging holds at most
/// [`MAX_ENTRIES`] copied entries) past which the tree is treated as *fresh*
/// (never deleted on an incomplete measurement).
fn newest_mtime_within(
    dir: &Path,
    fresh_after: std::time::SystemTime,
) -> Option<std::time::SystemTime> {
    const MAX_SWEEP_VISITS: usize = 250_000;
    fn walk(
        dir: &Path,
        seen: &mut usize,
        newest: &mut Option<std::time::SystemTime>,
        fresh_after: std::time::SystemTime,
        depth: usize,
    ) -> bool {
        // Returns false when the walk must abort as "not provably stale".
        // Depth cap (the import walk's own limit): a pathologically deep tree
        // must not overflow the stack via unbounded recursion; past the cap the
        // measurement is incomplete and the folder is kept. The cap is offset
        // by the two staging prefix levels (`.import-*/item`) above the copied
        // source root: a legitimately staged tree from a source nested the
        // full `MAX_DEPTH` reaches sweep depth `MAX_DEPTH + 2`, and without
        // the offset a crashed import of a max-depth source would never be
        // provably stale (and never swept).
        if depth > MAX_DEPTH + 2 {
            return false;
        }
        *seen += 1;
        if *seen > MAX_SWEEP_VISITS {
            return false;
        }
        // A metadata failure makes the measurement INCOMPLETE, exactly
        // like a read_dir failure below: abort as not-provably-stale
        // instead of sweeping a staging folder whose freshest entry
        // merely failed to stat.
        match dir.metadata().and_then(|m| m.modified()) {
            Ok(modified) => {
                if newest.is_none_or(|n| modified > n) {
                    *newest = Some(modified);
                }
                if modified > fresh_after {
                    return false;
                }
            }
            Err(_) => return false,
        }
        // Any read_dir failure makes the measurement INCOMPLETE ("not provably
        // stale" → the caller keeps the staging folder): a folder we cannot
        // fully walk must never be deleted on a partial measurement.
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries {
            // Count EVERY entry (files and dirs alike): the visit budget bounds
            // the whole walk, not just the directories visited.
            *seen += 1;
            if *seen > MAX_SWEEP_VISITS {
                return false;
            }
            let Ok(entry) = entry else {
                return false;
            };
            // `entry_kind`, not a bare `file_type()`: on DT_UNKNOWN
            // filesystems a symlink/dir carries no entry type, and the
            // bare snapshot misjudged it as a potential directory —
            // recursing `walk` then followed the link (metadata/
            // read_dir on the target) outside the staging tree. The
            // metadata fallback resolves the real kind (a symlink
            // still resolves AS a symlink and is skipped, never
            // followed), mirroring `measure`/`copy` and the sweep
            // root check below.
            let Ok(kind) = entry_kind(&entry) else {
                return false;
            };
            if kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            if kind.is_dir() {
                if !walk(&path, seen, newest, fresh_after, depth + 1) {
                    return false;
                }
            } else if !kind.is_file() {
                // A special file (fifo/socket/device: `entry_kind`
                // already resolved DT_UNKNOWN above, so this is none
                // of dir/file/symlink). Recurse as a potential
                // directory — the walk's own read_dir failure aborts
                // the measurement as not-provably-stale instead of
                // deleting on an incomplete walk.
                if !walk(&path, seen, newest, fresh_after, depth + 1) {
                    return false;
                }
            } else {
                // Metadata errors abort the sweep (not-provably-stale),
                // mirroring the directory arm above and the read_dir /
                // file_type failures: skipping the entry could delete a
                // staging tree whose newest file merely failed to stat.
                let modified = match entry.metadata().and_then(|m| m.modified()) {
                    Ok(modified) => modified,
                    Err(_) => return false,
                };
                if newest.is_none_or(|n| modified > n) {
                    *newest = Some(modified);
                }
                if modified > fresh_after {
                    return false;
                }
            }
        }
        true
    }
    let mut newest = None;
    walk(dir, &mut 0, &mut newest, fresh_after, 0)
        .then_some(newest)
        .flatten()
}

/// Removes `.import-*` staging folders stranded by a crashed import (the tempdir
/// cleanup never ran). Only stale entries go: a fresh one may belong to an import
/// running right now in this process.
fn sweep_stale_import_staging(local_root: &Path) {
    const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(3600);
    let Ok(entries) = fs::read_dir(local_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(".import-") {
            continue;
        }
        // A symlinked staging root is never swept (the walk/delete must stay
        // inside the local root). DT_UNKNOWN entries resolve via metadata
        // (`entry_kind`) so a link the directory entry does not type is
        // still recognised as a link here.
        if entry_kind(&entry).is_ok_and(|t| t.is_symlink()) {
            continue;
        }
        let now = std::time::SystemTime::now();
        // Saturating subtraction: a clock set before the Unix epoch
        // plus the stale window must not panic the sweep (SystemTime
        // arithmetic panics on underflow).
        let fresh_after = now
            .checked_sub(STALE_AFTER)
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let stale = newest_mtime_within(&entry.path(), fresh_after).is_some_and(|modified| {
            now.duration_since(modified)
                .is_ok_and(|age| age > STALE_AFTER)
        });
        if stale {
            let path = entry.path();
            if let Err(err) = fs::remove_dir_all(&path) {
                tracing::warn!(
                    "could not remove stale import staging {}: {err}",
                    path.display()
                );
            }
        }
    }
}

/// Lists the imported items under `local_root` (ids `local:<folder>`).
pub fn scan_local_root(local_root: &Path) -> Vec<DiscoveredWorkshopWallpaper> {
    sweep_stale_import_staging(local_root);
    // Recover a stranded `.previous` ONLY when our crash marker (`.<folder>.installing`,
    // written before the destination was moved aside) is present: an install that
    // crashed mid-swap gets the old copy back. With no marker, a missing destination
    // means the user deleted it on purpose and the aside folder is discarded — never
    // resurrected. A present, VALID destination always wins: finish removing the
    // aside folder. A present but broken destination (finish revalidation
    // fails) never deletes the aside copy: with a marker it removes the broken
    // dest and restores the aside copy, retaining aside+marker for the next
    // scan on any failure; without a marker it leaves the aside copy in place.
    //
    // The whole recovery pass runs under the same lock `install` holds
    // across its swap: without it, this pass could restore the aside copy
    // and remove the marker while an install is mid-swap (destination
    // aside, staged copy not yet renamed in), corrupting the install's
    // restore bookkeeping. The lock is released before listing below.
    {
        let _guard = install_lock().lock();
        // Folders whose marker the recovery pass above deliberately kept
        // (a failed broken-dest removal/restore): the orphan-marker
        // pass below must not re-decide and clear them in the same scan —
        // a later scan (dest unlocked, permissions fixed) retries the
        // restore only while the marker survives.
        let mut kept_markers: std::collections::HashSet<String> = std::collections::HashSet::new();
        if let Ok(entries) = fs::read_dir(local_root) {
            // Collect ALL aside candidates first, grouped by folder, and
            // only then decide per folder (validity-first, mirroring
            // `rollback_candidates`): processing candidates in readdir
            // order let an invalid `.previous` enumerated first rename
            // onto dest and clear the marker while a valid
            // `.previous.new` sibling was still orphaned unscanned.
            // Also enumerate the temp slots (`.previous.new`, and the
            // overflow slots `.previous.tmp`/`.previous.tmp2` that
            // `install` preserves valid copies in): a crash (or failed
            // cleanup) mid-swap can strand a copy in any of them,
            // invisible to a `.previous`-only recovery below. Temp-slot
            // copies get the same stranded-aside handling, with a
            // validity gate on adoption (a valid temp copy is adopted
            // validity-first; with a validated dest every enumerated
            // slot is swept).
            let mut by_folder: Vec<(String, Vec<(bool, PathBuf)>)> = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                // `is_new` marks a TEMP slot (`.previous.new`/`.tmp`/
                // `.tmp2`): adoption requires validity, unlike the
                // canonical `.previous` copy (legacy-eligible).
                let bare = match name.strip_prefix('.') {
                    Some(n) => n,
                    None => continue,
                };
                let (folder, is_new) = if let Some(f) = bare
                    .strip_suffix(".previous.new")
                    .or_else(|| bare.strip_suffix(".previous.tmp2"))
                    .or_else(|| bare.strip_suffix(".previous.tmp"))
                {
                    (f, true)
                } else if let Some(f) = bare.strip_suffix(".previous") {
                    (f, false)
                } else {
                    continue;
                };
                let aside = entry.path();
                match by_folder.iter_mut().find(|(f, _)| f == folder) {
                    Some((_, cands)) => cands.push((is_new, aside)),
                    None => by_folder.push((folder.to_string(), vec![(is_new, aside)])),
                }
            }
            for (folder, candidates) in by_folder {
                // The folder is filename-derived and untrusted (`..previous`
                // -> `..`, `.previous` -> ``): validate before ANY dest use
                // (the broken-dest branch below deletes `dest` before
                // restoring). An invalid name skips this folder entirely —
                // aside copies and marker stay untouched (fail closed).
                let Some(dest) = validated_import_dest(local_root, &folder) else {
                    for (_, aside) in &candidates {
                        tracing::warn!(
                            "skipping stranded previous import {} with invalid folder name",
                            aside.display()
                        );
                    }
                    continue;
                };
                let marker = local_root.join(format!(".{folder}.installing"));
                let mut keep_marker = false;
                // A dangling symlink at dest reports `exists() == false`
                // while occupying the name: restoring the aside copy onto
                // it would fail (and retry invisibly) on every scan. Unlink
                // the link itself first so the restore below can proceed
                // onto the freed path (consistent with `install`).
                remove_dangling_link(&dest);
                // Marker presence by `symlink_metadata` (a dangling marker
                // link still counts as our crash evidence, not as absent).
                let marker_present = fs::symlink_metadata(&marker).is_ok();
                let dest_valid = dest.exists() && finish(&dest, &folder).is_ok();
                // Validity-first ordering (mirrors `rollback_candidates`):
                // validating candidates come first (temp-slot copies —
                // `.previous.new`/`.tmp`/`.tmp2`, the most recent dest
                // copies — win among valid ones), then unvalidated
                // `.previous` copies (legacy-eligible), then invalid
                // temp-slot copies (never adopted).
                let validities: Vec<bool> = candidates
                    .iter()
                    .map(|(_, aside)| finish(aside, &folder).is_ok())
                    .collect();
                let mut order: Vec<usize> = (0..candidates.len()).collect();
                order.sort_by_key(|&i| (!validities[i], !candidates[i].0));
                let candidates: Vec<(bool, PathBuf, bool)> = order
                    .into_iter()
                    .map(|i| (candidates[i].0, candidates[i].1.clone(), validities[i]))
                    .collect();
                if dest_valid {
                    // Present AND VALID: the new copy won; every aside
                    // copy is superseded and removed. (Validity is checked
                    // first: deleting an aside copy over a BROKEN dest —
                    // e.g. an install whose `finish` failed and whose
                    // broken-copy removal also failed — would destroy the
                    // only surviving good copy and clear its marker.)
                    for (_, aside, _) in &candidates {
                        if let Err(err) = remove_entry_tree(aside) {
                            tracing::warn!(
                                "could not remove stranded previous import {}: {err}",
                                aside.display()
                            );
                        }
                    }
                } else if dest.exists() && marker_present {
                    // Present but BROKEN dest with crash evidence: remove
                    // the broken copy and restore the validity-first
                    // eligible aside copy. Any failure keeps the aside
                    // copies AND the marker so the next scan retries the
                    // restore instead of discarding the only surviving
                    // copy. A temp-slot copy (`.previous.new`/`.tmp`/
                    // `.tmp2`) is adopted only when it validates — the
                    // broken dest is not removed for an invalid temp
                    // copy.
                    let chosen = candidates
                        .iter()
                        .position(|(is_new, _, valid)| !is_new || *valid);
                    match chosen {
                        None => {
                            for (_, aside, _) in &candidates {
                                tracing::warn!(
                                    "keeping stranded previous temp import {} because it is not a valid import and destination {} is broken",
                                    aside.display(),
                                    dest.display()
                                );
                            }
                            keep_marker = true;
                        }
                        Some(chosen_idx) => {
                            let aside = candidates[chosen_idx].1.clone();
                            match remove_entry_tree(&dest) {
                                Ok(()) => match fs::rename(&aside, &dest) {
                                    Ok(()) => {
                                        for (idx, (_, other, _)) in candidates.iter().enumerate() {
                                            if idx != chosen_idx {
                                                let _ = remove_entry_tree(other);
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            "could not restore stranded previous import {}: {err}",
                                            aside.display()
                                        );
                                        keep_marker = true;
                                    }
                                },
                                Err(err) => {
                                    tracing::warn!(
                                        "could not remove broken destination {} to restore {}: {err}",
                                        dest.display(),
                                        aside.display()
                                    );
                                    keep_marker = true;
                                }
                            }
                        }
                    }
                } else if dest.exists() {
                    // Present but broken dest and NO crash marker: the
                    // aside copies are retained (never deleted over a
                    // broken dest) until the dest is fixed or removed by
                    // hand; a later scan with a valid dest discards them
                    // then.
                    for (_, aside, _) in &candidates {
                        tracing::warn!(
                            "keeping stranded previous import {} because destination {} is not a valid import",
                            aside.display(),
                            dest.display()
                        );
                    }
                } else if marker_present {
                    // Adopt the validity-first eligible candidate (a
                    // temp-slot copy only when it validates; an invalid
                    // temp copy is retained with its marker rather than
                    // renamed onto dest).
                    let chosen = candidates
                        .iter()
                        .position(|(is_new, _, valid)| !is_new || *valid);
                    match chosen {
                        None => {
                            for (_, aside, _) in &candidates {
                                tracing::warn!(
                                    "keeping stranded previous temp import {} because it is not a valid import",
                                    aside.display()
                                );
                            }
                            keep_marker = true;
                        }
                        Some(chosen_idx) => {
                            let aside = candidates[chosen_idx].1.clone();
                            match fs::rename(&aside, &dest) {
                                Ok(()) => {
                                    for (idx, (_, other, _)) in candidates.iter().enumerate() {
                                        if idx != chosen_idx {
                                            let _ = remove_entry_tree(other);
                                        }
                                    }
                                }
                                Err(err) => {
                                    // Restore failed: keep the `.installing` marker (and the
                                    // aside copies) so the next scan retries the restore
                                    // instead of discarding the only surviving copy as an
                                    // unmarked stranded folder.
                                    tracing::warn!(
                                        "could not restore stranded previous import {}: {err}",
                                        aside.display()
                                    );
                                    keep_marker = true;
                                }
                            }
                        }
                    }
                } else {
                    for (_, aside, _) in &candidates {
                        if let Err(err) = remove_entry_tree(aside) {
                            tracing::warn!(
                                "could not discard unmarked previous import {}: {err}",
                                aside.display()
                            );
                        }
                    }
                }
                if keep_marker {
                    kept_markers.insert(folder);
                } else {
                    let _ = remove_marker_path(&marker);
                }
            }
            // Clear orphaned markers whose install finished without leaving a `.previous`.
            // A marker is also orphaned when neither dest nor `.previous`
            // exists (e.g. dest was user-deleted after a failed swap left no
            // aside copy): clearing it here stops the recovery above from
            // resurrecting a stale aside copy on a later scan. A DANGLING
            // symlink at dest counts as ABSENT for recovery (it is not a
            // usable destination — it may be the leftover of a failed
            // restore that deliberately kept the marker): clearing the
            // marker over it while an aside copy survives would make the
            // next scan discard that only good copy as unmarked.
            for entry in fs::read_dir(local_root).into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(folder) = name
                    .strip_prefix('.')
                    .and_then(|n| n.strip_suffix(".installing"))
                {
                    // Same filename-derived validation: an invalid folder
                    // (`..installing`, `.installing`) must not steer the
                    // dest/aside probes outside the local root — skip the
                    // marker entirely (left untouched).
                    let Some(dest_path) = validated_import_dest(local_root, folder) else {
                        continue;
                    };
                    let dest_present = fs::symlink_metadata(&dest_path)
                        .is_ok_and(|m| !(m.file_type().is_symlink() && !dest_path.exists()));
                    // Every aside slot the recovery pass enumerates
                    // counts here (canonical + temp slots): clearing the
                    // marker over a surviving `.previous.tmp`/`.tmp2`
                    // copy would strand it as an unmarked aside that
                    // later scans discard instead of restoring.
                    let aside_present = [
                        ".previous",
                        ".previous.new",
                        ".previous.tmp",
                        ".previous.tmp2",
                    ]
                    .iter()
                    .any(|suffix| {
                        fs::symlink_metadata(local_root.join(format!(".{folder}{suffix}"))).is_ok()
                    });
                    // Clear only when the recovery classification says the
                    // marker is truly orphaned: no aside copy to restore,
                    // or a dest that is present AND valid (`finish` ok).
                    // A present-but-BROKEN dest with a surviving aside
                    // copy must retain the marker: the recovery pass above
                    // deliberately keeps it when removing the broken dest
                    // (or restoring the aside) failed, and clearing it
                    // here would strand the only good copy as an unmarked
                    // aside that later scans never retry restoring.
                    let dest_valid =
                        dest_present && dest_path.exists() && finish(&dest_path, folder).is_ok();
                    // Retain the marker whenever an aside copy exists
                    // AND the destination is not present-and-valid —
                    // re-derived from the dest/aside probes on EVERY
                    // scan, not only from this scan's recovery-kept
                    // set: a same-scan recovery failure (e.g. removing
                    // a broken dest with a read-only subdir failed
                    // while the root stays writable) keeps the marker
                    // here, and a later scan whose recovery pass fails
                    // the same way re-derives the same verdict even if
                    // the in-memory kept set were lost. A recovery-kept
                    // marker (failed restore this scan) also always
                    // survives. Clear only truly orphaned markers (no
                    // aside copy to restore, or dest valid and winning).
                    let retain_marker =
                        kept_markers.contains(folder) || (aside_present && !dest_valid);
                    if !retain_marker {
                        let _ = remove_marker_path(&entry.path());
                    }
                }
            }
        }
    }
    let Ok(entries) = fs::read_dir(local_root) else {
        return Vec::new();
    };
    entries
        .flatten()
        // DT_UNKNOWN fallback (`entry_kind`): an item folder on a
        // volume whose directory entries carry no type must still list.
        .filter(|e| entry_kind(e).is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let folder = e.file_name().to_string_lossy().into_owned();
            if folder.starts_with('.') {
                return None;
            }
            finish(&e.path(), &folder).ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "truongpaper-import-{tag}-{}-{}",
            std::process::id(),
            fnv1a(tag)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn import_hash128_is_deterministic_32_hex_and_path_sensitive() {
        // Slice-97.7 legs for the 128-bit import identity:
        // determinism (same canonical path always maps to the same
        // local folder/id), width (exactly 16 bytes hex-encoded —
        // the pre-SHA256 FNV pair was NOT 128 bits of collision
        // resistance at this length), and non-collision across
        // distinct paths (including spellings a lossy UTF-8 view or
        // normalization would collapse).
        let a = Path::new("/nonexistent-parent/scene-one");
        let b = Path::new("/nonexistent-parent/scene-two");
        let hash_a = import_hash128(a);
        assert_eq!(hash_a, import_hash128(a), "same path, same hash");
        assert_eq!(
            hash_a,
            import_hash128(Path::new("/nonexistent-parent/scene-one"))
        );
        assert_eq!(hash_a.len(), 32, "16 bytes hex-encoded: {hash_a}");
        assert!(
            hash_a
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "lowercase hex: {hash_a}"
        );
        assert_ne!(hash_a, import_hash128(b), "distinct paths must not collide");
        assert_ne!(
            hash_a,
            import_hash128(Path::new("/nonexistent-parent/scene-One")),
            "case-distinct paths must not collide"
        );
        assert_ne!(
            hash_a,
            import_hash128(Path::new("/nonexistent-parent/scene-one/")),
            "trailing-separator spelling is a distinct byte string"
        );
        // The folder identity built on the hash keeps the hash as its
        // suffix, so distinct sources never share a local folder.
        let folder_a = folder_name_for("Scene", a);
        let folder_b = folder_name_for("Scene", b);
        assert!(folder_a.ends_with(&hash_a), "{folder_a}");
        assert_ne!(folder_a, folder_b);
        #[cfg(unix)]
        {
            // Distinct invalid-UTF-8 names lossy-collapse to the same
            // replacement-char text; hashing the raw OsStr bytes keeps
            // them on distinct local folders/ids.
            use std::os::unix::ffi::OsStrExt;
            let p1 = Path::new(std::ffi::OsStr::from_bytes(b"/nonexistent-parent/sc\xffne"));
            let p2 = Path::new(std::ffi::OsStr::from_bytes(b"/nonexistent-parent/sc\xfene"));
            assert_eq!(
                p1.to_string_lossy(),
                p2.to_string_lossy(),
                "fixture paths really do lossy-collide"
            );
            assert_ne!(
                import_hash128(p1),
                import_hash128(p2),
                "raw-byte variants must not collide"
            );
        }
    }

    #[test]
    fn importing_the_same_folder_again_replaces_it_cleanly() {
        let base = tmp("reimport");
        let src = base.join("Scene");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("project.json"),
            r#"{"title":"One","type":"scene"}"#,
        )
        .unwrap();
        fs::write(src.join("old.bin"), [1u8; 4]).unwrap();
        let root = base.join("local");
        let first = import_local(&src, &root).unwrap();
        fs::remove_file(src.join("old.bin")).unwrap();
        fs::write(
            src.join("project.json"),
            r#"{"title":"Two","type":"scene"}"#,
        )
        .unwrap();
        let second = import_local(&src, &root).unwrap();
        assert_eq!(first.wallpaper_id, second.wallpaper_id);
        let dir = PathBuf::from(&second.install_dir);
        assert!(!dir.join("old.bin").exists());
        // Only the new copy is left: no moved-aside folder and no extra library item.
        let left: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(scan_local_root(&root).len(), 1);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn imports_a_project_folder_by_copy() {
        let base = tmp("folder");
        let src = base.join("My Scene");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(
            src.join("project.json"),
            r#"{"title":"Neon","type":"scene"}"#,
        )
        .unwrap();
        fs::write(src.join("sub/a.bin"), [1u8; 8]).unwrap();
        let root = base.join("local");

        let a = import_local(&src, &root).unwrap();
        assert!(a.wallpaper_id.starts_with("local:my-scene-"));
        assert_eq!(a.title, "Neon");
        assert!(Path::new(&a.install_dir).join("sub/a.bin").is_file());
        assert!(src.join("project.json").is_file(), "source must remain");

        // Same source -> same id, replaced in place.
        let b = import_local(&src, &root).unwrap();
        assert_eq!(a.wallpaper_id, b.wallpaper_id);
        assert_eq!(scan_local_root(&root).len(), 1);
        assert_eq!(scan_local_root(&root)[0].wallpaper_id, a.wallpaper_id);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn recovery_skips_previous_folders_with_invalid_parsed_names() {
        // `....previous` parses to folder `..` (dest = the library's
        // PARENT) and `.previous` parses to `` (dest = the library root
        // itself). With a crash marker present and a broken dest, the old
        // code removed `dest` before restoring — deleting the parent /
        // the whole library. Invalid names must be skipped untouched.
        let base = tmp("badprevious");
        let root = base.join("local");
        fs::create_dir_all(&root).unwrap();
        fs::write(base.join("sentinel.txt"), b"keep me").unwrap();
        fs::write(root.join("librarykeep.txt"), b"keep me too").unwrap();
        // folder .. case: aside `....previous`, marker `...installing`.
        let aside_parent = root.join("....previous");
        fs::create_dir_all(&aside_parent).unwrap();
        fs::write(root.join("...installing"), b"installing").unwrap();
        // folder empty case: aside `.previous`, marker `..installing`.
        let aside_root = root.join(".previous");
        fs::create_dir_all(&aside_root).unwrap();
        fs::write(root.join("..installing"), b"installing").unwrap();
        let _ = scan_local_root(&root);
        assert_eq!(
            fs::read(base.join("sentinel.txt")).unwrap(),
            b"keep me",
            "parent of the library must survive"
        );
        assert_eq!(
            fs::read(root.join("librarykeep.txt")).unwrap(),
            b"keep me too",
            "library root must survive"
        );
        assert!(aside_parent.is_dir(), "invalid aside left untouched");
        assert!(aside_root.is_dir(), "invalid aside left untouched");
        assert!(root.join("...installing").exists(), "marker left untouched");
        assert!(root.join("..installing").exists(), "marker left untouched");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn scan_recovers_and_sweeps_stranded_tmp_slot_copies() {
        // A crash mid-swap can strand the only good copy in an overflow
        // temp slot (`.previous.tmp`/`.previous.tmp2` — `install`
        // preserves valid copies there). The scan must enumerate those
        // slots: with the crash marker and no dest, a VALID temp copy
        // is adopted back onto dest; with a valid dest, a stranded
        // temp copy is swept.
        let base = tmp("tmpslot");
        let src = base.join("Temp Scene");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("project.json"),
            r#"{"title":"Temp","type":"scene"}"#,
        )
        .unwrap();
        let root = base.join("local");
        let imported = import_local(&src, &root).unwrap();
        let folder = Path::new(&imported.install_dir)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let dest = root.join(&folder);
        let tmp_slot = root.join(format!(".{folder}.previous.tmp"));
        let tmp2_slot = root.join(format!(".{folder}.previous.tmp2"));
        // Crash shape: dest moved into the tmp slot, marker left behind.
        fs::rename(&dest, &tmp_slot).unwrap();
        fs::write(root.join(format!(".{folder}.installing")), b"installing").unwrap();
        let found = scan_local_root(&root);
        assert_eq!(found.len(), 1, "valid tmp copy must be adopted");
        assert_eq!(found[0].wallpaper_id, imported.wallpaper_id);
        assert!(dest.is_dir(), "tmp copy restored onto dest");
        assert!(!tmp_slot.exists(), "tmp slot consumed by the restore");
        // Valid dest + stranded valid tmp2 copy: swept, dest kept.
        let copy_tree = |from: &Path, to: &Path| {
            fs::create_dir_all(to).unwrap();
            for entry in fs::read_dir(from).unwrap().flatten() {
                fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        };
        copy_tree(&dest, &tmp2_slot);
        let found = scan_local_root(&root);
        assert_eq!(found.len(), 1);
        assert!(
            !tmp2_slot.exists(),
            "stranded tmp2 copy swept over valid dest"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn marker_path_that_is_a_real_directory_is_replaced() {
        // A stray real directory at the exact marker path (inside the
        // staging parent this code owns) is removed as a tree so the
        // marker write and the orphan clear can proceed; previously
        // every reimport failed at marker write.
        let base = tmp("markerdir");
        let marker = base.join(".item.installing");
        fs::create_dir_all(marker.join("nested")).unwrap();
        fs::write(marker.join("nested/junk.bin"), b"junk").unwrap();
        write_marker_no_follow(&marker).unwrap();
        assert!(marker.is_file());
        assert_eq!(fs::read(&marker).unwrap(), b"installing");
        // A symlinked directory at the marker path is unlinked as a
        // link, never traversed into its target.
        let target = base.join("target-dir");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep.txt"), b"keep").unwrap();
        let link = base.join(".linked.installing");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&target, &link).unwrap();
        write_marker_no_follow(&link).unwrap();
        assert!(link.is_file());
        assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn orphan_pass_retains_marker_when_broken_dest_restore_failed() {
        // Recovery keeps the marker when removing the broken dest fails
        // (here: the library root is read-only, so the broken dest
        // cannot be unlinked). The orphan pass must not then clear it:
        // a later scan (root writable again) retries the restore.
        use std::os::unix::fs::PermissionsExt;
        let base = tmp("orphanretain");
        let root = base.join("local");
        fs::create_dir_all(&root).unwrap();
        // Broken dest: a folder with no readable project.json.
        let dest = root.join("Broken");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("junk.bin"), b"junk").unwrap();
        // Aside copy: the only surviving good copy.
        let aside = root.join(".Broken.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Good","type":"scene"}"#,
        )
        .unwrap();
        let marker = root.join(".Broken.installing");
        fs::write(&marker, b"installing").unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
        let _ = scan_local_root(&root);
        assert!(
            marker.exists(),
            "marker kept by recovery must survive the orphan pass"
        );
        assert!(aside.is_dir(), "aside copy must survive the failed restore");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        // With the root writable again the retry restores the good copy.
        let found = scan_local_root(&root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "Good");
        assert!(!marker.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn orphan_pass_retains_marker_when_dest_subdir_is_read_only() {
        // Variant of the read-only-root case: the root stays writable
        // but a subdir inside the broken dest is read-only, so
        // `remove_entry_tree(dest)` fails mid-tree. The recovery pass
        // keeps marker+aside for a retry; the orphan pass must not
        // clear the marker in the same scan (a later scan would treat
        // the aside as unmarked and never retry the restore).
        use std::os::unix::fs::PermissionsExt;
        let base = tmp("orphanretainro");
        let root = base.join("local");
        fs::create_dir_all(&root).unwrap();
        let dest = root.join("BrokenRo");
        let locked = dest.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("junk.bin"), b"junk").unwrap();
        fs::write(dest.join("junk2.bin"), b"junk").unwrap();
        let aside = root.join(".BrokenRo.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Good","type":"scene"}"#,
        )
        .unwrap();
        let marker = root.join(".BrokenRo.installing");
        fs::write(&marker, b"installing").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let _ = scan_local_root(&root);
        assert!(
            marker.exists(),
            "marker kept by recovery must survive the orphan pass"
        );
        assert!(aside.is_dir(), "aside copy must survive the failed restore");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let found = scan_local_root(&root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "Good");
        assert!(!marker.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn install_with_dest_absent_adopts_crashed_previous_pair() {
        // A crashed prior swap left `.previous` + `.installing` with no
        // scan since (dest absent). The next install must adopt the
        // pair: on success the stale aside+marker are cleared, so
        // deleting the new dest later does not resurrect the superseded
        // copy during scan recovery.
        let base = tmp("adoptpair");
        let src = base.join("My Scene");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("project.json"),
            r#"{"title":"Neon","type":"scene"}"#,
        )
        .unwrap();
        let root = base.join("local");
        let first = import_local(&src, &root).unwrap();
        let dest = PathBuf::from(&first.install_dir);
        let folder = dest.file_name().unwrap().to_str().unwrap().to_string();
        fs::remove_dir_all(&dest).unwrap();
        let aside = root.join(format!(".{folder}.previous"));
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        let marker = root.join(format!(".{folder}.installing"));
        fs::write(&marker, b"installing").unwrap();
        // Reinstall over the absent dest with the crashed pair present.
        let second = import_local(&src, &root).unwrap();
        assert_eq!(second.wallpaper_id, first.wallpaper_id);
        assert!(dest.join("project.json").is_file());
        assert!(!aside.exists(), "adopted aside must be cleared on success");
        assert!(
            !marker.exists(),
            "adopted marker must be cleared on success"
        );
        // Deleting the new dest must not resurrect the superseded copy.
        fs::remove_dir_all(&dest).unwrap();
        assert!(scan_local_root(&root).is_empty());
        assert!(!aside.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn install_dest_absent_unmarked_previous_cleanup_and_tmp_marker_gate() {
        // Unmarked `.previous` + dest absent: not adopted as a rollback
        // candidate, but a successful install supersedes it — it joins
        // the success cleanup instead of being left behind to be
        // resurrected by a later scan.
        let base = tmp("unmarkedprev");
        let root = base.join("local");
        fs::create_dir_all(&root).unwrap();
        let aside = root.join(".item-u.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        let staging = base.join("staging").join("item");
        fs::create_dir_all(&staging).unwrap();
        fs::write(
            staging.join("project.json"),
            r#"{"title":"New","type":"scene"}"#,
        )
        .unwrap();
        let found = install(&staging, &root, "item-u").unwrap();
        assert_eq!(found.title, "New");
        assert!(
            !aside.exists(),
            "unmarked previous must be cleaned up on successful dest-absent install"
        );
        let _ = fs::remove_dir_all(&base);

        // Unmarked valid temp copy + dest absent + failing install: the
        // temp copy is a superseded predecessor, NOT a rollback
        // candidate — it must not be resurrected onto dest.
        let base = tmp("unmarkedtmp");
        let root = base.join("local");
        fs::create_dir_all(&root).unwrap();
        let tmp_slot = root.join(".item-t.previous.new");
        fs::create_dir_all(&tmp_slot).unwrap();
        fs::write(
            tmp_slot.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        let staging = base.join("staging").join("item");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("project.json"), "not json").unwrap();
        assert!(install(&staging, &root, "item-t").is_err());
        assert!(
            !root.join("item-t").exists(),
            "unmarked temp copy must not be resurrected on a failed reimport"
        );
        assert!(tmp_slot.exists(), "unmarked temp copy stays at its slot");
        let _ = fs::remove_dir_all(&base);

        // Marked valid temp copy + dest absent + failing install: the
        // marker is crash evidence, so the temp copy IS the rollback
        // candidate and is restored onto dest (marker cleared).
        let base = tmp("markedtmp");
        let root = base.join("local");
        fs::create_dir_all(&root).unwrap();
        let tmp_slot = root.join(".item-t.previous.new");
        fs::create_dir_all(&tmp_slot).unwrap();
        fs::write(
            tmp_slot.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        let marker = root.join(".item-t.installing");
        fs::write(&marker, b"installing").unwrap();
        let staging = base.join("staging").join("item");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("project.json"), "not json").unwrap();
        assert!(install(&staging, &root, "item-t").is_err());
        let restored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join("item-t/project.json")).unwrap())
                .unwrap();
        assert_eq!(restored["title"], "Old", "marked temp copy restored");
        assert!(!tmp_slot.exists(), "restored temp copy consumed");
        assert!(!marker.exists(), "marker cleared after successful restore");
        let _ = fs::remove_dir_all(&base);

        // Dest-absent + marker pair with BOTH a valid canonical aside
        // and a valid temp copy: rollback order is
        // temp-before-canonical, so the temp copy (the newer stranded
        // predecessor) is restored first on a failing install.
        let base = tmp("pairtmpfirst");
        let root = base.join("local");
        fs::create_dir_all(&root).unwrap();
        let aside = root.join(".item-p.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"CanonicalOld","type":"scene"}"#,
        )
        .unwrap();
        let tmp_slot = root.join(".item-p.previous.new");
        fs::create_dir_all(&tmp_slot).unwrap();
        fs::write(
            tmp_slot.join("project.json"),
            r#"{"title":"TempOld","type":"scene"}"#,
        )
        .unwrap();
        let marker = root.join(".item-p.installing");
        fs::write(&marker, b"installing").unwrap();
        let staging = base.join("staging").join("item");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("project.json"), "not json").unwrap();
        assert!(install(&staging, &root, "item-p").is_err());
        let restored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join("item-p/project.json")).unwrap())
                .unwrap();
        assert_eq!(
            restored["title"], "TempOld",
            "temp copy restored before canonical"
        );
        assert!(!tmp_slot.exists(), "restored temp copy consumed");
        assert!(
            !aside.exists(),
            "canonical aside deleted behind the restored temp"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_at_dest_does_not_block_reimport_or_recovery() {
        // Install: a dangling symlink at dest (exists() == false, name
        // occupied) must be unlinked (the link itself) so the staging rename
        // can land; previously every reimport failed on the rename.
        let base = tmp("danglingdest");
        let src = base.join("My Scene");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("project.json"),
            r#"{"title":"Neon","type":"scene"}"#,
        )
        .unwrap();
        let root = base.join("local");
        let first = import_local(&src, &root).unwrap();
        let dest = PathBuf::from(&first.install_dir);
        fs::remove_dir_all(&dest).unwrap();
        std::os::unix::fs::symlink(base.join("no-such-target"), &dest).unwrap();
        assert!(!dest.exists());
        let second = import_local(&src, &root).unwrap();
        assert_eq!(first.wallpaper_id, second.wallpaper_id);
        assert!(dest.join("project.json").is_file());
        assert!(!dest.is_symlink());
        let _ = fs::remove_dir_all(&base);

        // Recovery: marked `.previous` with a dangling symlink at dest
        // restores onto the freed path instead of retrying forever.
        let base = tmp("danglingrecover");
        let root = base.join("local");
        fs::create_dir_all(&root).unwrap();
        let aside = root.join(".my-item-abc.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        fs::write(root.join(".my-item-abc.installing"), b"installing").unwrap();
        std::os::unix::fs::symlink(base.join("gone"), root.join("my-item-abc")).unwrap();
        let found = scan_local_root(&root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "Old");
        assert!(root.join("my-item-abc").is_dir());
        assert!(!root.join("my-item-abc.installing").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn imports_a_video_with_generated_project() {
        let base = tmp("video");
        let video = base.join("Clip One.MP4");
        fs::write(&video, b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00").unwrap();
        let root = base.join("local");
        let item = import_local(&video, &root).unwrap();
        assert_eq!(item.r#type, "video");
        assert_eq!(item.title, "Clip One");
        let project: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(Path::new(&item.install_dir).join("project.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(project["file"], "clip-one.mp4");
        assert!(Path::new(&item.install_dir).join("clip-one.mp4").is_file());
        assert!(video.is_file());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn previous_recovery_needs_our_marker_and_planned_id_validates() {
        let base = tmp("previous");
        let root = base.join("local");
        // Unmarked `.previous` with no destination: discarded, not resurrected.
        let aside = root.join(".my-item-abc.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        assert!(scan_local_root(&root).is_empty());
        assert!(!aside.exists(), "unmarked aside discarded");
        // Marked `.previous` (interrupted install): restored.
        let aside = root.join(".my-item-abc.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        fs::write(root.join(".my-item-abc.installing"), b"installing").unwrap();
        let found = scan_local_root(&root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "Old");
        assert!(!root.join(".my-item-abc.installing").exists());

        // planned_local_import_id mirrors import prechecks.
        let no_project = base.join("empty");
        fs::create_dir_all(&no_project).unwrap();
        assert_eq!(planned_local_import_id(&no_project), None);
        let video = base.join("clip.mp4");
        fs::write(&video, b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00").unwrap();
        assert!(planned_local_import_id(&video).is_some());
        // A headerless garbage .mp4 would fail the staged header check on import,
        // so the planned id mirrors that and refuses it up front.
        let garbage = base.join("garbage.mp4");
        fs::write(&garbage, [0u8; 4]).unwrap();
        assert_eq!(planned_local_import_id(&garbage), None);
        let text = base.join("notes.txt");
        fs::write(&text, "x").unwrap();
        assert_eq!(planned_local_import_id(&text), None);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_garbage_video_and_folder_missing_its_main_file() {
        let base = tmp("payload");
        let root = base.join("local");
        // Not a video container at all: the staged header sniff rejects it.
        let garbage = base.join("garbage.mp4");
        fs::write(&garbage, [0u8; 16]).unwrap();
        assert!(import_local(&garbage, &root).is_err());
        // Folder whose project names a main file that is not in the folder.
        let src = base.join("Broken");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("project.json"),
            r#"{"title":"Broken","type":"scene","file":"scene.pkg"}"#,
        )
        .unwrap();
        assert!(import_local(&src, &root).is_err());
        assert!(scan_local_root(&root).is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_bad_sources() {
        let base = tmp("bad");
        let root = base.join("local");
        let no_project = base.join("empty");
        fs::create_dir_all(&no_project).unwrap();
        assert!(import_local(&no_project, &root).is_err());
        let text = base.join("notes.txt");
        fs::write(&text, "x").unwrap();
        assert!(import_local(&text, &root).is_err());
        let empty_video = base.join("e.mp4");
        fs::write(&empty_video, "").unwrap();
        assert!(import_local(&empty_video, &root).is_err());
        assert!(import_local(&base.join("missing"), &root).is_err());
        // Importing the library folder itself (or something inside it) is refused.
        fs::create_dir_all(&root).unwrap();
        assert!(import_local(&root, &root).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn planted_marker_symlink_does_not_truncate_its_target() {
        let base = tmp("markerlink");
        let src = base.join("Scene");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("project.json"),
            r#"{"title":"One","type":"scene"}"#,
        )
        .unwrap();
        let root = base.join("local");
        let first = import_local(&src, &root).unwrap();
        let folder = Path::new(&first.install_dir)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        // Plant a symlink where the crash marker will be written on the
        // next (replacing) import, pointing at a victim file.
        let victim = base.join("victim.txt");
        fs::write(&victim, b"do not truncate").unwrap();
        let marker = root.join(format!(".{folder}.installing"));
        std::os::unix::fs::symlink(&victim, &marker).unwrap();
        let second = import_local(&src, &root).unwrap();
        assert_eq!(first.wallpaper_id, second.wallpaper_id);
        assert_eq!(
            fs::read(&victim).unwrap(),
            b"do not truncate",
            "marker write must never truncate through a planted symlink"
        );
        assert!(
            fs::symlink_metadata(&marker).is_err(),
            "marker is cleared after a successful install"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round27_stranded_previous_survives_failing_reimport() {
        // Crashed-earlier state: broken dest + marked `.previous` holding
        // the only good copy. A failing re-import must not delete the
        // stranded aside before the replacement validates — it restores
        // the good copy onto dest instead of losing it.
        let base = tmp("strandedprev");
        let root = base.join("local");
        let folder = "item-s";
        let dest = root.join(folder);
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("project.json"), "not json").unwrap();
        let aside = root.join(".item-s.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        fs::write(root.join(".item-s.installing"), b"installing").unwrap();
        let staging_item = base.join("staging").join("item");
        fs::create_dir_all(&staging_item).unwrap();
        fs::write(staging_item.join("project.json"), "also not json").unwrap();
        assert!(install(&staging_item, &root, folder).is_err());
        let restored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dest.join("project.json")).unwrap()).unwrap();
        assert_eq!(
            restored["title"], "Old",
            "stranded good copy restored, not lost"
        );
        assert!(!aside.exists(), "restored aside consumed onto dest");
        assert!(
            !root.join(".item-s.previous.new").exists(),
            "temp aside slot cleaned after restore"
        );
        assert!(
            !root.join(".item-s.installing").exists(),
            "marker cleared after a successful restore"
        );
        // A subsequent VALID re-import over the restored copy succeeds
        // and leaves neither aside behind.
        let staging2 = base.join("staging2").join("item");
        fs::create_dir_all(&staging2).unwrap();
        fs::write(
            staging2.join("project.json"),
            r#"{"title":"New","type":"scene"}"#,
        )
        .unwrap();
        let found = install(&staging2, &root, folder).unwrap();
        assert_eq!(found.title, "New");
        assert!(!aside.exists());
        assert!(!root.join(".item-s.previous.new").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn install_restores_previous_copy_when_finish_revalidation_fails() {
        let base = tmp("finishfail");
        let root = base.join("local");
        let folder = "item-x";
        let dest = root.join(folder);
        fs::create_dir_all(&dest).unwrap();
        fs::write(
            dest.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        // A staged copy whose project.json does not parse: `finish` (run by
        // `install` before the previous copy is deleted) must fail and the
        // previous good copy must be put back, not lost.
        let staging_item = base.join("staging").join("item");
        fs::create_dir_all(&staging_item).unwrap();
        fs::write(staging_item.join("project.json"), "not json").unwrap();
        assert!(install(&staging_item, &root, folder).is_err());
        let restored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dest.join("project.json")).unwrap()).unwrap();
        assert_eq!(restored["title"], "Old", "previous good copy restored");
        assert!(
            !root.join(".item-x.previous").exists(),
            "restored aside copy must not be left behind"
        );
        assert!(
            !root.join(".item-x.installing").exists(),
            "marker cleared after a successful restore"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn scan_recovery_waits_for_the_install_lock() {
        let base = tmp("scanlock");
        let root = base.join("local");
        // A marked stranded `.previous` with no destination: recovery would
        // restore it — but only once no install is mid-swap.
        let aside = root.join(".item-y.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        fs::write(root.join(".item-y.installing"), b"installing").unwrap();
        let guard = install_lock().lock();
        let (tx, rx) = std::sync::mpsc::channel();
        let scan_root = root.clone();
        let handle = std::thread::spawn(move || {
            let found = scan_local_root(&scan_root);
            let _ = tx.send(found.len());
        });
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert!(
            aside.exists() && !root.join("item-y").exists(),
            "recovery must not restore while an install holds the lock"
        );
        drop(guard);
        let len = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("scan completes after the lock is released");
        handle.join().unwrap();
        assert_eq!(len, 1);
        assert!(root.join("item-y").join("project.json").is_file());
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_fifo_in_the_source_folder() {
        let base = tmp("fifo");
        let root = base.join("local");
        let src = base.join("FifoScene");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("project.json"), r#"{"title":"F","type":"scene"}"#).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(src.join("pipe"))
            .status()
            .unwrap();
        assert!(status.success());
        assert!(import_local(&src, &root).is_err());
        assert!(scan_local_root(&root).is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn scan_with_broken_dest_never_deletes_the_aside_copy() {
        // Broken dest + marker + valid aside: the broken dest is removed
        // and the aside copy restored (not deleted over the broken dest).
        let base = tmp("brokendest");
        let root = base.join("local");
        fs::create_dir_all(root.join("item-z")).unwrap();
        fs::write(root.join("item-z/project.json"), "not json").unwrap();
        let aside = root.join(".item-z.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        fs::write(root.join(".item-z.installing"), b"installing").unwrap();
        let found = scan_local_root(&root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "Old");
        assert!(!aside.exists(), "aside restored onto dest");
        assert!(!root.join(".item-z.installing").exists());
        let _ = fs::remove_dir_all(&base);

        // Broken dest + UNMARKED aside: the aside copy is retained (not
        // discarded over a broken dest), and the broken dest is left alone.
        let base = tmp("brokendestunmarked");
        let root = base.join("local");
        fs::create_dir_all(root.join("item-z")).unwrap();
        fs::write(root.join("item-z/project.json"), "not json").unwrap();
        let aside = root.join(".item-z.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        assert!(scan_local_root(&root).is_empty());
        assert!(aside.exists(), "unmarked aside retained over broken dest");
        assert!(root.join("item-z/project.json").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn scan_with_broken_dest_retains_aside_and_marker_when_removal_fails() {
        use std::os::unix::fs::PermissionsExt;
        let base = tmp("brokendestlocked");
        let root = base.join("local");
        fs::create_dir_all(root.join("item-z")).unwrap();
        fs::write(root.join("item-z/project.json"), "not json").unwrap();
        let aside = root.join(".item-z.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        let marker = root.join(".item-z.installing");
        fs::write(&marker, b"installing").unwrap();
        // Read-only library root: removing the broken dest (and any
        // rename) fails; aside+marker must survive for the next scan.
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
        let found = scan_local_root(&root);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(found.is_empty());
        assert!(aside.exists(), "aside retained when dest removal fails");
        assert!(marker.exists(), "marker retained for retry");
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn orphan_marker_pass_keeps_marker_over_dangling_dest_with_aside() {
        use std::os::unix::fs::PermissionsExt;
        let base = tmp("danglingmarker");
        let root = base.join("local");
        fs::create_dir_all(&root).unwrap();
        let aside = root.join(".item-z.previous");
        fs::create_dir_all(&aside).unwrap();
        fs::write(
            aside.join("project.json"),
            r#"{"title":"Old","type":"scene"}"#,
        )
        .unwrap();
        let marker = root.join(".item-z.installing");
        fs::write(&marker, b"installing").unwrap();
        std::os::unix::fs::symlink(base.join("gone"), root.join("item-z")).unwrap();
        // Read-only root: the dangling link cannot be unlinked and the
        // restore rename cannot land, so recovery keeps the marker; the
        // orphan pass must not then clear it over the dangling dest
        // (which would make the next scan discard the aside copy).
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
        let found = scan_local_root(&root);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(found.is_empty());
        assert!(aside.exists(), "aside retained");
        assert!(marker.exists(), "marker retained over dangling dest");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn reimport_with_planted_file_aside_unlinks_it() {
        // A regular file at the `.previous` path must be unlinked before
        // the rename (remove_dir_all alone left it occupying the path,
        // failing every replacement import forever).
        let base = tmp("fileaside");
        let src = base.join("Scene");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("project.json"),
            r#"{"title":"One","type":"scene"}"#,
        )
        .unwrap();
        let root = base.join("local");
        let first = import_local(&src, &root).unwrap();
        let folder = Path::new(&first.install_dir)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let aside = root.join(format!(".{folder}.previous"));
        fs::write(&aside, b"planted").unwrap();
        let second = import_local(&src, &root).unwrap();
        assert_eq!(first.wallpaper_id, second.wallpaper_id);
        assert!(!aside.exists(), "planted file aside replaced and cleaned");
        assert_eq!(scan_local_root(&root).len(), 1);
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn planted_marker_dir_symlink_unlinks_link_not_target() {
        let base = tmp("markerdirlink");
        let src = base.join("Scene");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("project.json"),
            r#"{"title":"One","type":"scene"}"#,
        )
        .unwrap();
        let root = base.join("local");
        let first = import_local(&src, &root).unwrap();
        let folder = Path::new(&first.install_dir)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let victim_dir = base.join("victim-dir");
        fs::create_dir_all(&victim_dir).unwrap();
        fs::write(victim_dir.join("keep.txt"), b"keep").unwrap();
        let marker = root.join(format!(".{folder}.installing"));
        std::os::unix::fs::symlink(&victim_dir, &marker).unwrap();
        let second = import_local(&src, &root).unwrap();
        assert_eq!(first.wallpaper_id, second.wallpaper_id);
        assert_eq!(
            fs::read(victim_dir.join("keep.txt")).unwrap(),
            b"keep",
            "marker unlink must remove the link, never its target"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sweep_depth_cap_accounts_for_staging_prefix_levels() {
        // `.import-*/item` adds two levels above the copied source root:
        // a source nested the full MAX_DEPTH (32) reaches sweep depth 33
        // and must still be provably stale (sweepable), while a deeper
        // (non-import) tree stays unprovable.
        let base = tmp("sweepdepth");
        let staging = base.join(".import-x");
        let mut deep = staging.join("item");
        for _ in 0..32 {
            deep = deep.join("d");
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("leaf.bin"), [1u8; 4]).unwrap();
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        assert!(
            newest_mtime_within(&staging, future).is_some(),
            "max-depth staged tree must be measurable"
        );
        let mut too_deep = staging.join("item");
        for _ in 0..40 {
            too_deep = too_deep.join("d");
        }
        fs::create_dir_all(&too_deep).unwrap();
        assert_eq!(
            newest_mtime_within(&staging, future),
            None,
            "beyond-cap tree stays unprovable"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks() {
        let base = tmp("symlink");
        let root = base.join("local");
        let src = base.join("item");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("project.json"), r#"{"title":"x"}"#).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", src.join("link")).unwrap();
        assert!(import_local(&src, &root).is_err());
        let link = base.join("v.mp4");
        fs::write(base.join("real.mp4"), [0u8; 4]).unwrap();
        std::os::unix::fs::symlink(base.join("real.mp4"), &link).unwrap();
        assert!(import_local(&link, &root).is_err());
        assert!(scan_local_root(&root).is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn validated_import_dest_rejects_windows_trailing_dot_space_aliases() {
        let root = Path::new("/tmp/local-root");
        // Trailing dot/space components alias `.`/`..`/`foo` under Windows
        // normalization even though they parse as one `Normal` component
        // on this host.
        for folder in ["...", ".. ", " ", "foo.", "foo ", "foo. ", ".", ".."] {
            assert_eq!(
                validated_import_dest(root, folder),
                None,
                "folder {folder:?} must be rejected"
            );
        }
        // Windows reserved device stems (case-insensitive, extension
        // forms included) and 8.3 tilde aliases must not validate.
        for folder in [
            "CON",
            "con",
            "con.txt",
            "PRN",
            "aux.tar.gz",
            "NUL",
            "nul.$$$",
            "COM1",
            "com9.txt",
            "LPT1",
            "lpt9.dat",
            "CONIN$",
            "conin$.txt",
            "CONOUT$",
            "CLOCK$",
            "CONFIG$",
            "con .txt",
            "foo~1",
            "LONGFI~12",
            "longfi~2.txt",
            "~1",
            // Colon components alias devices/ADS streams on Windows.
            "CON:",
            "COM1:foo",
            "LPT1:bar",
            "foo:bar",
            "con.txt:stream",
            // Unicode superscript/subscript digit device stems.
            "COM\u{00B2}",
            "COM\u{00B3}.txt",
            "COM\u{2074}",
            "LPT\u{2079}",
            "COM\u{2081}",
            "com\u{2082}.txt",
            // Fullwidth/compat DOS folds (shared `fold_dos_char`): fullwidth
            // `ＣＯＭ１`, ideographic-space trailing junk, ideographic/
            // fullwidth dot separators, compatibility digits/letters,
            // folded colon, and unicode tilde digits (`~１`/`~₁`/`~①`).
            "\u{FF23}\u{FF2F}\u{FF2D}\u{FF11}",
            "\u{FF23}\u{FF2F}\u{FF2D}\u{FF11}.txt",
            "CON\u{3000}",
            "COM1\u{3002}",
            "COM1\u{FF0E}txt",
            "COM\u{1D7CF}",
            "COM1\u{FF1A}foo",
            "foo~\u{FF11}",
            "foo~\u{2081}",
            "foo~\u{2460}",
            "foo\u{FF5E}12",
        ] {
            assert_eq!(
                validated_import_dest(root, folder),
                None,
                "folder {folder:?} must be rejected"
            );
        }
        // Plain names (including internal dots) stay valid.
        for folder in [
            "foo",
            "my.wallpaper",
            "1234567890",
            "com0",
            "lpt0",
            "LPT\u{2080}", // subscript zero folds to LPT0: not a device
            "console",
            "a~b1",
            "~x",
            // Folded non-devices stay valid: fullwidth COM0 folds to LPT0's
            // sibling COM0 (digit zero is not a device), and a folded
            // tilde whose tail is not all digits is no 8.3 alias.
            "\u{FF23}\u{FF2F}\u{FF2D}\u{FF10}",
            "foo~\u{FF11}a",
        ] {
            assert_eq!(
                validated_import_dest(root, folder),
                Some(root.join(folder)),
                "folder {folder:?} must be accepted"
            );
        }
    }
}
