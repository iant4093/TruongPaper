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
/// Maximum VDF nesting accepted before parsing: the recursive parser has no depth
/// limit of its own, so a deeply nested document could overflow the stack.
const MAX_VDF_DEPTH: usize = 32;

/// Lexical brace-depth scan (string/comment aware); `None` when nesting exceeds the cap.
/// Conservative comment handling: `//` only starts a comment at a token boundary (start
/// of input, after whitespace, or after a structural brace), matching where the VDF
/// parser starts a comment. A `//` inside an unquoted token (e.g. an unquoted path
/// `D://Steam`) is an ordinary character for this scan, so braces later on that token
/// are still counted rather than skipped past the depth cap.
fn vdf_within_depth_limit(vdf_text: &str) -> bool {
    // Token-boundary whitespace mirrors the keyvalues-parser grammar EXACTLY: only
    // ASCII space/tab/CR/LF separate tokens there. Unicode whitespace (e.g. U+00A0)
    // is ordinary token content to the parser, so treating it as a boundary here
    // would mis-detect `//` comments and under-count brace depth.
    let is_ascii_ws = |c: char| matches!(c, ' ' | '\t' | '\r' | '\n');
    let chars: Vec<char> = vdf_text.chars().collect();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut at_token_boundary = true;
    // The parser recognises `#base` only in the preamble before the root pair
    // opens (`depth == 0 && !root_seen`): inside an object it is an ordinary key
    // whose value is an escaped quoted string, not a raw one. `root_seen` latches
    // at the first normal token/`{` so a `#base` after the root pair begins (or
    // after it closes, back at depth 0) is never given raw-string treatment.
    let mut root_seen = false;
    // Trailing-NUL state (mirrors the parser grammar in
    // keyvalues-parser `vdf`: `pair skip optional("\0") skip EOI`): a NUL
    // is a token boundary ONLY for the single trailing NUL after the root
    // pair closes (`depth == 0` after the root `}`), consumed at most
    // once. Everywhere else `\0` is an ordinary `unquoted_char` (part of
    // the current token), so it must NOT create a token boundary — a
    // `//` after an in-token NUL is token text, not a comment.
    let mut root_pair_closed = false;
    let mut trailing_nul_seen = false;
    // Opening quote of a `#base` raw value that turned out unterminated
    // (macro failure): on the backtracked ordinary rescan that quote is an
    // ordinary token char, NOT a string opener, so braces after it count
    // structurally instead of being swallowed as string content.
    let mut failed_base_quote: Option<usize> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
                // A closing quote ENDS the token: a `//` immediately after it
                // (`"key"//comment`) is at a token start for the parser, so the
                // next token boundary is live again right away.
                at_token_boundary = true;
            }
            continue;
        }
        match c {
            c if is_ascii_ws(c) => at_token_boundary = true,
            '\0' if depth == 0 && root_pair_closed && !trailing_nul_seen => {
                // The single trailing NUL after the root pair: a token
                // boundary (the parser's `skip` around it resumes comment
                // recognition after it).
                trailing_nul_seen = true;
                at_token_boundary = true;
            }
            '"' => {
                if depth == 0 {
                    root_seen = true;
                    root_pair_closed = false;
                }
                if failed_base_quote == Some(i - 1) {
                    failed_base_quote = None;
                } else {
                    in_string = true;
                }
                at_token_boundary = false;
            }
            '/' if at_token_boundary && chars.get(i) == Some(&'/') => {
                // Line comment: skip to newline.
                while i < chars.len() {
                    let c2 = chars[i];
                    i += 1;
                    if c2 == '\n' {
                        break;
                    }
                }
                at_token_boundary = true;
            }
            '#' if at_token_boundary
                && depth == 0
                && !root_seen
                && chars.get(i..i + 4) == Some(&['b', 'a', 's', 'e'])
                // Parser predicate, mirrored exactly (keyvalues-parser pest
                // grammar: `match_string("#base")` then `skip` then
                // `quoted_raw_string | unquoted_string`): the directive is
                // `#base` followed by ANY value start `skip`+token accepts —
                // whitespace, a quote, an immediate `//` comment, an
                // immediate BARE value (`#basefoo` is `#base` with bare value
                // `foo...`; `#base/path` likewise), i.e. any next char that
                // can start a skipped-to token. Only `{`/`}`/EOF cannot
                // start the value token (the macro then fails and `#base`
                // is an ordinary key). The old ws/quote/`//`-only gate
                // missed the bare forms: the token latched `root_seen` via
                // the ordinary-char arm and a FOLLOWING valid `#base` was
                // mis-scanned as normal tokens.
                && chars.get(i + 4).is_some_and(|n| !matches!(*n, '{' | '}')) =>
            {
                // `#base` directive: the parser consumes exactly ONE following
                // token (quoted or bare) as its value. Mirror that here: consume
                // only that token (quote/brace tracking inside it stays inert,
                // so an unbalanced quote in the base path cannot flip state),
                // then resume normal scanning — the rest of the line is ordinary
                // VDF tokens again, braces and comments included.
                i += 4;
                let after_base = i;
                // Mirror the parser's `skip` between `#base` and its value exactly:
                // whitespace, then any number of (`//` line comment + whitespace) —
                // the same skip the main scanner applies between tokens.
                loop {
                    while i < chars.len() && is_ascii_ws(chars[i]) {
                        i += 1;
                    }
                    if chars.get(i) == Some(&'/') && chars.get(i + 1) == Some(&'/') {
                        while i < chars.len() {
                            let c2 = chars[i];
                            i += 1;
                            if c2 == '\n' {
                                break;
                            }
                        }
                    } else {
                        break;
                    }
                }
                // Backtrack (pest `base_macro` failure): the directive is
                // `#base` + skip + a quoted/unquoted VALUE. If after the
                // skip there is no value token — EOF, or a structural
                // `{`/`}` (the attached-comment form `#base//…` with no
                // value before EOL/EOF lands here) — the macro fails and
                // the parser treats `#base//…` as an ordinary unquoted KEY
                // with a structural object value. Resume normal token
                // scanning right after `#base` (do NOT swallow the comment
                // as directive skip): the `//…` text scans as ordinary
                // token chars and any following brace counts structurally.
                if !chars.get(i).is_some_and(|n| !matches!(*n, '{' | '}')) {
                    i = after_base;
                    at_token_boundary = false;
                    if depth == 0 {
                        root_seen = true;
                        root_pair_closed = false;
                    }
                } else if chars.get(i) == Some(&'"') {
                    let quote_pos = i;
                    i += 1;
                    // The parser consumes the #base value as a RAW quoted string
                    // (`quoted_raw_string`): it ends at the FIRST next `"`, with no
                    // escape processing — a `\"` inside does NOT extend the token.
                    // (Normal strings above stay escape-aware, matching the parser's
                    // escaped quoted strings; only #base is raw.)
                    let mut closed = false;
                    while i < chars.len() {
                        let c2 = chars[i];
                        i += 1;
                        if c2 == '"' {
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        // Unterminated raw quoted value: `quoted_raw_string`
                        // cannot match, so the whole `base_macro` FAILS and
                        // pest backtracks — `#base` scans as an ordinary
                        // unquoted KEY and everything after it (braces
                        // included) is ordinary token text. Resume normal
                        // scanning right after `#base` instead of swallowing
                        // the rest of the input as directive payload (deep
                        // braces after an unterminated quote must count).
                        i = after_base;
                        failed_base_quote = Some(quote_pos);
                        at_token_boundary = false;
                        if depth == 0 {
                            root_seen = true;
                            root_pair_closed = false;
                        }
                    } else {
                        at_token_boundary = true;
                    }
                } else {
                    while i < chars.len()
                        && !is_ascii_ws(chars[i])
                        && !matches!(chars[i], '"' | '{' | '}')
                    {
                        i += 1;
                    }
                    at_token_boundary = false;
                }
            }
            '{' => {
                root_seen = true;
                root_pair_closed = false;
                depth += 1;
                if depth > MAX_VDF_DEPTH {
                    return false;
                }
                at_token_boundary = true;
            }
            '}' => {
                // The root pair just closed exactly when this `}` brings
                // depth 1 -> 0.
                root_pair_closed = depth == 1;
                depth = depth.saturating_sub(1);
                at_token_boundary = true;
            }
            _ => {
                // Ordinary token char (including in-token `\0`): no token
                // boundary, and any root-close trailing position is over.
                if depth == 0 {
                    root_seen = true;
                    root_pair_closed = false;
                }
                at_token_boundary = false;
            }
        }
    }
    true
}

