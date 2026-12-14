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
/// compatibility letters/digits. Verified against the shared table at
/// round 12: the crates fix added mathematical alphanumeric and squared
/// Latin folds there (delegation suffices for those); the shared table
/// still misses negative-circled/squared Latin capitals and expands the
/// two-dot leader to `..`, so those are supplemented locally
/// (`fold_supplement_char`) before delegating — any spelling a
/// compatibility-folding layer resolves to the reserved name (or a DOS
/// device) must match here too.
fn compat_fold_str(s: &str) -> String {
    let supplemented: String = s
        .chars()
        .map(|c| fold_supplement_char(c).unwrap_or(c))
        .collect();
    truongpaper_we_formats::fold_case(&supplemented)
}

/// Single-char folds the shared `fold_case` table lacks, for chars whose
/// compatibility decomposition is exactly one ASCII letter/digit:
/// mathematical alphanumeric letters/digits (bold/italic/script/fraktur/
/// double-struck/sans/monospace — contiguous assigned runs only, the
/// block gaps are the letterlike code points below), squared and
/// negative-circled/squared Latin capitals, and letterlike symbols
/// (`ℎ`→h, `ℯ`→e, `ℭ`→C, `№`-style double-struck capitals, …).
fn fold_supplement_char(c: char) -> Option<char> {
    let cp = c as u32;
    // (first code point, last code point, first output char) for each
    // contiguous assigned run folding to consecutive ASCII.
    const RUNS: &[(u32, u32, char)] = &[
        (0x1D400, 0x1D419, 'A'),
        (0x1D41A, 0x1D433, 'a'),
        (0x1D434, 0x1D44D, 'A'),
        (0x1D44E, 0x1D454, 'a'),
        (0x1D456, 0x1D467, 'i'),
        (0x1D468, 0x1D481, 'A'),
        (0x1D482, 0x1D49B, 'a'),
        (0x1D49C, 0x1D49C, 'A'),
        (0x1D49E, 0x1D49F, 'C'),
        (0x1D4A2, 0x1D4A2, 'G'),
        (0x1D4A5, 0x1D4A6, 'J'),
        (0x1D4A9, 0x1D4AC, 'N'),
        (0x1D4AE, 0x1D4B5, 'S'),
        (0x1D4B6, 0x1D4B9, 'a'),
        (0x1D4BB, 0x1D4BB, 'f'),
        (0x1D4BD, 0x1D4C3, 'h'),
        (0x1D4C5, 0x1D4CF, 'p'),
        (0x1D4D0, 0x1D4E9, 'A'),
        (0x1D4EA, 0x1D503, 'a'),
        (0x1D504, 0x1D505, 'A'),
        (0x1D507, 0x1D50A, 'D'),
        (0x1D50D, 0x1D514, 'J'),
        (0x1D516, 0x1D51C, 'S'),
        (0x1D51E, 0x1D537, 'a'),
        (0x1D538, 0x1D539, 'A'),
        (0x1D53B, 0x1D53E, 'D'),
        (0x1D540, 0x1D544, 'I'),
        (0x1D546, 0x1D546, 'O'),
        (0x1D54A, 0x1D550, 'S'),
        (0x1D552, 0x1D56B, 'a'),
        (0x1D56C, 0x1D585, 'A'),
        (0x1D586, 0x1D59F, 'a'),
        (0x1D5A0, 0x1D5B9, 'A'),
        (0x1D5BA, 0x1D5D3, 'a'),
        (0x1D5D4, 0x1D5ED, 'A'),
        (0x1D5EE, 0x1D607, 'a'),
        (0x1D608, 0x1D621, 'A'),
        (0x1D622, 0x1D63B, 'a'),
        (0x1D63C, 0x1D655, 'A'),
        (0x1D656, 0x1D66F, 'a'),
        (0x1D670, 0x1D689, 'A'),
        (0x1D68A, 0x1D6A3, 'a'),
        (0x1D7CE, 0x1D7D7, '0'),
        (0x1D7D8, 0x1D7E1, '0'),
        (0x1D7E2, 0x1D7EB, '0'),
        (0x1D7EC, 0x1D7F5, '0'),
        (0x1D7F6, 0x1D7FF, '0'),
        // Enclosed-supplement single-char forms, mirroring the shared
        // fold: parenthesized capitals (parens dropped) and the
        // tortoise-shell/circled S/C/R + dingbat digit zeros. The
        // multi-char digit-stop/comma forms U+1F100–U+1F10A are NOT
        // listed here: a single-char supplement would pre-empt the
        // shared fold's "0."/"N," expansions, so they delegate.
        (0x1F110, 0x1F129, 'A'),
        (0x1F10B, 0x1F10B, '0'),
        (0x1F10C, 0x1F10C, '0'),
        (0x1F12A, 0x1F12A, 'S'),
        (0x1F12B, 0x1F12B, 'C'),
        (0x1F12C, 0x1F12C, 'R'),
        (0x1F130, 0x1F149, 'A'),
        (0x1F150, 0x1F169, 'A'),
        (0x1F170, 0x1F189, 'A'),
    ];
    for &(start, end, base) in RUNS {
        if (start..=end).contains(&cp) {
            return char::from_u32(base as u32 + (cp - start));
        }
    }
    // Multi-dot leaders: the shared fold expands them to `..`/`...`
    // (correct for traversal detection in paths), but as the separator in
    // `__video_host__‥html` / `__video_host__…html` they must match the
    // single dot of the reserved name — restore that locally
    // (fail-closed: claim the reserved page), mirroring the VFS
    // `open_asset` reserved-compare variant (U+2025/U+FE30/U+2026/
    // U+FE19/U+22EF all fold to a single dot there).
    if matches!(cp, 0x2025 | 0x2026 | 0xFE19 | 0xFE30 | 0x22EF) {
        return Some('.');
    }
    // Low-line skeletons the shared table's callers fold explicitly:
    // the modifier letter low macron (U+02CD) and undertie (U+203F)
    // are underscore-shaped spacing forms, so `__video‿host__.html`
    // must claim the reserved page exactly like the FE4D spelling.
    // (Kept here as well as in the shared `fold_case` table so the
    // supplement and the delegate agree.)
    if matches!(cp, 0x02CD | 0x203F) {
        return Some('_');
    }
    // Letterlike symbols (the BMP counterparts the math blocks leave
    // unassigned, plus estimated/script forms).
    match cp {
        0x210A => Some('g'),
        0x210B => Some('H'),
        0x210D => Some('H'),
        0x210E => Some('h'),
        0x2110 => Some('I'),
        0x2111 => Some('I'),
        0x2112 => Some('L'),
        0x2113 => Some('l'),
        0x2115 => Some('N'),
        0x2118 => Some('P'),
        0x2119 => Some('P'),
        0x211A => Some('Q'),
        0x211B => Some('R'),
        0x211D => Some('R'),
        0x2124 => Some('Z'),
        0x2128 => Some('Z'),
        0x212C => Some('B'),
        0x212D => Some('C'),
        0x212E => Some('e'),
        0x212F => Some('e'),
        0x2130 => Some('E'),
        0x2131 => Some('F'),
        0x2133 => Some('M'),
        0x2134 => Some('o'),
        0x2139 => Some('i'),
        0x2102 => Some('C'),
        _ => None,
    }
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
    // Fold FIRST, then segment: filtering/trimming on the raw spelling
    // misses segments that only become empty, `.` or separator-split after
    // folding (a fullwidth/ideographic dot segment `。`, a Zs-only segment,
    // a fullwidth slash inside one raw segment), which other layers fold
    // before opening and therefore see as separate (dropped) segments.
    let folded_decoded = compat_fold_str(&decoded);
    let segments: Vec<String> = folded_decoded
        .split(['/', '\\'])
        // Trim each segment: leading whitespace after a slash (`/ __video…`)
        // and trailing whitespace before one must not change the verdict —
        // only the whole-string edges were trimmed before.
        .map(|s| s.trim())
        // Drop empty and dot-only segments like the VFS sanitizer — and
        // folded comma-only segments (`，` U+FF0C folds to `,`): a
        // length-1 comma is stripped to empty by DOS trailing-comma
        // normalization at open time, so it drops rather than counting
        // as a second segment here (mirrors the VFS `seg_folded == ","`
        // drop in `sanitize_virtual_path`).
        .filter(|s| !s.is_empty() && *s != "." && *s != ",")
        // Strip an NTFS alternate-data-stream suffix (`name.html:$DATA`,
        // `name.html:stream` — the colon may itself be a folded fullwidth
        // or small-form colon): the base file is what would be served.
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
    while let Some(rest) = no_ads
        .strip_prefix("./")
        .or_else(|| no_ads.strip_prefix(".\\"))
    {
        no_ads = rest;
    }
    // Leading DOS junk includes folded separators (fullwidth/small-form
    // backslash folds to `\` only now): a `\__video…` spelling must trim
    // the backslash exactly like a leading `/`.
    // Collapse every literal dot RUN (`..`, `...`, folded fullwidth
    // dots) to one dot, mirroring the VFS reserved-compare: a
    // `__video_host__..html` / `...html` spelling is the reserved page.
    let mut collapsed = String::with_capacity(no_ads.len());
    let mut prev_dot = false;
    for ch in no_ads.chars() {
        if ch == '.' {
            if prev_dot {
                continue;
            }
            prev_dot = true;
        } else {
            prev_dot = false;
        }
        collapsed.push(ch);
    }
    let folded = collapsed
        .trim_start_matches(['.', ',', ' ', '\t', '/', '\\'])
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
}

