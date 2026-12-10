//! Web runtime helpers.
//!
//! Builds the `wpe://` URLs loaded into the per-monitor desktop webview and the JavaScript
//! snippets passed to `evaluate_script` that call into `web-wallpaper-preload.js`
//! (`__truongpaper_dispatch_audio`, `__truongpaper_dispatch_properties`) and
//! `video-wallpaper-host.html` (`__truongpaper_apply_video_adjustments`,
//! `__truongpaper_set_paused`).
//!
//! Every JSON payload is parsed with [`crate::json::Value`] and re-serialized before it is placed
//! in a script, so callers can never inject script text.

use crate::json::Value;

/// Floats per Wallpaper Engine audio frame: 64 left bins followed by 64 right bins.
pub const WEB_AUDIO_FRAME_LEN: usize = 128;
/// Spectrum bins per channel.
pub const WEB_AUDIO_BINS_PER_CHANNEL: usize = WEB_AUDIO_FRAME_LEN / 2;

/// Path of the built-in video player page served by the `wpe://` protocol.
///
/// RESERVED NAME: a wallpaper shipping a root `__video_host__.html` must never shadow
/// this page. The VFS currently resolves its in-memory built-in layer *last* (after the
/// loose wallpaper dir and packages), so such a file would win today. The fix belongs
/// cross-crate: `WeVirtualFileSystem::open_asset` (truongpaper-we-formats) or the
/// `wpe://` handler (truongpaper-platform / app protocol) must consult the built-in
/// reserved names before the wallpaper layers. [`is_reserved_video_host_path`] is the
/// predicate for that check; this crate only builds the URL and cannot enforce it.
pub const VIDEO_HOST_PAGE: &str = "__video_host__.html";

/// The VFS Unicode fold, shared via `truongpaper_we_formats::fold_case`
/// (exposed by truongpaper-we-formats for exactly this predicate):
/// decomposed dotted-I sequence, fullwidth ASCII, super/subscript digits,
/// dot forms U+3002/U+2024/U+2025/U+FE52/U+FF61, small presentation forms
/// U+FE55/U+FE13/U+FE68/U+FE4D/U+FE69, Zs spaces, and one-char
/// compatibility letters/digits — identical tables, no drift.
fn compat_fold_str(s: &str) -> String {
    truongpaper_we_formats::fold_case(s)
}

