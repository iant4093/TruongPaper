//! Local Steam discovery: `libraryfolders.vdf`, Wallpaper Engine core `assets/`, workshop content
//! scanning for `steamapps/workshop/content/431960`, and a `notify` filesystem watcher.
//!
//! Pure logic ([`parse_library_folders_vdf`], [`scan_workshop_roots`], [`workshop_event_paths`])
//! is separated from environment lookups and the OS watcher so it is testable on any host.

use crate::WALLPAPER_ENGINE_APP_ID;
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredWorkshopWallpaper {
    pub wallpaper_id: String,
    pub workshop_id: String,
    pub title: String,
    pub r#type: String,
    pub preview_path: String,
    pub install_dir: String,
    pub bytes: u64,
    pub audio_reactive: bool,
    pub windows_only: bool,
    pub project_json: serde_json::Value,
}

/// Returns candidate root Steam installation directories on macOS and Windows.
pub fn find_default_steam_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();

    #[cfg(target_os = "macos")]
    if let Ok(home) = std::env::var("HOME") {
        let mac_steam = PathBuf::from(home).join("Library/Application Support/Steam");
        if mac_steam.is_dir() {
            roots.push(mac_steam);
        }
    }

    #[cfg(target_os = "windows")]
    {
        // The Steam client records its install path here, wherever the user put it.
        if let Ok(key) = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
            .open_subkey(r"Software\Valve\Steam")
        {
            if let Ok(path) = key.get_value::<String, _>("SteamPath") {
                let candidate = PathBuf::from(path.replace('/', "\\"));
                if candidate.is_dir() {
                    roots.push(candidate);
                }
            }
        }
        for env_key in ["PROGRAMFILES(X86)", "PROGRAMFILES"] {
            if let Ok(base) = std::env::var(env_key) {
                roots.push(PathBuf::from(base).join("Steam"));
            }
        }
        for drive in ['C', 'D', 'E', 'F'] {
            roots.push(PathBuf::from(format!("{drive}:\\Steam")));
        }
        // One entry per folder, whatever its spelling.
        let mut seen = HashSet::new();
        roots.retain(|r| r.is_dir() && seen.insert(library_key(r)));
    }

    roots
}

/// Parses the text of `steamapps/libraryfolders.vdf` and returns every library root path in
/// numeric key order. Handles the modern format (`"0" { "path" "..." ... }`) and the legacy
/// format (`"1" "D:\\SteamLibrary"`). Invalid input yields an empty list.
pub fn parse_library_folders_vdf(vdf_text: &str) -> Vec<PathBuf> {
    let Ok(vdf) = keyvalues_parser::parse(vdf_text) else {
        return Vec::new();
    };
    let Some(root_obj) = vdf.value.get_obj() else {
        return Vec::new();
    };

    // Only numeric keys are library slots; legacy files also carry keys such as
    // `TimeNextStatsReport` and `ContentStatsID` with string values.
    let mut slots: Vec<(u64, PathBuf)> = Vec::new();
    for (key, values) in root_obj.iter() {
        let Ok(index) = key.parse::<u64>() else {
            continue;
        };
        for val in values {
            let path = if let Some(entry) = val.get_obj() {
                entry
                    .get("path")
                    .and_then(|v| v.first())
                    .and_then(|v| v.get_str())
            } else {
                val.get_str()
            };
            if let Some(path) = path.filter(|p| !p.is_empty()) {
                slots.push((index, PathBuf::from(path)));
            }
        }
    }
    slots.sort_by_key(|(i, _)| *i);
    slots.into_iter().map(|(_, p)| p).collect()
}

/// Discovers all Steam library folders on the machine (default roots + `libraryfolders.vdf`).
/// Key that treats two spellings of one folder as equal: Windows paths ignore case and
/// separators (the registry reports `c:/program files (x86)/steam`, the vdf
/// `C:\Program Files (x86)\Steam`).
pub fn library_key(path: &Path) -> String {
    let s = path.to_string_lossy();
    if cfg!(windows) {
        s.replace('/', "\\").trim_end_matches('\\').to_lowercase()
    } else {
        s.trim_end_matches('/').to_string()
    }
}