pub fn parse_library_folders_vdf(vdf_text: &str) -> Vec<PathBuf> {
    if !vdf_within_depth_limit(vdf_text) {
        return Vec::new();
    }
    let Ok(vdf) = keyvalues_parser::parse(vdf_text) else {
        return Vec::new();
    };
    // Belt-and-braces depth guard on the parsed tree itself (iterative walk, no
    // recursion): the lexical pre-scan above mirrors the parser's tokenization,
    // but if the two ever diverge the conversion below must still not be handed
    // an over-deep tree to traverse.
    {
        use keyvalues_parser::Value as KvValue;
        let mut stack: Vec<(&KvValue<'_>, usize)> = vec![(&vdf.value, 0)];
        while let Some((value, depth)) = stack.pop() {
            if depth > MAX_VDF_DEPTH {
                return Vec::new();
            }
            if let KvValue::Obj(obj) = value {
                for (_, values) in obj.iter() {
                    for child in values {
                        stack.push((child, depth + 1));
                    }
                }
            }
        }
    }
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

/// Reads a text file only if its actual contents fit `cap_bytes` (reads at most cap+1
/// bytes, so a file growing between stat and read cannot exceed the cap).
pub(crate) fn read_text_file_capped(path: &Path, cap_bytes: u64) -> Option<String> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).ok()?;
    let mut buf = String::new();
    file.take(cap_bytes.saturating_add(1))
        .read_to_string(&mut buf)
        .ok()?;
    (buf.len() as u64 <= cap_bytes).then_some(buf)
}

