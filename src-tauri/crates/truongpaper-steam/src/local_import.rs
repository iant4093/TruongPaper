//! Imports a local Wallpaper Engine item folder or a video file into the app's `local` root.
//!
//! The source is always copied (never moved or linked). Symlinks anywhere in the source are
//! rejected, and the copy is limited to [`MAX_IMPORT_BYTES`].

use crate::local_sync::{read_item_dir, read_text_file_capped, DiscoveredWorkshopWallpaper};
use anyhow::{bail, ensure, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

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
fn import_hash128(canonical_source: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(canonical_source.as_bytes());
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
    format!(
        "{}-{}",
        slugify(name),
        import_hash128(&canonical_source.to_string_lossy())
    )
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

fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Walks `dir`, rejecting symlinks and enforcing the size/entry limits. Returns total bytes.
fn measure(dir: &Path, depth: usize, entries: &mut usize) -> Result<u64> {
    ensure!(depth <= MAX_DEPTH, "That folder is nested too deeply.");
    let mut total = 0u64;
    for entry in fs::read_dir(dir).with_context(|| format!("Cannot read {}", dir.display()))? {
        let entry = entry?;
        *entries += 1;
        ensure!(*entries <= MAX_ENTRIES, "That folder has too many files.");
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            bail!("The folder contains a symbolic link, which cannot be imported.");
        }
        if kind.is_dir() {
            total += measure(&entry.path(), depth + 1, entries)?;
        } else if kind.is_file() {
            total += entry.metadata()?.len();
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
fn copy_file_counted(from: &Path, to: &Path, total: &mut u64) -> Result<()> {
    use std::io::{Read, Write};
    let mut src = fs::File::open(from)?;
    let mut dst = fs::File::create(to)?;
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
) -> Result<()> {
    // Mirror `measure`'s depth bound: the copy must not wander deeper than the
    // measured tree was allowed to be (a source swapped between measure and
    // copy could otherwise recurse unboundedly).
    ensure!(depth <= MAX_DEPTH, "That folder is nested too deeply.");
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        *entries += 1;
        ensure!(*entries <= MAX_ENTRIES, "That folder has too many files.");
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_symlink() {
            bail!("The folder contains a symbolic link, which cannot be imported.");
        } else if kind.is_dir() {
            copy_tree(&entry.path(), &target, total, entries, depth + 1)?;
        } else if kind.is_file() {
            // Bytes are counted during the copy (not the earlier measure): a file
            // swapped or grown between measure and copy aborts mid-copy over the cap.
            copy_file_counted(&entry.path(), &target, total)?;
        }
    }
    Ok(())
}

/// Replaces `<local_root>/<folder>` with the staged copy. An earlier import is moved aside
/// first and deleted only after the new copy is in place: deleting it in place could stop half
/// way (a file still in use on screen on Windows) and leave a broken wallpaper.
fn install(staging: &Path, local_root: &Path, folder: &str) -> Result<PathBuf> {
    let dest = local_root.join(folder);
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
    let previous = if dest.exists() {
        fs::write(&marker, b"installing").context(
            "Could not mark the import in progress; the previous copy was left untouched",
        )?;
        marker_written = true;
        let aside = local_root.join(format!(".{folder}.previous"));
        let _ = fs::remove_dir_all(&aside);
        fs::rename(&dest, &aside).context(
            "Could not replace the earlier import. If it is on screen, switch to another wallpaper and import again",
        )?;
        Some(aside)
    } else {
        None
    };
    if let Err(err) = fs::rename(staging, &dest) {
        // Restore the previous copy; only clear the crash marker when the
        // restore actually succeeded (or there was nothing to restore). On
        // restore failure the marker + `.previous` stay so the next
        // `scan_local_root` retries instead of discarding the only copy.
        let restored = match &previous {
            Some(aside) => match fs::rename(aside, &dest) {
                Ok(()) => true,
                Err(restore_err) => {
                    tracing::warn!(
                        "import failed and restoring the previous copy {} also failed: {restore_err}",
                        aside.display()
                    );
                    false
                }
            },
            None => true,
        };
        // Only OUR marker (written and checked above) may be cleared, and only
        // after a successful restore: a pre-existing marker from an earlier
        // interrupted install is crash evidence and stays for the next scan.
        if restored && marker_written {
            let _ = fs::remove_file(&marker);
        }
        return Err(err).context("Could not finish the import");
    }
    // New copy in place: the install is no longer "in progress".
    if marker_written {
        let _ = fs::remove_file(&marker);
    }
    if let Some(aside) = previous {
        // The new copy is in place; a failed cleanup leaves a hidden `.previous` folder
        // that the next scan retries (and restores from if the destination ever vanishes).
        if let Err(err) = fs::remove_dir_all(&aside) {
            tracing::warn!(
                "import installed but removing the previous copy {} failed: {err}",
                aside.display()
            );
        }
    }
    Ok(dest)
}

/// Container-header sniff for a video payload: ISO-BMFF box type at bytes 4..8
/// (`ftyp`/`moov`/`free`/`skip`/`mdat`/`wide`) or EBML magic (WebM/Matroska). A
/// known extension pins the expected family; an unknown or missing extension must
/// still match one of the two families — a video-typed payload with no recognisable
/// container header is rejected regardless of how it is named.
fn video_header_matches(path: &Path, ext: &str) -> Result<bool> {
    use std::io::Read as _;
    let mut head = [0u8; 12];
    let mut f = fs::File::open(path)?;
    let n = f.read(&mut head)?;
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
    let kind = project
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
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
        copy_tree(&canonical, &staged, &mut 0, &mut 0, 0)?;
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
        copy_file_counted(&canonical, &staged.join(&file_name), &mut 0)?;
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
    let dest = install(&staged, &root, &folder)?;
    finish(&dest, &folder)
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
        // measurement is incomplete and the folder is kept.
        if depth > MAX_DEPTH {
            return false;
        }
        *seen += 1;
        if *seen > MAX_SWEEP_VISITS {
            return false;
        }
        if let Ok(modified) = dir.metadata().and_then(|m| m.modified()) {
            if newest.is_none_or(|n| modified > n) {
                *newest = Some(modified);
            }
            if modified > fresh_after {
                return false;
            }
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
            let Ok(kind) = entry.file_type() else {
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
            } else if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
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
        // inside the local root).
        if entry.file_type().is_ok_and(|t| t.is_symlink()) {
            continue;
        }
        let now = std::time::SystemTime::now();
        let fresh_after = now - STALE_AFTER;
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
    // resurrected. A present destination always wins: finish removing the aside folder.
    if let Ok(entries) = fs::read_dir(local_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(folder) = name
                .strip_prefix('.')
                .and_then(|n| n.strip_suffix(".previous"))
            else {
                continue;
            };
            let aside = entry.path();
            let dest = local_root.join(folder);
            let marker = local_root.join(format!(".{folder}.installing"));
            let mut keep_marker = false;
            if dest.exists() {
                if let Err(err) = fs::remove_dir_all(&aside) {
                    tracing::warn!(
                        "could not remove stranded previous import {}: {err}",
                        aside.display()
                    );
                }
            } else if marker.exists() {
                if let Err(err) = fs::rename(&aside, &dest) {
                    // Restore failed: keep the `.installing` marker (and the aside copy)
                    // so the next scan retries the restore instead of discarding the
                    // only surviving copy as an unmarked stranded folder.
                    tracing::warn!(
                        "could not restore stranded previous import {}: {err}",
                        aside.display()
                    );
                    keep_marker = true;
                }
            } else if let Err(err) = fs::remove_dir_all(&aside) {
                tracing::warn!(
                    "could not discard unmarked previous import {}: {err}",
                    aside.display()
                );
            }
            if !keep_marker {
                let _ = fs::remove_file(&marker);
            }
        }
        // Clear orphaned markers whose install finished without leaving a `.previous`.
        for entry in fs::read_dir(local_root).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(folder) = name
                .strip_prefix('.')
                .and_then(|n| n.strip_suffix(".installing"))
            {
                if local_root.join(folder).exists() {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
    let Ok(entries) = fs::read_dir(local_root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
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
}