pub fn discover_all_steam_libraries() -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut libraries = Vec::new();

    for root in find_default_steam_roots() {
        if seen.insert(library_key(&root)) {
            libraries.push(root.clone());
        }
        let vdf_path = root.join("steamapps").join("libraryfolders.vdf");
        // Bounded read: a planted/huge VDF must not consume unbounded memory per discovery.
        let vdf_text = std::fs::metadata(&vdf_path)
            .ok()
            .filter(|m| m.is_file() && m.len() <= 5 * 1024 * 1024)
            .and_then(|_| std::fs::read_to_string(&vdf_path).ok());
        if let Some(vdf_text) = vdf_text {
            for lib_path in parse_library_folders_vdf(&vdf_text) {
                if lib_path.is_dir() && seen.insert(library_key(&lib_path)) {
                    libraries.push(lib_path);
                }
            }
        }
    }
    libraries
}

/// `<library>/steamapps/workshop/content/431960`
pub fn workshop_content_dir(library: &Path) -> PathBuf {
    library
        .join("steamapps")
        .join("workshop")
        .join("content")
        .join(WALLPAPER_ENGINE_APP_ID.to_string())
}

/// `<library>/steamapps/common/wallpaper_engine/assets` if it holds a `shaders/` dir.
pub fn we_core_assets_in_library(library: &Path) -> Option<PathBuf> {
    let candidate = library
        .join("steamapps")
        .join("common")
        .join("wallpaper_engine")
        .join("assets");
    candidate.join("shaders").is_dir().then_some(candidate)
}

/// Checks if a local Wallpaper Engine installation exists and returns its `<we_dir>/assets` path.
pub fn find_local_we_core_assets_dir() -> Option<PathBuf> {
    discover_all_steam_libraries()
        .iter()
        .find_map(|lib| we_core_assets_in_library(lib))
}

/// Existing `431960` content directories across all Steam libraries.
pub fn local_workshop_content_dirs() -> Vec<PathBuf> {
    discover_all_steam_libraries()
        .iter()
        .map(|lib| workshop_content_dir(lib))
        .filter(|d| d.is_dir())
        .collect()
}

/// Scans `<app_data_dir>/wallpapers/workshop/*` plus every local Steam `431960` content folder.
pub fn scan_workshop_directories(app_workshop_dir: &Path) -> Vec<DiscoveredWorkshopWallpaper> {
    let mut roots = Vec::new();
    if app_workshop_dir.is_dir() {
        roots.push(app_workshop_dir.to_path_buf());
    }
    roots.extend(local_workshop_content_dirs());
    scan_workshop_roots(&roots)
}

/// Parses each `<root>/<id>/project.json`. Later roots override earlier ones for the same ID.
pub fn scan_workshop_roots(roots: &[PathBuf]) -> Vec<DiscoveredWorkshopWallpaper> {
    let mut by_workshop_id: HashMap<String, DiscoveredWorkshopWallpaper> = HashMap::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir_path = entry.path();
            if !dir_path.is_dir() {
                continue;
            }
            let folder_name = entry.file_name().to_string_lossy().into_owned();
            if let Some(found) = read_item_dir(&dir_path, &folder_name) {
                by_workshop_id.insert(folder_name, found);
            }
        }
    }

    by_workshop_id.into_values().collect()
}