/// Like [`read_text_file_capped`], but the path must be a regular file and not a
/// symlink — proved on the OPEN side, not just by a pre-open stat a swap could
/// race past: on Unix the file is opened with `O_NOFOLLOW` (raw flag values;
/// this crate has no `libc` dependency), then fstat-verified regular before any
/// byte is read. Generic fallback: `symlink_metadata` regular-and-not-a-link,
/// then open, then the same fstat check.
pub(crate) fn read_regular_file_capped(path: &Path, cap_bytes: u64) -> Option<String> {
    use std::io::Read as _;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    let file = {
        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Linux O_NOFOLLOW = 0o400000; macOS/BSD use 0x0100.
            let flags = if cfg!(target_os = "linux") {
                0o400_000
            } else {
                0x0100
            };
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(flags)
                .open(path)
                .ok()?
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        )))]
        {
            std::fs::File::open(path).ok()?
        }
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut buf = String::new();
    file.take(cap_bytes.saturating_add(1))
        .read_to_string(&mut buf)
        .ok()?;
    (buf.len() as u64 <= cap_bytes).then_some(buf)
}

pub fn discover_all_steam_libraries() -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut libraries = Vec::new();

    for root in find_default_steam_roots() {
        if seen.insert(library_key(&root)) {
            libraries.push(root.clone());
        }
        let vdf_path = root.join("steamapps").join("libraryfolders.vdf");
        // Bounded read: a planted/huge VDF must not consume unbounded memory per
        // discovery. The cap is enforced on bytes actually read (take), not on a
        // stat taken before the read, which a growing file could race past.
        let vdf_text = read_text_file_capped(&vdf_path, 5 * 1024 * 1024);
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
            // DirEntry::file_type does not follow links: a symlinked item folder would
            // otherwise index content outside the scanned root.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() || !kind.is_dir() {
                continue;
            }
            let dir_path = entry.path();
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
    // Regular non-symlink proof on the open side (O_NOFOLLOW + fstat on Unix),
    // bounded by bytes actually read (cap+1), not a prior stat a growing or
    // swapped file races past.
    let raw_json = read_regular_file_capped(&project_path, 1024 * 1024)?;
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