/// `true` when a request path (query/fragment allowed) is exactly the reserved
/// [`VIDEO_HOST_PAGE`] at the root, for the protocol/VFS layer to serve from the
/// built-in copy before any wallpaper file of the same name.
pub fn is_reserved_video_host_path(request_path: &str) -> bool {
    let raw = request_path.split(['?', '#']).next().unwrap_or("");
    // Percent-decode before comparing: `%5f%5fvideo_host%5f%5f.html`, `%2e` dots
    // and encoded separators must not slip a reserved-name request past the
    // predicate (the protocol layer serving it may decode afterwards).
    // Trim like the VFS `sanitize_virtual_path` (`raw.trim()`): a decoded
    // path padded with spaces must judge as the bare reserved name.
    let decoded = percent_decode(raw).replace('\\', "/");
    let decoded = decoded.trim().to_string();
    // A decoded NUL truncates the path at C/NTFS layers (`__video_host__.html%00.png`
    // style smuggling): such a request is never the reserved page.
    if decoded.contains('\0') {
        return false;
    }
    let segments: Vec<String> = decoded
        .split('/')
        // Trim each segment: leading whitespace after a slash (`/ __video…`)
        // and trailing whitespace before one must not change the verdict —
        // only the whole-string edges were trimmed before.
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && *s != ".")
        // Strip an NTFS alternate-data-stream suffix (`name.html:$DATA`,
        // `name.html:stream`): the base file is what would be served.
        .map(|s| s.split(':').next().unwrap_or(s).trim().to_string())
        .collect();
    // Unicode case-fold, not ASCII-only, mirroring the VFS `fold_case`:
    // characters whose Unicode lowercase is not their case-insensitive match
    // must be folded explicitly — `ſ` (long s) to `s`, dotless `ı` (U+0131,
    // its own lowercase) to `i`, dotted `İ` (U+0130, whose lowercase is
    // `i` + combining dot and would never equal plain `i`) to `i`, and the
    // Kelvin sign (U+212A) to `k` — the way case-insensitive
    // filesystems/protocol handlers compare, so a differently-spelled
    // reserved name cannot slip past. `compat_fold_str` delegates to the
    // shared we-formats `fold_case` (full per-char table incl. compat
    // letters/digits, dot/colon/underscore presentation forms and Zs
    // spaces, plus the decomposed dotted-I sequence).
    let fold = compat_fold_str;
    if segments.len() != 1 {
        return false;
    }
    // Strip ADS on the *folded* segment too (a fullwidth colon folds to ':'
    // only now), then mirror the VFS reserved-candidate trims: leading DOS
    // junk (dot/comma/space/tab — Zs spaces folded to plain space above —
    // plus a leading `./` produced by a folded fullwidth slash inside the
    // segment) comes off, and trailing dot/space/tab/comma junk comes off,
    // exactly as DOS-style layers strip it at open time.
    let folded_raw = fold(&segments[0]);
    let no_ads = folded_raw.split(':').next().unwrap_or(&folded_raw);
    let mut no_ads = no_ads;
    while let Some(rest) = no_ads.strip_prefix("./") {
        no_ads = rest;
    }
    let folded = no_ads
        .trim_start_matches(['.', ',', ' ', '\t', '/'])
        .trim_end_matches(['.', ' ', '\t', ','])
        .to_string();
    if folded == fold(VIDEO_HOST_PAGE) {
        return true;
    }
    // 8.3 aliases of the reserved page (`__VIDE~<digits>.HT…`, any digit run —
    // Windows generates ~2, ~3, … alongside ~1): the VFS resolves these to
    // the builtin too, so the protocol predicate must claim them as well.
    let digits_then_ht = |rest: &str| -> bool {
        let Some(dot) = rest.find('.') else {
            return false;
        };
        let (digits, ext) = rest.split_at(dot);
        // Alphanumeric, like the VFS `suffix_then_ht`: Windows continues
        // 8.3 counters in base36 (`~A`, `~10`, …), not decimal only.
        !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_alphanumeric())
            && ext[1..].starts_with("ht")
    };
    // Every truncated-stem spelling the VFS resolves to the builtin
    // (`__VIDE~n`, `__VID~n`, `__VI~n`, `__V~n` — mirrors `is_video_host_alias`).
    for prefix in ["__vide~", "__vid~", "__vi~", "__v~"] {
        if let Some(rest) = folded.strip_prefix(prefix) {
            return digits_then_ht(rest);
        }
    }
    // No-tilde 8.3 truncation (`__VIDEO_.HTM`: stem truncated to eight
    // chars, extension to `HT…`, no `~n` suffix) — mirrors the VFS.
    if let Some(ext) = folded.strip_prefix("__video_.") {
        if ext.starts_with("ht") {
            return true;
        }
    }
    // NTFS 8.3 hash aliases (`__<4 hex>~<n>.HT…`): Windows also generates a
    // hash-stem short name when the long name cannot be losslessly shortened,
    // and the VFS resolves those to the builtin too (mirrors
    // truongpaper-we-formats' `is_video_host_alias`).
    let Some(rest) = folded.strip_prefix("__") else {
        return false;
    };
    let bytes = rest.as_bytes();
    bytes.len() > 5
        && bytes[..4].iter().all(|b| b.is_ascii_hexdigit())
        && bytes[4] == b'~'
        && digits_then_ht(&rest[5..])
}

/// Percent-decodes `%XX` sequences (invalid sequences stay literal); the result
/// is lossy UTF-8.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() + 1 && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn sanitize_bin(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 {
        v
    } else {
        0.0
    }
}

/// Packs two 64-bin spectra into the 128-float layout expected by
/// `wallpaperRegisterAudioListener` callbacks (0..63 left, 64..127 right). Non-finite and
/// negative values become `0.0`.
pub fn pack_web_audio_frame(
    left: &[f32; WEB_AUDIO_BINS_PER_CHANNEL],
    right: &[f32; WEB_AUDIO_BINS_PER_CHANNEL],
) -> [f32; WEB_AUDIO_FRAME_LEN] {
    let mut out = [0.0f32; WEB_AUDIO_FRAME_LEN];
    for i in 0..WEB_AUDIO_BINS_PER_CHANNEL {
        out[i] = sanitize_bin(left[i]);
        out[WEB_AUDIO_BINS_PER_CHANNEL + i] = sanitize_bin(right[i]);
    }
    out
}