/// Dispatches a synthetic bubbling `MouseEvent` at `(x_px, y_px)` (CSS pixels, top-left origin)
/// on `document.elementFromPoint(x, y) || document`, piercing open shadow
/// roots so the deepest element under the point receives it: `elementFromPoint`
/// returns the shadow *host* for content inside a shadow tree, and an event
/// dispatched on the host never descends into the tree, so shadow-hosted
/// wallpaper content would miss every cursor event. Closed shadow roots are
/// unreachable from here (`shadowRoot` is null) and keep the host dispatch.
/// Rejects non-finite coordinates.
///
/// Iframe descent converts through the iframe's own computed
/// transform as an affine map (`matrix`/`matrix3d` plus the individual
/// `translate`/`rotate`/`scale` properties composed over it; the
/// inverse map is `local = origin + R^-1 * (screen - layout - origin -
/// t)` with the layout (pre-transform) top-left recovered from the
/// bounding rect by restoring the bbox-min term: the rect is the AABB
/// of the transformed corners, so `layout = rect.min - min_c Q(c)` for
/// `Q(c) = origin + R*(c-origin) + t` (per-component minima over the
/// four corners), giving `dx = x - rect.left + negMinX - a*ox - c*oy`
/// (the translation cancels against the min term). Dropping that term
/// shifted every translated/rotated/scaled descent (e.g. `scale(.5)`
/// about the center), then origin at
/// `rect.left + clientLeft + paddingLeft`-equivalent local coords,
/// scale `innerWidth/(clientWidth - padding)` so the subframe
/// scrollbar gutter is accounted for). Ancestor transforms above the iframe are not
/// part of that matrix — the rect used is the axis-aligned bounding
/// box, so a rotated ANCESTOR remains a residual approximation,
/// while the iframe's own rotate/skew/scale is exact. A multi-token
/// (3-axis) `rotate` property is a 3-D transform with no 2-D affine
/// form here: it is ignored (the rect/translate/scale mapping only)
/// rather than misread as a bogus 1-unit 2-D rotation — a documented
/// residual like rotated ancestors. Single-token angles parse their
/// unit token-wise (`grad` before `rad`, whose substring it contains).
///
/// `MouseEvent.buttons` is tracked in the page (`window.__truongpaper_cursor_buttons`):
/// `mousedown` sets the primary-button bit, `mouseup` clears it, and every
/// other event (notably `mousemove` while held) reports the held state —
/// a per-event constant reported 0 for moves mid-drag and broke drag
/// tracking (`event.buttons` checks) in wallpaper content. The state
/// lives in the target webview because this builder is stateless and
/// each webview's page is the consumer of the bitmask.
///
/// (Web playback frame pumping itself does not live in this crate: it is the
/// injected preload `web-wallpaper-playback.js` in the app crate, which
/// already walks shadow roots for subframe/media sync.)
pub fn cursor_event_js(kind: WebCursorEventKind, x_px: f64, y_px: f64) -> Result<String, String> {
    if !x_px.is_finite() || !y_px.is_finite() {
        return Err(format!("non-finite cursor position ({x_px}, {y_px})"));
    }
    let ty = kind.dom_event_type();
    Ok(format!(
        "(function(){{var x={x:.2},y={y:.2};var sx=x,sy=y;var b=window.__truongpaper_cursor_buttons|0;\
if('{ty}'==='mousedown')b|=1;else if('{ty}'==='mouseup')b&=~1;\
window.__truongpaper_cursor_buttons=b;\
var t=document.elementFromPoint(x,y)||document;var win=window;\
try{{while(t&&t.shadowRoot){{var inner=t.shadowRoot.elementFromPoint(x,y);if(!inner)break;t=inner;}}}}catch(e){{}}\
try{{var g=0;while(t&&g++<32){{var tag=t.tagName;if(tag!=='IFRAME'&&tag!=='FRAME')break;\
var fd=null;try{{fd=t.contentDocument;}}catch(e){{fd=null;}}if(!fd)break;\
var r=t.getBoundingClientRect();\
var de=fd.documentElement;\
var iw=fd.defaultView?fd.defaultView.innerWidth:0,ih=fd.defaultView?fd.defaultView.innerHeight:0;\
var cw=(de?de.clientWidth:0)||iw,ch=(de?de.clientHeight:0)||ih;\
var W=t.offsetWidth||r.width,H=t.offsetHeight||r.height;\
var bl=t.clientLeft||0,bt=t.clientTop||0;\
var contentW=t.clientWidth||cw,contentH=t.clientHeight||ch;\
if(!(contentW>0))contentW=cw;if(!(contentH>0))contentH=ch;\
var pl=0,pr=0,pt=0,pb=0;\
var m=[1,0,0,1,0,0],ox=W/2,oy=H/2;\
try{{var st=win.getComputedStyle(t);var tr=st?st.transform||st.webkitTransform:null;\
if(st){{pl=parseFloat(st.paddingLeft)||0;pr=parseFloat(st.paddingRight)||0;pt=parseFloat(st.paddingTop)||0;pb=parseFloat(st.paddingBottom)||0;}}\
if(tr&&tr!=='none'){{var mm3=tr.match(/matrix3d\\(([^)]+)\\)/);if(mm3){{var mv3=mm3[1].split(',');if(mv3.length>=16){{var v3=mv3.map(function(v){{return parseFloat(v);}});m=[v3[0],v3[1],v3[4],v3[5],v3[12],v3[13]];}}}}}}\
if(tr&&tr!=='none'){{var mm=tr.match(/matrix\\(([^)]+)\\)/);if(mm){{var mv=mm[1].split(',');if(mv.length>=6)m=mv.map(function(v){{return parseFloat(v);}});}}}}\
if(st){{var itp=null;if(st.translate&&st.translate!=='none'){{var tt=st.translate.trim().split(/\\s+/);var txv=parseFloat(tt[0])||0;if(tt[0]&&tt[0].indexOf('%')>=0)txv=txv/100*W;var tyv=tt.length>1?parseFloat(tt[1])||0:0;if(tt.length>1&&tt[1].indexOf('%')>=0)tyv=tyv/100*H;itp=[1,0,0,1,txv,tyv];}}var iang=0,hasang=false;if(st.rotate&&st.rotate!=='none'){{var rt=st.rotate.trim().split(/\\s+/);if(rt.length===1){{var rv=parseFloat(rt[0]);if(isFinite(rv)){{hasang=true;var ru=rt[0].toLowerCase();if(ru.indexOf('grad')>=0)iang=rv*Math.PI/200;else if(ru.indexOf('rad')>=0)iang=rv;else if(ru.indexOf('turn')>=0)iang=rv*2*Math.PI;else iang=rv*Math.PI/180;}}}}}}var isx=1,isy=1,hassc=false;if(st.scale&&st.scale!=='none'){{var sc=st.scale.trim().split(/\\s+/);var sv=parseFloat(sc[0]);if(isFinite(sv)){{hassc=true;isx=sc[0].indexOf('%')>=0?sv/100:sv;var sv2=sc.length>1?parseFloat(sc[1]):NaN;isy=isFinite(sv2)?(sc[1].indexOf('%')>=0?sv2/100:sv2):isx;}}}}if(itp||hasang||hassc){{var ia=[1,0,0,1,0,0];if(hassc)ia=[isx,0,0,isy,0,0];if(hasang){{var cs=Math.cos(iang),sn=Math.sin(iang);ia=[cs*ia[0]-sn*ia[1],sn*ia[0]+cs*ia[1],cs*ia[2]-sn*ia[3],sn*ia[2]+cs*ia[3],cs*ia[4]-sn*ia[5],sn*ia[4]+cs*ia[5]];}}if(itp){{ia[4]+=itp[4];ia[5]+=itp[5];}}m=[ia[0]*m[0]+ia[2]*m[1],ia[1]*m[0]+ia[3]*m[1],ia[0]*m[2]+ia[2]*m[3],ia[1]*m[2]+ia[3]*m[3],ia[0]*m[4]+ia[2]*m[5]+ia[4],ia[1]*m[4]+ia[3]*m[5]+ia[5]];}}}}\
var to=st&&st.transformOrigin?st.transformOrigin.split(/\\s+/):null;\
if(to&&to.length>=2){{var pxo=parseFloat(to[0]),pyo=parseFloat(to[1]);if(isFinite(pxo))ox=/%$/.test(to[0])?W*pxo/100:pxo;if(isFinite(pyo))oy=/%$/.test(to[1])?H*pyo/100:pyo;}}}}catch(e){{}}\
var innerW=contentW-pl-pr,innerH=contentH-pt-pb;\
if(!(innerW>0)){{innerW=contentW;pl=0;pr=0;}}\
if(!(innerH>0)){{innerH=contentH;pt=0;pb=0;}}\
var det=m[0]*m[3]-m[1]*m[2];\
var lx2=0,ly2=0;\
if(Math.abs(det)>1e-12){{var mnx=(m[0]<0?m[0]*W:0)+(m[2]<0?m[2]*H:0),mny=(m[1]<0?m[1]*W:0)+(m[3]<0?m[3]*H:0);var dx=x-r.left+mnx-m[0]*ox-m[2]*oy,dy=y-r.top+mny-m[1]*ox-m[3]*oy;lx2=ox+(m[3]*dx-m[2]*dy)/det;ly2=oy+(-m[1]*dx+m[0]*dy)/det;}}\
else{{var rsx=(W>0)?r.width/W:1,rsy=(H>0)?r.height/H:1;lx2=(x-r.left)/rsx;ly2=(y-r.top)/rsy;}}\
var nx=(lx2-bl-pl)*((innerW>0&&iw>0)?iw/innerW:1),ny=(ly2-bt-pt)*((innerH>0&&ih>0)?ih/innerH:1);\
var inn=null;try{{inn=fd.elementFromPoint(nx,ny);}}catch(e){{inn=null;}}if(!inn)break;\
t=inn;win=fd.defaultView||win;x=nx;y=ny;\
try{{while(t&&t.shadowRoot){{var si=t.shadowRoot.elementFromPoint(x,y);if(!si)break;t=si;}}}}catch(e){{}}}}}}catch(e){{}}\
t.dispatchEvent(new MouseEvent('{ty}',{{clientX:x,clientY:y,screenX:sx,screenY:sy,\
button:0,buttons:b,bubbles:true,composed:true,cancelable:true,view:win}}));}})();",
        x = x_px,
        y = y_px,
        ty = ty,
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

/// VFS-identical segment fold for project-path judgments (mirrors
/// `sanitize_virtual_path`'s `fold_str`): the local supplement applies
/// to every character *except* the multi-dot leaders, whose
/// reserved-name single-dot fold (`compat_fold_str`) must not leak
/// into path validation — the shared fold expands/handles them as the
/// VFS does (`‥`→`..`, `…`/`ﹳ`→`...`, `︰`→`:`, `⋯` unchanged), so a
/// `…` segment rejects exactly like downstream, a `︰` rejects as an
/// ADS colon, and `a⋯` serves like downstream.
fn vfs_segment_fold(s: &str) -> String {
    let supplemented: String = s
        .chars()
        .map(|c| {
            if matches!(
                c,
                '\u{2025}' | '\u{2026}' | '\u{FE19}' | '\u{FE30}' | '\u{22EF}'
            ) {
                c
            } else {
                fold_supplement_char(c).unwrap_or(c)
            }
        })
        .collect();
    truongpaper_we_formats::fold_case(&supplemented)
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
    // Whole-path trim first (like `sanitize_virtual_path`): leading/
    // trailing whitespace on the full path is not part of any segment,
    // so `  index.html  ` judges like `index.html` instead of rejecting
    // on the padded final segment.
    let project_file = project_file.trim();
    let mut segments = Vec::new();
    for seg in project_file.split(['/', '\\']) {
        match seg {
            "" | "." => continue,
            ".." => return None,
            s => {
                // Traversal must use the VFS `sanitize_virtual_path`
                // fold (`vfs_segment_fold`), not the reserved-name
                // supplement fold: the shared fold expands the dot
                // leaders the way the VFS judges them (`‥` is a parent
                // hop, `…` segment-final dots reject, `︰` is a colon),
                // while `compat_fold_str` deliberately folds every
                // leader to a single `.` for reserved-name matching —
                // reusing it here accepted `…/index.html` and
                // `︰index.html` (both rejected downstream) and rejected
                // `a⋯/index.html` (served downstream).
                let folded = vfs_segment_fold(s);
                // Dot-fold segments (`．`, `。`, …) fold to `.`, and a
                // comma-only segment folds to `,`: both are the same
                // segment as the literal `.` dropped above (DOS
                // trailing-dot/comma normalization strips them to
                // nothing at open time, mirroring
                // `sanitize_virtual_path`), so drop them here instead
                // of carrying a junk URL segment downstream.
                if folded == "." || folded == "," {
                    continue;
                }
                // NUL (mirroring `sanitize_virtual_path`): embedded NUL can
                // never appear in a real entry name and truncates at C APIs.
                if folded == ".."
                    || folded.contains('\0')
                    || folded.contains(':')
                    || folded.contains(['/', '\\'])
                    || folded.trim().is_empty()
                    || (folded.len() > 1 && folded.ends_with([' ', '\t', ',', '.']))
                {
                    return None;
                }
                // DOS device stems (mirroring `sanitize_virtual_path`): the
                // stem is the folded segment with leading DOS junk trimmed,
                // split at the first dot, trimmed at both ends and
                // upper-cased — `CON`, `com1.txt`, `．COM1`, `CON,` all name
                // the device on Windows and must not become URL segments.
                let stem_src =
                    folded.trim_start_matches(|c: char| matches!(c, ' ' | '\t' | '.' | ','));
                let stem = stem_src.split('.').next().unwrap_or(stem_src);
                let stem_upper = stem
                    .trim_matches(|c: char| matches!(c, ' ' | '\t' | '.' | ','))
                    .to_uppercase();
                if matches!(
                    stem_upper.as_str(),
                    "CON"
                        | "PRN"
                        | "AUX"
                        | "NUL"
                        | "CONIN$"
                        | "CONOUT$"
                        | "COM1"
                        | "COM2"
                        | "COM3"
                        | "COM4"
                        | "COM5"
                        | "COM6"
                        | "COM7"
                        | "COM8"
                        | "COM9"
                        | "LPT1"
                        | "LPT2"
                        | "LPT3"
                        | "LPT4"
                        | "LPT5"
                        | "LPT6"
                        | "LPT7"
                        | "LPT8"
                        | "LPT9"
                ) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round12_fold_supplement_covers_math_squared_and_letterlike() {
        // Mathematical bold/double-struck/sans letters and digits, squared
        // capitals, and letterlike symbols fold to the reserved name.
        assert!(is_reserved_video_host_path("__\u{1D42F}ideo_host__.html"));
        assert!(is_reserved_video_host_path(
            "__\u{1D42F}\u{1D422}deo_host__.html"
        ));
        assert!(is_reserved_video_host_path("__video_\u{1D5DB}ost__.html"));
        assert!(is_reserved_video_host_path("__\u{1F185}ideo_host__.html"));
        assert!(is_reserved_video_host_path("__\u{1F165}ideo_host__.html"));
        assert!(is_reserved_video_host_path("__vid\u{212F}o_host__.html"));
        // Fold-first segment filtering: a segment that only folds to `.`
        // (ideographic full stop) is dropped before counting segments.
        assert!(is_reserved_video_host_path("\u{3002}/__video_host__.html"));
        // Folded comma-only segments drop like the dot segment above
        // (ASCII `,` and fullwidth `，` U+FF0C alike), mirroring the
        // VFS sanitizer's comma-segment drop.
        assert!(is_reserved_video_host_path(",/__video_host__.html"));
        assert!(is_reserved_video_host_path("\u{FF0C}/__video_host__.html"));
        assert!(is_reserved_video_host_path(" ,/__video_host__.html"));
        // Leading folded backslash (small-form) trims like a slash.
        assert!(is_reserved_video_host_path("\u{FE68}__video_host__.html"));
        // The shared fold_case gained math/squared folds in the crates
        // round-12 fix and negative-circled capitals in round 14
        // (delegation suffices for those now); the local supplement
        // covers any remaining forms.
        assert_eq!(truongpaper_we_formats::fold_case("\u{1D42F}"), "v");
        assert_eq!(truongpaper_we_formats::fold_case("\u{1F165}"), "v");
    }

    #[test]
    fn round18_reserved_host_dot_leaders_and_dot_runs() {
        // Every multi-dot leader folds to the reserved name's single dot
        // (mirroring the VFS open_asset reserved-compare).
        for leader in ['\u{2025}', '\u{2026}', '\u{FE19}', '\u{FE30}', '\u{22EF}'] {
            assert!(
                is_reserved_video_host_path(&format!("__video_host__{leader}html")),
                "{leader:?}"
            );
        }
        // Literal dot runs collapse to one dot.
        assert!(is_reserved_video_host_path("__video_host__..html"));
        assert!(is_reserved_video_host_path("__video_host__...html"));
        assert!(is_reserved_video_host_path("__video_host__....html"));
        // A longer extension after the collapsed dot is not the page.
        assert!(!is_reserved_video_host_path("__video_host__..htmll"));
        assert!(!is_reserved_video_host_path("__video_host__..png"));
    }

    #[test]
    fn round19_project_paths_use_vfs_dot_leader_folding() {
        // `…` (U+2026) folds to `...` downstream: a lone segment is
        // trailing-dot junk and rejects; `︰` (U+FE30) folds to `:`
        // downstream and rejects as an ADS colon. Both were accepted
        // by the reserved-name single-dot supplement.
        assert_eq!(web_wallpaper_url("\u{2026}/index.html"), None);
        assert_eq!(web_wallpaper_url("\u{FE30}index.html"), None);
        assert_eq!(web_wallpaper_url("a\u{FE30}b/index.html"), None);
        // `⋯` (U+22EF) is unfolded downstream and serves: a segment
        // carrying it must not reject here.
        assert!(web_wallpaper_url("a\u{22EF}/index.html").is_some());
        // A mid-segment ellipsis is ordinary name text downstream.
        assert!(web_wallpaper_url("a\u{2026}b/index.html").is_some());
        // The two-dot leader stays a traversal segment.
        assert_eq!(web_wallpaper_url("\u{2025}/index.html"), None);
        assert_eq!(web_wallpaper_url("\u{FE19}/index.html"), None);
    }

    #[test]
    fn round12_project_paths_reject_nul_and_dos_devices() {
        assert_eq!(web_wallpaper_url("a\0b/index.html"), None);
        assert_eq!(web_wallpaper_url("CON/index.html"), None);
        assert_eq!(web_wallpaper_url("com1.txt"), None);
        assert_eq!(web_wallpaper_url("COM\u{00B9}/index.html"), None);
        assert_eq!(web_wallpaper_url("lpt9.dat/x.html"), None);
        assert_eq!(web_wallpaper_url("aux.html"), None);
        assert_eq!(web_wallpaper_url(".CON/index.html"), None);
        assert!(web_wallpaper_url("console/index.html").is_some());
        assert!(web_wallpaper_url("com10/index.html").is_some());
    }

    #[test]
    fn round34_iframe_inverse_restores_bbox_min_term() {
        // Forward CSS mapping (independent of the JS inverse):
        // screen = layout + origin + R*(local-origin) + t, and the
        // bounding rect is the AABB of the transformed corners. The
        // inverse under test is the exact expression emitted in the
        // cursor JS (bbox-min term restored; translation cancels).
        let js = cursor_event_js(WebCursorEventKind::Move, 0.0, 0.0).unwrap();
        assert!(js.contains("(m[0]<0?m[0]*W:0)+(m[2]<0?m[2]*H:0)"), "{js}");
        assert!(js.contains("x-r.left+mnx-m[0]*ox-m[2]*oy"), "{js}");
        assert!(js.contains("y-r.top+mny-m[1]*ox-m[3]*oy"), "{js}");
        assert!(!js.contains("x-r.left-ox-m[4]"), "{js}");

        let (w, h) = (400.0f64, 300.0f64);
        let (layout_x, layout_y) = (137.0f64, 89.0f64);
        let round_trip = |m: [f64; 6], ox: f64, oy: f64, local: (f64, f64)| {
            let fwd = |p: (f64, f64)| {
                (
                    layout_x + ox + m[0] * (p.0 - ox) + m[2] * (p.1 - oy) + m[4],
                    layout_y + oy + m[1] * (p.0 - ox) + m[3] * (p.1 - oy) + m[5],
                )
            };
            let corners = [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)];
            let left = corners
                .iter()
                .map(|&c| fwd(c).0)
                .fold(f64::INFINITY, f64::min);
            let top = corners
                .iter()
                .map(|&c| fwd(c).1)
                .fold(f64::INFINITY, f64::min);
            let (sx, sy) = fwd(local);
            let det = m[0] * m[3] - m[1] * m[2];
            let mnx = (if m[0] < 0.0 { m[0] * w } else { 0.0 })
                + (if m[2] < 0.0 { m[2] * h } else { 0.0 });
            let mny = (if m[1] < 0.0 { m[1] * w } else { 0.0 })
                + (if m[3] < 0.0 { m[3] * h } else { 0.0 });
            let dx = sx - left + mnx - m[0] * ox - m[2] * oy;
            let dy = sy - top + mny - m[1] * ox - m[3] * oy;
            (
                ox + (m[3] * dx - m[2] * dy) / det,
                oy + (-m[1] * dx + m[0] * dy) / det,
            )
        };
        let cases: [([f64; 6], f64, f64); 5] = [
            // scale(.5) about the center.
            ([0.5, 0.0, 0.0, 0.5, 0.0, 0.0], w / 2.0, h / 2.0),
            // Pure translation.
            ([1.0, 0.0, 0.0, 1.0, 100.0, -40.0], w / 2.0, h / 2.0),
            // scale(.5) center + translation.
            ([0.5, 0.0, 0.0, 0.5, 30.0, 12.0], w / 2.0, h / 2.0),
            // rotate(90deg) about the center.
            ([0.0, 1.0, -1.0, 0.0, 0.0, 0.0], w / 2.0, h / 2.0),
            // rotate(30deg) + non-uniform scale + translation, corner origin.
            (
                [0.866 * 1.3, 0.5 * 1.3, -0.5 * 0.7, 0.866 * 0.7, -25.0, 61.0],
                0.0,
                0.0,
            ),
        ];
        for (m, ox, oy) in cases {
            for local in [(0.0, 0.0), (w, h), (123.0, 45.0), (w / 2.0, h / 2.0)] {
                let back = round_trip(m, ox, oy, local);
                assert!(
                    (back.0 - local.0).abs() < 1e-9 && (back.1 - local.1).abs() < 1e-9,
                    "m={m:?} origin=({ox},{oy}) local={local:?} back={back:?}"
                );
            }
        }
    }
}