/// How often the watcher thread retries roots that did not exist (or could not be
/// watched) at spawn, so libraries/content folders created later get watched too.
const WATCH_RETRY_INTERVAL: Duration = Duration::from_secs(15);

/// Keep-alive token for a workshop watcher thread. Dropping it (or calling
/// [`WorkshopWatcherToken::close`]) signals the thread to exit and joins it, so a
/// dropped token never leaks the watcher thread. The thread also exits when the
/// `changed_tx` receiver is gone.
pub struct WorkshopWatcherToken {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WorkshopWatcherToken {
    /// Signals the watcher thread to exit and joins it.
    pub fn close(mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WorkshopWatcherToken {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            if std::thread::current().id() != handle.thread().id() {
                let _ = handle.join();
            }
        }
    }
}

/// Unix identity of a directory (device, inode) for stale-watch detection.
#[cfg(unix)]
fn dir_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// Windows identity of a directory (volume serial, creation filetime) for
/// stale-watch detection — the counterpart of the Unix (dev, ino) pair: a root
/// deleted and recreated at the same path gets a new creation time, so the prune
/// can tell the replacement apart from the directory the watch was attached to.
#[cfg(windows)]
fn dir_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((
        u64::from(meta.volume_serial_number()?),
        meta.creation_time()?,
    ))
}