/// `window.__truongpaper_dispatch_audio([...128 numbers...]);` with 4 decimal places.
pub fn audio_dispatch_js(frame: &[f32; WEB_AUDIO_FRAME_LEN]) -> String {
    use std::fmt::Write;
    let mut js = String::with_capacity(48 + WEB_AUDIO_FRAME_LEN * 7);
    js.push_str("window.__truongpaper_dispatch_audio([");
    for (i, v) in frame.iter().enumerate() {
        if i > 0 {
            js.push(',');
        }
        let _ = write!(js, "{:.4}", sanitize_bin(*v));
    }
    js.push_str("]);");
    js
}

fn parse_object(json: &str, what: &str) -> Result<Value, String> {
    let value = Value::parse(json).map_err(|e| format!("{what}: {e}"))?;
    if value.is_object() {
        Ok(value)
    } else {
        Err(format!("{what} must be a JSON object"))
    }
}

/// `window.__truongpaper_dispatch_properties(<props>, <general or null>);`.
///
/// `user_props_json` (and `general_json` when given) must be JSON objects; they are re-serialized
/// before being embedded.
pub fn properties_dispatch_js(
    user_props_json: &str,
    general_json: Option<&str>,
) -> Result<String, String> {
    let props = parse_object(user_props_json, "user properties")?;
    let general = match general_json {
        Some(g) => parse_object(g, "general properties")?.to_json_string(),
        None => "null".to_string(),
    };
    Ok(format!(
        "window.__truongpaper_dispatch_properties({}, {general});",
        props.to_json_string()
    ))
}

/// Builds a `wallpaperPropertyListener.applyUserProperties` payload:
/// `{"key":{"value":<v>}, ...}` from `(key, already-serialized JSON value)` pairs.
pub fn we_property_payload(pairs: &[(String, String)]) -> Result<String, String> {
    let mut entries = Vec::with_capacity(pairs.len());
    for (key, raw) in pairs {
        let value = Value::parse(raw).map_err(|e| format!("property '{key}': {e}"))?;
        entries.push((
            key.clone(),
            Value::Object(vec![("value".to_string(), value)]),
        ));
    }
    Ok(Value::Object(entries).to_json_string())
}

/// `window.__truongpaper_apply_video_adjustments(<adjustments>);` (`adj_json` must be an object,
/// the camelCase `UniversalAdjustments` IPC shape).
pub fn video_adjustments_js(adj_json: &str) -> Result<String, String> {
    let adj = parse_object(adj_json, "video adjustments")?;
    Ok(format!(
        "window.__truongpaper_apply_video_adjustments({});",
        adj.to_json_string()
    ))
}

/// `window.__truongpaper_set_paused(true|false);`.
pub fn video_set_paused_js(paused: bool) -> String {
    format!("window.__truongpaper_set_paused({paused});")
}

/// Desktop cursor events forwarded into Web wallpapers (the desktop window ignores real mouse
/// events so Finder / Explorer icons stay clickable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebCursorEventKind {
    Move,
    Down,
    Up,
    Click,
}

impl WebCursorEventKind {
    pub fn dom_event_type(self) -> &'static str {
        match self {
            WebCursorEventKind::Move => "mousemove",
            WebCursorEventKind::Down => "mousedown",
            WebCursorEventKind::Up => "mouseup",
            WebCursorEventKind::Click => "click",
        }
    }

    /// `MouseEvent.buttons` while the event is dispatched (primary button held for `mousedown`).
    fn buttons(self) -> u8 {
        match self {
            WebCursorEventKind::Down => 1,
            _ => 0,
        }
    }
}

/// Dispatches a synthetic bubbling `MouseEvent` at `(x_px, y_px)` (CSS pixels, top-left origin)
/// on `document.elementFromPoint(x, y) || document`. Rejects non-finite coordinates.
pub fn cursor_event_js(kind: WebCursorEventKind, x_px: f64, y_px: f64) -> Result<String, String> {
    if !x_px.is_finite() || !y_px.is_finite() {
        return Err(format!("non-finite cursor position ({x_px}, {y_px})"));
    }
    Ok(format!(
        "(function(){{var x={x:.2},y={y:.2};var t=document.elementFromPoint(x,y)||document;\
t.dispatchEvent(new MouseEvent('{ty}',{{clientX:x,clientY:y,screenX:x,screenY:y,\
button:0,buttons:{buttons},bubbles:true,cancelable:true,view:window}}));}})();",
        x = x_px,
        y = y_px,
        ty = kind.dom_event_type(),
        buttons = kind.buttons(),
    ))
}