/// Reads `<dir>/project.json` into a discovered wallpaper whose id is `workshop:<folder_name>`.
pub fn read_item_dir(dir_path: &Path, folder_name: &str) -> Option<DiscoveredWorkshopWallpaper> {
    let project_path = dir_path.join("project.json");
    let meta = std::fs::metadata(&project_path).ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let Ok(raw_json) = std::fs::read_to_string(&project_path) else {
        return None;
    };
    // Workshop files may start with a UTF-8 BOM.
    let Ok(project_json) =
        serde_json::from_str::<serde_json::Value>(raw_json.trim_start_matches('\u{feff}'))
    else {
        return None;
    };
    if !project_json.is_object() {
        return None;
    }

    let title = project_json
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or(folder_name)
        .to_string();
    let raw_type = project_json
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("scene")
        .to_ascii_lowercase();
    // Unknown types are normalized to "scene" at scan time (the frontend type union is
    // closed; an arbitrary string breaks its label/search records).
    let raw_type = match raw_type.as_str() {
        "scene" | "video" | "web" | "application" => raw_type,
        _ => "scene".to_string(),
    };
    // `preview` comes from downloaded content, so keep it inside the item folder.
    let preview_rel = project_json
        .get("preview")
        .and_then(|v| v.as_str())
        .filter(|p| {
            let path = Path::new(p);
            !p.is_empty()
                && path
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
        })
        .unwrap_or("preview.jpg");
    let audio_reactive = project_json
        .pointer("/general/supportsaudioprocessing")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let bytes = compute_dir_size(dir_path);
    let windows_only = raw_type == "application";
    // Canonical containment for an existing preview file (a symlinked component must not be
    // able to point the preview outside the item folder); a missing preview keeps the
    // lexical path, which the display layer already tolerates.
    let preview_candidate = dir_path.join(preview_rel);
    let preview_path = match preview_candidate.canonicalize() {
        Ok(real) => match dir_path.canonicalize() {
            Ok(real_dir) if real.starts_with(&real_dir) => real.to_string_lossy().into_owned(),
            _ => dir_path.join("preview.jpg").to_string_lossy().into_owned(),
        },
        Err(_) => preview_candidate.to_string_lossy().into_owned(),
    };

    Some(DiscoveredWorkshopWallpaper {
        wallpaper_id: format!("workshop:{folder_name}"),
        workshop_id: folder_name.to_string(),
        title,
        r#type: raw_type,
        preview_path,
        install_dir: dir_path.to_string_lossy().into_owned(),
        bytes,
        audio_reactive,
        windows_only,
        project_json,
    })
}

fn compute_dir_size(dir: &Path) -> u64 {
    // Symlink-safe bounded walk (like every other walker in this codebase): decide via
    // DirEntry::file_type (never follows links), skip links, cap entries and depth so a
    // cyclic link or huge outside tree cannot hang the scan.
    fn walk(dir: &Path, depth: usize, seen: &mut usize) -> u64 {
        if depth > 32 {
            return 0;
        }
        let mut total = 0u64;
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        for e in entries.flatten() {
            *seen += 1;
            if *seen > 20_000 {
                return total;
            }
            let Ok(kind) = e.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_file() {
                if let Ok(meta) = e.metadata() {
                    total = total.saturating_add(meta.len());
                }
            } else if kind.is_dir() {
                total = total.saturating_add(walk(&e.path(), depth + 1, seen));
            }
        }
        total
    }
    walk(dir, 0, &mut 0)
}

/// Returns the `project.json` paths affected by a filesystem event (create, modify, remove).
pub fn workshop_event_paths(event: &Event) -> Vec<PathBuf> {
    if matches!(event.kind, EventKind::Access(_)) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for p in &event.paths {
        if p.file_name().and_then(|n| n.to_str()) == Some("project.json") {
            out.push(p.clone());
        } else if p.extension().is_none() {
            // A directory event (item folder renamed/removed/created) carries the folder
            // path, not its child: expand to the folder's project.json candidate (the
            // caller re-syncs whether or not it still exists).
            out.push(p.join("project.json"));
        }
    }
    out
}

/// Quiet period after the last event on a path before it is reported.
pub const WATCH_DEBOUNCE: Duration = Duration::from_millis(500);

/// Collapses bursts of events per path into one report after [`WATCH_DEBOUNCE`] of quiet.
#[derive(Debug, Default)]
pub struct PathDebouncer {
    pending: HashMap<PathBuf, Instant>,
}

impl PathDebouncer {
    pub fn push(&mut self, path: PathBuf, now: Instant) {
        self.pending.insert(path, now + WATCH_DEBOUNCE);
    }