/// Re-scans roots on every retry tick: newly appeared content dirs (not just roots
/// missing at spawn) get watched too.
fn spawn_workshop_watcher_with_provider<P>(
    roots_provider: P,
    changed_tx: mpsc::UnboundedSender<PathBuf>,
) -> anyhow::Result<WorkshopWatcherToken>
where
    P: Fn() -> Vec<PathBuf> + Send + 'static,
{
    let (raw_tx, raw_rx) = std::sync::mpsc::channel::<PathBuf>();
    // The real watcher lives on the debounce thread: only that thread can call
    // `watch(&mut self)` for the periodic retry, and `RecommendedWatcher` cannot be
    // shared back out. The returned token owns the thread's stop flag + join handle.
    let mut watcher = RecommendedWatcher::new(
        move |res: Result<Event, notify::Error>| {
            match res {
                Ok(event) => {
                    for path in workshop_event_paths(&event) {
                        let _ = raw_tx.send(path);
                    }
                }
                // Notify backend errors (watch limit, backend failure) must not
                // vanish silently: the retry tick below re-adds roots, but the
                // operators need a trace that events may have been missed.
                Err(err) => tracing::warn!("workshop watcher notify error: {err}"),
            }
        },
        Config::default(),
    )?;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_thread = std::sync::Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let mut debouncer = PathDebouncer::default();
        let mut watched: HashSet<PathBuf> = HashSet::new();
        // (dev, ino) per watched root on Unix: a root deleted and recreated at
        // the same path keeps its watch entry but not its identity — the OS
        // watch died with the old directory, so the retry tick must prune and
        // re-add it instead of trusting the stale entry forever.
        #[cfg(any(unix, windows))]
        let mut watched_ids: HashMap<PathBuf, (u64, u64)> = HashMap::new();
        let mut unwatched: Vec<PathBuf> = Vec::new();
        let mut next_retry = Instant::now();
        loop {
            if stop_thread.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            // Watch any root that has appeared since the last attempt, re-scanning
            // the provider so new libraries/content dirs are discovered too.
            if Instant::now() >= next_retry {
                next_retry = Instant::now() + WATCH_RETRY_INTERVAL;
                // Prune stale watches (root gone, or replaced at the same path):
                // unwatch them and queue for re-add below, so a recreated root
                // gets a live watch on this very tick.
                let stale: Vec<PathBuf> = watched
                    .iter()
                    .filter(|dir| {
                        #[cfg(any(unix, windows))]
                        {
                            !dir.is_dir() || dir_identity(dir) != watched_ids.get(*dir).copied()
                        }
                        #[cfg(not(any(unix, windows)))]
                        {
                            !dir.is_dir()
                        }
                    })
                    .cloned()
                    .collect();
                for dir in stale {
                    watched.remove(&dir);
                    #[cfg(any(unix, windows))]
                    watched_ids.remove(&dir);
                    if let Err(err) = watcher.unwatch(&dir) {
                        tracing::warn!("failed to unwatch stale {}: {err}", dir.display());
                    }
                    if !unwatched.contains(&dir) {
                        unwatched.push(dir);
                    }
                }
                for dir in roots_provider() {
                    if !watched.contains(&dir) && !unwatched.contains(&dir) {
                        unwatched.push(dir);
                    }
                }
                let mut still_unwatched = Vec::new();
                for dir in unwatched.drain(..) {
                    if dir.is_dir() {
                        match watcher.watch(&dir, RecursiveMode::Recursive) {
                            Ok(()) => {
                                #[cfg(any(unix, windows))]
                                if let Some(id) = dir_identity(&dir) {
                                    watched_ids.insert(dir.clone(), id);
                                }
                                watched.insert(dir);
                            }
                            Err(err) => {
                                tracing::warn!("failed to watch {}: {err}", dir.display());
                                still_unwatched.push(dir);
                            }
                        }
                    } else {
                        still_unwatched.push(dir);
                    }
                }
                unwatched = still_unwatched;
            }
            let retry_wait = next_retry.saturating_duration_since(Instant::now());
            let wait = debouncer
                .next_deadline()
                .map(|d| d.saturating_duration_since(Instant::now()))
                .map_or(retry_wait, |d| d.min(retry_wait));
            let received = raw_rx.recv_timeout(
                wait.min(Duration::from_secs(1))
                    .max(Duration::from_millis(1)),
            );
            match received {
                Ok(path) => {
                    // Remove-event pruning: an event under a watched root that no
                    // longer exists means that root is gone — unwatch it now
                    // (the retry tick re-adds it if it is recreated) instead of
                    // leaving a dead entry in `watched` forever.
                    let gone: Vec<PathBuf> = watched
                        .iter()
                        .filter(|d| path.starts_with(d) && !d.is_dir())
                        .cloned()
                        .collect();
                    for dir in gone {
                        watched.remove(&dir);
                        #[cfg(any(unix, windows))]
                        watched_ids.remove(&dir);
                        if let Err(err) = watcher.unwatch(&dir) {
                            tracing::warn!("failed to unwatch removed {}: {err}", dir.display());
                        }
                        if !unwatched.contains(&dir) {
                            unwatched.push(dir);
                        }
                    }
                    debouncer.push(path, Instant::now())
                }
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
    Ok(WorkshopWatcherToken {
        stop,
        handle: Some(handle),
    })
}

/// Watches `roots` recursively and sends every changed `project.json` path on
/// `changed_tx`, debounced by path. Roots missing at spawn are retried periodically
/// by the watcher thread (a Steam library created after launch still gets watched).
/// Keep the returned token alive to keep watching; dropping it signals the thread to
/// exit and joins it (dropping `changed_tx`'s receiver also ends the thread).
pub fn spawn_workshop_watcher(
    roots: &[PathBuf],
    changed_tx: mpsc::UnboundedSender<PathBuf>,
) -> anyhow::Result<WorkshopWatcherToken> {
    let roots = roots.to_vec();
    spawn_workshop_watcher_with_provider(move || roots.clone(), changed_tx)
}

/// Watches every local `steamapps/workshop/content/431960` folder. The watcher thread
/// re-scans library discovery on every retry, so libraries/content folders created
/// after launch start being watched too (not just a snapshot of existing dirs).
pub fn spawn_local_workshop_watcher(
    changed_tx: mpsc::UnboundedSender<PathBuf>,
) -> anyhow::Result<WorkshopWatcherToken> {
    spawn_workshop_watcher_with_provider(local_workshop_content_dirs, changed_tx)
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
    fn vdf_prescan_base_consumes_one_token_and_comment_after_quote() {
        // `#base` consumes only its quoted value token: braces later on the SAME
        // line are ordinary tokens again and count toward depth.
        let deep_after_base = format!("\"a\" {{ #base \"x.vdf\" {} }}", "{".repeat(40));
        assert!(!vdf_within_depth_limit(&deep_after_base));
        // …and an unbalanced brace INSIDE the consumed quoted token stays inert.
        let mut inert_inside_base = String::from("\"a\" { #base \"x");
        inert_inside_base.push_str(&"{".repeat(40));
        inert_inside_base.push_str("\" } }");
        assert!(vdf_within_depth_limit(&inert_inside_base));
        // `//` immediately after a closing quote is a comment (token boundary):
        // the braces in it must not count.
        let comment_after_quote = format!("\"a\"//{}\n\"b\" {{ }}", "{".repeat(40));
        assert!(vdf_within_depth_limit(&comment_after_quote));
        // A `//` inside a bare (unquoted) token is NOT a comment: braces after
        // it on the token still count.
        let bare_slashes = format!("\"a\" x//y{}\n", "{".repeat(40));
        assert!(!vdf_within_depth_limit(&bare_slashes));
    }

    #[test]
    fn vdf_prescan_base_comment_no_value_backtracks() {
        // `#base//comment` with NO value token after the comment: the
        // directive macro fails in the parser and the text is an ordinary
        // key token, so structural braces after it count toward depth.
        let deep = format!("#base//comment\n\"root\" {}", "{".repeat(40));
        assert!(!vdf_within_depth_limit(&deep));
        let deep_obj = format!("#base//comment\n{}", "{".repeat(40));
        assert!(!vdf_within_depth_limit(&deep_obj));
        // With a value after the comment the directive consumes exactly
        // that token; braces inside the comment stay inert.
        let with_value = format!("#base // {}\n\"v\" \"root\" {{ }}", "{".repeat(40));
        assert!(vdf_within_depth_limit(&with_value));
        // Attached comment form with a following value token likewise.
        assert!(vdf_within_depth_limit("#base//c\n\"v\" \"root\" { }"));
    }

    #[test]
    fn vdf_prescan_base_unterminated_quote_backtracks() {
        // An unterminated RAW quoted #base value cannot match
        // `quoted_raw_string`, so the macro fails and pest backtracks:
        // `#base` is an ordinary key and the deep braces after the quote
        // are ordinary structural tokens, not directive payload.
        let deep = format!("#base \"unterminated{}", "{".repeat(40));
        assert!(!vdf_within_depth_limit(&deep));
        // Same with skip (comment + whitespace) before the quote.
        let deep2 = format!("#base //note\n\"unterminated{}", "{".repeat(40));
        assert!(!vdf_within_depth_limit(&deep2));
        // A shallow unterminated value stays within the limit (the real
        // parser rejects it later; the depth prescan only bounds nesting).
        assert!(vdf_within_depth_limit("#base \"unterminated"));
        // A TERMINATED raw value still consumes exactly one token: braces
        // inside it stay inert.
        let terminated = format!("#base \"x{}\n\"v\" \"root\" {{ }}", "{".repeat(40));
        assert!(vdf_within_depth_limit(&terminated));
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