// ---------------------------------------------------------------------------------------------
// URLs
// ---------------------------------------------------------------------------------------------

/// Origin of the `wpe` custom protocol. Tauri v2 / wry map custom schemes to
/// `http://<scheme>.localhost/` on WebView2 (Windows); WKWebView uses `wpe://localhost/`.
pub fn wpe_origin() -> &'static str {
    if cfg!(target_os = "windows") {
        "http://wpe.localhost/"
    } else {
        "wpe://localhost/"
    }
}

/// `encodeURIComponent`: keeps `A-Z a-z 0-9 - _ . ! ~ * ' ( )` and percent-encodes every other
/// UTF-8 byte.
pub fn encode_uri_component(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Splits a project-relative file path into segments: `\` is treated as `/`, empty and `.`
/// segments are dropped, and any `..` segment rejects the whole path.
///
/// The rejection runs on the *folded* segment (mirroring the VFS
/// `sanitize_virtual_path`): a raw `..` check misses spellings other layers
/// fold to `..` at open time — fullwidth dots (`．．`), a trailing space/tab/
/// comma/dot (`.. `, `..,`, `...` after DOS stripping), a folded colon
/// (ADS/drive forms, incl. small-form `﹕`), a folded separator inside the
/// segment (fullwidth `／`, small-form `﹨`), or a whitespace-only segment.
fn project_path_segments(project_file: &str) -> Option<Vec<&str>> {
    let mut segments = Vec::new();
    for seg in project_file.split(['/', '\\']) {
        match seg {
            "" | "." => continue,
            ".." => return None,
            s => {
                let folded = compat_fold_str(s);
                if folded == ".."
                    || folded.contains(':')
                    || folded.contains(['/', '\\'])
                    || folded.trim().is_empty()
                    || (folded.len() > 1 && folded.ends_with([' ', '\t', ',', '.']))
                {
                    return None;
                }
                segments.push(s);
            }
        }
    }
    if segments.is_empty() {
        None
    } else {
        Some(segments)
    }
}

/// URL of a Web wallpaper entry document (`project.json` `file`), e.g. `index.html` ->
/// `wpe://localhost/index.html`. Each path segment is percent-encoded.
pub fn web_wallpaper_url(project_file: &str) -> Option<String> {
    let segments = project_path_segments(project_file)?;
    let encoded: Vec<String> = segments.iter().map(|s| encode_uri_component(s)).collect();
    Some(format!("{}{}", wpe_origin(), encoded.join("/")))
}

/// URL of the built-in video player for a standalone Video wallpaper:
/// `<origin>__video_host__.html?file=<encodeURIComponent(file)>`.
pub fn video_host_url(project_file: &str) -> Option<String> {
    let segments = project_path_segments(project_file)?;
    Some(format!(
        "{}{VIDEO_HOST_PAGE}?file={}",
        wpe_origin(),
        encode_uri_component(&segments.join("/"))
    ))
}

/// Runtime selected from `project.json` `"type"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WallpaperRuntimeKind {
    Scene,
    Video,
    Web,
    Application,
}

impl WallpaperRuntimeKind {
    /// Case-insensitive `scene` / `video` / `web` / `application` (surrounding whitespace ignored).
    pub fn from_project_type(project_type: &str) -> Option<Self> {
        let t = project_type.trim();
        [
            ("scene", Self::Scene),
            ("video", Self::Video),
            ("web", Self::Web),
            ("application", Self::Application),
        ]
        .into_iter()
        .find(|(name, _)| t.eq_ignore_ascii_case(name))
        .map(|(_, kind)| kind)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scene => "scene",
            Self::Video => "video",
            Self::Web => "web",
            Self::Application => "application",
        }
    }

    /// `true` when the runtime is hosted in a desktop webview (Web pages and the video host page).
    pub fn uses_webview(self) -> bool {
        matches!(self, Self::Video | Self::Web)
    }
}