    /// Removes and returns every path whose quiet period has elapsed.
    pub fn take_due(&mut self, now: Instant) -> Vec<PathBuf> {
        let due: Vec<PathBuf> = self
            .pending
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(path, _)| path.clone())
            .collect();
        for path in &due {
            self.pending.remove(path);
        }
        due
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().min().copied()
    }
}

/// Watches `roots` recursively (missing directories are skipped) and sends every changed
/// `project.json` path on `changed_tx`, debounced by path. Keep the returned watcher alive to
/// keep watching.
pub fn spawn_workshop_watcher(
    roots: &[PathBuf],
    changed_tx: mpsc::UnboundedSender<PathBuf>,
) -> anyhow::Result<RecommendedWatcher> {
    let (raw_tx, raw_rx) = std::sync::mpsc::channel::<PathBuf>();
    std::thread::spawn(move || {
        let mut debouncer = PathDebouncer::default();
        loop {
            let wait = debouncer
                .next_deadline()
                .map(|d| d.saturating_duration_since(Instant::now()));
            let received = match wait {
                Some(wait) => raw_rx.recv_timeout(wait),
                None => raw_rx
                    .recv()
                    .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
            };
            match received {
                Ok(path) => debouncer.push(path, Instant::now()),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
            for path in debouncer.take_due(Instant::now()) {
                if changed_tx.send(path).is_err() {
                    return;
                }
            }
        }
    });
    let mut watcher = RecommendedWatcher::new(
        move |res: Result<Event, notify::Error>| {
            if let Ok(event) = res {
                for path in workshop_event_paths(&event) {
                    let _ = raw_tx.send(path);
                }
            }
        },
        Config::default(),
    )?;

    for dir in roots.iter().filter(|d| d.is_dir()) {
        if let Err(err) = watcher.watch(dir, RecursiveMode::Recursive) {
            tracing::warn!("failed to watch {}: {err}", dir.display());
        }
    }
    Ok(watcher)
}

/// Watches every local `steamapps/workshop/content/431960` folder.
pub fn spawn_local_workshop_watcher(
    changed_tx: mpsc::UnboundedSender<PathBuf>,
) -> anyhow::Result<RecommendedWatcher> {
    spawn_workshop_watcher(&local_workshop_content_dirs(), changed_tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, CreateKind, ModifyKind};

    const MODERN_VDF: &str = r#"
"libraryfolders"
{
	"0"
	{
		"path"		"/Users/ian/Library/Application Support/Steam"
		"label"		""
		"apps"
		{
			"431960"		"123456"
		}
	}
	"1"
	{
		"path"		"D:\\SteamLibrary"
		"label"		""
	}
}
"#;

    const LEGACY_VDF: &str = r#"
"LibraryFolders"
{
	"TimeNextStatsReport"		"1700000000"
	"ContentStatsID"		"-123456789"
	"1"		"E:\\Games\\Steam"
}
"#;

    #[test]
    fn parses_modern_libraryfolders() {
        let libs = parse_library_folders_vdf(MODERN_VDF);
        assert_eq!(
            libs,
            vec![
                PathBuf::from("/Users/ian/Library/Application Support/Steam"),
                PathBuf::from(r"D:\SteamLibrary"),
            ]
        );
    }

    #[test]
    fn parses_legacy_libraryfolders_and_skips_non_slot_keys() {
        assert_eq!(
            parse_library_folders_vdf(LEGACY_VDF),
            vec![PathBuf::from(r"E:\Games\Steam")]
        );
    }

    #[test]
    fn orders_libraries_numerically() {
        let vdf =
            r#""libraryfolders" { "10" { "path" "/c" } "2" { "path" "/b" } "0" { "path" "/a" } }"#;
        assert_eq!(
            parse_library_folders_vdf(vdf),
            vec![
                PathBuf::from("/a"),
                PathBuf::from("/b"),
                PathBuf::from("/c")
            ]
        );
    }

    #[test]
    fn invalid_vdf_yields_empty() {
        assert!(parse_library_folders_vdf("").is_empty());
        assert!(parse_library_folders_vdf("not { vdf").is_empty());
    }

    #[test]
    fn workshop_content_dir_layout() {
        assert_eq!(
            workshop_content_dir(Path::new("/lib")),
            PathBuf::from("/lib/steamapps/workshop/content/431960")
        );
    }

    #[test]
    fn event_filter_keeps_only_project_json_changes() {
        let ev = Event::new(EventKind::Create(CreateKind::File))
            .add_path(PathBuf::from("/w/123456/project.json"))
            .add_path(PathBuf::from("/w/123456/scene.pkg"));
        assert_eq!(
            workshop_event_paths(&ev),
            vec![PathBuf::from("/w/123456/project.json")]
        );

        let modify = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(PathBuf::from("/w/1/project.json"));
        assert_eq!(workshop_event_paths(&modify).len(), 1);

        let access = Event::new(EventKind::Access(AccessKind::Any))
            .add_path(PathBuf::from("/w/1/project.json"));
        assert!(workshop_event_paths(&access).is_empty());
    }

    #[test]
    fn debouncer_collapses_bursts_per_path() {
        let t0 = Instant::now();
        let mut d = PathDebouncer::default();
        d.push(PathBuf::from("/a/project.json"), t0);
        d.push(PathBuf::from("/b/project.json"), t0);
        d.push(
            PathBuf::from("/a/project.json"),
            t0 + Duration::from_millis(300),
        );
        assert!(d.take_due(t0 + Duration::from_millis(400)).is_empty());
        let due = d.take_due(t0 + Duration::from_millis(550));
        assert_eq!(due, vec![PathBuf::from("/b/project.json")]);
        assert_eq!(
            d.take_due(t0 + Duration::from_millis(900)),
            vec![PathBuf::from("/a/project.json")]
        );
        assert!(d.next_deadline().is_none());
    }

    #[test]
    fn scan_roots_reads_project_json() {
        let root =
            std::env::temp_dir().join(format!("truongpaper-steam-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let item = root.join("2841928371");
        std::fs::create_dir_all(&item).unwrap();
        std::fs::write(
            item.join("project.json"),
            "\u{feff}{\"title\":\"Neon\",\"type\":\"Scene\",\"preview\":\"p.png\",\"general\":{\"supportsaudioprocessing\":true}}",
        )
        .unwrap();
        std::fs::write(item.join("scene.pkg"), [0u8; 10]).unwrap();
        std::fs::create_dir_all(root.join("999999")).unwrap(); // no project.json

        let found = scan_workshop_roots(std::slice::from_ref(&root));
        assert_eq!(found.len(), 1);
        let w = &found[0];
        assert_eq!(w.wallpaper_id, "workshop:2841928371");
        assert_eq!(w.title, "Neon");
        assert_eq!(w.r#type, "scene");
        assert!(w.audio_reactive);
        assert!(!w.windows_only);
        assert!(w.bytes >= 10);
        assert!(w.preview_path.ends_with("p.png"));

        // A preview path that leaves the item folder falls back to the default.
        std::fs::write(
            item.join("project.json"),
            "{\"title\":\"Neon\",\"preview\":\"../../secret.png\"}",
        )
        .unwrap();
        let found = scan_workshop_roots(std::slice::from_ref(&root));
        assert!(Path::new(&found[0].preview_path).ends_with("2841928371/preview.jpg"));
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod library_key_tests {
    use super::library_key;
    use std::path::Path;

    #[test]
    fn one_folder_spelled_two_ways_has_one_key() {
        let a = library_key(Path::new(r"C:\Program Files (x86)\Steam"));
        let b = library_key(Path::new("c:/program files (x86)/steam/"));
        if cfg!(windows) {
            assert_eq!(a, b);
        } else {
            assert_ne!(a, b);
        }
        assert_ne!(a, library_key(Path::new(r"I:\SteamLibrary")));
    }
}
