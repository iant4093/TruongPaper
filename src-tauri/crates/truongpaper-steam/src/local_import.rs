//! Imports a local Wallpaper Engine item folder or a video file into the app's `local` root.
//!
//! The source is always copied (never moved or linked). Symlinks anywhere in the source are
//! rejected, and the copy is limited to [`MAX_IMPORT_BYTES`].

use crate::local_sync::{read_item_dir, DiscoveredWorkshopWallpaper};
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

/// FNV-1a, enough to make slugs of different sources distinct yet stable across runs.
fn fnv1a(text: &str) -> u32 {
    text.bytes().fold(0x811c_9dc5u32, |hash, b| {
        (hash ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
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
        "{}-{:08x}",
        slugify(name),
        fnv1a(&canonical_source.to_string_lossy())
    )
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

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_symlink() {
            bail!("The folder contains a symbolic link, which cannot be imported.");
        } else if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Replaces `<local_root>/<folder>` with the staged copy. An earlier import is moved aside
/// first and deleted only after the new copy is in place: deleting it in place could stop half
/// way (a file still in use on screen on Windows) and leave a broken wallpaper.
fn install<T>(
    staging: &Path,
    local_root: &Path,
    folder: &str,
    register: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let dest = local_root.join(folder);
    let previous = if dest.exists() {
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
        if let Some(aside) = &previous {
            let _ = fs::rename(aside, &dest);
        }
        return Err(err).context("Could not finish the import");
    }
    // Do not discard the working copy until SQLite has accepted the new one.
    let result = match register() {
        Ok(result) => result,
        Err(error) => {
            fs::rename(&dest, staging).context("Could not undo the failed import")?;
            if let Some(aside) = previous {
                fs::rename(aside, dest).context("Could not restore the previous import")?;
            }
            return Err(error);
        }
    };
    if let Some(aside) = previous {
        let _ = fs::remove_dir_all(aside);
    }
    Ok(result)
}

/// Cleans what an import stopped by a quit or crash left in `local_root`: `.import-*` staging
/// folders are deleted, and a `.<folder>.previous` copy is put back when `<folder>` is missing
/// (stopped mid-swap) or deleted otherwise. Call only when no import is running.
pub fn recover_leftovers(local_root: &Path) {
    let Ok(entries) = fs::read_dir(local_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if name.starts_with(".import-") {
            let _ = fs::remove_dir_all(entry.path());
        } else if let Some(folder) = name
            .strip_prefix('.')
            .and_then(|n| n.strip_suffix(".previous"))
            .filter(|f| !f.is_empty())
        {
            let dest = local_root.join(folder);
            if dest.exists() {
                let _ = fs::remove_dir_all(entry.path());
            } else {
                let _ = fs::rename(entry.path(), &dest);
            }
        }
    }
}

fn finish(dest: &Path, folder: &str) -> Result<DiscoveredWorkshopWallpaper> {
    let mut found =
        read_item_dir(dest, folder).context("The imported folder has no readable project.json")?;
    found.wallpaper_id = format!("{LOCAL_ID_PREFIX}{folder}");
    Ok(found)
}

/// Validate the staged copy while its predecessor is still intact. Loose
/// files and packaged scenes must resolve the same way as during playback.
pub fn validate_entry(dir: &Path, item: &DiscoveredWorkshopWallpaper) -> Result<()> {
    let kind = item.r#type.as_str();
    ensure!(
        matches!(kind, "scene" | "video" | "web" | "application"),
        "Unsupported wallpaper type '{kind}'. Choose a Scene, Video, Web, or Application project."
    );
    let entry = item.project_json["file"]
        .as_str()
        .unwrap_or_default()
        .trim();
    let entry = if kind == "scene" && entry.is_empty() {
        "scene.json"
    } else {
        entry
    };
    ensure!(
        !entry.is_empty(),
        "The wallpaper project does not specify its main file."
    );
    let rel = truongpaper_we_formats::WeVirtualFileSystem::sanitize_virtual_path(entry)?;
    let loose = dir.join(&rel);
    if loose.metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Ok(());
    }
    if kind != "application" {
        for package in ["scene.pkg", "gifscene.pkg"] {
            if let Ok(pkg) = truongpaper_we_formats::MappedPkg::open(&dir.join(package)) {
                if pkg.read_entry(&rel).is_some_and(|bytes| !bytes.is_empty()) {
                    return Ok(());
                }
            }
        }
    }
    bail!("The wallpaper's main file '{entry}' is missing or empty.")
}

/// A validated copy ready to publish. Large copies and validation can finish
/// before the caller acquires the same per-item lock used by removal and Apply.
pub struct StagedImport {
    staging: tempfile::TempDir,
    root: PathBuf,
    folder: String,
    item: DiscoveredWorkshopWallpaper,
}

impl StagedImport {
    pub fn wallpaper_id(&self) -> &str {
        &self.item.wallpaper_id
    }

    pub fn install_and_register<T>(
        self,
        register: impl FnOnce(DiscoveredWorkshopWallpaper) -> Result<T>,
    ) -> Result<T> {
        install(
            &self.staging.path().join("item"),
            &self.root,
            &self.folder,
            || register(self.item),
        )
    }
}

/// Copies a Wallpaper Engine item folder or a video file into `<local_root>/<slug>-<hash>`.
pub fn import_local(source: &Path, local_root: &Path) -> Result<DiscoveredWorkshopWallpaper> {
    stage_local(source, local_root)?.install_and_register(Ok)
}

pub fn stage_local(source: &Path, local_root: &Path) -> Result<StagedImport> {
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
    let folder = folder_name_for(&name, &canonical);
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
        let raw = fs::read_to_string(&project).context("project.json is not readable text.")?;
        serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
            .context("project.json is not valid JSON.")?;
        measure(&canonical, 0, &mut 0)?;
        copy_tree(&canonical, &staged)?;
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
        fs::copy(&canonical, staged.join(&file_name))?;
        let project = serde_json::json!({ "type": "video", "file": file_name, "title": name });
        fs::write(
            staged.join("project.json"),
            serde_json::to_vec_pretty(&project)?,
        )?;
    } else {
        bail!("Choose a folder or a video file.");
    }

    let mut item = finish(&staged, &folder)?;
    validate_entry(&staged, &item)?;
    let preview = Path::new(&item.preview_path).strip_prefix(&staged)?;
    let dest = root.join(&folder);
    item.install_dir = dest.to_string_lossy().into_owned();
    item.preview_path = dest.join(preview).to_string_lossy().into_owned();
    Ok(StagedImport {
        staging,
        root,
        folder,
        item,
    })
}

/// Lists the imported items under `local_root` (ids `local:<folder>`).
pub fn scan_local_root(local_root: &Path) -> Vec<DiscoveredWorkshopWallpaper> {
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
        fs::write(src.join("scene.json"), b"{}").unwrap();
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
    fn registration_failure_keeps_the_working_files() {
        let temp = tempfile::tempdir().unwrap();
        let video = temp.path().join("Orbit.mp4");
        let root = temp.path().join("local");
        fs::write(&video, b"working copy").unwrap();
        let first = import_local(&video, &root).unwrap();
        let installed = Path::new(&first.install_dir).join("orbit.mp4");
        fs::write(&video, b"edited video").unwrap();
        let staged = stage_local(&video, &root).unwrap();
        assert_eq!(staged.wallpaper_id(), first.wallpaper_id);
        assert_eq!(fs::read(&installed).unwrap(), b"working copy");
        let failed: Result<()> = staged.install_and_register(|_| {
            assert_eq!(fs::read(&installed).unwrap(), b"edited video");
            bail!("simulated database failure")
        });
        assert!(failed.is_err());
        assert_eq!(fs::read(&installed).unwrap(), b"working copy");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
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
        fs::write(src.join("scene.json"), b"{}").unwrap();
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
    fn invalid_reimport_leaves_the_working_copy_intact() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("source");
        let root = temp.path().join("local");
        fs::create_dir_all(src.join("clips")).unwrap();
        let manifest = r#"{"type":"Video","file":"clips\\first.mp4","preview":"thumb.jpg"}"#;
        fs::write(src.join("project.json"), manifest).unwrap();
        fs::write(src.join("clips/first.mp4"), b"video").unwrap();
        let saved = import_local(&src, &root).unwrap();
        let dir = Path::new(&saved.install_dir);
        assert_eq!(Path::new(&saved.preview_path), dir.join("thumb.jpg"));
        for invalid in [
            "invalid json",
            r#"{"type":"video"}"#,
            r#"{"type":"web","file":"missing.html"}"#,
            r#"{"type":"application","file":"lost.exe"}"#,
            r#"{"type":"scene"}"#,
            r#"{"type":"Preset","file":"clips/first.mp4"}"#,
        ] {
            fs::write(src.join("project.json"), invalid).unwrap();
            assert!(import_local(&src, &root).is_err(), "{invalid}");
            assert_eq!(
                fs::read_to_string(dir.join("project.json")).unwrap(),
                manifest
            );
            assert_eq!(fs::read(dir.join("clips/first.mp4")).unwrap(), b"video");
            assert_eq!(scan_local_root(&root).len(), 1);
        }
    }

    #[test]
    fn recognizes_an_entry_inside_a_package() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("scene");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("project.json"), r#"{"type":"scene"}"#).unwrap();
        let mut pkg = 8_i32.to_le_bytes().to_vec();
        pkg.extend(b"PKGV0019");
        pkg.extend(1_i32.to_le_bytes());
        pkg.extend(10_i32.to_le_bytes());
        pkg.extend(b"SCENE.JSON");
        pkg.extend(0_i32.to_le_bytes());
        pkg.extend(2_i32.to_le_bytes());
        pkg.extend(b"{}");
        fs::write(src.join("scene.pkg"), pkg).unwrap();
        let root = temp.path().join("local");
        let saved = import_local(&src, &root).unwrap();
        fs::write(
            src.join("project.json"),
            r#"{"type":"scene","file":"absent.json"}"#,
        )
        .unwrap();
        assert!(import_local(&src, &root).is_err());
        assert_eq!(scan_local_root(&root)[0].wallpaper_id, saved.wallpaper_id);
    }

    #[test]
    fn imports_a_video_with_generated_project() {
        let base = tmp("video");
        let video = base.join("Clip One.MP4");
        fs::write(&video, [0u8; 16]).unwrap();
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

    #[test]
    fn interrupted_imports_are_cleaned_up() {
        let root = tmp("leftovers");
        for d in [
            ".import-abc/item",
            "kept",
            ".kept.previous",
            ".lost.previous",
        ] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        recover_leftovers(&root);
        assert!(!root.join(".import-abc").exists());
        assert!(root.join("kept").is_dir() && !root.join(".kept.previous").exists());
        assert!(
            root.join("lost").is_dir(),
            "a copy moved aside mid-swap comes back"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
