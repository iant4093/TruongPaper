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

/// Registry `SteamPath` value as an absolute Windows root, or `None` when
/// the value is not fully absolute. The registry value must never be
/// adopted relative to the process CWD: `.`, `Steam`, `..\Steam`, and a
/// drive-relative `C:Steam` (a drive letter with no root separator, which
/// resolves against that drive's current directory) are all rejected —
/// only a drive-rooted path (`C:\Steam`, forward slashes normalized) or a
/// UNC path (`\\server\share\Steam`) qualifies. Pure string logic (compiled
/// on every platform) so the acceptance rules are testable off-Windows.
#[allow(dead_code)]
fn steam_registry_root(path: &str) -> Option<PathBuf> {
    let normalized = path.replace('/', "\\");
    let bytes = normalized.as_bytes();
    let drive_rooted =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
    let unc = bytes.len() >= 3
        && bytes[0] == b'\\'
        && bytes[1] == b'\\'
        && bytes[2] != b'\\'
        && normalized[2..].contains('\\');
    (drive_rooted || unc).then(|| PathBuf::from(normalized))
}

/// Returns candidate root Steam installation directories on macOS and Windows.
pub fn find_default_steam_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();

    // Round-47 slice-85: share account_store's home resolution
    // instead of `env::var("HOME")`: var_os keeps a non-UTF8 HOME's
    // bytes, an empty HOME falls through to the passwd (euid
    // getpwuid_r union on macOS, then /etc/passwd, then conventional
    // /Users/<USER>) candidates, and a relative HOME fails closed
    // with no candidates (a CWD-relative Steam root is never adopted).
    #[cfg(target_os = "macos")]
    for home in crate::account_store::home_dir_candidates() {
        let mac_steam = home.join("Library/Application Support/Steam");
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
                // Absolute-only (see `steam_registry_root`): a relative or
                // drive-relative registry value must not resolve against
                // the process CWD into an adopted Steam root.
                if let Some(candidate) = steam_registry_root(&path) {
                    if candidate.is_dir() {
                        roots.push(candidate);
                    }
                }
            }
        }
        for env_key in ["PROGRAMFILES(X86)", "PROGRAMFILES"] {
            // Round-47 slice-85: filtering parity with
            // account_store's env roots — var_os (non-UTF8-safe),
            // non-empty, and absolute only (an empty/relative base
            // would otherwise yield a CWD-relative `Steam` root).
            if let Some(base) = std::env::var_os(env_key)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
            {
                roots.push(base.join("Steam"));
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

/// Whether a `libraryfolders.vdf` path string is absolute in either
/// host spelling: POSIX (`/…`), Windows drive-rooted (`C:\…`, `C:/…`),
/// or UNC/rooted (`\\server\share`, `\…`). Drive-relative spellings
/// (`C:library`) and plain relative paths are not.
fn vdf_library_path_is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.first().is_some_and(|&b| b == b'/' || b == b'\\') {
        return true;
    }
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

pub fn parse_library_folders_vdf(vdf_text: &str) -> Vec<PathBuf> {
    // A UTF-8 BOM (Steam/Windows tools may write one; `read_to_string`
    // retains it) makes the keyvalues parser return nothing, silently
    // dropping every secondary library — strip it before both the depth
    // pre-scan and the parse, like the JSON paths do.
    let vdf_text = vdf_text.strip_prefix('\u{feff}').unwrap_or(vdf_text);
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
            // Absolute paths only: a relative (or drive-relative
            // `C:library`) entry would resolve against the process
            // CWD, silently adopting an unrelated directory as a
            // Steam library. Windows drive/UNC forms count as
            // absolute even when this parse runs on a non-Windows
            // host (the pure-logic tests do).
            if let Some(path) = path.filter(|p| !p.is_empty() && vdf_library_path_is_absolute(p)) {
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

/// Unix identity of a file/dir for swap detection (device, inode); the
/// Windows counterpart is (volume serial, creation time), mirroring
/// [`dir_identity`] below. `None` on platforms without either.
#[cfg(any(unix, windows))]
fn metadata_identity(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Stable surface only: `creation_time()` is a stable, infallible
        // `u64` FILETIME, while `volume_serial_number()` is nightly-only
        // (`windows_by_handle`, `Option<u32>` — verified against rustc:
        // E0658 on stable). These comparisons are same-path pre/post-open
        // checks (the volume is constant for a given path), so the
        // creation FILETIME — which a swapped-in replacement cannot
        // reproduce — is the discriminating component here; the watcher
        // identity below carries the real (volume, creation) pair via
        // `GetFileInformationByHandle`.
        Some((0, meta.creation_time()))
    }
}

/// Whether two metadata values prove the same filesystem object. Platforms
/// without a stable identity fall back to the canonical-containment checks
/// in the callers (a `None` identity never *proves* a swap).
#[cfg(any(unix, windows))]
fn same_identity(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    match (metadata_identity(a), metadata_identity(b)) {
        (Some(x), Some(y)) => x == y,
        _ => true,
    }
}

#[cfg(not(any(unix, windows)))]
fn same_identity(_a: &std::fs::Metadata, _b: &std::fs::Metadata) -> bool {
    true
}

/// Opens `path` only if it is a regular file and not a symlink — proved on
/// the OPEN side, not just by a pre-open stat a swap could race past:
///
/// - the pre-open `symlink_metadata` is a fast fail-closed gate (a FIFO or
///   symlink planted in `libraryfolders.vdf`/`project.json` is rejected
///   WITHOUT opening it, so it can never block in a FIFO `open`);
/// - on Unix the file is opened with `O_NOFOLLOW|O_NONBLOCK` (raw flag
///   values; this crate has no `libc` dependency): `O_NOFOLLOW` makes a
///   swapped-in final symlink fail the open, and `O_NONBLOCK` means a
///   FIFO swapped in after the gate opens without blocking and is then
///   rejected by the handle check (it is a no-op for regular files);
/// - the OPEN HANDLE is then verified before any byte is read: handle
///   metadata must be a regular file, a post-open `symlink_metadata` must
///   still be a non-symlink regular file, and (where the platform exposes
///   one) pre-open, handle, and post-open identities must all match — a
///   swap between any two of those points fails closed;
/// - canonical containment of the parent chain is verified across the
///   open: the canonical parent captured before the open must be
///   unchanged afterwards, and the opened path's canonical parent must
///   be exactly that directory — a parent component swapped to a symlink
///   mid-open changes the canonical parent and fails closed. (This is
///   the strongest check std allows without `openat2`-style directory
///   handles; on Windows it plus the post-open symlink/identity rechecks
///   close the check-then-open race as far as `std` permits.)
pub(crate) fn open_regular_file(path: &Path) -> Option<std::fs::File> {
    let pre_meta = std::fs::symlink_metadata(path).ok()?;
    if pre_meta.file_type().is_symlink() || !pre_meta.is_file() {
        return None;
    }
    let parent_path: PathBuf = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let canon_parent_before = parent_path.canonicalize().ok()?;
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
            // Linux O_NOFOLLOW = 0o400000, O_NONBLOCK = 0o4000;
            // macOS/BSD use 0x0100 / 0x0004.
            let (nofollow, nonblock) = if cfg!(target_os = "linux") {
                (0o400_000, 0o4000)
            } else {
                (0x0100, 0x0004)
            };
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(nofollow | nonblock)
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
    let handle_meta = file.metadata().ok()?;
    if !handle_meta.is_file() {
        return None;
    }
    let post_meta = std::fs::symlink_metadata(path).ok()?;
    if post_meta.file_type().is_symlink() || !post_meta.is_file() {
        return None;
    }
    if !same_identity(&pre_meta, &post_meta) || !same_identity(&handle_meta, &post_meta) {
        return None;
    }
    let canon_path = path.canonicalize().ok()?;
    let canon_parent_after = parent_path.canonicalize().ok()?;
    if canon_parent_after != canon_parent_before
        || canon_path.parent() != Some(canon_parent_before.as_path())
    {
        return None;
    }
    Some(file)
}

/// Reads a text file only if it is a regular non-symlink file (see
/// [`open_regular_file`]) and its actual contents fit `cap_bytes` (reads at
/// most cap+1 bytes, so a file growing between stat and read cannot exceed
/// the cap). A symlink, FIFO, or other non-regular file fails closed
/// instead of being followed or blocking.
pub(crate) fn read_text_file_capped(path: &Path, cap_bytes: u64) -> Option<String> {
    read_regular_file_capped(path, cap_bytes)
}

/// [`read_text_file_capped`] under its explicit name: the path must be a
/// regular file and not a symlink, proved via the opened handle (see
/// [`open_regular_file`]) before any byte is read.
pub(crate) fn read_regular_file_capped(path: &Path, cap_bytes: u64) -> Option<String> {
    use std::io::Read as _;
    let file = open_regular_file(path)?;
    let mut buf = String::new();
    file.take(cap_bytes.saturating_add(1))
        .read_to_string(&mut buf)
        .ok()?;
    (buf.len() as u64 <= cap_bytes).then_some(buf)
}

/// Like [`read_regular_file_capped`], but the file must live directly
/// inside `dir` and `dir` itself must be a non-symlink directory: the
/// directory's identity (where the platform exposes one), non-symlink
/// type, and canonical form are captured before the open and re-verified
/// afterwards, and the opened file's canonical parent must be exactly
/// that canonical directory. A swapped `project.json` (final symlink,
/// replaced file, or a parent/item-dir symlink swap mid-read) fails
/// closed instead of reading outside the item folder.
pub(crate) fn read_regular_file_capped_in(
    path: &Path,
    cap_bytes: u64,
    dir: &Path,
) -> Option<String> {
    use std::io::Read as _;
    let dir_pre = std::fs::symlink_metadata(dir).ok()?;
    if dir_pre.file_type().is_symlink() || !dir_pre.is_dir() {
        return None;
    }
    let canon_dir_before = dir.canonicalize().ok()?;
    let file = open_regular_file(path)?;
    let dir_post = std::fs::symlink_metadata(dir).ok()?;
    if dir_post.file_type().is_symlink()
        || !dir_post.is_dir()
        || !same_identity(&dir_pre, &dir_post)
    {
        return None;
    }
    if dir.canonicalize().ok()? != canon_dir_before {
        return None;
    }
    let canon_path = path.canonicalize().ok()?;
    if canon_path.parent() != Some(canon_dir_before.as_path()) {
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

/// `<library>/steamapps/common/wallpaper_engine/assets` when the
/// installation is COMPLETE, judged by the same bootstrapped-
/// completeness predicate as the local core-assets cache
/// ([`crate::commands::core_assets_bootstrapped`], run on the
/// `wallpaper_engine` dir that holds `assets/`): a bare `shaders/`
/// directory alone is created before any files land (interrupted
/// install), so directory existence must not count as a usable local
/// Wallpaper Engine installation.
pub fn we_core_assets_in_library(library: &Path) -> Option<PathBuf> {
    let candidate = library
        .join("steamapps")
        .join("common")
        .join("wallpaper_engine")
        .join("assets");
    candidate
        .parent()
        .is_some_and(crate::commands::core_assets_bootstrapped)
        .then_some(candidate)
}

/// One memoized [`find_local_we_core_assets_dir`] result: the result,
/// the library list it was computed from, an mtime signature over
/// each candidate install dir (the `wallpaper_engine` dir, its
/// `assets/` subdirs, and the bootstrap completion marker), and the
/// TTL expiry. The completeness predicate walks every asset file, so
/// re-running it on every wallpaper apply is wasteful; the signature
/// (cheap `stat`s only) invalidates the memo as soon as the top-level
/// install layout changes, and the TTL bounds how long deep-content
/// changes that leave those mtimes untouched can go unnoticed.
struct CoreAssetsDirCacheEntry {
    result: Option<PathBuf>,
    libraries: Vec<PathBuf>,
    signature: Vec<(PathBuf, Option<std::time::SystemTime>)>,
    expires: Instant,
}

/// How long a memoized [`find_local_we_core_assets_dir`] result may be
/// served without re-running the completeness walk (the mtime
/// signature can still invalidate it sooner — see
/// [`CoreAssetsDirCacheEntry`]).
const CORE_ASSETS_DIR_CACHE_TTL: Duration = Duration::from_secs(30);

static CORE_ASSETS_DIR_CACHE: std::sync::Mutex<Option<CoreAssetsDirCacheEntry>> =
    std::sync::Mutex::new(None);

/// Cheap mtime signature over every library's candidate install
/// layout (see [`CoreAssetsDirCacheEntry`]).
fn core_assets_signature(libraries: &[PathBuf]) -> Vec<(PathBuf, Option<std::time::SystemTime>)> {
    let mut signature = Vec::new();
    for library in libraries {
        let we_dir = library
            .join("steamapps")
            .join("common")
            .join("wallpaper_engine");
        let assets = we_dir.join("assets");
        let mut paths = vec![
            we_dir.clone(),
            assets.clone(),
            we_dir.join(crate::commands::CORE_ASSETS_COMPLETE_MARKER),
        ];
        for sub in crate::commands::CORE_ASSETS_SUBDIRS {
            paths.push(assets.join(sub));
        }
        signature.extend(paths.into_iter().map(|path| {
            let modified = path.metadata().ok().and_then(|meta| meta.modified().ok());
            (path, modified)
        }));
    }
    signature
}

/// Checks if a local Wallpaper Engine installation exists and returns its `<we_dir>/assets` path.
///
/// Memoized per process (see [`CoreAssetsDirCacheEntry`]): repeat
/// calls within the TTL whose mtime signature is unchanged return
/// the cached result instead of re-walking every candidate install.
pub fn find_local_we_core_assets_dir() -> Option<PathBuf> {
    {
        let cache = CORE_ASSETS_DIR_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = cache.as_ref() {
            if Instant::now() < entry.expires
                && entry.signature == core_assets_signature(&entry.libraries)
            {
                return entry.result.clone();
            }
        }
    }
    let libraries = discover_all_steam_libraries();
    // Capture the signature BEFORE the completeness walk and recheck it
    // after: a signature taken only afterwards would bless a result
    // computed from a layout that changed mid-walk (the walk reads files
    // over time) as if it described the new layout, serving it from the
    // memo until TTL expiry. If anything moved during the walk, skip the
    // memo entirely — the next call recomputes against the live layout.
    let signature_before = core_assets_signature(&libraries);
    let result = libraries
        .iter()
        .find_map(|lib| we_core_assets_in_library(lib));
    if core_assets_signature(&libraries) == signature_before {
        let entry = CoreAssetsDirCacheEntry {
            signature: signature_before,
            result: result.clone(),
            libraries,
            expires: Instant::now() + CORE_ASSETS_DIR_CACHE_TTL,
        };
        let mut cache = CORE_ASSETS_DIR_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *cache = Some(entry);
    }
    result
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

/// Parses each `<root>/<id>/project.json`. The FIRST root wins for a
/// given ID: callers pass the app workshop dir before the Steam
/// library roots, so an app-managed copy is never shadowed by a stale
/// Steam-library copy of the same item.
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
                // Key by the canonical workshop id (leading zeros
                // stripped by `read_item_dir`): the same item seen
                // under zero-padded and canonical folder names in
                // different roots dedupes to one entry — the FIRST
                // root wins (the app dir precedes the Steam roots in
                // `scan_workshop_directories`), so a later root never
                // overrides an earlier root's copy.
                by_workshop_id
                    .entry(found.workshop_id.clone())
                    .or_insert(found);
            }
        }
    }

    by_workshop_id.into_values().collect()
}

/// Resolves a preview candidate inside an item folder: the canonical target
/// of an existing preview must be a regular file inside the canonical item
/// dir, so a symlinked preview (itself, or a component) cannot point the
/// display layer outside the folder. A *missing* preview keeps its lexical
/// path (the display layer tolerates missing files). An existing-but-unsafe
/// preview returns `None` so the caller can fall through to the default
/// preview name instead of returning the escaping path.
fn contained_preview_path(dir_path: &Path, real_dir: Option<&Path>, rel: &str) -> Option<PathBuf> {
    let candidate = dir_path.join(rel);
    if let (Some(real_dir), Ok(real)) = (real_dir, candidate.canonicalize()) {
        if real.starts_with(real_dir) && real.is_file() {
            return Some(real);
        }
        // Exists (canonicalizes) but escapes the item dir or is not a file.
        return None;
    }
    match std::fs::symlink_metadata(&candidate) {
        // Missing (or a dangling path under a missing dir): keep the lexical
        // candidate, exactly as before.
        Err(_) => Some(candidate),
        // Exists but could not be canonicalized inside the item dir
        // (dangling/looping symlink, or the dir itself cannot be
        // canonicalized): only a plain regular file directly under the
        // lexical dir is kept; anything else (symlink, non-regular) falls
        // through instead of escaping.
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => Some(candidate),
        Ok(_) => None,
    }
}

/// Reads `<dir>/project.json` into a discovered wallpaper whose id is `workshop:<folder_name>`.
pub fn read_item_dir(dir_path: &Path, folder_name: &str) -> Option<DiscoveredWorkshopWallpaper> {
    let project_path = dir_path.join("project.json");
    // Regular non-symlink proof on the open side (O_NOFOLLOW + handle and
    // canonical-parent verification), bounded by bytes actually read
    // (cap+1) and contained in this item dir — not a prior stat a growing,
    // swapped, or symlinked-parent file races past.
    let raw_json = read_regular_file_capped_in(&project_path, 1024 * 1024, dir_path)?;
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
        .trim()
        .to_ascii_lowercase();
    // Unknown types are normalized to "scene" at scan time (the frontend type union is
    // closed; an arbitrary string breaks its label/search records).
    let raw_type = match raw_type.as_str() {
        "scene" | "video" | "web" | "application" => raw_type,
        _ => "scene".to_string(),
    };
    // `preview` comes from downloaded content, so keep it inside the item folder.
    // A leading `./` (CurDir components) is dropped and the remainder must
    // be all-Normal components — rejecting the whole value fell back to
    // the root `preview.jpg`, missing `./images/preview.jpg` previews.
    // Containment is still enforced below by
    // [`contained_preview_path`]'s canonical check.
    let preview_rel = project_json
        .get("preview")
        .and_then(|v| v.as_str())
        .and_then(|p| {
            let mut rest = Path::new(p).components().peekable();
            while matches!(rest.peek(), Some(std::path::Component::CurDir)) {
                rest.next();
            }
            let rest: Vec<std::path::Component<'_>> = rest.collect();
            if rest.is_empty()
                || !rest
                    .iter()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                return None;
            }
            let mut normalized = PathBuf::new();
            for c in &rest {
                normalized.push(c.as_os_str());
            }
            normalized.to_str().map(str::to_owned)
        })
        .unwrap_or_else(|| "preview.jpg".to_string());
    let audio_reactive = project_json
        .pointer("/general/supportsaudioprocessing")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let bytes = compute_dir_size(dir_path);
    let windows_only = raw_type == "application";
    // Canonical containment for the preview (a symlinked component must not
    // point it outside the item folder): an existing preview whose canonical
    // target escapes falls through to the default `preview.jpg`, and that
    // fallback is itself containment-checked — a symlinked `preview.jpg`
    // must not escape either, so when both exist-but-escape the result is a
    // guaranteed-absent name inside the item dir (the display layer
    // tolerates a missing file) rather than the escaping symlink path. A
    // missing preview keeps its lexical path, as before.
    let real_dir = dir_path.canonicalize().ok();
    let preview_path = contained_preview_path(dir_path, real_dir.as_deref(), &preview_rel)
        .or_else(|| {
            if preview_rel == "preview.jpg" {
                None
            } else {
                contained_preview_path(dir_path, real_dir.as_deref(), "preview.jpg")
            }
        })
        .unwrap_or_else(|| {
            let sentinel = dir_path.join(".truongpaper-no-safe-preview");
            if std::fs::symlink_metadata(&sentinel).is_err() {
                sentinel
            } else {
                PathBuf::new()
            }
        })
        .to_string_lossy()
        .into_owned();

    // Canonical workshop id when the folder name is a valid numeric
    // id (leading zeros stripped), so `workshop:0002841928371` and
    // `workshop:2841928371` name the same item and dedupe in scans;
    // non-numeric/local folder names keep their raw form.
    let canonical_id = crate::workshop_id::normalize_workshop_id(folder_name)
        .unwrap_or_else(|| folder_name.to_string());
    Some(DiscoveredWorkshopWallpaper {
        wallpaper_id: format!("workshop:{canonical_id}"),
        workshop_id: canonical_id,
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
        // Case-insensitive: on case-insensitive filesystems (Windows,
        // default macOS) a `PROJECT.JSON`/`Project.Json` event is the
        // same file, and the exact-case check missed the resync (the
        // fall-through below then classified it as a plain file).
        // Lossy compare so a non-UTF-8 name spelling it in ASCII bytes
        // still matches.
        if p.file_name()
            .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("project.json"))
        {
            out.push(p.clone());
        } else {
            // Classify by what the path IS, not by its name: an item
            // folder may carry a dot (`my.item`, previously missed
            // because `extension()` was `Some`) and a plain file may
            // carry no extension (previously expanded to a bogus
            // `<file>/project.json`). A directory event (item folder
            // renamed/removed/created) expands to the folder's
            // project.json candidate (the caller re-syncs whether or
            // not it still exists). Only a vanished path (metadata
            // error: a removed folder) falls back to the extension
            // heuristic, since its kind can no longer be observed.
            let is_dir = match std::fs::metadata(p) {
                Ok(meta) => meta.is_dir(),
                Err(_) => p.extension().is_none(),
            };
            if is_dir {
                out.push(p.join("project.json"));
            }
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
/// [`WorkshopWatcherToken::close`]) signals the thread to exit and joins it
/// (bounded — see [`join_watcher_bounded`]), so a dropped token does not leak
/// the watcher thread in the normal case and never hangs shutdown even if
/// the thread is wedged. The thread also exits when the `changed_tx`
/// receiver is gone.
pub struct WorkshopWatcherToken {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

/// How long drop/close waits for the watcher thread to notice the stop flag
/// before detaching it. The thread polls its stop flag between retry ticks
/// (its `recv_timeout` slices are at most 1 s), so a healthy thread exits
/// well within this bound — the same bound the platform crate's video
/// decoder uses for its teardown joins.
const WATCHER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Joins `handle`, waiting at most [`WATCHER_JOIN_TIMEOUT`]: the watcher
/// thread can be blocked indefinitely inside `roots_provider` on a stuck
/// filesystem (library discovery reading a wedged VDF), where it never
/// re-checks the stop flag — an unconditional `join` would hang drop/close
/// (and therefore shutdown) forever. Past the bound the thread is detached
/// (dropping the handle) with a warning, so drop never hangs.
fn join_watcher_bounded(handle: std::thread::JoinHandle<()>) {
    if std::thread::current().id() == handle.thread().id() {
        return;
    }
    let deadline = Instant::now() + WATCHER_JOIN_TIMEOUT;
    loop {
        if handle.is_finished() {
            let _ = handle.join();
            return;
        }
        if Instant::now() >= deadline {
            tracing::warn!(
                "workshop watcher thread did not exit within {WATCHER_JOIN_TIMEOUT:?}; detaching it"
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl WorkshopWatcherToken {
    /// Signals the watcher thread to exit and joins it (bounded: a thread
    /// wedged in `roots_provider` is detached rather than blocking forever).
    pub fn close(mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            join_watcher_bounded(handle);
        }
    }
}

impl Drop for WorkshopWatcherToken {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            join_watcher_bounded(handle);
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
///
/// Taken from an open handle via the stable `windows` crate
/// (`GetFileInformationByHandle`): `std`'s `MetadataExt::volume_serial_number`
/// is nightly-only (`windows_by_handle`, returning `Option<u32>`), and
/// `creation_time()` alone is infallible `u64` — neither can be `?`d into this
/// pair. The directory is opened with `FILE_FLAG_BACKUP_SEMANTICS` (a plain
/// `File::open` cannot open Windows directories); the handle type-checks
/// against windows 0.62 (`HANDLE(file.as_raw_handle())`).
#[cfg(windows)]
fn dir_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut info = windows::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is a live handle owned by this scope; `info` is a valid
    // writable buffer for the call.
    unsafe {
        windows::Win32::Storage::FileSystem::GetFileInformationByHandle(
            windows::Win32::Foundation::HANDLE(file.as_raw_handle()),
            &mut info,
        )
    }
    .ok()?;
    let creation = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
        | u64::from(info.ftCreationTime.dwLowDateTime);
    Some((u64::from(info.dwVolumeSerialNumber), creation))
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
            // Receiver-drop check at the loop top: once the consumer
            // drops `changed_rx`, this thread must exit instead of
            // waiting for the next debounced send to fail (which can be
            // arbitrarily far away on an idle tree) or rescanning roots
            // pointlessly. (`UnboundedSender::is_closed` reports the
            // receiver count reaching zero without consuming a value.)
            if changed_tx.is_closed() {
                break;
            }
            // Watch any root that has appeared since the last attempt, re-scanning
            // the provider so new libraries/content dirs are discovered too.
            if Instant::now() >= next_retry {
                next_retry = Instant::now() + WATCH_RETRY_INTERVAL;
                // Provider roots for this tick, fetched ONCE: every
                // retention decision below is bounded by this set.
                let provider_roots: Vec<PathBuf> = roots_provider();
                let provider_set: HashSet<&PathBuf> = provider_roots.iter().collect();
                // Prune stale watches (root gone, replaced at the same
                // path, or no longer returned by the provider): unwatch
                // them and queue for re-add below ONLY when the provider
                // still returns them, so a recreated root gets a live
                // watch on this very tick while a root the provider
                // dropped is forgotten instead of tombstoned forever.
                let stale: Vec<PathBuf> = watched
                    .iter()
                    .filter(|dir| {
                        !provider_set.contains(*dir) || {
                            #[cfg(any(unix, windows))]
                            {
                                !dir.is_dir() || dir_identity(dir) != watched_ids.get(*dir).copied()
                            }
                            #[cfg(not(any(unix, windows)))]
                            {
                                !dir.is_dir()
                            }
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
                    if provider_set.contains(&dir) && !unwatched.contains(&dir) {
                        unwatched.push(dir);
                    }
                }
                // Bounded tombstones: `unwatched`/`still_unwatched`
                // entries the provider no longer returns are dropped
                // here (no per-tick stat forever, and a path recreated
                // later is not watched unless it is a library root
                // again). Entries queued by the remove-event prune
                // between ticks survive only until this tick.
                unwatched.retain(|dir| provider_set.contains(dir));
                for dir in provider_roots {
                    if !watched.contains(&dir) && !unwatched.contains(&dir) {
                        unwatched.push(dir);
                    }
                }
                let mut still_unwatched = Vec::new();
                for dir in unwatched.drain(..) {
                    if dir.is_dir() {
                        // Capture the identity BEFORE `watch`: if the
                        // root is replaced between the watch call and a
                        // post-watch capture, the stored identity would
                        // describe the replacement while the OS watch
                        // sits on the old inode — and the stale check
                        // above would then never re-watch (events on
                        // the real root missed forever). Verify after
                        // instead and re-watch on mismatch.
                        #[cfg(any(unix, windows))]
                        let id_before = dir_identity(&dir);
                        match watcher.watch(&dir, RecursiveMode::Recursive) {
                            Ok(()) => {
                                #[cfg(any(unix, windows))]
                                {
                                    match id_before {
                                        Some(before) if dir_identity(&dir) == Some(before) => {
                                            watched_ids.insert(dir.clone(), before);
                                            watched.insert(dir);
                                        }
                                        // Identity unavailable before the watch:
                                        // the OS watch itself SUCCEEDED, so keep
                                        // it watched with NO stored identity
                                        // (the sentinel). The stale check above
                                        // compares `dir_identity(dir)` against
                                        // `watched_ids.get(dir).copied()` — both
                                        // `None` while identity stays unavailable,
                                        // so this root is not churned
                                        // unwatch/retry every tick (previously an
                                        // unavailable identity was treated as
                                        // "changed" and the root was NEVER
                                        // watched). It re-watches only on a
                                        // positive mismatch: identity becomes
                                        // available (`Some != None` in the stale
                                        // check) or later changes.
                                        None => {
                                            watched.insert(dir);
                                        }
                                        Some(_) => {
                                            tracing::warn!(
                                                "workshop root {} changed while it was being watched; will re-watch",
                                                dir.display()
                                            );
                                            let _ = watcher.unwatch(&dir);
                                            still_unwatched.push(dir);
                                        }
                                    }
                                }
                                #[cfg(not(any(unix, windows)))]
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
    fn steam_registry_root_accepts_only_fully_absolute_windows_paths() {
        // Drive-rooted (either slash) and UNC values qualify.
        assert_eq!(
            steam_registry_root(r"C:\Program Files (x86)\Steam"),
            Some(PathBuf::from(r"C:\Program Files (x86)\Steam"))
        );
        assert_eq!(
            steam_registry_root("C:/Steam"),
            Some(PathBuf::from(r"C:\Steam"))
        );
        assert!(steam_registry_root(r"\\server\share\Steam").is_some());
        // Relative, dot, and drive-relative (`C:Steam` resolves against
        // that drive's CWD) values are rejected, never CWD-adopted.
        for rejected in [
            "",
            ".",
            "..",
            "Steam",
            r"..\Steam",
            "C:Steam",
            "C:",
            r"\Steam",
            r"D:SteamLibrary\Steam",
        ] {
            assert_eq!(steam_registry_root(rejected), None, "{rejected:?}");
        }
    }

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
    fn relative_library_paths_are_rejected() {
        // Round-48: only absolute library paths count — relative and
        // drive-relative entries would resolve against the process
        // CWD. POSIX-absolute and Windows drive/UNC forms pass.
        let vdf = r#""libraryfolders" {
            "0" { "path" "relative/lib" }
            "1" { "path" "../escape" }
            "2" { "path" "C:drive-relative" }
            "3" { "path" "/abs/lib" }
            "4" { "path" "D:\\SteamLibrary" }
            "5" { "path" "\\\\server\\share\\Steam" }
        }"#;
        assert_eq!(
            parse_library_folders_vdf(vdf),
            vec![
                PathBuf::from("/abs/lib"),
                PathBuf::from(r"D:\SteamLibrary"),
                PathBuf::from(r"\\server\share\Steam"),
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

        // Case-insensitive filesystems spell the same file
        // `PROJECT.JSON`/`Project.Json`: those events keep too.
        for name in ["PROJECT.JSON", "Project.Json", "project.JSON"] {
            let ev = Event::new(EventKind::Modify(ModifyKind::Any))
                .add_path(PathBuf::from(format!("/w/1/{name}")));
            assert_eq!(
                workshop_event_paths(&ev),
                vec![PathBuf::from(format!("/w/1/{name}"))],
                "{name} must be kept"
            );
        }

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

    #[cfg(unix)]
    #[test]
    fn read_text_file_capped_rejects_symlinks_and_fifos() {
        let root =
            std::env::temp_dir().join(format!("truongpaper-steam-readcap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let real = root.join("real.vdf");
        std::fs::write(&real, "real").unwrap();
        assert_eq!(
            read_text_file_capped(&real, 1024).as_deref(),
            Some("real"),
            "a plain regular file still reads"
        );
        // A symlink to a regular file must not be followed (a planted
        // libraryfolders.vdf symlink cannot redirect discovery).
        let link = root.join("link.vdf");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(read_text_file_capped(&link, 1024), None);
        assert_eq!(read_regular_file_capped(&link, 1024), None);
        // A FIFO must fail closed promptly instead of blocking in open.
        let fifo = root.join("libraryfolders.vdf");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        let started = Instant::now();
        assert_eq!(read_text_file_capped(&fifo, 1024), None);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "FIFO open must not block: {:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn read_item_dir_rejects_symlinked_project_and_item_dir() {
        let root =
            std::env::temp_dir().join(format!("truongpaper-steam-itemlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("project.json"), r#"{"title":"Outside"}"#).unwrap();
        // project.json itself is a symlink out of the item folder.
        let item = root.join("111");
        std::fs::create_dir_all(&item).unwrap();
        std::os::unix::fs::symlink(outside.join("project.json"), item.join("project.json"))
            .unwrap();
        assert!(read_item_dir(&item, "111").is_none());
        assert!(scan_workshop_roots(std::slice::from_ref(&root))
            .iter()
            .all(|w| w.workshop_id != "111"));
        // The item dir itself is a symlink to a real folder elsewhere.
        let real_item = root.join("222");
        std::fs::create_dir_all(&real_item).unwrap();
        std::fs::write(real_item.join("project.json"), r#"{"title":"Inside"}"#).unwrap();
        let item_link = root.join("link-item");
        std::os::unix::fs::symlink(&real_item, &item_link).unwrap();
        assert!(read_item_dir(&item_link, "link-item").is_none());
        // Sanity: the real dirs still read (111 with a real project now).
        std::fs::remove_file(item.join("project.json")).unwrap();
        std::fs::write(item.join("project.json"), r#"{"title":"Ok"}"#).unwrap();
        assert_eq!(read_item_dir(&item, "111").unwrap().title, "Ok");
        assert_eq!(read_item_dir(&real_item, "222").unwrap().title, "Inside");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn preview_symlink_escape_is_contained() {
        let root =
            std::env::temp_dir().join(format!("truongpaper-steam-preview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let item = root.join("333");
        std::fs::create_dir_all(&item).unwrap();
        let outside_file = root.join("secret.jpg");
        std::fs::write(&outside_file, b"secret").unwrap();
        // project.json names the default preview, which is a symlink outside.
        std::fs::write(
            item.join("project.json"),
            r#"{"title":"P","preview":"preview.jpg"}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_file, item.join("preview.jpg")).unwrap();
        let found = read_item_dir(&item, "333").expect("item itself is readable");
        let preview = Path::new(&found.preview_path);
        assert_ne!(
            preview,
            outside_file.as_path(),
            "escaping preview must not be returned: {preview:?}"
        );
        let real_item = item.canonicalize().unwrap();
        assert!(
            std::fs::symlink_metadata(preview).is_err()
                || preview
                    .canonicalize()
                    .is_ok_and(|c| c.starts_with(&real_item)),
            "returned preview must be absent-inside or canonical-inside, got {preview:?}"
        );
        // A preview that is a regular file inside still resolves inside.
        std::fs::remove_file(item.join("preview.jpg")).unwrap();
        std::fs::write(item.join("preview.jpg"), b"img").unwrap();
        let found = read_item_dir(&item, "333").unwrap();
        assert!(Path::new(&found.preview_path).ends_with("preview.jpg"));
        assert!(Path::new(&found.preview_path)
            .canonicalize()
            .unwrap()
            .starts_with(&real_item));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_item_dir_trims_padded_project_type() {
        // Parity with the guest/local_import project-type reads: a
        // padded `" Video "` classifies as video (not the scene
        // fallback an untrimmed match produced).
        let root =
            std::env::temp_dir().join(format!("truongpaper-steam-typetrim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let item = root.join("444");
        std::fs::create_dir_all(&item).unwrap();
        std::fs::write(
            item.join("project.json"),
            r#"{"title":"Padded","type":" Video "}"#,
        )
        .unwrap();
        let found = read_item_dir(&item, "444").expect("padded-type item reads");
        assert_eq!(found.r#type, "video");
        std::fs::write(
            item.join("project.json"),
            r#"{"title":"Padded","type":"\tWEB\n"}"#,
        )
        .unwrap();
        assert_eq!(read_item_dir(&item, "444").unwrap().r#type, "web");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn vdf_with_utf8_bom_parses() {
        // A BOM-prefixed libraryfolders.vdf must parse like the plain text:
        // without the strip the parser yields nothing and every secondary
        // library is missed.
        let bom_prefixed = format!("\u{feff}{MODERN_VDF}");
        let libs = parse_library_folders_vdf(&bom_prefixed);
        assert_eq!(
            libs,
            vec![
                PathBuf::from("/Users/ian/Library/Application Support/Steam"),
                PathBuf::from(r"D:\SteamLibrary"),
            ]
        );
    }

    #[test]
    fn preview_with_leading_curdir_resolves_inside_item() {
        let root = std::env::temp_dir().join(format!(
            "truongpaper-steam-curdir-preview-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let item = root.join("444");
        std::fs::create_dir_all(item.join("images")).unwrap();
        std::fs::write(
            item.join("project.json"),
            r#"{"title":"P","preview":"./images/preview.jpg"}"#,
        )
        .unwrap();
        std::fs::write(item.join("images/preview.jpg"), b"img").unwrap();
        let found = read_item_dir(&item, "444").expect("item itself is readable");
        let preview = Path::new(&found.preview_path);
        assert!(
            preview.ends_with("images/preview.jpg"),
            "leading ./ preview must resolve to the nested file, got {preview:?}"
        );
        // A `..` escape hidden after a leading CurDir still falls back.
        std::fs::write(
            item.join("project.json"),
            r#"{"title":"P","preview":"./../secret.jpg"}"#,
        )
        .unwrap();
        let found = read_item_dir(&item, "444").unwrap();
        assert!(
            !Path::new(&found.preview_path).ends_with("secret.jpg"),
            "escaping preview must not be returned: {:?}",
            found.preview_path
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn watcher_drop_detaches_a_wedged_provider() {
        // The provider parks forever, mimicking a thread stuck in
        // roots_provider on a wedged filesystem: drop must return after
        // the bounded join instead of hanging shutdown.
        let (tx, _rx) = mpsc::unbounded_channel::<PathBuf>();
        let token = spawn_workshop_watcher_with_provider(
            move || loop {
                std::thread::park();
            },
            tx,
        )
        .unwrap();
        // Give the thread time to enter the provider and park.
        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        drop(token);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "drop hung on a wedged watcher thread: {elapsed:?}"
        );
        assert!(
            elapsed >= Duration::from_secs(1),
            "bounded join should have waited for the wedged thread, took only {elapsed:?}"
        );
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
