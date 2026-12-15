//! Source-level compatibility fixes for the HLSL-flavoured GLSL that Wallpaper Engine shaders are
//! written in. Wallpaper Engine's own compiler is lenient about things `naga`'s GLSL front end
//! rejects; this module rewrites the offending constructs before translation:
//!
//! - user functions that share a name with one of our preamble macros (`float log10(float x)`);
//! - a local variable named `main`;
//! - object-like numeric macros with a trailing semicolon (`#define mask 1.0;`);
//! - unsized local array aliases (`float spectrum[] = g_AudioSpectrum16Left;`);
//! - `const` declarations that depend on uniforms, which GLSL treats as non-constant;
//! - arithmetic on comparison results (`(depth < limit) * 6.0`), which HLSL converts to float;
//! - mixed-width arguments to `mix` / `step` / `clamp` / ... (HLSL truncates to the shortest
//!   vector), through an overload set that is only added when the plain translation fails.
// The `re!` macro caches each pattern in a `OnceLock`, so compiling inside loops is a one-off.
#![allow(clippy::regex_creation_in_loops)]

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

macro_rules! re {
    ($pattern:expr) => {{
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new($pattern).expect("valid regex"))
    }};
}

/// Strips brace-less substatement headers (`else`, `do`, `if (…)` —
/// including `else if (…)` chains) and `case …:`/`default:` labels
/// from the front of `s`, leaving the substatement itself. Used wherever a statement/declaration is read
/// after an optional header: without it the header token (`else`,
/// `if(c)`) masquerades as the statement's first token and typed
/// analyses (declaration types, target typing) miss the statement.
pub(crate) fn strip_braceless_prefix(mut s: &str) -> &str {
    loop {
        let t = s.trim_start();
        let word_end = t
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(t.len());
        let word = &t[..word_end];
        if matches!(word, "else" | "do") {
            s = &t[word_end..];
            continue;
        }
        // `case <expr>:` / `default:` labels are statement boundaries
        // too: `case 1: d = w;` must read the assignment after the
        // label, not the label as its first token (the grouped/typed
        // segment scans missed same-line declarators after a label).
        if word == "case" {
            let rest = &t[word_end..];
            let mut depth = 0i32;
            let mut label_end = None;
            for (off, ch) in rest.char_indices() {
                match ch {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth -= 1,
                    ':' if depth <= 0 => {
                        label_end = Some(off);
                        break;
                    }
                    _ => {}
                }
            }
            if let Some(sep) = label_end {
                s = &rest[sep + 1..];
                continue;
            }
            return t;
        }
        if word == "default" {
            let after = t[word_end..].trim_start();
            if let Some(rest) = after.strip_prefix(':') {
                s = rest;
                continue;
            }
        }
        if matches!(word, "if" | "for" | "while" | "switch") {
            let after = t[word_end..].trim_start();
            if let Some(rest) = after.strip_prefix('(') {
                let open = t.len() - rest.len() - 1;
                if let Some(close) = matching_close_paren(t, open) {
                    let _ = rest;
                    s = &t[close + 1..];
                    continue;
                }
            }
        }
        return t;
    }
}

/// If `s` (trimmed) starts with a balanced `layout(…)` qualifier,
/// returns the text after it; otherwise `None`. Declaration scans
/// that re-read a statement's type/storage token must skip layout
/// prefixes (`layout(location = 0) in vec4 v;`) instead of reading
/// `layout` as the token.
pub(crate) fn skip_layout_prefix(s: &str) -> Option<&str> {
    let t = s.trim_start();
    let rest = t.strip_prefix("layout")?;
    // Word boundary: `layouted` is an identifier, not the qualifier.
    if rest
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let after = rest.trim_start();
    if !after.starts_with('(') {
        return None;
    }
    let open = t.len() - after.len();
    let close = matching_close_paren(t, open)?;
    Some(&t[close + 1..])
}

/// The `N` of the first `location = N` entry in `prefix`'s
/// `layout(…)` qualifiers, if it is a plain decimal literal.
/// Non-decimal values (macros, hex, expressions like `1 + 2`) and
/// decimals overflowing `i64` are NOT locations we can renumber:
/// the old leading-digit-run parse read `0x10` as 0 and `1 + 2` as 1.
fn layout_location_value(prefix: &str) -> Option<i64> {
    match layout_location_state(prefix) {
        LayoutLocation::Decimal(n) => Some(n),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayoutLocation {
    /// No `location` entry at all.
    None,
    /// A plain decimal `location = N` that fits `i64`.
    Decimal(i64),
    /// A `location` entry whose value is non-decimal (macro/hex/expr)
    /// or overflows `i64`: renumbering must bail to verbatim.
    NonDecimal,
}

/// Classifies the first `location` entry in `prefix`'s `layout(…)`
/// qualifiers (see [`layout_location_value`]).
fn layout_location_state(prefix: &str) -> LayoutLocation {
    let mut i = 0usize;
    let bytes = prefix.as_bytes();
    while i < bytes.len() {
        let at_word = prefix[i..].starts_with("layout")
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'));
        if at_word {
            let after_kw = &prefix[i + 6..];
            let skipped = after_kw.len() - after_kw.trim_start().len();
            let paren_at = i + 6 + skipped;
            if prefix[paren_at..].starts_with('(') {
                if let Some(close) = matching_close_paren(prefix, paren_at) {
                    let inner = &prefix[paren_at + 1..close];
                    for entry in split_top_level(inner) {
                        let entry = entry.trim();
                        let mut words =
                            entry.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
                        if words.next() == Some("location") {
                            let value = entry.split_once('=').map(|(_, v)| v.trim()).unwrap_or("");
                            return parse_decimal_location(value);
                        }
                    }
                    i = close + 1;
                    continue;
                }
            }
        }
        i += prefix[i..].chars().next().map(char::len_utf8).unwrap_or(1);
    }
    LayoutLocation::None
}

/// Strict decimal parse for a `location` value: optional `-`, then
/// digits only, checked `i64` (overflow is `NonDecimal`, like hex and
/// macro/expr spellings).
fn parse_decimal_location(value: &str) -> LayoutLocation {
    let digits = value.strip_prefix('-').unwrap_or(value);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return LayoutLocation::NonDecimal;
    }
    match value.parse::<i64>() {
        Ok(n) => LayoutLocation::Decimal(n),
        Err(_) => LayoutLocation::NonDecimal,
    }
}

/// `prefix` with its `layout(location = …)` entry renumbered to
/// `new_location` (other layout entries and all other qualifiers kept;
/// any further location entries are dropped so continuator lines never
/// duplicate a location). Used when a grouped declaration carrying
/// `layout(location = N)` is split into per-declarator lines: the first
/// line keeps `N`, continuators get `N+1`, `N+2`, … instead of losing
/// their location entirely.
fn renumber_location_layout_prefix(prefix: &str, new_location: i64) -> String {
    let bytes = prefix.as_bytes();
    let mut out = String::with_capacity(prefix.len());
    let mut i = 0usize;
    let mut renumbered = false;
    while i < bytes.len() {
        let at_word = prefix[i..].starts_with("layout")
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'));
        if at_word {
            let after_kw = &prefix[i + 6..];
            let skipped = after_kw.len() - after_kw.trim_start().len();
            let paren_at = i + 6 + skipped;
            if prefix[paren_at..].starts_with('(') {
                if let Some(close) = matching_close_paren(prefix, paren_at) {
                    let inner = &prefix[paren_at + 1..close];
                    let mut kept: Vec<String> = Vec::new();
                    for entry in split_top_level(inner) {
                        let entry = entry.trim();
                        let is_location = entry
                            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                            .next()
                            .is_some_and(|w| w == "location");
                        if is_location {
                            if !renumbered {
                                kept.push(format!("location = {new_location}"));
                                renumbered = true;
                            }
                        } else {
                            kept.push(entry.to_string());
                        }
                    }
                    if !kept.is_empty() {
                        out.push_str(&format!("layout({})", kept.join(", ")));
                    }
                    i = close + 1;
                    continue;
                }
            }
        }
        let ch_len = prefix[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        out.push_str(&prefix[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// Locations one declarator of `ty` occupies: matrix types take one
/// location per column, everything else one.
fn type_location_columns(ty: &str) -> i64 {
    for prefix_name in ["mat", "imat", "umat", "bmat"] {
        if let Some(rest) = ty.strip_prefix(prefix_name) {
            if let Some(d) = rest.chars().next().and_then(|c| c.to_digit(10)) {
                return d as i64;
            }
        }
    }
    for prefix_name in ["float", "int", "uint", "bool"] {
        if let Some(rest) = ty.strip_prefix(prefix_name) {
            let b = rest.as_bytes();
            if b.len() == 3
                && b[0].is_ascii_digit()
                && (1..=4).contains(&(b[0] - b'0'))
                && b[1] == b'x'
                && b[2].is_ascii_digit()
            {
                return (b[0] - b'0') as i64;
            }
        }
    }
    1
}

/// Array elements one declarator occupies, from the literal sizes of
/// its bracket groups in the declarator head (before any `=`):
/// `v[2][3]` → 6. A group that is unsized (`[]`) or non-literal
/// (macro/expr) counts as 1 element — a location count for an unsized
/// array is unknowable, so only the observed literal sizes advance
/// the grouped-split renumbering (columns only otherwise).
fn declarator_array_elements(seg: &str) -> i64 {
    let head = seg.split('=').next().unwrap_or(seg);
    let bytes = head.as_bytes();
    let mut total: i64 = 1;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'[' {
            i += 1;
            continue;
        }
        let mut depth = 0i32;
        let mut j = i;
        while j < bytes.len() {
            match bytes[j] {
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        let inner = head[i + 1..j].trim();
        if let Ok(n) = inner.parse::<i64>() {
            if n > 0 {
                total = total.saturating_mul(n);
            }
        }
        i = j + 1;
    }
    total.max(1)
}

/// Strips `//` and `/* */` comments (string-aware: comment markers
/// inside a string literal are data), preserving newlines so line
/// structure survives. Block-comment bodies collapse to one space so
/// neighbouring tokens cannot glue (`int/**/x` stays two tokens);
/// line-comment bodies vanish to the newline. Used by the
/// declaration/brace scans, which previously stripped only `//` and
/// counted braces/declarations inside block comments as code.
pub(crate) fn strip_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                // Copy the string literal verbatim (escapes honoured).
                let start = i;
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => i += 2,
                        b'"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
                out.push_str(&src[start..i.min(src.len())]);
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                out.push(' ');
                while i < bytes.len() {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                        i += 1;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        i += 2;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            _ => {
                let ch_len = src[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                out.push_str(&src[i..i + ch_len]);
                i += ch_len;
            }
        }
    }
    out
}

/// Stateful per-line variant of [`strip_comments`] for the main
/// fixup loop's brace-depth accounting: carries an unterminated
/// block comment (or string) across lines via `in_block_comment`,
/// so braces on continuation lines of a `/* … */` spanning lines
/// are not counted as code. `//` comments end at the newline inside
/// the given text as usual.
fn strip_comments_line_stateful(text: &str, in_block_comment: &mut bool) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if *in_block_comment {
            if b == b'\n' {
                out.push('\n');
                i += 1;
            } else if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                *in_block_comment = false;
                out.push(' ');
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_string {
            let ch_len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            out.push_str(&text[i..i + ch_len]);
            match b {
                b'\\' => {
                    i += ch_len;
                    if i < bytes.len() {
                        let esc_len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                        out.push_str(&text[i..i + esc_len]);
                        i += esc_len;
                    }
                }
                b'"' => {
                    in_string = false;
                    i += ch_len;
                }
                _ => i += ch_len,
            }
            continue;
        }
        match b {
            b'"' => {
                in_string = true;
                out.push('"');
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                *in_block_comment = true;
                out.push(' ');
                i += 2;
            }
            _ => {
                let ch_len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                out.push_str(&text[i..i + ch_len]);
                i += ch_len;
            }
        }
    }
    out
}

/// Byte-preserving masked variant of [`strip_comments_line_stateful`]:
/// comment and string-literal bytes become spaces (newlines kept), code
/// bytes verbatim, so regex match offsets on the mask are valid offsets
/// into the original line. Used where a scan both ignores comments and
/// slices the raw line at match positions (function-header detection).
fn mask_comments_line_stateful(text: &str, in_block_comment: &mut bool) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let (mut i, mut in_line_comment, mut in_string) = (0usize, false, false);
    while i < bytes.len() {
        let b = bytes[i];
        if *in_block_comment {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                out.push(b' ');
                out.push(b' ');
                *in_block_comment = false;
                i += 2;
            } else {
                out.push(if b == b'\n' { b'\n' } else { b' ' });
                i += 1;
            }
            continue;
        }
        if in_line_comment {
            out.push(if b == b'\n' { b'\n' } else { b' ' });
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_string {
            out.push(b' ');
            match b {
                b'\\' => {
                    if i + 1 < bytes.len() {
                        out.push(b' ');
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                b'"' | b'\n' => {
                    in_string = false;
                    i += 1;
                }
                _ => i += 1,
            }
            continue;
        }
        match b {
            b'"' => {
                out.push(b' ');
                in_string = true;
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                out.push(b' ');
                out.push(b' ');
                in_line_comment = true;
                i += 2;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                out.push(b' ');
                out.push(b' ');
                *in_block_comment = true;
                i += 2;
            }
            _ => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Preamble macros that a shader may legitimately re-define as functions.
const PREAMBLE_NAMES: &[&str] = &[
    "log10", "saturate", "fmod", "mul", "ddx", "ddy", "atan2", "frac", "lerp",
];

/// Joins wrapped `const` declarations onto their first physical line
/// (continuation lines blanked, line count preserved) for the main
/// fixup loop below: its const conversion regexes are same-line only
/// (`[^;]+?;` per segment), so `const float k =\n u_x;` escaped
/// conversion entirely — a global non-constant `const` at depth 0
/// then reached naga verbatim. Joining runs until the terminating
/// `;` (masked detection) or a `#directive` line (never folded);
/// joined text is the comment-masked code of the span (a `//` on the
/// starter line would otherwise swallow the joined continuations).
fn join_wrapped_const_decls(body: &str) -> String {
    let masked = strip_comments(body);
    let physical: Vec<&str> = body.lines().collect();
    let masked_lines: Vec<&str> = masked.lines().collect();
    if physical.len() != masked_lines.len() {
        return body.to_string();
    }
    let const_head_wrapped = |line: &str| -> bool {
        let anchored = re!(r"^\s*(?:(?:static|highp|mediump|lowp)\s+)*const\s+(?:(?:static|highp|mediump|lowp)\s+)*\w+\s*")
            .find(line)
            .map(|m| m.end());
        let prefixed = re!(r"^(?:.*?[;{})]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{}]*?:|\s*default\s*:)(?:\s*)(?:(?:static|highp|mediump|lowp)\s+)*const\s+(?:(?:static|highp|mediump|lowp)\s+)*\w+\s*")
            .find(line)
            .map(|m| m.end());
        [anchored, prefixed]
            .into_iter()
            .flatten()
            .any(|end| !line[end..].contains(';'))
    };
    let mut out_lines: Vec<String> = Vec::with_capacity(physical.len());
    let mut i = 0usize;
    while i < physical.len() {
        if const_head_wrapped(masked_lines[i]) {
            let mut acc = masked_lines[i].trim_end().to_string();
            let mut j = i + 1;
            while j < physical.len() {
                let cont_masked = masked_lines[j];
                if cont_masked.trim().starts_with('#') {
                    break;
                }
                let terminated = cont_masked.contains(';');
                acc.push(' ');
                acc.push_str(cont_masked.trim());
                j += 1;
                if terminated {
                    break;
                }
            }
            out_lines.push(acc);
            for _ in i + 1..j {
                out_lines.push(String::new());
            }
            i = j;
        } else {
            out_lines.push(physical[i].to_string());
            i += 1;
        }
    }
    out_lines.join("\n")
}

/// Whether `tok` is a sampler-family declaration type token for the
/// shadow scan (`sampler2D`, `isamplerCubeArray`, HLSL `Texture2D`, …):
/// a macro-named sampler declarator (`uniform sampler2D k;`) shadows
/// the macro exactly like a numeric declaration does.
fn is_sampler_decl_type(tok: &str) -> bool {
    // Standalone-token boundary: the token must be a bare identifier.
    // A fused call spelling (`texture2D(s,`, `texture(k)`) carries `(`/`,`
    // in the whitespace token and is a call head, not a declaration type
    // — accepting it made the following argument read as a declarator
    // name and shadow an active macro it never declared.
    if tok.is_empty() || !tok.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    (tok.starts_with("sampler") && tok.len() > "sampler".len())
        || (tok.starts_with("isampler") && tok.len() > "isampler".len())
        || (tok.starts_with("usampler") && tok.len() > "usampler".len())
        || (tok.starts_with("Texture") && tok.len() > "Texture".len())
        || (tok.starts_with("texture") && tok.len() > "texture".len())
}

/// Whether `tok` is a declaration type token for the shadow scan
/// (scalar/vector/matrix spellings incl. the `*1` aliases and `*m*`
/// matrix forms, plus `void` for function names). Custom declarator
/// types — struct names and typedef aliases collected from the
/// struct/typedef tables (`known_types`), and sampler-family types —
/// are declaration starters too: `S k;` / `myf k;` / `sampler2D k;`
/// shadow an active macro `k` just like `float k;` does.
fn is_shadow_decl_type(tok: &str, known_types: &HashSet<String>) -> bool {
    matches!(
        tok,
        "void"
            | "float"
            | "int"
            | "uint"
            | "bool"
            | "float1"
            | "int1"
            | "uint1"
            | "bool1"
            | "vec2"
            | "vec3"
            | "vec4"
            | "ivec2"
            | "ivec3"
            | "ivec4"
            | "uvec2"
            | "uvec3"
            | "uvec4"
            | "bvec2"
            | "bvec3"
            | "bvec4"
            | "float2"
            | "float3"
            | "float4"
            | "int2"
            | "int3"
            | "int4"
            | "uint2"
            | "uint3"
            | "uint4"
            | "bool2"
            | "bool3"
            | "bool4"
            | "mat2"
            | "mat3"
            | "mat4"
    ) || crate::shader_preprocessor::parse_matrix_dims(tok).is_some()
        || is_sampler_decl_type(tok)
        || known_types.contains(tok)
}

/// Text after any leading qualifiers and a balanced `layout(…)`
/// prefix (either may repeat, in any order).
fn skip_shadow_quals(mut rest: &str) -> &str {
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("layout") {
            let after = after.trim_start();
            if let Some(close) = after.strip_prefix('(').and_then(|inner| {
                let mut depth = 1i32;
                inner.char_indices().find_map(|(i, c)| {
                    match c {
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                return Some(i);
                            }
                        }
                        _ => {}
                    }
                    None
                })
            }) {
                rest = after[close + 2..].trim_start();
                continue;
            }
        }
        let first = rest.split_whitespace().next().unwrap_or("");
        if matches!(
            first,
            "static"
                | "const"
                | "highp"
                | "mediump"
                | "lowp"
                | "flat"
                | "smooth"
                | "centroid"
                | "noperspective"
                | "sample"
                | "inline"
                | "extern"
                | "uniform"
                | "in"
                | "out"
                | "inout"
                | "varying"
                | "attribute"
        ) && rest.len() > first.len()
        {
            rest = rest[first.len()..].trim_start();
            continue;
        }
        return rest;
    }
}

/// The declarator name of a `<type> <name>…` head in `text`, if the
/// head token is a declaration type: `float k = …` / `vec2 m[3]` /
/// `float k)` (a parameter tail) all yield their name; a call tail
/// (`float(k)`, `k`) yields `None` because the type token is fused
/// with its `(` or absent.
fn shadow_head_name(text: &str, known_types: &HashSet<String>) -> Option<String> {
    let rest = skip_shadow_quals(text);
    let mut toks = rest.split_whitespace();
    let ty = toks.next()?;
    // `struct S <name>`: the declarator follows the known struct name.
    if ty == "struct" {
        let struct_name = toks.next()?;
        if !known_types.contains(struct_name) {
            return None;
        }
        let name_tok = toks.next()?;
        let name: String = name_tok
            .trim_start_matches('*')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        return (!name.is_empty()).then_some(name);
    }
    if !is_shadow_decl_type(ty, known_types) {
        return None;
    }
    let name_tok = toks.next()?;
    let name: String = name_tok
        .trim_start_matches('*')
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (!name.is_empty()).then_some(name)
}

/// Carried brace-kind state for the shadow scan: which enclosing
/// braces are struct-definition braces, whether a `struct` keyword is
/// awaiting its `{`, and whether the segment about to be scanned
/// directly follows a struct-definition `}` (its declarator list —
/// `struct S { … } k;` / `} k;` on the closing line — declares the
/// bare names there, with no type token of their own).
#[derive(Clone, Default)]
struct ShadowBraceState {
    /// One entry per open brace: `true` for a struct-definition brace.
    kinds: Vec<bool>,
    /// A `struct` keyword seen whose `{` has not arrived yet (the
    /// header may wrap onto the next line).
    struct_pending: bool,
    /// The previous delimiter closed a struct definition: the next
    /// segment is its declarator list.
    after_struct_close: bool,
    /// A declaration type ended the previous line with no declarator
    /// yet (`float` / `float *`): the next segment is its declarator
    /// list (`float\n flag;` declares `flag`).
    pending_decl_type: bool,
    /// A grouped declaration ended the previous line at a top-level
    /// comma: following segments are continuator declarators until
    /// the terminating `;` (`float a,\n flag;` declares `flag`).
    pending_decl_continuation: bool,
}

/// Segments of `masked` split at `;`/`{`/`}`, each with the delimiter
/// that terminated it (`None` for the unterminated tail).
fn shadow_segment_spans(masked: &str) -> Vec<(&str, Option<char>)> {
    let mut spans = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in masked.char_indices() {
        if matches!(ch, ';' | '{' | '}') {
            spans.push((&masked[start..idx], Some(ch)));
            start = idx + ch.len_utf8();
        }
    }
    spans.push((&masked[start..], None));
    spans
}

/// Advances `state` over one segment and its terminating delimiter,
/// returning whether the segment directly followed a struct close.
/// A `)` clears a pending `struct` (a parameter/instance use like
/// `f(struct S x)` never reaches a struct brace), as does a `;`
/// (a brace-less `struct S k;` declaration).
fn shadow_advance_segment(state: &mut ShadowBraceState, seg: &str, delim: Option<char>) -> bool {
    let after_struct_close = state.after_struct_close;
    // An unterminated tail (`None` — the segment runs to the end of
    // the line) does not consume the flag: the declarator list after
    // a struct close may continue on the next line (`}` at end of
    // line, then `k, m;`), and consuming it on the empty/partial
    // tail lost every following declarator.
    if delim.is_some() {
        state.after_struct_close = false;
    }
    let mut word = String::new();
    for ch in seg.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            word.push(ch);
        } else {
            if word == "struct" {
                state.struct_pending = true;
            }
            word.clear();
            if ch == ')' {
                state.struct_pending = false;
            }
        }
    }
    match delim {
        Some('{') => {
            state.kinds.push(state.struct_pending);
            state.struct_pending = false;
        }
        Some('}') => {
            state.after_struct_close = state.kinds.pop().unwrap_or(false);
            state.struct_pending = false;
        }
        Some(';') => state.struct_pending = false,
        _ => {}
    }
    after_struct_close
}

/// Whether `seg` ends at a comma at bracket depth 0 (a grouped
/// declaration's continuator separator, not a comma inside an
/// initializer's parens/brackets).
fn seg_ends_top_level_comma(seg: &str) -> bool {
    let t = seg.trim_end();
    if !t.ends_with(',') {
        return false;
    }
    let mut depth = 0i32;
    for ch in t[..t.len() - 1].chars() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
    }
    depth <= 0
}

/// Names declared by `masked` (one finished output line, comments and
/// strings masked) that are in `active`: statement-head declarations
/// (grouped declarators included), function parameters and
/// for-init declarators (the declaration tails after each `(`, and
/// the declarator list after a struct-definition `}`).
fn shadow_decl_names(
    masked: &str,
    active: &HashSet<String>,
    known_types: &HashSet<String>,
    state: &mut ShadowBraceState,
) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let note = |name: &str, found: &mut Vec<String>| {
        if active.contains(name) && !found.iter().any(|n| n == name) {
            found.push(name.to_string());
        }
    };
    // Declarator name of a typeless continuator part (`b` in
    // `float f(float a, b)`, `m = 1` in `for (float k = 0, m = 1; …)`):
    // a bare declarator head only — a leading identifier whose next
    // char is not `(` (a call), `.` (a member access) or an operator
    // other than `=`/`[` (assignment/decl tails keep their name).
    let bare_declarator_name = |part: &str| -> Option<String> {
        let rest = skip_shadow_quals(strip_braceless_prefix(part.trim()));
        let rest = rest.trim_start_matches('*').trim_start();
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty()
            || matches!(
                name.as_str(),
                "return"
                    | "if"
                    | "else"
                    | "while"
                    | "for"
                    | "do"
                    | "switch"
                    | "case"
                    | "default"
                    | "break"
                    | "continue"
                    | "true"
                    | "false"
            )
        {
            return None;
        }
        let after = rest[name.len()..].trim_start();
        if after.starts_with('(') || after.starts_with('.') {
            return None;
        }
        Some(name)
    };
    for (seg, delim) in shadow_segment_spans(masked) {
        let after_struct_close = state.after_struct_close;
        // Wrapped declaration carried from the previous line: a lone
        // type (`float\n flag;`) or a comma-ended grouped list
        // (`float a,\n flag;`) — see `pending_decl_type` /
        // `pending_decl_continuation` on `ShadowBraceState`.
        let apply_pending_type = state.pending_decl_type;
        let apply_pending_continuation = state.pending_decl_continuation;
        let mut seg_decl_head = false;
        let mut seg_decl_type_only = false;
        // Statement head: `<type> <declarators>` up to any `(` (a
        // function name) — grouped lists split per declarator.
        // Brace-less prefixes (`else float k;`, `if (c) float k;`,
        // `case 1: float k;`, `default: float k;`) are stripped
        // first, or the header token reads as the statement's type.
        let rest = skip_shadow_quals(strip_braceless_prefix(seg));
        let mut toks = rest.split_whitespace();
        if let Some(ty) = toks.next() {
            // `struct S <declarators>` with a known struct name.
            let decl_rest: Option<&str> = if ty == "struct" {
                let after_ty = rest[ty.len()..].trim_start();
                let sname_end = after_ty
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after_ty.len());
                let sname = &after_ty[..sname_end];
                known_types
                    .contains(sname)
                    .then_some(after_ty[sname_end..].trim_start())
            } else if is_shadow_decl_type(ty, known_types) && rest.len() > ty.len() {
                Some(rest[ty.len()..].trim_start())
            } else {
                None
            };
            if let Some(decl_rest) = decl_rest {
                seg_decl_head = true;
                // Type-only head (`float *`, `struct S` with the
                // declarator wrapped to the next line): nothing to
                // note yet, but the type carries across the line end.
                if decl_rest.trim().trim_start_matches('*').trim().is_empty() {
                    seg_decl_type_only = true;
                }
                // Do NOT truncate at the first `(`: a grouped
                // continuator after a paren initializer
                // (`float a = f(1), b;`, `vec2 v = vec2(1.0), w;`)
                // would be lost — `split_top_level` already keeps
                // each declarator (paren interiors intact) as one
                // part, and a function declarator still yields its
                // leading name.
                let decl_text = decl_rest;
                for part in split_top_level(decl_text) {
                    let part = part.trim().trim_start_matches('*').trim_start();
                    let name: String = part
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    if !name.is_empty() {
                        note(&name, &mut found);
                    }
                }
            } else if is_shadow_decl_type(ty, known_types) {
                // Lone type token on the line (`float` alone, the
                // declarator wrapped): `decl_rest` above requires a
                // following token, so detect the bare type here.
                let after_ty = rest[ty.len()..].trim();
                if after_ty.is_empty() || after_ty.chars().all(|c| c == '*') {
                    seg_decl_type_only = true;
                }
            }
        }
        // Wrapped declaration resumed: the carried type's declarator
        // list, or a grouped continuator list, heads this segment
        // with bare declarator names (no type token of their own).
        if !seg.trim().is_empty() && apply_pending_type && !seg_decl_head {
            for part in split_top_level(seg) {
                // A resumed typed declarator (`float b)` after a
                // paren-wrapped `float\n` head) names its declarator,
                // not its type — shadow_head_name first, bare head else.
                if let Some(name) = shadow_head_name(part, known_types) {
                    note(&name, &mut found);
                    continue;
                }
                let part = part.trim().trim_start_matches('*').trim_start();
                let name: String = part
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    note(&name, &mut found);
                }
            }
        } else if !seg.trim().is_empty() && apply_pending_continuation && !seg_decl_head {
            for part in split_top_level(seg) {
                if let Some(name) = bare_declarator_name(part) {
                    note(&name, &mut found);
                }
            }
        }
        // Declarator list directly after a struct-definition `}`:
        // `struct S { … } k, m;` (same line, or `} k;` on the closing
        // line of a multi-line definition) declares the bare names
        // there — the head parse above sees no type token in this
        // segment, so without this recognizer a macro-named instance
        // never got its `#undef`. Only the segment immediately after
        // a STRUCT close counts; after any other `}` the same bare
        // name is an assignment/expression, not a declaration.
        if after_struct_close {
            for part in split_top_level(seg) {
                let rest = skip_shadow_quals(strip_braceless_prefix(part.trim()));
                let rest = rest.trim_start_matches('*').trim_start();
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    note(&name, &mut found);
                }
            }
        }
        // Declaration tails inside each parenthesised group: function
        // parameters and for-init heads. A call argument never matches
        // (no `<type> <name>` head, and typeless continuators only
        // inherit after a typed head in the SAME group). Groups are
        // read to their matching `)` when present (a nested call in
        // an initializer must not leak its arguments into the outer
        // list); an unclosed group (a `for(…;…)` init segment cut at
        // its `;`) reads to the segment end, as before.
        let mut open_at = 0usize;
        // Wrapped-parameter carry evidence from UNCLOSED groups (a
        // parameter list wrapped across lines): a typed head inside
        // the group arms typeless continuators on the next line, a
        // trailing comma at the group's own level arms them too, and
        // a type-only last part arms the declarator list. The
        // statement-level carry below only saw top-level commas and
        // statement-head types, so `void f(float a,\n b)` never armed
        // `b` (and `void f(float\n a)` never armed `a`).
        let mut paren_typed_head = false;
        let mut paren_comma_tail = false;
        let mut paren_type_only_tail = false;
        while let Some(rel) = seg[open_at..].find('(') {
            let open = open_at + rel;
            let close = matching_close_paren(seg, open);
            let inner_end = close.unwrap_or(seg.len());
            let inner = &seg[open + 1..inner_end.min(seg.len())];
            let mut inherited_type = false;
            let mut last_part = "";
            for part in split_top_level(inner) {
                last_part = part;
                if let Some(name) = shadow_head_name(part, known_types) {
                    inherited_type = true;
                    note(&name, &mut found);
                } else if inherited_type {
                    if let Some(name) = bare_declarator_name(part) {
                        note(&name, &mut found);
                    }
                }
            }
            if close.is_none() {
                if inherited_type {
                    paren_typed_head = true;
                }
                if inner.trim_end().ends_with(',') {
                    paren_comma_tail = true;
                }
                // Type-only tail part (`void f(float` / `void f(float a, float`):
                // first token a decl type with nothing after it (stars ok).
                let tail = skip_shadow_quals(strip_braceless_prefix(last_part.trim()));
                let mut tail_toks = tail.split_whitespace();
                if let Some(ty) = tail_toks.next() {
                    let rest = tail[ty.len()..].trim();
                    if is_shadow_decl_type(ty, known_types)
                        && (rest.is_empty() || rest.chars().all(|c| c == '*'))
                    {
                        paren_type_only_tail = true;
                    }
                }
            }
            open_at = open + 1;
        }
        // Carry a wrapped declaration to the next line only from an
        // unterminated tail segment (`delim == None` runs to EOL): a
        // lone type arms the declarator list, a top-level comma arms
        // continuators; any terminated segment (`;`/`{`/`}`) ends the
        // declaration and clears both. Wrapped parameter lists inside
        // parens arm through the group evidence above.
        if !seg.trim().is_empty() {
            if delim.is_none() && (seg_decl_type_only || paren_type_only_tail) {
                state.pending_decl_type = true;
                state.pending_decl_continuation = false;
            } else if delim.is_none()
                && (apply_pending_type
                    || apply_pending_continuation
                    || seg_decl_head
                    || paren_typed_head)
                // A paren comma tail arms continuators even without a
                // typed head inside the group: a declaration whose
                // initializer call wraps (`float a = f(1,\n2), b;`)
                // carries its grouped continuators across the call's
                // closing paren on the next line. The gate above still
                // requires declaration evidence, so a bare call
                // statement (`f(1,\n2);`) arms nothing. The paren tail
                // itself arms ONLY in a declaration statement
                // (`seg_decl_head`): on a segment that is merely a
                // pending-carried call (`f(1,` after a wrapped head),
                // its comma tail armed continuators and the next
                // line's call ARGUMENTS read as declarator names.
                && (seg_ends_top_level_comma(seg) || (paren_comma_tail && seg_decl_head))
            {
                state.pending_decl_type = false;
                state.pending_decl_continuation = true;
            } else {
                state.pending_decl_type = false;
                state.pending_decl_continuation = false;
            }
        }
        shadow_advance_segment(state, seg, delim);
    }
    found
}

/// Emits `#undef <name>` before the first declaration shadowing each
/// active macro in `text` (see `macro_defined_active` in
/// [`fixup_hlsl_source`]), tracking `#define`/`#undef` pieces in
/// output order. Pieces are the finished line's `\n`-separated
/// segments; the mask carries block-comment state across them.
fn undef_shadowed_macros(
    text: &str,
    active: &mut HashSet<String>,
    known_types: &HashSet<String>,
    in_block: &mut bool,
    braces: &mut ShadowBraceState,
) -> String {
    if active.is_empty() && !text.contains("#define") {
        // Still nothing to track: source `#define`s in this line are
        // picked up below only when the text carries one. The probe
        // runs on clones of the carried block-comment/brace state so
        // an early return still advances the caller's state across
        // this text (a multi-line `/* … */` must stay masked, and a
        // struct definition opened here must still be open when a
        // macro becomes active on a later line). The probe scans
        // every piece (no short-circuit) so the committed end state
        // matches the text as a whole.
        let start_in_block = *in_block;
        let start_braces = braces.clone();
        let mut probe_in_block = start_in_block;
        let mut probe_braces = start_braces.clone();
        let mut has_define = false;
        for piece in text.split('\n') {
            let masked = mask_comments_line_stateful(piece, &mut probe_in_block);
            if masked.trim_start().starts_with('#') {
                has_define = true;
                continue;
            }
            // Full segment scan, not just the brace advance: the scan
            // also commits pending-declaration carry
            // (`pending_decl_type`/`pending_decl_continuation` for a
            // wrapped `float\n flag;` / comma-ended grouped head) into
            // `probe_braces`. Advancing braces alone dropped that
            // carry on every no-macro line, so a later `#define flag`
            // line never saw the wrapped declaration shadowing it.
            // `active` is empty on this path, so no names are noted.
            let _ = shadow_decl_names(&masked, active, known_types, &mut probe_braces);
        }
        *in_block = probe_in_block;
        *braces = probe_braces;
        if !has_define {
            return text.to_string();
        }
        // The probe consumed its clones; the main pass re-scans from
        // the saved line-start state (the caller keeps the main
        // pass's end state, which the identical probe reproduced).
        let mut main_in_block = start_in_block;
        let mut main_braces = start_braces;
        let out = undef_shadowed_macros_from(
            text,
            active,
            known_types,
            &mut main_in_block,
            &mut main_braces,
        );
        *in_block = main_in_block;
        *braces = main_braces;
        return out;
    }
    undef_shadowed_macros_from(text, active, known_types, in_block, braces)
}

fn undef_shadowed_macros_from(
    text: &str,
    active: &mut HashSet<String>,
    known_types: &HashSet<String>,
    in_block: &mut bool,
    braces: &mut ShadowBraceState,
) -> String {
    let mut out: Vec<String> = Vec::new();
    // Conditional snapshot stack: `#if` pushes the active set,
    // `#elif`/`#else` restore it (a branch starts from the pre-`#if`
    // state — `#define`s/`#undef`s/shadow-removals of the previous
    // branch must not leak into the alternative), and `#endif`
    // restores-and-pops it (changes made inside the conditional do
    // not leak past it either).
    let mut cond_snapshots: Vec<HashSet<String>> = Vec::new();
    for piece in text.split('\n') {
        let masked = mask_comments_line_stateful(piece, in_block);
        let trimmed = masked.trim_start();
        if let Some(directive) = trimmed.strip_prefix('#') {
            let directive = directive.trim_start();
            let kw: String = directive
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            match kw.as_str() {
                "if" | "ifdef" | "ifndef" => {
                    cond_snapshots.push(active.clone());
                }
                "elif" | "else" => {
                    if let Some(snap) = cond_snapshots.last() {
                        *active = snap.clone();
                    }
                }
                "endif" => {
                    if let Some(snap) = cond_snapshots.pop() {
                        *active = snap;
                    }
                }
                _ => {}
            }
            for (kw, is_define) in [("define", true), ("undef", false)] {
                if let Some(after) = directive.strip_prefix(kw) {
                    if after.starts_with(char::is_whitespace) {
                        let name: String = after
                            .trim_start()
                            .chars()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .collect();
                        if !name.is_empty() {
                            if is_define {
                                active.insert(name);
                            } else {
                                active.remove(&name);
                            }
                        }
                    }
                    break;
                }
            }
            out.push(piece.to_string());
            continue;
        }
        for name in shadow_decl_names(&masked, active, known_types, braces) {
            if active.remove(&name) {
                out.push(format!("#undef {name}"));
            }
        }
        out.push(piece.to_string());
    }
    out.join("\n")
}

/// Applies every source-level fix to an include-expanded shader body.
/// Typedef alias -> immediate base type spelling, from every
/// `typedef` in the (comment-stripped) body: `typedef bool myb;`
/// maps `myb -> bool`, `typedef struct S Alias;` maps `Alias -> S`,
/// `typedef float myf[4];` maps `myf -> float`. Shared by the early
/// bool/decl-type/width scans and the later shadow-known-types scan
/// so both resolve aliases identically.
fn typedef_type_aliases(body: &str) -> HashMap<String, String> {
    let mut aliases: HashMap<String, String> = HashMap::new();
    let tbodytes = body.as_bytes();
    for m in re!(r"\btypedef\b").find_iter(body) {
        let start = m.end();
        let mut depth = 0i32;
        let mut semi = body.len();
        let mut i = start;
        while i < tbodytes.len() {
            match tbodytes[i] {
                b'{' => depth += 1,
                b'}' => depth -= 1,
                b';' if depth <= 0 => {
                    semi = i;
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        let seg = &body[start..semi];
        let (alias_text, has_brace) = match seg.rfind('}') {
            Some(close) => (&seg[close + 1..], true),
            None => (seg, false),
        };
        // Base type spelling this typedef aliases: the first
        // non-qualifier token before the declarator list (or
        // before the struct body): `bool`, `bvec2`, `S` for
        // `struct S`, another alias for chained typedefs.
        let base_ty: Option<String> = {
            let head = if has_brace {
                seg.split('{').next().unwrap_or(seg)
            } else {
                seg
            };
            let mut toks = head
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .filter(|t| !t.is_empty())
                .filter(|t| !matches!(*t, "const" | "static" | "unsigned" | "signed"));
            match toks.next() {
                Some("struct") => toks.next().map(str::to_string),
                Some(first) => Some(first.to_string()),
                None => None,
            }
        };
        for (idx, part) in split_top_level(alias_text).into_iter().enumerate() {
            let idents: Vec<&str> = part
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .filter(|t| !t.is_empty())
                .collect();
            let alias = if has_brace || idx > 0 {
                idents.first().copied()
            } else {
                // `<base-type-words> <alias>`: the alias is the
                // last identifier before any `(`/`[` declarator
                // tail (`typedef float myf[4];` aliases `myf`, not
                // the `4` size token that followed it).
                let head = part.split(['(', '[']).next().unwrap_or(part);
                head.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .filter(|t| !t.is_empty())
                    .last()
            };
            if let Some(alias) = alias {
                if !matches!(
                    alias,
                    "struct" | "typedef" | "const" | "static" | "unsigned" | "signed"
                ) {
                    if let Some(base) = &base_ty {
                        aliases.insert(alias.to_string(), base.clone());
                    }
                }
            }
        }
    }
    aliases
}

/// Ultimate canonical spelling of a (possibly typedef-aliased) type
/// name, following alias chains (`Other -> Alias -> bool`); cycles
/// stop at the current spelling.
fn resolve_typedef_alias(ty: &str, aliases: &HashMap<String, String>) -> String {
    let mut cur = ty.to_string();
    for _ in 0..16 {
        match aliases.get(&cur) {
            Some(base) if base != &cur => cur = base.clone(),
            _ => break,
        }
    }
    cur
}

pub fn fixup_hlsl_source(body: &str) -> String {
    let uniforms: HashSet<String> = uniform_names(body);
    // Comment-stripped body for the initial declaration scans (both
    // `//` and `/* */`, string-aware): declarations inside block
    // comments previously counted as code.
    let comment_stripped_body = strip_comments(body);
    // Typedef aliases resolved up front: the bool / decl-type /
    // width / function-return scans below key off declared type
    // spellings, and an alias (`typedef bool myb;`, `typedef vec2
    // v2;`) read as an unknown custom type at every one of them —
    // bool variables, `vec2` widths and vector returns declared
    // through aliases were all missed until the late shadow scan
    // built its alias map.
    let early_aliases = typedef_type_aliases(&comment_stripped_body);
    let (mut widths, elem_widths, nested_widths) =
        vector_and_indexed_widths_with_aliases(body, &early_aliases);
    // One paren-match table for the whole-body scans below (the bool /
    // decl-type / struct / declared-name / main-variable paren-list
    // walks, which run on clones of this same text): each `(` lookup is
    // O(1) instead of a fresh scan from byte 0.
    let body_paren_matches = paren_match_table(&comment_stripped_body);
    // Scalar-returning function names at width 1 in the widths map
    // (consumed only by `convert_vector_statement_typed` below, whose
    // splat classification reads a width-1 callee as a scalar call):
    // `vec2 d = getS();` splats through `vec2(getS())`.
    for name in scalar_returning_fn_names_with_aliases(&comment_stripped_body, &early_aliases) {
        widths.entry(name).or_insert(1);
    }
    // Vector-returning declared functions record their return width the
    // same way, so a wider call result truncates at its call site
    // (`vec2 d = getWide();` -> `getWide().xy`).
    for (name, w) in vector_returning_fn_widths_with_aliases(&comment_stripped_body, &early_aliases)
    {
        widths.entry(name).or_insert(w);
    }
    let mut bools: HashSet<String> = re!(r"\bbool\s+(\w+)")
        .captures_iter(&comment_stripped_body)
        .map(|c| c[1].to_string())
        .collect();
    // Typedef-alias bools (`typedef bool myb; myb flag;`,
    // `typedef bvec2 mbv; mbv v;`): the regex above only sees the
    // canonical spelling, so alias-typed bool variables converted
    // through the float family. Each alias resolves by its
    // canonical family, like the segment scans below.
    {
        let bool_alt = alias_alt_suffix(&early_aliases, |r| {
            matches!(
                r,
                "bool" | "bvec2" | "bvec3" | "bvec4" | "bool2" | "bool3" | "bool4"
            )
        });
        if !bool_alt.is_empty() {
            let names = bool_alt.trim_start_matches('|');
            if let Ok(alias_re) = Regex::new(&format!(r"\b(?:{names})\s+(\w+)")) {
                for c in alias_re.captures_iter(&comment_stripped_body) {
                    bools.insert(c[1].to_string());
                }
            }
        }
    }
    // Grouped continuators (`bool a, b = flag;`, `bool a,\n b;`) and grouped
    // parameters (`float f(bool a, b)`): the regex above only sees the first
    // declarator, so later names converted through the wrong family. Scan
    // statement segments (whole body, joined like the `decl_types` scan
    // below, so a declarator list split across lines reads as one) and
    // parenthesised lists for every `bool` declarator.
    {
        let joined: String = comment_stripped_body.clone();
        let clean_bool_name = |raw: &str| -> String {
            raw.trim()
                .split(['=', '[', '('])
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches(',')
                .to_string()
        };
        for segment in joined.split([';', '{', '}']) {
            let mut rest = strip_braceless_prefix(segment).trim();
            loop {
                if let Some(after) = skip_layout_prefix(rest) {
                    rest = after.trim_start();
                    continue;
                }
                let first = rest.split_whitespace().next().unwrap_or("");
                if matches!(
                    first,
                    "const"
                        | "static"
                        | "highp"
                        | "mediump"
                        | "lowp"
                        | "varying"
                        | "uniform"
                        | "attribute"
                        | "in"
                        | "out"
                        | "inout"
                        | "flat"
                        | "smooth"
                        | "centroid"
                        | "noperspective"
                        | "sample"
                ) && rest.len() > first.len()
                {
                    rest = rest[first.len()..].trim_start();
                } else {
                    break;
                }
            }
            let Some((ty, declarators)) = rest.split_once(char::is_whitespace) else {
                continue;
            };
            let ty_r = resolve_typedef_alias(ty, &early_aliases);
            if ty_r != "bool"
                && !matches!(
                    ty_r.as_str(),
                    "bvec2" | "bvec3" | "bvec4" | "bool2" | "bool3" | "bool4"
                )
            {
                continue;
            }
            for declarator in split_top_level(declarators.trim()) {
                let name = clean_bool_name(declarator);
                if !name.is_empty()
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                {
                    bools.insert(name);
                }
            }
        }
        // Paren scans run on the comment-stripped body (like the
        // segment scans above): a commented-out signature
        // (`/* vec2 f(bool x) */`) must not poison the bool set.
        let bytes = comment_stripped_body.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'(' {
                if let Some(close) = body_paren_matches.get(i).copied().flatten() {
                    let inner = &comment_stripped_body[i + 1..close];
                    let mut inherited_bool = false;
                    for segment in split_top_level(inner) {
                        for (clause_idx, clause) in segment.split(';').enumerate() {
                            if clause_idx > 0 {
                                inherited_bool = false;
                            }
                            let mut rest = clause.trim();
                            loop {
                                if let Some(after) = skip_layout_prefix(rest) {
                                    rest = after.trim_start();
                                    continue;
                                }
                                let first = rest.split_whitespace().next().unwrap_or("");
                                if matches!(
                                    first,
                                    "const"
                                        | "static"
                                        | "in"
                                        | "out"
                                        | "inout"
                                        | "highp"
                                        | "mediump"
                                        | "lowp"
                                        | "flat"
                                        | "smooth"
                                        | "centroid"
                                        | "noperspective"
                                        | "sample"
                                ) && rest.len() > first.len()
                                {
                                    rest = rest[first.len()..].trim_start();
                                } else {
                                    break;
                                }
                            }
                            let mut toks = rest.split_whitespace();
                            let Some(first) = toks.next() else {
                                continue;
                            };
                            let first_r = resolve_typedef_alias(first, &early_aliases);
                            if first_r == "bool"
                                || matches!(
                                    first_r.as_str(),
                                    "bvec2" | "bvec3" | "bvec4" | "bool2" | "bool3" | "bool4"
                                )
                            {
                                inherited_bool = true;
                                if let Some(name_tok) = toks.next() {
                                    let name = clean_bool_name(name_tok);
                                    if !name.is_empty()
                                        && name
                                            .chars()
                                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                                    {
                                        bools.insert(name);
                                    }
                                }
                            } else if matches!(
                                first,
                                "float"
                                    | "int"
                                    | "uint"
                                    | "void"
                                    | "vec2"
                                    | "vec3"
                                    | "vec4"
                                    | "ivec2"
                                    | "ivec3"
                                    | "ivec4"
                                    | "uvec2"
                                    | "uvec3"
                                    | "uvec4"
                                    | "float2"
                                    | "float3"
                                    | "float4"
                                    | "int2"
                                    | "int3"
                                    | "int4"
                                    | "uint2"
                                    | "uint3"
                                    | "uint4"
                                    | "mat2"
                                    | "mat3"
                                    | "mat4"
                            ) {
                                // A typed non-bool parameter ends the bool
                                // inheritance: following bare continuators
                                // take THIS type, not bool (and the type
                                // token itself is never a bool name).
                                inherited_bool = false;
                            } else if rest.split_whitespace().count() >= 2 {
                                // Custom-typed parameter (`S b`): the type
                                // token is not a bool continuator name, and
                                // later continuators inherit the custom
                                // type — never bool. Reset the inheritance
                                // instead of recording `S` (and everything
                                // after it) as bool.
                                inherited_bool = false;
                            } else if inherited_bool {
                                let name = clean_bool_name(first);
                                if !name.is_empty()
                                    && !first.contains('(')
                                    && name
                                        .chars()
                                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                                {
                                    bools.insert(name);
                                }
                            }
                        }
                    }
                }
            }
            i += 1;
        }
    }
    // Declared scalar-family types, for target-typed bool conversion
    // (`int x = flag;` needs `int(flag)`, not `float(flag)`).
    let conv_of_type = |ty: &str| -> &'static str {
        // Bool-vector declarators record their (normalized) type so
        // splat/return conversions can cast through `bvec{n}` instead
        // of the float-family fallback `vec{n}` (which mismatches a
        // `bvec2` target). Other consumers read int/uint explicitly
        // and default to float, exactly as for an unrecorded var.
        if ty == "bvec2" || ty == "bool2" {
            "bvec2"
        } else if ty == "bvec3" || ty == "bool3" {
            "bvec3"
        } else if ty == "bvec4" || ty == "bool4" {
            "bvec4"
        } else if ty == "vec2" || ty == "float2" {
            // Float-vector declarators/returns record their (normalized)
            // `vec{n}` family like the bool vectors above: a scalar
            // return/assignment splats through `vec{n}(…)` instead of
            // collapsing to a scalar `float(…)` store naga rejects.
            // Consumers that only read int/uint explicitly are unaffected.
            "vec2"
        } else if ty == "vec3" || ty == "float3" {
            "vec3"
        } else if ty == "vec4" || ty == "float4" {
            "vec4"
        } else if ty == "ivec2" || ty == "int2" {
            // Int-vector declarators/returns record `ivec{n}` like
            // the float vectors above: scalar returns/assignments
            // splat through `ivec{n}(…)` instead of collapsing to a
            // scalar `int(…)` store. Scalar `int` keeps `"int"`.
            "ivec2"
        } else if ty == "ivec3" || ty == "int3" {
            "ivec3"
        } else if ty == "ivec4" || ty == "int4" {
            "ivec4"
        } else if ty == "uvec2" || ty == "uint2" {
            "uvec2"
        } else if ty == "uvec3" || ty == "uint3" {
            "uvec3"
        } else if ty == "uvec4" || ty == "uint4" {
            "uvec4"
        } else if ty == "int" {
            "int"
        } else if ty == "uint" {
            "uint"
        } else {
            "float"
        }
    };
    let is_decl_type_name = |ty: &str| {
        // Typedef aliases count by their canonical type (`typedef
        // vec2 v2; v2 d;` records `d` at vec2) — the raw spelling
        // matched no builtin type below.
        let r = resolve_typedef_alias(ty, &early_aliases);
        matches!(
            r.as_str(),
            "vec2"
                | "vec3"
                | "vec4"
                | "float2"
                | "float3"
                | "float4"
                | "ivec2"
                | "ivec3"
                | "ivec4"
                | "uvec2"
                | "uvec3"
                | "uvec4"
                | "int2"
                | "int3"
                | "int4"
                | "uint2"
                | "uint3"
                | "uint4"
                | "bvec2"
                | "bvec3"
                | "bvec4"
                | "bool2"
                | "bool3"
                | "bool4"
                | "float"
                | "int"
                | "uint"
        )
    };
    // Struct-body spans (`struct S { … }` fields) in the stripped
    // body: field declarations are not variable declarations, so the
    // `decl_types` scans below exclude them — a field `float v;`
    // otherwise conflict-cancelled a real `vec4 v;` variable (and the
    // struct-scan further below reads the fields separately).
    let struct_body_ranges: Vec<(usize, usize)> = {
        let mut ranges = Vec::new();
        for c in re!(r"\bstruct\s+(?:(\w+)\s*)?\{").captures_iter(&comment_stripped_body) {
            let open = c.get(0).map(|m| m.end()).unwrap_or(0).saturating_sub(1);
            let mut depth = 0i32;
            let mut close = None;
            for (i, ch) in comment_stripped_body[open..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(open + i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(close) = close {
                ranges.push((open + 1, close));
            }
        }
        ranges
    };
    let in_struct_body =
        |pos: usize, ranges: &[(usize, usize)]| ranges.iter().any(|&(a, b)| pos >= a && pos < b);
    // A name declared with two different conversion families anywhere in
    // the body (shadowing across scopes is common) is ambiguous and
    // dropped entirely, like `vector_widths`: keeping the last-seen type
    // converted assignments in the other scope through the wrong family.
    // Conflicted names are remembered so a later declaration agreeing
    // with the first does not resurrect the entry.
    let mut decl_type_conflicts: HashSet<String> = HashSet::new();
    let mut decl_types: HashMap<String, &'static str> = HashMap::new();
    let decl_type_alias_pipe = alias_alt_suffix(&early_aliases, |r| {
        matches!(
            r,
            "vec2"
                | "vec3"
                | "vec4"
                | "float2"
                | "float3"
                | "float4"
                | "ivec2"
                | "ivec3"
                | "ivec4"
                | "uvec2"
                | "uvec3"
                | "uvec4"
                | "bvec2"
                | "bvec3"
                | "bvec4"
                | "bool2"
                | "bool3"
                | "bool4"
                | "int2"
                | "int3"
                | "int4"
                | "uint2"
                | "uint3"
                | "uint4"
                | "float"
                | "int"
                | "uint"
        )
    });
    for c in Regex::new(&format!(
        r"(?m)\b(vec[234]|float[234]|ivec[234]|uvec[234]|bvec[234]|bool[234]|int[234]|uint[234]|float|int|uint{decl_type_alias_pipe})\s+(\w+)\s*[\[;=,]"
    ))
    .expect("valid regex")
    .captures_iter(&comment_stripped_body)
    {
        if c.get(2).is_some_and(|m| in_struct_body(m.start(), &struct_body_ranges)) {
            continue;
        }
        let (name, conv) = (
            c[2].to_string(),
            conv_of_type(&resolve_typedef_alias(&c[1], &early_aliases)),
        );
        if decl_type_conflicts.contains(&name) {
            continue;
        }
        match decl_types.entry(name.clone()) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(conv);
            }
            std::collections::hash_map::Entry::Occupied(e) => {
                if *e.get() != conv {
                    e.remove();
                    decl_type_conflicts.insert(name);
                }
            }
        }
    }
    // The regex above only sees a name directly after its type, so grouped
    // continuators (`int a, b = flag;` — `b` has no type of its own) and the
    // last parameter (followed by `)`, not `[,;=`) were missing and their
    // assignments converted through `float(...)`. Record them too: statement
    // declarator lists (split at top-level commas, call initializers intact)
    // and parenthesised parameter/for-init lists (continuators inherit the
    // previous declarator's type until a `;` resets it).
    {
        fn strip_qualifiers<'a>(mut rest: &'a str) -> &'a str {
            loop {
                // `layout(…)` prefixes (before/between qualifiers) are
                // storage decoration, never the type token.
                if let Some(after) = skip_layout_prefix(rest) {
                    rest = after;
                    continue;
                }
                let trimmed = rest.trim_start();
                let word_end = trimmed
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(trimmed.len());
                let word = &trimmed[..word_end];
                if matches!(
                    word,
                    "const"
                        | "static"
                        | "varying"
                        | "uniform"
                        | "attribute"
                        | "in"
                        | "out"
                        | "inout"
                        | "highp"
                        | "mediump"
                        | "lowp"
                        | "flat"
                        | "smooth"
                        | "centroid"
                        | "noperspective"
                        | "sample"
                ) && word_end < trimmed.len()
                {
                    rest = trimmed[word_end..].trim_start();
                } else {
                    return trimmed;
                }
            }
        }
        fn clean_decl_name<'a>(raw: &'a str) -> &'a str {
            raw.trim()
                .split(['=', '[', '('])
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches(',')
        }
        let record_decl = |decl_types: &mut HashMap<String, &'static str>,
                           decl_type_conflicts: &mut HashSet<String>,
                           ty: &str,
                           name: &str| {
            if !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                let conv = conv_of_type(&resolve_typedef_alias(ty, &early_aliases));
                if decl_type_conflicts.contains(name) {
                    return;
                }
                match decl_types.entry(name.to_string()) {
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(conv);
                    }
                    std::collections::hash_map::Entry::Occupied(e) => {
                        if *e.get() != conv {
                            e.remove();
                            decl_type_conflicts.insert(name.to_string());
                        }
                    }
                }
            }
        };
        // Scan the whole (comment-stripped) body segment by segment, not
        // per line: a grouped declaration split across lines
        // (`int a,\n b = …;`) is one declarator list, and a brace-less
        // substatement header (`else int a, b;`, `if (c) int a, b;`) must
        // not masquerade as the declaration's type token.
        let joined: String = comment_stripped_body.clone();
        {
            let mut seg_offset = 0usize;
            for segment in joined.split([';', '{', '}']) {
                let seg_start = seg_offset;
                seg_offset += segment.len() + 1;
                // Struct-field declarations are not variables (see the
                // regex scan above): skip segments starting inside a
                // struct body.
                let first_pos = seg_start + (segment.len() - segment.trim_start().len());
                if in_struct_body(first_pos, &struct_body_ranges) {
                    continue;
                }
                let rest = strip_qualifiers(strip_braceless_prefix(segment));
                let Some((ty, declarators)) = rest.split_once(char::is_whitespace) else {
                    continue;
                };
                if !is_decl_type_name(ty) {
                    continue;
                }
                let parts = split_top_level(declarators.trim());
                // A function header (`float f(int a)`) is not a variable
                // declaration: its first declarator opens a paren list
                // before any `=`. Parameters are scanned below instead.
                if let Some(first) = parts.first() {
                    let paren_at = first.find('(');
                    let eq_at = first.find('=');
                    if paren_at.is_some_and(|p| eq_at.is_none_or(|e| p < e)) {
                        continue;
                    }
                }
                for declarator in parts {
                    record_decl(
                        &mut decl_types,
                        &mut decl_type_conflicts,
                        ty,
                        clean_decl_name(declarator),
                    );
                }
            }
        }
        // Comment-stripped body here too (see the bool scan above): a
        // commented signature must not overwrite a real declarator's
        // recorded type (`vec2 tint` after a commented `vec3 tint`).
        let bytes = comment_stripped_body.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'(' && !in_struct_body(i, &struct_body_ranges) {
                if let Some(close) = body_paren_matches.get(i).copied().flatten() {
                    let inner = &comment_stripped_body[i + 1..close];
                    let mut inherited: Option<&str> = None;
                    for segment in split_top_level(inner) {
                        for (clause_idx, clause) in segment.split(';').enumerate() {
                            if clause_idx > 0 {
                                inherited = None;
                            }
                            let rest = strip_qualifiers(clause);
                            let mut toks = rest.split_whitespace();
                            let Some(first_tok) = toks.next() else {
                                continue;
                            };
                            if is_decl_type_name(first_tok) {
                                if let Some(name_tok) = toks.next() {
                                    let name = clean_decl_name(name_tok);
                                    record_decl(
                                        &mut decl_types,
                                        &mut decl_type_conflicts,
                                        first_tok,
                                        name,
                                    );
                                    if !name.is_empty() {
                                        inherited = Some(first_tok);
                                    }
                                }
                            } else if rest.split_whitespace().count() >= 2 {
                                // Custom-typed parameter (`float f(vec3 a,
                                // S b, c)`): `S` is a type token, not a
                                // `vec3` continuator, and `c` inherits the
                                // custom type (unrecorded here) — reset
                                // instead of recording `S`/`c` at `vec3`.
                                inherited = None;
                            } else if let Some(ty) = inherited {
                                // Typeless continuation (`float f(vec3 a, b)`):
                                // `b` inherits `vec3`. A call argument list
                                // never sets `inherited`, so calls stay clean.
                                let name = clean_decl_name(first_tok);
                                if !rest[..rest.len().saturating_sub(rest.trim_start().len())
                                    + first_tok.len()]
                                    .contains('(')
                                {
                                    record_decl(
                                        &mut decl_types,
                                        &mut decl_type_conflicts,
                                        ty,
                                        name,
                                    );
                                }
                            }
                        }
                    }
                }
            }
            i += 1;
        }
    }
    // Bool conflict cancellation (mirroring `decl_types`): a name that
    // is also declared with a non-bool family anywhere (shadowing
    // scopes) is not bool-typed for conversion purposes — cancelled
    // names stay cancelled even if a later bool declaration agrees
    // with the first. Matrix declarations (outside `decl_types`)
    // cancel too; struct fields are excluded (not variables).
    {
        bools.retain(|name| {
            if decl_type_conflicts.contains(name) {
                return false;
            }
            match decl_types.get(name) {
                None => true,
                Some(conv) => matches!(*conv, "bvec2" | "bvec3" | "bvec4"),
            }
        });
        // Matrix declarations cancel in every spelling: square and
        // non-square `matCxR`, the `imat`/`umat`/`bmat` families,
        // HLSL `floatCxR`/`intCxR`/`uintCxR`/`boolCxR`, and typedef
        // aliases resolving to any of those — the old square-`matN`
        // -only pattern left `mat2x3`/`bool2x3`/alias-typed matrix
        // shadows bool-typed.
        let matrix_alias_alt = alias_alt_suffix(&early_aliases, |r| {
            crate::shader_preprocessor::parse_matrix_dims(r).is_some()
        });
        let mut matrix_pats: Vec<Regex> = vec![
            re!(r"\b(?:mat|imat|umat|bmat)[234](?:x[234])?\s+(\w+)").clone(),
            re!(r"\b(?:float|int|uint|bool)[234]x[234]\s+(\w+)").clone(),
        ];
        if !matrix_alias_alt.is_empty() {
            if let Ok(re) = Regex::new(&format!(
                r"\b(?:{})\s+(\w+)",
                matrix_alias_alt.trim_start_matches('|')
            )) {
                matrix_pats.push(re);
            }
        }
        for pat in &matrix_pats {
            for c in pat.captures_iter(&comment_stripped_body) {
                if c.get(1)
                    .is_some_and(|m| !in_struct_body(m.start(), &struct_body_ranges))
                {
                    bools.remove(&c[1]);
                }
            }
        }
    }
    // Struct field types and struct-typed variables, for member-access
    // assignment targets (`s.valid = flag`): the field's declared type
    // (`bool`/`int`/`uint`/`float`, recorded from the `struct` definition)
    // decides the conversion, never the base variable's name alone.
    let mut struct_fields: StructFieldTypes = HashMap::new();
    let mut struct_field_dims: StructFieldDims = HashMap::new();
    let mut struct_var_types: StructVarTypes = HashMap::new();
    // Names declared with two different struct types cancel out of
    // `struct_var_types` entirely (like `decl_types` conflicts):
    // last-wins converted member accesses in the other scope through
    // the wrong struct's field types.
    let mut struct_var_conflicts: HashSet<String> = HashSet::new();
    // Typedef alias -> canonical struct name, for recording struct
    // variables under the canonical type: `Alias a;` recorded `a` as
    // an `Alias` var, which downstream field lookups keyed by the
    // canonical struct (ctor positional args, member chains through
    // a canonical-typed field) then missed.
    let mut struct_alias_canonical: HashMap<String, String> = HashMap::new();
    {
        fn strip_q<'a>(mut rest: &'a str) -> &'a str {
            loop {
                // A `layout(…)` prefix may lead the declaration or sit
                // between qualifiers (`layout(location = 0) S s;`,
                // `in layout(…) S s;`): skip it so the type token the
                // caller reads next is the real type, not `layout`.
                if let Some(after) = skip_layout_prefix(rest) {
                    rest = after;
                    continue;
                }
                let trimmed = rest.trim_start();
                let word_end = trimmed
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(trimmed.len());
                let word = &trimmed[..word_end];
                if matches!(
                    word,
                    "const"
                        | "static"
                        | "varying"
                        | "uniform"
                        | "attribute"
                        | "in"
                        | "out"
                        | "inout"
                        | "highp"
                        | "mediump"
                        | "lowp"
                        | "flat"
                        | "smooth"
                        | "centroid"
                        | "noperspective"
                        | "sample"
                ) && word_end < trimmed.len()
                {
                    rest = trimmed[word_end..].trim_start();
                } else {
                    return trimmed;
                }
            }
        }
        fn clean_sv_name(raw: &str) -> &str {
            raw.trim()
                .split(['=', '[', '(', ':'])
                .next()
                .unwrap_or("")
                .trim()
        }
        fn is_sv_ident(name: &str) -> bool {
            !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        }
        fn record_sv(
            map: &mut StructVarTypes,
            conflicts: &mut HashSet<String>,
            name: &str,
            ty: &str,
            alias_canonical: &HashMap<String, String>,
        ) {
            if conflicts.contains(name) {
                return;
            }
            // Canonicalize inside the recorder: an alias spelling and
            // its canonical struct name are the SAME type, so a var
            // declared `S s;` in one scope and `Alias s;` in another
            // must not conflict-cancel — every caller canonicalizing
            // on its own left any missed caller path comparing raw
            // spellings.
            let canon = canonical_struct_ty(alias_canonical, ty);
            match map.entry(name.to_string()) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(canon);
                }
                std::collections::hash_map::Entry::Occupied(e) => {
                    if e.get() != &canon {
                        e.remove();
                        conflicts.insert(name.to_string());
                    }
                }
            }
        }
        let struct_joined: String = comment_stripped_body.clone();
        // Struct definitions: field name -> raw field type. The name is
        // OPTIONAL (`struct { … } s;`): anonymous definitions record
        // under a synthetic key derived from the `{` offset (the same
        // key the fields loop derives for a nested anonymous field
        // type, so `o.inner.valid` resolves through both).
        for c in re!(r"\bstruct\s+(?:(\w+)\s*)?\{").captures_iter(&struct_joined) {
            let open = c.get(0).map(|m| m.end()).unwrap_or(0).saturating_sub(1);
            let match_start = c.get(0).map(|m| m.start()).unwrap_or(0);
            let name_key = match c.get(1) {
                Some(m) => m.as_str().to_string(),
                None => format!("__anon_struct_{open}"),
            };
            let mut depth = 0i32;
            let mut close = None;
            for (i, ch) in struct_joined[open..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(open + i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(close) = close else {
                continue;
            };
            let inner_start = open + 1;
            let inner = &struct_joined[inner_start..close];
            let matching_close = |s: &str, from: usize| -> Option<usize> {
                let mut d = 0i32;
                for (i, ch) in s[from..].char_indices() {
                    match ch {
                        '{' => d += 1,
                        '}' => {
                            d -= 1;
                            if d == 0 {
                                return Some(from + i);
                            }
                        }
                        _ => {}
                    }
                }
                None
            };
            // Field declarations split at `;` on the TOP level only: a
            // nested struct field (`struct Inner { bool v; } inner;`)
            // previously fragmented at its inner `;`s, losing the
            // field (and inventing a bogus `}`-typed field).
            let mut chunks: Vec<(usize, &str)> = Vec::new();
            {
                let mut d = 0i32;
                let mut start = 0usize;
                for (i, ch) in inner.char_indices() {
                    match ch {
                        '{' => d += 1,
                        '}' => d -= 1,
                        ';' if d == 0 => {
                            chunks.push((start, &inner[start..i]));
                            start = i + 1;
                        }
                        _ => {}
                    }
                }
                chunks.push((start, &inner[start..]));
            }
            let mut fields: Vec<(String, String)> = Vec::new();
            let mut field_dims: HashMap<String, usize> = HashMap::new();
            for (chunk_off, field_decl) in chunks {
                let rest = strip_q(field_decl).trim();
                if rest.is_empty() {
                    continue;
                }
                let struct_after = rest.strip_prefix("struct").filter(|after| {
                    after.is_empty()
                        || after.starts_with(|ch: char| ch.is_whitespace() || ch == '{')
                });
                let (raw_ty, declarators): (String, &str) = if let Some(after) = struct_after {
                    let after = after.trim_start();
                    if after.starts_with('{') {
                        // Anonymous nested struct type: synthetic key
                        // from the absolute `{` offset (field_decl's
                        // first `{` is this nested open — qualifiers
                        // carry no braces).
                        let brace_abs = inner_start + chunk_off + field_decl.find('{').unwrap_or(0);
                        let brace_in_rest = rest.find('{').unwrap_or(0);
                        let Some(close_in_rest) = matching_close(rest, brace_in_rest) else {
                            continue;
                        };
                        (
                            format!("__anon_struct_{brace_abs}"),
                            rest[close_in_rest + 1..].trim(),
                        )
                    } else if let Some(brace_at) = after.find('{') {
                        let ty_name = after[..brace_at].trim();
                        if !is_sv_ident(ty_name) {
                            continue;
                        }
                        let brace_in_rest = rest.find('{').unwrap_or(0);
                        let Some(close_in_rest) = matching_close(rest, brace_in_rest) else {
                            continue;
                        };
                        (ty_name.to_string(), rest[close_in_rest + 1..].trim())
                    } else {
                        match after.split_once(char::is_whitespace) {
                            Some((ty, decls)) if is_sv_ident(ty) => (ty.to_string(), decls),
                            _ => continue,
                        }
                    }
                } else {
                    let Some((first, after_first)) = rest.split_once(char::is_whitespace) else {
                        continue;
                    };
                    (first.to_string(), after_first)
                };
                // Typedef-bool/struct field types store their canonical
                // spelling (`myb ok;` records `bool`): member typing
                // (bare-bool indices, member conversions) keys off the
                // raw field type and missed alias spellings.
                let raw_ty = resolve_typedef_alias(&raw_ty, &early_aliases);
                for declarator in split_top_level(declarators.trim()) {
                    let name = clean_sv_name(declarator);
                    if is_sv_ident(name) {
                        // Declaration order preserved (positional
                        // struct-ctor args); a duplicate field name
                        // replaces in place (last wins).
                        if let Some(slot) = fields.iter_mut().find(|(n, _)| n == name) {
                            slot.1 = raw_ty.clone();
                        } else {
                            fields.push((name.to_string(), raw_ty.clone()));
                        }
                        // Field array dims from the declarator head
                        // (before any initializer / bitfield colon).
                        let head = declarator.split(['=', ':']).next().unwrap_or(declarator);
                        field_dims.insert(name.to_string(), top_level_bracket_groups(head));
                    }
                }
            }
            struct_fields.insert(name_key.clone(), fields);
            struct_field_dims.insert(name_key.clone(), field_dims);
            // Instances declared AT the definition (`struct S { … } s;`,
            // `struct { … } a, b;`): the post-`}` segment is a bare
            // declarator list with no type token, so the statement
            // segment scan below never recorded it — member writes on
            // such instances read as unknown-field targets. Nested
            // definitions (a struct type declared as a FIELD of another
            // struct) are fields, not variables, and a `typedef` name
            // is a type alias, not an instance: both are skipped here
            // (the outer fields loop above recorded the field type).
            let nested_def = struct_body_ranges
                .iter()
                .any(|&(a, b)| match_start >= a && match_start < b);
            if !nested_def {
                let seg_start = struct_joined[..match_start]
                    .rfind([';', '{', '}'])
                    .map_or(0, |p| p + 1);
                let before = &struct_joined[seg_start..match_start];
                if !re!(r"\btypedef\b").is_match(before) {
                    if let Some(semi_rel) = struct_joined[close + 1..].find(';') {
                        let post = struct_joined[close + 1..close + 1 + semi_rel].trim();
                        if !post.is_empty() {
                            let parts = split_top_level(post);
                            let is_fn_decl = parts.first().is_some_and(|d| {
                                let p = d.find('(');
                                let e = d.find('=');
                                p.is_some_and(|pp| e.is_none_or(|ee| pp < ee))
                            });
                            if !is_fn_decl {
                                for declarator in parts {
                                    let name = clean_sv_name(declarator);
                                    if is_sv_ident(name) {
                                        record_sv(
                                            &mut struct_var_types,
                                            &mut struct_var_conflicts,
                                            name,
                                            &name_key,
                                            &struct_alias_canonical,
                                        );
                                    }
                                }
                            }
                        }
                    }
                } else {
                    // Typedef at the definition (`typedef struct { … }
                    // Alias;`, `typedef struct S { … } Alias;`): the
                    // declarators are type aliases, not instances.
                    // Register each alias with a clone of this struct's
                    // fields so `Alias a;` / `Alias f() {…}` resolve
                    // through the tables like the canonical name.
                    if let Some(semi_rel) = struct_joined[close + 1..].find(';') {
                        let post = struct_joined[close + 1..close + 1 + semi_rel].trim();
                        if !post.is_empty() {
                            let canonical_fields = struct_fields.get(&name_key).cloned();
                            let canonical_dims = struct_field_dims.get(&name_key).cloned();
                            if let Some(canonical_fields) = canonical_fields {
                                for declarator in split_top_level(post) {
                                    let name = clean_sv_name(declarator);
                                    if is_sv_ident(name) && name != name_key {
                                        struct_fields
                                            .entry(name.to_string())
                                            .or_insert_with(|| canonical_fields.clone());
                                        struct_alias_canonical
                                            .entry(name.to_string())
                                            .or_insert_with(|| name_key.clone());
                                        if let Some(dims) = &canonical_dims {
                                            struct_field_dims
                                                .entry(name.to_string())
                                                .or_insert_with(|| dims.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Canonical struct spelling for a recorded variable type:
        // follow alias -> canonical chains (typedef order in the
        // source is segment order, so chains resolve transitively).
        fn canonical_struct_ty(map: &HashMap<String, String>, ty: &str) -> String {
            let mut cur = ty.to_string();
            for _ in 0..16 {
                match map.get(&cur) {
                    Some(canon) if canon != &cur => cur = canon.clone(),
                    _ => break,
                }
            }
            cur
        }
        // Struct-typed variables from statement segments (`S s;`,
        // `struct S a, b;` — continuators inherit the struct type).
        // Segments starting inside a struct body are FIELD declarations
        // (`struct S { T field; }` recorded `field` as a `T` variable),
        // not variables — excluded like every other scan here.
        let mut sv_seg_offset = 0usize;
        for segment in struct_joined.split([';', '{', '}']) {
            let seg_start = sv_seg_offset;
            sv_seg_offset += segment.len() + 1;
            let first_pos = seg_start + (segment.len() - segment.trim_start().len());
            if in_struct_body(first_pos, &struct_body_ranges) {
                continue;
            }
            let rest = strip_q(strip_braceless_prefix(segment));
            let rest = rest.trim();
            let Some((first, after_first)) = rest.split_once(char::is_whitespace) else {
                continue;
            };
            // Typedef alias of a struct (`typedef struct S Alias;`,
            // `typedef S Alias;`, chained `typedef Alias Other;`):
            // register the alias name with the canonical struct's
            // fields (cloned) so later `Alias a;` segments record the
            // struct var type below like `S a;` does.
            if first == "typedef" {
                let rest2 = after_first.trim_start();
                let alias_decl = if let Some(after_struct) = rest2
                    .strip_prefix("struct")
                    .filter(|a| a.is_empty() || a.starts_with(|c: char| c.is_whitespace()))
                {
                    after_struct.trim_start().split_once(char::is_whitespace)
                } else {
                    rest2.split_once(char::is_whitespace)
                };
                if let Some((canonical, decls)) = alias_decl {
                    if let Some(canonical_fields) = struct_fields.get(canonical).cloned() {
                        let canonical_dims = struct_field_dims.get(canonical).cloned();
                        for declarator in split_top_level(decls.trim()) {
                            let name = clean_sv_name(declarator);
                            if is_sv_ident(name) && name != canonical {
                                struct_fields
                                    .entry(name.to_string())
                                    .or_insert_with(|| canonical_fields.clone());
                                struct_alias_canonical
                                    .entry(name.to_string())
                                    .or_insert_with(|| canonical.to_string());
                                if let Some(dims) = &canonical_dims {
                                    struct_field_dims
                                        .entry(name.to_string())
                                        .or_insert_with(|| dims.clone());
                                }
                            }
                        }
                    }
                }
                continue;
            }
            let (ty, declarators) = if first == "struct" {
                let after_first = after_first.trim_start();
                match after_first.split_once(char::is_whitespace) {
                    Some((sn, decls)) if struct_fields.contains_key(sn) => (sn, decls),
                    _ => continue,
                }
            } else if struct_fields.contains_key(first) {
                (first, after_first)
            } else {
                continue;
            };
            let parts = split_top_level(declarators.trim());
            if let Some(first_decl) = parts.first() {
                let paren_at = first_decl.find('(');
                let eq_at = first_decl.find('=');
                if paren_at.is_some_and(|p| eq_at.is_none_or(|e| p < e)) {
                    continue;
                }
            }
            let canon_ty = canonical_struct_ty(&struct_alias_canonical, ty);
            for declarator in parts {
                let name = clean_sv_name(declarator);
                if is_sv_ident(name) {
                    record_sv(
                        &mut struct_var_types,
                        &mut struct_var_conflicts,
                        name,
                        &canon_ty,
                        &struct_alias_canonical,
                    );
                }
            }
        }
        // Struct-typed parameters (`float f(S s)`, `float f(S a, b)`).
        let sv_bytes = struct_joined.as_bytes();
        let mut svi = 0usize;
        while svi < sv_bytes.len() {
            if sv_bytes[svi] == b'(' {
                if let Some(close) = body_paren_matches.get(svi).copied().flatten() {
                    let inner = &struct_joined[svi + 1..close];
                    let mut inherited: Option<String> = None;
                    for seg in split_top_level(inner) {
                        for (clause_idx, clause) in seg.split(';').enumerate() {
                            if clause_idx > 0 {
                                inherited = None;
                            }
                            let rest = strip_q(clause);
                            let mut toks = rest.split_whitespace();
                            let Some(first) = toks.next() else {
                                continue;
                            };
                            if first == "struct" {
                                if let (Some(sn), Some(name_tok)) = (toks.next(), toks.next()) {
                                    if struct_fields.contains_key(sn) {
                                        let name = clean_sv_name(name_tok);
                                        let canon_sn =
                                            canonical_struct_ty(&struct_alias_canonical, sn);
                                        if is_sv_ident(name) {
                                            record_sv(
                                                &mut struct_var_types,
                                                &mut struct_var_conflicts,
                                                name,
                                                &canon_sn,
                                                &struct_alias_canonical,
                                            );
                                        }
                                        inherited = Some(canon_sn);
                                    }
                                }
                            } else if struct_fields.contains_key(first) {
                                if let Some(name_tok) = toks.next() {
                                    let name = clean_sv_name(name_tok);
                                    let canon_first =
                                        canonical_struct_ty(&struct_alias_canonical, first);
                                    if is_sv_ident(name) && !name_tok.contains('(') {
                                        record_sv(
                                            &mut struct_var_types,
                                            &mut struct_var_conflicts,
                                            name,
                                            &canon_first,
                                            &struct_alias_canonical,
                                        );
                                    }
                                    inherited = Some(canon_first);
                                }
                            } else if is_decl_type_name(first) {
                                inherited = None;
                            } else if let Some(ty) = &inherited {
                                let name = clean_sv_name(first);
                                if is_sv_ident(name) && !first.contains(['(', '.']) {
                                    record_sv(
                                        &mut struct_var_types,
                                        &mut struct_var_conflicts,
                                        name,
                                        ty,
                                        &struct_alias_canonical,
                                    );
                                }
                            }
                        }
                    }
                }
            }
            svi += 1;
        }
    }
    // Names that are never compile-time constants in a `const` initializer:
    // every declared parameter/local/varying/attribute (the `decl_types`
    // keys plus bools and matrix names), except names declared `const`
    // with a constant initializer themselves. `const float k = param;` (or
    // a varying) must convert to a plain declaration — GLSL `const`
    // initializers cannot reference parameters or varyings, and the old
    // uniform/`g_*`-only check kept them verbatim.
    let non_constant_idents: HashSet<String> = {
        let mut declared_names: HashSet<String> = decl_types
            .keys()
            .cloned()
            .chain(bools.iter().cloned())
            .collect();
        // Names with at least one non-const declaration (filled by the
        // scans below): the final subtraction removes a name only when
        // ALL its declarations are const.
        let mut nonconst_declared: HashSet<String> = HashSet::new();
        // Comment-stripped body (like every other scan feeding
        // `const_pairs` below): a commented `mat3`/`const` declaration
        // must not register its names as declared (non-constant)
        // idents, or it poisons the constant classification.
        for c in re!(r"\bmat[234]\s+(\w+)").captures_iter(&comment_stripped_body) {
            declared_names.insert(c[1].to_string());
        }
        // Bool-family/vector/matrix spellings the `decl_types` scan does
        // not record (bvecN/boolN/matN/floatNxN): first declarators via
        // regex (trailing class excludes function names), grouped
        // declarators and parameter continuators via the segment/paren
        // scans below — a `const` initializer mentioning any of them is
        // non-constant even when the name is a later grouped declarator.
        for c in re!(r"\b(bvec[234]|bool[234]|mat[234]|float[234]x[234])\s+(\w+)\s*[\[;=,)]")
            .captures_iter(&comment_stripped_body)
        {
            declared_names.insert(c[2].to_string());
        }
        {
            let clean_nc_name = |raw: &str| -> String {
                raw.trim()
                    .split(['=', '[', '('])
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_end_matches(',')
                    .to_string()
            };
            let is_nc_type = |ty: &str| {
                matches!(
                    ty,
                    "bool"
                        | "bvec2"
                        | "bvec3"
                        | "bvec4"
                        | "bool2"
                        | "bool3"
                        | "bool4"
                        | "mat2"
                        | "mat3"
                        | "mat4"
                        | "float2x2"
                        | "float3x3"
                        | "float4x4"
                )
            };
            // Struct/custom type names: a declared type token that is a
            // plain identifier but no builtin type or keyword (`S s;`,
            // `struct S s;`, a typedef alias). Variables/parameters of
            // such types are runtime values, never compile-time
            // constants — `const float k = s.x;` must not stay `const`.
            // Expression statements cannot masquerade: their first token
            // carries `(`/`.`/`=`/operator bytes (rejected by the plain-
            // identifier test) or has no declarator name after it, and a
            // call/header segment is rejected by the paren guard below.
            let is_custom_type = |ty: &str| {
                !ty.is_empty()
                    && ty.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && !matches!(
                        ty,
                        "bool"
                            | "bvec2"
                            | "bvec3"
                            | "bvec4"
                            | "bool2"
                            | "bool3"
                            | "bool4"
                            | "mat2"
                            | "mat3"
                            | "mat4"
                            | "float"
                            | "float2"
                            | "float3"
                            | "float4"
                            | "float2x2"
                            | "float3x3"
                            | "float4x4"
                            | "int"
                            | "int2"
                            | "int3"
                            | "int4"
                            | "ivec2"
                            | "ivec3"
                            | "ivec4"
                            | "uint"
                            | "uint2"
                            | "uint3"
                            | "uint4"
                            | "uvec2"
                            | "uvec3"
                            | "uvec4"
                            | "vec2"
                            | "vec3"
                            | "vec4"
                            | "void"
                            | "return"
                            | "if"
                            | "else"
                            | "while"
                            | "for"
                            | "do"
                            | "switch"
                            | "case"
                            | "default"
                            | "break"
                            | "continue"
                            | "struct"
                            | "true"
                            | "false"
                            | "const"
                            | "static"
                            | "uniform"
                            | "varying"
                            | "attribute"
                            | "in"
                            | "out"
                            | "inout"
                            | "highp"
                            | "mediump"
                            | "lowp"
                            | "precision"
                    )
            };
            let joined_nc: String = comment_stripped_body.clone();
            // Struct-body segments are FIELD declarations, not
            // variables: exclude segments starting inside a struct
            // body (like the `decl_types` segment scan) so a field
            // name never poisons the non-constant classification.
            let mut nc_seg_offset = 0usize;
            for segment in joined_nc.split([';', '{', '}']) {
                let seg_start = nc_seg_offset;
                nc_seg_offset += segment.len() + 1;
                let first_pos = seg_start + (segment.len() - segment.trim_start().len());
                if in_struct_body(first_pos, &struct_body_ranges) {
                    continue;
                }
                let mut rest = strip_braceless_prefix(segment).trim();
                let mut seg_const = false;
                loop {
                    // `layout(…)` prefixes between qualifiers are skipped
                    // (`layout(location = 0) in S s;`) so the type token
                    // below is the real type.
                    if let Some(after) = skip_layout_prefix(rest) {
                        rest = after.trim_start();
                        continue;
                    }
                    let first = rest.split_whitespace().next().unwrap_or("");
                    if matches!(
                        first,
                        "const"
                            | "static"
                            | "extern"
                            | "highp"
                            | "mediump"
                            | "lowp"
                            | "varying"
                            | "uniform"
                            | "attribute"
                            | "in"
                            | "out"
                            | "inout"
                    ) && rest.len() > first.len()
                    {
                        if first == "const" {
                            seg_const = true;
                        }
                        rest = rest[first.len()..].trim_start();
                    } else {
                        break;
                    }
                }
                let Some((ty, declarators)) = rest.split_once(char::is_whitespace) else {
                    continue;
                };
                if ty == "struct" {
                    // `struct S s;`: the variable is the second token.
                    let mut toks = declarators.split_whitespace();
                    let _type_name = toks.next();
                    if let Some(name_tok) = toks.next() {
                        let name = clean_nc_name(name_tok);
                        if !name.is_empty()
                            && name
                                .chars()
                                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                        {
                            if !seg_const {
                                nonconst_declared.insert(name.clone());
                            }
                            if !seg_const {
                                nonconst_declared.insert(name.clone());
                            }
                            declared_names.insert(name);
                        }
                    }
                    continue;
                }
                if !is_nc_type(ty) && !is_custom_type(ty) {
                    // Builtin-typed declarations (`float k = ...`) are not
                    // recorded in `declared_names` by this scan, but a
                    // non-const one must still defeat the all-const
                    // subtraction below when the same name is `const`
                    // with a constant initializer in another scope.
                    if !seg_const && is_known_type_token(ty) {
                        let nc_parts = split_top_level(declarators.trim());
                        let fn_like = nc_parts.first().is_some_and(|d| {
                            let p = d.find('(');
                            let e = d.find('=');
                            p.is_some_and(|pp| e.is_none_or(|ee| pp < ee))
                        });
                        if !fn_like {
                            for declarator in nc_parts {
                                let name = clean_nc_name(declarator);
                                if !name.is_empty()
                                    && name
                                        .chars()
                                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                                {
                                    nonconst_declared.insert(name);
                                }
                            }
                        }
                    }
                    continue;
                }
                let parts = split_top_level(declarators.trim());
                if let Some(first) = parts.first() {
                    let paren_at = first.find('(');
                    let eq_at = first.find('=');
                    if paren_at.is_some_and(|p| eq_at.is_none_or(|e| p < e)) {
                        continue;
                    }
                }
                for declarator in parts {
                    let name = clean_nc_name(declarator);
                    if !name.is_empty()
                        && name
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    {
                        // Bool/bvec/mat/custom declarators count as
                        // non-const declarations too (like the struct
                        // and builtin branches): a same-named `const`
                        // in another scope must stay non-constant.
                        if !seg_const {
                            nonconst_declared.insert(name.clone());
                        }
                        declared_names.insert(name);
                    }
                }
            }
            // Comment-stripped body (see the bool scan above): a
            // commented signature must not register its parameters as
            // declared names.
            let bytes_nc = comment_stripped_body.as_bytes();
            let mut i = 0usize;
            while i < bytes_nc.len() {
                if bytes_nc[i] == b'(' {
                    if let Some(close) = body_paren_matches.get(i).copied().flatten() {
                        let inner = &comment_stripped_body[i + 1..close];
                        let mut inherited: Option<&str> = None;
                        let mut inherited_const = false;
                        // Declarator-aware position tracking: a bare
                        // identifier segment AFTER a complete declarator
                        // in this list is a grouped continuator name, not
                        // a type (`float f(mat3 a, b)` — `b` used to be
                        // swallowed as a custom type and never recorded,
                        // so `const float k = b[0][0];` stayed const).
                        let mut declarator_seen = false;
                        for segment in split_top_level(inner) {
                            for (clause_idx, clause) in segment.split(';').enumerate() {
                                if clause_idx > 0 {
                                    inherited = None;
                                    inherited_const = false;
                                    declarator_seen = false;
                                }
                                let mut clause_const = false;
                                let mut rest = clause.trim();
                                loop {
                                    if let Some(after) = skip_layout_prefix(rest) {
                                        rest = after.trim_start();
                                        continue;
                                    }
                                    let first = rest.split_whitespace().next().unwrap_or("");
                                    if matches!(
                                        first,
                                        "const"
                                            | "static"
                                            | "extern"
                                            | "in"
                                            | "out"
                                            | "inout"
                                            | "highp"
                                            | "mediump"
                                            | "lowp"
                                    ) && rest.len() > first.len()
                                    {
                                        if first == "const" {
                                            clause_const = true;
                                        }
                                        rest = rest[first.len()..].trim_start();
                                    } else {
                                        break;
                                    }
                                }
                                let mut toks = rest.split_whitespace();
                                let Some(first) = toks.next() else {
                                    continue;
                                };
                                let tok_count = rest.split_whitespace().count();
                                if first == "struct" {
                                    // `struct S s` parameter: `s` is the
                                    // declared name (second token after
                                    // the keyword is the type name).
                                    inherited = Some(first);
                                    inherited_const = clause_const;
                                    let _type_name = toks.next();
                                    if let Some(name_tok) = toks.next() {
                                        let name = clean_nc_name(name_tok);
                                        if !name.is_empty()
                                            && name
                                                .chars()
                                                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                                        {
                                            if !clause_const {
                                                nonconst_declared.insert(name.clone());
                                            }
                                            declared_names.insert(name);
                                        }
                                    }
                                    declarator_seen = true;
                                } else if declarator_seen && tok_count == 1 {
                                    // Bare single-token segment after a
                                    // complete declarator: a continuator
                                    // NAME (`b` in `mat3 a, b`), not a type
                                    // — record it and keep the inherited
                                    // type for later continuators. A builtin
                                    // type token alone stays an unnamed
                                    // parameter type, handled below.
                                    let base = first.split(['[', '(', '=']).next().unwrap_or(first);
                                    let name = clean_nc_name(first);
                                    if !is_nc_type(base)
                                        && is_custom_type(base)
                                        && !first.contains('(')
                                        && !name.is_empty()
                                        && name
                                            .chars()
                                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                                    {
                                        if !inherited_const {
                                            nonconst_declared.insert(name.clone());
                                        }
                                        declared_names.insert(name);
                                    }
                                } else if is_nc_type(first)
                                    || is_custom_type(first)
                                    || is_known_type_token(first)
                                {
                                    inherited = Some(first);
                                    inherited_const = clause_const;
                                    if let Some(name_tok) = toks.next() {
                                        let name = clean_nc_name(name_tok);
                                        if !name.is_empty()
                                            && name
                                                .chars()
                                                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                                        {
                                            if !clause_const {
                                                nonconst_declared.insert(name.clone());
                                            }
                                            declared_names.insert(name);
                                        }
                                    }
                                    declarator_seen = true;
                                } else if inherited.is_some() {
                                    let name = clean_nc_name(first);
                                    if !name.is_empty()
                                        && !first.contains('(')
                                        && name
                                            .chars()
                                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                                    {
                                        if !inherited_const {
                                            nonconst_declared.insert(name.clone());
                                        }
                                        declared_names.insert(name);
                                    }
                                    declarator_seen = true;
                                }
                            }
                        }
                    }
                }
                i += 1;
            }
        }
        const CTORS: &[&str] = &[
            "float", "int", "uint", "bool", "vec2", "vec3", "vec4", "ivec2", "ivec3", "ivec4",
            "mat2", "mat3", "mat4", "float2", "float3", "float4", "int2", "int3", "int4", "CAST2",
            "CAST3", "CAST4",
        ];
        let mut const_pairs: Vec<(String, String)> = Vec::new();
        for c in re!(r"(?m)(?:^|[;{}])\s*(?:(?:static|highp|mediump|lowp)\s+)*const\s+(?:(?:static|highp|mediump|lowp)\s+)*\w+\s+([^;]+);")
            .captures_iter(&comment_stripped_body)
        {
            let decls = c[1].split("//").next().unwrap_or(&c[1]);
            for declarator in split_top_level(decls.trim()) {
                let Some(eq) = declarator.find('=') else {
                    continue;
                };
                let name = declarator[..eq]
                    .trim()
                    .split(['[', '('])
                    .next()
                    .unwrap_or("")
                    .trim();
                if !name.is_empty()
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                {
                    const_pairs.push((name.to_string(), declarator[eq + 1..].to_string()));
                }
            }
        }
        let mut constant_names: HashSet<String> = HashSet::new();
        loop {
            let mut progressed = false;
            for (name, rhs) in &const_pairs {
                if constant_names.contains(name) {
                    continue;
                }
                let calls_ok = re!(r"(\w+)\s*\(")
                    .captures_iter(rhs)
                    .all(|c| CTORS.contains(&&c[1]));
                let ok = calls_ok
                    && re!(r"\w+").find_iter(rhs).all(|m| {
                        let id = m.as_str();
                        !(id.starts_with("g_")
                            || is_builtin_value_name(id)
                            || uniforms.contains(id))
                            && (!declared_names.contains(id) || constant_names.contains(id))
                    });
                if ok {
                    constant_names.insert(name.clone());
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
        // Subtract a name only when ALL its declarations are const:
        // a name also declared non-const anywhere (a shadowing local
        // in another scope) stays non-constant even when one scope's
        // `const` initializer is constant.
        declared_names
            .into_iter()
            .filter(|n| nonconst_declared.contains(n) || !constant_names.contains(n))
            .collect()
    };
    // A `main` local in any declarator position of a declaration
    // statement (`vec2 a, main;` — `main` is a grouped continuator the
    // type-token regex missed, and `uint`/`ivec`/`bool` locals were
    // never in its type set): scan statement segments' declarator
    // lists for a declarator named exactly `main`.
    let main_variable = {
        let is_decl_ty = |t: &str| {
            // Non-square matrix spellings (`mat2x3`, `float2x2`, …) fold
            // through the shared matrix-dims parser (the digit-trim
            // below read `mat2x`/`float2x` as the base and rejected them,
            // so a `mat2x3 main` local never triggered the entry-point
            // rename protection).
            if crate::shader_preprocessor::parse_matrix_dims(t).is_some() {
                return true;
            }
            let base = t.trim_end_matches(|c: char| c.is_ascii_digit());
            if matches!(
                base,
                "vec" | "ivec" | "uvec" | "bvec" | "float" | "int" | "uint" | "bool" | "mat"
            ) && (base.len() == t.len() || t[base.len()..].chars().all(|c| c.is_ascii_digit()))
            {
                return true;
            }
            // Struct / typedef type names (`S s;`, `myf k;`, `struct S s;`
            // heads handled by the caller): a plain non-keyword identifier
            // in type position — a two-identifier statement head is a
            // declaration in GLSL/HLSL, and expression heads (`return x`,
            // calls, assignments) are excluded by the keyword list / the
            // declarator-name check at the call sites.
            !t.is_empty()
                && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !t.chars().next().is_some_and(|c| c.is_ascii_digit())
                && !matches!(
                    t,
                    "void"
                        | "return"
                        | "if"
                        | "else"
                        | "while"
                        | "for"
                        | "do"
                        | "switch"
                        | "case"
                        | "default"
                        | "break"
                        | "continue"
                        | "struct"
                        | "typedef"
                        | "enum"
                        | "goto"
                        | "true"
                        | "false"
                        | "const"
                        | "static"
                        | "uniform"
                        | "varying"
                        | "attribute"
                        | "in"
                        | "out"
                        | "inout"
                        | "highp"
                        | "mediump"
                        | "lowp"
                        | "flat"
                        | "smooth"
                        | "centroid"
                        | "noperspective"
                        | "sample"
                        | "invariant"
                        | "precision"
                        | "shared"
                        | "coherent"
                        | "volatile"
                        | "readonly"
                        | "writeonly"
                )
        };
        let joined: String = comment_stripped_body.clone();
        let mut found = false;
        for segment in joined.split([';', '{', '}']) {
            let mut rest = strip_braceless_prefix(segment).trim();
            loop {
                if let Some(after) = skip_layout_prefix(rest) {
                    rest = after.trim_start();
                    continue;
                }
                let first = rest.split_whitespace().next().unwrap_or("");
                if matches!(
                    first,
                    "const"
                        | "static"
                        | "varying"
                        | "uniform"
                        | "in"
                        | "out"
                        | "inout"
                        | "attribute"
                        | "highp"
                        | "mediump"
                        | "lowp"
                        | "flat"
                        | "smooth"
                        | "centroid"
                        | "noperspective"
                        | "sample"
                ) && rest.len() > first.len()
                {
                    rest = rest[first.len()..].trim_start();
                } else {
                    break;
                }
            }
            let mut parts = rest.splitn(2, char::is_whitespace);
            let (Some(ty), Some(declarators)) = (parts.next(), parts.next()) else {
                continue;
            };
            if !is_decl_ty(ty) {
                continue;
            }
            for declarator in split_top_level(declarators) {
                let declarator = declarator.trim();
                // A function declarator (`main(…)`) is not a variable.
                let cut = declarator.find(['=', '[', '(']).unwrap_or(declarator.len());
                if declarator[cut..].starts_with('(') {
                    continue;
                }
                let name = declarator[..cut].trim();
                if name == "main" {
                    found = true;
                    break;
                }
            }
            if found {
                break;
            }
        }
        if !found {
            // Parenthesised declarator lists the statement scan cannot
            // see: function parameters (`float f(float main)`) and
            // for-init declarators (`for (int main = 0; …)`) sit inside
            // parens, never at a statement-segment head. Scan every
            // paren list: comma clauses are declarators (typeless
            // continuators inherit the previous clause's type), and
            // `;` clauses (for-init/condition/increment) reset it.
            let clean_name = |raw: &str| -> String {
                raw.trim()
                    .split(['=', '[', '('])
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_end_matches(',')
                    .to_string()
            };
            let bytes = joined.as_bytes();
            let mut i = 0usize;
            while i < bytes.len() && !found {
                if bytes[i] == b'(' {
                    if let Some(close) = body_paren_matches.get(i).copied().flatten() {
                        let inner = &joined[i + 1..close];
                        let mut inherited: Option<&str> = None;
                        for segment in split_top_level(inner) {
                            for (clause_idx, clause) in segment.split(';').enumerate() {
                                if clause_idx > 0 {
                                    inherited = None;
                                }
                                let mut rest = clause.trim();
                                loop {
                                    if let Some(after) = skip_layout_prefix(rest) {
                                        rest = after.trim_start();
                                        continue;
                                    }
                                    let first = rest.split_whitespace().next().unwrap_or("");
                                    if matches!(
                                        first,
                                        "const"
                                            | "static"
                                            | "varying"
                                            | "uniform"
                                            | "attribute"
                                            | "in"
                                            | "out"
                                            | "inout"
                                            | "highp"
                                            | "mediump"
                                            | "lowp"
                                            | "flat"
                                            | "smooth"
                                            | "centroid"
                                            | "noperspective"
                                            | "sample"
                                    ) && rest.len() > first.len()
                                    {
                                        rest = rest[first.len()..].trim_start();
                                    } else {
                                        break;
                                    }
                                }
                                let mut toks = rest.split_whitespace();
                                let Some(first_tok) = toks.next() else {
                                    continue;
                                };
                                if is_decl_ty(first_tok) {
                                    if let Some(name_tok) = toks.next() {
                                        if clean_name(name_tok) == "main" {
                                            found = true;
                                            break;
                                        }
                                        inherited = Some(first_tok);
                                    }
                                } else if inherited.is_some()
                                    && !first_tok.contains('(')
                                    && clean_name(first_tok) == "main"
                                {
                                    found = true;
                                    break;
                                }
                            }
                            if found {
                                break;
                            }
                        }
                    }
                }
                i += 1;
            }
        }
        found
    };

    // Entry-point `main` tokens to protect from the variable rename below,
    // found on the comment-masked whole body (byte-preserving mask, so
    // offsets map back to the original lines): a signature split across
    // lines (`void\nmain()`) or with a comment between the keywords
    // (`void /*c*/ main()`) matches here, where the old per-line
    // `\bvoid\s+main\b` on the raw line missed both and renamed the
    // entry point itself. `(line index, start col, end col)` per token.
    let void_main_tokens: Vec<(usize, usize, usize)> = if main_variable {
        let mut in_block = false;
        let masked_body = body
            .lines()
            .map(|line| mask_comments_line_stateful(line, &mut in_block))
            .collect::<Vec<_>>()
            .join("\n");
        let mut toks = Vec::new();
        for m in re!(r"\bvoid\s+main\b").find_iter(&masked_body) {
            let off = m.as_str().rfind("main").unwrap_or(0);
            let start = m.start() + off;
            let line_idx = masked_body[..start].matches('\n').count();
            let line_start = masked_body[..start].rfind('\n').map_or(0, |p| p + 1);
            toks.push((line_idx, start - line_start, start - line_start + 4));
        }
        toks
    } else {
        Vec::new()
    };

    // Known custom declarator types for the shadow scan at the loop
    // tail: struct names and struct-typed variables' types from the
    // tables above, plus `typedef` aliases (`typedef float myf;`,
    // `typedef struct S MyS;`, `typedef struct { … } Alias;`). Without
    // them `S k;` / `myf k;` under `#define k …` never got its `#undef`.
    // `(known types, alias -> ultimate base type)`: the alias map
    // resolves typedef return/declarator types to their canonical
    // spelling (`typedef bool myb;` returns are bool-typed,
    // `typedef bvec2 mbv;` returns convert through `bvec2`) for the
    // header typing below — admission via `shadow_known_types` alone
    // left `is_bool_type_name`/`conv_of_type` on the alias spelling,
    // which reads as a float return.
    let (shadow_known_types, type_aliases): (HashSet<String>, HashMap<String, String>) = {
        let mut known: HashSet<String> = struct_fields.keys().cloned().collect();
        known.extend(struct_var_types.values().cloned());
        // Same typedef scan the early alias resolution uses.
        let aliases = typedef_type_aliases(comment_stripped_body.as_str());
        known.extend(aliases.keys().cloned());
        (known, aliases)
    };
    // Ultimate canonical spelling of a (possibly typedef-aliased)
    // type name, following alias chains (`Other -> Alias -> bool`).
    let resolve_type_alias = |ty: &str| -> String {
        let mut cur = ty.to_string();
        for _ in 0..16 {
            match type_aliases.get(&cur) {
                Some(base) if base != &cur => cur = base.clone(),
                _ => break,
            }
        }
        cur
    };
    // Alias return types for the preamble-`#undef` scan below
    // (`typedef float myf; myf log10(…)` defines a preamble name
    // through its alias spelling just like `float log10(…)`).
    let preamble_alias_alt = alias_alt_suffix(&type_aliases, |r| {
        matches!(
            r,
            "float"
                | "int"
                | "uint"
                | "bool"
                | "void"
                | "vec2"
                | "vec3"
                | "vec4"
                | "ivec2"
                | "ivec3"
                | "ivec4"
                | "uvec2"
                | "uvec3"
                | "uvec4"
                | "bvec2"
                | "bvec3"
                | "bvec4"
                | "float2"
                | "float3"
                | "float4"
                | "int2"
                | "int3"
                | "int4"
                | "uint2"
                | "uint3"
                | "uint4"
                | "bool2"
                | "bool3"
                | "bool4"
                | "mat2"
                | "mat3"
                | "mat4"
        )
    });
    // Unsized-array alias pattern (built once): alias-typed
    // declarators (`typedef float myf; myf w[] = u_arr;`) convert
    // like their canonical spellings.
    let unsized_alias_re = {
        let alt = alias_alt_suffix(&type_aliases, |r| {
            matches!(
                r,
                "float"
                    | "float2"
                    | "float3"
                    | "float4"
                    | "vec2"
                    | "vec3"
                    | "vec4"
                    | "ivec2"
                    | "ivec3"
                    | "ivec4"
                    | "uvec2"
                    | "uvec3"
                    | "uvec4"
                    | "bvec2"
                    | "bvec3"
                    | "bvec4"
                    | "int"
                    | "int2"
                    | "int3"
                    | "int4"
                    | "uint"
                    | "uint2"
                    | "uint3"
                    | "uint4"
                    | "bool"
                    | "bool2"
                    | "bool3"
                    | "bool4"
                    | "mat2"
                    | "mat3"
                    | "mat4"
            )
        });
        if alt.is_empty() {
            re!(r"^((?:.*?[;{})]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{}]*?:|\s*default\s*:)??\s*)(float[234]?|vec[234]|ivec[234]|uvec[234]|bvec[234]|int[234]?|uint[234]?|bool[234]?|mat[234])\s+([^;]+);(.*)$").clone()
        } else {
            Regex::new(&format!(
                r"^((?:.*?[;{{}})]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{{}}]*?:|\s*default\s*:)??\s*)(float[234]?|vec[234]|ivec[234]|uvec[234]|bvec[234]|int[234]?|uint[234]?|bool[234]?|mat[234]{alt})\s+([^;]+);(.*)$"
            ))
            .unwrap_or_else(|_| {
                re!(r"^((?:.*?[;{})]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{}]*?:|\s*default\s*:)??\s*)(float[234]?|vec[234]|ivec[234]|uvec[234]|bvec[234]|int[234]?|uint[234]?|bool[234]?|mat[234])\s+([^;]+);(.*)$").clone()
            })
        }
    };

    let mut out_lines: Vec<String> = Vec::new();
    for name in PREAMBLE_NAMES {
        // Any function definition of a preamble macro name needs the
        // `#undef`: qualifiers (`static`/`inline`/precision) before
        // the return type, `uint`-family return types, and definitions
        // not at line start (mid-line after a `;`/`{`/`}`) all count.
        let defines_function = Regex::new(&format!(
            r"(?m)(?:^|[;{{}}])\s*(?:(?:static|const|highp|mediump|lowp|flat|smooth|inline|extern)\s+)*(?:float|int|uint|bool|void|vec[234]|ivec[234]|uvec[234]|bvec[234]|float[234]|int[234]|uint[234]|bool[234]|mat[234]{preamble_alias_alt})\s+{name}\s*\("
        ))
        .map(|r| r.is_match(&comment_stripped_body))
        .unwrap_or(false);
        if defines_function {
            out_lines.push(format!("#undef {name}"));
        }
    }

    let mut depth = 0i32;
    // Block-comment state for the brace-depth scan at the loop tail:
    // braces inside `/* … */` (even spanning lines) are not code.
    let mut depth_in_block_comment = false;
    // Return type of the function whose body the current line is in (the bool
    // flag plus the conversion family for numeric returns: `int`/`uint`/
    // `float`), so `!h` in a `return` is typed by its function, not by syntax.
    let mut fn_stack: Vec<(i32, bool, &'static str, String)> = Vec::new();
    let mut pending_fn_is_bool: Option<(bool, &'static str, String)> = None;
    // Split function headers: a return type (and optionally the name)
    // seen at a statement boundary with no `(` yet, carried across
    // lines until the name/`(` completes it (`float\nfoo() { … }`,
    // `float foo\n() { … }`). The per-line header regex needs type +
    // name + `(` on ONE line and missed both shapes, typing the
    // body's returns by the OUTER function (or float default).
    let mut pending_header_ret: Option<(bool, &'static str, String)> = None;
    let mut pending_header_name = false;
    let mut conditionals = 0i32;
    // Names turned into `#define`s by this pass (`const float k = ...` at global scope, the
    // unsized-array alias below). A later `const` initializer mentioning one expands to the
    // same non-constant expression, so it must be treated as non-constant too even though
    // the token itself is neither a uniform nor `g_*`.
    let mut macro_converted: HashSet<String> = HashSet::new();
    // Names this pass has emitted as `#define` and not yet `#undef`ed:
    // a second conversion of the same name redefines the macro
    // (rejected downstream), and a later shadowing declaration of the
    // name expands through the macro — both get an `#undef` at the
    // first such site (see the conversion sites and the per-line
    // shadow scan at the loop tail).
    let mut macro_defined_active: HashSet<String> = HashSet::new();
    // Conditional snapshots of `macro_defined_active` (aligned with
    // `conditionals` below): `#if` pushes, `#elif`/`#else` restore,
    // `#endif` restores-and-pops — conversions/`#define`s inside one
    // branch must not leak their active state into the alternative
    // branch or past the conditional.
    let mut macro_cond_snapshots: Vec<HashSet<String>> = Vec::new();
    // Struct-brace state for the shadow scan at the loop tail: a
    // struct definition opened on an earlier line (before any macro
    // became active) is still open when its `} k;` instance line
    // arrives.
    let mut shadow_braces = ShadowBraceState::default();
    // Brace depth of the innermost enclosing struct's field block
    // (`struct S { … }` fields sit one depth past the opening line):
    // a field named `main` is exempt from the `tp_main_var` rename
    // below (its `.main` accesses were already preserved, so
    // renaming the declaration broke the pair).
    // A stack, not a single slot: a nested struct definition
    // (`struct Outer { struct Inner { … } … }`) overwrote the one
    // slot, and closing the inner struct then cleared the outer
    // field exemption for the fields that follow it.
    let mut struct_field_depths: Vec<i32> = Vec::new();
    // Wrapped `const` declarations joined onto their first line (same
    // line count, continuations blanked) so the same-line const
    // conversion below sees them — see `join_wrapped_const_decls`.
    let joined_const_body = join_wrapped_const_decls(body);
    for (line_idx, line) in joined_const_body.lines().enumerate() {
        // Pending split-header state at this line's start, for the
        // per-segment `fn_header_types` synthesis below (the tracking
        // block further down consumes it while updating `fn_stack`).
        let pending_ret_at_line_start = pending_header_ret
            .as_ref()
            .map(|(b, c, ty)| (*b, *c, ty.clone(), pending_header_name));
        let trimmed = line.trim_start();
        // A stray `#endif` / `#else` (the shader author's typo) is ignored by Wallpaper Engine.
        if re!(r"^#\s*if").is_match(trimmed) {
            conditionals += 1;
            macro_cond_snapshots.push(macro_defined_active.clone());
        } else if re!(r"^#\s*(?:endif|else|elif)\b").is_match(trimmed) {
            if conditionals == 0 {
                continue;
            }
            if re!(r"^#\s*endif\b").is_match(trimmed) {
                conditionals -= 1;
                if let Some(snap) = macro_cond_snapshots.pop() {
                    macro_defined_active = snap;
                }
            } else if let Some(snap) = macro_cond_snapshots.last() {
                macro_defined_active = snap.clone();
            }
        }
        // Track the enclosing function's return type for `return !h` typing
        // below: a header line (or a multi-line header completed by a `{` line)
        // pushes on entry; the stack pops when the brace depth falls back to
        // the entry depth at the end of the iteration.
        {
            // Last header occurrence anywhere after a `;`/`{`/`}` (or
            // line start) on this line: a second compact function
            // (`… } float g() {`) was previously typed by the first
            // function's return because only line-start headers
            // matched. The brace depth at that header (line-start
            // depth plus braces before it on the line) is its stack
            // entry, so the end-of-line pop stays correct.
            // Header scan (and the entry-depth brace count below) on
            // the comment-masked line: a `/* { */` before the header
            // inflated the entry depth by the comment's braces (the
            // old `//`-only strip), popping the function at its own
            // opening line and losing its return typing inside. The
            // mask is byte-preserving, so match offsets still index
            // the raw line.
            let mut header_in_block = depth_in_block_comment;
            let masked_line = mask_comments_line_stateful(line, &mut header_in_block);
            // The type token is captured generically and filtered to
            // the builtin spellings or a KNOWN STRUCT name: a
            // struct-returning header (`S f() { return {…}; }`) must
            // push its raw type too, or the return brace list types
            // by the float default instead of `S`'s fields.
            let headers = re!(r"(?:^|[;{}])\s*(?:(?:static|const|highp|mediump|lowp|flat|smooth|inline|extern)\s+)*(\w+)\s+\w+\s*\(")
                .captures_iter(&masked_line)
                .filter(|h| {
                    let ty = h.get(1).map(|m| m.as_str()).unwrap_or("");
                    matches!(
                        ty,
                        "bool"
                            | "bool2"
                            | "bool3"
                            | "bool4"
                            | "bvec2"
                            | "bvec3"
                            | "bvec4"
                            | "float"
                            | "int"
                            | "uint"
                            | "vec2"
                            | "vec3"
                            | "vec4"
                            | "ivec2"
                            | "ivec3"
                            | "ivec4"
                            | "uvec2"
                            | "uvec3"
                            | "uvec4"
                            | "float2"
                            | "float3"
                            | "float4"
                            | "int2"
                            | "int3"
                            | "int4"
                            | "uint2"
                            | "uint3"
                            | "uint4"
                            | "mat2"
                            | "mat3"
                            | "mat4"
                            | "void"
                    // Typedef aliases count too (`typedef struct S MyS;`
                    // / `typedef bool myb;`): the split-header path below
                    // admits them via `shadow_known_types`, and a same-line
                    // `MyS f() { … }` header must push its return type the
                    // same way instead of typing returns by the float
                    // default.
                    ) || struct_fields.contains_key(ty)
                        || shadow_known_types.contains(ty)
                })
                .collect::<Vec<_>>();
            // Every header match on the line is processed in order, not
            // just `.last()`: a definition opening a body that stays
            // open at EOL must reach `fn_stack` even when a later
            // same-line match is a prototype/declaration inside it
            // (`.last()` kept only the prototype, popped/lost the
            // definition's return typing for following lines), and a
            // second real definition after a first one's `}` must
            // supersede it on the stack.
            if !headers.is_empty() {
                for h in &headers {
                    // A complete same-line header supersedes any split
                    // pending return type from earlier lines.
                    pending_header_ret = None;
                    pending_header_name = false;
                    let ty = h.get(1).map(|m| m.as_str()).unwrap_or("");
                    // Typedef-alias returns resolve to their canonical
                    // spelling for bool/conversion typing (`myb` for
                    // `bool`, `mbv` for `bvec2` keep their families);
                    // the raw spelling still rides the stack for
                    // struct-field brace typing.
                    let resolved_ty = resolve_type_alias(ty);
                    let is_bool_ret = is_bool_type_name(&resolved_ty, &struct_fields);
                    let ret_conv = conv_of_type(&resolved_ty);
                    let after = &masked_line[h.get(0).map(|m| m.end()).unwrap_or(0)..];
                    let brace_at = after.find('{');
                    let semi_at = after.find(';');
                    let opens_body = brace_at.is_some_and(|b| semi_at.is_none_or(|s| b < s));
                    if opens_body {
                        // Depth at the return-type token (not the match
                        // start): a second header after `}` on the same
                        // line matched starting at that `}`, and excluding
                        // it put the entry one deep, popping the function
                        // at the end of its opening line.
                        let before = &masked_line[..h.get(1).map(|m| m.start()).unwrap_or(0)];
                        let entry = depth + before.matches('{').count() as i32
                            - before.matches('}').count() as i32;
                        fn_stack.push((entry, is_bool_ret, ret_conv, ty.to_string()));
                        pending_fn_is_bool = None;
                    } else if semi_at.is_some() {
                        pending_fn_is_bool = None; // prototype or constructor decl
                    } else {
                        pending_fn_is_bool = Some((is_bool_ret, ret_conv, ty.to_string()));
                    }
                }
            } else if let Some((is_bool_ret, ret_conv, ret_ty)) = pending_fn_is_bool.clone() {
                if masked_line.contains('{') {
                    fn_stack.push((depth, is_bool_ret, ret_conv, ret_ty));
                    pending_fn_is_bool = None;
                } else if masked_line.contains(';') {
                    pending_fn_is_bool = None;
                }
            } else if pending_header_ret.is_some() {
                // Complete (or drop) a split header carried from
                // earlier lines: the name/`(` may land here, the name
                // may stand alone awaiting its `(`, or anything else
                // (`;`, a stray `{`, a longer segment) proves the lone
                // type token was not a header after all.
                let (ret_bool, ret_conv, ret_ty) = pending_header_ret.clone().unwrap();
                // Tail boundaries are `;`/`}` only: a `{` completing the
                // header on this line (`f(int a) {`) must stay in the
                // tail or the name/`(` completion never matches.
                let tail_start = masked_line.rfind([';', '}']).map_or(0, |at| at + 1);
                let tail_raw = &masked_line[tail_start..];
                let tail = tail_raw.trim_start();
                let tail_off = tail_start + (tail_raw.len() - tail.len());
                let paren_end = if pending_header_name {
                    tail.starts_with('(').then_some(tail_off + 1)
                } else {
                    re!(r"^(\w+)\s*\(")
                        .captures(tail)
                        .map(|m| tail_off + m.get(0).map(|x| x.end()).unwrap_or(0))
                };
                if let Some(paren_end) = paren_end {
                    pending_header_ret = None;
                    pending_header_name = false;
                    let after = &masked_line[paren_end..];
                    let brace_at = after.find('{');
                    let semi_at = after.find(';');
                    if brace_at.is_some_and(|b| semi_at.is_none_or(|s| b < s)) {
                        let before = &masked_line[..tail_off];
                        let entry = depth + before.matches('{').count() as i32
                            - before.matches('}').count() as i32;
                        fn_stack.push((entry, ret_bool, ret_conv, ret_ty));
                        pending_fn_is_bool = None;
                    } else if semi_at.is_some() {
                        pending_fn_is_bool = None;
                    } else {
                        pending_fn_is_bool = Some((ret_bool, ret_conv, ret_ty));
                    }
                } else if !pending_header_name
                    && !tail.is_empty()
                    && tail
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    && tail
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
                {
                    pending_header_name = true;
                } else if masked_line.contains(';') || masked_line.contains('{') {
                    pending_header_ret = None;
                    pending_header_name = false;
                }
            } else {
                // Start split-header tracking: the statement-boundary
                // tail segment is exactly [qualifiers] <type> (name
                // pending) or [qualifiers] <type> <name> (`(` pending)
                // with no `(` on the line. A lone type token as a whole
                // segment is not a valid statement otherwise, so this
                // cannot misfire on ordinary code.
                let tail_start = masked_line.rfind([';', '{', '}']).map_or(0, |at| at + 1);
                let tail = masked_line[tail_start..].trim();
                if !tail.contains('(') {
                    let mut toks: Vec<&str> = tail.split_whitespace().collect();
                    while toks.len() > 1
                        && matches!(
                            toks[0],
                            "static"
                                | "const"
                                | "highp"
                                | "mediump"
                                | "lowp"
                                | "flat"
                                | "smooth"
                                | "inline"
                                | "extern"
                        )
                    {
                        toks.remove(0);
                    }
                    let is_ret_type = |t: &str| {
                        matches!(
                            t,
                            "bool"
                                | "bool2"
                                | "bool3"
                                | "bool4"
                                | "bvec2"
                                | "bvec3"
                                | "bvec4"
                                | "float"
                                | "int"
                                | "uint"
                                | "vec2"
                                | "vec3"
                                | "vec4"
                                | "ivec2"
                                | "ivec3"
                                | "ivec4"
                                | "uvec2"
                                | "uvec3"
                                | "uvec4"
                                | "float2"
                                | "float3"
                                | "float4"
                                | "int2"
                                | "int3"
                                | "int4"
                                | "uint2"
                                | "uint3"
                                | "uint4"
                                | "mat2"
                                | "mat3"
                                | "mat4"
                                | "void" // Struct and typedef return types count too
                                         // (`S\nf() {…}`, `MyS f\n() {…}`): the known-type
                                         // registry carries struct names and typedef
                                         // aliases, mirroring the same-line header scan's
                                         // `struct_fields` admission.
                        ) || shadow_known_types.contains(t)
                    };
                    let is_ident_tok = |t: &str| {
                        !t.is_empty()
                            && t.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                            && t.chars()
                                .next()
                                .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
                    };
                    if toks.len() == 1 && is_ret_type(toks[0]) {
                        // Alias returns resolve like the same-line
                        // header scan above (raw spelling kept).
                        let resolved = resolve_type_alias(toks[0]);
                        pending_header_ret = Some((
                            is_bool_type_name(&resolved, &struct_fields),
                            conv_of_type(&resolved),
                            toks[0].to_string(),
                        ));
                        pending_header_name = false;
                    } else if toks.len() == 2 && is_ret_type(toks[0]) && is_ident_tok(toks[1]) {
                        let resolved = resolve_type_alias(toks[0]);
                        pending_header_ret = Some((
                            is_bool_type_name(&resolved, &struct_fields),
                            conv_of_type(&resolved),
                            toks[0].to_string(),
                        ));
                        pending_header_name = true;
                    }
                }
            }
        }
        let current_fn_is_bool = fn_stack.last().map(|&(_, b, _, _)| b);
        let current_fn_ret_conv = fn_stack.last().map(|&(_, _, c, _)| c).unwrap_or("float");
        let current_fn_ret_ty = fn_stack.last().map(|entry| entry.3.clone());
        let mut l = line.to_string();
        {
            // Unsized-array alias rewrite, mid-line aware (like the const
            // fix below): the alias may follow a `{`/`;`/`}` boundary or a
            // brace-less substatement header, and several aliases (or an
            // alias plus trailing statements) may share one line. Each
            // conversion emits the prefix on its own segment (a brace-less
            // header gets an empty-block body so it cannot capture the
            // following statement once the declaration is gone), the
            // `#define` on its own line, and the remainder is re-scanned —
            // trailing text after the first `;` is preserved, never
            // dropped or swallowed by the define.
            let mut pieces: Vec<String> = Vec::new();
            let mut rest = l.clone();
            loop {
                // The whole declarator list up to the first `;` is
                // captured and split per declarator: a grouped alias
                // (`float w[] = u_arr, v[] = u_arr2;`) converted only
                // when a single declarator stood alone — the old
                // pattern demanded `;` right after the first RHS
                // identifier and left grouped aliases unconverted.
                let Some(c) = unsized_alias_re.captures(&rest) else {
                    pieces.push(rest);
                    break;
                };
                let ty = c[2].to_string();
                let mut defines: Vec<(String, String)> = Vec::new();
                let mut kept: Vec<String> = Vec::new();
                for declarator in split_top_level(&c[3]) {
                    let declarator = declarator.trim();
                    if declarator.is_empty() {
                        continue;
                    }
                    match re!(r"^(\w+)\s*\[\s*\]\s*=\s*(\w+)$").captures(declarator) {
                        Some(m) => defines.push((m[1].to_string(), m[2].to_string())),
                        None => kept.push(declarator.to_string()),
                    }
                }
                if defines.is_empty() {
                    pieces.push(rest);
                    break;
                }
                let prefix = c[1].trim_end();
                if !prefix.trim().is_empty() {
                    // A prefix ending in `;`/`{`/`}` is a complete segment;
                    // anything else (a brace-less header ending in `)` or
                    // `else`/`do`) needs a body statement of its own.
                    if prefix.ends_with([';', '{', '}']) {
                        pieces.push(prefix.to_string());
                    } else {
                        pieces.push(format!("{prefix} {{}}"));
                    }
                }
                for (name, rhs) in &defines {
                    macro_converted.insert(name.clone());
                    // A second conversion of the same name (branch
                    // twins, repeated alias): `#undef` first so the
                    // new `#define` is not a redefinition.
                    if macro_defined_active.contains(name) {
                        pieces.push(format!("#undef {name}"));
                    }
                    macro_defined_active.insert(name.clone());
                    pieces.push(format!("#define {name} {rhs}"));
                }
                if !kept.is_empty() {
                    pieces.push(format!("{ty} {};", kept.join(", ")));
                }
                rest = c[4].to_string();
                if rest.trim().is_empty() {
                    break;
                }
            }
            l = pieces.join("\n");
        }
        if let Some(c) = re!(r"^(\s*#\s*define\s+\w+\s+(?:[-+]?(?:0[xX][0-9a-fA-F]+|(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][-+]?[0-9]+)?)[fFuU]*|\(+\s*(?:[-+]?(?:0[xX][0-9a-fA-F]+|(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][-+]?[0-9]+)?)[fFuU]*)\s*\)+))\s*;(.*)$")
            .captures(&l.clone())
        {
            // Any number of parenthesis layers (`(1e-4)`, `((1e-4))`)
            // lose the trailing `;` — but only when they balance.
            let value = &c[1];
            let balanced = value.matches('(').count() == value.matches(')').count();
            if balanced {
                l = format!("{}{}", &c[1], &c[2]);
            }
        }
        if main_variable {
            // Rename every `main` local, preserving only the entry-point
            // signature token itself. Skipping the whole line whenever it
            // merely contained `void main` missed locals on compact
            // one-liners (`void main() { vec2 main = …; … }`); renaming
            // everything on such a line would rename the entry point too.
            // Protected signature ranges in `l` coordinates: the
            // whole-body tokens for this line (split/comment signatures
            // from earlier lines included), plus a masked scan of `l`
            // itself (covers a line the alias pass above re-joined with
            // newlines, whose columns no longer match the body offsets).
            // Byte-preserving comment/string mask of `l` (offsets align
            // with `l`): the signature scan below and every brace count
            // in this block (struct-body spans, depth at a `main`, the
            // field-depth entry) read the mask, so a `{`/`}` inside a
            // comment or string on this line never moves a span/depth.
            let masked_l = {
                let mut in_block = false;
                l.split('\n')
                    .map(|piece| mask_comments_line_stateful(piece, &mut in_block))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let sig_ranges: Vec<std::ops::Range<usize>> = {
                let mut ranges: Vec<std::ops::Range<usize>> = void_main_tokens
                    .iter()
                    .filter(|&&(li, _, _)| li == line_idx)
                    .map(|&(_, s, e)| s..e)
                    .collect();
                for m in re!(r"\bvoid\s+main\b").find_iter(&masked_l) {
                    let off = m.as_str().rfind("main").unwrap_or(0);
                    let s = m.start() + off;
                    let range = s..s + 4;
                    if !ranges.contains(&range) {
                        ranges.push(range);
                    }
                }
                ranges
            };
            // Struct state at this line: cleared once the brace
            // depth fell below the field block, (re)armed by a
            // `struct … {` opener on an earlier line.
            while struct_field_depths.last().is_some_and(|&d| depth < d) {
                struct_field_depths.pop();
            }
            let in_struct_fields = struct_field_depths.iter().any(|&d| d == depth);
            // Struct-body spans on this line (`struct S { … }`): a field
            // `main` exemption applies only inside such a span (or the
            // multi-line field block). The old "struct opener anywhere
            // earlier on the line" test also exempted a local `main`
            // declared after the struct closed on the same line
            // (`struct S{float main;}; void main(){vec2 main=uv;}`).
            let struct_body_ranges: Vec<(usize, usize)> = {
                // Masked twin: a `struct`/brace inside a comment or
                // string never opens or closes a body span here.
                let bytes = masked_l.as_bytes();
                let mut ranges = Vec::new();
                for sm in re!(r"\bstruct\b").find_iter(&masked_l) {
                    let mut open = None;
                    for (off, &b) in bytes[sm.end()..].iter().enumerate() {
                        if b == b'{' {
                            open = Some(sm.end() + off);
                            break;
                        }
                        if b == b';' {
                            break;
                        }
                    }
                    let Some(open) = open else { continue };
                    let mut bd = 0i32;
                    let mut close = masked_l.len();
                    for (off, &b) in bytes[open..].iter().enumerate() {
                        match b {
                            b'{' => bd += 1,
                            b'}' => {
                                bd -= 1;
                                if bd == 0 {
                                    close = open + off;
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    ranges.push((open + 1, close));
                }
                ranges
            };
            let mut renamed = String::with_capacity(l.len() + 16);
            let mut last = 0usize;
            for m in re!(r"\bmain\b").find_iter(&l) {
                renamed.push_str(&l[last..m.start()]);
                // A member named `main` (`obj.main`) is not the local
                // variable: renaming it would corrupt the member access.
                let member_main = l[..m.start()].trim_end().ends_with('.');
                // A struct *field* named `main` (`struct S { float
                // main; };`, fields on the opener line or below it):
                // exempt the declaration like the accesses — renaming
                // only the declaration left `obj.main` dangling.
                let after_main = l[m.end()..].trim_start();
                let depth_at_main = depth + masked_l[..m.start()].matches('{').count() as i32
                    - masked_l[..m.start()].matches('}').count() as i32;
                let in_struct_body = struct_body_ranges
                    .iter()
                    .any(|&(a, b)| m.start() >= a && m.start() < b)
                    || (in_struct_fields && depth_at_main == depth);
                let struct_field_main =
                    matches!(after_main.chars().next(), Some(';' | '[' | '=' | ','))
                        && in_struct_body;
                if sig_ranges.iter().any(|r| m.range() == *r) || member_main || struct_field_main {
                    renamed.push_str("main");
                } else {
                    renamed.push_str("tp_main_var");
                }
                last = m.end();
            }
            // Push one entry per struct opener on this line, each at
            // the depth its own `{` opens (nested openers stack).
            for &(body_start, _close) in &struct_body_ranges {
                let open = body_start - 1;
                let entry = depth + masked_l[..open].matches('{').count() as i32
                    - masked_l[..open].matches('}').count() as i32
                    + 1;
                struct_field_depths.push(entry);
            }
            renamed.push_str(&l[last..]);
            l = renamed;
        }
        // The declarator list ends at the FIRST semicolon: the old
        // `;\s*(?://.*)?$` tail let `.+?` run to the *last* semicolon on a
        // multi-statement line, swallowing following statements into the
        // last declarator's RHS. Any trailing text after that first `;` is
        // kept verbatim (on its own line, so a converted `#define` cannot
        // swallow it) and reattached below.
        // A `const` may also sit mid-line after a `;`/`{`/`}` boundary
        // (`x = 1.0; const float k = u_x;`, `void main() { const float k = …; }`):
        // the line-start pattern misses those, so try the prefixed form too
        // (only when the anchored one misses, to keep its preference). The
        // prefix is emitted on its own line below so a converted `#define`
        // never lands mid-line.
        // Rescan per segment: a converted const emits prefix/decls/trailing
        // as separate segments, and the trailing segment may itself carry
        // another `const` (`const float a = u; const float b = v;`) that a
        // single-shot pass on the line would leave unconverted. Segments are
        // rescanned left-to-right with the brace depth each preceding
        // segment opened (`void main() { const …; const …; }` keeps the
        // second const local, not a global `#define`).
        // Segment-aware rescan: the alias pass above joins its pieces
        // with newlines (`#define …` on its own line), and the anchored
        // const regexes (`^…$`, `.` not matching `\n`) would never match
        // a multi-piece line as one segment — scan each piece instead.
        let mut const_segments: Vec<String> =
            l.split('\n').map(|piece| piece.to_string()).collect();
        let mut running_depth = depth;
        let mut seg_idx = 0usize;
        while seg_idx < const_segments.len() {
            let segment_text = const_segments[seg_idx].clone();
            // Run the const regexes on the comment-stripped segment:
            // a preceding same-line block comment (`/*c*/ const float
            // k = u;`) defeated the anchored patterns (and the
            // brace-depth accounting below reads the stripped form
            // too, so comment braces never counted).
            let stripped_segment = strip_comments(&segment_text);
            // Trailing unterminated `/*` opener (and its body) that the
            // strip above removed: reconstruction from the stripped
            // pieces would drop it, turning the following lines' comment
            // text into code. Preserve the original tail verbatim and
            // re-append it to the trailing piece below.
            let unterminated_comment_tail: String = {
                let bytes = segment_text.as_bytes();
                let (mut i, mut in_string, mut tail) = (0usize, false, String::new());
                while i < bytes.len() {
                    let b = bytes[i];
                    if in_string {
                        match b {
                            b'\\' => i += 2,
                            b'"' => {
                                in_string = false;
                                i += 1;
                            }
                            _ => i += 1,
                        }
                        continue;
                    }
                    match b {
                        b'"' => {
                            in_string = true;
                            i += 1;
                        }
                        b'/' if bytes.get(i + 1) == Some(&b'/') => break,
                        b'/' if bytes.get(i + 1) == Some(&b'*') => {
                            let mut j = i + 2;
                            let mut closed = false;
                            while j + 1 < bytes.len() {
                                if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                                    closed = true;
                                    break;
                                }
                                j += 1;
                            }
                            if closed {
                                i = j + 2;
                            } else {
                                tail = segment_text[i..].to_string();
                                break;
                            }
                        }
                        _ => i += 1,
                    }
                }
                tail
            };
            let const_parts: Option<(String, String, String, String, String)> = re!(
            r"^(\s*)(?:(?:static|highp|mediump|lowp)\s+)*const\s+(?:(?:static|highp|mediump|lowp)\s+)*(\w+)\s+([^;]+?)\s*;([^\n]*)$"
        )
        .captures(&stripped_segment)
        .map(|c| {
            (
                String::new(),
                c[1].to_string(),
                c[2].to_string(),
                c[3].to_string(),
                c[4].to_string(),
            )
        })
        .or_else(|| {
            // The prefix boundary may also be a brace-less substatement
            // header (`if (c) const …`, `else const …`, `else if (c)
            // const …`, `for (…) const …`, `while (…) const …`): the
            // header's closing `)` or the `else`/`do` keyword ends it,
            // not a `;`/`{`/`}`.
            re!(r"^((?:.*?[;{})]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{}]*?:|\s*default\s*:)(\s*))(?:(?:static|highp|mediump|lowp)\s+)*const\s+(?:(?:static|highp|mediump|lowp)\s+)*(\w+)\s+([^;]+?)\s*;([^\n]*)$")
                .captures(&stripped_segment)
                .map(|c| {
                    (
                        c[1].to_string(),
                        c[2].to_string(),
                        c[3].to_string(),
                        c[4].to_string(),
                        c[5].to_string(),
                    )
                })
        });
            let Some((prefix, indent, ty, declarators_src, trailing_src)) = const_parts else {
                // Depth on the comment-stripped segment: braces inside
                // `/* … */` spans are comment text, not structure.
                let seg_code = stripped_segment.as_str();
                running_depth +=
                    seg_code.matches('{').count() as i32 - seg_code.matches('}').count() as i32;
                seg_idx += 1;
                continue;
            };
            // Effective depth at the `const`: the running depth of the
            // preceding segments on this line plus a mid-segment prefix may
            // itself open a body (`void main() { const …`), making the
            // declaration local even though the physical line started at
            // depth 0.
            let const_depth = running_depth + prefix.matches('{').count() as i32
                - prefix.matches('}').count() as i32;
            // Grouped declarators (`const float a = u_x, b = 2.0;`) are split per
            // declarator: capturing the whole rest as one RHS turned `b`'s
            // initializer into part of `a`'s macro and dropped `b` entirely.
            let plain_eq = |s: &str| {
                s.char_indices().find_map(|(i, ch)| {
                    if ch != '=' {
                        return None;
                    }
                    let prev = s[..i].chars().next_back();
                    let next = s[i + 1..].chars().next();
                    if next == Some('=') || prev.is_some_and(|p| "=<>!+-*/%&|".contains(p)) {
                        None
                    } else {
                        Some(i)
                    }
                })
            };
            // Declarators keep their original order: a kept `const` group must not move
            // after converted siblings (and vice versa) — consecutive kept declarators
            // stay grouped, each converted declarator is emitted in place.
            let mut ordered: Vec<String> = Vec::new();
            let mut kept: Vec<String> = Vec::new();
            // Brace-aware declarator split: `split_top_level` ignores
            // `{}` depth, so an array brace initializer's commas split
            // one declarator into `w[3] = {u_x` / `1.0` / `2.0}`.
            let declarators: Vec<&str> = {
                let mut parts = Vec::new();
                let (mut depth, mut start) = (0i32, 0usize);
                for (i, ch) in declarators_src.char_indices() {
                    match ch {
                        '(' | '[' | '{' => depth += 1,
                        ')' | ']' | '}' => depth -= 1,
                        ',' if depth == 0 => {
                            parts.push(&declarators_src[start..i]);
                            start = i + 1;
                        }
                        _ => {}
                    }
                }
                parts.push(&declarators_src[start..]);
                parts
            };
            for declarator in declarators {
                let declarator = declarator.trim();
                if declarator.is_empty() {
                    continue;
                }
                let converted_decl = plain_eq(declarator).and_then(|eq| {
                    let (name, rhs) = (declarator[..eq].trim(), declarator[eq + 1..].trim());
                    // Array declarators (`w[3] = {…}`) convert too: the
                    // name parse accepts a plain identifier plus bracket
                    // suffixes instead of rejecting the whole declarator
                    // (which left `const float w[3] = {uniforms}` in place
                    // for naga to reject).
                    let base_name = name.split('[').next().unwrap_or("");
                    let array_suffix = &name[base_name.len()..];
                    let name_ok = !base_name.is_empty()
                        && base_name
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                        && (array_suffix.is_empty()
                            || (array_suffix.starts_with('[')
                                && array_suffix.ends_with(']')
                                && array_suffix.matches('[').count()
                                    == array_suffix.matches(']').count()
                                && array_suffix.split(['[', ']']).all(|seg| {
                                    seg.chars().all(|ch| {
                                        ch.is_ascii_alphanumeric()
                                            || ch == '_'
                                            || ch.is_whitespace()
                                            || "+-*/%()".contains(ch)
                                    })
                                })));
                    if !name_ok
                        || name.is_empty()
                        || is_constant_initializer(
                            rhs,
                            &uniforms,
                            &macro_converted,
                            &non_constant_idents,
                        )
                    {
                        return None;
                    }
                    // GLSL (and naga) only allow constant expressions here; HLSL does
                    // not mind. A global becomes a macro so every function sees the
                    // value; a local loses its `const`.
                    Some(if const_depth == 0 && array_suffix.is_empty() {
                        macro_converted.insert(base_name.to_string());
                        macro_converted.insert(name.to_string());
                        // A later global const of the same name reaching
                        // this conversion (branch twins): `#undef` the
                        // earlier macro first instead of redefining it.
                        let undef = if macro_defined_active.contains(name) {
                            format!("#undef {name}\n{indent}")
                        } else {
                            String::new()
                        };
                        macro_defined_active.insert(name.to_string());
                        format!("{undef}#define {name} ({rhs})")
                    } else {
                        // Array consts must not macroize as
                        // `#define w[3] ({…})`: the macro name carries
                        // the brackets, so every `w[i]` use expands the
                        // identifier `w` alone and breaks. Emit a plain
                        // (non-const) variable declaration instead,
                        // like the local case.
                        if const_depth == 0 {
                            macro_converted.insert(base_name.to_string());
                        }
                        format!("{indent}{ty} {name} = {rhs};")
                    })
                });
                match converted_decl {
                    Some(line) => {
                        if !kept.is_empty() {
                            ordered.push(format!(
                                "{indent}const {ty} {};",
                                std::mem::take(&mut kept).join(", ")
                            ));
                        }
                        ordered.push(line);
                    }
                    None => kept.push(declarator.to_string()),
                }
            }
            if ordered.is_empty() {
                // Every declarator is a kept constant: the segment stays
                // verbatim, but its trailing text may carry another `const`
                // (`const float a = 1.0; const float b = u_x;`). Split the
                // trailing piece into its own segment and land the rescan
                // on it instead of advancing past the kept const (which
                // silently skipped the trailing conversion).
                let trailing = trailing_src.trim();
                if !trailing.is_empty() && !kept.is_empty() {
                    let head = format!("{prefix}{indent}const {ty} {};", kept.join(", "));
                    let head_code = head.split("//").next().unwrap_or("");
                    running_depth += head_code.matches('{').count() as i32
                        - head_code.matches('}').count() as i32;
                    let trailing_piece = if unterminated_comment_tail.is_empty() {
                        trailing.to_string()
                    } else {
                        format!("{trailing} {}", unterminated_comment_tail)
                    };
                    const_segments.splice(seg_idx..=seg_idx, [head, trailing_piece]);
                    seg_idx += 1;
                    continue;
                }
                // Depth on the comment-stripped segment: braces inside
                // `/* … */` spans are comment text, not structure.
                let seg_code = stripped_segment.as_str();
                running_depth +=
                    seg_code.matches('{').count() as i32 - seg_code.matches('}').count() as i32;
                seg_idx += 1;
                continue;
            }
            if !kept.is_empty() {
                ordered.push(format!("{indent}const {ty} {};", kept.join(", ")));
            }
            // Prefix (mid-line case) and trailing text each get their own
            // segment; the per-segment passes below then see every piece
            // even when the first segment is a `#define`. The replacement is
            // rescanned in place (no advance): the trailing piece may carry
            // another `const` declaration, and the preceding pieces re-walk
            // only to accumulate their brace depth into `running_depth`.
            let mut replacement: Vec<String> = Vec::new();
            if !prefix.trim().is_empty() {
                replacement.push(prefix.trim_end().to_string());
            }
            replacement.extend(ordered);
            let trailing = trailing_src.trim();
            let trailing_piece = if unterminated_comment_tail.is_empty() {
                trailing.to_string()
            } else if trailing.is_empty() {
                unterminated_comment_tail.clone()
            } else {
                format!("{trailing} {unterminated_comment_tail}")
            };
            if !trailing_piece.is_empty() {
                replacement.push(trailing_piece);
            }
            const_segments.splice(seg_idx..=seg_idx, replacement);
        }
        l = const_segments.join("\n");
        // The `const`reewrite above joins its pieces with newlines; the
        // anchored passes below (`^…` regexes, the `#` gate) would only see
        // the first segment and skip trailing text after a converted
        // `#define`. Run them per segment instead.
        l = l
            .split('\n')
            .map(|segment| {
                let mut l = segment.to_string();
        l = comparison_arithmetic(&l);
        if !bools.is_empty() {
            // Whole-RHS bare bool operands convert for every assignment form:
            // compound (`bar /= flag`, `bar *= (flag)`) and plain
            // (`x = flag;`, `float x = flag;` — the match starts at the
            // declarator name, so the declared type stays in the prefix).
            // A plain assignment to a *bool* target keeps the bool form: the
            // LHS base is then a declared bool (`bool b = flag;`, `b = flag;`
            // with `b` in `bools`). Grouping parens around the operand are
            // preserved (`(flag)` -> `(float(flag))`) when balanced.
            // Target-typed: an `int`/`uint` target takes `int(flag)` /
            // `uint(flag)` (a `float(flag)` store is rejected by naga), a
            // float/vector target takes `float(flag)`. The declared type is
            // captured when the match is a declaration (`int x = flag;`), and
            // otherwise looked up from the declaration scan (`x = flag;`
            // with `x` declared `int` earlier).
            l = re!(r"((?:(vec[234]|float[234]?|ivec[234]|uvec[234]|int[234]?|uint[234]?)\s+)?(?:\w+(?:\s*\.\s*\w+|\s*\[[^\]]*\])*)\s*(?:\*=|\+=|-=|/=|=)\s*)(\(*\s*)(\w+)(\s*\)*\s*;)")
                .replace_all(&l, |c: &regex::Captures| {
                    if !bools.contains(&c[4]) {
                        return c[0].to_string();
                    }
                    let opens = c[3].matches('(').count();
                    let closes = c[5].matches(')').count();
                    if opens != closes {
                        return c[0].to_string();
                    }
                    let head = &c[1];
                    let compound = ["*=", "+=", "-=", "/="].iter().any(|op| head.contains(op));
                    let lhs_full = head.trim_end_matches(['=', '*', '+', '-', '/']).trim_end_matches('=').trim();
                    let lhs = match c.get(2) {
                        Some(ty) => lhs_full
                            .strip_prefix(ty.as_str())
                            .unwrap_or(lhs_full)
                            .trim_start(),
                        None => lhs_full,
                    };
                    let base: String = lhs
                        .chars()
                        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                        .collect();
                    // Member-access targets type by their struct field,
                    // never by the base name alone; an unknown field is
                    // left unconverted rather than guessed (`s.valid =
                    // flag` on a bool field must not become `float(flag)`).
                    let member_fam = match resolve_member_target_conv(
                        lhs,
                        &struct_fields,
                        &struct_var_types,
                    ) {
                        Some(Some("bool")) | Some(None) => return c[0].to_string(),
                        Some(Some(fam)) => Some(fam),
                        None => None,
                    };
                    if !compound {
                        // Plain `=`: `==` must never read as this assignment.
                        if c[3].trim_start().starts_with('=') || head.trim_end().ends_with('=') && head.matches('=').count() > 1 && !head.contains(['*', '+', '-', '/']) {
                            // `head` ends at the matched `=`; a second `=`
                            // before it means the operator was `==`.
                            let before_op = head.trim_end_matches('=').trim_end();
                            if before_op.ends_with('=') {
                                return c[0].to_string();
                            }
                        }
                        if bools.contains(&base) {
                            return c[0].to_string();
                        }
                    }
                    let conv = if let Some(fam) = member_fam {
                        fam
                    } else {
                        match c
                        .get(2)
                        .map(|m| m.as_str())
                        .or_else(|| decl_types.get(&base).copied())
                    {
                        Some(t)
                            if t == "int"
                                || t.starts_with("ivec")
                                || t.starts_with("int") =>
                        {
                            "int"
                        }
                        Some(t)
                            if t == "uint"
                                || t.starts_with("uvec")
                                || t.starts_with("uint") =>
                        {
                            "uint"
                        }
                        _ => "float",
                    }
                    };
                    format!("{}{}{conv}({}){}", &c[1], &c[3], &c[4], &c[5])
                })
                .into_owned();
        }
        if let Some(c) =
            re!(r"^((?:.*?[;{}])?\s*)(\w+(?:\.\w+|\[(?:[^\[\]]|\[(?:[^\[\]]|\[[^\[\]]*\])*\])*\])*)\s*(\*=|\+=|-=|/=)\s*(.+?)\s*;(.*)$")
                .captures(&l.clone())
        {
            // `bar *= a > 0.0 && b < 1.0;` multiplies by a bool in HLSL. Only the
            // comparison subexpression is wrapped: wrapping the whole RHS turns a vec2
            // ternary/arithmetic RHS into `float(vec2)`, which collapses the value.
            if re!(r"<|>|==|!=|&&|\|\||\?").is_match(&c[4]) {
                let wrapped = wrap_compound_rhs(&c[4], &bools, "float");
                if wrapped != c[4].trim() {
                    l = format!("{}{} {} {};", &c[1], &c[2], &c[3], wrapped);
                    if !c[5].trim().is_empty() {
                        l.push_str(&c[5]);
                    }
                }
            }
        }
        if !l.trim_start().starts_with('#') {
            let fn_headers = fn_header_types(
                &l,
                pending_ret_at_line_start.clone(),
                &struct_fields,
                &shadow_known_types,
                &type_aliases,
            );
            l = bool_rvalue_conversion_typed(
                &l,
                &bools,
                &decl_types,
                current_fn_is_bool.unwrap_or(false),
                current_fn_ret_conv,
                &fn_headers,
                current_fn_ret_ty.as_deref(),
                &struct_fields,
                &struct_var_types,
                &type_aliases);
            l = negate_non_bool_typed(
                &l,
                &bools,
                current_fn_is_bool,
                current_fn_ret_conv,
                &fn_headers,
                &decl_types,
                &struct_fields,
                &struct_var_types,
                &type_aliases);
            l = ternary_condition_bool(&l, &bools);
            l = for_loop_int_bounds_typed(&l, &decl_types, &type_aliases);
            l = convert_vector_statement_typed(
                &l,
                &widths,
                &elem_widths,
                &nested_widths,
                &struct_field_dims,
                &decl_types,
                &struct_fields,
                &struct_var_types,
                &type_aliases,
            );
        }
                l
            })
            .collect::<Vec<_>>()
            .join("\n");

        // Block-comment state at this line's start, for the shadow
        // scan below: it must resume mid-comment exactly where the
        // previous finished line left off (its own per-call state
        // reset read commented declarations as live code).
        let undef_start_in_block = depth_in_block_comment;
        let code = strip_comments_line_stateful(&l, &mut depth_in_block_comment);
        depth += code.matches('{').count() as i32 - code.matches('}').count() as i32;
        while fn_stack
            .last()
            .is_some_and(|&(entry, _, _, _)| depth <= entry)
        {
            fn_stack.pop();
        }
        // First shadowing declaration of a macro-converted name gets
        // an `#undef` before it: the declaration's name token would
        // otherwise expand through the macro (`float k = …` under
        // `#define k (u_x)`). Runs on the finished line so same-line
        // conversions (define piece before a trailing shadow piece)
        // see the macro in output order.
        let mut undef_in_block = undef_start_in_block;
        l = undef_shadowed_macros(
            &l,
            &mut macro_defined_active,
            &shadow_known_types,
            &mut undef_in_block,
            &mut shadow_braces,
        );
        out_lines.push(l);
    }

    prune_unused_blend_helpers(&mut out_lines);
    let mut out = out_lines.join("\n");
    out.push('\n');
    out
}

/// Drops the single-line `Blend*` helper functions of the bundled `common_blending.h` that the
/// shader never calls (directly or through other helpers), so including the header does not
/// bloat every translated module with ~130 overloads.
fn prune_unused_blend_helpers(lines: &mut Vec<String>) {
    let def = re!(r"^\s*(?:float|vec[234])\s+(Blend\w+)\s*\(.*\)\s*\{.*\}\s*$");
    if !lines.iter().any(|l| l.starts_with("float BlendNormalf(")) {
        return;
    }
    loop {
        let defined: HashSet<String> = lines
            .iter()
            .filter_map(|l| def.captures(l).map(|c| c[1].to_string()))
            .collect();
        let mut used: HashSet<String> = HashSet::new();
        for l in lines.iter() {
            let body = match def.captures(l) {
                // A helper's own name does not count as a use.
                Some(c) => l.replacen(&c[1], "", 1),
                None => l.clone(),
            };
            for m in re!(r"\bBlend\w+").find_iter(&body) {
                used.insert(m.as_str().to_string());
            }
        }
        let before = lines.len();
        lines.retain(|l| match def.captures(l) {
            Some(c) => used.contains(&c[1]) || !defined.contains(&c[1]),
            None => true,
        });
        if lines.len() == before {
            break;
        }
    }
}

fn type_width(ty: &str) -> usize {
    // Matrix spellings (`mat4`, `imat3x2`, HLSL `float3x3`) have no
    // vector width: the trailing digit is a dimension, and recording
    // e.g. `float3x3` as width 3 made the target conversion splat/
    // swizzle it like a vec3. Matrix types are treated specially by
    // returning the no-width marker (0), exactly like `matN` below.
    let is_matrix = ["mat", "imat", "umat", "bmat"]
        .iter()
        .filter_map(|p| ty.strip_prefix(p))
        .any(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()))
        || ["float", "int", "uint", "bool"].iter().any(|p| {
            ty.strip_prefix(p).is_some_and(|rest| {
                let b = rest.as_bytes();
                b.len() == 3
                    && b[0].is_ascii_digit()
                    && (1..=4).contains(&(b[0] - b'0'))
                    && b[1] == b'x'
                    && b[2].is_ascii_digit()
                    && (1..=4).contains(&(b[2] - b'0'))
            })
        });
    if is_matrix {
        return 0;
    }
    match ty {
        "float" | "int" | "uint" | "bool" => 1,
        t if t.ends_with(|c: char| c.is_ascii_digit()) => t[t.len() - 1..].parse().unwrap_or(0),
        _ => 0,
    }
}

/// Width an INDEXED operand of a `ty` declarator carries: a vector's
/// width, or a matrix's ROW count (one column of `m[i]` is a
/// `vec{rows}` — `mat4 m` indexes to a vec4 column). Matrix types
/// record 0 in [`type_width`] (no vector width for the bare matrix),
/// which made indexed matrix operands read width 0 in the truncation
/// scans and never truncate (`float x = m[i];` stayed a vec4 store).
fn decl_indexed_width(ty: &str) -> usize {
    crate::shader_preprocessor::parse_matrix_dims(ty)
        .map(|(_, rows)| rows)
        .unwrap_or_else(|| type_width(ty))
}

/// Whether `ty` is a matrix type spelling (`matCxR`/`imatCxR`/… squares
/// included, and the HLSL `floatCxR`/`intCxR`/`uintCxR`/`boolCxR` forms).
/// `parse_matrix_dims` alone also reads plain vectors (`float3` -> (3, 3)),
/// so matrix-ness needs the explicit matrix prefix / `x` separator.
fn is_matrix_spelling(ty: &str) -> bool {
    for prefix in ["mat", "imat", "umat", "bmat"] {
        if ty.starts_with(prefix) {
            return true;
        }
    }
    for prefix in ["float", "int", "uint", "bool"] {
        if let Some(rest) = ty.strip_prefix(prefix) {
            if rest.contains('x') {
                return true;
            }
        }
    }
    false
}

/// Width one index into a `ty` declarator carries: a plain vector's
/// component is a scalar (1), an array element keeps the element type
/// width, and a matrix column is `vec{rows}` — while an array OF
/// matrices indexes to a whole matrix (0 = no vector width, never
/// truncate). `is_array` is the declarator's own bracket, not the type's.
fn indexed_elem_width(ty: &str, is_array: bool) -> usize {
    if is_matrix_spelling(ty) {
        if is_array {
            0
        } else {
            crate::shader_preprocessor::parse_matrix_dims(ty)
                .map(|(_, rows)| rows)
                .unwrap_or(1)
        }
    } else if is_array {
        decl_indexed_width(ty)
    } else {
        1
    }
}

/// Number of top-level `[…]` groups in a declarator fragment
/// (`a[2][3]` -> 2, `a[b[0]]` -> 1): the array nesting depth a
/// declaration carries, used for second-index widths.
fn top_level_bracket_groups(s: &str) -> usize {
    let mut groups = 0usize;
    let mut depth = 0i32;
    for b in s.bytes() {
        match b {
            b'[' => {
                if depth == 0 {
                    groups += 1;
                }
                depth += 1;
            }
            b']' => depth = (depth - 1).max(0),
            _ => {}
        }
    }
    groups
}

/// Width after `indices` indexes into a `ty` declarator with `nest`
/// array dimensions: indexes inside the array dims land on the
/// element type at `indices == nest` (0 = subarray/matrix, no vector
/// width); indexes past the dims walk the element type (matrix ->
/// column rows -> scalar, vector -> scalar).
fn width_after_indices(ty: &str, nest: usize, indices: usize) -> usize {
    if indices == 0 {
        return if is_matrix_spelling(ty) {
            0
        } else {
            type_width(ty)
        };
    }
    if indices <= nest {
        return if indices == nest && !is_matrix_spelling(ty) {
            type_width(ty)
        } else {
            0
        };
    }
    let rem = indices - nest;
    if is_matrix_spelling(ty) {
        if rem == 1 {
            crate::shader_preprocessor::parse_matrix_dims(ty)
                .map(|(_, rows)| rows)
                .unwrap_or(1)
        } else {
            1
        }
    } else {
        1
    }
}

/// Width after `indices` indexes into a BARE variable, from the
/// recorded `(widths, elem_widths, nested_widths)` triple — the
/// maps-only counterpart of [`width_after_indices`] for declarators
/// whose type spelling/nesting is not threaded to the call site.
/// Depths 0–2 read the maps directly (element / second-index widths).
/// Deeper depths follow the same walk `width_after_indices` performs
/// on a `(type, nest)` pair: with a recorded nested width of 0 and an
/// element width equal to the base width (a ≥3-deep non-matrix array,
/// or a ≥2-deep matrix array), the third index lands on the element/
/// column width and deeper indexes land on a scalar; every other
/// shape is already at a scalar by the third index. (A ≥4-deep
/// subarray at index 3 is indistinguishable in the triple from a
/// 3-deep element — the recorded maps carry no deeper nesting.)
fn bare_width_after_indices(
    base: &str,
    indices: usize,
    widths: &HashMap<String, usize>,
    elem_widths: &HashMap<String, usize>,
    nested_widths: &HashMap<String, usize>,
) -> Option<usize> {
    match indices {
        0 => widths.get(base).copied(),
        1 => elem_widths
            .get(base)
            .copied()
            .or_else(|| widths.get(base).copied()),
        2 => nested_widths.get(base).copied().or(Some(1)),
        _ => {
            let w = widths.get(base).copied()?;
            let e = elem_widths.get(base).copied();
            let n = nested_widths.get(base).copied();
            if n == Some(0) && (e == Some(w) || e == Some(0)) && w > 0 {
                if indices == 3 {
                    Some(w)
                } else {
                    Some(1)
                }
            } else {
                Some(1)
            }
        }
    }
}

/// Whether `ty` is a known builtin scalar/vector/matrix type token,
/// including the non-square matrix spellings (`mat2x4`, `float3x2`,
/// `int2x2`, …) the explicit lists in the width scans missed.
fn is_known_type_token(ty: &str) -> bool {
    crate::shader_preprocessor::parse_matrix_dims(ty).is_some()
        || matches!(
            ty,
            "float"
                | "int"
                | "uint"
                | "bool"
                | "void"
                | "vec2"
                | "vec3"
                | "vec4"
                | "ivec2"
                | "ivec3"
                | "ivec4"
                | "uvec2"
                | "uvec3"
                | "uvec4"
                | "bvec2"
                | "bvec3"
                | "bvec4"
                | "bool2"
                | "bool3"
                | "bool4"
                | "float2"
                | "float3"
                | "float4"
                | "int2"
                | "int3"
                | "int4"
                | "uint2"
                | "uint3"
                | "uint4"
        )
}

/// Width of every vector variable declared in the shader; names declared with two different
/// widths (shadowing) are left out.
fn vector_widths(body: &str) -> HashMap<String, usize> {
    vector_and_indexed_widths(body).0
}

/// [`vector_widths`] plus the per-name width ONE index into the declared
/// variable carries (see [`indexed_elem_width`]): plain vectors index to a
/// scalar, arrays to their element width, matrices to a column. The
/// truncation passes need both maps — `widths` alone cannot tell a plain
/// `vec4 v` (`v[i]` is a float) from a `vec4 arr[4]` (`arr[i]` is a vec4).
fn vector_and_indexed_widths(
    body: &str,
) -> (
    HashMap<String, usize>,
    HashMap<String, usize>,
    HashMap<String, usize>,
) {
    vector_and_indexed_widths_with_aliases(body, &HashMap::new())
}

/// [`vector_and_indexed_widths`] with typedef-alias resolution: a
/// declarator through an alias (`typedef vec2 v2; v2 d;`, `typedef
/// mat3 m3; m3 a[2];`) records the width of its canonical type —
/// the alias spelling alone matched no builtin type token in any
/// sub-scan and the variable stayed widthless (no truncation /
/// splat typing at its uses).
fn vector_and_indexed_widths_with_aliases(
    body: &str,
    aliases: &HashMap<String, String>,
) -> (
    HashMap<String, usize>,
    HashMap<String, usize>,
    HashMap<String, usize>,
) {
    // Every scan in this fn runs on the comment-stripped body: a
    // commented declaration (`// vec2 v;` cancelling a real `vec4 v;`
    // as an ambiguous width, a `/* … */` parameter list) is not code.
    let stripped_body = strip_comments(body);
    // Struct-body spans (`struct S { … }` fields) in the stripped body:
    // field declarations are not variable declarations, so every scan
    // below excludes them — a field `float v;` otherwise recorded a
    // width that conflict-cancelled a real `vec4 v;` variable
    // (mirroring the `decl_types` exclusion in `fixup_hlsl_source`).
    let struct_body_ranges: Vec<(usize, usize)> = {
        let mut ranges = Vec::new();
        for c in re!(r"\bstruct\s+(?:(\w+)\s*)?\{").captures_iter(&stripped_body) {
            let open = c.get(0).map(|m| m.end()).unwrap_or(0).saturating_sub(1);
            let mut depth = 0i32;
            let mut close = None;
            for (i, ch) in stripped_body[open..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(open + i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(close) = close {
                ranges.push((open + 1, close));
            }
        }
        ranges
    };
    let in_struct_body = |pos: usize| struct_body_ranges.iter().any(|&(a, b)| pos >= a && pos < b);
    // Typedef aliases whose canonical type is a known builtin type
    // join the type alternation (sorted for a stable pattern);
    // dynamically compiled (the cached `re!` would freeze the
    // first caller's alias set).
    let alias_pipe = {
        let mut names: Vec<&String> = aliases
            .keys()
            .filter(|a| is_known_type_token(&resolve_typedef_alias(a, aliases)))
            .collect();
        names.sort();
        names.iter().map(|n| format!("|{n}")).collect::<String>()
    };
    let decl = Regex::new(&format!(
        r"(?m)^\s*(?:(?:layout\s*\([^)]*\)\s*)?(?:varying|uniform|in|out|attribute|const|static|flat|smooth|centroid|noperspective|sample)\s+|layout\s*\([^)]*\)\s+)*(?:(?:highp|mediump|lowp|flat|smooth|centroid|noperspective|sample)\s+)?(vec[234]|[ibu]vec[234]|float[234]?(?:x[234])?|int[234]?(?:x[234])?|uint[234]?(?:x[234])?|bool[234]?(?:x[234])?|[ibu]?mat[234](?:x[234])?{alias_pipe})\s+(\w+)\s*[;=,]"
    ))
    .expect("valid regex");
    let mut widths: HashMap<String, Option<usize>> = HashMap::new();
    let mut elem_widths: HashMap<String, Option<usize>> = HashMap::new();
    // Width after TWO indexes (2D arrays keep their element width,
    // arrays of matrices land on a column) — `elem_widths` alone
    // cannot tell `vec4 a[2][3]` from `vec4 a[3]` at the second index.
    let mut nested_widths: HashMap<String, Option<usize>> = HashMap::new();
    let record = |name: &str, width: usize, widths: &mut HashMap<String, Option<usize>>| {
        widths
            .entry(name.to_string())
            .and_modify(|w| {
                if *w != Some(width) {
                    *w = None;
                }
            })
            .or_insert(Some(width));
    };
    for c in decl.captures_iter(&stripped_body) {
        if c.get(2).is_some_and(|m| in_struct_body(m.start())) {
            continue;
        }
        // Scalars and matrices are recorded too so a shadowing declaration cancels the entry.
        // Every `*vecN`/`floatN` type takes its width from the trailing digit; the previous
        // match only recognised float vectors, leaving ivec/bvec/uvec at width 0.
        let ty_r = resolve_typedef_alias(&c[1], aliases);
        let width = decl_indexed_width(&ty_r);
        record(&c[2], width, &mut widths);
        let is_array = c[0].ends_with('[');
        record(&c[2], indexed_elem_width(&ty_r, is_array), &mut elem_widths);
        let nest = top_level_bracket_groups(
            &c[0][c
                .get(2)
                .map_or(0, |m| m.end() - c.get(0).map_or(0, |m0| m0.start()))..],
        );
        record(
            &c[2],
            width_after_indices(&ty_r, nest.max(usize::from(is_array)), 2),
            &mut nested_widths,
        );
    }
    // Grouped declarators (`vec2 a = x, b = y;`): record every name, not just the first.
    let grouped = Regex::new(&format!(
        r"(?m)^\s*(?:(?:layout\s*\([^)]*\)\s*)?(?:varying|uniform|in|out|attribute|const|static|flat|smooth|centroid|noperspective|sample)\s+|layout\s*\([^)]*\)\s+)*(?:(?:highp|mediump|lowp|flat|smooth|centroid|noperspective|sample)\s+)?(vec[234]|[ibu]vec[234]|float[234]?(?:x[234])?|int[234]?(?:x[234])?|uint[234]?(?:x[234])?|bool[234]?(?:x[234])?|[ibu]?mat[234](?:x[234])?{alias_pipe})\s+(.+?);\s*(?://.*)?$"
    ))
    .expect("valid regex");
    for c in grouped.captures_iter(&stripped_body) {
        if c.get(2).is_some_and(|m| in_struct_body(m.start()))
            || c.get(1).is_some_and(|m| in_struct_body(m.start()))
        {
            continue;
        }
        let ty_r = resolve_typedef_alias(&c[1], aliases);
        let width = decl_indexed_width(&ty_r);
        for declarator in split_top_level(&c[2]) {
            let declarator = declarator.trim();
            // A `(` before any `=`/`[` is a function declarator, not a variable.
            let cut = declarator.find(['=', '[', '(']).unwrap_or(declarator.len());
            if declarator[..cut].contains('(') {
                continue;
            }
            if let Some(name) = declarator[..cut].split_whitespace().next() {
                if name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    && !name.is_empty()
                {
                    record(name, width, &mut widths);
                    let decl_head = declarator.split('=').next().unwrap_or(declarator);
                    let is_array = decl_head.contains('[');
                    record(name, indexed_elem_width(&ty_r, is_array), &mut elem_widths);
                    record(
                        name,
                        width_after_indices(&ty_r, top_level_bracket_groups(decl_head), 2),
                        &mut nested_widths,
                    );
                }
            }
        }
    }
    // Mid-line declarations (`{ vec3 a = …; }`, `if (c) { vec2 b; }`,
    // `x = 1.0; vec4 d;`): the anchored regexes above only see line-start
    // declarations. Scan statement segments (split at `;`/`{`/`}`) the same
    // way, recording every declarator; a `(` before any `=`/`[` marks a
    // function declarator/header segment, not a variable.
    // Whole-body scan (joined, like the `decl_types` scan in
    // `fixup_hlsl_source`): a grouped declaration split across lines
    // (`vec2 a,\n b = …;`) is one declarator list — per-line scanning
    // recorded `a` and silently dropped `b`.
    let joined_body: String = strip_comments(body);
    for line in [&joined_body] {
        let code = line.as_str();
        let mut seg_start = 0usize;
        for segment in code.split([';', '{', '}']) {
            let cur_seg_start = seg_start;
            seg_start += segment.len() + 1;
            // `case …:`/`default:` labels (and brace-less headers) are
            // statement boundaries: strip them so a declaration after a
            // same-line label (`case 1: vec2 d = w;`) records its width.
            let mut rest = strip_braceless_prefix(segment).trim();
            loop {
                // Re-strip at each round: a `case …:`/`default:` label
                // (or brace-less header) revealed after a qualifier was
                // stripped (`const`/`else` before it) must not hide the
                // declaration after it either.
                rest = strip_braceless_prefix(rest).trim();
                // Brace-less substatement prefixes: `else vec3 b;`,
                // `if (c) vec2 a = …;`, `else if (c) …`, `for (…) vec4 d;`.
                // Strip the keyword (and its parenthesised header) so the
                // declaration after it is seen at its real type.
                let mut stripped_control = false;
                if let Some(after) = rest.strip_prefix("else") {
                    if after.is_empty() || after.starts_with(char::is_whitespace) {
                        rest = after.trim_start();
                        stripped_control = true;
                    }
                }
                if !stripped_control {
                    for kw in ["if", "for", "while", "switch"] {
                        let Some(after) = rest.strip_prefix(kw) else {
                            continue;
                        };
                        let Some(first) = after.chars().next() else {
                            continue;
                        };
                        if first != '(' && !first.is_whitespace() {
                            continue;
                        }
                        let after = after.trim_start();
                        if let Some(close) = after
                            .strip_prefix('(')
                            .map(|_| matching_close_paren(after, 0))
                            .flatten()
                        {
                            rest = after[close + 1..].trim_start();
                            stripped_control = true;
                        }
                        break;
                    }
                }
                if stripped_control {
                    continue;
                }
                // `layout(…)` prefixes between qualifiers are skipped
                // so the type token below is the real type.
                if let Some(after) = skip_layout_prefix(rest) {
                    rest = after.trim_start();
                    continue;
                }
                let Some(first) = rest.split_whitespace().next() else {
                    break;
                };
                if first == "do" {
                    rest = rest[first.len()..].trim_start();
                    continue;
                }
                if matches!(
                    first,
                    "varying"
                        | "uniform"
                        | "in"
                        | "out"
                        | "attribute"
                        | "const"
                        | "static"
                        | "highp"
                        | "mediump"
                        | "lowp"
                        | "flat"
                        | "smooth"
                        | "centroid"
                        | "noperspective"
                        | "sample"
                ) {
                    rest = rest[first.len()..].trim_start();
                } else {
                    break;
                }
            }
            let mut parts = rest.splitn(2, char::is_whitespace);
            let (Some(ty), Some(declarators)) = (parts.next(), parts.next()) else {
                continue;
            };
            let ty_r = resolve_typedef_alias(ty, aliases);
            if !is_known_type_token(&ty_r) {
                continue;
            }
            // Struct fields (`struct S { vec4 v; }`) are not variables:
            // the segment's type token sits inside the struct body span.
            let ty_pos =
                cur_seg_start + (rest.as_ptr() as usize).saturating_sub(segment.as_ptr() as usize);
            if in_struct_body(ty_pos) {
                continue;
            }
            let width = decl_indexed_width(&ty_r);
            for declarator in split_top_level(declarators) {
                let cut = declarator.find(['=', '[', '(']).unwrap_or(declarator.len());
                if declarator[..cut].contains('(') || declarator[cut..].starts_with('(') {
                    continue;
                }
                if let Some(name) = declarator[..cut].trim().split_whitespace().next() {
                    if !name.is_empty()
                        && name
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    {
                        record(name, width, &mut widths);
                        let decl_head = declarator.split('=').next().unwrap_or(declarator);
                        let is_array = decl_head.contains('[');
                        record(name, indexed_elem_width(&ty_r, is_array), &mut elem_widths);
                        record(
                            name,
                            width_after_indices(&ty_r, top_level_bracket_groups(decl_head), 2),
                            &mut nested_widths,
                        );
                    }
                }
            }
        }
    }
    // Function parameters on one line (`float f(vec4 c, float s) { ... }`):
    // the anchored regexes above only see declarations at line start, so a
    // parameter's width was never recorded and a wider actual argument was
    // truncated against the wrong width. Scan every parenthesised list for
    // `<type> <name>` comma segments (grouped continuation names inherit the
    // previous segment's width); call arguments carry no type tokens, so
    // they are not mistaken for declarations.
    {
        let stripped_paren_matches = paren_match_table(&stripped_body);
        let bytes = stripped_body.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] != b'(' || in_struct_body(i) {
                i += 1;
                continue;
            }
            let Some(close) = stripped_paren_matches.get(i).copied().flatten() else {
                i += 1;
                continue;
            };
            let mut inherited: Option<usize> = None;
            let mut inherited_elem: Option<usize> = None;
            // Inherited type spelling for grouped continuators: their
            // element/nested widths derive from the TYPE plus their OWN
            // bracket nesting (`mat3 a, b[2]` vs `mat3 a[4], b`), not
            // from the first declarator's bracket shape.
            let mut inherited_ty: Option<String> = None;
            for segment in split_top_level(&stripped_body[i + 1..close]) {
                // Only the first `;` clause of a segment can declare (a
                // for-header's init); later clauses are cond/increment.
                let clause = segment.split(';').next().unwrap_or(segment).trim();
                if clause.is_empty() {
                    continue;
                }
                let mut rest = clause;
                loop {
                    if let Some(after) = skip_layout_prefix(rest) {
                        rest = after.trim_start();
                        continue;
                    }
                    let mut parts = rest.split_whitespace();
                    let Some(first) = parts.next() else { break };
                    if matches!(
                        first,
                        "in" | "out" | "inout" | "const" | "highp" | "mediump" | "lowp"
                    ) {
                        rest = rest[first.len()..].trim_start();
                        continue;
                    }
                    break;
                }
                let mut tokens = rest.split_whitespace();
                let Some(first) = tokens.next() else {
                    continue;
                };
                let clean_name = |raw: &str| -> String {
                    raw.split(['[', '=', '(', ','])
                        .next()
                        .unwrap_or("")
                        .trim_end_matches(',')
                        .to_string()
                };
                // Only known type names start a declaration segment:
                // `type_width` also returns > 0 for any digit-ending token
                // (`v_TexCoord2`, `g_Texture1`), which in a call-argument
                // list is a variable, not a type.
                let first_r = resolve_typedef_alias(first, aliases);
                let first_is_type = is_known_type_token(&first_r);
                let width = if first_is_type {
                    decl_indexed_width(&first_r)
                } else {
                    0
                };
                if first_is_type {
                    // Validate the segment is a declaration (a real name
                    // token follows the type) BEFORE inheriting its
                    // width: a spaced constructor (`vec3 (x)`) or a known
                    // ctor name in the name slot is a call, not a
                    // declarator — inheriting here recorded the next
                    // bare argument at this segment's type width, and a
                    // ctor name recorded at the decl width shadowed the
                    // ctor's own width. Such segments reset inheritance.
                    let valid_decl = tokens.next().is_some_and(|name_tok| {
                        let name = clean_name(name_tok);
                        !name_tok.trim_start().starts_with('(')
                            && !name.is_empty()
                            && name
                                .chars()
                                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                            && !is_known_type_token(&resolve_typedef_alias(&name, aliases))
                    });
                    if valid_decl {
                        inherited = Some(width);
                        inherited_ty = Some(first_r.clone());
                        // `tokens` was consumed by the probe above via a
                        // fresh iterator in the closure; re-derive the
                        // name from the segment instead of recording
                        // here (recorded below by name re-parse).
                        let name_tok = rest.split_whitespace().nth(1).unwrap_or("");
                        let name = clean_name(name_tok);
                        if !name.is_empty() {
                            record(&name, width, &mut widths);
                            // Spaced array declarator (`vec4 palette [4]`):
                            // the bracket sits in a LATER token than the
                            // name, and an initializer index (`= arr[0]`)
                            // is not an array declarator — count top-level
                            // bracket groups before the `=` of the clause.
                            let decl_head = clause.split('=').next().unwrap_or(clause);
                            let nest = top_level_bracket_groups(decl_head);
                            let elem = indexed_elem_width(&first_r, nest > 0);
                            inherited_elem = Some(elem);
                            record(&name, elem, &mut elem_widths);
                            record(
                                &name,
                                width_after_indices(&first_r, nest, 2),
                                &mut nested_widths,
                            );
                        }
                    } else {
                        inherited = None;
                        inherited_elem = None;
                        inherited_ty = None;
                    }
                } else if let Some(width) = inherited {
                    // Grouped continuation declarator (`vec3 a, b`): bare name
                    // at the inherited width. A segment containing a call
                    // before any `=`/`[` is an argument, not a declarator.
                    let cut = clause.find(['=', '[', '(']).unwrap_or(clause.len());
                    let name = clean_name(&clause[..cut]);
                    if !clause[..cut].contains('(')
                        && !name.is_empty()
                        && name
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    {
                        record(&name, width, &mut widths);
                        // Array-ness from the declarator head only: an
                        // initializer index (`b = arr[0]`) must not mark
                        // the continuator an array.
                        let nest =
                            top_level_bracket_groups(clause.split('=').next().unwrap_or(clause));
                        // Element/second-index widths from the inherited
                        // TYPE with this continuator's OWN nesting (the
                        // same formulas the first declarator uses): the
                        // previous shape inherited the first declarator's
                        // elem width, so `mat3 a[4], b` recorded `b[i]` as
                        // a whole matrix (0) instead of a column, and
                        // `vec4 a[4], b` recorded `b[i]` as vec4 instead
                        // of a scalar component; matrix continuators
                        // landed on scalar at the second index instead of
                        // a column (`mat3 a, b[2]` → vec3).
                        let (elem, nested) = match inherited_ty.as_deref() {
                            Some(ty) => (
                                indexed_elem_width(ty, nest > 0),
                                width_after_indices(ty, nest, 2),
                            ),
                            None => (
                                if nest > 0 && inherited_elem != Some(0) {
                                    width
                                } else {
                                    inherited_elem.unwrap_or(1)
                                },
                                if nest >= 2 { width } else { 1 },
                            ),
                        };
                        record(&name, elem, &mut elem_widths);
                        record(&name, nested, &mut nested_widths);
                    }
                }
            }
            i += 1;
        }
    }
    (
        widths
            .into_iter()
            .filter_map(|(name, w)| w.map(|w| (name, w)))
            .collect(),
        elem_widths
            .into_iter()
            .filter_map(|(name, w)| w.map(|w| (name, w)))
            .collect(),
        nested_widths
            .into_iter()
            .filter_map(|(name, w)| w.map(|w| (name, w)))
            .collect(),
    )
}

/// Every name declared by `uniform` lines (grouped declarators included).
fn uniform_names(body: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    for line in body.lines() {
        // Skip `layout(…)` prefixes: `layout(...) uniform float x;`
        // names a uniform like the bare spelling.
        let trimmed = skip_layout_prefix(line.trim())
            .unwrap_or_else(|| line.trim())
            .trim();
        let Some(rest) = trimmed
            .strip_prefix("uniform")
            .filter(|r| r.starts_with(char::is_whitespace))
            .map(str::trim_start)
        else {
            continue;
        };
        let decl = rest
            .split("//")
            .next()
            .unwrap_or(rest)
            .trim()
            .trim_end_matches(';');
        let Some((_, declarators)) = decl.split_once(char::is_whitespace) else {
            continue;
        };
        for declarator in split_top_level(declarators) {
            let name = declarator.split(['=', '[']).next().unwrap_or("").trim();
            if !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                names.insert(name.to_string());
            }
        }
    }
    // Multiple declarations per line (`uniform float a; uniform float b;`,
    // `void main() { uniform … }` is not legal but a mid-line second
    // declaration after another statement is): the per-line scan above only
    // sees a `uniform` at the trimmed line start, so a const initializer
    // referencing the second name read as constant. Scan statement segments
    // over the joined body too.
    let joined: String = strip_comments(body);
    for segment in joined.split([';', '{', '}']) {
        let mut rest = strip_braceless_prefix(segment).trim();
        loop {
            if let Some(after) = skip_layout_prefix(rest) {
                rest = after.trim_start();
                continue;
            }
            let first = rest.split_whitespace().next().unwrap_or("");
            if matches!(first, "highp" | "mediump" | "lowp") && rest.len() > first.len() {
                rest = rest[first.len()..].trim_start();
            } else {
                break;
            }
        }
        let Some(after) = rest
            .strip_prefix("uniform")
            .filter(|r| r.starts_with(char::is_whitespace))
        else {
            continue;
        };
        let mut after = after.trim_start();
        loop {
            if let Some(after_layout) = skip_layout_prefix(after) {
                after = after_layout.trim_start();
                continue;
            }
            let first = after.split_whitespace().next().unwrap_or("");
            if matches!(first, "highp" | "mediump" | "lowp") && after.len() > first.len() {
                after = after[first.len()..].trim_start();
            } else {
                break;
            }
        }
        let Some((_, declarators)) = after.split_once(char::is_whitespace) else {
            continue;
        };
        for declarator in split_top_level(declarators) {
            let name = declarator.split(['=', '[']).next().unwrap_or("").trim();
            if !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                names.insert(name.to_string());
            }
        }
    }
    names
}

/// Strips whole-expression grouping parens.
fn strip_whole_parens(s: &str) -> &str {
    let mut t = s.trim();
    while t.starts_with('(') && matching_close_paren(t, 0).is_some_and(|c| c == t.len() - 1) {
        t = t[1..t.len() - 1].trim();
    }
    t
}

/// `(then, else)` branches of a top-level ternary, else `None`.
fn split_top_level_ternary(s: &str) -> Option<(&str, &str)> {
    let b = s.as_bytes();
    let (mut depth, mut nested, mut q) = (0i32, 0i32, None);
    for (i, &ch) in b.iter().enumerate() {
        match ch {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'?' if depth <= 0 => {
                q = Some(i);
                break;
            }
            _ => {}
        }
    }
    let q = q?;
    for (i, &ch) in b.iter().enumerate().skip(q + 1) {
        match ch {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'?' if depth <= 0 => nested += 1,
            b':' if depth <= 0 => {
                if nested == 0 {
                    return Some((&s[q + 1..i], &s[i + 1..]));
                }
                nested -= 1;
            }
            _ => {}
        }
    }
    None
}

/// Byte index of the `]` matching the `[` at `open` in `s` (balanced
/// bracket scan): a nested index (`strength[idx[0]]`) closes at its
/// OUTER `]`, not the first `]` the inner index ends at.
fn matching_close_bracket(s: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, &b) in s.as_bytes().iter().enumerate().skip(open) {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Base identifier of a bare member/index chain (`v.x`, `arr[i]`,
/// `s.field.y`) spanning the whole expression, else `None`.
fn bare_chain_base(s: &str) -> Option<&str> {
    let t = s.trim();
    let mut chars = t.char_indices();
    let (_, first) = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let base_end = t
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(t.len());
    let base = &t[..base_end];
    let mut rest = &t[base_end..];
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Some(base);
        }
        if let Some(after) = rest.strip_prefix('.') {
            let id_len = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .map(char::len_utf8)
                .sum::<usize>();
            if id_len == 0 {
                return None;
            }
            rest = &after[id_len..];
        } else if let Some(after) = rest.strip_prefix('[') {
            // Balanced close: `strength[idx[0]]` ends at the outer
            // `]`, not the inner index's.
            match matching_close_bracket(rest, 0) {
                Some(at) => rest = &rest[at + 1..],
                None => return None,
            }
            let _ = after;
        } else {
            return None;
        }
    }
}

/// Whether `s` is a whole-expression constructor call for `cast`
/// (`vec3(…)`, `bvec2(…)`), recognizing the HLSL spellings that normalize
/// to the cast (`float3(…)` for `vec3`, `bool3(…)` for `bvec3`,
/// `int3(…)` for `ivec3`, `uint3(…)` for `uvec3`) and a spaced
/// `vec3 (…)` form — an exact `{cast}(` prefix missed both.
fn whole_cast_ctor(s: &str, cast: &str) -> bool {
    let t = s.trim();
    let Some(width) = cast.chars().last().filter(|c| c.is_ascii_digit()) else {
        return false;
    };
    let family = &cast[..cast.len() - 1];
    let hlsl_family = match family {
        "vec" => "float",
        "bvec" => "bool",
        "ivec" => "int",
        "uvec" => "uint",
        _ => family,
    };
    let hlsl = format!("{hlsl_family}{width}");
    [cast, hlsl.as_str()].iter().any(|spelling| {
        t.strip_prefix(spelling)
            .is_some_and(|rest| rest.starts_with(|c: char| c == '(' || c.is_whitespace()))
            && call_spans_whole_expression(t)
    })
}

/// Effective component width of a bare chain over a variable declared
/// `decl` (`t` -> decl width, `t.xy` -> 2, `t[0]` -> 1): `None` when a
/// member access cannot be sized (a non-swizzle field on a builtin
/// base). Used to scope vector-return conversion by declared width: a
/// bare `vecN` var at exactly the return width stays verbatim, while a
/// scalar/indexed chain splats through the return cast instead.
fn bare_chain_decl_width(s: &str, decl: &str) -> Option<usize> {
    let mut width = decl
        .chars()
        .last()
        .and_then(|c| c.to_digit(10))
        .filter(|w| (1..=4).contains(w))
        .map(|w| w as usize)
        .unwrap_or(1);
    let t = s.trim();
    let base_end = t
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(t.len());
    if base_end == 0 {
        return None;
    }
    let mut rest = &t[base_end..];
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Some(width);
        }
        if let Some(after) = rest.strip_prefix('.') {
            let id_len = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .map(char::len_utf8)
                .sum::<usize>();
            if id_len == 0 {
                return None;
            }
            let member = &after[..id_len];
            if (1..=4).contains(&member.len()) && member.chars().all(|c| "xyzwrgba".contains(c)) {
                width = member.len();
            } else {
                return None;
            }
            rest = &after[id_len..];
        } else if rest.starts_with('[') {
            match matching_close_bracket(rest, 0) {
                Some(at) => {
                    width = 1;
                    rest = &rest[at + 1..];
                }
                None => return None,
            }
        } else {
            return None;
        }
    }
}

/// Whether `t` (already whole-paren-stripped) is exactly one negation
/// expression — a run of `!`s whose operand (a parenthesised group, a
/// call, or an identifier chain) spans the whole RHS. A mere `!` prefix
/// does not qualify: `bool b = !h * 2.0;` is numeric arithmetic over a
/// negated operand, not a bool rvalue, and keeping it verbatim left the
/// invalid `!bool(h) * 2.0` form for the negation pass to emit.
fn is_whole_negation_expr(t: &str) -> bool {
    let bytes = t.as_bytes();
    let mut i = 0usize;
    let mut negs = 0usize;
    while i < bytes.len() && bytes[i] == b'!' {
        if bytes.get(i + 1) == Some(&b'=') {
            return false; // `!=` is a comparison, not a negation run
        }
        negs += 1;
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
    }
    if negs == 0 || i >= bytes.len() {
        return false;
    }
    // Operand primary: a balanced paren group or an identifier, then any
    // member/index/call postfix chain must reach the end of the RHS.
    if bytes[i] == b'(' {
        let Some(close) = matching_close_paren(t, i) else {
            return false;
        };
        i = close + 1;
    } else if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
    } else {
        return false;
    }
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return true;
        }
        match bytes[i] {
            b'.' => {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i >= bytes.len() || !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                    return false;
                }
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
            }
            b'[' => {
                let mut depth = 0i32;
                let mut closed = false;
                while i < bytes.len() {
                    match bytes[i] {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                closed = true;
                                i += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                if !closed {
                    return false;
                }
            }
            b'(' => {
                let Some(close) = matching_close_paren(t, i) else {
                    return false;
                };
                i = close + 1;
            }
            _ => return false,
        }
    }
}

/// Whether an rvalue already has bool type (comparison/logical,
/// negation, ternary with a bool branch, bool literal/variable):
/// bool targets keep it verbatim.
fn rhs_is_bool_producing(s: &str, bools: &HashSet<String>) -> bool {
    rhs_is_bool_producing_depth(s, bools, 0)
}

/// Depth-capped form of [`rhs_is_bool_producing`]: deeply nested
/// ternaries (`c ? c ? c ? … : …`) recursed once per nesting level and
/// overflowed the stack on crafted input. Past the cap the answer is
/// fail-soft `false` (the caller then treats the rvalue as
/// unclassified numeric/unknown, never a crash).
fn rhs_is_bool_producing_depth(s: &str, bools: &HashSet<String>, depth: usize) -> bool {
    if depth >= 64 {
        return false;
    }
    let t = strip_whole_parens(s);
    if is_whole_negation_expr(t) {
        return true;
    }
    if matches!(t, "true" | "false") {
        return true;
    }
    if has_top_level_comparison(t) {
        return true;
    }
    if let Some((then_b, else_b)) = split_top_level_ternary(t) {
        return rhs_is_bool_producing_depth(then_b, bools, depth + 1)
            || rhs_is_bool_producing_depth(else_b, bools, depth + 1);
    }
    bare_chain_base(t).is_some_and(|base| bools.contains(base))
}

/// Whether an rvalue is recognisably numeric (literal, bare
/// numeric-typed variable/chain, arithmetic over numerics, or a
/// ternary of numerics): bool targets need `bool(...)` around it.
fn rhs_is_numeric_rvalue(
    s: &str,
    bools: &HashSet<String>,
    decl_types: &HashMap<String, &'static str>,
) -> bool {
    rhs_is_numeric_rvalue_depth(s, bools, decl_types, 0)
}

/// Depth-capped form of [`rhs_is_numeric_rvalue`]: ternary branches
/// recurse (capped fail-soft `false` past 64, like the bool classifier),
/// while a leading unary-sign chain (`bool b = ---strength;`) is stripped
/// ITERATIVELY — it previously recursed once per `-` and overflowed the
/// stack on a crafted long sign run.
fn rhs_is_numeric_rvalue_depth(
    s: &str,
    bools: &HashSet<String>,
    decl_types: &HashMap<String, &'static str>,
    depth: usize,
) -> bool {
    if depth >= 64 {
        return false;
    }
    if rhs_is_bool_producing(s, bools) {
        return false;
    }
    let mut t = strip_whole_parens(s);
    loop {
        let stripped = strip_whole_parens(t);
        match stripped
            .strip_prefix('-')
            .or_else(|| stripped.strip_prefix('+'))
        {
            Some(rest) => t = rest.trim_start(),
            None => {
                t = stripped;
                break;
            }
        }
    }
    // A bool-producing core under the signs (`-!flag`, `-(a < b)`,
    // `-true`) is not numeric — the old per-sign recursion re-checked
    // this at every level.
    if rhs_is_bool_producing(t, bools) {
        return false;
    }
    if re!(r"^[-+]?(?:0[xX][0-9a-fA-F]+|(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][-+]?[0-9]+)?)[fFuU]?$")
        .is_match(t)
    {
        return true;
    }
    if let Some(base) = bare_chain_base(t) {
        // Any bare chain over a non-bool base reads as a numeric rvalue
        // for a bool target (`bool b = strength.x;` / `arr[0]` over a
        // base the declaration scans missed): wrapping `bool(...)` is
        // valid for scalar bool/numeric chains alike, while leaving it
        // bare (`bool b = strength;` with an untracked `strength`) is
        // invalid GLSL.
        return !bools.contains(base);
    }
    // A whole-expression call (`bool b = g();` for a float-returning
    // `g`): `bool(...)` around a scalar bool/numeric call result is
    // valid, around a vector/matrix constructor or texture sample it
    // is not (and the bare float→bool store was invalid there too).
    if call_spans_whole_expression(t) {
        if let Some(open) = t.find('(') {
            let callee = t[..open].trim();
            let is_vec_constructor = matches!(
                callee,
                "vec2"
                    | "vec3"
                    | "vec4"
                    | "float2"
                    | "float3"
                    | "float4"
                    | "ivec2"
                    | "ivec3"
                    | "ivec4"
                    | "uvec2"
                    | "uvec3"
                    | "uvec4"
                    | "bvec2"
                    | "bvec3"
                    | "bvec4"
                    | "bool2"
                    | "bool3"
                    | "bool4"
                    | "int2"
                    | "int3"
                    | "int4"
                    | "uint2"
                    | "uint3"
                    | "uint4"
                    | "mat2"
                    | "mat3"
                    | "mat4"
            ) || matches!(
                callee,
                "texture" | "textureLod" | "texSample2D" | "texSample2DLod"
            );
            if !is_vec_constructor
                && !callee.is_empty()
                && callee
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                return true;
            }
        }
    }
    if let Some((then_b, else_b)) = split_top_level_ternary(t) {
        return rhs_is_numeric_rvalue_depth(then_b, bools, decl_types, depth + 1)
            && rhs_is_numeric_rvalue_depth(else_b, bools, decl_types, depth + 1);
    }
    // Arithmetic over a top-level binary operator (exponent signs are
    // part of a numeric token, not operators).
    let b = t.as_bytes();
    let (mut depth, mut prev_sig) = (0i32, None::<u8>);
    for (i, &ch) in b.iter().enumerate() {
        match ch {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'+' | b'-' | b'*' | b'/' | b'%' if depth <= 0 => {
                let exponent_sign = matches!(ch, b'+' | b'-')
                    && matches!(prev_sig, Some(b'e' | b'E'))
                    && i >= 2
                    && (b[i - 2].is_ascii_digit() || b[i - 2] == b'.')
                    && b.get(i + 1).is_some_and(|d| d.is_ascii_digit());
                let binary = prev_sig.is_some_and(|p| {
                    p.is_ascii_alphanumeric() || p == b'_' || p == b')' || p == b']'
                });
                if binary && !exponent_sign {
                    return true;
                }
            }
            _ => {}
        }
        if !ch.is_ascii_whitespace() {
            prev_sig = Some(ch);
        }
    }
    false
}

/// Bool-target ternary with mismatched branches (`bool b = c ? flag : 1.0;`,
/// `return c ? flag : 1.0;` in a bool function): GLSL unifies the branch
/// types, so a bool branch beside a numeric branch is invalid verbatim
/// (the old bool-producing keep-verbatim skipped it entirely). Convert
/// the numeric branch through `bool(...)` so both branches are bool;
/// both-bool ternaries keep their form, and an unclassifiable branch
/// leaves the ternary untouched. Returns the rewritten rvalue.
fn fix_mixed_ternary_for_bool(
    s: &str,
    bools: &HashSet<String>,
    decl_types: &HashMap<String, &'static str>,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    type_aliases: &HashMap<String, String>,
) -> Option<String> {
    fix_mixed_ternary_for_bool_depth(
        s,
        bools,
        decl_types,
        struct_fields,
        var_structs,
        0,
        type_aliases,
    )
}

fn fix_mixed_ternary_for_bool_depth(
    s: &str,
    bools: &HashSet<String>,
    decl_types: &HashMap<String, &'static str>,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    nest_depth: usize,
    type_aliases: &HashMap<String, String>,
) -> Option<String> {
    if nest_depth >= 64 {
        return None;
    }
    let t = s.trim();
    let mut negs = 0usize;
    let mut core = t;
    while let Some(rest) = core.strip_prefix('!') {
        if rest.starts_with('=') {
            break;
        }
        negs += 1;
        core = rest.trim_start();
    }
    let was_paren = core.starts_with('(')
        && matching_close_paren(core, 0).is_some_and(|cl| cl == core.len() - 1);
    let inner = strip_whole_parens(core);
    let (then_b, else_b) = split_top_level_ternary(inner)?;
    // Condition text before the top-level `?`.
    let mut depth = 0i32;
    let mut qpos = None;
    for (i, ch) in inner.char_indices() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            '?' if depth <= 0 => {
                qpos = Some(i);
                break;
            }
            _ => {}
        }
    }
    let cond = &inner[..qpos?];
    #[derive(PartialEq)]
    enum BranchKind {
        Bool(String),
        Numeric(String),
        Unknown,
    }
    let class_of = |branch: &str| -> BranchKind {
        let b = branch.trim();
        if rhs_is_bool_producing(b, bools) {
            // A nested mixed ternary inside a bool-producing branch is
            // itself fixed recursively; a plain bool branch keeps form.
            BranchKind::Bool(
                fix_mixed_ternary_for_bool_depth(
                    b,
                    bools,
                    decl_types,
                    struct_fields,
                    var_structs,
                    nest_depth + 1,
                    type_aliases,
                )
                .unwrap_or_else(|| b.to_string()),
            )
        } else if rhs_is_numeric_rvalue(b, bools, decl_types) {
            let converted = convert_bool_rvalue_typed(
                b,
                bools,
                "float",
                struct_fields,
                var_structs,
                None,
                type_aliases,
            );
            let ct = converted.trim();
            if ct.starts_with("bool(") && call_spans_whole_expression(ct) {
                BranchKind::Numeric(converted)
            } else {
                BranchKind::Numeric(format!("bool({converted})"))
            }
        } else {
            BranchKind::Unknown
        }
    };
    let (then_k, else_k) = (class_of(then_b), class_of(else_b));
    let fixed = match (&then_k, &else_k) {
        (BranchKind::Bool(a), BranchKind::Numeric(b)) => {
            format!("{} ? {} : {}", cond.trim(), a, b)
        }
        (BranchKind::Numeric(a), BranchKind::Bool(b)) => {
            format!("{} ? {} : {}", cond.trim(), a, b)
        }
        (BranchKind::Bool(a), BranchKind::Bool(b)) => {
            // Both branches bool: the outer ternary needs no conversion,
            // but a nested mixed ternary inside a branch was already
            // fixed by the recursive `class_of` above — returning None
            // here discarded that inner fix. Emit the rebuilt ternary
            // only when a branch actually changed.
            if a.trim() == then_b.trim() && b.trim() == else_b.trim() {
                return None;
            }
            format!("{} ? {} : {}", cond.trim(), a, b)
        }
        _ => return None,
    };
    let core_text = if was_paren {
        format!("({fixed})")
    } else {
        fixed
    };
    Some(format!("{}{}", "!".repeat(negs), core_text))
}

/// HLSL converts a bool to float in a numeric rvalue (`float x = flag * 2.0;`,
/// `x = (flag && ok) * 2.0;`, `bar /= flag;`, `x = !(a < b);` via the grouping
/// wrap). This pass applies that conversion to the RHS of plain assignments
/// and declarations too (the compound-assignment blocks above only covered
/// `*=`/`+=`/`-=` with a comparison/logical RHS, and a bare-identifier RHS).
/// A plain assignment/declaration with a bool target keeps the bool form
/// for bool-producing rvalues (`bool b = flag && ok;` is valid GLSL
/// as-is), while a numeric rvalue to a bool target wraps `bool(...)`
/// (`bool b = strength;`, `return strength;` in a bool function).
/// `(type-token byte position, is-bool return, conversion family)`
/// for every function header on a line, in order. Two compact
/// functions sharing a line (`float f() { … } bool g() { … }`) type
/// each `return` by the last header *before* it, not by the line's
/// last header overall.
/// Whether a type spelling is bool-typed: scalar `bool` plus the bool
/// vectors (`bvec2/3/4`, HLSL `bool2/3/4`). Header/target typing compared
/// only `ty == "bool"`, so `bvec2 f() { return v; }` converted the return
/// through `float(v)` and `bvec2 x = !v;` through `float(!v)`.
fn is_bool_type_name(ty: &str, struct_fields: &StructFieldTypes) -> bool {
    // A registered struct name is never bool-typed, however bool-ish its
    // spelling (`boolCfg`, `bvecHolder`): the prefix heuristic below is
    // for builtin/typedef spellings only.
    !struct_fields.contains_key(ty)
        && (ty == "bool" || ty.starts_with("bvec") || (ty.starts_with("bool") && ty.len() > 4))
}

fn fn_header_types(
    line: &str,
    pending_ret: Option<(bool, &'static str, String, bool)>,
    struct_fields: &StructFieldTypes,
    // typedef aliases admitted like the tracking-block header scan
    // (`shadow_known_types`), resolved to canonical spellings
    // (`type_aliases`) for the bool/conversion typing below.
    shadow_known_types: &HashSet<String>,
    type_aliases: &HashMap<String, String>,
) -> Vec<(usize, bool, &'static str, String)> {
    // Generic type token filtered to builtin spellings or a known
    // struct name (mirroring the tracking-block header scan): the
    // raw type rides along so a same-line struct return's brace list
    // types by its fields, not the float default family.
    let mut found: Vec<(usize, bool, &'static str, String)> = re!(r"(?:^|[;{}])\s*(?:(?:static|const|highp|mediump|lowp|flat|smooth|inline|extern)\s+)*(\w+)\s+\w+\s*\(")
        .captures_iter(line)
        .filter(|h| {
            let ty = h.get(1).map(|m| m.as_str()).unwrap_or("");
            matches!(
                ty,
                "bool"
                    | "bool2"
                    | "bool3"
                    | "bool4"
                    | "bvec2"
                    | "bvec3"
                    | "bvec4"
                    | "float"
                    | "int"
                    | "uint"
                    | "vec2"
                    | "vec3"
                    | "vec4"
                    | "ivec2"
                    | "ivec3"
                    | "ivec4"
                    | "uvec2"
                    | "uvec3"
                    | "uvec4"
                    | "float2"
                    | "float3"
                    | "float4"
                    | "int2"
                    | "int3"
                    | "int4"
                    | "uint2"
                    | "uint3"
                    | "uint4"
                    | "mat2"
                    | "mat3"
                    | "mat4"
                    | "void"
            ) || struct_fields.contains_key(ty)
                || shadow_known_types.contains(ty)
        })
        .map(|h| {
            let ty = h.get(1).map(|m| m.as_str()).unwrap_or("");
            // Alias returns type by their canonical spelling
            // (`mbv` for `bvec2` keeps the `bvec2` cast family);
            // the raw spelling rides the tuple's last element.
            let raw_ty = ty;
            let mut resolved = ty;
            let mut chain: Vec<&str> = Vec::new();
            while let Some(base) = type_aliases.get(resolved) {
                if chain.iter().any(|c| *c == base.as_str()) || base == resolved {
                    break;
                }
                chain.push(base.as_str());
                resolved = base.as_str();
            }
            let ty = resolved;
            // Bool-vector returns keep their cast type (`bvec2` …) so
            // scalar returns splat through it instead of `float`/`bool`.
            let conv = if ty == "bvec2" || ty == "bool2" {
                "bvec2"
            } else if ty == "bvec3" || ty == "bool3" {
                "bvec3"
            } else if ty == "bvec4" || ty == "bool4" {
                "bvec4"
            } else if ty == "vec2" || ty == "float2" {
                // Float-vector returns keep their `vec{n}` family (like
                // the bool vectors): scalar returns splat through
                // `vec{n}(…)` instead of collapsing to `float(…)`.
                "vec2"
            } else if ty == "vec3" || ty == "float3" {
                "vec3"
            } else if ty == "vec4" || ty == "float4" {
                "vec4"
            } else if ty == "ivec2" || ty == "int2" {
                // Int-vector returns keep their `ivec{n}` family (like
                // the float/bool vectors): scalar returns splat
                // through `ivec{n}(…)` instead of collapsing to a
                // scalar `int(…)` store.
                "ivec2"
            } else if ty == "ivec3" || ty == "int3" {
                "ivec3"
            } else if ty == "ivec4" || ty == "int4" {
                "ivec4"
            } else if ty == "uvec2" || ty == "uint2" {
                "uvec2"
            } else if ty == "uvec3" || ty == "uint3" {
                "uvec3"
            } else if ty == "uvec4" || ty == "uint4" {
                "uvec4"
            } else if ty == "int" {
                "int"
            } else if ty == "uint" {
                "uint"
            } else {
                "float"
            };
            (
                h.get(1).map(|m| m.start()).unwrap_or(0),
                is_bool_type_name(ty, struct_fields),
                conv,
                raw_ty.to_string(),
            )
        })
        .collect();
    // Split-header completion synthesized from the pending return type
    // carried over from earlier lines (`float\nfoo()…`,
    // `float foo\n()…`): the tail segment completing it (bare name +
    // `(`, or a bare `(` when the name was already seen) contributes
    // a header entry at its position, inserted in offset order.
    if let Some((is_bool, conv, ret_ty, name_seen)) = pending_ret {
        let tail_start = line.rfind([';', '{', '}']).map_or(0, |at| at + 1);
        let tail_raw = &line[tail_start..];
        let tail = tail_raw.trim_start();
        let tail_off = tail_start + (tail_raw.len() - tail.len());
        let completes = if name_seen {
            tail.starts_with('(')
        } else {
            re!(r"^(\w+)\s*\(").is_match(tail)
        };
        if completes {
            let at = found.partition_point(|&(pos, _, _, _)| pos <= tail_off);
            found.insert(at, (tail_off, is_bool, conv, ret_ty));
        }
    }
    found
}

/// Struct name -> ordered `(field name, raw field type spelling)`
/// list in declaration order, recorded from `struct` definitions
/// during the declaration scan. Order is preserved (not a map) so
/// positional struct-constructor arguments can be typed by field
/// position.
type StructFieldTypes = HashMap<String, Vec<(String, String)>>;

/// Raw type spelling of `ty`'s field `member`, if recorded (last
/// duplicate wins, mirroring the old map insert).
fn struct_field_raw_type<'a>(
    fields: &'a StructFieldTypes,
    ty: &str,
    member: &str,
) -> Option<&'a str> {
    fields
        .get(ty)?
        .iter()
        .rev()
        .find(|(name, _)| name == member)
        .map(|(_, raw)| raw.as_str())
}
/// Array bracket count per struct field (struct name -> field ->
/// declarator nest): field WIDTHS after indexing (`s.arr[i]`,
/// `s.mats[i][j]`) need the field's own dims, not just its type.
type StructFieldDims = HashMap<String, HashMap<String, usize>>;
/// Variable name -> struct type name for `S s;` / `struct S s;` declarations.
type StructVarTypes = HashMap<String, String>;

/// Conversion family of a struct field's raw type spelling (`bool` for
/// bool-family fields, `int`/`uint`/`float` otherwise); `None` for a
/// field typed by another struct (non-numeric as a final member).
fn struct_field_conv(raw: &str) -> Option<&'static str> {
    if raw == "bool" || raw.starts_with("bvec") || (raw.starts_with("bool") && raw.len() > 4) {
        Some("bool")
    } else if raw == "int" || raw.starts_with("ivec") || raw.starts_with("int") {
        Some("int")
    } else if raw == "uint" || raw.starts_with("uvec") || raw.starts_with("uint") {
        Some("uint")
    } else if raw == "float" || raw.starts_with("vec") || raw.starts_with("float") {
        Some("float")
    } else {
        None
    }
}

/// Resolves a member-access assignment target (`s.valid`, `arr[i].valid`,
/// `a.inner.x`): `None` when `seg` has no member access at bracket depth
/// 0, `Some(None)` when the member's field type is unknown (base variable
/// not a known struct instance, or field not declared on it), and
/// `Some(Some(conv))` with the field's conversion family when known.
/// Member targets must never be typed by the base name alone: `s.valid`
/// with a bool field converted through `float(flag)` corrupts the store.
fn resolve_member_target_conv(
    seg: &str,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
) -> Option<Option<&'static str>> {
    let bytes = seg.as_bytes();
    let mut idents: Vec<&str> = Vec::new();
    let mut is_member: Vec<bool> = Vec::new();
    let mut depth = 0i32;
    let mut pending_dot = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth = (depth - 1).max(0);
                i += 1;
            }
            b'.' if depth == 0 => {
                pending_dot = true;
                i += 1;
            }
            b if depth == 0 && (b.is_ascii_alphabetic() || b == b'_') => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                idents.push(&seg[start..i]);
                is_member.push(pending_dot);
                pending_dot = false;
            }
            _ => {
                i += 1;
            }
        }
    }
    let base = idents.first().copied()?;
    let members: Vec<&str> = idents
        .iter()
        .zip(is_member.iter())
        .filter(|(_, m)| **m)
        .map(|(id, _)| *id)
        .collect();
    if members.is_empty() {
        return None;
    }
    let Some(mut cur) = var_structs.get(base).map(|s| s.as_str()) else {
        // A swizzle target on a non-struct base (`v.xy = flag`) is not a
        // struct member access: keep the base-name typing for it (the
        // declared vector family decides), instead of treating it as an
        // unknown field and leaving the bool unconverted.
        let all_swizzle = members
            .iter()
            .all(|m| (1..=4).contains(&m.len()) && m.chars().all(|c| "xyzwrgba".contains(c)));
        return if all_swizzle { None } else { Some(None) };
    };
    for (idx, member) in members.iter().enumerate() {
        let Some(raw) = struct_field_raw_type(struct_fields, cur, member) else {
            // A swizzle on a builtin-typed field (`s.pos.x` on a `vec3`
            // field, `s.n.y` on an `ivec2` field): the component type
            // family decides, not "unknown field". Without this the
            // bool RHS stayed unconverted (`s.pos.x = flag`).
            if is_swizzle_ident(member) {
                if let Some(fam) = struct_field_conv(cur) {
                    return Some(Some(fam));
                }
            }
            return Some(None);
        };
        if idx + 1 == members.len() {
            return Some(struct_field_conv(raw));
        }
        cur = raw;
    }
    Some(None)
}

/// Raw type spelling of member-access target `seg`'s final field
/// (`s.inner` -> `inner`'s declared type), when every hop resolves
/// through the struct tables. Used to type brace-initializer RHS
/// elements (a bool field's elements stay bool).
fn member_target_type_name(
    seg: &str,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
) -> Option<String> {
    let bytes = seg.as_bytes();
    let mut idents: Vec<&str> = Vec::new();
    let mut is_member: Vec<bool> = Vec::new();
    let mut depth = 0i32;
    let mut pending_dot = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth = (depth - 1).max(0);
                i += 1;
            }
            b'.' if depth == 0 => {
                pending_dot = true;
                i += 1;
            }
            b if depth == 0 && (b.is_ascii_alphabetic() || b == b'_') => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                idents.push(&seg[start..i]);
                is_member.push(pending_dot);
                pending_dot = false;
            }
            _ => i += 1,
        }
    }
    let base = idents.first().copied()?;
    let members: Vec<&str> = idents
        .iter()
        .zip(is_member.iter())
        .filter(|(_, m)| **m)
        .map(|(id, _)| *id)
        .collect();
    if members.is_empty() {
        return None;
    }
    let mut cur = var_structs.get(base).map(|s| s.as_str())?;
    let mut raw = None;
    for member in members {
        raw = Some(struct_field_raw_type(struct_fields, cur, member)?);
        cur = raw.unwrap();
    }
    raw.map(str::to_string)
}

fn bool_rvalue_conversion(
    line: &str,
    bools: &HashSet<String>,
    decl_types: &HashMap<String, &'static str>,
    fn_is_bool: bool,
    fn_ret_conv: &'static str,
    fn_headers: &[(usize, bool, &'static str, String)],
) -> String {
    bool_rvalue_conversion_typed(
        line,
        bools,
        decl_types,
        fn_is_bool,
        fn_ret_conv,
        fn_headers,
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
    )
}

#[allow(clippy::too_many_arguments)]
fn bool_rvalue_conversion_typed(
    line: &str,
    bools: &HashSet<String>,
    decl_types: &HashMap<String, &'static str>,
    fn_is_bool: bool,
    fn_ret_conv: &'static str,
    fn_headers: &[(usize, bool, &'static str, String)],
    // Raw return-type spelling of the enclosing function (`S` for a
    // struct return, else the builtin spelling): types `return {…}`
    // brace lists, whose elements convert per field / per cast type.
    fn_ret_ty: Option<&str>,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    type_aliases: &HashMap<String, String>,
) -> String {
    // Runs even with zero declared bool variables: a comparison/logical
    // rvalue needs conversion on its own (`float x = a > b;` ->
    // `float x = float(a > b);`, `int x = a > b;` -> `int(a > b)`), and
    // `wrap_compound_rhs` keys only off the comparison operators. The
    // bare-bool-operand parts simply find nothing without `bools`.
    let (code, comment) = match line.split_once("//") {
        Some((a, b)) => (a, format!("//{b}")),
        None => (line, String::new()),
    };
    let is_decl_type = |t: &str| {
        // Alias-typed declarations (`myb b = …`, `myi x = …`) count
        // by their canonical type.
        let r = resolve_typedef_alias(t, type_aliases);
        matches!(
            r.as_str(),
            "bool"
                | "float"
                | "int"
                | "uint"
                | "void"
                | "vec2"
                | "vec3"
                | "vec4"
                | "ivec2"
                | "ivec3"
                | "ivec4"
                | "uvec2"
                | "uvec3"
                | "uvec4"
                | "bvec2"
                | "bvec3"
                | "bvec4"
                | "float2"
                | "float3"
                | "float4"
                | "int2"
                | "int3"
                | "int4"
                | "uint2"
                | "uint3"
                | "uint4"
                | "bool2"
                | "bool3"
                | "bool4"
                | "mat2"
                | "mat3"
                | "mat4"
        )
    };
    let is_bool_type = |t: &str| {
        let r = resolve_typedef_alias(t, type_aliases);
        r == "bool" || r.starts_with("bvec") || (r.starts_with("bool") && r.len() > 4)
    };
    // Target conversion family: an `int`/`uint` target takes `int(flag)` /
    // `uint(flag)` (a `float(flag)` store is rejected by naga there); every
    // other numeric target takes `float(flag)`.
    let conv_of_decl_type = |t: &str| -> &'static str {
        // Alias-typed targets (`myi x = flag;`) convert through
        // their canonical family, like the builtin spellings.
        let r = resolve_typedef_alias(t, type_aliases);
        let t = r.as_str();
        if t == "int" || t.starts_with("ivec") || t.starts_with("int") {
            "int"
        } else if t == "uint" || t.starts_with("uvec") || t.starts_with("uint") {
            "uint"
        } else {
            "float"
        }
    };
    struct Assign {
        rhs_start: usize,
        rhs_end: usize,
        compound: bool,
        // Bitwise/shift compound (`&=`, `|=`, `^=`, `<<=`, `>>=`): a
        // bool target keeps its bool RHS (no float conversion).
        bitwise_compound: bool,
        bool_target: bool,
        conv: &'static str,
        /// Bool-vector return cast (`bvec2`/`bvec3`/`bvec4`) for
        /// `return` assigns in a bool-vector function: scalar returns
        /// splat through the cast (`return bvec2(flag);`).
        ret_cast: Option<&'static str>,
        /// Member-access target whose field type is unknown (or a bool
        /// field under a compound operator): the RHS must not be
        /// guess-converted by the base name's family.
        skip: bool,
        /// Declared type spelling of the assignment target (`S` for a
        /// struct declaration, a member field's raw type, the plain
        /// variable's struct type, or a builtin decl type): types
        /// brace-initializer elements per struct field / element type.
        target_ty: Option<String>,
    }
    let bytes = code.as_bytes();
    let mut assigns: Vec<Assign> = Vec::new();
    let (mut paren, mut bracket) = (0i32, 0i32);
    // Unmatched ternary `?` at statement level: an `=` inside a
    // ternary branch (`c ? x = flag * 2.0 : a`) is not the statement's
    // assignment — its "target" read back to the statement start and
    // the RHS scan ran past the `:` (`bool(flag * 2.0 : a)` corrupt).
    // Skip `=` while a ternary is open at this level. The else-branch
    // depth is tracked separately and does NOT drop at `:`: an
    // assignment in the else branch (`flag ? a : x = strength`) is
    // likewise not the statement assignment (reading its target back
    // to the statement start typed it by the condition — `x =
    // bool(strength)`), so `=` stays skipped through the else branch
    // until a statement/declarator boundary.
    let mut ternary_depth = 0i32;
    let mut ternary_else_depth = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => paren += 1,
            b')' => paren = (paren - 1).max(0),
            b'[' => bracket += 1,
            b']' => bracket = (bracket - 1).max(0),
            b'?' if paren <= 0 && bracket <= 0 => ternary_depth += 1,
            b':' if paren <= 0 && bracket <= 0 => {
                // Only a ternary's own `:` (one is open) enters the
                // else branch; a case/default label colon at depth 0
                // must not — `case 1: float y = …` is a declaration.
                if ternary_depth > 0 {
                    ternary_depth -= 1;
                    ternary_else_depth += 1;
                }
            }
            b',' if paren <= 0 && bracket <= 0 => ternary_else_depth = 0,
            b';' | b'{' | b'}' if paren <= 0 && bracket <= 0 => {
                ternary_depth = 0;
                ternary_else_depth = 0;
            }
            b'=' if paren <= 0 && bracket <= 0 => {
                if ternary_depth > 0 || ternary_else_depth > 0 {
                    i += 1;
                    continue;
                }
                let prev_byte = if i > 0 { Some(bytes[i - 1]) } else { None };
                // Shift compounds (`<<=`/`>>=`) carry two op bytes;
                // a lone `<`/`>` before `=` is a comparison (`<=`).
                let shift_compound = matches!(prev_byte, Some(b'<' | b'>'))
                    && i >= 2
                    && bytes[i - 2] == bytes[i - 1];
                let bitwise_compound =
                    shift_compound || matches!(prev_byte, Some(b'&' | b'|' | b'^'));
                // Bitwise/shift compound assigns (`mask &= flag`,
                // `mask <<= (a<b)`) convert their bool RHS exactly
                // like `*=`/`+=`/`-=`/`/=`/`%=` do.
                let compound =
                    bitwise_compound || matches!(prev_byte, Some(b'*' | b'+' | b'-' | b'/' | b'%'));
                let plain_ok = {
                    let prev_sig = code[..i].trim_end().chars().next_back();
                    bytes.get(i + 1) != Some(&b'=')
                        && !prev_sig.is_some_and(|c| "=<>!+-*/%&|^".contains(c))
                };
                if !compound && !plain_ok {
                    i += 1;
                    continue;
                }
                let op_start = if shift_compound {
                    i - 2
                } else if compound {
                    i - 1
                } else {
                    i
                };
                let rhs_start = i + 1;
                let stmt_start = code[..op_start]
                    .rfind(|c| c == ';' || c == '{' || c == '}')
                    .map(|x| x + 1)
                    .unwrap_or(0);
                let stmt_prefix = &code[stmt_start..op_start];
                // Brace-less headers and precision/const qualifiers are
                // not the type: `else int x = …`, `if (c) uint y = …` and
                // `highp int z = …` are int/uint declarations and must
                // target-type through `int(…)`/`uint(…)`, not `float(…)`.
                let stripped = strip_braceless_prefix(stmt_prefix);
                let toks: Vec<&str> = stripped.split_whitespace().collect();
                let type_idx = toks
                    .iter()
                    .position(|t| !matches!(*t, "const" | "static" | "highp" | "mediump" | "lowp"))
                    .unwrap_or(toks.len());
                let type_tok = toks.get(type_idx).copied();
                let declaration =
                    toks.len() - type_idx >= 2 && type_tok.is_some_and(|t| is_decl_type(t));
                // Array declarators carry their dims into the target
                // type (`S arr[2][3]` -> `S[2][3]`): brace-init
                // element typing strips one dim per brace level, so
                // an array-of-struct initializes per ELEMENT struct
                // (fields by position inside each), not per field
                // across the whole list. Encoded OUTSIDE the
                // builtin-only declaration branch: a struct-typed
                // declaration (`S arr[2] = …`) is not a builtin decl
                // head, so it fell to the plain `S` target and its
                // brace-init typed per field across the whole list.
                let decl_target_ty = (toks.len() - type_idx >= 2).then(|| {
                    let mut ty = type_tok.unwrap_or("").to_string();
                    let after_type = toks[type_idx + 1..].join(" ");
                    let after_type = after_type.trim_start_matches('*');
                    let name_end = after_type
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(after_type.len());
                    let mut rest = after_type[name_end..].trim_start();
                    while let Some(after_open) = rest.strip_prefix('[') {
                        let mut depth = 1i32;
                        let mut close = None;
                        for (off, ch) in after_open.char_indices() {
                            match ch {
                                '[' => depth += 1,
                                ']' => {
                                    depth -= 1;
                                    if depth == 0 {
                                        close = Some(off);
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        let Some(close) = close else { break };
                        ty.push('[');
                        ty.push_str(&after_open[..close]);
                        ty.push(']');
                        rest = after_open[close + 1..].trim_start();
                    }
                    ty
                });
                let (bool_target, conv, skip, target_ty) = if declaration {
                    (
                        type_tok.is_some_and(|t| is_bool_type(t)),
                        type_tok.map_or("float", conv_of_decl_type),
                        false,
                        decl_target_ty.clone(),
                    )
                } else {
                    // Segment after the last top-level comma (grouped
                    // declarators / comma expressions), leading `else`/`do`
                    // stripped; its base identifier decides.
                    let mut seg = stmt_prefix;
                    {
                        let b = seg.as_bytes();
                        let (mut d, mut cut) = (0i32, 0usize);
                        for (idx, &ch) in b.iter().enumerate() {
                            match ch {
                                b'(' | b'[' | b'{' => d += 1,
                                b')' | b']' | b'}' => d -= 1,
                                b',' if d <= 0 => cut = idx + 1,
                                _ => {}
                            }
                        }
                        seg = seg[cut..].trim_start();
                    }
                    seg = strip_braceless_prefix(seg);
                    let base: String = seg
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    // Member-access targets type by their field, never by
                    // the base name alone (`s.valid = flag` with a bool
                    // field must not become `float(flag)`, and a comparison
                    // RHS likewise); unknown fields skip conversion.
                    // Brace-initializer target type: a member target's
                    // final field type, else a struct declaration head
                    // (`S s = …`), else the plain variable's struct type.
                    let target_ty = member_target_type_name(seg, struct_fields, var_structs)
                        .or_else(|| {
                            // Struct declaration head: the dim-encoded
                            // target (`S[2][3]`), falling back to the
                            // plain struct name when no declarator dims
                            // were present to encode.
                            type_tok
                                .filter(|t| struct_fields.contains_key(*t))
                                .map(|t| decl_target_ty.clone().unwrap_or_else(|| t.to_string()))
                        })
                        .or_else(|| var_structs.get(&base).cloned());
                    let (bt, cv, sk) =
                        match resolve_member_target_conv(seg, struct_fields, var_structs) {
                            Some(Some("bool")) => (true, "float", compound),
                            Some(Some(fam)) => (false, fam, false),
                            Some(None) => (false, "float", true),
                            None => (
                                bools.contains(&base),
                                decl_types.get(&base).copied().unwrap_or("float"),
                                false,
                            ),
                        };
                    (bt, cv, sk, target_ty)
                };
                // RHS ends at the first top-level `;` or `,` (the comma
                // separates grouped declarators / comma expressions).
                let (mut dp, mut db, mut dc) = (0i32, 0i32, 0i32);
                let mut rhs_end = code.len();
                let mut j = rhs_start;
                while j < bytes.len() {
                    match bytes[j] {
                        b'(' => dp += 1,
                        b')' => dp -= 1,
                        b'[' => db += 1,
                        b']' => db -= 1,
                        b'{' => dc += 1,
                        b'}' => {
                            if dc <= 0 {
                                rhs_end = j;
                                break;
                            }
                            dc -= 1;
                        }
                        b';' | b',' if dp <= 0 && db <= 0 && dc <= 0 => {
                            rhs_end = j;
                            break;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                if rhs_start < rhs_end {
                    assigns.push(Assign {
                        rhs_start,
                        rhs_end,
                        compound,
                        bitwise_compound,
                        bool_target,
                        conv,
                        ret_cast: None,
                        skip,
                        target_ty,
                    });
                }
            }
            _ => {}
        }
        i += 1;
    }
    // `return` statements convert like assignments typed by the enclosing
    // function's return conversion (`return flag * 2.0;` in a float
    // function, `return arr[flag];`): the assignment scan above never saw
    // them, leaving HLSL's implicit bool conversion in invalid GLSL. A
    // bool-returning function keeps bool-producing returns verbatim and
    // wraps numeric ones (`return strength;` -> `return bool(strength);`)
    // through the bool-target arm below.
    {
        let b = code.as_bytes();
        let mut j = 0usize;
        while j + 6 <= b.len() {
            let word_return = &b[j..j + 6] == b"return"
                && (j == 0 || !(b[j - 1].is_ascii_alphanumeric() || b[j - 1] == b'_'))
                && b.get(j + 6)
                    .is_some_and(|c| c.is_ascii_whitespace() || *c == b'(');
            if !word_return {
                j += 1;
                continue;
            }
            let rhs_start = j + 6;
            let (mut dp, mut db) = (0i32, 0i32);
            let mut rhs_end = b.len();
            let mut k = rhs_start;
            while k < b.len() {
                match b[k] {
                    b'(' => dp += 1,
                    b')' => dp -= 1,
                    b'[' => db += 1,
                    b']' => db -= 1,
                    b';' if dp <= 0 && db <= 0 => {
                        rhs_end = k;
                        break;
                    }
                    _ => {}
                }
                k += 1;
            }
            if rhs_start < rhs_end && !code[rhs_start..rhs_end].trim().is_empty() {
                // Typed by the last header before this `return` on
                // the line (two compact functions sharing a line),
                // else the enclosing function's type from the stack.
                let (ret_bool, ret_conv, ret_ty) =
                    match fn_headers.iter().rev().find(|(pos, _, _, _)| *pos <= j) {
                        Some(&(_, b, c, ref ty)) => (b, c, Some(ty.clone())),
                        None => (fn_is_bool, fn_ret_conv, fn_ret_ty.map(str::to_string)),
                    };
                let ret_cast = matches!(
                    ret_conv,
                    "bvec2"
                        | "bvec3"
                        | "bvec4"
                        | "vec2"
                        | "vec3"
                        | "vec4"
                        | "ivec2"
                        | "ivec3"
                        | "ivec4"
                        | "uvec2"
                        | "uvec3"
                        | "uvec4"
                )
                .then_some(ret_conv);
                // Brace-list target type: a struct return types elements
                // per field; a vector return types them by the cast
                // spelling (repeated per element). Other returns keep
                // no brace target.
                let target_ty = ret_ty.and_then(|ty| {
                    if struct_fields.contains_key(&ty) {
                        Some(ty)
                    } else if ret_cast.is_some() {
                        Some(ret_conv.to_string())
                    } else {
                        None
                    }
                });
                assigns.push(Assign {
                    rhs_start,
                    rhs_end,
                    compound: false,
                    bitwise_compound: false,
                    bool_target: ret_bool,
                    conv: ret_conv,
                    ret_cast,
                    skip: false,
                    target_ty,
                });
            }
            j = rhs_end.max(j + 6);
        }
        assigns.sort_by_key(|a| a.rhs_start);
    }
    let mut out = String::with_capacity(code.len() + 16);
    let mut last = 0usize;
    let mut changed = false;
    for a in &assigns {
        if a.skip || a.rhs_start < last || (a.bitwise_compound && a.bool_target) {
            continue;
        }
        let rhs = &code[a.rhs_start..a.rhs_end];
        let converted = if let Some(cast) = a.ret_cast {
            // Bool-vector return (`bvec2 f() { return flag; }`): a
            // scalar bool/numeric return splats through the `bvec{n}`
            // cast; an already cast-typed return (whole `bvec{n}(…)`
            // call, or a bare chain over a var recorded at exactly
            // that type in `decl_types`) stays verbatim.
            let trimmed = rhs.trim();
            let cast_width = cast
                .chars()
                .last()
                .and_then(|c| c.to_digit(10))
                .map(|w| w as usize)
                .unwrap_or(1);
            // A bare chain over a var declared at exactly the return
            // cast type *and width* (`bvec2 t; return t;`, `return t.xy;`
            // in a `bvec2` fn) is already the return type: keep it
            // verbatim — converting it wrapped the scalar ctor
            // (`bool(t)`), which a `bvecN` return rejects. Scalar/bool
            // decls and narrower indexed/swizzled chains fall through to
            // the cast-splat arms below; constructor forms convert
            // their arguments.
            let bare_exact_vector = bare_chain_base(trimmed)
                .is_some_and(|base| decl_types.get(base).copied() == Some(cast))
                && bare_chain_decl_width(trimmed, cast) == Some(cast_width);
            // Whole brace list (`return {a > b, flag * 2.0};`): the
            // ret_cast arms below rescan call/bracket interiors but
            // never typed the brace elements.
            let whole_brace_list = {
                let mut whole = false;
                if trimmed.starts_with('{') {
                    let mut depth = 0i32;
                    for (idx, ch) in trimmed.char_indices() {
                        match ch {
                            '{' => depth += 1,
                            '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    whole = idx == trimmed.len() - 1;
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                whole
            };
            if bare_exact_vector && !whole_cast_ctor(trimmed, cast) {
                if trimmed.contains('[') {
                    wrap_bool_chain_indices_conv(
                        trimmed,
                        bools,
                        "float",
                        struct_fields,
                        var_structs,
                        type_aliases,
                    )
                } else {
                    trimmed.to_string()
                }
            } else if whole_brace_list {
                // Elements convert through the cast family (the brace
                // target repeats the cast type per element) before the
                // cast wraps the list.
                let conv = if cast.starts_with("ivec") || cast.starts_with("int") {
                    "int"
                } else if cast.starts_with("uvec") || cast.starts_with("uint") {
                    "uint"
                } else if cast.starts_with("bvec") || cast.starts_with("bool") {
                    "bool"
                } else {
                    "float"
                };
                let inner = convert_bool_rvalue_typed(
                    trimmed,
                    bools,
                    conv,
                    struct_fields,
                    var_structs,
                    a.target_ty.as_deref().or(Some(cast)),
                    type_aliases,
                );
                format!("{cast}({inner})")
            } else if whole_cast_ctor(trimmed, cast) {
                // Whole-constructor returns still convert their
                // arguments like decl/assign: `return vec3(flag,
                // a > b, 1.0);` kept verbatim left bare-bool and
                // comparison arguments inside the constructor
                // unconverted (invalid GLSL). The scalar conversion
                // family follows the cast family (`vecN`->float,
                // `ivecN`->int, `uvecN`->uint, `bvecN`->bool, whose
                // components stay bool so their arguments are
                // untouched by the numeric-ctor passes).
                let conv = if cast.starts_with("ivec") || cast.starts_with("int") {
                    "int"
                } else if cast.starts_with("uvec") || cast.starts_with("uint") {
                    "uint"
                } else if cast.starts_with("bvec") || cast.starts_with("bool") {
                    "bool"
                } else {
                    "float"
                };
                convert_bool_rvalue_typed(
                    trimmed,
                    bools,
                    conv,
                    struct_fields,
                    var_structs,
                    Some(cast),
                    type_aliases,
                )
            } else if rhs_is_bool_producing(trimmed, bools) {
                match fix_mixed_ternary_for_bool(
                    trimmed,
                    bools,
                    decl_types,
                    struct_fields,
                    var_structs,
                    type_aliases,
                ) {
                    // Rescan interiors of the fixed ternary too: a bool
                    // branch carrying call/bracket arithmetic
                    // (`isEnabled(flag * 2.0)`) kept its bare bool
                    // operands inside the cast otherwise.
                    Some(fixed) => format!(
                        "{cast}({})",
                        wrap_bool_chain_indices_conv(
                            &fixed,
                            bools,
                            "float",
                            struct_fields,
                            var_structs,
                            type_aliases
                        )
                    ),
                    // Rescan call/bracket interiors (`isEnabled(flag *
                    // 2.0) && ok` in a bvec-returning fn) before the
                    // cast wraps the whole rvalue.
                    None => format!(
                        "{cast}({})",
                        wrap_bool_chain_indices_conv(
                            trimmed,
                            bools,
                            "float",
                            struct_fields,
                            var_structs,
                            type_aliases
                        )
                    ),
                }
            } else if rhs_is_numeric_rvalue(trimmed, bools, decl_types) {
                let inner = convert_bool_rvalue_typed(
                    rhs,
                    bools,
                    "float",
                    struct_fields,
                    var_structs,
                    Some(cast),
                    type_aliases,
                );
                let inner_trim = inner.trim();
                if whole_cast_ctor(inner_trim, cast) {
                    inner
                } else {
                    format!("{cast}({inner})")
                }
            } else {
                format!(
                    "{cast}({})",
                    wrap_bool_chain_indices_conv(
                        trimmed,
                        bools,
                        "float",
                        struct_fields,
                        var_structs,
                        type_aliases
                    )
                )
            }
        } else if a.bool_target && !a.compound {
            // Bool target: bool-producing rvalues stay verbatim
            // (`bool b = flag && ok;` is valid GLSL); numeric rvalues
            // wrap `bool(...)` after converting any bool operands
            // inside them (`bool b = flag * 2.0;` ->
            // `bool b = bool(float(flag) * 2.0);`).
            let trimmed = rhs.trim();
            if rhs_is_bool_producing(trimmed, bools) {
                // Bool-producing rvalues stay verbatim — except a
                // ternary whose branches mismatch (`c ? flag : 1.0`):
                // its numeric branch wraps `bool(...)` so the branches
                // unify as bool.
                match fix_mixed_ternary_for_bool(
                    trimmed,
                    bools,
                    decl_types,
                    struct_fields,
                    var_structs,
                    type_aliases,
                ) {
                    // Rescan the fixed ternary's call/bracket interiors
                    // like the verbatim arm below: branch unification
                    // must not leave bare bool arithmetic inside a
                    // branch call (`isEnabled(flag * 2.0)`) unconverted.
                    Some(fixed) => wrap_bool_producing_bracket_indices_typed(
                        &wrap_bare_bool_operands_typed(
                            &fixed,
                            bools,
                            "float",
                            struct_fields,
                            var_structs,
                        ),
                        bools,
                        struct_fields,
                        var_structs,
                        type_aliases,
                    ),
                    None => {
                        // Verbatim except for rescanning call/bracket
                        // interiors: `isEnabled(flag * 2.0) && ok` keeps
                        // its bool form, but the arithmetic inside the
                        // call arguments still converts (`flag` ->
                        // `float(flag)`). A bare bool operand (no
                        // interior to rescan) stays verbatim.
                        if !(trimmed.contains('(') || trimmed.contains('[')) {
                            continue;
                        }
                        // Bracket interiors producing a bool
                        // (`arr[a < b] && ok`) wrap through `int(…)` in
                        // this rescan too — a bare-operand rescan alone
                        // leaves the comparison index bare.
                        let rescanned = wrap_bool_producing_bracket_indices_typed(
                            &wrap_bare_bool_operands_typed(
                                trimmed,
                                bools,
                                "float",
                                struct_fields,
                                var_structs,
                            ),
                            bools,
                            struct_fields,
                            var_structs,
                            type_aliases,
                        );
                        if rescanned.trim() == trimmed {
                            continue;
                        }
                        rescanned
                    }
                }
            } else if !rhs_is_numeric_rvalue(trimmed, bools, decl_types) {
                if !(trimmed.contains('(') || trimmed.contains('[')) {
                    continue;
                }
                let rescanned = wrap_bool_producing_bracket_indices_typed(
                    &wrap_bare_bool_operands_typed(
                        trimmed,
                        bools,
                        "float",
                        struct_fields,
                        var_structs,
                    ),
                    bools,
                    struct_fields,
                    var_structs,
                    type_aliases,
                );
                if rescanned.trim() == trimmed {
                    continue;
                }
                rescanned
            } else {
                let inner = convert_bool_rvalue_typed(
                    rhs,
                    bools,
                    "float",
                    struct_fields,
                    var_structs,
                    a.target_ty.as_deref(),
                    type_aliases,
                );
                let inner_trim = inner.trim();
                if inner_trim.starts_with("bool(") && call_spans_whole_expression(inner_trim) {
                    inner
                } else {
                    format!("bool({inner})")
                }
            }
        } else {
            convert_bool_rvalue_typed(
                rhs,
                bools,
                a.conv,
                struct_fields,
                var_structs,
                a.target_ty.as_deref(),
                type_aliases,
            )
        };
        if converted == rhs.trim() {
            continue;
        }
        let lead = rhs.len() - rhs.trim_start().len();
        let core_start = a.rhs_start + lead;
        let core_end = core_start + rhs.trim().len();
        out.push_str(&code[last..core_start]);
        out.push_str(&converted);
        last = core_end;
        changed = true;
    }
    // Bracket-index bool conversion beyond the assignment RHS: the
    // scan above only rewrites RHS text, so a bool-producing index on
    // the LHS (`arr[a > b] = …`), in a call statement
    // (`f(arr[a > b]);`) or in a condition (`if (arr[a > b] > 0)`)
    // stayed bare (invalid GLSL indices). Wrap the finished code
    // (comment split off above, reattached verbatim) as a whole: the
    // RHS ranges are already wrapped and the pass is idempotent
    // there (`int(…)` contents are left alone).
    out.push_str(&code[last..]);
    let wrapped = wrap_bool_producing_bracket_indices_typed(
        &out,
        bools,
        struct_fields,
        var_structs,
        type_aliases,
    );
    if !changed && wrapped == out {
        return line.to_string();
    }
    format!("{wrapped}{comment}")
}

/// Wraps a bracket index whose whole content is a bool-producing
/// expression (`arr[a && b]`, `arr[x > y]`, `arr[c ? 0 : 1]`) in
/// `int(...)`: HLSL converts the bool result to an integer index, GLSL
/// requires an integral index expression. Nested brackets convert
/// innermost-first; a content that is already a whole `int(...)` call
/// (or a plain numeric/identifier index) is left alone.
fn wrap_bool_producing_bracket_indices(s: &str) -> String {
    wrap_bool_producing_bracket_indices_typed(
        s,
        &HashSet::new(),
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
    )
}

/// [`wrap_bool_producing_bracket_indices`] with the caller's bool/struct
/// tables: a bare known-bool index (`arr[flag]`, `arr[s.ok]` for a
/// bool struct field) produces no operator for the scan below to find,
/// but is still an invalid GLSL index — the tables let the pass wrap
/// it in `int(…)` like the operator forms.
fn wrap_bool_producing_bracket_indices_typed(
    s: &str,
    bools: &HashSet<String>,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    type_aliases: &HashMap<String, String>,
) -> String {
    // Depth-capped recursion (like the negate passes): one level per
    // nested `[`, so a crafted `a[[[[…` thousands deep overflowed
    // the stack via `convert_bool_rvalue_typed` before any nesting
    // guard ran. Past the cap the text is left unwrapped (fail-soft).
    fn process(
        s: &str,
        depth: usize,
        bools: &HashSet<String>,
        struct_fields: &StructFieldTypes,
        var_structs: &StructVarTypes,
        type_aliases: &HashMap<String, String>,
    ) -> String {
        if depth >= 64 {
            return s.to_string();
        }
        let bytes = s.as_bytes();
        let mut out = String::with_capacity(s.len() + 8);
        let mut last = 0usize;
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] != b'[' {
                i += 1;
                continue;
            }
            let mut close = None;
            {
                let mut depth = 0i32;
                for (off, &ch) in bytes[i..].iter().enumerate() {
                    match ch {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                close = Some(i + off);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            let Some(close) = close else { break };
            let inner = process(
                &s[i + 1..close],
                depth + 1,
                bools,
                struct_fields,
                var_structs,
                type_aliases,
            );
            // Detection strips grouping parens around the whole content.
            let mut probe = inner.trim();
            while probe.starts_with('(')
                && matching_close_paren(probe, 0).is_some_and(|c| c == probe.len() - 1)
            {
                probe = probe[1..probe.len() - 1].trim();
            }
            let already_int = probe.starts_with("int(")
                && matching_close_paren(probe, 3).is_some_and(|c| c == probe.len() - 1);
            let b = probe.as_bytes();
            let (mut depth, mut found) = (0i32, false);
            let mut j = 0usize;
            while j < b.len() && !found {
                match b[j] {
                    b'(' | b'[' | b'{' => depth += 1,
                    b')' | b']' | b'}' => depth -= 1,
                    // Single `&`/`|`/`^` are bitwise ops (bool operands
                    // stay bool, int operands stay int — wrapping either
                    // in `int(…)` is valid), and a unary `!` is
                    // bool-producing: all are index-bool producers the
                    // old double-operator-only scan missed.
                    b'&' | b'|' | b'^' if depth <= 0 => found = true,
                    b'=' | b'!' if depth <= 0 && b.get(j + 1) == Some(&b'=') => found = true,
                    b'!' if depth <= 0 => found = true,
                    b'<' | b'>' if depth <= 0 => {
                        if b.get(j + 1) == Some(&b[j]) {
                            j += 2;
                            continue;
                        }
                        found = true;
                    }
                    b'?' if depth <= 0 => found = true,
                    _ => {}
                }
                j += 1;
            }
            out.push_str(&s[last..=i]);
            let bare_bool = !already_int
                && is_bare_bool_index(probe, bools, struct_fields, var_structs, type_aliases);
            if (found || bare_bool) && !already_int {
                out.push_str("int(");
                out.push_str(&inner);
                out.push(')');
            } else {
                out.push_str(&inner);
            }
            out.push(']');
            last = close + 1;
            i = close + 1;
        }
        out.push_str(&s[last..]);
        out
    }
    process(s, 0, bools, struct_fields, var_structs, type_aliases)
}

/// Whether a paren-stripped bracket content is a bare bool: a
/// `true`/`false` literal, a known-bool identifier, or a member/
/// index chain (`s.ok`, `a.b.ok`, `s.items[0].ok`, `flags[i]`,
/// `s.flags[i]`) whose final step lands on a scalar-`bool` typed
/// value in the struct tables. Index steps keep the element type
/// (an array of structs stays struct-typed, a bool array stays
/// bool), so indexed intermediates resolve through the same tables
/// at every bracket-pass site — the dotted-only walk left
/// `arr[s.items[0].ok]` bare at all of them.
fn is_bare_bool_index(
    probe: &str,
    bools: &HashSet<String>,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    type_aliases: &HashMap<String, String>,
) -> bool {
    if matches!(probe, "true" | "false") {
        return true;
    }
    let bytes = probe.as_bytes();
    let ident_at = |pos: usize| -> usize {
        let mut e = pos;
        while e < bytes.len() && (bytes[e].is_ascii_alphanumeric() || bytes[e] == b'_') {
            e += 1;
        }
        e
    };
    let base_end = ident_at(0);
    if base_end == 0 {
        return false;
    }
    let base = &probe[..base_end];
    if base_end == probe.len() {
        return bools.contains(base);
    }
    // Element/value type spelling of the chain so far: the base's
    // struct type, or `bool` for a known-bool base (a bool array
    // element stays bool through index steps).
    let mut elem_ty: Option<String> = var_structs
        .get(base)
        .cloned()
        .or_else(|| bools.contains(base).then(|| "bool".to_string()));
    let mut pos = base_end;
    let mut saw_step = false;
    loop {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        saw_step = true;
        match bytes[pos] {
            b'.' => {
                let field_start = pos + 1;
                let field_end = ident_at(field_start);
                if field_end == field_start {
                    return false;
                }
                let field = &probe[field_start..field_end];
                let Some(cur) = elem_ty.as_deref() else {
                    return false;
                };
                // Typedef spellings resolve at every step: a field
                // typed through an alias (`myb ok;`, `Alias inner;`)
                // stores/loads its canonical type, and an indexed
                // intermediate (`s.items[0].ok`) keeps the element
                // type through the bracket where the next member
                // step reads it.
                let cur_r = resolve_typedef_alias(cur, type_aliases);
                let Some(raw) = struct_field_raw_type(struct_fields, &cur_r, field)
                    .or_else(|| struct_field_raw_type(struct_fields, cur, field))
                else {
                    return false;
                };
                elem_ty = Some(resolve_typedef_alias(raw, type_aliases));
                pos = field_end;
            }
            b'[' => {
                let Some(close) = matching_close_bracket(probe, pos) else {
                    return false;
                };
                // Array-of-struct / bool-array element keeps the
                // declared element type through the index step.
                pos = close + 1;
            }
            _ => return false,
        }
    }
    saw_step
        && matches!(
            elem_ty
                .as_deref()
                .map(|t| resolve_typedef_alias(t, type_aliases)),
            Some(ref t) if t == "bool" || t == "bool1"
        )
}

/// Converts one rvalue: comparison/logical groups via [`wrap_compound_rhs`],
/// then bare known-bool operands in arithmetic position.
#[allow(dead_code)] // test/entry compat wrapper
fn convert_bool_rvalue(rhs: &str, bools: &HashSet<String>, conv: &str) -> String {
    convert_bool_rvalue_typed(
        rhs,
        bools,
        conv,
        &HashMap::new(),
        &HashMap::new(),
        None,
        &HashMap::new(),
    )
}

fn convert_bool_rvalue_typed(
    rhs: &str,
    bools: &HashSet<String>,
    conv: &str,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    // Declared type of the assignment target, when known: types
    // brace-initializer elements per struct field / element type
    // (bool fields stay bool) in the passes below.
    target_ty: Option<&str>,
    type_aliases: &HashMap<String, String>,
) -> String {
    let trimmed = rhs.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = trimmed.to_string();
    if re!(r"<|>|==|!=|&&|\|\||\?").is_match(&out) {
        out = wrap_compound_rhs(&out, bools, conv);
    }
    // Comparison/logical arguments of a known numeric constructor
    // (`vec3(a > b, …)`) convert through the constructor family;
    // bare bool arguments are handled by the call-frame logic below.
    out = wrap_numeric_ctor_comparison_args(&out, struct_fields, 0);
    out = wrap_brace_init_comparison_elements(&out, conv, struct_fields, target_ty, 0);
    out = wrap_bool_producing_bracket_indices_typed(
        &out,
        bools,
        struct_fields,
        var_structs,
        type_aliases,
    );
    wrap_bare_bool_operands_typed_depth(
        &out,
        bools,
        conv,
        struct_fields,
        var_structs,
        target_ty,
        0,
        type_aliases,
    )
}

/// Rescans the index brackets inside an already-wrapped bool chain
/// (`flags[flag]` -> the inner `flag` becomes `int(flag)`): wrapping the
/// whole chain verbatim left a bool index inside `float(flags[flag])`.
/// The base word itself is left alone (the caller wraps it).
#[allow(dead_code)] // test/entry compat wrapper
fn wrap_bool_chain_indices(chain: &str, bools: &HashSet<String>) -> String {
    wrap_bool_chain_indices_typed(chain, bools, &HashMap::new(), &HashMap::new())
}

fn wrap_bool_chain_indices_typed(
    chain: &str,
    bools: &HashSet<String>,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
) -> String {
    wrap_bool_chain_indices_conv(
        chain,
        bools,
        "float",
        struct_fields,
        var_structs,
        &HashMap::new(),
    )
}

/// [`wrap_bool_chain_indices_typed`] with the caller's conversion for
/// call-argument interiors: a bool-returning call in a wrapped chain
/// (`isEnabled(flag * 2.0) * 2.0`) jumped past its arguments unscanned,
/// leaving the inner bool operand bare inside the wrapping conversion.
/// Both bracket interiors (through `int`) and call interiors (through
/// `conv`, in call context so a bare bool argument stays bool) are
/// rescanned recursively before the caller wraps the whole chain.
fn wrap_bool_chain_indices_conv(
    chain: &str,
    bools: &HashSet<String>,
    conv: &str,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    type_aliases: &HashMap<String, String>,
) -> String {
    wrap_bool_chain_indices_conv_depth(
        chain,
        bools,
        conv,
        struct_fields,
        var_structs,
        0,
        type_aliases,
    )
}
fn wrap_bool_chain_indices_conv_depth(
    chain: &str,
    bools: &HashSet<String>,
    conv: &str,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    // Named unlike the bracket-depth local below, which shadows it.
    rec_depth: usize,
    type_aliases: &HashMap<String, String>,
) -> String {
    // Paren-interior recursion (and the mutual bool-call recursion
    // through `wrap_bare_bool_operands_typed_depth`) is one frame per
    // nesting level: thousands of nested parens/calls overflowed the
    // stack. Past the cap, fail soft to the text unchanged.
    if rec_depth >= 64 {
        return chain.to_string();
    }
    let bytes = chain.as_bytes();
    let mut out = String::with_capacity(chain.len() + 8);
    let mut last = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            if let Some(close) = matching_close_paren(chain, i) {
                let prev_sig = chain[..i].trim_end().chars().next_back();
                let is_call = prev_sig.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
                out.push_str(&chain[last..=i]);
                if is_call {
                    // Rescan in (synthetic) call context: the bare
                    // argument itself stays bool, arithmetic inside
                    // converts through `conv`.
                    let synthetic = format!("__tp_bool_call__({})", &chain[i + 1..close]);
                    let wrapped = wrap_bare_bool_operands_typed_depth(
                        &synthetic,
                        bools,
                        conv,
                        struct_fields,
                        var_structs,
                        None,
                        rec_depth + 1,
                        type_aliases,
                    );
                    let inner = wrapped
                        .strip_prefix("__tp_bool_call__(")
                        .and_then(|w| w.strip_suffix(')'))
                        .unwrap_or(&wrapped);
                    // Bool-producing bracket indices inside the call
                    // arguments (`f(arr[a < b])`) wrap through `int(…)`:
                    // the bare-operand rescan leaves comparison indices
                    // bare (their operands are comparison-guarded).
                    let inner = wrap_bool_producing_bracket_indices_typed(
                        inner,
                        bools,
                        struct_fields,
                        var_structs,
                        type_aliases,
                    );
                    out.push_str(&inner);
                } else {
                    out.push_str(&wrap_bool_chain_indices_conv_depth(
                        &chain[i + 1..close],
                        bools,
                        conv,
                        struct_fields,
                        var_structs,
                        rec_depth + 1,
                        type_aliases,
                    ));
                }
                out.push(')');
                last = close + 1;
                i = close + 1;
                continue;
            }
        }
        if bytes[i] == b'[' {
            let mut depth = 0i32;
            let mut close = None;
            for (off, &ch) in bytes[i..].iter().enumerate() {
                match ch {
                    b'[' => depth += 1,
                    b']' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(i + off + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(close) = close {
                out.push_str(&chain[last..=i]);
                let rescanned = wrap_bare_bool_operands_typed_depth(
                    &chain[i + 1..close - 1],
                    bools,
                    "int",
                    struct_fields,
                    var_structs,
                    None,
                    rec_depth + 1,
                    type_aliases,
                );
                // Bool-producing index interiors (`arr[a && b]`) wrap
                // through `int(…)` after the bare-operand rescan (which
                // leaves comparison operands bare by design). Run the
                // bracket pass over the rescanned segment and strip the
                // brackets back off.
                let seg = wrap_bool_producing_bracket_indices_typed(
                    &format!("[{rescanned}]"),
                    bools,
                    struct_fields,
                    var_structs,
                    type_aliases,
                );
                let interior = seg
                    .strip_prefix('[')
                    .and_then(|w| w.strip_suffix(']'))
                    .unwrap_or(&seg);
                out.push_str(interior);
                out.push(']');
                last = close;
                i = close;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&chain[last..]);
    out
}

/// Conversion family of a known numeric constructor name: `vecN`/
/// `floatN`/`matN` components are floats, `ivecN`/`intN` are ints,
/// `uvecN`/`uintN` are uints (the scalar spellings map to themselves).
/// `None` for anything else (user calls, `bvecN`/`boolN` whose
/// components stay bool, texture/sample calls).
fn numeric_ctor_conv(word: &str) -> Option<&'static str> {
    // Non-square matrices (`matCxR`, `floatCxR`, `imatCxR`, `umatCxR`,
    // …) and the `imat`/`umat` families fold through the matrix-dims
    // parser: a `mat2x3(a > b, …)` argument still needs the float
    // component cast the square-only table missed.
    if crate::shader_preprocessor::parse_matrix_dims(word).is_some() {
        return Some(
            if word.starts_with("imat") || (word.starts_with("int") && word.contains('x')) {
                "int"
            } else if word.starts_with("umat") || (word.starts_with("uint") && word.contains('x')) {
                "uint"
            } else if word.starts_with("bmat") || (word.starts_with("bool") && word.contains('x')) {
                return None;
            } else {
                "float"
            },
        );
    }
    Some(match word {
        "vec2" | "vec3" | "vec4" | "float" | "float2" | "float3" | "float4" | "mat2" | "mat3"
        | "mat4" => "float",
        "ivec2" | "ivec3" | "ivec4" | "int" | "int2" | "int3" | "int4" | "imat2" | "imat3"
        | "imat4" => "int",
        "uvec2" | "uvec3" | "uvec4" | "uint" | "uint2" | "uint3" | "uint4" | "umat2" | "umat3"
        | "umat4" => "uint",
        _ => return None,
    })
}

/// Wraps a comparison/logical argument of a known numeric constructor
/// (`vec3(a > b, 0.0, 1.0)` -> `vec3(float(a > b), …)`, `ivec2(a && b, …)`
/// through `int(…)`): constructor components are typed by the
/// constructor family, so a bool-producing comparison argument needs
/// the family cast. A KNOWN STRUCT constructor (`S(a > b, …)` for
/// `struct S { int x; … }`) is typed the same way per argument
/// POSITION: each argument converts through its field's family from
/// `struct_fields` (bool fields keep the bool form) instead of
/// staying a bare bool in a numeric field. Bare bool operands are
/// left to `wrap_bare_bool_operands_typed_depth`'s call-frame
/// handling (which knows the direct-argument shape); an argument
/// already wrapped in the family cast whole is left alone. Nested
/// constructors process innermost-out through the recursion
/// (depth-capped fail-soft).
fn wrap_numeric_ctor_comparison_args(
    s: &str,
    struct_fields: &StructFieldTypes,
    depth: usize,
) -> String {
    if depth >= 64 {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + 8);
    let mut last = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &s[start..i];
            let prev_sig = s[..start].trim_end().chars().next_back();
            // A member call (`s.vec2(`) is not a constructor.
            if prev_sig == Some('.') {
                continue;
            }
            let numeric_fam = numeric_ctor_conv(word);
            let struct_word_fields = if numeric_fam.is_none() {
                struct_fields.get(word)
            } else {
                None
            };
            if numeric_fam.is_none() && struct_word_fields.is_none() {
                continue;
            }
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= bytes.len() || bytes[j] != b'(' {
                continue;
            }
            let Some(close) = matching_close_paren(s, j) else {
                continue;
            };
            let inner = &s[j + 1..close];
            let processed = wrap_numeric_ctor_comparison_args(inner, struct_fields, depth + 1);
            let mut args: Vec<String> = Vec::new();
            for (arg_idx, arg) in split_top_level(&processed).iter().enumerate() {
                // Per-argument conversion family: the constructor
                // family for numeric ctors, the field's family for a
                // struct ctor at this position (`None` = struct-typed
                // field or missing position: leave the argument).
                let fam = match numeric_fam {
                    Some(f) => Some(f),
                    None => struct_word_fields
                        .and_then(|fl| fl.get(arg_idx))
                        .and_then(|(_, raw)| struct_field_conv(raw)),
                };
                let Some(fam) = fam.filter(|f| *f != "bool") else {
                    args.push(arg.to_string());
                    continue;
                };
                let trimmed = arg.trim();
                // Strip whole parens / negation runs to expose a
                // comparison core (`(a > b)`, `!(a < b)`).
                let mut core = trimmed;
                loop {
                    let before_len = core.len();
                    while core.starts_with('(')
                        && matching_close_paren(core, 0).is_some_and(|c| c == core.len() - 1)
                    {
                        core = core[1..core.len() - 1].trim();
                    }
                    while let Some(rest) = core.strip_prefix('!') {
                        if rest.starts_with('=') {
                            break;
                        }
                        core = rest.trim_start();
                    }
                    if core.len() == before_len {
                        break;
                    }
                }
                // The scalar cast itself (`float(a < b)` from an
                // earlier pass) is already the conversion: wrapping
                // its argument again double-wraps.
                let already = word == fam
                    || (trimmed.starts_with(&format!("{fam}("))
                        && call_spans_whole_expression(trimmed));
                if !already && has_top_level_comparison(core) {
                    let lead = arg.len() - arg.trim_start().len();
                    let trail = arg.len() - arg.trim_end().len();
                    args.push(format!(
                        "{}{fam}({trimmed}){}",
                        &arg[..lead],
                        &arg[arg.len() - trail.min(arg.len() - lead)..]
                    ));
                } else {
                    args.push(arg.to_string());
                }
            }
            out.push_str(&s[last..j + 1]);
            out.push_str(&args.join(","));
            out.push(')');
            last = close + 1;
            i = close + 1;
            continue;
        }
        i += 1;
    }
    out.push_str(&s[last..]);
    out
}

/// Element type spelling of an array-typed brace-init target with ONE
/// array dimension stripped (`S[2][3]` -> `S[2]`, `float[4]` ->
/// `float`): brace-init typing strips one dim per brace level, so a
/// multi-dim array-of-struct reaches its element struct type exactly
/// at the innermost brace. `None` when `tt` carries no `[…]` suffix.
fn strip_last_array_dim(tt: &str) -> Option<&str> {
    let t = tt.trim();
    if !t.ends_with(']') {
        return None;
    }
    let mut depth = 0i32;
    for (i, c) in t.char_indices().rev() {
        match c {
            ']' => depth += 1,
            '[' => {
                depth -= 1;
                if depth == 0 {
                    return Some(t[..i].trim_end());
                }
            }
            _ => {}
        }
    }
    None
}

/// Wraps a comparison/logical ELEMENT of a brace initializer
/// (`{a > b, 0.0}` -> `{float(a > b), 0.0}`) through its element's
/// conversion family: when the assignment target type is known
/// (`target_ty`), each element converts through its STRUCT FIELD's
/// family by position (a `bool` field keeps the bool form —
/// wrapping it `float(a > b)` made the initializer ill-typed),
/// nested braces recurse with the field's struct type, and an
/// array/scalar decl type repeats its family for every element.
/// Without a known target the caller's `conv` types every element
/// as before. A `bool` family keeps the bool form; an element
/// already wrapped whole in the family cast, or carrying a
/// top-level ternary (its condition must stay bool), is left alone.
/// Nested braces process per-element (depth-capped).
fn wrap_brace_init_comparison_elements(
    s: &str,
    conv: &str,
    struct_fields: &StructFieldTypes,
    target_ty: Option<&str>,
    depth: usize,
) -> String {
    if depth >= 64 || conv.is_empty() {
        return s.to_string();
    }
    // Element type spellings for THIS brace level: a known struct's
    // fields by position, a scalar/array decl type repeated, or none
    // (the caller's family types every element).
    let (elem_raws, repeat): (Vec<String>, bool) = match target_ty {
        // Array-of-struct (or multi-dim array) target: every element
        // of THIS brace is the element type with one dim stripped,
        // repeated — the nested-brace recursion then types each
        // element struct's fields by position.
        Some(tt) if strip_last_array_dim(tt).is_some() => {
            (vec![strip_last_array_dim(tt).unwrap().to_string()], true)
        }
        Some(tt) if struct_fields.contains_key(tt) => (
            struct_fields[tt]
                .iter()
                .map(|(_, raw)| raw.clone())
                .collect(),
            false,
        ),
        Some(tt) => (vec![tt.to_string()], true),
        None => (Vec::new(), false),
    };
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + 8);
    let mut last = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'{' {
            i += 1;
            continue;
        }
        // Matching close (brace depth only; strings/comments were
        // already blanked by the passes feeding this text).
        let mut brace_depth = 0i32;
        let mut close = None;
        for (off, &ch) in bytes[i..].iter().enumerate() {
            match ch {
                b'{' => brace_depth += 1,
                b'}' => {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        close = Some(i + off);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close) = close else {
            break;
        };
        let inner_raw = &s[i + 1..close];
        let mut elements: Vec<String> = Vec::new();
        for (elem_idx, elem) in split_top_level(inner_raw).into_iter().enumerate() {
            // This element's type spelling: by position for a struct
            // target, repeated for a scalar/array target.
            let raw: Option<&str> = elem_raws.get(elem_idx).map(|s| s.as_str()).or_else(|| {
                if repeat {
                    elem_raws.first().map(|s| s.as_str())
                } else {
                    None
                }
            });
            // Nested braces inside the element type by the element's
            // own (field) type.
            let elem =
                wrap_brace_init_comparison_elements(elem, conv, struct_fields, raw, depth + 1);
            let elem_conv = raw
                .and_then(|r| numeric_ctor_conv(r).or_else(|| struct_field_conv(r)))
                .unwrap_or(conv);
            let trimmed = elem.trim();
            let mut core = trimmed;
            loop {
                let before_len = core.len();
                while core.starts_with('(')
                    && matching_close_paren(core, 0).is_some_and(|c| c == core.len() - 1)
                {
                    core = core[1..core.len() - 1].trim();
                }
                while let Some(rest) = core.strip_prefix('!') {
                    if rest.starts_with('=') {
                        break;
                    }
                    core = rest.trim_start();
                }
                if core.len() == before_len {
                    break;
                }
            }
            let already = trimmed.starts_with(&format!("{elem_conv}("))
                && call_spans_whole_expression(trimmed);
            // A top-level ternary condition must stay bool: wrapping
            // the whole element would convert the condition too.
            let has_question = {
                let mut d = 0i32;
                let mut found = false;
                for ch in core.chars() {
                    match ch {
                        '(' | '[' | '{' => d += 1,
                        ')' | ']' | '}' => d -= 1,
                        '?' if d <= 0 => found = true,
                        _ => {}
                    }
                }
                found
            };
            if !already && elem_conv != "bool" && !has_question && has_top_level_comparison(core) {
                let lead = elem.len() - elem.trim_start().len();
                let trail = elem.len() - elem.trim_end().len();
                elements.push(format!(
                    "{}{elem_conv}({trimmed}){}",
                    &elem[..lead],
                    &elem[elem.len() - trail.min(elem.len() - lead)..]
                ));
            } else {
                elements.push(elem);
            }
        }
        out.push_str(&s[last..=i]);
        out.push_str(&elements.join(","));
        out.push('}');
        last = close + 1;
        i = close + 1;
    }
    out.push_str(&s[last..]);
    out
}

/// Wraps a bare known-bool operand that sits in arithmetic position
/// (`flag * 2.0`, `2.0 + flag`, a whole-rvalue `flag`/`(flag)`) in
/// `float(...)` (or the caller's target conversion). Inside a call only
/// arithmetic subexpressions convert (`f(flag * 2.0)`); the bare argument
/// itself (`f(flag)`) keeps its bool type. Shift/bitwise neighbours are
/// integral contexts and convert through `int(...)`. Inside an index
/// bracket a bare bool also converts to `int(...)` (`arr[flag]` ->
/// `arr[int(flag)]`). Logical/comparison operands, ternary conditions
/// and `!`-operands keep their bool form (handled by the other passes).
#[allow(dead_code)] // test/entry compat wrapper
fn wrap_bare_bool_operands(s: &str, bools: &HashSet<String>, conv: &str) -> String {
    wrap_bare_bool_operands_typed(s, bools, conv, &HashMap::new(), &HashMap::new())
}

fn wrap_bare_bool_operands_typed(
    s: &str,
    bools: &HashSet<String>,
    conv: &str,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
) -> String {
    wrap_bare_bool_operands_typed_depth(
        s,
        bools,
        conv,
        struct_fields,
        var_structs,
        None,
        0,
        &HashMap::new(),
    )
}
fn wrap_bare_bool_operands_typed_depth(
    s: &str,
    bools: &HashSet<String>,
    conv: &str,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    // Assignment-target type for brace-init elements (see
    // `convert_bool_rvalue_typed`): `None` outside the direct
    // rvalue conversion (rescans type elements by `conv` as before).
    brace_target: Option<&str>,
    depth: usize,
    type_aliases: &HashMap<String, String>,
) -> String {
    // Mutual recursion with `wrap_bool_chain_indices_conv_depth`
    // (extended-chain rescans): past the shared cap, fail soft to
    // the text unchanged instead of overflowing the stack.
    if depth >= 64 {
        return s.to_string();
    }
    #[derive(Clone, PartialEq)]
    enum Frame {
        /// Call frame: `Some((conversion, is_scalar_cast))` for a known
        /// numeric constructor (`vec2`/`ivec3`/`float`/… — its argument
        /// components are typed by the constructor family), `None` for
        /// a user/builtin call whose parameter types are unknown.
        Call(Option<(&'static str, bool)>),
        /// Struct-constructor frame (`S(flag, 1.0)`): per-field-position
        /// conversion families from `struct_fields` (declaration
        /// order), `None` for a field typed by another struct. The
        /// current argument index advances on commas at this frame.
        StructCall {
            fields: Vec<Option<&'static str>>,
            arg_index: usize,
        },
        Group,
        Bracket,
        /// A brace initializer (`{flag, 1.0}` after `=`, `,`, `{`, …):
        /// its elements convert like a numeric context of their own,
        /// per element type when the target type is known (`raws` =
        /// the enclosing struct's field type spellings by position,
        /// or a single repeated scalar/array element type; a `bool`
        /// element stays bool). The current element index advances
        /// on commas at this frame.
        BraceInit {
            raws: Vec<String>,
            repeat: bool,
            elem_index: usize,
        },
        /// Any other brace (function body, struct definition, …).
        Brace,
    }
    let bytes = s.as_bytes();
    let mut stack: Vec<Frame> = Vec::new();
    let mut out = String::with_capacity(s.len() + 8);
    let mut last = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                let prev_end = s[..i].trim_end().len();
                let mut cs = prev_end;
                while cs > 0 && (bytes[cs - 1].is_ascii_alphanumeric() || bytes[cs - 1] == b'_') {
                    cs -= 1;
                }
                let callee = &s[cs..prev_end];
                let is_call = !callee.is_empty();
                let info = numeric_ctor_conv(callee).map(|conv| {
                    (
                        conv,
                        matches!(callee, "float" | "int" | "uint" | "bool") && conv == callee,
                    )
                });
                // Struct constructor: its positional arguments are
                // typed by the struct's fields (declaration order),
                // so a bare bool arg for a numeric field converts
                // through that field's family (`S(flag)` for
                // `struct S { float x; }` -> `S(float(flag))`).
                let member_call = s[..cs].trim_end().ends_with('.');
                let struct_conv_fields = if is_call && info.is_none() && !member_call {
                    struct_fields.get(callee).map(|fl| {
                        fl.iter()
                            .map(|(_, raw)| struct_field_conv(raw))
                            .collect::<Vec<_>>()
                    })
                } else {
                    None
                };
                stack.push(if let Some(fields) = struct_conv_fields {
                    Frame::StructCall {
                        fields,
                        arg_index: 0,
                    }
                } else if is_call {
                    Frame::Call(info)
                } else {
                    Frame::Group
                });
                i += 1;
                continue;
            }
            b',' => {
                match stack.last_mut() {
                    Some(Frame::StructCall { arg_index, .. }) => {
                        *arg_index = arg_index.saturating_add(1);
                    }
                    Some(Frame::BraceInit { elem_index, .. }) => {
                        *elem_index = elem_index.saturating_add(1);
                    }
                    _ => {}
                }
                i += 1;
                continue;
            }
            b'[' => {
                stack.push(Frame::Bracket);
                i += 1;
                continue;
            }
            b'{' => {
                // Initializer brace: preceded by `=`, `,`, `{`, `[`,
                // `(`, `:` or the `return` keyword. A function-body /
                // struct-definition brace is a plain Brace frame.
                let before = s[..i].trim_end();
                let prev_ch = before.chars().next_back();
                let prev_word: String = before
                    .chars()
                    .rev()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                let is_init = prev_ch.is_none()
                    || matches!(prev_ch, Some('=' | ',' | '{' | '[' | '(' | ':'))
                    || prev_word == "return";
                if is_init {
                    // Element types for this brace: a nested brace
                    // takes its enclosing element's field type; the
                    // outermost brace takes the assignment target type.
                    let parent_raw = stack.iter().rev().find_map(|f| {
                        if let Frame::BraceInit {
                            raws,
                            repeat,
                            elem_index,
                        } = f
                        {
                            raws.get(*elem_index)
                                .or_else(|| repeat.then(|| raws.first()).flatten())
                                .cloned()
                        } else {
                            None
                        }
                    });
                    let (raws, repeat) = match parent_raw.as_deref().or(brace_target) {
                        // Array target: elements repeat the element type
                        // with one dim stripped (nested braces strip the
                        // next dim, innermost reaches the struct fields).
                        Some(tt) if strip_last_array_dim(tt).is_some() => {
                            (vec![strip_last_array_dim(tt).unwrap().to_string()], true)
                        }
                        Some(tt) if struct_fields.contains_key(tt) => (
                            struct_fields[tt]
                                .iter()
                                .map(|(_, raw)| raw.clone())
                                .collect::<Vec<String>>(),
                            false,
                        ),
                        Some(tt) => (vec![tt.to_string()], true),
                        None => (Vec::new(), false),
                    };
                    stack.push(Frame::BraceInit {
                        raws,
                        repeat,
                        elem_index: 0,
                    });
                } else {
                    stack.push(Frame::Brace);
                }
                i += 1;
                continue;
            }
            b')' => {
                if matches!(
                    stack.last(),
                    Some(Frame::Call(_) | Frame::Group | Frame::StructCall { .. })
                ) {
                    stack.pop();
                }
                i += 1;
                continue;
            }
            b']' => {
                if matches!(stack.last(), Some(Frame::Bracket)) {
                    stack.pop();
                }
                i += 1;
                continue;
            }
            b'}' => {
                if matches!(stack.last(), Some(Frame::BraceInit { .. } | Frame::Brace)) {
                    stack.pop();
                }
                i += 1;
                continue;
            }
            b'0'..=b'9' => {
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
                {
                    i += 1;
                }
                continue;
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let word = &s[start..i];
                // Extend over member/index chains (`arr[i]`, `v.x` over a bool
                // base); a call suffix disqualifies below.
                let mut chain_end = i;
                loop {
                    let mut j = chain_end;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'.' {
                        let mut k = j + 1;
                        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        let id_start = k;
                        while k < bytes.len()
                            && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_')
                        {
                            k += 1;
                        }
                        if k == id_start {
                            break;
                        }
                        chain_end = k;
                    } else if j < bytes.len() && bytes[j] == b'[' {
                        let mut depth = 0i32;
                        let mut close = None;
                        for (off, &ch) in bytes[j..].iter().enumerate() {
                            match ch {
                                b'[' => depth += 1,
                                b']' => {
                                    depth -= 1;
                                    if depth == 0 {
                                        close = Some(j + off + 1);
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        match close {
                            Some(c) => chain_end = c,
                            None => break,
                        }
                    } else {
                        break;
                    }
                }
                // Innermost non-grouping frame decides: inside an index
                // bracket (`arr[flag]`, `arr[(flag)]`) a bare bool converts
                // to `int(...)` (HLSL bool-to-int index; GLSL indices must
                // be integral) instead of the caller's target conversion.
                // Inside a call's arguments only the bare operand itself
                // is blocked (`f(flag)` keeps its bool argument type);
                // an arithmetic subexpression inside the arguments still
                // converts (`f(flag * 2.0)` -> `f(float(flag) * 2.0)`),
                // decided by the neighbour checks below.
                let (
                    in_call,
                    bracket_index,
                    ctor_info,
                    brace_init,
                    brace_elem_conv,
                    struct_ctor_conv,
                ) = {
                    let mut in_call = false;
                    let mut bracket_index = false;
                    let mut ctor_info: Option<(&'static str, bool)> = None;
                    let mut brace_init = false;
                    let mut brace_elem_conv: Option<&'static str> = None;
                    let mut struct_ctor_conv: Option<&'static str> = None;
                    for f in stack.iter().rev() {
                        match f {
                            Frame::Bracket => {
                                bracket_index = true;
                                break;
                            }
                            Frame::Call(info) => {
                                in_call = true;
                                ctor_info = *info;
                                break;
                            }
                            Frame::StructCall { fields, arg_index } => {
                                in_call = true;
                                struct_ctor_conv = fields.get(*arg_index).copied().flatten();
                                break;
                            }
                            Frame::BraceInit {
                                raws,
                                repeat,
                                elem_index,
                            } => {
                                brace_init = true;
                                // Per-element family from the element's
                                // raw type spelling (bool elements stay).
                                brace_elem_conv = raws
                                    .get(*elem_index)
                                    .or_else(|| repeat.then(|| raws.first()).flatten())
                                    .and_then(|raw| {
                                        numeric_ctor_conv(raw).or_else(|| struct_field_conv(raw))
                                    });
                                break;
                            }
                            Frame::Group | Frame::Brace => continue,
                        }
                    }
                    (
                        in_call,
                        bracket_index,
                        ctor_info,
                        brace_init,
                        brace_elem_conv,
                        struct_ctor_conv,
                    )
                };
                // A bare bool operand is a known-bool base (`flag`,
                // `flags[i]`) or a member chain whose final struct field
                // is bool-typed (`s.valid`, `arr[i].valid`): resolve the
                // whole chain from its base word via the struct-field
                // maps, never by the base name alone.
                let is_bool_chain = bools.contains(word)
                    || resolve_member_target_conv(&s[start..chain_end], struct_fields, var_structs)
                        == Some(Some("bool"));
                if !is_bool_chain {
                    // Descend into the chain instead of jumping it
                    // (`arr[flag]`, `arr[s.valid]`, `f(arr[flag])`): the
                    // base word is not itself a bool, but an index inside
                    // the chain may hold a bare bool operand — jumping
                    // the whole member chain here made the documented
                    // index conversion unreachable for non-bool bases,
                    // and left bool struct-field operands (`s.valid` in
                    // a numeric context) unconverted. `i` already sits
                    // at the end of the base word, so continuing lets the
                    // loop walk the `.`/`[` postfixes and process any
                    // bracket interior as its own operand.
                    continue;
                }
                let imm_next = s[chain_end..].trim_start().chars().next();
                if imm_next == Some('(') {
                    // A bool-RETURNING helper call (`isEnabled() * 2.0`)
                    // is a bool operand too: the name is in `bools`
                    // from its `bool isEnabled(...)` declaration. Wrap
                    // the CALL RESULT instead of disqualifying on the
                    // `(`: extend the chain over the balanced argument
                    // list (and any member/index postfix after it) and
                    // fall through to the neighbour checks. A bool
                    // variable can never be called, so a known-bool
                    // bare word followed by `(` is that declaration.
                    let bare_word = chain_end == i;
                    let call_close = if bare_word && bools.contains(word) {
                        let rest = &s[chain_end..];
                        let open = chain_end + (rest.len() - rest.trim_start().len());
                        matching_close_paren(s, open)
                    } else {
                        None
                    };
                    match call_close {
                        Some(close) => {
                            chain_end = close + 1;
                            // Postfix after the call (`f()[i]`, `f().x`).
                            loop {
                                let mut j = chain_end;
                                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                                    j += 1;
                                }
                                if j < bytes.len() && bytes[j] == b'.' {
                                    let mut k = j + 1;
                                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                                        k += 1;
                                    }
                                    let id_start = k;
                                    while k < bytes.len()
                                        && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_')
                                    {
                                        k += 1;
                                    }
                                    if k == id_start {
                                        break;
                                    }
                                    chain_end = k;
                                } else if j < bytes.len() && bytes[j] == b'[' {
                                    let mut depth = 0i32;
                                    let mut close2 = None;
                                    for (off, &ch) in bytes[j..].iter().enumerate() {
                                        match ch {
                                            b'[' => depth += 1,
                                            b']' => {
                                                depth -= 1;
                                                if depth == 0 {
                                                    close2 = Some(j + off + 1);
                                                    break;
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                    match close2 {
                                        Some(c) => chain_end = c,
                                        None => break,
                                    }
                                } else {
                                    break;
                                }
                            }
                        }
                        None => {
                            i = chain_end;
                            continue;
                        }
                    }
                }
                // Rescan any call/bracket interiors inside the extended
                // chain (`isEnabled(flag * 2.0)`, `flags[flag]`) before
                // the neighbour checks below jump over the chain: every
                // `continue` path emits this rescanned text instead of
                // leaving the interiors unscanned, and the wrapping
                // path wraps the rescanned chain.
                let extended_rescan = if chain_end > i {
                    Some(wrap_bool_chain_indices_conv_depth(
                        &s[start..chain_end],
                        bools,
                        conv,
                        struct_fields,
                        var_structs,
                        depth + 1,
                        type_aliases,
                    ))
                } else {
                    None
                };
                let before_trim = s[..start].trim_end();
                if before_trim.ends_with("&&") || before_trim.ends_with("||") {
                    if let Some(rescanned) = &extended_rescan {
                        out.push_str(&s[last..start]);
                        out.push_str(rescanned);
                        last = chain_end;
                    }
                    i = chain_end;
                    continue;
                }
                if s[chain_end..].trim_start().starts_with("&&")
                    || s[chain_end..].trim_start().starts_with("||")
                {
                    if let Some(rescanned) = &extended_rescan {
                        out.push_str(&s[last..start]);
                        out.push_str(rescanned);
                        last = chain_end;
                    }
                    i = chain_end;
                    continue;
                }
                if before_trim.ends_with('.') {
                    // Member name (`arr[0].flag` reached by descending into
                    // the bracket): the bool-name match is a field access,
                    // not a bare operand. Descend past this name only
                    // (`i` is already at its end) so a bracket after it
                    // (`s.items[s.valid]`) still converts its interior.
                    if let Some(rescanned) = &extended_rescan {
                        out.push_str(&s[last..start]);
                        out.push_str(rescanned);
                        last = chain_end;
                        i = chain_end;
                    }
                    continue;
                }
                // Neighbours skipping grouping parens.
                let mut n = chain_end;
                let mut next_closed_parens = 0usize;
                while n < bytes.len() && (bytes[n].is_ascii_whitespace() || bytes[n] == b')') {
                    if bytes[n] == b')' {
                        next_closed_parens += 1;
                    }
                    n += 1;
                }
                let next_ch = s[n..].chars().next();
                let mut p = start;
                while p > 0 && (bytes[p - 1].is_ascii_whitespace() || bytes[p - 1] == b'(') {
                    p -= 1;
                }
                let prev_ch = if p > 0 {
                    s[..p].chars().next_back()
                } else {
                    None
                };
                // Shift (`<<`/`>>`) and single `&`/`|` neighbours are
                // integral contexts, not comparisons/logical operators:
                // `flag << 2`, `mask = flag & 1` convert the bool operand
                // (to `int(...)`), while `<`/`<=`/`&&`/`||` operands stay
                // bool. The two-character forms must be told apart from
                // their comparison/logical spellings.
                let next_integral = s[n..].starts_with("<<")
                    || s[n..].starts_with(">>")
                    || next_ch == Some('^')
                    || ((next_ch == Some('&') || next_ch == Some('|'))
                        && !s[n..].starts_with("&&")
                        && !s[n..].starts_with("||"));
                let prev_integral = s[..p].ends_with("<<")
                    || s[..p].ends_with(">>")
                    || prev_ch == Some('^')
                    || ((prev_ch == Some('&') || prev_ch == Some('|'))
                        && !s[..p].ends_with("&&")
                        && !s[..p].ends_with("||"));
                let prev_arith = matches!(prev_ch, Some('*' | '/' | '+' | '-' | '%'));
                let next_arith = matches!(next_ch, Some('*' | '/' | '+' | '-' | '%'));
                let integral = prev_integral || next_integral;
                // Comparison/logical/ternary neighbours skip — except:
                // `f(x, flag * 2.0)` reads the comma as a guard neighbour
                // while the `*` makes this an arithmetic subexpression
                // that must convert, so an arithmetic/integral neighbour
                // on the other side rescues a prev-side guard (never a
                // next-side comparison: `flag < x` has no arithmetic
                // neighbour on the `<` side itself).
                // Direct bare argument of a known numeric constructor
                // (`vec2(flag, 1.0)`): the constructor family types the
                // argument, so a bare bool converts through it even
                // though a user-call bare argument stays bool. A scalar
                // cast (`float(flag)`) is already the conversion. A
                // direct element of a brace initializer (`{flag, 1.0}`)
                // converts through the caller's family likewise.
                let prev_sig_direct = s[..start].trim_end().chars().next_back();
                let next_sig_direct = s[chain_end..].trim_start().chars().next();
                let direct_ctor_arg = in_call
                    && ctor_info.is_some_and(|(_, is_cast)| !is_cast)
                    && matches!(prev_sig_direct, Some('(' | ','))
                    && matches!(next_sig_direct, Some(',' | ')'));
                // Direct struct-ctor argument for a numeric field
                // (`S(flag, …)`): the field family types the argument,
                // like a numeric constructor. A bool-typed field
                // keeps the bare bool (already its type).
                let direct_struct_arg = !bracket_index
                    && struct_ctor_conv.is_some_and(|f| f != "bool")
                    && matches!(prev_sig_direct, Some('(' | ','))
                    && matches!(next_sig_direct, Some(',' | ')'));
                // Direct brace element: a bool-typed element (struct
                // bool field / bool array) keeps its bool form; a
                // known numeric element family types it even under a
                // `bool` caller conversion; unknown elements keep the
                // caller's-family behaviour.
                let direct_brace_element = brace_init
                    && !bracket_index
                    && brace_elem_conv != Some("bool")
                    && (conv != "bool" || brace_elem_conv.is_some())
                    && matches!(prev_sig_direct, Some('{' | ','))
                    && matches!(next_sig_direct, Some(',' | '}'));
                let next_guarded =
                    matches!(next_ch, Some('<' | '>' | '=' | '?' | '!')) && !next_integral;
                let prev_guarded = matches!(
                    prev_ch,
                    Some('<' | '>' | '=' | '!' | ',' | '?' | ':' | '&' | '|')
                ) && !prev_integral
                    && !prev_arith
                    && !next_arith
                    && !next_integral;
                // A comparison operand inside a parenthesised comparison
                // stays bool even when an arithmetic operator follows the
                // closing paren: `(ready == flag) * 2.0` — the `*` is
                // outside the comparison group, so rescuing `flag` via
                // `next_arith` produced `ready == float(flag)`. The
                // comparison adjacency (`==`, `<`, …) on the prev side
                // (or the next-guarded comparison itself) decides.
                let prev_is_comparison = s[..p].ends_with("==")
                    || s[..p].ends_with("!=")
                    || s[..p].ends_with("<=")
                    || s[..p].ends_with(">=")
                    || matches!(prev_ch, Some('<' | '>'));
                let comparison_operand_guarded = prev_is_comparison && next_closed_parens > 0;
                if !direct_ctor_arg
                    && !direct_struct_arg
                    && !direct_brace_element
                    && (next_guarded || prev_guarded || comparison_operand_guarded)
                {
                    if let Some(rescanned) = &extended_rescan {
                        out.push_str(&s[last..start]);
                        out.push_str(rescanned);
                        last = chain_end;
                    }
                    i = chain_end;
                    continue;
                }
                let whole = p == 0 && s[n..].trim().is_empty();
                // Index position is convertible on its own (the guards
                // above already excluded logical/comparison/ternary
                // operands, which must stay bool). Inside a call only an
                // arithmetic/integral subexpression converts — the bare
                // argument itself stays bool.
                let convertible = if bracket_index {
                    true
                } else if direct_ctor_arg || direct_struct_arg || direct_brace_element {
                    true
                } else if in_call {
                    prev_arith || next_arith || integral
                } else {
                    whole || prev_arith || next_arith || integral
                };
                if !convertible {
                    if let Some(rescanned) = &extended_rescan {
                        out.push_str(&s[last..start]);
                        out.push_str(rescanned);
                        last = chain_end;
                    }
                    i = chain_end;
                    continue;
                }
                out.push_str(&s[last..start]);
                out.push_str(if bracket_index {
                    "int"
                } else if direct_struct_arg {
                    struct_ctor_conv.unwrap_or(conv)
                } else if direct_ctor_arg {
                    ctor_info.map(|(c, _)| c).unwrap_or(conv)
                } else if direct_brace_element {
                    brace_elem_conv.unwrap_or(conv)
                } else if let Some(fam) = struct_ctor_conv.filter(|f| *f != "bool") {
                    // Arithmetic bool operand inside a struct-ctor
                    // argument (`S(flag * 2.0)` for an `int` field):
                    // the operand converts through the FIELD family,
                    // not the outer assignment default (which would
                    // type it `float(...)` into an int/uint field).
                    fam
                } else if integral && conv != "uint" {
                    "int"
                } else {
                    conv
                });
                out.push('(');
                match &extended_rescan {
                    Some(rescanned) => out.push_str(rescanned),
                    None => out.push_str(&wrap_bool_chain_indices_conv_depth(
                        &s[start..chain_end],
                        bools,
                        "float",
                        struct_fields,
                        var_structs,
                        depth + 1,
                        type_aliases,
                    )),
                }
                out.push(')');
                last = chain_end;
                i = chain_end;
                continue;
            }
            _ => {
                i += 1;
            }
        }
    }
    out.push_str(&s[last..]);
    out
}

/// `cond ? a : b` where `cond` is a bare identifier (or a parenthesised /
/// member / indexed operand): HLSL accepts a float or int condition, GLSL
/// needs a bool, so `outside ? a : b` becomes `bool(outside) ? a : b` (and
/// `(flag) ?`, `v.x ?`, `arr[i] ?` likewise, parens preserved).
/// Compound logical ternary conditions (`(outside && ready) ? a : b`,
/// `outside && ready ? a : b`): every float/int operand of the
/// `&&`/`||` chain becomes `bool(...)`. The identifier regex pass
/// only wraps a single trailing operand (and leaves a parenthesised
/// compound untouched entirely — its trailing `)` unbalances the
/// operand split), so the full condition segment before each `?` is
/// converted here, operand by operand. Already-bool operands
/// (comparisons, known bools, literals, calls) keep their form.
fn compound_logical_ternary_condition_bool(line: &str, bools: &HashSet<String>) -> String {
    fn split_logical(s: &str) -> (Vec<String>, Vec<&'static str>) {
        let bytes = s.as_bytes();
        let (mut parts, mut ops) = (Vec::new(), Vec::new());
        let (mut depth_paren, mut depth_bracket, mut start) = (0i32, 0i32, 0usize);
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'(' => depth_paren += 1,
                b')' => depth_paren -= 1,
                b'[' => depth_bracket += 1,
                b']' => depth_bracket -= 1,
                b'&' | b'|'
                    if depth_paren <= 0
                        && depth_bracket <= 0
                        && bytes.get(i + 1) == Some(&bytes[i]) =>
                {
                    parts.push(s[start..i].trim().to_string());
                    ops.push(if bytes[i] == b'&' { "&&" } else { "||" });
                    i += 2;
                    start = i;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        parts.push(s[start..].trim().to_string());
        (parts, ops)
    }
    fn simple_chain_base(core: &str) -> Option<String> {
        let bytes = core.as_bytes();
        let mut i = 0usize;
        let skip_ws = |i: &mut usize| {
            while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
                *i += 1;
            }
        };
        let ident = |i: &mut usize| -> Option<String> {
            skip_ws(i);
            let start = *i;
            if *i >= bytes.len() || !(bytes[*i].is_ascii_alphabetic() || bytes[*i] == b'_') {
                return None;
            }
            while *i < bytes.len() && (bytes[*i].is_ascii_alphanumeric() || bytes[*i] == b'_') {
                *i += 1;
            }
            Some(core[start..*i].to_string())
        };
        let base = ident(&mut i)?;
        loop {
            skip_ws(&mut i);
            if i >= bytes.len() {
                return Some(base);
            }
            match bytes[i] {
                b'.' => {
                    i += 1;
                    ident(&mut i)?;
                }
                b'[' => {
                    let mut depth = 0i32;
                    let mut closed = false;
                    while i < bytes.len() {
                        match bytes[i] {
                            b'[' => depth += 1,
                            b']' => {
                                depth -= 1;
                                if depth == 0 {
                                    closed = true;
                                    i += 1;
                                    break;
                                }
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                    if !closed {
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }
    /// Leading `!` run of an operand: `(negations, rest)`. `!=` is a
    /// comparison, not a negation, and ends the run before it.
    fn strip_negation_run(s: &str) -> Option<(String, &str)> {
        let mut rest = s.trim_start();
        let mut negs = String::new();
        while let Some(r) = rest.strip_prefix('!') {
            if r.starts_with('=') {
                break;
            }
            negs.push('!');
            rest = r.trim_start();
        }
        if negs.is_empty() {
            None
        } else {
            Some((negs, rest.trim()))
        }
    }
    /// Whether `s` (one logical operand, parens/negations allowed) is
    /// already bool-typed: a literal, a comparison/logical group, a
    /// negation of a bool operand, a `bool(...)` cast, or a simple
    /// chain over a known-bool base.
    fn operand_is_bool_producing(s: &str, bools: &HashSet<String>) -> bool {
        operand_is_bool_producing_depth(s, bools, 0)
    }
    fn operand_is_bool_producing_depth(s: &str, bools: &HashSet<String>, depth: usize) -> bool {
        // Negation-run recursion is one frame per `!`: a crafted
        // thousands-deep run overflowed the stack. Past the cap,
        // fail soft to "not bool-producing" (the caller wraps).
        if depth >= 64 {
            return false;
        }
        let mut t = s.trim();
        loop {
            t = t.trim_start();
            if t.starts_with('(') && matching_close_paren(t, 0).is_some_and(|c| c == t.len() - 1) {
                t = t[1..t.len() - 1].trim();
            } else {
                break;
            }
        }
        if matches!(t, "true" | "false") || has_top_level_comparison(t) {
            return true;
        }
        // Top-level `&&`/`||` inside the (unwrapped) operand: bool result.
        {
            let b = t.as_bytes();
            let (mut depth, mut i) = (0i32, 0usize);
            while i < b.len() {
                match b[i] {
                    b'(' | b'[' | b'{' => depth += 1,
                    b')' | b']' | b'}' => depth -= 1,
                    b'&' | b'|' if depth <= 0 && b.get(i + 1) == Some(&b[i]) => {
                        return true;
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        if let Some((_, rest)) = strip_negation_run(t) {
            return operand_is_bool_producing_depth(rest, bools, depth + 1);
        }
        if whole_call_callee(t) == Some("bool") {
            return true;
        }
        simple_chain_base(t).is_some_and(|base| bools.contains(&base))
    }
    /// First identifier of a whole-expression call (`f(..)`, `obj.f(..)`,
    /// `float(..)`): the callee chain (identifiers, members, indexes)
    /// must be followed by a parenthesised argument list whose close
    /// paren ends the expression.
    fn whole_call_callee(s: &str) -> Option<&str> {
        let bytes = s.as_bytes();
        let mut i = 0usize;
        let skip_ws = |i: &mut usize| {
            while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
                *i += 1;
            }
        };
        skip_ws(&mut i);
        let start = i;
        if i >= bytes.len() || !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            return None;
        }
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let callee = &s[start..i];
        loop {
            skip_ws(&mut i);
            if i >= bytes.len() {
                return None;
            }
            match bytes[i] {
                b'.' => {
                    i += 1;
                    skip_ws(&mut i);
                    let id_start = i;
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    if i == id_start {
                        return None;
                    }
                }
                b'[' => {
                    let mut depth = 0i32;
                    let mut closed = false;
                    while i < bytes.len() {
                        match bytes[i] {
                            b'[' => depth += 1,
                            b']' => {
                                depth -= 1;
                                if depth == 0 {
                                    closed = true;
                                    i += 1;
                                    break;
                                }
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                    if !closed {
                        return None;
                    }
                }
                b'(' => {
                    return matching_close_paren(s, i)
                        .filter(|&c| c == s.trim_end().len() - 1)
                        .map(|_| callee);
                }
                _ => return None,
            }
        }
    }
    fn convert_operand(part: &str, bools: &HashSet<String>) -> String {
        convert_operand_depth(part, bools, 0)
    }
    fn convert_operand_depth(part: &str, bools: &HashSet<String>, depth: usize) -> String {
        // Nested logical groups recurse one level per nesting; cap the
        // depth so a crafted nest fails soft (operand left verbatim).
        if depth > 32 {
            return part.trim().to_string();
        }
        let trimmed = part.trim();
        let (mut lead, mut trail, mut core) = (String::new(), String::new(), trimmed);
        loop {
            core = core.trim_start();
            match core.strip_prefix('(') {
                Some(rest)
                    if matching_close_paren(core, 0).is_some_and(|c| c == core.len() - 1) =>
                {
                    lead.push('(');
                    core = rest.trim_end();
                    if let Some(without) = core.strip_suffix(')') {
                        trail.insert(0, ')');
                        core = without;
                    }
                }
                _ => break,
            }
        }
        let core = core.trim();
        if core.is_empty() || matches!(core, "true" | "false") {
            return trimmed.to_string();
        }
        // Nested logical group (`(a && b)`, `a && (b || c)` as one operand
        // of the outer chain): recurse into the group so its operands
        // convert too, instead of leaving the whole group verbatim.
        // This runs before the comparison bail-out below (a group like
        // `a && b > 0` converts per operand: the comparison stays, the
        // bare operand wraps).
        {
            let (lparts, lops) = split_logical(core);
            if lparts.len() >= 2 {
                let converted: Vec<String> = lparts
                    .iter()
                    .map(|p| convert_operand_depth(p, bools, depth + 1))
                    .collect();
                let mut joined = String::new();
                for (idx, piece) in converted.iter().enumerate() {
                    if idx > 0 {
                        joined.push_str(&format!(" {} ", lops[idx - 1]));
                    }
                    joined.push_str(piece);
                }
                return format!("{lead}{joined}{trail}");
            }
        }
        if has_top_level_comparison(core) {
            return trimmed.to_string();
        }
        // Negated operand (`!h`, `!f(x)`, `!(h)`): `!` on a float/int is
        // invalid GLSL, so the inner operand converts first
        // (`!bool(h)`); a negation of an already-bool operand stays.
        if let Some((negs, rest)) = strip_negation_run(core) {
            // A negated nested logical group (`!(a && b)`): convert the
            // inner operands first; the converted group is bool, so the
            // negation stays bare.
            let converted_rest = convert_operand_depth(rest, bools, depth + 1);
            if converted_rest != rest {
                return format!("{lead}{negs}{converted_rest}{trail}");
            }
            if operand_is_bool_producing(rest, bools) {
                return trimmed.to_string();
            }
            return format!("{lead}{negs}bool({rest}){trail}");
        }
        // Call/cast operand (`f(x)`, `obj.f(x)`, `float(h)` — including a
        // cast whose inner negation a prior pass already converted,
        // `float(!bool(h))`): the whole call is the operand, so wrap it
        // in `bool(...)` unless it already is a `bool(...)` cast. The
        // simple-chain check below cannot see past the call's `(`.
        if whole_call_callee(core).is_some_and(|callee| callee != "bool") {
            return format!("{lead}bool({core}){trail}");
        }
        let Some(base) = simple_chain_base(core) else {
            return trimmed.to_string();
        };
        if bools.contains(&base) {
            trimmed.to_string()
        } else {
            format!("{lead}bool({core}){trail}")
        }
    }
    // Start index of the condition segment ending at the `?` at `q`:
    // walk back balancing brackets to a statement/branch boundary.
    fn condition_start(line: &str, q: usize) -> usize {
        let bytes = line.as_bytes();
        let (mut depth_paren, mut depth_bracket) = (0i32, 0i32);
        let mut i = q;
        while i > 0 {
            i -= 1;
            let top = depth_paren <= 0 && depth_bracket <= 0;
            // `return` is a boundary too: in `return a && b ? …` the
            // condition starts after the keyword, otherwise the segment
            // includes `return a` as its first operand and that operand
            // never converts.
            if top
                && bytes[i..].starts_with(b"return")
                && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
                && bytes
                    .get(i + 6)
                    .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
            {
                return i + 6;
            }
            match bytes[i] {
                b')' => depth_paren += 1,
                b']' => depth_bracket += 1,
                b'(' => {
                    if depth_paren > 0 {
                        depth_paren -= 1;
                    } else {
                        return i + 1;
                    }
                }
                b'[' => {
                    if depth_bracket > 0 {
                        depth_bracket -= 1;
                    } else {
                        return i + 1;
                    }
                }
                b';' | b',' | b'{' | b'}' | b':' | b'?' if top => return i + 1,
                b'=' if top => {
                    let prev = (i > 0).then(|| bytes[i - 1]);
                    let next_is_eq = bytes.get(i + 1) == Some(&b'=');
                    if !next_is_eq && !matches!(prev, Some(b'<' | b'>' | b'=' | b'!')) {
                        return i + 1;
                    }
                }
                _ => {}
            }
        }
        0
    }

    let mut out = line.to_string();
    let mut search_from = 0usize;
    while let Some(rel) = out[search_from..].find('?') {
        let q = search_from + rel;
        let start = condition_start(&out, q);
        let segment = &out[start..q];
        let trim_start = segment.len() - segment.trim_start().len();
        let trim_end = segment.trim_end().len();
        let core = segment[trim_start..trim_end].trim();
        // Unwrap whole-paren layers around the whole condition.
        let (mut lead, mut trail, mut inner) = (String::new(), String::new(), core);
        loop {
            let t = inner.trim_start();
            if t.starts_with('(') && matching_close_paren(t, 0).is_some_and(|c| c == t.len() - 1) {
                lead.push('(');
                trail.insert(0, ')');
                inner = t[1..t.len() - 1].trim();
            } else {
                break;
            }
        }
        let (parts, ops) = split_logical(inner);
        if parts.len() >= 2 {
            let converted: Vec<String> = parts.iter().map(|p| convert_operand(p, bools)).collect();
            let mut joined = String::new();
            for (idx, part) in converted.iter().enumerate() {
                if idx > 0 {
                    joined.push_str(&format!(" {} ", ops[idx - 1]));
                }
                joined.push_str(part);
            }
            let rebuilt = format!("{lead}{joined}{trail}");
            if rebuilt != core {
                let seg_start = start + trim_start;
                let seg_end = start + trim_end;
                out = format!(
                    "{}{}{}{}",
                    &out[..seg_start],
                    rebuilt,
                    &out[seg_end..q],
                    &out[q..]
                );
                search_from = seg_start + rebuilt.len() + 1;
                continue;
            }
        }
        search_from = q + 1;
    }
    out
}

/// Bounds `(core_start, core_end)` of the ternary condition operand
/// ending at the `?` at `q` when that operand is a member/index
/// chain containing a NESTED index (`strength[idx[0]]`): the regex
/// operand pattern in [`ternary_condition_bool`] (`\[[^\]]*\]`)
/// closes at the inner `]` and never matches these. Balanced
/// backward scan over the trailing postfix chain; grouping-paren
/// counts must balance and the preceding context must be one the
/// regex pass accepts (assignment/return/logical/grouping/…).
fn nested_index_condition_bounds(s: &str, q: usize) -> Option<(usize, usize)> {
    let b = s.as_bytes();
    let mut end = q;
    let mut trailing = 0usize;
    loop {
        while end > 0 && b[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        if end > 0 && b[end - 1] == b')' {
            trailing += 1;
            end -= 1;
        } else {
            break;
        }
    }
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut pos = end;
    let mut nested = false;
    loop {
        while pos > 0 && b[pos - 1].is_ascii_whitespace() {
            pos -= 1;
        }
        if pos == 0 {
            return None;
        }
        if b[pos - 1] == b']' {
            let mut depth = 0i32;
            let mut open = None;
            let mut i = pos;
            while i > 0 {
                i -= 1;
                match b[i] {
                    b']' => depth += 1,
                    b'[' => {
                        depth -= 1;
                        if depth == 0 {
                            open = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let open = open?;
            if s[open + 1..pos].contains('[') {
                nested = true;
            }
            pos = open;
            continue;
        }
        if is_ident(b[pos - 1]) {
            while pos > 0 && is_ident(b[pos - 1]) {
                pos -= 1;
            }
            let mut p = pos;
            while p > 0 && b[p - 1].is_ascii_whitespace() {
                p -= 1;
            }
            if p > 0 && b[p - 1] == b'.' {
                pos = p - 1;
                continue;
            }
            break;
        }
        return None;
    }
    if !nested {
        return None;
    }
    // Leading grouping parens (a call/index paren ends the run).
    let mut lead = 0usize;
    let mut core_start = pos;
    loop {
        let mut p = core_start;
        while p > 0 && b[p - 1].is_ascii_whitespace() {
            p -= 1;
        }
        if p == 0 || b[p - 1] != b'(' {
            break;
        }
        let mut u = p - 1;
        while u > 0 && b[u - 1].is_ascii_whitespace() {
            u -= 1;
        }
        if u > 0 && (is_ident(b[u - 1]) || b[u - 1] == b']' || b[u - 1] == b')') {
            break;
        }
        lead += 1;
        core_start = p - 1;
    }
    if lead != trailing {
        return None;
    }
    // Context before the operand (mirrors the regex pass's prefixes).
    let before = s[..core_start].trim_end();
    let context_ok = before.is_empty()
        || before.ends_with("&&")
        || before.ends_with("||")
        || ["return", "else", "do"].iter().any(|kw| {
            before.strip_suffix(kw).is_some_and(|head| {
                head.chars()
                    .next_back()
                    .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
            })
        })
        || (before.ends_with('=')
            && before[..before.len() - 1]
                .trim_end()
                .chars()
                .next_back()
                .is_some_and(|c| !matches!(c, '<' | '>' | '=' | '!')))
        || matches!(
            before.chars().next_back(),
            Some('(' | '[' | ',' | ':' | '?' | ';' | '{' | '}')
        );
    context_ok.then_some((core_start, end))
}

/// Wraps nested-index ternary conditions the regex operand pass
/// cannot match (`x = strength[idx[0]] ? a : b` →
/// `x = bool(strength[idx[0]]) ? a : b`). Non-nested operands are
/// left for the regex pass.
fn wrap_nested_index_ternary_conditions(line: &str, bools: &HashSet<String>) -> String {
    let mut out = line.to_string();
    let mut search_from = 0usize;
    while let Some(rel) = out[search_from..].find('?') {
        let q = search_from + rel;
        match nested_index_condition_bounds(&out, q) {
            Some((core_start, core_end)) => {
                let core = out[core_start..core_end].trim();
                if bools.contains(core) || matches!(core, "true" | "false") {
                    search_from = q + 1;
                    continue;
                }
                out = format!(
                    "{}bool({}){}",
                    &out[..core_start],
                    &out[core_start..core_end],
                    &out[core_end..]
                );
                search_from = q + 6;
            }
            None => search_from = q + 1,
        }
    }
    out
}

fn ternary_condition_bool(line: &str, bools: &HashSet<String>) -> String {
    // The assignment alternative consumes one char before `=` (which may be the last
    // char of the LHS) and refuses `<`, `>`, `=` and `!` there, so the `=` of a
    // comparison (`a <= flag ? ...`, `a == flag ? ...`) is never read as an assignment
    // prefix and the condition is not wrongly wrapped (Rust regex has no lookbehind).
    // The bracket-context alternative must not offer a bare `=` either: it matched
    // the `=` of `<=`/`==` (context char `=`, then the operand name), wrapping a
    // comparison operand as `bool(flag)` in `a <= flag ? ...`. Assignment contexts
    // are covered by the `[^<>=!]\s*=\s*` alternative, which refuses to read a
    // comparison's `=` as an assignment.
    let ternary = re!(
        r"(^\s*|[^<>=!]\s*=\s*|[(,:?\[;{}]\s*|\breturn\s+|\belse\s+|\bdo\s+|&&\s*|\|\|\s*)(\(*\s*[A-Za-z_]\w*(?:\s*\.\s*\w+|\s*\[[^\]]*\])*\s*\)*)(\s*\?)"
    );
    // Nested-index conditions first (`strength[idx[0]] ?`): the
    // regex index alternative closes at the inner `]`, so those
    // operands are wrapped by the balanced backward scan instead.
    let nested_wrapped = wrap_nested_index_ternary_conditions(line, bools);
    let base = ternary
        .replace_all(&nested_wrapped, |c: &regex::Captures| {
            // Split the operand into grouping parens and the core expression.
            // Unbalanced parens mean the trailing `)` belonged to an enclosing
            // call/context (`f(flag) ? …` — the call result is the condition,
            // not `flag`): leave the match untouched.
            let operand = c[2].trim();
            let (mut leading, mut core) = (String::new(), operand);
            loop {
                core = core.trim_start();
                match core.strip_prefix('(') {
                    Some(rest) => {
                        leading.push('(');
                        core = rest;
                    }
                    None => break,
                }
            }
            let (mut trailing, mut core) = (String::new(), core.trim_end());
            loop {
                match core.strip_suffix(')') {
                    Some(rest) => {
                        trailing.insert(0, ')');
                        core = rest.trim_end();
                    }
                    None => break,
                }
            }
            if leading.len() != trailing.len() {
                return c[0].to_string();
            }
            let core = core.trim();
            if bools.contains(core) || matches!(core, "true" | "false") {
                c[0].to_string()
            } else {
                // The operand's trailing `\s*` may have absorbed the space
                // before `?`; restore it so `bool(x) ?` keeps its spacing.
                let suffix = if !c[3].starts_with(char::is_whitespace)
                    && c[2].ends_with(char::is_whitespace)
                {
                    format!(" {}", &c[3])
                } else {
                    c[3].to_string()
                };
                format!("{}{leading}bool({core}){trailing}{suffix}", &c[1])
            }
        })
        .into_owned();
    // Compound logical conditions: convert every operand of a
    // `&&`/`||` chain (the identifier pass above wraps at most the
    // trailing operand, and nothing of a parenthesised compound).
    let base = compound_logical_ternary_condition_bool(&base, bools);
    // Bare call conditions (`outside(f(x)) ? …` is the outer call,
    // `f(x) ? a : b` here): the identifier pass above leaves a call result
    // alone (its operand regex stops at the call's `(`), but a float/int
    // returning callee is not a GLSL condition. `bool(call)` is valid for
    // float/int/bool returns, so wrap a call that is the whole condition
    // segment (preceded by an assignment/return/logical/grouping context
    // and followed by `?`). Constructor calls already converting to bool
    // (`bool(...)`) and larger condition expressions are left alone.
    let s = base;
    let bytes = s.as_bytes();
    let mut wraps: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let name = &s[start..i];
        if matches!(name, "bool" | "if" | "while" | "for" | "switch" | "return") {
            continue;
        }
        // Not a member call (`obj.f(x) ?`): the bare-call rule only.
        if start > 0 && s[..start].trim_end().ends_with('.') {
            continue;
        }
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= bytes.len() || bytes[j] != b'(' {
            continue;
        }
        let Some(close) = matching_close_paren(&s, j) else {
            continue;
        };
        // Parenthesised condition (`(f(y)) ? …`): the call's own `)` is not
        // followed by `?`, its grouping `)`s are. Count grouping `(`s right
        // before the callee (a `(` preceded by an identifier character is a
        // call paren like `outside(`, not grouping) and skip that many `)`
        // after the call before looking for `?`.
        let mut grouping = 0usize;
        {
            let mut idx = start;
            loop {
                let before = s[..idx].trim_end();
                if !before.ends_with('(') {
                    break;
                }
                let open = before.len() - 1;
                let prev = s[..open].trim_end().chars().next_back();
                if prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                    break;
                }
                grouping += 1;
                idx = open;
            }
        }
        let mut after = close + 1;
        let mut skipped = 0usize;
        while skipped < grouping {
            let rest = s[after..].trim_start();
            if !rest.starts_with(')') {
                break;
            }
            skipped += 1;
            after = s.len() - rest.len() + 1;
        }
        if skipped < grouping {
            continue;
        }
        let next = s[after..].trim_start().chars().next();
        if next != Some('?') {
            continue;
        }
        let before = s[..start].trim_end();
        let context_ok = before.is_empty()
            || before.ends_with(['(', ',', ':', '?', '[', ';', '{', '}'])
            || before.ends_with("&&")
            || before.ends_with("||")
            || ((before.ends_with("else") || before.ends_with("do"))
                && before[..before.len() - if before.ends_with("else") { 4 } else { 2 }]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_')))
            || (before.ends_with('=')
                && !before[..before.len() - 1].ends_with(['<', '>', '=', '!']))
            || (before.ends_with("return")
                && before[..before.len() - 6]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_')));
        if !context_ok {
            continue;
        }
        wraps.push((start, close + 1));
        i = close + 1;
    }
    if wraps.is_empty() {
        return s;
    }
    let mut out = String::with_capacity(s.len() + wraps.len() * 6);
    let mut last = 0usize;
    for (a, b) in wraps {
        out.push_str(&s[last..a]);
        out.push_str("bool(");
        out.push_str(&s[a..b]);
        out.push(')');
        last = b;
    }
    out.push_str(&s[last..]);
    out
}

/// `for (int i = -radius; i <= radius; ...)` where the bounds are floats: HLSL converts them
/// implicitly, GLSL does not, so the initialiser and the compared bound get an `int(...)`.
#[allow(dead_code)]
fn for_loop_int_bounds(line: &str) -> String {
    for_loop_int_bounds_typed(
        line,
        &std::collections::HashMap::new(),
        &std::collections::HashMap::new(),
    )
}

/// Typed variant: `decl_types` (name -> conversion family) resolves
/// predeclared loop variables (`int i; for (i = lo; …)`) declared on
/// earlier lines; init-less headers (`for (int i; …)`) carry their type
/// in the header itself.
fn for_loop_int_bounds_typed(
    line: &str,
    decl_types: &std::collections::HashMap<String, &'static str>,
    type_aliases: &HashMap<String, String>,
) -> String {
    for_loop_int_bounds_typed_depth(line, decl_types, type_aliases, 0)
}

#[allow(clippy::too_many_arguments)]
fn for_loop_int_bounds_typed_depth(
    line: &str,
    decl_types: &std::collections::HashMap<String, &'static str>,
    type_aliases: &HashMap<String, String>,
    depth: usize,
) -> String {
    // Fail-soft per-segment recursion cap (64): the per-`for` recursion
    // is one frame per segment on the line, so a crafted line with
    // thousands of loop segments overflowed the stack. Past the cap
    // the rest of the line stays verbatim.
    if depth >= 64 {
        return line.to_string();
    }
    // Capture the whole condition (not just `var op bound`): a parenthesised
    // (`(i <= r)`, `((i <= r))`) or flipped (`r >= i`) first comparison never
    // matched the old `var op bound` shape and escaped conversion entirely.
    // `wrap_var_comparisons_preserving_parens` normalises every segment's
    // comparison sides (either orientation, parens preserved).
    // The prefix carries anything before the `for` on the line (a `{`, `;`,
    // `)`, `else`, …) verbatim, so a mid-line loop converts too; the old
    // `^\s*for` anchoring missed every loop not at line start.
    let Some(fm) = re!(r"\bfor\s*\(").find(line) else {
        return line.to_string();
    };
    let prefix = &line[..fm.end()];
    let open = fm.end() - 1;
    let Some(close) = matching_close_paren(line, open) else {
        // Unclosed header: keep scanning after this `for (` for a
        // later well-formed loop on the same line.
        return format!(
            "{}{}",
            &line[..fm.end()],
            for_loop_int_bounds_typed_depth(&line[fm.end()..], decl_types, type_aliases, depth + 1)
        );
    };
    let header = &line[open + 1..close];
    // Split the header at its two top-level `;` (init/condition/increment);
    // semicolons inside nested parens/brackets/braces are not separators.
    let mut clauses: Vec<&str> = Vec::new();
    {
        let mut depth = 0i32;
        let mut start = 0usize;
        for (i, ch) in header.char_indices() {
            match ch {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                ';' if depth == 0 => {
                    clauses.push(&header[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        clauses.push(&header[start..]);
    }
    if clauses.len() != 3 {
        // Malformed header: emit this `for` segment verbatim and keep
        // scanning the rest of the line — a later well-formed loop
        // must still convert.
        return format!(
            "{}{}",
            &line[..close + 1],
            for_loop_int_bounds_typed_depth(
                &line[close + 1..],
                decl_types,
                type_aliases,
                depth + 1
            )
        );
    }
    let (init_clause, condition_clause, incr_clause) = (clauses[0], clauses[1], clauses[2]);
    let init_t = init_clause.trim();
    fn leading_ident<'a>(s: &'a str) -> Option<(&'a str, &'a str)> {
        let end = s
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(s.len());
        if end == 0 {
            None
        } else {
            Some((&s[..end], &s[end..]))
        }
    }
    // Resolve (loop var, conversion, init RHS if an assignment form).
    // `uint` loops convert bounds through `uint(...)` exactly like `int`
    // loops through `int(...)` (a float bound compared against a uint
    // loop variable is just as invalid GLSL).
    let predeclared_conv = |var: &str| -> Option<&'static str> {
        if let Some(conv) = decl_types.get(var).copied() {
            if matches!(conv, "int" | "uint") {
                return Some(conv);
            }
        }
        // Same-line predeclaration (`int i; for (i = lo; …)`); an
        // alias spelling (`myint i; …`) counts by its canonical type.
        let alias_alt = alias_alt_suffix(type_aliases, |r| matches!(r, "int" | "uint"));
        let pat = Regex::new(&format!(
            r"\b(int|uint{alias_alt})\s+{}\b",
            regex::escape(var)
        ))
        .ok()?;
        pat.captures_iter(&line[..fm.start()]).last().map(|c| {
            if resolve_typedef_alias(&c[1], type_aliases) == "uint" {
                "uint"
            } else {
                "int"
            }
        })
    };
    enum InitForm<'a> {
        // `int i = <rhs>` / `i = <rhs>` (rhs kept for grouped wrapping).
        Assign { var: String, rhs: &'a str },
        // `int i` / `i` (no initializer to wrap).
        Bare { var: String, text: String },
    }
    let form: InitForm;
    let conv: &'static str;
    let ty_tok: Option<&str>;
    // Strip precision qualifiers at the init head (`highp int i = …`):
    // the bare `int`/`uint` match fell through to the predeclared-var
    // path, looked up a bogus `highp` variable there, and left the loop
    // unconverted.
    let init_head = {
        let mut head = init_t;
        loop {
            let word = head.split_whitespace().next().unwrap_or("");
            if matches!(word, "highp" | "mediump" | "lowp") && head.len() > word.len() {
                head = head[word.len()..].trim_start();
            } else {
                break head;
            }
        }
    };
    // Initiating type token: canonical `int`/`uint`, or a typedef
    // alias resolving to one (`for (myint i = lo; …)`); the authored
    // token is kept in the rebuilt init, bounds convert through the
    // canonical family.
    let init_ty: Option<(&str, &'static str)> = leading_ident(init_head).and_then(|(tok, rest)| {
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        match resolve_typedef_alias(tok, type_aliases).as_str() {
            "int" => Some((tok, "int")),
            "uint" => Some((tok, "uint")),
            _ => None,
        }
    });
    if let Some((ty, ty_conv)) = init_ty {
        ty_tok = Some(ty);
        conv = ty_conv;
        let after_ty = init_head[ty.len()..].trim_start();
        let Some((var, rest)) = leading_ident(after_ty) else {
            return format!(
                "{}{}",
                &line[..close + 1],
                for_loop_int_bounds_typed_depth(
                    &line[close + 1..],
                    decl_types,
                    type_aliases,
                    depth + 1
                )
            );
        };
        let rest = rest.trim_start();
        if let Some(rhs) = rest.strip_prefix('=').filter(|rhs| !rhs.starts_with('=')) {
            form = InitForm::Assign {
                var: var.to_string(),
                rhs,
            };
        } else if rest.is_empty() || rest.starts_with('[') {
            form = InitForm::Bare {
                var: var.to_string(),
                text: init_t.to_string(),
            };
        } else {
            // Unrecognized init shape for THIS loop: keep scanning
            // subsequent `for` loops on the line (below).
            return format!(
                "{}{}",
                &line[..close + 1],
                for_loop_int_bounds_typed_depth(
                    &line[close + 1..],
                    decl_types,
                    type_aliases,
                    depth + 1
                )
            );
        }
    } else if let Some((var, rest)) = leading_ident(init_t) {
        ty_tok = None;
        let Some(c) = predeclared_conv(var) else {
            // Float (or unknown) loop variable: this loop needs no
            // int-bound conversion, but a later loop on the same line
            // still might — process each segment instead of returning
            // the whole line unconverted.
            return format!(
                "{}{}",
                &line[..close + 1],
                for_loop_int_bounds_typed_depth(
                    &line[close + 1..],
                    decl_types,
                    type_aliases,
                    depth + 1
                )
            );
        };
        conv = c;
        let rest = rest.trim_start();
        if let Some(rhs) = rest.strip_prefix('=').filter(|rhs| !rhs.starts_with('=')) {
            form = InitForm::Assign {
                var: var.to_string(),
                rhs,
            };
        } else if rest.is_empty() {
            form = InitForm::Bare {
                var: var.to_string(),
                text: var.to_string(),
            };
        } else {
            return format!(
                "{}{}",
                &line[..close + 1],
                for_loop_int_bounds_typed_depth(
                    &line[close + 1..],
                    decl_types,
                    type_aliases,
                    depth + 1
                )
            );
        }
    } else {
        return format!(
            "{}{}",
            &line[..close + 1],
            for_loop_int_bounds_typed_depth(
                &line[close + 1..],
                decl_types,
                type_aliases,
                depth + 1
            )
        );
    }
    let conv_prefix = format!("{conv}(");
    // (`re!` caches per call site, so a variable pattern must not be
    // routed through it — check integer literals directly instead.)
    let is_int_literal = |e: &str| {
        let bare = if conv == "uint" {
            e.strip_suffix('u').unwrap_or(e)
        } else {
            e.strip_prefix(['-', '+']).unwrap_or(e)
        };
        !bare.is_empty() && bare.bytes().all(|b| b.is_ascii_digit())
    };
    let wrap = |e: &str| {
        let e = e.trim();
        if is_int_literal(e) || e.starts_with(&conv_prefix) && call_spans_whole_expression(e) {
            e.to_string()
        } else {
            format!("{conv}({e})")
        }
    };
    let wrap_grouped = |rhs: &str| -> (String, Vec<String>) {
        // Grouped init (`int i = lo, j = hi`): wrap EVERY declarator's
        // initializer (wrapping the whole clause produced `int(lo, j = hi)`,
        // wrapping only the first left later float-bound declarators
        // unconverted). Later declarator names also join the condition
        // comparison wrapping.
        let init_parts = split_top_level(rhs);
        let mut extra_vars: Vec<String> = Vec::new();
        let wrapped = match init_parts.split_first() {
            Some((first, rest)) if !rest.is_empty() => {
                let wrapped_rest: Vec<String> = rest
                    .iter()
                    .map(|p| {
                        let p = p.trim();
                        match p.split_once('=') {
                            Some((name_raw, rhs_raw))
                                if !rhs_raw.trim_start().starts_with('=')
                                    && name_raw
                                        .trim()
                                        .chars()
                                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                                    && !name_raw.trim().is_empty() =>
                            {
                                extra_vars.push(name_raw.trim().to_string());
                                format!("{} = {}", name_raw.trim(), wrap(rhs_raw))
                            }
                            _ => {
                                // Later declarator with NO initializer
                                // (`int i = lo, j;`): verbatim in the
                                // rebuilt init, but its name must still
                                // join the condition comparison wrapping
                                // below — otherwise `j <= hi` kept a
                                // float bound against the int variable.
                                let name = p.trim();
                                if !p.contains('=')
                                    && !name.is_empty()
                                    && name
                                        .chars()
                                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                                {
                                    extra_vars.push(name.to_string());
                                }
                                p.to_string()
                            }
                        }
                    })
                    .collect();
                format!("{}, {}", wrap(first), wrapped_rest.join(", "))
            }
            _ => wrap(rhs),
        };
        (wrapped, extra_vars)
    };
    let (var, init_rebuilt, extra_vars) = match &form {
        InitForm::Assign { var, rhs } => {
            let (wrapped, extra) = wrap_grouped(rhs);
            let rebuilt = match ty_tok {
                Some(ty) => format!("{ty} {var} = {wrapped}"),
                None => format!("{var} = {wrapped}"),
            };
            (var.clone(), rebuilt, extra)
        }
        InitForm::Bare { var, text } => (var.clone(), text.clone(), Vec::new()),
    };
    let condition = wrap_var_comparisons_preserving_parens(condition_clause, &var, conv);
    let condition = extra_vars.iter().fold(condition, |cond, extra| {
        wrap_var_comparisons_preserving_parens(&cond, extra, conv)
    });
    // Recurse into the rest of the line: a second `for` later on the same
    // line (`…) { … } for (int j = …; …)`) otherwise escapes conversion.
    format!(
        "{}{}; {};{}){}",
        prefix,
        init_rebuilt,
        condition,
        incr_clause,
        for_loop_int_bounds_typed_depth(&line[close + 1..], decl_types, type_aliases, depth + 1)
    )
}

/// Converts loop-variable comparison bounds inside a condition segment whose
/// outer parens are being preserved (a parenthesised compound condition):
/// `(i >= min || flag)` → `(i >= int(min) || flag)`. Non-comparison segments
/// and already-`int(...)` bounds pass through untouched (modulo the spacing
/// around top-level `&&`/`||` inside the preserved parens).
fn wrap_var_comparisons_preserving_parens(s: &str, var: &str, conv: &str) -> String {
    wrap_var_comparisons_inner(s, var, conv, 0)
}

fn wrap_var_comparisons_inner(s: &str, var: &str, conv: &str, depth: usize) -> String {
    let s = s.trim();
    // Cap the per-paren-layer recursion (same stack-overflow shape as
    // `negate_non_bool`): past the cap, fail soft with the text unchanged.
    if depth >= 64 {
        return s.to_string();
    }
    if s.starts_with('(') && matching_close_paren(s, 0).is_some_and(|c| c == s.len() - 1) {
        return format!(
            "({})",
            wrap_var_comparisons_inner(&s[1..s.len() - 1], var, conv, depth + 1)
        );
    }
    let conv_prefix = format!("{conv}(");
    let wrap_bound = |e: &str| -> String {
        let e = e.trim();
        // Not `re!`: that macro caches one pattern per call site, and
        // this site serves both `int` and `uint` literal shapes.
        let bare = if conv == "uint" {
            e.strip_suffix('u').unwrap_or(e)
        } else {
            e.strip_prefix(['-', '+']).unwrap_or(e)
        };
        let is_literal = !bare.is_empty() && bare.bytes().all(|b| b.is_ascii_digit());
        if is_literal || (e.starts_with(&conv_prefix) && call_spans_whole_expression(e)) {
            e.to_string()
        } else {
            format!("{conv}({e})")
        }
    };
    let seg_re = re!(r"^(\w+)\s*(<=|>=|==|<|>|!=)\s*(.+)$");
    let flipped = re!(r"^(.+?)\s*(<=|>=|==|<|>|!=)\s*(\w+)$");
    let mut out = String::new();
    let mut rest = s;
    loop {
        let (piece, separator) = match top_level_logical_split(rest) {
            Some(at) => (&rest[..at], Some(&rest[at..at + 2])),
            None => (rest, None),
        };
        let piece_raw_len = piece.len();
        let piece = piece.trim();
        if piece.starts_with('!') && !piece.starts_with("!=") {
            // Negated (parenthesised) bound (`!(i >= limit)`): the
            // loop-var comparison sits under the `!`, so unwrap the
            // negation run, convert the bound inside, and re-emit.
            let negs = piece.bytes().take_while(|&b| b == b'!').count();
            let rest = piece[negs..].trim_start();
            if rest.is_empty() {
                out.push_str(piece);
            } else {
                out.push_str(&"!".repeat(negs));
                out.push_str(&wrap_var_comparisons_inner(rest, var, conv, depth + 1));
            }
        } else if let Some(m) = seg_re
            .captures(piece)
            .filter(|m| m.get(1).is_some_and(|x| x.as_str() == var))
        {
            out.push_str(&format!("{} {} {}", &m[1], &m[2], wrap_bound(&m[3])));
        } else if let Some(m) = flipped
            .captures(piece)
            .filter(|m| m.get(3).is_some_and(|x| x.as_str() == var))
        {
            out.push_str(&format!("{} {} {}", wrap_bound(&m[1]), &m[2], &m[3]));
        } else if piece.starts_with('(')
            && matching_close_paren(piece, 0).is_some_and(|c| c == piece.len() - 1)
        {
            out.push_str(&wrap_var_comparisons_inner(piece, var, conv, depth + 1));
        } else {
            out.push_str(piece);
        }
        match separator {
            Some(sep) => {
                out.push_str(&format!(" {sep} "));
                rest = &rest[piece_raw_len + 2..];
            }
            None => break,
        }
    }
    out
}

/// Byte index of the first top-level `&&`/`||` in `s` (not nested in brackets), if any.
fn top_level_logical_split(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'&' | b'|' if depth <= 0 && i + 1 < bytes.len() && bytes[i + 1] == bytes[i] => {
                return Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Whether the text between an assignment/`return` and a negation is either
/// direct (only whitespace and grouping parens) or a ternary branch start:
/// the last top-level `?`/`:` before the negation is followed by only
/// whitespace/grouping parens. Separators inside call arguments or index
/// brackets do not count (their type is the callee's/index's, not the
/// assignment target's), so `bool b = f(c ? !h : x)` keeps no override.
fn direct_or_ternary_branch(s: &str) -> bool {
    if s.chars().all(|c| c.is_whitespace() || c == '(') {
        return true;
    }
    let bytes = s.as_bytes();
    let mut paren_stack: Vec<bool> = Vec::new();
    let mut bracket = 0i32;
    let mut last_sep: Option<usize> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                let before = s[..i].trim_end();
                let word: String = before
                    .chars()
                    .rev()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                let is_call = !word.is_empty()
                    && !matches!(
                        word.as_str(),
                        "if" | "while"
                            | "for"
                            | "switch"
                            | "return"
                            | "else"
                            | "do"
                            | "case"
                            | "default"
                    );
                paren_stack.push(is_call);
            }
            b')' => {
                paren_stack.pop();
            }
            b'[' => bracket += 1,
            b']' => bracket -= 1,
            b'?' | b':' if bracket <= 0 && !paren_stack.iter().any(|&c| c) => {
                last_sep = Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    last_sep.is_some_and(|sep| s[sep + 1..].chars().all(|c| c.is_whitespace() || c == '('))
}

/// HLSL converts a float to bool for `!x`; GLSL requires a bool operand. In value positions
/// (call arguments, ternary branches, arithmetic) the result is a float again, as in HLSL.
#[allow(dead_code)] // test/entry compat wrapper
fn negate_non_bool(
    line: &str,
    bools: &HashSet<String>,
    fn_return_is_bool: Option<bool>,
    fn_return_conv: &'static str,
    fn_headers: &[(usize, bool, &'static str, String)],
    decl_types: &HashMap<String, &'static str>,
) -> String {
    negate_non_bool_typed(
        line,
        bools,
        fn_return_is_bool,
        fn_return_conv,
        fn_headers,
        decl_types,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
    )
}

#[allow(clippy::too_many_arguments)]
fn negate_non_bool_typed(
    line: &str,
    bools: &HashSet<String>,
    fn_return_is_bool: Option<bool>,
    fn_return_conv: &'static str,
    fn_headers: &[(usize, bool, &'static str, String)],
    decl_types: &HashMap<String, &'static str>,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    type_aliases: &HashMap<String, String>,
) -> String {
    negate_non_bool_inner(
        line,
        bools,
        fn_return_is_bool,
        fn_return_conv,
        fn_headers,
        decl_types,
        struct_fields,
        var_structs,
        0,
        type_aliases,
    )
}

#[allow(clippy::too_many_arguments)]
fn negate_non_bool_inner(
    line: &str,
    bools: &HashSet<String>,
    fn_return_is_bool: Option<bool>,
    fn_return_conv: &'static str,
    fn_headers: &[(usize, bool, &'static str, String)],
    decl_types: &HashMap<String, &'static str>,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    depth: usize,
    type_aliases: &HashMap<String, String>,
) -> String {
    // Cap the per-`!()`-nesting recursion: `!(!(!…))` thousands deep
    // recursed once per layer before any bracket guard ran and
    // overflowed the stack (abort). Past the cap, fail soft with the
    // operand text unchanged.
    if depth >= 64 {
        return line.to_string();
    }
    // Capture the whole run of `!`s: `!!x` is a double negation (bool(x) in a condition,
    // float(bool(x)) in a value), not a single one — rewriting only the second `!` would
    // invert the meaning.
    let negation = re!(r"(!+)\s*([A-Za-z_]\w*)");
    // Extends an operand starting at `end` over member/index/call chains
    // (`!foo()`, `!v.x`, `!arr[i]`), whose results need the same `bool(...)` wrap as a
    // bare identifier; previously such operands were skipped and left invalid.
    let extend_operand = |mut end: usize| -> usize {
        loop {
            let rest = &line[end..];
            let skipped = rest.len() - rest.trim_start().len();
            let Some(ch) = rest.trim_start().chars().next() else {
                return end;
            };
            let at = end + skipped;
            match ch {
                '.' => {
                    let after = line[at + 1..].trim_start();
                    let id_len = after
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .map(char::len_utf8)
                        .sum::<usize>();
                    if id_len == 0 {
                        return end;
                    }
                    end = at + 1 + (line[at + 1..].len() - after.len()) + id_len;
                }
                '[' => {
                    let mut depth = 0i32;
                    let mut close = None;
                    for (i, c) in line[at..].char_indices() {
                        match c {
                            '[' => depth += 1,
                            ']' => {
                                depth -= 1;
                                if depth == 0 {
                                    close = Some(at + i + 1);
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    match close {
                        Some(c) => end = c,
                        None => return end,
                    }
                }
                '(' => match matching_close_paren(line, at) {
                    Some(close) => end = close + 1,
                    None => return end,
                },
                _ => return end,
            }
        }
    };
    let mut out = String::with_capacity(line.len() + 16);
    let mut last = 0;
    let mut captures: Vec<_> = negation
        .captures_iter(line)
        .map(|c| {
            (
                c.get(0).expect("match").range(),
                c[1].len(),
                c.get(2).expect("operand").range(),
            )
        })
        .collect();
    // Parenthesised operands (`!(a < b)`, `!(flag && ok)`, `!(x)`): the
    // identifier regex cannot capture them, so they escaped conversion in
    // value/target-typed contexts (`float x = !(a < b);` stayed a bool
    // assigned to a float). Capture the balanced paren group as the operand;
    // the target-typing and known-bool logic below then applies unchanged.
    {
        let b = line.as_bytes();
        let mut i = 0usize;
        while i < b.len() {
            if b[i] != b'!' {
                i += 1;
                continue;
            }
            let start = i;
            while i < b.len() && b[i] == b'!' {
                i += 1;
            }
            if i < b.len() && b[i] == b'=' {
                continue; // `!=`
            }
            let mut j = i;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < b.len() && b[j] == b'(' {
                if let Some(close) = matching_close_paren(line, j) {
                    captures.push((start..j, i - start, j..close + 1));
                }
            }
        }
        captures.sort_by_key(|c| c.0.start);
    }
    for (whole, negs, operand_id) in captures {
        if whole.start < last {
            // Inside an operand chain already consumed (`!arr[!i]`): the outer wrap
            // covers this text.
            continue;
        }
        out.push_str(&line[last..whole.start]);
        let operand_end = extend_operand(operand_id.end);
        last = operand_end;
        let bare = operand_end == operand_id.end;
        let name = &line[operand_id.clone()];
        // A bare known-bool (or bool literal) operand is *not* bypassed any
        // more: in a float context (`float x = !flag;`, `!flag * 2.0`) the
        // negation must convert to float like any other operand, and in an
        // index context to int (below). The emit at the end of this loop
        // handles the known-bool forms without a redundant `bool(...)`.
        // A parenthesised operand may itself contain negations
        // (`!(!h)`): convert those first (recursion on the smaller text),
        // so the outer wrap below does not leave an invalid inner `!`.
        let operand_owned: String;
        // Inner negations inside a consumed call/index chain (`!f(!x)`,
        // `!arr[!i]`) are skipped as captures below on the assumption the
        // outer wrap covers them — it does not convert the inside of the
        // chain, so recurse on the whole operand text (as for a
        // parenthesised operand) whenever the extended operand contains
        // a negation of its own.
        let operand: &str =
            if name.starts_with('(') || line[operand_id.start..operand_end].contains('!') {
                operand_owned = negate_non_bool_inner(
                    &line[operand_id.start..operand_end],
                    bools,
                    None,
                    "float",
                    &[],
                    decl_types,
                    struct_fields,
                    var_structs,
                    depth + 1,
                    type_aliases,
                );
                &operand_owned
            } else {
                &line[operand_id.start..operand_end]
            };
        let before = line[..whole.start].trim_end();
        // `a == !h` / `a != !h`: only a *known bool* LHS makes this a condition
        // context (`!bool(h)` compares bool-to-bool). Against a float LHS the
        // negation is a value: `float(!bool(h))`. Unknown LHS types are values. The
        // LHS may be a member/index chain (`obj.flag`, `arr[i]`): take the whole
        // trailing chain and test its base identifier (a declared-bool array/scalar).
        let comparison_bool = (before.ends_with("==") || before.ends_with("!=")) && {
            let lhs = before[..before.len().saturating_sub(2)].trim_end();
            let mut depth = 0i32;
            let mut start = lhs.len();
            for (i, c) in lhs.char_indices().rev() {
                match c {
                    ']' => depth += 1,
                    '[' => depth -= 1,
                    _ if depth == 0 && !(c.is_ascii_alphanumeric() || c == '_' || c == '.') => {
                        break;
                    }
                    _ => {}
                }
                start = i;
            }
            let token: String = lhs[start..]
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            let base: String = token
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            // Parenthesised bool LHS (`(flag) == !h`, `(a<b) == !h`,
            // `((flag)) != !h`): the trailing-chain walk above stops
            // at the closing paren with an empty token, so unwrap
            // whole-paren layers and test the inner expression — a
            // known-bool or comparison/logical inside makes this a
            // bool comparison (has_top_level_comparison also covers
            // top-level `&&`/`||`).
            let mut inner = lhs.trim();
            let mut paren_wrapped = false;
            // Call LHS (`isReady() == !h`, `make().flag == !h`): the
            // trailing-chain walk above stops at `)` with an empty
            // token, and the unwrap loop below breaks on a call instead
            // of testing the callee. Classify by the callee here: a
            // bool-returning callee (in `bools`) types the comparison,
            // and a member/index chain after the call types by its last
            // segment (a bool field name in `bools`).
            let mut call_bool = false;
            let mut tail_bool = false;
            {
                let mut e = lhs.trim();
                if !e.ends_with(')') {
                    if let Some(close) = e.rfind(')') {
                        let tail = e[close + 1..].trim();
                        if !tail.is_empty()
                            && (tail.starts_with('.') || tail.starts_with('['))
                            && !tail.contains('(')
                        {
                            let last_ident: String = tail
                                .chars()
                                .rev()
                                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                                .collect::<String>()
                                .chars()
                                .rev()
                                .collect();
                            if !last_ident.is_empty() && bools.contains(&last_ident) {
                                tail_bool = true;
                            }
                            e = e[..=close].trim();
                        }
                    }
                }
                if e.ends_with(')') {
                    let mut depth = 0i32;
                    let mut open = None;
                    for (idx, ch) in e.char_indices().rev() {
                        match ch {
                            ')' => depth += 1,
                            '(' => {
                                depth -= 1;
                                if depth == 0 {
                                    open = Some(idx);
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    if let Some(o) = open {
                        let callee: String = e[..o]
                            .trim_end()
                            .chars()
                            .rev()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .collect::<String>()
                            .chars()
                            .rev()
                            .collect();
                        if bools.contains(&callee) {
                            call_bool = true;
                        }
                    }
                }
            }
            loop {
                let t = inner.trim();
                if !t.ends_with(')') {
                    break;
                }
                // Matching `(` for the trailing `)` (scan backward).
                let mut depth = 0i32;
                let mut open = None;
                for (idx, ch) in t.char_indices().rev() {
                    match ch {
                        ')' => depth += 1,
                        '(' => {
                            depth -= 1;
                            if depth == 0 {
                                open = Some(idx);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                let Some(o) = open else { break };
                // A call's argument list is not a grouping paren:
                // `f(x) == !h` types by the callee, not the argument —
                // test the callee against the bool set instead of
                // breaking with no verdict.
                if t[..o]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    let callee: String = t[..o]
                        .trim_end()
                        .chars()
                        .rev()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    if bools.contains(&callee) {
                        call_bool = true;
                    }
                    break;
                }
                paren_wrapped = true;
                inner = t[o + 1..t.len() - 1].trim();
            }
            let paren_bool = paren_wrapped
                && (matches!(inner, "true" | "false")
                    || bools.contains(inner)
                    || has_top_level_comparison(inner));
            bools.contains(&token)
                || bools.contains(&base)
                || paren_bool
                || call_bool
                || tail_bool
                || matches!(token.as_str(), "true" | "false")
        };
        // Target typing: a negation that is the direct RHS of a declaration or
        // assignment (or a direct `return` operand) takes its target's type —
        // a bool target keeps the bool form (`const bool b = !h` →
        // `!bool(h)`, not `float(!bool(h))`), a numeric target takes the float
        // form (`float f() { return !h; }` → `float(!bool(h))`, not a bool
        // returned as float). Only a direct RHS (nothing but whitespace and
        // grouping parens between the `=`/`return` and the `!`, or a ternary
        // branch of that RHS: `bool b = c ? !h : x`) is overridden; nested
        // call arguments keep the syntactic rules below. Grouped declarators
        // (`bool a = x, b = !h`) type by the *last* assignment before the
        // negation, whose declarator inherits the statement's declared type.
        let (bool_override, numeric_override, target_conv) = {
            let stmt_start = line[..whole.start]
                .rfind(|c| c == ';' || c == '{' || c == '}')
                .map(|i| i + 1)
                .unwrap_or(0);
            let stmt_prefix = &line[stmt_start..whole.start];
            // Last plain assignment `=` at bracket depth 0: in a grouped
            // declaration the negation belongs to its own declarator, not
            // the statement's first.
            let mut eq_at: Option<usize> = None;
            {
                let b = stmt_prefix.as_bytes();
                let mut d = 0i32;
                let mut i = 0;
                while i < b.len() {
                    match b[i] {
                        b'(' | b'[' | b'{' => d += 1,
                        b')' | b']' | b'}' => d -= 1,
                        b'=' if d <= 0 => {
                            let prev = (i > 0)
                                .then(|| b[i - 1])
                                .and_then(|p| (p as char).is_ascii_graphic().then_some(p as char));
                            let next = b.get(i + 1).copied();
                            // Compound assigns (`+=`, `*=`, `<<=`, …) are
                            // assignments too: their target types the
                            // negation (`int x; x += !h` → `int(!bool(h))`).
                            // The op suffix is stripped from the LHS below.
                            let compound = prev.is_some_and(|p| "+-*/%&|^".contains(p))
                                || ((prev == Some('<') || prev == Some('>'))
                                    && i >= 2
                                    && b[i - 2] == b[i - 1]);
                            if next != Some(b'=')
                                && (!prev.is_some_and(|p| "=<>!".contains(p)) || compound)
                            {
                                eq_at = Some(i);
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
            }
            let direct = |from: usize| direct_or_ternary_branch(&stmt_prefix[from..]);
            // Brace-less headers (`else return !h`, `if (c) return !h`) must
            // not masquerade as the statement's first token: strip them
            // before the return-typed check below, exactly like the
            // declaration-target check above.
            let trimmed = strip_braceless_prefix(stmt_prefix.trim());
            if let Some(eq) = eq_at.filter(|&eq| direct(eq + 1)) {
                // Strip a compound-assign op suffix (`x += …` LHS is `x`,
                // `x <<= …` LHS is `x`) so target typing reads the target.
                let lhs_end = if eq >= 2 && matches!(&stmt_prefix[eq - 2..eq], "<<" | ">>") {
                    eq - 2
                } else if eq > 0
                    && stmt_prefix[..eq]
                        .chars()
                        .next_back()
                        .is_some_and(|c| "+-*/%&|^".contains(c))
                {
                    eq - 1
                } else {
                    eq
                };
                let lhs = stmt_prefix[..lhs_end].trim();
                // Brace-less headers (`if (c) int x = !h`, `else uint y =
                // !h`) and precision/`const` qualifiers are not the type:
                // skip them all so an int/uint declaration target-types
                // the negation as `int(!bool(…))`/`uint(!bool(…))`.
                let lhs_stripped = strip_braceless_prefix(lhs);
                let tokens: Vec<&str> = lhs_stripped.split_whitespace().collect();
                let type_idx = tokens
                    .iter()
                    .position(|t| !matches!(*t, "const" | "static" | "highp" | "mediump" | "lowp"))
                    .unwrap_or(tokens.len());
                let type_tok = tokens.get(type_idx).copied();
                let is_decl_type = |t: &str| {
                    matches!(
                        t,
                        "bool"
                            | "float"
                            | "int"
                            | "uint"
                            | "void"
                            | "vec2"
                            | "vec3"
                            | "vec4"
                            | "ivec2"
                            | "ivec3"
                            | "ivec4"
                            | "uvec2"
                            | "uvec3"
                            | "uvec4"
                            | "bvec2"
                            | "bvec3"
                            | "bvec4"
                            | "float2"
                            | "float3"
                            | "float4"
                            | "int2"
                            | "int3"
                            | "int4"
                            | "uint2"
                            | "uint3"
                            | "uint4"
                            | "bool2"
                            | "bool3"
                            | "bool4"
                            | "mat2"
                            | "mat3"
                            | "mat4"
                    )
                };
                let type_r = type_tok.map(|t| resolve_typedef_alias(t, type_aliases));
                if tokens.len() - type_idx >= 2
                    && type_r.as_deref().is_some_and(|t| is_decl_type(t))
                {
                    // Declaration: `bool b = …` / `const bool b = …` / `float x = …`.
                    // An `int`/`uint` declaration takes `int(!bool(h))` /
                    // `uint(!bool(h))`, not the float form (naga rejects a
                    // float store into an integer target).
                    let is_bool_ty = type_r
                        .as_deref()
                        .is_some_and(|t| is_bool_type_name(t, struct_fields));
                    let conv = match type_r.as_deref().unwrap_or("float") {
                        t if t == "int" || t.starts_with("ivec") || t.starts_with("int") => "int",
                        t if t == "uint" || t.starts_with("uvec") || t.starts_with("uint") => {
                            "uint"
                        }
                        _ => "float",
                    };
                    (is_bool_ty, !is_bool_ty, conv)
                } else {
                    // Assignment: a known-bool LHS base keeps the bool form.
                    // The LHS is this declarator's segment (after the last
                    // top-level comma), not the whole statement prefix.
                    let mut seg_start = 0usize;
                    {
                        let b = lhs.as_bytes();
                        let mut d = 0i32;
                        for (i, &ch) in b.iter().enumerate() {
                            match ch {
                                b'(' | b'[' | b'{' => d += 1,
                                b')' | b']' | b'}' => d -= 1,
                                b',' if d <= 0 => seg_start = i + 1,
                                _ => {}
                            }
                        }
                    }
                    let seg = strip_braceless_prefix(lhs[seg_start..].trim());
                    // Member-access targets type by their struct field,
                    // never by the base name alone (`s.valid = !h` on a
                    // bool field keeps `!bool(h)`, `s.n = !h` on an int
                    // field takes `int(!bool(h))`, not the float form
                    // naga rejects on those stores).
                    let seg_member = {
                        let mut rest = seg.trim_start();
                        loop {
                            let first = rest.split_whitespace().next().unwrap_or("");
                            if matches!(first, "const" | "static" | "highp" | "mediump" | "lowp")
                                && rest.len() > first.len()
                            {
                                rest = rest[first.len()..].trim_start();
                            } else {
                                break rest;
                            }
                        }
                    };
                    match resolve_member_target_conv(seg_member, struct_fields, var_structs) {
                        Some(Some("bool")) => (true, false, "float"),
                        Some(Some(fam)) => (false, true, fam),
                        Some(None) => (false, false, "float"),
                        None => {
                            let base: String = seg_member
                                .chars()
                                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                                .collect();
                            let is_bool = bools.contains(&base);
                            // A previously declared integer target types
                            // the negation (`x = !h` with `int x` ->
                            // `int(!bool(h))`).
                            let declared_conv = decl_types.get(&base).copied();
                            (
                                is_bool,
                                declared_conv.is_some(),
                                declared_conv.unwrap_or("float"),
                            )
                        }
                    }
                }
            } else if trimmed.starts_with("return")
                && trimmed[6..]
                    .chars()
                    .next()
                    .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
                && direct_or_ternary_branch(&trimmed[6..])
            {
                // Typed by the last header before this `return` on
                // the line, else the enclosing function's type.
                let ret_pos = stmt_start + stmt_prefix.find("return").unwrap_or(0);
                let (ret_is_bool, ret_conv) = fn_headers
                    .iter()
                    .rev()
                    .find(|(pos, _, _, _)| *pos <= ret_pos)
                    .map(|&(_, b, c, _)| (Some(b), c))
                    .unwrap_or((fn_return_is_bool, fn_return_conv));
                match ret_is_bool {
                    Some(true) => (true, false, "float"),
                    Some(false) => (false, true, ret_conv),
                    None => (false, false, "float"),
                }
            } else {
                (false, false, "float")
            }
        };
        // Enclosing-paren walk: strip a whole run of grouping `(` before the
        // negation (with whitespace between) so `if((!h))` still reads as a
        // header and `arr[(!h)]` still reads as an index. `pre_chain` is what
        // precedes that run.
        let (saw_paren_chain, pre_chain) = {
            let mut end = before.len();
            let mut saw = false;
            loop {
                let t = before[..end].trim_end();
                end = t.len();
                if t.ends_with('(') {
                    saw = true;
                    end -= 1;
                } else {
                    break;
                }
            }
            (saw, before[..end].trim_end())
        };
        // `[` is an index context: GLSL indices are int, so a negation here
        // converts through `int(!bool(h))` (below) — neither the bool form
        // nor `float(!bool(h))` is a valid index.
        // Anywhere inside an index bracket, not only directly after `[`:
        // `arr[i + !h]`, `arr[(i + !h)]` are index contexts too.
        let index_context = {
            let mut bracket_depth = 0i32;
            for c in before.chars() {
                match c {
                    '[' => bracket_depth += 1,
                    ']' => bracket_depth -= 1,
                    _ => {}
                }
            }
            bracket_depth > 0
        };
        let paren_header = saw_paren_chain
            && ["if", "while"].iter().any(|kw| {
                pre_chain.strip_suffix(kw).is_some_and(|head| {
                    head.chars()
                        .next_back()
                        .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
                })
            });
        // A negation directly feeding a ternary (`x = !h ? a : b`, or grouped
        // `x = (!h) ? a : b`) is the condition, never a float value — even
        // after `=`, which otherwise reads as value context. Closing parens
        // are skipped only for grouping chains (not call arguments, whose
        // result feeds the ternary, not the negation).
        let ternary_condition = {
            let mut rest = line[operand_end..].trim_start();
            let grouping_chain = saw_paren_chain && {
                let word: String = pre_chain
                    .chars()
                    .rev()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                word.is_empty()
                    || matches!(
                        word.as_str(),
                        "if" | "while"
                            | "for"
                            | "return"
                            | "else"
                            | "do"
                            | "switch"
                            | "case"
                            | "default"
                    )
            };
            if grouping_chain {
                while let Some(stripped) = rest.strip_prefix(')') {
                    rest = stripped.trim_start();
                }
            }
            rest.starts_with('?')
        };
        // A `(` directly before the negation is a call argument only when an
        // identifier precedes it (`f(!h)`); a lone grouping paren (`x = (!h) * 2`)
        // is a value context too — but an `if(`/`while(` header, at any paren
        // depth, stays a condition.
        let syntactic_value = !ternary_condition
            && (before.ends_with([',', '?', ':', '*', '+', '/', '-', '='])
                && !comparison_bool
                && !before.ends_with("&&")
                && !before.ends_with("||")
                || (before.ends_with('(')
                    && !paren_header
                    && (before[..before.len() - 1]
                        .trim_end()
                        .chars()
                        .last()
                        .is_some_and(|p| p.is_ascii_alphanumeric() || p == '_')
                        // Grouping paren (no callee name): also a value context,
                        // unless the preceding char makes it a condition header
                        // (handled by `paren_header` above).
                        || before[..before.len() - 1]
                            .trim_end()
                            .chars()
                            .last()
                            .is_some_and(|p| matches!(p, '=' | ',' | '*' | '+' | '/' | '-' | '?' | ':' | '(')))));
        let value_context = if ternary_condition {
            false
        } else if bool_override {
            false
        } else if numeric_override {
            true
        } else {
            syntactic_value && !index_context
        };
        let odd = negs % 2 == 1;
        // Bare known-bool operands need no redundant `bool(...)` wrap; in a
        // float context they convert exactly like unknown operands.
        // A parenthesised comparison/logical (or a parenthesised known bool)
        // is already bool-typed: no redundant `bool(...)` around it, the
        // negation converts target-typed as `!bool(...)`/`float(!(...))`.
        let paren_known_bool = bare && {
            let mut inner = name.trim();
            let mut is_paren = false;
            while inner.starts_with('(')
                && matching_close_paren(inner, 0).is_some_and(|c| c == inner.len() - 1)
            {
                is_paren = true;
                inner = inner[1..inner.len() - 1].trim();
            }
            is_paren
                && (matches!(inner, "true" | "false")
                    || bools.contains(inner)
                    || has_top_level_comparison(inner))
        };
        let known_bool =
            matches!(name, "true" | "false") || (bare && bools.contains(name)) || paren_known_bool;
        // Already inside a `float(...)` conversion (directly, or as a
        // ternary branch of its argument): the negation stays bool and the
        // enclosing conversion applies — wrapping again would double-convert
        // (`float(c ? float(!(a < b)) : …)` for a bool branch of a float-wrapped
        // ternary produced by `wrap_compound_rhs`).
        let in_float_conversion = known_bool && {
            // Whole-arg guard mirroring the `int(…)` check below: the
            // negation is only suppressed (bool form inside the cast)
            // when it is the WHOLE `float(…)` argument — the text
            // after the operand must close every stripped paren (the
            // cast's own plus any grouping opens) immediately.
            // `float(!h + 1.0)` negates only part of the argument, so
            // suppressing the value conversion left a bool arithmetic
            // operand (`float(!bool(h) + 1.0)`).
            let direct = {
                let mut head = before;
                let mut stripped_parens = 0usize;
                while head.ends_with('(') {
                    head = head[..head.len() - 1].trim_end();
                    stripped_parens += 1;
                }
                let word: String = head
                    .chars()
                    .rev()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                let whole_cast_arg = {
                    let mut rest = line[operand_end..].trim_start();
                    let mut closes = 0usize;
                    while let Some(stripped) = rest.strip_prefix(')') {
                        closes += 1;
                        rest = stripped.trim_start();
                    }
                    stripped_parens > 0 && closes >= stripped_parens
                };
                word == "float" && whole_cast_arg
            };
            let branch = (before.ends_with('?') || before.ends_with(':')) && {
                let mut stack: Vec<String> = Vec::new();
                let bb = before.as_bytes();
                let mut idx = 0usize;
                while idx < bb.len() {
                    match bb[idx] {
                        b'(' => {
                            let mut e = idx;
                            while e > 0 && bb[e - 1].is_ascii_whitespace() {
                                e -= 1;
                            }
                            let mut st = e;
                            while st > 0
                                && (bb[st - 1].is_ascii_alphanumeric() || bb[st - 1] == b'_')
                            {
                                st -= 1;
                            }
                            stack.push(before[st..e].to_string());
                        }
                        b')' => {
                            stack.pop();
                        }
                        _ => {}
                    }
                    idx += 1;
                }
                // Whole-branch guard (same rationale as `direct`): the
                // negation must be the entire ternary branch — the
                // text after the operand starts with the branch
                // terminator (`:`/` )`) immediately — or the bool form
                // inside the enclosing `float(…)` leaves a bool
                // arithmetic operand in the branch (`!h + 1`).
                let whole_branch = {
                    let rest = line[operand_end..].trim_start();
                    rest.starts_with(':') || rest.starts_with(')')
                };
                stack.last().is_some_and(|w| w == "float") && whole_branch
            };
            direct || branch
        };
        let known_value_context = if in_float_conversion {
            false
        } else {
            value_context
        };
        // Already inside a bracket-pass `int(…)` conversion (the
        // bracket-index pass wrapping a unary/bitwise index now runs
        // before this pass): the enclosing `int(` applies the index
        // conversion, so emit the bool form only — re-wrapping would
        // double-convert (`arr[int(int(!bool(i)))]`).
        let in_int_conversion = {
            let mut head = before.trim_end();
            let mut stripped_parens = 0usize;
            while head.ends_with('(') {
                head = head[..head.len() - 1].trim_end();
                stripped_parens += 1;
            }
            let word: String = head
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            // Only when the negation is the WHOLE cast argument: the
            // text after the operand must close every stripped paren
            // (the cast's own plus any grouping opens) immediately —
            // `int(!h + 1)` / `int(!h * 2)` negate only part of the
            // argument, so the bool form alone inside the cast would
            // leave a bool arithmetic operand (`int(!bool(h) * 2)`).
            let whole_cast_arg = {
                let mut rest = line[operand_end..].trim_start();
                let mut closes = 0usize;
                while let Some(stripped) = rest.strip_prefix(')') {
                    closes += 1;
                    rest = stripped.trim_start();
                }
                stripped_parens > 0 && closes >= stripped_parens
            };
            word == "int" && whole_cast_arg
        };
        if index_context && !ternary_condition && in_int_conversion {
            match (odd, known_bool) {
                (true, true) => out.push_str(&format!("!{operand}")),
                (true, false) => out.push_str(&format!("!bool({operand})")),
                (false, true) => out.push_str(operand),
                (false, false) => out.push_str(&format!("bool({operand})")),
            }
        } else if index_context && !ternary_condition {
            // GLSL indices are int: `arr[!h]` → `arr[int(!bool(h))]`.
            match (odd, known_bool) {
                (true, true) => out.push_str(&format!("int(!{operand})")),
                (true, false) => out.push_str(&format!("int(!bool({operand}))")),
                (false, true) => out.push_str(&format!("int({operand})")),
                (false, false) => out.push_str(&format!("int(bool({operand}))")),
            }
        } else if known_bool {
            match (odd, known_value_context) {
                (true, true) => out.push_str(&format!("{target_conv}(!{operand})")),
                (true, false) => out.push_str(&format!("!{operand}")),
                (false, true) => out.push_str(&format!("{target_conv}({operand})")),
                (false, false) => out.push_str(operand),
            }
        } else {
            match (odd, value_context) {
                (true, true) => out.push_str(&format!("{target_conv}(!bool({operand}))")),
                (true, false) => out.push_str(&format!("!bool({operand})")),
                (false, true) => out.push_str(&format!("{target_conv}(bool({operand}))")),
                (false, false) => out.push_str(&format!("bool({operand})")),
            }
        }
    }
    out.push_str(&line[last..]);
    out
}

/// Truncates the results of texture-sample calls in `expr` to `width`
/// (`texture(s, uv)` -> `texture(s, uv).xyz` for a `vec3` target): HLSL
/// truncates the vec4 sample on assignment, GLSL does not. Only calls at
/// expression depth 0 (not nested inside another call's arguments or an
/// index bracket, where the callee/index type governs) are truncated,
/// call interiors are copied verbatim, and an existing result swizzle is
/// shortened to the target width instead of stacked.
fn truncate_texture_calls(expr: &str, width: usize) -> String {
    if !(1..4).contains(&width) {
        return expr.to_string();
    }
    const TEXTURE_CALLS: [&str; 4] = ["texSample2D", "texture", "texSample2DLod", "textureLod"];
    let bytes = expr.as_bytes();
    let mut out = String::with_capacity(expr.len() + 8);
    let mut last = 0usize;
    let mut i = 0usize;
    // One entry per open paren: whether it was a call's argument list.
    let mut paren_is_call: Vec<bool> = Vec::new();
    let mut call_depth = 0usize;
    let mut bracket_depth = 0i32;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                let prev = expr[..i].trim_end().chars().next_back();
                let is_call = prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == '_');
                paren_is_call.push(is_call);
                call_depth += usize::from(is_call);
                i += 1;
            }
            b')' => {
                if paren_is_call.pop() == Some(true) {
                    call_depth -= 1;
                }
                i += 1;
            }
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth -= 1;
                i += 1;
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let word = &expr[start..i];
                if TEXTURE_CALLS.contains(&word)
                    && call_depth == 0
                    && bracket_depth == 0
                    && !expr[..start].trim_end().ends_with('.')
                {
                    let mut j = i;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'(' {
                        if let Some(close) = matching_close_paren(expr, j) {
                            out.push_str(&expr[last..=close]);
                            last = close + 1;
                            i = close + 1;
                            // Existing result swizzle: shorten it to the
                            // target width; otherwise append ours.
                            let mut k = i;
                            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                                k += 1;
                            }
                            let mut swizzled = false;
                            if k < bytes.len() && bytes[k] == b'.' {
                                let run_start = k + 1;
                                let mut run_end = run_start;
                                while run_end < bytes.len()
                                    && "xyzwrgba".contains(bytes[run_end] as char)
                                {
                                    run_end += 1;
                                }
                                if run_end > run_start {
                                    swizzled = true;
                                    if run_end - run_start > width {
                                        out.push_str(&expr[close + 1..=k]);
                                        out.push_str(&expr[run_start..run_start + width]);
                                        last = run_end;
                                        i = run_end;
                                    }
                                }
                            }
                            // Never insert the truncation before an index
                            // postfix: `texture(…)[i]` selects a component
                            // of the full vec4, `.x[i]` would select from
                            // the truncated value instead.
                            let indexed = k < bytes.len() && bytes[k] == b'[';
                            if !swizzled && !indexed {
                                out.push('.');
                                out.push_str(&"xyzw"[..width]);
                            }
                            continue;
                        }
                    }
                }
            }
            b if b.is_ascii_digit() => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.') {
                    i += 1;
                }
            }
            _ => {
                i += expr[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            }
        }
    }
    out.push_str(&expr[last..]);
    out
}

/// Splits `core` at top-level binary arithmetic operators (`+ - * / %`,
/// exponent signs excluded): the operand segments of an arithmetic
/// expression, for scalar-operand classification.
fn split_top_level_arithmetic(core: &str) -> Vec<&str> {
    let bytes = core.as_bytes();
    let (mut parts, mut depth, mut start, mut prev_sig) = (Vec::new(), 0i32, 0usize, None::<u8>);
    for (i, &ch) in bytes.iter().enumerate() {
        match ch {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'+' | b'-' | b'*' | b'/' | b'%' if depth <= 0 => {
                let exponent_sign = matches!(ch, b'+' | b'-')
                    && matches!(prev_sig, Some(b'e' | b'E'))
                    && i >= 2
                    && (bytes[i - 2].is_ascii_digit() || bytes[i - 2] == b'.')
                    && bytes.get(i + 1).is_some_and(|d| d.is_ascii_digit());
                let binary = prev_sig.is_some_and(|p| {
                    p.is_ascii_alphanumeric() || p == b'_' || p == b')' || p == b']'
                });
                if binary && !exponent_sign {
                    parts.push(&core[start..i]);
                    start = i + 1;
                }
            }
            _ => {}
        }
        if !ch.is_ascii_whitespace() {
            prev_sig = Some(ch);
        }
    }
    parts.push(&core[start..]);
    parts
}

/// Whether `expr` is a scalar-typed expression usable as a splat source
/// for a `vecN` target: a scalar literal/bool, a width-1 chain or
/// single-component swizzle, a scalar conversion wrap, a comparison, a
/// ternary of scalars, a scalar-returning call (a callee recorded at
/// width 1 in `widths` — the caller encodes scalar-returning function
/// names there — or a scalar math builtin applied to scalar arguments),
/// or arithmetic over scalar operands (`s * 2.0`, `a + b.y`). Width is
/// judged against `widths`; vector operands disqualify.
/// Whether a bare chain (`s`, `v.y`, `v[i]`) is scalar-typed: width-1
/// base, single-component swizzle, or ONE index into a plain vector
/// (recorded at element width 1 in `elem_widths` — `v[0]` on a `vec3`
/// is a float even though `widths[v] == 3`).
fn bare_chain_is_scalar(
    core: &str,
    widths: &HashMap<String, usize>,
    elem_widths: &HashMap<String, usize>,
) -> bool {
    let Some(base) = bare_chain_base(core) else {
        return false;
    };
    if widths.get(base) == Some(&1) || re!(r"\.[xyzwrgba]$").is_match(core) {
        return true;
    }
    if elem_widths.get(base) == Some(&1) {
        let rest = core.trim()[base.len()..].trim_start();
        if rest.starts_with('[') {
            if let Some(close) = matching_close_bracket(rest, 0) {
                let after = rest[close + 1..].trim();
                return after.is_empty()
                    || (after.len() == 2
                        && after.starts_with('.')
                        && "xyzwrgba".contains(after[1..].chars().next().unwrap_or(' ')));
            }
        }
    }
    false
}

/// [`bare_chain_is_scalar`] plus the typed chains it cannot see:
/// struct-field chains (`s.f`, `s.pos[i]`, `s.m[i][j]`, nested fields)
/// and deeper indexes (`arr[i][j]` at nested width 1, `m[i][j]`).
/// `member_target_width` already resolves exactly those widths (its
/// result is the store width of the same chain as a target), so a
/// chain is scalar here when that width is 1 — `vec2 d = s.f;` /
/// `v = arr[i][j];` then splat like the width-1 variable forms.
fn bare_chain_is_scalar_typed(
    core: &str,
    widths: &HashMap<String, usize>,
    elem_widths: &HashMap<String, usize>,
    nested_widths: &HashMap<String, usize>,
    field_dims: &StructFieldDims,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
) -> bool {
    bare_chain_is_scalar(core, widths, elem_widths)
        || member_target_width(
            core,
            widths,
            elem_widths,
            nested_widths,
            field_dims,
            struct_fields,
            var_structs,
        ) == Some(1)
}

fn is_scalar_typed_expr(
    expr: &str,
    widths: &HashMap<String, usize>,
    elem_widths: &HashMap<String, usize>,
    nested_widths: &HashMap<String, usize>,
    field_dims: &StructFieldDims,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
) -> bool {
    is_scalar_typed_expr_depth(
        expr,
        widths,
        elem_widths,
        nested_widths,
        field_dims,
        struct_fields,
        var_structs,
        0,
    )
}

fn is_scalar_typed_expr_depth(
    expr: &str,
    widths: &HashMap<String, usize>,
    elem_widths: &HashMap<String, usize>,
    nested_widths: &HashMap<String, usize>,
    field_dims: &StructFieldDims,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    depth: usize,
) -> bool {
    if depth >= 32 {
        return false;
    }
    let mut core = expr.trim();
    loop {
        let stripped = strip_whole_parens(core).trim();
        match stripped
            .strip_prefix('-')
            .or_else(|| stripped.strip_prefix('+'))
        {
            Some(rest) => core = rest.trim_start(),
            None => {
                core = stripped;
                break;
            }
        }
    }
    if core.is_empty() {
        return false;
    }
    if matches!(core, "true" | "false") {
        return true;
    }
    if re!(r"^[-+]?(?:0[xX][0-9a-fA-F]+|(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][-+]?[0-9]+)?)[fFuU]?$")
        .is_match(core)
    {
        return true;
    }
    // Typed chain check (struct fields / deeper indexes included):
    // the bare-only check missed `s.f` / `arr[i][j]` scalar sources
    // nested in parens, signs, wraps and arithmetic operands.
    if bare_chain_is_scalar_typed(
        core,
        widths,
        elem_widths,
        nested_widths,
        field_dims,
        struct_fields,
        var_structs,
    ) {
        return true;
    }
    // A trailing single-component swizzle or index postfix on a call
    // result is scalar whatever the callee returns (`texture(s, uv).r`,
    // `getPos().y`, `make().x`): strip the postfix run and judge the
    // call that spans what remains. A wider swizzle (`.xy`) or a
    // postfix on a non-call base keeps the old verdict.
    {
        let mut postfix_core = core;
        loop {
            let b = postfix_core.as_bytes();
            if b.len() >= 2
                && b[b.len() - 2] == b'.'
                && "xyzwrgba".contains(b[b.len() - 1] as char)
                && postfix_core[..b.len() - 2].ends_with(')')
            {
                postfix_core = postfix_core[..b.len() - 2].trim_end();
                continue;
            }
            if b.last() == Some(&b']') {
                // Balanced open for the trailing index.
                let mut depth = 0i32;
                let mut open = None;
                for (idx, &ch) in b.iter().enumerate().rev() {
                    match ch {
                        b']' => depth += 1,
                        b'[' => {
                            depth -= 1;
                            if depth == 0 {
                                open = Some(idx);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(open) = open.filter(|&o| o > 0 && b[o - 1] == b')') {
                    postfix_core = postfix_core[..open].trim_end();
                    continue;
                }
            }
            break;
        }
        if postfix_core.len() != core.len() && call_spans_whole_expression(postfix_core) {
            return true;
        }
    }
    if is_scalar_wrapped_source_depth(
        core,
        widths,
        elem_widths,
        nested_widths,
        field_dims,
        struct_fields,
        var_structs,
        depth,
    ) {
        return true;
    }
    if has_top_level_comparison(core) {
        return true;
    }
    if let Some((then_b, else_b)) = split_top_level_ternary(core) {
        return is_scalar_typed_expr_depth(
            then_b,
            widths,
            elem_widths,
            nested_widths,
            field_dims,
            struct_fields,
            var_structs,
            depth + 1,
        ) && is_scalar_typed_expr_depth(
            else_b,
            widths,
            elem_widths,
            nested_widths,
            field_dims,
            struct_fields,
            var_structs,
            depth + 1,
        );
    }
    if call_spans_whole_expression(core) {
        if let Some(open) = core.find('(') {
            let callee = core[..open].trim();
            if !callee.is_empty()
                && callee
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                if matches!(callee, "float" | "int" | "uint" | "bool")
                    || widths.get(callee) == Some(&1)
                {
                    return true;
                }
                // Always-scalar results, whatever the argument width
                // (`dot(vec, vec)`, `length(vec)`): a scalar store or
                // splat applies even to vector arguments.
                const ALWAYS_SCALAR_BUILTINS: &[&str] =
                    &["dot", "length", "distance", "determinant"];
                if ALWAYS_SCALAR_BUILTINS.contains(&callee) {
                    return true;
                }
                // Elementwise builtins: scalar exactly when their
                // arguments are (the `vec_arg` check below).
                const SCALAR_BUILTINS: &[&str] = &[
                    "step",
                    "smoothstep",
                    "sign",
                    "saturate",
                    "clamp",
                    "min",
                    "max",
                    "pow",
                    "lerp",
                    "mix",
                    "fmod",
                    "frac",
                    "fract",
                    "mod",
                    "modf",
                    "fma",
                    "abs",
                    "sin",
                    "cos",
                    "tan",
                    "asin",
                    "acos",
                    "atan",
                    "atan2",
                    "sinh",
                    "cosh",
                    "tanh",
                    "asinh",
                    "acosh",
                    "atanh",
                    "sqrt",
                    "inversesqrt",
                    "rsqrt",
                    "exp",
                    "exp2",
                    "log",
                    "log2",
                    "floor",
                    "ceil",
                    "trunc",
                    "round",
                    "roundEven",
                    "isnan",
                    "isinf",
                    "ldexp",
                    "frexp",
                ];
                if SCALAR_BUILTINS.contains(&callee) {
                    // Generic-math overloads follow their arguments: a
                    // vector-typed argument (wide bare chain without a
                    // single-component swizzle, vector constructor, or
                    // texture sample) makes the call vector-typed.
                    let args = &core[open + 1..core.len() - 1];
                    let vec_arg = split_top_level(args).iter().any(|a| {
                        let a = a.trim();
                        a.starts_with("vec2(")
                            || a.starts_with("vec3(")
                            || a.starts_with("vec4(")
                            || a.starts_with("float2(")
                            || a.starts_with("float3(")
                            || a.starts_with("float4(")
                            // Texture-prefix classification needs a call
                            // boundary: a variable merely starting with
                            // `texture`/`texSample` (`textureColor`) is
                            // not a sampling call.
                            || {
                                let name_end = a
                                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                                    .unwrap_or(a.len());
                                let name = &a[..name_end];
                                (name.starts_with("texture")
                                    || name.starts_with("texSample"))
                                    && a[name_end..].trim_start().starts_with('(')
                            }
                            || (bare_chain_base(a)
                                .is_some_and(|b| widths.get(b).is_some_and(|w| *w > 1))
                                && !bare_chain_is_scalar(a, widths, elem_widths))
                    });
                    if !vec_arg {
                        return true;
                    }
                }
            }
        }
    }
    let operands = split_top_level_arithmetic(core);
    operands.len() >= 2
        && operands.iter().all(|o| {
            is_scalar_typed_expr_depth(
                o,
                widths,
                elem_widths,
                nested_widths,
                field_dims,
                struct_fields,
                var_structs,
                depth + 1,
            )
        })
}

/// Names of functions declared (defined or prototyped) in the
/// comment-stripped `body` with a scalar return type (`float`/`int`/
/// `uint`/`bool`): a name also declared with a vector/matrix return is
/// excluded as ambiguous. The caller encodes these at width 1 in the
/// widths map handed to `convert_vector_statement_typed`, whose splat
/// classification reads a width-1 callee as a scalar call (a variable
/// can never be called, so the encoding cannot alias a variable use).
fn scalar_returning_fn_names(body: &str) -> HashSet<String> {
    scalar_returning_fn_names_with_aliases(body, &HashMap::new())
}

/// `|alias1|alias2` (sorted) for the aliases in `aliases` whose
/// canonical type satisfies `pred` — the suffix joining a regex
/// type alternation so alias-typed declarations match beside the
/// builtin spellings.
fn alias_alt_suffix(aliases: &HashMap<String, String>, pred: impl Fn(&str) -> bool) -> String {
    let mut names: Vec<&String> = aliases
        .keys()
        .filter(|a| pred(&resolve_typedef_alias(a, aliases)))
        .collect();
    names.sort();
    names.iter().map(|n| format!("|{n}")).collect()
}

fn scalar_returning_fn_names_with_aliases(
    body: &str,
    aliases: &HashMap<String, String>,
) -> HashSet<String> {
    let collect = |pat: &str, set: &mut HashSet<String>| {
        if let Ok(re) = Regex::new(pat) {
            for c in re.captures_iter(body) {
                set.insert(c[1].to_string());
            }
        }
    };
    // `(?m)` so `^` also matches at line starts: without it a scalar
    // prototype after a preprocessor line (`#endif`/`#define`, which
    // ends in neither `;` nor `}`) was never recorded.
    let quals =
        r"(?m)(?:^|[;{}])\s*(?:(?:static|const|highp|mediump|lowp|flat|smooth|inline|extern)\s+)*";
    // Typedef-alias returns count by their canonical family
    // (`typedef float myf; myf getS()` is a scalar return).
    let scalar_alt = alias_alt_suffix(aliases, |r| matches!(r, "float" | "int" | "uint" | "bool"));
    let vector_alt = alias_alt_suffix(aliases, |r| {
        type_width(r) > 1 || crate::shader_preprocessor::parse_matrix_dims(r).is_some()
    });
    let mut scalar = HashSet::new();
    let mut other = HashSet::new();
    collect(
        &format!(r"{quals}(?:float|int|uint|bool{scalar_alt})\s+(\w+)\s*\("),
        &mut scalar,
    );
    collect(
        &format!(
            r"{quals}(?:vec[234]|ivec[234]|uvec[234]|bvec[234]|float[234]|int[234]|uint[234]|bool[234]|mat[234]{vector_alt})\s+(\w+)\s*\("
        ),
        &mut other,
    );
    scalar.retain(|n| {
        !other.contains(n)
            && !matches!(
                n.as_str(),
                "if" | "while"
                    | "for"
                    | "switch"
                    | "return"
                    | "float"
                    | "int"
                    | "uint"
                    | "bool"
                    | "void"
            )
    });
    scalar
}

/// Names of functions declared with a VECTOR return type, at their return
/// width — the vector analogue of [`scalar_returning_fn_names`]: recorded
/// in the widths map so `known_call_width` in the truncation pass reads a
/// declared `vec4 getWide()` result at width 4. A name also declared with
/// a scalar return, or with two different vector widths, is excluded as
/// ambiguous.
fn vector_returning_fn_widths(body: &str) -> HashMap<String, usize> {
    vector_returning_fn_widths_with_aliases(body, &HashMap::new())
}

fn vector_returning_fn_widths_with_aliases(
    body: &str,
    aliases: &HashMap<String, String>,
) -> HashMap<String, usize> {
    let quals =
        r"(?m)(?:^|[;{}])\s*(?:(?:static|const|highp|mediump|lowp|flat|smooth|inline|extern)\s+)*";
    // Alias returns count by canonical family on both sides of the
    // scalar/vector ambiguity split.
    let scalar_alt = alias_alt_suffix(aliases, |r| matches!(r, "float" | "int" | "uint" | "bool"));
    let vector_alt = alias_alt_suffix(aliases, |r| type_width(r) > 1);
    let mut scalar_all: HashSet<String> = HashSet::new();
    if let Ok(re) = Regex::new(&format!(
        r"{quals}(?:float|int|uint|bool{scalar_alt})\s+(\w+)\s*\("
    )) {
        for c in re.captures_iter(body) {
            scalar_all.insert(c[1].to_string());
        }
    }
    let mut widths: HashMap<String, Option<usize>> = HashMap::new();
    if let Ok(re) = Regex::new(&format!(
        r"{quals}(vec[234]|ivec[234]|uvec[234]|bvec[234]|float[234]|int[234]|uint[234]|bool[234]{vector_alt})\s+(\w+)\s*\("
    )) {
        for c in re.captures_iter(body) {
            let name = &c[2];
            if scalar_all.contains(name)
                || matches!(name, "if" | "while" | "for" | "switch" | "return" | "void")
            {
                continue;
            }
            let w = type_width(&resolve_typedef_alias(&c[1], aliases));
            if w <= 1 {
                continue;
            }
            widths
                .entry(name.to_string())
                .and_modify(|cur| {
                    if *cur != Some(w) {
                        *cur = None;
                    }
                })
                .or_insert(Some(w));
        }
    }
    widths
        .into_iter()
        .filter_map(|(name, w)| w.map(|w| (name, w)))
        .collect()
}

/// Whether `core` (whole-parens-stripped) is a scalar conversion wrap
/// (`float(flag)`, `float(true)`, `int(s)`) of a scalar source: the
/// bare-bool pass rewrites `vec2 d = flag` to `vec2 d = float(flag)`,
/// which is still a scalar splat source for a vecN target — the bare
/// chain/literal checks alone miss the wrapped form and leave an
/// invalid scalar→vecN store.
fn is_scalar_wrapped_source(
    core_in: &str,
    widths: &HashMap<String, usize>,
    elem_widths: &HashMap<String, usize>,
    nested_widths: &HashMap<String, usize>,
    field_dims: &StructFieldDims,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
) -> bool {
    is_scalar_wrapped_source_depth(
        core_in,
        widths,
        elem_widths,
        nested_widths,
        field_dims,
        struct_fields,
        var_structs,
        0,
    )
}

/// [`is_scalar_wrapped_source`] with the caller's recursion depth
/// threaded through the mutual recursion with
/// `is_scalar_typed_expr_depth`: previously the wrapped-source arm
/// re-entered the typed-expr check at depth 1 on every cycle, so
/// deeply nested casts (`float(float(float(…)))` thousands deep)
/// recursed without bound and overflowed the stack. Threading the
/// depth (and failing soft at the shared cap) bounds the cycle.
fn is_scalar_wrapped_source_depth(
    core_in: &str,
    widths: &HashMap<String, usize>,
    elem_widths: &HashMap<String, usize>,
    nested_widths: &HashMap<String, usize>,
    field_dims: &StructFieldDims,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    depth: usize,
) -> bool {
    if depth >= 32 {
        return false;
    }
    // A leading unary sign (from `-flag`, converted to `-float(flag)` by
    // the bool pass) hides the conversion prefix; strip signs and whole
    // parens until the wrapped core is exposed.
    let mut core = core_in.trim();
    for _ in 0..16 {
        core = strip_whole_parens(core).trim();
        match core.strip_prefix('-').or_else(|| core.strip_prefix('+')) {
            Some(rest) => core = rest.trim_start(),
            None => break,
        }
    }
    for conv in ["float", "int", "uint", "bool"] {
        let Some(rest) = core.strip_prefix(conv) else {
            continue;
        };
        let rest = rest.trim_start();
        if !rest.starts_with('(') || !call_spans_whole_expression(core) {
            continue;
        }
        let inner = strip_whole_parens(rest[1..rest.len() - 1].trim());
        // Unwrap unary `!`/`-`/`+` and nested scalar conversions the
        // negation/bool passes produce inside the wrap (`float(!bool(h))`
        // from `vec2 d = !h;`, `float(-bool(flag))` from `-flag`):
        // without this the inner `!bool(h)`/`-bool(flag)` read as a
        // non-scalar chain and the vecN splat was skipped.
        let mut scalar_core = inner;
        for _ in 0..16 {
            scalar_core = strip_whole_parens(scalar_core.trim()).trim();
            if !scalar_core.starts_with("!=") {
                if let Some(rest) = scalar_core.strip_prefix('!') {
                    scalar_core = rest.trim_start();
                    continue;
                }
            }
            if let Some(rest) = scalar_core
                .strip_prefix('-')
                .or_else(|| scalar_core.strip_prefix('+'))
            {
                scalar_core = rest.trim_start();
                continue;
            }
            let mut unwrapped: Option<&str> = None;
            for conv2 in ["float", "int", "uint", "bool"] {
                if let Some(r) = scalar_core.strip_prefix(conv2) {
                    let r = r.trim_start();
                    if r.starts_with('(') && call_spans_whole_expression(scalar_core) {
                        unwrapped = Some(strip_whole_parens(r[1..r.len() - 1].trim()));
                        break;
                    }
                }
            }
            match unwrapped {
                Some(u) => scalar_core = u,
                None => break,
            }
        }
        if scalar_core == "true" || scalar_core == "false" {
            return true;
        }
        if re!(
            r"^[-+]?(?:0[xX][0-9a-fA-F]+|(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][-+]?[0-9]+)?)[fFuU]?$"
        )
        .is_match(scalar_core)
        {
            return true;
        }
        // Scalar-typed expressions inside the wrap: comparisons
        // (`float(a < b)` from the bool pass), arithmetic over scalars
        // (`float(s * 2.0)`), and scalar-returning calls — the wrapped
        // source only exists because an earlier pass already typed the
        // inner expression as a scalar operand.
        if has_top_level_comparison(scalar_core)
            || is_scalar_typed_expr_depth(
                scalar_core,
                widths,
                elem_widths,
                nested_widths,
                field_dims,
                struct_fields,
                var_structs,
                depth + 1,
            )
        {
            return true;
        }
        if bare_chain_is_scalar_typed(
            scalar_core,
            widths,
            elem_widths,
            nested_widths,
            field_dims,
            struct_fields,
            var_structs,
        ) {
            return true;
        }
    }
    false
}

/// Float-evidence classification for an integral-preserving builtin's
/// (`abs`/`sign`) argument, by the argument's OUTERMOST callee rather
/// than a token grep over its text: a known int-returning call
/// (`hash`, bitcast/bitfield builtins, integer constructors) is never
/// float evidence however float-typed its own arguments are, a
/// float-returning builtin/constructor always is, and `abs`/`sign`
/// recurse into their argument. A bare head operand types by its
/// declared type / literal form. Unknown callees give no evidence.
fn int_flip_arg_is_float(arg: &str, decl_types: &HashMap<String, &'static str>) -> bool {
    int_flip_arg_is_float_depth(arg, decl_types, 0)
}

/// Depth-capped worker for [`int_flip_arg_is_float`]: `abs(sign(abs(…)))`
/// nesting recursed once per layer with no cap, so a crafted thousands-deep
/// nest overflowed the stack. Past the cap the argument is not float
/// evidence (fail-soft: the caller leaves the builtin alone).
fn int_flip_arg_is_float_depth(
    arg: &str,
    decl_types: &HashMap<String, &'static str>,
    depth: usize,
) -> bool {
    if depth > 32 {
        return false;
    }
    fn is_float_ctor(name: &str) -> bool {
        matches!(
            name,
            "float" | "vec2" | "vec3" | "vec4" | "float2" | "float3" | "float4"
        )
    }
    fn is_int_ctor(name: &str) -> bool {
        matches!(
            name,
            "int"
                | "uint"
                | "ivec2"
                | "ivec3"
                | "ivec4"
                | "uvec2"
                | "uvec3"
                | "uvec4"
                | "bvec2"
                | "bvec3"
                | "bvec4"
                | "bool"
                | "bool2"
                | "bool3"
                | "bool4"
                | "int2"
                | "int3"
                | "int4"
                | "uint2"
                | "uint3"
                | "uint4"
        )
    }
    let mut s = arg.trim();
    loop {
        let t = s.trim_start();
        if let Some(rest) = t.strip_prefix('(') {
            s = rest;
        } else if let Some(rest) = t.strip_prefix('-').or_else(|| t.strip_prefix('+')) {
            s = rest;
        } else {
            s = t;
            break;
        }
    }
    // Numeric literal head: float spellings only.
    let first = s.chars().next().unwrap_or(' ');
    if first.is_ascii_digit()
        || (first == '.' && s.chars().nth(1).is_some_and(|c| c.is_ascii_digit()))
    {
        let tok_end = s
            .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '.' || ch == '_'))
            .unwrap_or(s.len());
        let tok = &s[..tok_end];
        return tok.contains('.')
            || (!tok.starts_with("0x") && !tok.starts_with("0X") && tok.contains(['e', 'E']));
    }
    let word_end = s
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .unwrap_or(s.len());
    let name = &s[..word_end];
    if name.is_empty() {
        return false;
    }
    let rest = s[word_end..].trim_start();
    if rest.starts_with('(') {
        if is_int_ctor(name) {
            return false;
        }
        if is_float_ctor(name) {
            return true;
        }
        const INT_RETURNING_CALLS: &[&str] = &[
            "hash",
            "bitCount",
            "findLSB",
            "findMSB",
            "bitfieldExtract",
            "bitfieldReverse",
            "bitfieldInsert",
            "floatBitsToInt",
            "floatBitsToUint",
            "packHalf2x16",
            "packUnorm2x16",
            "packSnorm2x16",
            "packUnorm4x8",
            "packSnorm4x8",
        ];
        if INT_RETURNING_CALLS.contains(&name) {
            return false;
        }
        if matches!(name, "abs" | "sign") {
            let open = s.len() - rest.len();
            let Some(close) = matching_close_paren(s, open) else {
                return false;
            };
            let inner = &s[open + 1..close];
            return split_top_level(inner)
                .first()
                .is_some_and(|a| int_flip_arg_is_float_depth(a, decl_types, depth + 1));
        }
        // Strictly float-returning builtins (the `floor` family
        // included): evidence regardless of their arguments.
        const FLOAT_RETURNING_CALLS: &[&str] = &[
            "step",
            "smoothstep",
            "saturate",
            "lerp",
            "mix",
            "clamp",
            "min",
            "max",
            "pow",
            "floor",
            "ceil",
            "trunc",
            "round",
            "roundEven",
            "fract",
            "frac",
            "mod",
            "modf",
            "fmod",
            "fma",
            "sqrt",
            "rsqrt",
            "inversesqrt",
            "sin",
            "cos",
            "tan",
            "asin",
            "acos",
            "atan",
            "sinh",
            "cosh",
            "tanh",
            "exp",
            "exp2",
            "log",
            "log2",
            "log10",
            "radians",
            "degrees",
            "length",
            "distance",
            "dot",
            "cross",
            "normalize",
            "reflect",
            "refract",
            "faceforward",
        ];
        return FLOAT_RETURNING_CALLS.contains(&name);
    }
    matches!(
        decl_types.get(name).copied(),
        Some("float" | "vec2" | "vec3" | "vec4")
    )
}

/// Whether `expr` starts (after leading grouping parens / unary
/// `-`/`+`) with a float-returning builtin call (`step`, `lerp`, …):
/// `(step(…))` and `-step(…)` are float-valued initialisers exactly
/// like bare `step(…)`, but their first byte is `(`/`-`, so a
/// first-word check missed them and kept the `int` type storing a float.
fn expr_starts_with_float_builtin(expr: &str) -> bool {
    const FLOAT_BUILTINS: &[&str] = &[
        "step",
        "smoothstep",
        "sign",
        "saturate",
        "lerp",
        "mix",
        "clamp",
        "min",
        "max",
        "pow",
        "floor",
        "ceil",
        "trunc",
        "round",
        "roundEven",
        "fract",
        "frac",
        "mod",
        "modf",
        "fmod",
        "fma",
        "sqrt",
        "rsqrt",
        "inversesqrt",
        "sin",
        "cos",
        "tan",
        "asin",
        "acos",
        "atan",
        "sinh",
        "cosh",
        "tanh",
        "exp",
        "exp2",
        "log",
        "log2",
        "log10",
        "abs",
        "radians",
        "degrees",
        "length",
        "distance",
        "dist",
        "dot",
        "cross",
        "normalize",
        "reflect",
        "refract",
        "faceforward",
    ];
    let mut s = expr.trim_start();
    loop {
        if let Some(rest) = s.strip_prefix('(') {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix('-').or_else(|| s.strip_prefix('+')) {
            s = rest.trim_start();
        } else {
            break;
        }
    }
    let word_end = s
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .unwrap_or(s.len());
    FLOAT_BUILTINS.contains(&&s[..word_end]) && s[word_end..].trim_start().starts_with('(')
}

/// Identifier segments of a member/index assignment target
/// (`arr[i].pos`, `s.inner.pos`, `v.xy`): split at top-level `.`
/// (dots inside brackets belong to the index), each segment stripped
/// of its bracket suffixes.
fn target_chain_idents(target: &str) -> Vec<&str> {
    let target = target.trim();
    let bytes = target.as_bytes();
    let mut idents = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    fn push_seg<'t>(seg: &'t str, idents: &mut Vec<&'t str>) {
        let ident = seg.split('[').next().unwrap_or(seg).trim();
        if !ident.is_empty() {
            idents.push(ident);
        }
    }
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => depth += 1,
            b']' => depth = (depth - 1).max(0),
            b'.' if depth <= 0 => {
                push_seg(&target[start..i], &mut idents);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    push_seg(&target[start..], &mut idents);
    idents
}

fn is_swizzle_ident(s: &str) -> bool {
    (1..=4).contains(&s.len()) && s.chars().all(|c| "xyzwrgba".contains(c))
}

/// Width of an assignment target: a bare/indexed variable's declared
/// width, a swizzle target's component count, or a struct-field
/// target's field width resolved through the struct maps
/// (`s.pos` on a `vec3` field -> 3, `s.pos.xy` -> 2). An unknown
/// field (base not a known struct variable, or field not declared)
/// yields `None` so truncation is skipped exactly as before.
fn member_target_width(
    target: &str,
    widths: &HashMap<String, usize>,
    elem_widths: &HashMap<String, usize>,
    nested_widths: &HashMap<String, usize>,
    field_dims: &StructFieldDims,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
) -> Option<usize> {
    let idents = target_chain_idents(target);
    let base = idents.first().copied()?;
    if idents.len() == 1 {
        // Indexed bare target (`v[i]`, `arr[i]`, `m[i]`): the store width
        // is the element width — a scalar for a plain vector's component,
        // the element width for an array, a column for a matrix (two
        // indexes always land on a scalar). Bracket groups are counted
        // at the top level so a nested index expression (`v[arr[i]]`)
        // still counts as the single outer index.
        let mut groups = 0usize;
        let mut bracket_depth = 0i32;
        for &b in target.as_bytes() {
            match b {
                b'[' => {
                    if bracket_depth == 0 {
                        groups += 1;
                    }
                    bracket_depth += 1;
                }
                b']' => bracket_depth = (bracket_depth - 1).max(0),
                _ => {}
            }
        }
        // Arbitrary depth via the maps-only `width_after_indices`
        // walk: two indexes keep the recorded second-index width (2D
        // array element / matrix column, scalar for plain vectors and
        // matrices), and three-plus indexes land on the element width
        // for ≥3-deep arrays instead of always truncating to scalar.
        return bare_width_after_indices(base, groups, widths, elem_widths, nested_widths);
    }
    if let Some(start_struct) = var_structs.get(base) {
        // A bracket on the FINAL field segment (`s.field[i]`) indexes the
        // field value itself: a plain-vector field's component is a
        // scalar store (width 1), not the field width.
        let mut final_bracket_depth = 0i32;
        let mut last_dot: Option<usize> = None;
        for (bi, &b) in target.as_bytes().iter().enumerate() {
            match b {
                b'[' => final_bracket_depth += 1,
                b']' => final_bracket_depth = (final_bracket_depth - 1).max(0),
                b'.' if final_bracket_depth == 0 => last_dot = Some(bi),
                _ => {}
            }
        }
        // Indexes on the final field segment, counted at the top
        // level of that segment (`s.field[i][j]` -> 2).
        let final_seg = &target[last_dot.map_or(0, |d| d + 1)..];
        let final_indices = top_level_bracket_groups(final_seg);
        let mut cur: String = start_struct.clone();
        for (idx, member) in idents[1..].iter().enumerate() {
            let last = idx + 2 == idents.len();
            match struct_field_raw_type(struct_fields, &cur, member) {
                Some(raw) => {
                    if last {
                        // Field dims decide the indexed width: an array
                        // field's element (`s.arr[i]` -> vec4), a matrix
                        // field's column (`s.m[i]` -> rows), a plain
                        // vector field's component (`s.pos[i]` -> 1).
                        let nest = field_dims
                            .get(cur.as_str())
                            .and_then(|f| f.get(*member))
                            .copied()
                            .unwrap_or(0);
                        let w = width_after_indices(raw, nest, final_indices);
                        return (w > 0).then_some(w);
                    }
                    cur = raw.to_string();
                }
                None => {
                    if last && idx > 0 && is_swizzle_ident(member) {
                        return Some(member.len());
                    }
                    return None;
                }
            }
        }
        return None;
    }
    let last = idents.last().copied()?;
    if is_swizzle_ident(last) {
        Some(last.len())
    } else {
        None
    }
}

/// Raw type of a swizzle on a builtin-typed field: a single-component
/// swizzle yields the component scalar (`vec3` `.x` -> `float`, `ivec2`
/// `.y` -> `int`, `bvec2` `.x` -> `bool`); a wider swizzle yields the
/// same family's vector type at the swizzle width (`vec3` `.xy` ->
/// `vec2`). `None` for a non-builtin `raw`.
fn swizzle_component_raw_type(raw: &str, n: usize) -> Option<String> {
    if type_width(raw) == 0 || !(1..=4).contains(&n) {
        return None;
    }
    let (scalar, family) = if raw.starts_with("ivec") || (raw.starts_with("int") && raw.len() > 3) {
        ("int", "ivec")
    } else if raw.starts_with("uvec") || (raw.starts_with("uint") && raw.len() > 4) {
        ("uint", "uvec")
    } else if raw.starts_with("bvec") || (raw.starts_with("bool") && raw.len() > 4) {
        ("bool", "bvec")
    } else {
        ("float", "vec")
    };
    if n == 1 {
        Some(scalar.to_string())
    } else {
        Some(format!("{family}{n}"))
    }
}

/// Raw declared type of a struct-field assignment target's final
/// field, when the whole chain resolves through the struct maps.
fn member_target_raw_type(
    target: &str,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
) -> Option<String> {
    let idents = target_chain_idents(target);
    let base = idents.first().copied()?;
    if idents.len() < 2 {
        return None;
    }
    let mut cur: String = var_structs.get(base)?.clone();
    for (idx, member) in idents[1..].iter().enumerate() {
        let last = idx + 2 == idents.len();
        let Some(raw) = struct_field_raw_type(struct_fields, &cur, member) else {
            // A swizzle on a builtin-typed field (`s.pos.x`, `s.flags.xy`):
            // resolve to the component type instead of giving up.
            if last && is_swizzle_ident(member) {
                return swizzle_component_raw_type(&cur, member.len());
            }
            return None;
        };
        if last {
            return Some(raw.to_string());
        }
        cur = raw.to_string();
    }
    None
}

/// Statement-level HLSL conversions around vector widths:
///
/// - `vec2 a = 0.0, b = x;` -> a scalar literal initialising a vector gets its constructor;
/// - `vec2 da = v4 * s;` / `da = v4 * s;` / `da.xy *= v4;` -> a wider vector variable used
///   directly as an operand is truncated to the target width.
#[allow(dead_code)] // test/entry compat wrapper
fn convert_vector_statement(
    line: &str,
    widths: &HashMap<String, usize>,
    decl_types: &HashMap<String, &'static str>,
) -> String {
    convert_vector_statement_typed(
        line,
        widths,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        decl_types,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
    )
}

/// Depth-capped entry for [`convert_vector_statement_typed_depth`]:
/// the per-statement recursion is one frame per segment on the line,
/// so a crafted line with thousands of statements overflowed the
/// stack. The depth counter starts at 0 for each line.
#[allow(clippy::too_many_arguments)]
fn convert_vector_statement_typed(
    line: &str,
    widths: &HashMap<String, usize>,
    elem_widths: &HashMap<String, usize>,
    nested_widths: &HashMap<String, usize>,
    field_dims: &StructFieldDims,
    decl_types: &HashMap<String, &'static str>,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    type_aliases: &HashMap<String, String>,
) -> String {
    convert_vector_statement_typed_depth(
        line,
        widths,
        elem_widths,
        nested_widths,
        field_dims,
        decl_types,
        struct_fields,
        var_structs,
        type_aliases,
        0,
    )
}

#[allow(clippy::too_many_arguments)]
fn convert_vector_statement_typed_depth(
    line: &str,
    widths: &HashMap<String, usize>,
    elem_widths: &HashMap<String, usize>,
    nested_widths: &HashMap<String, usize>,
    struct_field_dims: &StructFieldDims,
    decl_types: &HashMap<String, &'static str>,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
    type_aliases: &HashMap<String, String>,
    depth: usize,
) -> String {
    // Fail-soft depth cap: past 64 nested statement segments on one
    // line, leave the rest verbatim instead of recursing to overflow.
    if depth >= 64 {
        return line.to_string();
    }
    // Typedef-alias spellings for the declaration patterns below
    // (`typedef vec3 MyV; MyV c = texture(…);`): an alias whose
    // canonical type matches a pattern's type alternation joins it,
    // and the matched token resolves back for width purposes.
    let sampled_alias_alt = alias_alt_suffix(type_aliases, |r| {
        matches!(
            r,
            "float" | "float2" | "float3" | "float4" | "vec2" | "vec3" | "vec4"
        )
    });
    let int_alias_alt = alias_alt_suffix(type_aliases, |r| matches!(r, "int" | "uint"));
    let decl_alias_alt = alias_alt_suffix(type_aliases, |r| {
        matches!(
            r,
            "vec2"
                | "vec3"
                | "vec4"
                | "float"
                | "float2"
                | "float3"
                | "float4"
                | "ivec2"
                | "ivec3"
                | "ivec4"
                | "uvec2"
                | "uvec3"
                | "uvec4"
                | "bvec2"
                | "bvec3"
                | "bvec4"
                | "int"
                | "int2"
                | "int3"
                | "int4"
                | "uint"
                | "uint2"
                | "uint3"
                | "uint4"
                | "bool"
                | "bool2"
                | "bool3"
                | "bool4"
        )
    });
    // `float v = texSample2D(...)` keeps the first channel; `int bar = step(...)` is a float in
    // HLSL terms (it later multiplies vectors).
    // Statements may start mid-line (after a `{`, `}` or `;` boundary), not
    // only at line start: the prefix group carries any preceding text on the
    // line verbatim (`void main() { float x = …; }` converts the inner decl).
    // Every return below recurses into the text after the statement it just
    // handled, so a line carrying several inline statements converts all of
    // them instead of returning after the first. It also recurses into
    // the matched prefix (`c[1]`, which ends before the matched statement
    // at a `;`/`{`/`}` boundary): a later statement's pattern would
    // otherwise swallow an earlier convertible one into its prefix
    // verbatim (`vec2 d = v4; vec3 c = texture(…);` kept `d` wide).
    let sampled = if sampled_alias_alt.is_empty() {
        re!(
            r"^((?:.*?[;{}):]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{}]*?:|\s*default\s*:)?\s*(?:(?:const|static|lowp|mediump|highp)\s+)*)(float[234]?|vec[234])\s+(\w+)\s*=\s*((?:texSample2D|texture|texSample2DLod|textureLod)\s*\(.*?\))\s*;(.*)$"
        )
        .clone()
    } else {
        Regex::new(&format!(
            r"^((?:.*?[;{{}}):]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{{}}]*?:|\s*default\s*:)?\s*(?:(?:const|static|lowp|mediump|highp)\s+)*)(float[234]?|vec[234]{sampled_alias_alt})\s+(\w+)\s*=\s*((?:texSample2D|texture|texSample2DLod|textureLod)\s*\(.*?\))\s*;(.*)$"
        ))
        .unwrap_or_else(|_| {
            re!(
                r"^((?:.*?[;{}):]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{}]*?:|\s*default\s*:)?\s*(?:(?:const|static|lowp|mediump|highp)\s+)*)(float[234]?|vec[234])\s+(\w+)\s*=\s*((?:texSample2D|texture|texSample2DLod|textureLod)\s*\(.*?\))\s*;(.*)$"
            )
            .clone()
        })
    };
    if let Some(c) = sampled.captures(line) {
        if call_spans_whole_expression(&c[4]) {
            // Target width from the declared type (resolved through
            // typedef aliases): `vec3 c = texture(..)` keeps only
            // `.xyz` of the vec4 sample (a scalar keeps `.x`).
            let ty = &c[2];
            let resolved_ty = resolve_typedef_alias(ty, type_aliases);
            let width = match type_width(&resolved_ty) {
                0 => ty
                    .chars()
                    .last()
                    .and_then(|ch| ch.to_digit(10))
                    .unwrap_or(1) as usize,
                w => w,
            };
            let call = truncate_texture_calls(&c[4], width);
            return format!(
                "{}{} {} = {};{}",
                &convert_vector_statement_typed_depth(
                    &c[1],
                    widths,
                    elem_widths,
                    nested_widths,
                    struct_field_dims,
                    decl_types,
                    struct_fields,
                    var_structs,
                    type_aliases,
                    depth + 1
                ),
                ty,
                &c[3],
                call,
                convert_vector_statement_typed_depth(
                    &c[5],
                    widths,
                    elem_widths,
                    nested_widths,
                    struct_field_dims,
                    decl_types,
                    struct_fields,
                    var_structs,
                    type_aliases,
                    depth + 1
                )
            );
        }
    }
    // Plain assignment to a scalar target (`x = texture(…);`, `v.x = …`):
    // the sample returns a vec4, so a width-1 target (or a 1-component
    // swizzle target) needs `.x` exactly like the declaration form above.
    // The prefix boundary may also be a brace-less substatement header
    // (`if (c) x = texture(…)`, `else x = …`, `for (…) x = …`): the header
    // closing paren or `else`/`do` ends it, not a `;`/`{`/`}` — otherwise
    // the assignment was read as the header itself and never got its `.x`.
    let sampled_plain = re!(
        r"^((?:.*?[;{}):]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{}]*?:|\s*default\s*:)?\s*)(\w+(?:\s*(?:\.\s*\w+|\[(?:[^\[\]]|\[(?:[^\[\]]|\[[^\[\]]*\])*\])*\])*))\s*=\s*((?:texSample2DLod|texSample2D|textureLod|texture)\s*\(.*?\))\s*;(.*)$"
    );
    if let Some(c) = sampled_plain.captures(line) {
        // Target width: a swizzle target's component count, a struct
        // field target's field width (`s.color = texture(…)` on a vec3
        // field truncates to `.xyz`), else the declared variable width.
        // An unknown field yields no width and the sample is left alone.
        // Any width below 4 truncates the sample (`.x` / `.xy` / `.xyz`),
        // not just scalars.
        let target_width = member_target_width(
            &c[2],
            widths,
            elem_widths,
            nested_widths,
            struct_field_dims,
            struct_fields,
            var_structs,
        );
        if let Some(w) = target_width.filter(|&w| (1..4).contains(&w)) {
            if call_spans_whole_expression(&c[3]) {
                return format!(
                    "{}{} = {};{}",
                    &convert_vector_statement_typed_depth(
                        &c[1],
                        widths,
                        elem_widths,
                        nested_widths,
                        struct_field_dims,
                        decl_types,
                        struct_fields,
                        var_structs,
                        type_aliases,
                        depth + 1
                    ),
                    c[2].trim_end(),
                    truncate_texture_calls(&c[3], w),
                    convert_vector_statement_typed_depth(
                        &c[4],
                        widths,
                        elem_widths,
                        nested_widths,
                        struct_field_dims,
                        decl_types,
                        struct_fields,
                        var_structs,
                        type_aliases,
                        depth + 1
                    )
                );
            }
        }
    }
    // `int`/`uint` declarations initialised from the float-returning
    // builtins become `float` declarations: in HLSL the result feeds
    // float arithmetic later, and a float→int store is rejected by
    // naga's GLSL front end. `clamp`/`min`/`max`/`pow` join the list
    // for the same reason (their HLSL result type follows the float
    // arguments WE authors pass); an all-int `clamp` keeps its value
    // through the float declaration, matching the step/mix shapes.
    let int_float = if int_alias_alt.is_empty() {
        re!(
            r"^((?:.*?[;{}):]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{}]*?:|\s*default\s*:)??\s*(?:(?:const|static|lowp|mediump|highp)\s+)*)((?:int|uint))(\s+.+)$"
        )
        .clone()
    } else {
        Regex::new(&format!(
            r"^((?:.*?[;{{}}):]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{{}}]*?:|\s*default\s*:)??\s*(?:(?:const|static|lowp|mediump|highp)\s+)*)((?:int|uint{int_alias_alt}))(\s+.+)$"
        ))
        .unwrap_or_else(|_| {
            re!(
                r"^((?:.*?[;{}):]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{}]*?:|\s*default\s*:)??\s*(?:(?:const|static|lowp|mediump|highp)\s+)*)((?:int|uint))(\s+.+)$"
            )
            .clone()
        })
    };
    if let Some(c) = int_float.captures(line) {
        // Only a declaration whose first declarator initialises from a
        // float-returning builtin converts; the type token is only
        // replaced for that declarator (per-declarator split, like the
        // fragment varyings): replacing the shared type token whole-line
        // flipped every grouped sibling (`int a = step(…), b = 2;` made
        // `b` a float too, breaking its int uses).
        let first_init_is_float_builtin = |decl: &str| -> bool {
            let Some(eq) = decl.find('=') else {
                return false;
            };
            let init = decl[eq + 1..].trim_start();
            if init.starts_with('=') {
                return false;
            }
            if !expr_starts_with_float_builtin(init) {
                return false;
            }
            // Integral-preserving builtins (`abs`, `floor`, …) return
            // their argument's type: flipping an `int` declarator to
            // `float` for an integer-valued call (`int a = abs(i);`)
            // broke every downstream integer use of `a`. Only flip
            // when the argument expression is float-typed (float
            // literal / float-declared var / float ctor or builtin
            // call), so the result context actually requires `float`;
            // an integer/unknown argument keeps the declared type and
            // the (integral) result stores as authored.
            let mut s = init;
            loop {
                let t = s.trim_start();
                if let Some(rest) = t.strip_prefix('(') {
                    s = rest;
                } else if let Some(rest) = t.strip_prefix('-').or_else(|| t.strip_prefix('+')) {
                    s = rest;
                } else {
                    s = t;
                    break;
                }
            }
            let word_end = s
                .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                .unwrap_or(s.len());
            let name = &s[..word_end];
            if !matches!(
                name,
                "abs" | "sign" | "floor" | "ceil" | "trunc" | "round" | "roundEven"
            ) {
                return true;
            }
            // Strictly float-returning builtins flip regardless of
            // their arguments (`int a = floor(i);` stores a float
            // result in HLSL terms); only the polymorphic `abs`/`sign`
            // consult their argument — by its outermost callee
            // (`int_flip_arg_is_float`), not a token grep over it.
            if matches!(name, "floor" | "ceil" | "trunc" | "round" | "roundEven") {
                return true;
            }
            if !matches!(name, "abs" | "sign") {
                return true;
            }
            let Some(open_rel) = s[word_end..].find('(') else {
                return true;
            };
            let open = word_end + open_rel;
            let Some(close) = matching_close_paren(s, open) else {
                return true;
            };
            let args = &s[open + 1..close];
            split_top_level(args)
                .first()
                .is_some_and(|a| int_flip_arg_is_float(a, decl_types))
        };
        let rest = &c[3];
        let semi = rest.find(';');
        let decl_src = match semi {
            Some(s) => &rest[..s],
            None => rest,
        };
        let declarators = split_top_level(decl_src.trim());
        // Function-header guard: `int f() { int a = step(…); }` reads
        // as an `int` declaration whose first declarator's first `=`
        // is the body's — converting flipped the *return type* to
        // float and left the inner store `int`. A function declarator
        // (name followed by `(`) or a `{` before the terminating `;`
        // means this `int`/`uint` is a return type, not a variable:
        // keep the header verbatim and convert only the body after
        // the opening brace.
        let is_fn_header = declarators
            .first()
            .is_some_and(|d| re!(r"^\w+\s*\(").is_match(d.trim()))
            || decl_src.contains('{');
        if is_fn_header {
            let ty_end = c.get(2).map(|m| m.end()).unwrap_or(0);
            if let Some(rel) = line[ty_end..].find('{') {
                let brace = ty_end + rel;
                // Recurse into the matched prefix like the decl
                // branches: a convertible statement riding in the
                // prefix before this header must not stay verbatim.
                let prefix_end = c.get(1).map(|m| m.end()).unwrap_or(0);
                return format!(
                    "{}{}{}",
                    convert_vector_statement_typed_depth(
                        &c[1],
                        widths,
                        elem_widths,
                        nested_widths,
                        struct_field_dims,
                        decl_types,
                        struct_fields,
                        var_structs,
                        type_aliases,
                        depth + 1
                    ),
                    &line[prefix_end..=brace],
                    convert_vector_statement_typed_depth(
                        &line[brace + 1..],
                        widths,
                        elem_widths,
                        nested_widths,
                        struct_field_dims,
                        decl_types,
                        struct_fields,
                        var_structs,
                        type_aliases,
                        depth + 1
                    )
                );
            }
            // Prototype-shaped: never convert the type token.
        } else if declarators
            .iter()
            .any(|d| first_init_is_float_builtin(d.trim()))
        {
            // Any declarator (not only the first) initialising from
            // a float builtin flips its own group; siblings keep
            // the declared int/uint type (`int b = 2, a = step(…);`
            // -> `int b = 2; float a = step(…);`).
            let ty = &c[2];
            let mut pieces: Vec<String> = Vec::new();
            let mut group: Vec<String> = Vec::new();
            let mut group_is_float = false;
            let flush = |pieces: &mut Vec<String>, group: &mut Vec<String>, is_float: bool| {
                if !group.is_empty() {
                    pieces.push(format!(
                        "{} {};",
                        if is_float { "float" } else { ty },
                        group.join(", ")
                    ));
                    group.clear();
                }
            };
            for d in &declarators {
                let d = d.trim();
                if d.is_empty() {
                    continue;
                }
                let is_float = first_init_is_float_builtin(d);
                if !group.is_empty() && is_float != group_is_float {
                    flush(&mut pieces, &mut group, group_is_float);
                }
                group_is_float = is_float;
                group.push(d.to_string());
            }
            flush(&mut pieces, &mut group, group_is_float);
            // The line prefix (preceding text / qualifiers) belongs to
            // the first emitted declaration only.
            let joined = if let Some((first, tail)) = pieces.split_first() {
                let mut s = format!(
                    "{}{first}",
                    &convert_vector_statement_typed_depth(
                        &c[1],
                        widths,
                        elem_widths,
                        nested_widths,
                        struct_field_dims,
                        decl_types,
                        struct_fields,
                        var_structs,
                        type_aliases,
                        depth + 1
                    )
                );
                for p in tail {
                    s.push(' ');
                    s.push_str(p);
                }
                s
            } else {
                format!("{}{}", &c[1], &c[2])
            };
            return match semi {
                Some(s) => format!(
                    "{}{}",
                    joined,
                    convert_vector_statement_typed_depth(
                        &rest[s + 1..],
                        widths,
                        elem_widths,
                        nested_widths,
                        struct_field_dims,
                        decl_types,
                        struct_fields,
                        var_structs,
                        type_aliases,
                        depth + 1
                    )
                ),
                None => joined,
            };
        }
        // Not a float-builtin initialisation: fall through to the
        // generic declaration pattern below.
    }
    // Scalar types (`float`/`int`/`uint` with no width digit) truncate to
    // width 1 exactly like `.x` assignments do (`float x = color;` ->
    // `float x = color.x;`); the old pattern required a digit, so scalar
    // declarations were never truncated.
    // Generic patterns carry the same `)`/`else`/`do` prefixes as the
    // sampled patterns above: a brace-less substatement (`else vec2 a = …`,
    // `if (c) x = wideVec;`, `for (…) vec4 d = …`) must not read its header
    // as the statement start and skip the conversion.
    let decl = if decl_alias_alt.is_empty() {
        re!(
            r"^((?:.*?[;{}):]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{}]*?:|\s*default\s*:)?\s*)((?:(?:const|static|lowp|mediump|highp)\s+)*)(vec[234]|float[234]?|ivec[234]|uvec[234]|bvec[234]|int[234]|uint[234]|bool[234]|int|uint|bool)\s+(.+?)\s*;(.*)$"
        )
        .clone()
    } else {
        Regex::new(&format!(
            r"^((?:.*?[;{{}}):]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{{}}]*?:|\s*default\s*:)?\s*)((?:(?:const|static|lowp|mediump|highp)\s+)*)(vec[234]|float[234]?|ivec[234]|uvec[234]|bvec[234]|int[234]|uint[234]|bool[234]|int|uint|bool{decl_alias_alt})\s+(.+?)\s*;(.*)$"
        ))
        .unwrap_or_else(|_| {
            re!(
                r"^((?:.*?[;{}):]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{}]*?:|\s*default\s*:)?\s*)((?:(?:const|static|lowp|mediump|highp)\s+)*)(vec[234]|float[234]?|ivec[234]|uvec[234]|bvec[234]|int[234]|uint[234]|bool[234]|int|uint|bool)\s+(.+?)\s*;(.*)$"
            )
            .clone()
        })
    };
    // LHS may be bare, indexed (`arr[i] = ...`, width from the array's declaration),
    // carry a 1–4 component swizzle (`da.x = ...` truncates to a scalar), or be a
    // struct-field member target (`s.pos`, `arr[i].color`, `s.pos.xy` — width from
    // the field's declared type via the struct maps; unknown fields skip).
    let assign = re!(
        r"^((?:.*?[;{}):]|\s*.*?\b(?:else|do)\b|\s*case\b[^;{}]*?:|\s*default\s*:)?\s*)(\w+(?:\s*(?:\.\s*\w+|\[(?:[^\[\]]|\[(?:[^\[\]]|\[[^\[\]]*\])*\])*\])*))\s*(\+=|-=|\*=|/=|&=|\|=|\^=|<<=|>>=|%=|=)\s*([^=].*?)\s*;(.*)$"
    );
    if let Some(c) = decl.captures(line) {
        if !c[4].contains('=') {
            let cut = line.len() - c[5].len();
            // Recurse into the matched prefix (`c[1]`): the greedy
            // optional prefix can match a LATER bare declarator with
            // an earlier convertible statement riding in the prefix
            // (`vec2 e = palette[i].xyzw; vec2 g; …` matches `g`), and
            // emitting the head verbatim left that statement
            // unconverted. The matched statement itself stays verbatim.
            let prefix_end = c.get(1).map(|m| m.end()).unwrap_or(0);
            return format!(
                "{}{}{}",
                convert_vector_statement_typed_depth(
                    &c[1],
                    widths,
                    elem_widths,
                    nested_widths,
                    struct_field_dims,
                    decl_types,
                    struct_fields,
                    var_structs,
                    type_aliases,
                    depth + 1
                ),
                &line[prefix_end..cut],
                convert_vector_statement_typed_depth(
                    &c[5],
                    widths,
                    elem_widths,
                    nested_widths,
                    struct_field_dims,
                    decl_types,
                    struct_fields,
                    var_structs,
                    type_aliases,
                    depth + 1
                )
            );
        }
        // A function definition/pointer declarator (`float BlendFoo(float b)
        // { return l >= 1.0 ? …; }`) matches the scalar-decl shape with the
        // `=` of a comparison inside its body: never a variable declaration.
        if split_top_level(&c[4])
            .first()
            .is_some_and(|d| re!(r"^\w+\s*\(").is_match(d.trim()))
        {
            let cut = line.len() - c[5].len();
            // Recurse into the matched prefix (`c[1]`): the greedy
            // optional prefix can match a LATER bare declarator with
            // an earlier convertible statement riding in the prefix
            // (`vec2 e = palette[i].xyzw; vec2 g; …` matches `g`), and
            // emitting the head verbatim left that statement
            // unconverted.
            let prefix_end = c.get(1).map(|m| m.end()).unwrap_or(0);
            // Function-header guard: keep the header (through the
            // body `{`) verbatim and recurse into the BODY segment
            // like the int-float branch above — emitting the whole
            // head verbatim (only prefix/tail recursed) left a
            // one-line body's first statement untruncated
            // (`vec2 f() { d = wide; … }` kept `d = wide`).
            if let Some(rel) = line[prefix_end..cut].find('{') {
                let brace = prefix_end + rel;
                return format!(
                    "{}{}{}",
                    convert_vector_statement_typed_depth(
                        &c[1],
                        widths,
                        elem_widths,
                        nested_widths,
                        struct_field_dims,
                        decl_types,
                        struct_fields,
                        var_structs,
                        type_aliases,
                        depth + 1
                    ),
                    &line[prefix_end..=brace],
                    convert_vector_statement_typed_depth(
                        &line[brace + 1..],
                        widths,
                        elem_widths,
                        nested_widths,
                        struct_field_dims,
                        decl_types,
                        struct_fields,
                        var_structs,
                        type_aliases,
                        depth + 1
                    )
                );
            }
            return format!(
                "{}{}{}",
                convert_vector_statement_typed_depth(
                    &c[1],
                    widths,
                    elem_widths,
                    nested_widths,
                    struct_field_dims,
                    decl_types,
                    struct_fields,
                    var_structs,
                    type_aliases,
                    depth + 1
                ),
                &line[prefix_end..cut],
                convert_vector_statement_typed_depth(
                    &c[5],
                    widths,
                    elem_widths,
                    nested_widths,
                    struct_field_dims,
                    decl_types,
                    struct_fields,
                    var_structs,
                    type_aliases,
                    depth + 1
                )
            );
        }
        let ty = c[3].to_string();
        // Width/family from the canonical spelling (typedef aliases
        // resolve through `type_aliases`); the declaration keeps the
        // authored alias token.
        let resolved_ty = resolve_typedef_alias(&ty, type_aliases);
        let n: usize = match type_width(&resolved_ty) {
            0 => ty
                .chars()
                .last()
                .and_then(|ch| ch.to_digit(10))
                .unwrap_or(1) as usize,
            w => w,
        };
        let vec_ty = if n == 1 {
            ty.clone()
        } else if resolved_ty.starts_with("ivec")
            || (resolved_ty.starts_with("int") && resolved_ty.len() > 3)
        {
            format!("ivec{n}")
        } else if resolved_ty.starts_with("uvec")
            || (resolved_ty.starts_with("uint") && resolved_ty.len() > 4)
        {
            format!("uvec{n}")
        } else if resolved_ty.starts_with("bvec")
            || (resolved_ty.starts_with("bool") && resolved_ty.len() > 4)
        {
            format!("bvec{n}")
        } else {
            format!("vec{n}")
        };
        let declarators: Vec<String> = split_top_level(&c[4])
            .into_iter()
            .map(|d| match d.split_once('=') {
                Some((name, init))
                    if !init.starts_with('=')
                        && !name.contains('(')
                        && !matches!(name.trim_end().chars().last(), Some('>' | '<' | '!')) =>
                {
                    let init = init.trim();
                    // Scalar → vector declaration splat: numeric literals
                    // in every float form (exponent included — the old
                    // decimal-only pattern left `vec2 d = 1e-3;` bare)
                    // and width-1 variables/chains (`vec2 d = s;`,
                    // `vec2 d = v.y;`), which a float→vecN store rejects.
                    let core = strip_whole_parens(init);
                    let is_numeric_literal = re!(r"^[-+]?(?:0[xX][0-9a-fA-F]+|(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][-+]?[0-9]+)?)[fFuU]?$").is_match(core);
                    let scalar_core = core
                        .strip_prefix('-')
                        .or_else(|| core.strip_prefix('+'))
                        .unwrap_or(core)
                        .trim();
                    let is_scalar_chain = bare_chain_is_scalar_typed(
                        scalar_core,
                        widths,
                        elem_widths,
                        nested_widths,
                        struct_field_dims,
                        struct_fields,
                        var_structs,
                    );
                    if n > 1
                        && (is_numeric_literal
                            || core == "true"
                            || core == "false"
                            || is_scalar_chain
                            || is_scalar_wrapped_source(core, widths, elem_widths, nested_widths, struct_field_dims, struct_fields, var_structs)
                            || is_scalar_typed_expr(core, widths, elem_widths, nested_widths, struct_field_dims, struct_fields, var_structs))
                    {
                        format!("{} = {vec_ty}({init})", name.trim())
                    } else {
                        // Texture-sample results truncate to the declared
                        // width first (call interiors stay verbatim), then
                        // wider bare operands outside calls.
                        let init = truncate_texture_calls(init, n);
                        format!(
                            "{} = {}",
                            name.trim(),
                            truncate_operands_typed_full(
                                &init,
                                n,
                                widths,
                                elem_widths,
                                nested_widths,
                                struct_field_dims,
                                struct_fields,
                                var_structs,
                            )
                        )
                    }
                }
                _ => d.trim().to_string(),
            })
            .collect();
        return format!(
            "{}{}{} {};",
            &convert_vector_statement_typed_depth(
                &c[1],
                widths,
                elem_widths,
                nested_widths,
                struct_field_dims,
                decl_types,
                struct_fields,
                var_structs,
                type_aliases,
                depth + 1
            ),
            &c[2],
            ty,
            declarators.join(", ")
        ) + &convert_vector_statement_typed_depth(
            &c[5],
            widths,
            elem_widths,
            nested_widths,
            struct_field_dims,
            decl_types,
            struct_fields,
            var_structs,
            type_aliases,
            depth + 1,
        );
    }
    if let Some(c) = assign.captures(line) {
        let tail = |line: &str, tail: &str| -> String {
            let cut = line.len() - tail.len();
            // Recurse into the matched prefix (`c[1]`) like the decl
            // branches: an unchanged assignment matched after a
            // convertible statement riding in its prefix must not
            // emit that statement verbatim. The matched assignment
            // itself stays verbatim.
            let prefix_end = c.get(1).map(|m| m.end()).unwrap_or(0);
            format!(
                "{}{}{}",
                convert_vector_statement_typed_depth(
                    &c[1],
                    widths,
                    elem_widths,
                    nested_widths,
                    struct_field_dims,
                    decl_types,
                    struct_fields,
                    var_structs,
                    type_aliases,
                    depth + 1
                ),
                &line[prefix_end..cut],
                convert_vector_statement_typed_depth(
                    tail,
                    widths,
                    elem_widths,
                    nested_widths,
                    struct_field_dims,
                    decl_types,
                    struct_fields,
                    var_structs,
                    type_aliases,
                    depth + 1
                )
            )
        };
        let target_idents = target_chain_idents(&c[2]);
        let target_base = target_idents.first().copied().unwrap_or("");
        let n_opt = member_target_width(
            &c[2],
            widths,
            elem_widths,
            nested_widths,
            struct_field_dims,
            struct_fields,
            var_structs,
        );
        let n = n_opt.unwrap_or(1);
        let rhs = if n_opt.is_some() {
            let rhs = truncate_texture_calls(&c[4], n);
            truncate_operands_typed_full(
                &rhs,
                n,
                widths,
                elem_widths,
                nested_widths,
                struct_field_dims,
                struct_fields,
                var_structs,
            )
        } else {
            c[4].to_string()
        };
        // Scalar → vector assignment splats through the target's
        // constructor (`vec2 d; d = 0.0;` / `d.xy = 0.0;` /
        // `d = strength;`): a float→vecN store is rejected by naga,
        // while declarations already splat literals (the `=` guard
        // keeps compound assignments, valid component-wise, bare).
        // The constructor family follows the target's declared type.
        let rhs_splat = if c[3] == *"=" && n > 1 {
            let core = {
                let mut t = rhs.trim();
                while t.starts_with('(')
                    && matching_close_paren(t, 0).is_some_and(|cl| cl == t.len() - 1)
                {
                    t = t[1..t.len() - 1].trim();
                }
                t
            };
            // Every float literal form splats (exponent included — the
            // old decimal-only pattern left `d = 1e-3;` bare), as do
            // width-1 variables and single-component chains (`s`,
            // `s.y`, `arr[i]`, optionally signed).
            let is_literal = re!(r"^[-+]?(?:0[xX][0-9a-fA-F]+|(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][-+]?[0-9]+)?)[fFuU]?$").is_match(core);
            let scalar_core = core
                .strip_prefix('-')
                .or_else(|| core.strip_prefix('+'))
                .unwrap_or(core)
                .trim();
            let is_scalar_var = bare_chain_is_scalar_typed(
                scalar_core,
                widths,
                elem_widths,
                nested_widths,
                struct_field_dims,
                struct_fields,
                var_structs,
            );
            is_literal
                || core == "true"
                || core == "false"
                || is_scalar_var
                || is_scalar_wrapped_source(
                    core,
                    widths,
                    elem_widths,
                    nested_widths,
                    struct_field_dims,
                    struct_fields,
                    var_structs,
                )
                || is_scalar_typed_expr(
                    core,
                    widths,
                    elem_widths,
                    nested_widths,
                    struct_field_dims,
                    struct_fields,
                    var_structs,
                )
        } else {
            false
        };
        // Plain assignment (not a declaration, so the type cannot
        // change) of a float-returning builtin result to an int/uint
        // target wraps in the target constructor (`b = uint(step(…));`):
        // a float→uint store is rejected by naga, and the declaration
        // conversion above only covers `uint b = step(…)` initialisers.
        let bare_or_single_swizzle = target_idents.len() == 1
            || (target_idents.len() == 2
                && target_idents[1].len() == 1
                && is_swizzle_ident(target_idents[1]));
        let int_wrap = if c[3] == *"="
            && bare_or_single_swizzle
            && matches!(
                decl_types.get(target_base).copied(),
                Some("int" | "uint" | "ivec2" | "ivec3" | "ivec4" | "uvec2" | "uvec3" | "uvec4")
            ) {
            // Bare int-vector target splats through its `ivec{n}`/
            // `uvec{n}` family; a single-component swizzle target
            // (`v.x = …` on an ivec3) stores a scalar, so it wraps
            // through the scalar `int(`/`uint(` family.
            let recorded = decl_types.get(target_base).copied().unwrap_or("float");
            let fam: &'static str = if target_idents.len() == 2 {
                if recorded.starts_with('u') {
                    "uint"
                } else {
                    "int"
                }
            } else {
                recorded
            };
            let t = rhs.trim();
            if expr_starts_with_float_builtin(t) && !t.starts_with(&format!("{fam}(")) {
                Some(format!("{fam}({t})"))
            } else {
                None
            }
        } else {
            None
        };
        if n_opt.is_none() && int_wrap.is_none() {
            return tail(line, &c[5]);
        }
        let rhs = if let Some(wrapped) = int_wrap {
            wrapped
        } else if rhs_splat {
            let vec_ty = match member_target_raw_type(&c[2], struct_fields, var_structs) {
                Some(raw)
                    if raw.starts_with("ivec") || (raw.starts_with("int") && raw.len() > 3) =>
                {
                    format!("ivec{n}")
                }
                Some(raw)
                    if raw.starts_with("uvec") || (raw.starts_with("uint") && raw.len() > 4) =>
                {
                    format!("uvec{n}")
                }
                Some(raw)
                    if raw.starts_with("bvec") || (raw.starts_with("bool") && raw.len() > 4) =>
                {
                    format!("bvec{n}")
                }
                Some(_) => format!("vec{n}"),
                None => match decl_types.get(target_base).copied() {
                    // Bool-vector targets splat through `bvec{n}`: the
                    // recorded `bvecN`/`boolN` family (now in
                    // `decl_types`) must not fall back to `vec{n}`,
                    // which mismatches a `bvec2 x; x = flag;` store.
                    Some("bool") | Some("bvec2") | Some("bvec3") | Some("bvec4") => {
                        format!("bvec{n}")
                    }
                    Some("int" | "ivec2" | "ivec3" | "ivec4") => format!("ivec{n}"),
                    Some("uint" | "uvec2" | "uvec3" | "uvec4") => format!("uvec{n}"),
                    _ => format!("vec{n}"),
                },
            };
            format!("{vec_ty}({})", rhs.trim())
        } else if rhs == c[4] {
            return tail(line, &c[5]);
        } else {
            rhs
        };
        return format!(
            "{}{} {} {rhs};{}",
            &convert_vector_statement_typed_depth(
                &c[1],
                widths,
                elem_widths,
                nested_widths,
                struct_field_dims,
                decl_types,
                struct_fields,
                var_structs,
                type_aliases,
                depth + 1
            ),
            c[2].trim_end(),
            &c[3],
            convert_vector_statement_typed_depth(
                &c[5],
                widths,
                elem_widths,
                nested_widths,
                struct_field_dims,
                decl_types,
                struct_fields,
                var_structs,
                type_aliases,
                depth + 1
            )
        );
    }
    line.to_string()
}

/// Whether the first `(` of `expr` is closed by its last character (one call spans it all).
fn call_spans_whole_expression(expr: &str) -> bool {
    let Some(open) = expr.find('(') else {
        return false;
    };
    let mut depth = 0i32;
    for (i, ch) in expr.char_indices().skip_while(|&(i, _)| i < open) {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1 == expr.len();
                }
            }
            _ => {}
        }
    }
    false
}

/// Splits on commas that are not nested in brackets. Brace depth counts
/// too: an array brace initializer (`float w[3]={1.0,u_x,2.0}`) is one
/// declarator, and splitting inside its braces marked `w` constant from
/// the `{1.0` fragment while truncating only the first element of a
/// `vec2 d[2]={wide,wide}` declaration.
fn split_top_level(s: &str) -> Vec<&str> {
    let (mut parts, mut depth, mut start) = (Vec::new(), 0i32, 0usize);
    for (i, ch) in s.char_indices() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

/// Appends a swizzle to every bare wider-vector variable of `expr` that is not inside a call or
/// constructor (those take the full vector legitimately), and truncates
/// the RESULTS of wider constructor/texture calls at the expression
/// top level (`vec4(…)` into a float target becomes `vec4(…).x`, like
/// the texture-call truncation): call interiors stay verbatim.
#[allow(dead_code)] // test/entry compat wrapper
fn truncate_operands(expr: &str, width: usize, widths: &HashMap<String, usize>) -> String {
    truncate_operands_typed(
        expr,
        width,
        widths,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
    )
}

fn truncate_operands_typed(
    expr: &str,
    width: usize,
    widths: &HashMap<String, usize>,
    elem_widths: &HashMap<String, usize>,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
) -> String {
    truncate_operands_typed_full(
        expr,
        width,
        widths,
        elem_widths,
        &HashMap::new(),
        &HashMap::new(),
        struct_fields,
        var_structs,
    )
}

fn truncate_operands_typed_full(
    expr: &str,
    width: usize,
    widths: &HashMap<String, usize>,
    elem_widths: &HashMap<String, usize>,
    nested_widths: &HashMap<String, usize>,
    field_dims: &StructFieldDims,
    struct_fields: &StructFieldTypes,
    var_structs: &StructVarTypes,
) -> String {
    // Width 1 (a `.x` swizzle assignment or a scalar target) truncates wider
    // operands to `.x` exactly like the vector widths truncate to their swizzle;
    // returning early left `da.x = v4;` assigning a vec4 to a component.
    if !(1..=4).contains(&width) {
        return expr.to_string();
    }
    // Width of a plain argument expression, for the builtin-call
    // family below: bare/swizzled variables by the recorded widths,
    // constructors and nested known calls by name, struct-field
    // chains by the struct tables, binaries/ternaries by their
    // widest operand branch. Anything else is unknown (`None`).
    fn simple_expr_width(
        s: &str,
        widths: &HashMap<String, usize>,
        struct_fields: &StructFieldTypes,
        var_structs: &StructVarTypes,
        rec_depth: usize,
    ) -> Option<usize> {
        if rec_depth > 8 {
            return None;
        }
        let mut t = s.trim();
        while let Some(rest) = t
            .strip_prefix('-')
            .or_else(|| t.strip_prefix('+'))
            .or_else(|| t.strip_prefix('!'))
        {
            t = rest.trim_start();
        }
        while t.starts_with('(') && matching_close_paren(t, 0).is_some_and(|c| c == t.len() - 1) {
            t = t[1..t.len() - 1].trim();
        }
        if t.is_empty() {
            return None;
        }
        // NOTE: no digit-first shortcut here: a digit-led expression can
        // still be a ternary/binary (`1 ? v4 : v2`, `2.0 * v3`) whose
        // width is its widest operand, not 1. The lone-literal case is
        // handled after the ternary/binary analysis below.
        // Ternary: widest branch (the condition's width is irrelevant).
        {
            let bytes = t.as_bytes();
            let mut depth = 0i32;
            let mut question = None;
            for (i, &b) in bytes.iter().enumerate() {
                match b {
                    b'(' | b'[' | b'{' => depth += 1,
                    b')' | b']' | b'}' => depth -= 1,
                    b'?' if depth <= 0 => {
                        question = Some(i);
                        break;
                    }
                    _ => {}
                }
            }
            if let Some(q) = question {
                let rest = &t[q + 1..];
                let mut depth = 0i32;
                let mut nested = 0i32;
                let mut colon = None;
                for (i, ch) in rest.char_indices() {
                    match ch {
                        '(' | '[' | '{' => depth += 1,
                        ')' | ']' | '}' => depth -= 1,
                        '?' if depth <= 0 => nested += 1,
                        ':' if depth <= 0 => {
                            if nested == 0 {
                                colon = Some(i);
                                break;
                            }
                            nested -= 1;
                        }
                        _ => {}
                    }
                }
                let colon = colon?;
                let a = simple_expr_width(
                    &rest[..colon],
                    widths,
                    struct_fields,
                    var_structs,
                    rec_depth + 1,
                );
                let b = simple_expr_width(
                    &rest[colon + 1..],
                    widths,
                    struct_fields,
                    var_structs,
                    rec_depth + 1,
                );
                return match (a, b) {
                    (Some(x), Some(y)) => Some(x.max(y)),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    (None, None) => None,
                };
            }
        }
        // Binary expression: widest operand (top-level operators only;
        // a leading sign was stripped above, exponent signs sit inside
        // numeric operands whose first char is a digit).
        {
            let bytes = t.as_bytes();
            let mut depth = 0i32;
            let mut prev_sig: Option<u8> = None;
            let mut split_at: Option<usize> = None;
            for (i, &b) in bytes.iter().enumerate() {
                match b {
                    b'(' | b'[' | b'{' => depth += 1,
                    b')' | b']' | b'}' => depth -= 1,
                    b'+' | b'-' | b'*' | b'/' | b'%' if depth <= 0 => {
                        if prev_sig
                            .is_some_and(|p| !(p.is_ascii_alphanumeric() || p == b'_' || p == b'.'))
                        {
                            // unary position: not a binary split
                        } else if split_at.is_none() {
                            split_at = Some(i);
                        }
                    }
                    _ => {}
                }
                if !b.is_ascii_whitespace() {
                    prev_sig = Some(b);
                }
            }
            if split_at.is_some() {
                let mut best: Option<usize> = None;
                let mut start = 0usize;
                let mut depth = 0i32;
                let mut prev_sig: Option<u8> = None;
                let mut segs: Vec<&str> = Vec::new();
                for i in 0..=bytes.len() {
                    let at_end = i == bytes.len();
                    let is_op = !at_end && {
                        let b = bytes[i];
                        matches!(b, b'+' | b'-' | b'*' | b'/' | b'%')
                            && depth <= 0
                            && prev_sig.is_some_and(|p| {
                                p.is_ascii_alphanumeric() || p == b'_' || p == b'.'
                            })
                    };
                    if at_end || is_op {
                        segs.push(&t[start..i]);
                        start = i + 1;
                    }
                    if !at_end {
                        match bytes[i] {
                            b'(' | b'[' | b'{' => depth += 1,
                            b')' | b']' | b'}' => depth -= 1,
                            _ => {}
                        }
                        if !bytes[i].is_ascii_whitespace() {
                            prev_sig = Some(bytes[i]);
                        }
                    }
                }
                for seg in segs {
                    if let Some(w) =
                        simple_expr_width(seg, widths, struct_fields, var_structs, rec_depth + 1)
                    {
                        best = Some(best.unwrap_or(0).max(w));
                    }
                }
                if best.is_some() {
                    return best;
                }
            }
        }
        // Lone numeric literal (no top-level ternary/binary above took
        // it): width 1. Digit-first only reaches here when the whole
        // expression is the literal (binary segments recurse above).
        if t.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return Some(1);
        }
        // Base identifier and its postfix chain.
        let base_end = t
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(t.len());
        let base = &t[..base_end];
        if base.is_empty()
            || !base
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            return None;
        }
        let mut rest = t[base_end..].trim_start();
        // Call: whole-call or call-result swizzle (`v4(x).xy`).
        if let Some(after_open) = rest.strip_prefix('(') {
            let open = t.len() - rest.len();
            let _ = after_open;
            let Some(close) = matching_close_paren(t, open) else {
                return None;
            };
            let inner = &t[open + 1..close];
            let tail = t[close + 1..].trim();
            if tail.is_empty() {
                return known_call_width(
                    base,
                    Some(inner),
                    widths,
                    struct_fields,
                    var_structs,
                    rec_depth + 1,
                );
            }
            if let Some(run) = tail.strip_prefix('.') {
                if !run.is_empty() && run.len() <= 4 && run.chars().all(|c| "xyzwrgba".contains(c))
                {
                    return Some(run.len());
                }
            }
            return None;
        }
        if rest.is_empty() {
            return widths.get(base).copied().filter(|w| (1..=4).contains(w));
        }
        // Member/index chain: swizzles size themselves; struct fields
        // resolve through the tables; anything else is unknown here.
        let mut cur_struct: Option<String> = var_structs.get(base).cloned();
        let mut cur_builtin: Option<String> = None;
        while !rest.is_empty() {
            if let Some(after_dot) = rest.strip_prefix('.') {
                let run_end = after_dot
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after_dot.len());
                let member = &after_dot[..run_end];
                if member.is_empty() {
                    return None;
                }
                let is_swizzle =
                    member.len() <= 4 && member.chars().all(|c| "xyzwrgba".contains(c));
                if is_swizzle && cur_struct.is_none() {
                    // Vector swizzle on a plain variable / builtin field:
                    // the run length is the width when it ends the chain.
                    if after_dot[run_end..].trim().is_empty() {
                        return Some(member.len());
                    }
                    return None;
                }
                let Some(sname) = cur_struct.clone() else {
                    return None;
                };
                let Some(raw) = struct_field_raw_type(struct_fields, &sname, member) else {
                    return None;
                };
                if struct_fields.contains_key(raw) {
                    cur_struct = Some(raw.to_string());
                    cur_builtin = None;
                } else {
                    cur_builtin = Some(raw.to_string());
                    cur_struct = None;
                }
                rest = after_dot[run_end..].trim_start();
            } else if rest.starts_with('[') {
                // Indexed operand width needs element maps this helper
                // does not carry — leave unknown rather than guess.
                return None;
            } else {
                return None;
            }
        }
        cur_builtin
            .as_deref()
            .and_then(|raw| (type_width(raw) > 0).then(|| type_width(raw)))
    }

    // Result width of a call whose width is known from its name alone:
    // vector constructors (`vec4`/`float3`/`ivec2`/…) encode it in the
    // spelling, texture samples always return vec4, and the builtin
    // same-type family (`mix`/`clamp`/`normalize`/…) takes its
    // arguments' width. Arbitrary user calls have unknown width here
    // and are left alone.
    fn known_call_width(
        word: &str,
        args: Option<&str>,
        widths: &HashMap<String, usize>,
        struct_fields: &StructFieldTypes,
        var_structs: &StructVarTypes,
        depth: usize,
    ) -> Option<usize> {
        const TEXTURE_CALLS: &[&str] = &[
            "texture",
            "textureLod",
            "textureGrad",
            "textureProj",
            "textureLodProj",
            "textureProjGrad",
            "texture2D",
            "tex2D",
            "tex2DLod",
            "texSample2D",
            "texSample2DLod",
        ];
        if TEXTURE_CALLS.contains(&word) {
            return Some(4);
        }
        for prefix in [
            "ivec", "uvec", "bvec", "float", "uint", "bool", "int", "vec",
        ] {
            if let Some(digits) = word.strip_prefix(prefix) {
                if digits.is_empty() {
                    return Some(1);
                }
                // Exact-width ctor spellings only (`vec4`, `float2`):
                // a digit suffix in range decides here. A non-digit
                // suffix (`floatWide`, `intense`) or an out-of-range
                // digit suffix is NOT a constructor spelling — fall
                // through to the recorded-width lookup below instead
                // of returning None and skipping it.
                if digits.chars().all(|c| c.is_ascii_digit()) {
                    if let Some(w) = digits.parse::<usize>().ok().filter(|w| (1..=4).contains(w)) {
                        return Some(w);
                    }
                }
                break;
            }
        }
        // Builtin same-type family: the result carries its arguments'
        // width (`normalize(v4)`, `mix(v4, …)`, `clamp(v2, …)`,
        // `step(edge, v4)`, `smoothstep(…, v3)`, `reflect(v4, …)`),
        // taking the widest known argument so a scalar splat operand
        // (`min(v4, 1.0)`, `step(0.5, v4)`) does not shrink it.
        // `cross` is fixed vec3. Scalar-returning builtins (`dot`,
        // `length`, `distance`, …) are deliberately absent.
        if word == "cross" {
            return Some(3);
        }
        const ARG_WIDTH_CALLS: &[&str] = &[
            "mix",
            "lerp",
            "clamp",
            "min",
            "max",
            "step",
            "smoothstep",
            "normalize",
            "reflect",
            "refract",
            "faceforward",
            "saturate",
            "round",
            "floor",
            "ceil",
            "fract",
            "sign",
            "abs",
            "sqrt",
            "inversesqrt",
            "pow",
            "exp",
            "exp2",
            "log",
            "log2",
            "sin",
            "cos",
            "tan",
            "asin",
            "acos",
            "atan",
            "sinh",
            "cosh",
            "tanh",
            "mod",
            "fma",
        ];
        if ARG_WIDTH_CALLS.contains(&word) {
            if depth <= 8 {
                if let Some(inner) = args {
                    let mut best: Option<usize> = None;
                    for arg in split_top_level(inner) {
                        if let Some(w) =
                            simple_expr_width(arg, widths, struct_fields, var_structs, depth + 1)
                        {
                            best = Some(best.unwrap_or(0).max(w));
                        }
                    }
                    if let Some(w) = best.filter(|w| (1..=4).contains(w)) {
                        return Some(w);
                    }
                }
            }
        }
        // User functions declared returning a vector/scalar record their
        // return width in `widths` (like the scalar-returning names):
        // `vec2 d = getWide();` truncates on the declared return width.
        // This only runs at a call site, where `word` is the callee,
        // never a variable use.
        widths.get(word).copied().filter(|w| (1..=4).contains(w))
    }
    let bytes = expr.as_bytes();
    let mut out = String::with_capacity(expr.len() + 8);
    let mut call_depth = 0usize;
    let mut bracket_depth = 0i32;
    let mut stack: Vec<(bool, Option<usize>)> = Vec::new();
    // Chain-end actions registered at a chain's base word (indexed /
    // struct-field operands): insert a swizzle at the chain end, or
    // shorten a trailing swizzle run (insert at its dot, skip the run).
    let mut pending_insert: HashMap<usize, String> = HashMap::new();
    let mut pending_skip: HashMap<usize, usize> = HashMap::new();
    macro_rules! reg_shorten {
        ($seg:expr, $run:expr) => {{
            pending_insert.insert($seg.dot, format!(".{}", &$run[..width]));
            pending_skip.insert($seg.dot, $seg.name_end);
        }};
    }
    let mut i = 0;
    while i < bytes.len() {
        if let Some(&skip_to) = pending_skip.get(&i) {
            if let Some(ins) = pending_insert.remove(&i) {
                out.push_str(&ins);
            }
            i = skip_to;
            continue;
        }
        if let Some(ins) = pending_insert.remove(&i) {
            out.push_str(&ins);
        }
        let ch = bytes[i] as char;
        let mut close_width: Option<usize> = None;
        if ch == '(' {
            let prev_end = expr[..i].trim_end().len();
            let prev = expr[..prev_end].chars().last();
            let is_call = prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == '_');
            let call_width = if is_call {
                let mut cs = prev_end;
                while cs > 0 && (bytes[cs - 1].is_ascii_alphanumeric() || bytes[cs - 1] == b'_') {
                    cs -= 1;
                }
                let before_callee = expr[..cs].trim_end().chars().last();
                if before_callee == Some('.') {
                    None
                } else {
                    let call_args = matching_close_paren(expr, i).map(|close| &expr[i + 1..close]);
                    known_call_width(
                        &expr[cs..prev_end],
                        call_args,
                        widths,
                        struct_fields,
                        var_structs,
                        0,
                    )
                }
            } else {
                None
            };
            stack.push((is_call, call_width));
            call_depth += usize::from(is_call);
        } else if ch == ')' {
            let (is_call, call_width) = stack.pop().unwrap_or((false, None));
            if is_call {
                call_depth -= 1;
            }
            close_width = call_width;
        }
        if ch == ')' {
            out.push(')');
            i += 1;
            // Truncate a wider ctor/texture-call RESULT at the top level
            // (call_depth back to 0, not inside an index bracket): append
            // the target swizzle, or shorten an existing wider swizzle.
            if let Some(w) = close_width {
                if w > width && call_depth == 0 && bracket_depth == 0 {
                    let mut j = i;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    match bytes.get(j) {
                        Some(b'.') => {
                            let run_start = j + 1;
                            let mut run_end = run_start;
                            while run_end < bytes.len()
                                && "xyzwrgba".contains(bytes[run_end] as char)
                            {
                                run_end += 1;
                            }
                            let run = &expr[run_start..run_end];
                            if run.len() > width && run.chars().all(|c| "xyzwrgba".contains(c)) {
                                out.push('.');
                                out.push_str(&run[..width]);
                                i = run_end;
                            }
                        }
                        Some(b'[' | b'(') => {}
                        _ => {
                            out.push('.');
                            out.push_str(&"xyzw"[..width]);
                        }
                    }
                }
            }
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < bytes.len()
                && ((bytes[i] as char).is_ascii_alphanumeric() || bytes[i] == b'_')
            {
                i += 1;
            }
            let word = &expr[start..i];
            out.push_str(word);
            let before = expr[..start].trim_end().chars().last();
            let after = expr[i..].trim_start().chars().next();
            let bare = before != Some('.') && !matches!(after, Some('(' | '.' | '['));
            // Chain-aware truncation for operands the bare/swizzle
            // checks below cannot see: indexed operands (`palette[i]`
            // into a narrower target appends at the `]`) and
            // struct-field operands (`s.color`, `arr[i].color` — the
            // field width comes from the struct maps, not `widths`).
            // The action is registered here and fires when the scan
            // reaches the chain end / trailing swizzle dot.
            if before != Some('.') && call_depth == 0 && bracket_depth == 0 {
                #[derive(Clone, Copy, PartialEq)]
                enum SegKind {
                    Index,
                    Member,
                }
                #[derive(Clone, Copy)]
                struct Seg {
                    kind: SegKind,
                    dot: usize,
                    name_start: usize,
                    name_end: usize,
                    end: usize,
                }
                let mut segs: Vec<Seg> = Vec::new();
                let mut seg_pos = i;
                loop {
                    let mut j = seg_pos;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'[' {
                        match matching_close_bracket(expr, j) {
                            Some(close) => {
                                segs.push(Seg {
                                    kind: SegKind::Index,
                                    dot: j,
                                    name_start: j,
                                    name_end: close + 1,
                                    end: close + 1,
                                });
                                seg_pos = close + 1;
                            }
                            None => break,
                        }
                    } else if j < bytes.len() && bytes[j] == b'.' {
                        let mut k = j + 1;
                        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        let ns = k;
                        while k < bytes.len()
                            && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_')
                        {
                            k += 1;
                        }
                        if k == ns {
                            break;
                        }
                        segs.push(Seg {
                            kind: SegKind::Member,
                            dot: j,
                            name_start: ns,
                            name_end: k,
                            end: k,
                        });
                        seg_pos = k;
                    } else {
                        break;
                    }
                }
                if !segs.is_empty() {
                    let chain_end = segs.last().map(|s| s.end).unwrap_or(i);
                    let swz = &"xyzw"[..width];
                    let mut handled = false;
                    // Struct resolution: walk the chain through the
                    // struct maps to the final field's builtin width
                    // (index segments keep the element state).
                    if let Some(start_struct) = var_structs.get(word) {
                        #[derive(PartialEq)]
                        enum St {
                            Struct(String),
                            Builtin(String),
                            Unknown,
                        }
                        let mut st = St::Struct(start_struct.clone());
                        let mut trail_swizzle: Option<Seg> = None;
                        let mut indexed_builtin = false;
                        // Final builtin field (struct, field) + indexes
                        // applied to it, for field-dims width resolution.
                        let mut builtin_field: Option<(String, String)> = None;
                        let mut builtin_indices = 0usize;
                        for seg in &segs {
                            match (&st, seg.kind) {
                                (St::Unknown, _) => break,
                                (_, SegKind::Index) => {
                                    // Indexing the builtin-typed field
                                    // value itself (`s.color[i]`): a plain
                                    // vector field's component is a scalar.
                                    if matches!(st, St::Builtin(_)) {
                                        indexed_builtin = true;
                                        builtin_indices += 1;
                                    }
                                    trail_swizzle = None;
                                }
                                (St::Struct(sname), SegKind::Member) => {
                                    let m = &expr[seg.name_start..seg.name_end];
                                    // Classification by the struct TABLES,
                                    // not by name shape: a field whose raw
                                    // type is a recorded struct (`vecHelper`,
                                    // `intData` — names the old
                                    // conv/prefix checks read as builtin
                                    // vectors) descends into that struct;
                                    // anything else is a builtin field.
                                    match struct_field_raw_type(struct_fields, sname, m) {
                                        Some(raw) if struct_fields.contains_key(raw) => {
                                            st = St::Struct(raw.to_string());
                                        }
                                        Some(raw)
                                            if type_width(raw) > 0
                                                || struct_field_conv(raw).is_some()
                                                || is_matrix_spelling(raw) =>
                                        {
                                            builtin_field = Some((sname.clone(), m.to_string()));
                                            builtin_indices = 0;
                                            st = St::Builtin(raw.to_string());
                                        }
                                        // Unrecorded type name: treat as a
                                        // struct and let the next hop fail to
                                        // Unknown (never swizzle it blind).
                                        Some(raw) => {
                                            st = St::Struct(raw.to_string());
                                        }
                                        None => {
                                            st = St::Unknown;
                                        }
                                    }
                                    trail_swizzle = None;
                                }
                                (St::Builtin(_), SegKind::Member) => {
                                    let m = &expr[seg.name_start..seg.name_end];
                                    if is_swizzle_ident(m) {
                                        trail_swizzle = Some(*seg);
                                    } else {
                                        st = St::Unknown;
                                    }
                                }
                            }
                        }
                        if let St::Builtin(raw) = &st {
                            if let Some(seg) = trail_swizzle {
                                let run = &expr[seg.name_start..seg.name_end];
                                if run.len() > width {
                                    reg_shorten!(seg, run);
                                }
                                handled = true;
                            } else if indexed_builtin {
                                // Indexed builtin field width from the
                                // field's dims: plain-vector component
                                // (`s.pos[i]` -> 1, no swizzle), array
                                // element (`s.arr[i]` -> vec4), matrix
                                // column (`s.m[i]` -> rows), array-of-
                                // matrix column (`s.mats[i][j]` -> rows).
                                let w = builtin_field
                                    .as_ref()
                                    .map(|(sname, fname)| {
                                        let nest = field_dims
                                            .get(sname)
                                            .and_then(|f| f.get(fname))
                                            .copied()
                                            .unwrap_or(0);
                                        width_after_indices(raw, nest, builtin_indices)
                                    })
                                    .unwrap_or(1);
                                if w > width {
                                    pending_insert.insert(chain_end, format!(".{swz}"));
                                }
                                handled = true;
                            } else if type_width(raw) > width {
                                pending_insert.insert(chain_end, format!(".{swz}"));
                                handled = true;
                            }
                        }
                    }
                    // Widths resolution: an indexed operand of a known
                    // vector array (`palette[i]`, recorded at its
                    // element width) appends at the chain end; a
                    // trailing swizzle after the index shortens.
                    if !handled {
                        if let Some(&base_w) = widths.get(word) {
                            if base_w > width {
                                let last = segs.last().copied().unwrap();
                                match last.kind {
                                    SegKind::Index => {
                                        // One index: the operand is an
                                        // element/column at the element
                                        // width (a matrix column is
                                        // `vec{rows}`; an ARRAY element
                                        // keeps its type width) — but a
                                        // PLAIN vector's single index is a
                                        // scalar component (`v[i]` fits any
                                        // target, and appending `.xy` there
                                        // broke it). Element widths record
                                        // 1 for plain vectors vs the
                                        // element/column width for arrays
                                        // and matrices; a missing entry
                                        // (hand-built maps) falls back to
                                        // the base width, as before. Two
                                        // indexes use the nested widths: a
                                        // 2D array keeps its element width
                                        // and an array of matrices lands
                                        // on a column, while a plain
                                        // matrix/vector second index is a
                                        // scalar (recorded as 1; hand-built
                                        // maps fall back to 1).
                                        let index_count = segs
                                            .iter()
                                            .filter(|s| s.kind == SegKind::Index)
                                            .count();
                                        // Arbitrary depth via the
                                        // maps-only `width_after_indices`
                                        // walk (three-plus indexes into a
                                        // ≥3-deep array land on the element
                                        // width, not always scalar).
                                        let elem_w = bare_width_after_indices(
                                            word,
                                            index_count,
                                            widths,
                                            elem_widths,
                                            nested_widths,
                                        )
                                        .unwrap_or(1);
                                        if elem_w > width {
                                            pending_insert.insert(chain_end, format!(".{swz}"));
                                        }
                                    }
                                    SegKind::Member => {
                                        let run = &expr[last.name_start..last.name_end];
                                        if is_swizzle_ident(run) && run.len() > width {
                                            reg_shorten!(last, run);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some(&w) = widths.get(word) {
                if bare && call_depth == 0 && w > width {
                    out.push('.');
                    out.push_str(&"xyzw"[..width]);
                } else if before != Some('.')
                    && call_depth == 0
                    && w > width
                    && after == Some('.')
                    && i < bytes.len()
                    && bytes[i] == b'.'
                {
                    // Already-swizzled wider operand (`v4.xy` into a scalar,
                    // `v4.xyz` into a vec2): shorten the swizzle run to the
                    // target width, keeping its leading components (`v4.zw`
                    // into a float becomes `v4.z`, not `v4.x`).
                    let run_start = i + 1;
                    let mut run_end = run_start;
                    while run_end < bytes.len() && "xyzwrgba".contains(bytes[run_end] as char) {
                        run_end += 1;
                    }
                    let run = &expr[run_start..run_end];
                    if run.len() > width && run.chars().all(|c| "xyzwrgba".contains(c)) {
                        out.push('.');
                        out.push_str(&run[..width]);
                        i = run_end;
                    }
                }
            }
            continue;
        }
        if ch.is_ascii_digit() {
            // Numbers (including `1.0e-3`) are copied whole so exponent letters stay intact.
            let start = i;
            while i < bytes.len()
                && ((bytes[i] as char).is_ascii_alphanumeric() || bytes[i] == b'.')
            {
                i += 1;
            }
            out.push_str(&expr[start..i]);
            continue;
        }
        match ch {
            '[' => bracket_depth += 1,
            ']' => bracket_depth -= 1,
            _ => {}
        }
        out.push(ch);
        i += 1;
    }
    // Flush chain-end inserts registered at the very end of the
    // expression (the scan loop exits at `len` before reaching them):
    // only inserts at/after the final scan position belong to the
    // tail; inserts behind it were superseded by an inline shortening.
    let mut tail: Vec<(usize, String)> = pending_insert
        .into_iter()
        .filter(|(pos, _)| *pos >= i)
        .collect();
    tail.sort_by_key(|(pos, _)| *pos);
    for (_, ins) in tail {
        out.push_str(&ins);
    }
    out
}

/// Fragment shaders may assign to their varyings (HLSL inputs are writable copies) and may
/// declare a varying narrower than the vertex stage writes it (`vec2` against `vec4`); GLSL `in`
/// variables are read-only and pipelines need matching types. Such a varying keeps its name (so
/// linking by name still works) with the vertex stage's type, and all other uses move to a
/// writable global of the declared type that `main` initialises from it.
pub fn localize_fragment_varyings(vert: &str, frag: &str) -> String {
    // Grouped declarators (`varying vec2 v_A, v_B;`) capture the whole
    // list and split per name below: the old single-declarator pattern
    // never matched a grouped declaration, so its writes localized
    // nothing.
    // Precision may precede the storage qualifier (`highp varying …`)
    // as well as follow it (`varying highp …`); either placement must
    // match or the declaration is invisible to the split below.
    let decl = re!(
        r"(?m)((?:^|[;{}])\s*(?:(?:highp|mediump|lowp|flat|smooth|centroid|noperspective|sample)\s+|layout\s*\([^)]*\)\s+)*(?:varying|in)(?:\s+(?:(?:highp|mediump|lowp|flat|smooth|centroid|noperspective|sample)|layout\s*\([^)]*\)))*\s+)(\w+)\s+([^;\n]+);"
    );
    // HLSL vector spellings (`float4`, `int3`, …) localize like their
    // GLSL counterparts: a `float4` vertex varying against a
    // `float2` fragment declaration is the wider-match case too.
    // Scalar vertex types are captured too: a scalar vertex varying
    // against a wider fragment declaration is a narrower-vertex
    // mismatch that localizes exactly like the wider-vertex case.
    let vert_decl = re!(
        r"(?m)(?:^|[;{}])\s*(?:(?:highp|mediump|lowp|flat|smooth|centroid|noperspective|sample)\s+|layout\s*\([^)]*\)\s+)*(?:varying|out)(?:\s+(?:(?:highp|mediump|lowp|flat|smooth|centroid|noperspective|sample)|layout\s*\([^)]*\)))*\s+((?:vec|ivec|uvec|bvec|float|int|uint|bool)(?:[234])?)\s+([^;\n]+);"
    );
    // Wrapped grouped declarations (`varying vec2 v_A,\n v_B;`) are
    // joined onto one line first, so the per-line split below sees the
    // whole declarator list (a newline inside the list previously made
    // the declaration invisible and its writes unlocalized).
    let join_wrapped = |text: &str, storage: &str| -> String {
        // Declaration-start pattern only; the terminating `;` is found
        // by scanning outside comments (the old `[^;]+;` regex stopped
        // at a `;` inside a `//` comment on a wrapped line, truncating
        // the declaration and dropping its continuation declarators).
        let start_pat = Regex::new(&format!(
            r"(?m)(?:^|[;{{}}])[ \t]*(?:(?:highp|mediump|lowp|flat|smooth|centroid|noperspective|sample)\s+|layout\s*\([^)]*\)\s+)*(?:{storage})(?:\s+(?:(?:highp|mediump|lowp|flat|smooth|centroid|noperspective|sample)|layout\s*\([^)]*\)))*\s+\w+\s+"
        ))
        .expect("valid regex");
        let clean_match = |matched: &str| -> String {
            // Strip `//` line comments before joining: replacing the
            // newline at a comment's end with a space moved the next
            // wrapped declarator (`v_A, //note\n v_B;`) into the
            // comment, dropping `v_B` from the declaration entirely.
            // `/* … */` block comments are preserved verbatim.
            let mut cleaned = String::with_capacity(matched.len());
            let mut i = 0usize;
            while i < matched.len() {
                if matched[i..].starts_with("//") {
                    while i < matched.len() && !matched[i..].starts_with('\n') {
                        i += matched[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                    }
                } else if matched[i..].starts_with("/*") {
                    let end = matched[i + 2..]
                        .find("*/")
                        .map(|e| i + 2 + e + 2)
                        .unwrap_or(matched.len());
                    cleaned.push_str(&matched[i..end]);
                    i = end;
                } else {
                    let len = matched[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                    cleaned.push_str(&matched[i..i + len]);
                    i += len;
                }
            }
            cleaned.replace('\n', " ")
        };
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut pos = 0usize;
        // Masked twin for starter detection (byte-preserving): a
        // comment between the boundary and the storage keyword (or
        // between qualifiers/type) is a separator on the mask, so
        // comment-led wrapped declarations join like bare ones.
        // Match offsets index the raw text directly.
        let masked_text = {
            let mut in_block = false;
            mask_comments_line_stateful(text, &mut in_block)
        };
        for m in start_pat.find_iter(&masked_text) {
            if m.start() < pos {
                continue;
            }
            // First `;` outside `//` / `/* … */` comments and strings.
            let mut i = m.end();
            let mut semi = None;
            while i < bytes.len() {
                if bytes[i..].starts_with(b"//") {
                    match text[i..].find('\n') {
                        Some(nl) => i += nl + 1,
                        None => break,
                    }
                    continue;
                }
                if bytes[i..].starts_with(b"/*") {
                    match text[i + 2..].find("*/") {
                        Some(end) => i += 2 + end + 2,
                        None => break,
                    }
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'\n' {
                        if bytes[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                    if i < bytes.len() && bytes[i] == b'"' {
                        i += 1;
                    }
                    continue;
                }
                if bytes[i] == b';' {
                    semi = Some(i);
                    break;
                }
                i += 1;
            }
            let Some(semi) = semi else { continue };
            out.push_str(&text[pos..m.start()]);
            out.push_str(&clean_match(&text[m.start()..=semi]));
            pos = semi + 1;
        }
        out.push_str(&text[pos..]);
        out
    };
    let frag_joined = join_wrapped(frag, "varying|in");
    let vert_joined = join_wrapped(vert, "varying|out");
    // Masked twins (byte-preserving) for every declaration-regex
    // scan below: comments become spaces, so a comment in any token
    // gap of the declaration (`varying /*c*/ vec2 /*c*/ v_X /*c*/;`,
    // a comment-led declaration) cannot break the patterns, and
    // capture offsets still index the raw joined text.
    let frag_masked = {
        let mut in_block = false;
        mask_comments_line_stateful(&frag_joined, &mut in_block)
    };
    let vert_masked = {
        let mut in_block = false;
        mask_comments_line_stateful(&vert_joined, &mut in_block)
    };
    let declarator_names = |list: &str| -> Vec<String> {
        split_top_level(list)
            .iter()
            .filter_map(|seg| {
                let name = seg
                    .trim()
                    .split(['[', '=', '('])
                    .next()
                    .unwrap_or("")
                    .trim();
                (!name.is_empty()
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'))
                .then(|| name.to_string())
            })
            .collect()
    };
    let vert_types: HashMap<String, &str> = vert_decl
        .captures_iter(&vert_masked)
        .flat_map(|c| {
            let ty = c.get(1).expect("type").as_str();
            declarator_names(c.get(2).expect("names").as_str())
                .into_iter()
                .map(move |n| (n, ty))
        })
        .collect();
    let width_of = |ty: &str| {
        for prefix in [
            "ivec", "uvec", "bvec", "float", "int", "uint", "bool", "vec",
        ] {
            if let Some(w) = ty.strip_prefix(prefix) {
                if w.is_empty() {
                    // Scalar fragment type (`float`/`int`/`uint`/`bool`):
                    // width 1, so a `vec4` vertex varying is wider and
                    // localizes (the empty suffix used to read as None
                    // and the narrower-than-vertex case never matched).
                    return matches!(prefix, "float" | "int" | "uint" | "bool").then_some(1);
                }
                return w.parse::<usize>().ok().filter(|w| (1..=4).contains(w));
            }
        }
        None
    };
    // Collect the declarators that localize (written in the fragment,
    // or wider in the vertex stage), each with its own input type:
    // grouped declarations localize per declarator below, so a wider
    // sibling changes only its own declaration line — replacing the
    // shared type token whole-line corrupted every sibling's width.
    #[allow(clippy::type_complexity)]
    let mut changes: Vec<(String, String, String, Option<usize>)> = Vec::new();
    // Functions declared in the fragment with writable (`out`/`inout`)
    // parameters, by name and overload (per-parameter flags): a
    // varying passed as a bare chain at a writable argument position
    // (`tweak(v_TexCoord)`) is written through the parameter even
    // though no assignment operator touches it, so it must localize
    // like a direct write.
    let mut writable_params: std::collections::HashMap<String, Vec<Vec<bool>>> =
        std::collections::HashMap::new();
    {
        let header_re = Regex::new(
            r"(?m)(?:^|[;{}])\s*(?:(?:static|const|highp|mediump|lowp|inline|extern)\s+)*\w+\s+(\w+)\s*\(([^)]*)\)\s*(?:\{|;)",
        )
        .expect("valid regex");
        for c in header_re.captures_iter(&frag_masked) {
            let fname = c[1].to_string();
            let params = &c[2];
            let flags: Vec<bool> = if params.trim().is_empty() {
                Vec::new()
            } else {
                // A bare grouped continuator (`out vec3 a, b`) inherits
                // the previous declarator's qualifier: `b` is `out` too.
                // An explicitly typed/qualified segment resets the
                // inherited qualifier to its own.
                let mut inherited: Option<bool> = None;
                split_top_level(params)
                    .iter()
                    .map(|seg| {
                        // Classify on the comment-stripped segment: a
                        // continuator carrying trailing comment tokens
                        // (`b /* writable */`) read as an unknown typed
                        // segment instead of inheriting `out`.
                        let clean = strip_comments(seg);
                        let toks: Vec<&str> = clean.split_whitespace().collect();
                        let has_out = toks.iter().any(|tok| *tok == "out" || *tok == "inout");
                        let has_in = toks.iter().any(|tok| *tok == "in");
                        let has_type = toks.iter().any(|tok| {
                            matches!(
                                tok.trim_end_matches(','),
                                "vec2"
                                    | "vec3"
                                    | "vec4"
                                    | "ivec2"
                                    | "ivec3"
                                    | "ivec4"
                                    | "uvec2"
                                    | "uvec3"
                                    | "uvec4"
                                    | "bvec2"
                                    | "bvec3"
                                    | "bvec4"
                                    | "float2"
                                    | "float3"
                                    | "float4"
                                    | "int2"
                                    | "int3"
                                    | "int4"
                                    | "uint2"
                                    | "uint3"
                                    | "uint4"
                                    | "bool2"
                                    | "bool3"
                                    | "bool4"
                                    | "mat2"
                                    | "mat3"
                                    | "mat4"
                                    | "float"
                                    | "int"
                                    | "uint"
                                    | "bool"
                            ) || tok.starts_with("sampler")
                                || tok.starts_with("texture")
                        });
                        if has_type {
                            inherited = Some(has_out);
                            has_out
                        } else if has_out || has_in {
                            inherited = Some(has_out);
                            has_out
                        } else if toks.len() <= 1
                            || toks[..toks.len().saturating_sub(1)].iter().all(|tok| {
                                matches!(
                                    *tok,
                                    "const"
                                        | "highp"
                                        | "mediump"
                                        | "lowp"
                                        | "flat"
                                        | "smooth"
                                        | "centroid"
                                        | "noperspective"
                                        | "sample"
                                        | "static"
                                )
                            })
                        {
                            // Bare continuator declarator: inherit.
                            inherited.unwrap_or(false)
                        } else {
                            // Unknown typed segment (`Custom name`): its
                            // own tokens decide, and continuators inherit it.
                            inherited = Some(has_out);
                            has_out
                        }
                    })
                    .collect()
            };
            if flags.iter().any(|&w| w) {
                let overloads = writable_params.entry(fname).or_default();
                if !overloads.contains(&flags) {
                    overloads.push(flags);
                }
            }
        }
    }
    let written_via_inout = |name: &str| -> bool {
        for (fname, overloads) in &writable_params {
            let Ok(call_re) = Regex::new(&format!(r"\b{}\s*\(", regex::escape(fname))) else {
                continue;
            };
            // Masked text (byte-preserving): a call/name inside a
            // comment must not count, and a comment between the name
            // and its `(` must not hide the call.
            for m in call_re.find_iter(&frag_masked) {
                let open = m.end() - 1;
                let Some(close) = matching_close_paren(&frag_masked, open) else {
                    continue;
                };
                // Slice from the masked text the offsets came from: a
                // comma/paren inside a comment in the raw args split
                // the argument list wrongly (and a commented-out call
                // argument could count as the written variable).
                let args_text = &frag_masked[open + 1..close];
                if args_text.trim().is_empty() {
                    continue;
                }
                let args: Vec<&str> = split_top_level(args_text);
                let any_arity_match = overloads.iter().any(|f| f.len() == args.len());
                for (idx, arg) in args.iter().enumerate() {
                    let writable = overloads.iter().any(|flags| {
                        (flags.len() == args.len() || !any_arity_match)
                            && flags.get(idx).copied().unwrap_or(false)
                    });
                    if writable
                        && bare_chain_base(strip_whole_parens(arg.trim()))
                            .is_some_and(|base| base == name)
                    {
                        return true;
                    }
                }
            }
        }
        false
    };
    for c in decl.captures_iter(&frag_masked) {
        let ty = &c[2];
        for name_owned in declarator_names(&c[3]) {
            let name = name_owned.as_str();
            // Indexed writes count too (`v_P[0] = …`, `v_P[0].x += …`):
            // an optional index chain sits between the name and any
            // swizzle/assignment operator.
            // Balanced index pattern (three nesting levels spelled
            // out — the regex crate has no recursion): a nested index
            // (`v_P[idx[0]] = …`) stopped the old `[^\]]*` at the inner
            // `]`, so the write never localized its varying.
            // Detect the write on the masked twin: a comment between
            // the name (or its index/swizzle) and the operator
            // (`v_P /*c*/ = …`) is spaces there, so `\s*` spans it —
            // on the raw text the comment broke the pattern and the
            // write never localized. Commented-out assignments are
            // blanked on the mask and no longer count as writes.
            let written = Regex::new(&format!(
            r"\b{name}\b(?:\s*\[(?:[^\[\]]|\[(?:[^\[\]]|\[(?:[^\[\]]|\[[^\[\]]*\])*\])*\])*\])*(?:\s*\.\s*\w+)?\s*(?:<<=|>>=|%=|&=|\|=|\^=|=[^=]|\+=|-=|\*=|/=|\+\+|--)|(?:\+\+|--)\s*{name}\b"
        ))
        .map(|r| r.is_match(&frag_masked))
        .unwrap_or(false);
            // Passed to a writable (`out`/`inout`) parameter counts as
            // a write too (`tweak(v_TexCoord)`).
            let written = written || written_via_inout(name);
            // Any vertex/fragment width mismatch localizes (the link
            // needs one shared type): wider in vertex truncates via a
            // swizzle of the fragment width; narrower in vertex widens
            // via the fragment constructor (`vec2(scalar)`, `vec4(vec2)`).
            let vert_ty = vert_types.get(name).copied();
            let wider_in_vertex = vert_ty.filter(
                |vt| matches!((width_of(vt), width_of(ty)), (Some(vw), Some(fw)) if vw > fw),
            );
            let narrower_in_vertex = vert_ty.filter(
                |vt| matches!((width_of(vt), width_of(ty)), (Some(vw), Some(fw)) if vw < fw),
            );
            if !written && wider_in_vertex.is_none() && narrower_in_vertex.is_none() {
                continue;
            }
            if changes.iter().any(|(n, _, _, _)| n == name) {
                continue;
            }
            let input_type = wider_in_vertex
                .or(narrower_in_vertex)
                .unwrap_or(ty)
                .to_string();
            // `Some(0)` is the narrower-vertex sentinel: initialise
            // through the fragment-type constructor instead of a
            // swizzle (a scalar has no `.xy` to swizzle).
            let frag_width = if wider_in_vertex.is_some() {
                width_of(ty)
            } else if narrower_in_vertex.is_some() {
                Some(0)
            } else {
                None
            };
            changes.push((name.to_string(), ty.to_string(), input_type, frag_width));
        }
    }
    if changes.is_empty() {
        return frag.to_string();
    }
    let mut init = String::new();
    let mut globals = String::new();
    for (name, ty, _input_type, frag_width) in &changes {
        let local = format!("tp_local_{name}");
        globals.push_str(&format!("{ty} {local};\n"));
        match frag_width {
            Some(0) => init.push_str(&format!("{local} = {ty}({name}); ")),
            Some(w) => init.push_str(&format!("{local} = {name}.{}; ", &"xyzw"[..*w])),
            None => init.push_str(&format!("{local} = {name}; ")),
        }
    }
    let word_res: Vec<(String, String, Regex)> = changes
        .iter()
        .map(|(name, _, _, _)| {
            (
                name.clone(),
                format!("tp_local_{name}"),
                Regex::new(&format!(r"\b{}\b", regex::escape(name))).expect("valid regex"),
            )
        })
        .collect();
    let input_type_of = |name: &str| -> Option<&str> {
        changes
            .iter()
            .find(|(n, _, _, _)| n == name)
            .map(|(_, _, it, _)| it.as_str())
    };
    // `text` is a chunk of the current physical line starting at
    // byte offset `base` in that line; `struct_ranges` are the
    // line-relative byte ranges inside a struct definition's braces
    // on this line (field declarations).
    let rename_uses = |text: &str, base: usize, struct_ranges: &[(usize, usize)]| -> String {
        // Collect every rename on the *original* text positions first,
        // then apply them right-to-left: renaming name-by-name on the
        // mutated line shifted later matches, so struct-range positions
        // (computed on the original line) no longer lined up after an
        // earlier rename lengthened the line.
        // Skip member accesses (`obj.v_P` is a struct field, not the
        // varying): a bare `\bname\b` replacement corrupted them to
        // `obj.tp_local_v_P`. Skip struct field declarations too
        // (a field sharing the varying's name): renaming the
        // declaration broke every `obj.v_P` access (accesses stay
        // `.`-skipped and would name a field that no longer exists).
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        for (_, local, word) in &word_res {
            for m in word.find_iter(text) {
                if text[..m.start()].trim_end().ends_with('.') {
                    continue;
                }
                let pos = base + m.start();
                if struct_ranges.iter().any(|&(s, e)| s <= pos && pos < e) {
                    continue;
                }
                if edits.iter().any(|&(s, e, _)| m.start() < e && s < m.end()) {
                    continue;
                }
                edits.push((m.start(), m.end(), local.clone()));
            }
        }
        edits.sort_by(|a, b| b.0.cmp(&a.0));
        let mut out_line = text.to_string();
        for (start, end, local) in edits {
            out_line.replace_range(start..end, &local);
        }
        out_line
    };
    // Struct-definition tracking across lines for `rename_uses`:
    // brace depth plus a stack of struct-body depths, a pending
    // `struct Name` awaiting its `{` (which may be on a later line),
    // and block-comment state — all carried across lines so a field
    // declaration on any line inside `struct S { … }` is skipped.
    let mut result_lines: Vec<String> = Vec::new();
    let mut scan_brace_depth: i32 = 0;
    let mut struct_stack: Vec<i32> = Vec::new();
    let mut struct_pending = false;
    let mut struct_pending_name_seen = false;
    let mut scan_in_block_comment = false;
    // Block-comment state for the rename loop's masked declaration
    // detection, carried across lines AND chunks: a fresh mask per
    // chunk read continuation lines of a multi-line `/* … */` as
    // code, matching fake declarations inside the comment.
    let mut rename_in_block_comment = false;
    for l in frag_joined.lines() {
        let struct_ranges_line: Vec<(usize, usize)> = {
            let bytes = l.as_bytes();
            let mut ranges: Vec<(usize, usize)> = Vec::new();
            let mut range_start: Option<usize> = if struct_stack.is_empty() {
                None
            } else {
                Some(0)
            };
            let mut in_string = false;
            let mut i = 0usize;
            while i < bytes.len() {
                let b = bytes[i];
                if scan_in_block_comment {
                    if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        scan_in_block_comment = false;
                        i += 2;
                        continue;
                    }
                    i += 1;
                    continue;
                }
                if in_string {
                    if b == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b == b'"' {
                        in_string = false;
                    }
                    i += 1;
                    continue;
                }
                if bytes[i..].starts_with(b"//") {
                    break;
                }
                if bytes[i..].starts_with(b"/*") {
                    scan_in_block_comment = true;
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_string = true;
                    i += 1;
                    continue;
                }
                if b.is_ascii_alphabetic() || b == b'_' {
                    let start = i;
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    let word = &l[start..i];
                    if struct_stack.is_empty() {
                        if word == "struct" && !struct_pending {
                            struct_pending = true;
                            struct_pending_name_seen = false;
                        } else if struct_pending {
                            if !struct_pending_name_seen {
                                struct_pending_name_seen = true;
                            } else {
                                // `struct S s…`: a variable declaration,
                                // not a definition.
                                struct_pending = false;
                            }
                        }
                    }
                    continue;
                }
                match b {
                    b'{' => {
                        scan_brace_depth += 1;
                        if struct_pending {
                            struct_pending = false;
                            let was_empty = struct_stack.is_empty();
                            struct_stack.push(scan_brace_depth);
                            if was_empty {
                                range_start = Some(i + 1);
                            }
                        }
                    }
                    b'}' => {
                        if struct_stack
                            .last()
                            .is_some_and(|&target| scan_brace_depth == target)
                        {
                            struct_stack.pop();
                            if struct_stack.is_empty() {
                                if let Some(s) = range_start.take() {
                                    ranges.push((s, i));
                                }
                            }
                        }
                        scan_brace_depth -= 1;
                    }
                    _ => {
                        if struct_pending && !b.is_ascii_whitespace() {
                            struct_pending = false;
                        }
                    }
                }
                i += 1;
            }
            if let Some(s) = range_start {
                ranges.push((s, l.len()));
            }
            ranges
        };
        let t = l.trim_start();
        if t.starts_with('#') {
            // Advance the rename mask's block state across the
            // directive line (its comments still gate the next line).
            let _ = mask_comments_line_stateful(l, &mut rename_in_block_comment);
            result_lines.push(l.to_string());
            continue;
        }
        // Process the line as a sequence of chunks: each declaration
        // is emitted without renaming its declarators, and whatever
        // follows its `;` on the same line (uses, a second varying
        // declaration, `void main() { … }`) re-enters the loop —
        // returning the decl line verbatim left same-line uses after
        // `varying vec2 v;` unrenamed.
        let mut out_line = String::new();
        let mut remaining = l.to_string();
        // Byte offset of `remaining` within the physical line
        // (for struct-range positions in `rename_uses`).
        let mut chunk_offset = 0usize;
        loop {
            // Masked twin of the remaining chunk (byte-preserving):
            // comment-tolerant declaration detection, with capture
            // offsets indexing the raw chunk for verbatim emission.
            // The mask starts from the carried block state (probe
            // clone): masking the whole remainder must not advance
            // the carried state past this chunk's match end, which
            // the next chunk's mask starts from.
            let mut chunk_end_in_block = rename_in_block_comment;
            let masked_remaining = mask_comments_line_stateful(&remaining, &mut chunk_end_in_block);
            let Some(caps) = decl.captures(&masked_remaining) else {
                rename_in_block_comment = chunk_end_in_block;
                out_line.push_str(&rename_uses(&remaining, chunk_offset, &struct_ranges_line));
                break;
            };
            let mstart = caps.get(0).expect("match").start();
            let mend = caps.get(0).expect("match").end();
            // Declaration chunk: never rename its declarators. When
            // a declarator's input type differs from the shared
            // declared type, split the grouped declaration so only
            // that declarator's type changes; unchanged siblings
            // stay grouped under the original type. Text before the
            // match (preceding same-line statements) renames as uses.
            let (before_text, emitted_text, rest) = {
                let prefix: &str = &caps[1];
                let line_ty: &str = &caps[2];
                let list: &str = &caps[3];
                let segments: Vec<&str> = split_top_level(list)
                    .into_iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect();
                let seg_name =
                    |seg: &str| -> Option<String> { declarator_names(seg).into_iter().next() };
                // A non-decimal `location` (macro/hex/expr/overflow)
                // cannot be renumbered arithmetically: keep the grouped
                // declaration verbatim instead of emitting split lines
                // with guessed locations.
                let needs_split = layout_location_state(prefix) != LayoutLocation::NonDecimal
                    && segments.iter().any(|seg| {
                        seg_name(seg)
                            .and_then(|n| input_type_of(&n).map(|it| it != line_ty))
                            .unwrap_or(false)
                    });
                let emitted_text = if !needs_split {
                    remaining[mstart..mend].to_string()
                } else {
                    let mut emitted: Vec<String> = Vec::new();
                    let mut group: Vec<&str> = Vec::new();
                    // The first emitted line keeps the
                    // `layout(location = N)` prefix verbatim; continuator
                    // lines are renumbered N+1, N+2, … (advancing by the
                    // locations each emitted declarator occupies) instead
                    // of losing their location — stripping it left the
                    // continuator to auto-assignment, which could collide
                    // with the next declaration's explicit location.
                    let next_location = std::cell::Cell::new(layout_location_value(prefix));
                    let line_prefix = |emitted: &Vec<String>| -> String {
                        if emitted.is_empty() {
                            prefix.to_string()
                        } else {
                            match next_location.get() {
                                Some(n) => renumber_location_layout_prefix(prefix, n),
                                None => prefix.to_string(),
                            }
                        }
                    };
                    // Advance by declarators × columns × array elements:
                    // an array declarator occupies one location per
                    // element per column (`mat3 v[2]` = 6), so a flat
                    // per-declarator count aliased the next continuator
                    // onto a still-live element slot.
                    let advance_location = |ty: &str, segs: &[&str]| {
                        if let Some(n) = next_location.get() {
                            let cols = type_location_columns(ty);
                            let step: i64 = segs
                                .iter()
                                .map(|s| cols.saturating_mul(declarator_array_elements(s)))
                                .fold(0i64, i64::saturating_add);
                            next_location.set(Some(n.saturating_add(step)));
                        }
                    };
                    for seg in &segments {
                        let diff_ty = seg_name(seg)
                            .and_then(|n| input_type_of(&n).map(str::to_string))
                            .filter(|it| it != line_ty);
                        match diff_ty {
                            Some(it) => {
                                if !group.is_empty() {
                                    let pfx = line_prefix(&emitted);
                                    emitted.push(format!("{pfx}{line_ty} {};", group.join(", ")));
                                    let group_segs: Vec<&str> = group.clone();
                                    group.clear();
                                    advance_location(line_ty, &group_segs);
                                }
                                let pfx = line_prefix(&emitted);
                                emitted.push(format!("{pfx}{it} {seg};"));
                                advance_location(&it, &[*seg]);
                            }
                            None => group.push(seg),
                        }
                    }
                    if !group.is_empty() {
                        let pfx = line_prefix(&emitted);
                        emitted.push(format!("{pfx}{line_ty} {};", group.join(", ")));
                    }
                    emitted.join("\n")
                };
                (
                    rename_uses(&remaining[..mstart], chunk_offset, &struct_ranges_line),
                    emitted_text,
                    remaining[mend..].to_string(),
                )
            };
            // Advance the carried block state over exactly the
            // consumed prefix: the next chunk (the `rest` after this
            // declaration) masks from the state at `mend`, and a line
            // ending here hands that state to the next line.
            let _ = mask_comments_line_stateful(&remaining[..mend], &mut rename_in_block_comment);
            out_line.push_str(&before_text);
            out_line.push_str(&emitted_text);
            if rest.trim().is_empty() {
                out_line.push_str(&rest);
                break;
            }
            chunk_offset += mend;
            remaining = rest;
        }
        result_lines.push(out_line);
    }
    let mut result = result_lines.join("\n");
    result.push('\n');
    if init.is_empty() {
        return frag.to_string();
    }
    // Masked main-head search: a `void main() {` inside a comment or
    // string literal must not become the injection point (the init
    // block landed in the comment and the real main stayed
    // uninitialised), and comments between the head tokens count as
    // separators (`void/**/main/**/()/**/ {`). The mask is
    // byte-preserving per piece, so the match end indexes `result`.
    let at = {
        let mut in_block = false;
        let masked: String = result
            .split('\n')
            .map(|piece| mask_comments_line_stateful(piece, &mut in_block))
            .collect::<Vec<_>>()
            .join("\n");
        if masked.len() == result.len() {
            re!(r"\bvoid\s+main\s*\(\s*\)\s*\{")
                .find(&masked)
                .map(|m| m.end())
        } else {
            None
        }
    };
    let Some(at) = at else {
        return frag.to_string();
    };
    // The writable copies must be declared before every function that uses them, not
    // just before `main`: helper functions above `main` reference the locals too.
    // Insert them after the leading directive block (`#version` must stay first, and the
    // preamble's `#define float2 vec2` aliases must precede a `float2 tp_local_...;`
    // declaration), i.e. prefix slice, then globals, then the rest of the source.
    let mut globals_at = 0usize;
    let mut in_block_comment = false;
    // A line ending in a backslash continues onto the next physical line: the pair
    // is one logical line, so a continuation must never be judged (or stop the
    // scan) as a fresh directive/declaration.
    let mut continued = false;
    // Struct definitions stay above the inserted globals (a localized
    // global may be typed by the struct): the scan skips a whole
    // `struct [Name] { … }` definition (same-line or multi-line, `{`
    // possibly wrapped to the next line) instead of stopping at its
    // opening line and landing the globals before the type.
    let struct_def_brace = |code: &str| -> bool {
        let mut rest = code.trim_start();
        if let Some(after) = rest.strip_prefix("typedef") {
            if after.is_empty() || after.starts_with(|c: char| c.is_whitespace()) {
                rest = after.trim_start();
            }
        }
        let Some(after_struct) = rest.strip_prefix("struct") else {
            return false;
        };
        if !(after_struct.is_empty()
            || after_struct.starts_with(|c: char| c.is_whitespace() || c == '{'))
        {
            return false;
        }
        let rest = after_struct.trim_start();
        if rest.starts_with('{') {
            return true;
        }
        let name_end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        name_end > 0 && rest[name_end..].trim_start().starts_with('{')
    };
    let struct_bare_start = |code: &str| -> bool {
        if code.contains('{') || code.contains(';') {
            return false;
        }
        let mut rest = code.trim_start();
        if let Some(after) = rest.strip_prefix("typedef") {
            if after.is_empty() || after.starts_with(|c: char| c.is_whitespace()) {
                rest = after.trim_start();
            }
        }
        let Some(after_struct) = rest.strip_prefix("struct") else {
            return false;
        };
        if !(after_struct.is_empty() || after_struct.starts_with(|c: char| c.is_whitespace())) {
            return false;
        }
        let rest = after_struct.trim();
        rest.is_empty() || rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    let scan_lines: Vec<&str> = result.split_inclusive('\n').collect();
    let mut in_struct_def = false;
    let mut struct_opened = false;
    let mut struct_depth: i32 = 0;
    let mut line_idx = 0usize;
    while line_idx < scan_lines.len() {
        let line = scan_lines[line_idx];
        line_idx += 1;
        let joins_next = line.trim_end_matches(['\n', '\r']).ends_with('\\');
        if continued {
            globals_at += line.len();
            continued = joins_next;
            continue;
        }
        continued = joins_next;
        let t = line.trim();
        // Comment lines (including `/* ... */` blocks) are not code: skip past them
        // instead of stopping the scan, or the globals land before the body `#define`s
        // the comments precede.
        if in_block_comment {
            globals_at += line.len();
            if t.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if t.starts_with("/*") && !t.contains("*/") {
            in_block_comment = true;
            globals_at += line.len();
            continue;
        }
        // Leading directives, precision, the fragment output declaration and
        // simple global declarations (`uniform`/`varying`/`out vec4 ...;` lines
        // ending in `;` with no function body) all stay above the inserted
        // globals; the first function definition or statement stops the scan.
        // Stopping at `out vec4 out_FragColor;` (the first non-directive) would
        // put the globals before body `#define`s they may depend on.
        let code = t.split("//").next().unwrap_or(t).trim();
        // Comment-masked twin of this line for the struct checks
        // below: a comment-led header (`/*c*/ struct S {`), a
        // trailing block comment carrying braces/semicolons
        // (`struct /* { ; */ S`), or a trailing unterminated block
        // comment all defeated the raw-text checks (the bare-start
        // test read comment braces as code and stopped; a
        // comment-led definition never matched at all). Masking
        // starts outside a block comment (the branches above
        // consumed in-comment lines); the end state seeds the peek
        // below so peeked lines inside this line's trailing comment
        // stay masked there too.
        let mut line_mask_in_block = false;
        let masked_code_full = mask_comments_line_stateful(line, &mut line_mask_in_block);
        let masked_code = masked_code_full.trim();
        if in_struct_def {
            globals_at += line.len();
            struct_depth +=
                masked_code.matches('{').count() as i32 - masked_code.matches('}').count() as i32;
            if masked_code.contains('{') {
                struct_opened = true;
            }
            if struct_opened && struct_depth <= 0 {
                in_struct_def = false;
                struct_opened = false;
                struct_depth = 0;
            }
            continue;
        }
        if struct_def_brace(masked_code) {
            globals_at += line.len();
            struct_depth =
                masked_code.matches('{').count() as i32 - masked_code.matches('}').count() as i32;
            if struct_depth > 0 {
                in_struct_def = true;
                struct_opened = true;
            }
            continue;
        }
        if struct_bare_start(masked_code) {
            // Peek the following code lines: only a following `{`
            // (after the optional struct name) makes this a definition
            // to skip — a wrapped struct-returning header stays a stop.
            // Comment-only lines (line comments and block-comment spans,
            // masked statefully so a `/*` opener on a peeked line carries
            // into the next) are skipped without counting toward the
            // peek budget, and the search runs deeper than two lines —
            // a name/brace split across blank/comment lines or wrapped
            // (`struct\nS\n{`) still lands the brace — stopping at the
            // first `{`/`;` line, which decides the shape.
            let mut probe = masked_code.to_string();
            let mut peeked = 0usize;
            let mut peek_in_block_comment = line_mask_in_block;
            for ahead in scan_lines[line_idx..].iter() {
                let masked = mask_comments_line_stateful(ahead, &mut peek_in_block_comment);
                let ahead_code = masked.trim();
                if ahead_code.is_empty() {
                    continue;
                }
                probe.push(' ');
                probe.push_str(ahead_code);
                peeked += 1;
                if ahead_code.contains('{')
                    || ahead_code.contains(';')
                    || peeked >= 64
                    || struct_def_brace(&probe)
                {
                    break;
                }
            }
            if struct_def_brace(&probe) {
                globals_at += line.len();
                in_struct_def = true;
                struct_opened = false;
                struct_depth = 0;
                continue;
            }
        }
        let is_leading_decl =
            code.ends_with(';') && !code.contains('{') && !code.starts_with("return ");
        if t.is_empty()
            || t.starts_with('#')
            || t.starts_with("//")
            || t.starts_with("/*")
            || t.starts_with("precision ")
            || is_leading_decl
        {
            globals_at += line.len();
        } else {
            break;
        }
    }
    let globals_at = globals_at.min(at);
    format!(
        "{}{globals}{}{init}{}",
        &result[..globals_at],
        &result[globals_at..at],
        &result[at..]
    )
}

/// Whether `id` is a shader-builtin VALUE name (GLSL `gl_*` inputs
/// such as `gl_FragCoord`/`gl_VertexID`, plus the bare builtin
/// functions usable as values): these vary per fragment/vertex, so
/// a `const` initializer mentioning one is not a constant
/// expression — previously only the `g_` uniform prefix was denied
/// and `gl_*` names slipped through as constants.
fn is_builtin_value_name(id: &str) -> bool {
    id.starts_with("gl_")
}

/// Whether a `const` initializer is a constant expression: no uniform and no function call other
/// than type constructors.
fn is_constant_initializer(
    rhs: &str,
    uniforms: &HashSet<String>,
    macro_converted: &HashSet<String>,
    non_constant: &HashSet<String>,
) -> bool {
    const CONSTRUCTORS: &[&str] = &[
        "float", "int", "uint", "bool", "vec2", "vec3", "vec4", "ivec2", "ivec3", "ivec4", "mat2",
        "mat3", "mat4", "float2", "float3", "float4", "int2", "int3", "int4", "CAST2", "CAST3",
        "CAST4",
    ];
    if re!(r"\w+").find_iter(rhs).any(|m| {
        m.as_str().starts_with("g_")
            || is_builtin_value_name(m.as_str())
            || uniforms.contains(m.as_str())
            || macro_converted.contains(m.as_str())
            || non_constant.contains(m.as_str())
    }) {
        return false;
    }
    re!(r"(\w+)\s*\(")
        .captures_iter(rhs)
        .all(|c| CONSTRUCTORS.contains(&&c[1]))
}

/// Whether `s` contains a comparison or logical operator at bracket depth 0.
fn has_top_level_comparison(s: &str) -> bool {
    let b = s.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            // Token-aware: `<<`/`>>` are shifts, not comparisons (a lone
            // `<`/`>` — including `<=`/`>=` — still is).
            b'<' | b'>' if depth <= 0 => {
                if i + 1 < b.len() && b[i + 1] == b[i] {
                    i += 2;
                    continue;
                }
                return true;
            }
            // Token-aware: only doubled `&&`/`||` are logical operators; a
            // single `&`/`|` is bitwise and must not read as a comparison.
            b'&' | b'|' if depth <= 0 => {
                if i + 1 < b.len() && b[i + 1] == b[i] {
                    return true;
                }
            }
            b'=' | b'!' if depth <= 0 && i + 1 < b.len() && b[i + 1] == b'=' => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Byte index of the `)` matching the `(` at `open`, if any. Starts the
/// scan at `open` instead of re-walking the prefix from byte 0 per call
/// (the old `skip_while` made every scan O(n·parens) on long bodies).
fn matching_close_paren(s: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (off, c) in s.get(open..)?.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + off);
                }
            }
            _ => {}
        }
    }
    None
}

/// Single-pass match table for `s`: `table[open]` is the byte index of the
/// `)` matching the `(` at `open` (stack definition, identical to
/// [`matching_close_paren`] for every `(`), or `None` when unmatched.
/// Precomputed once per fixup pass so the whole-body paren scans are
/// O(n) total instead of rescanning from each `(`.
fn paren_match_table(s: &str) -> Vec<Option<usize>> {
    let mut table = vec![None; s.len()];
    let mut stack: Vec<usize> = Vec::new();
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'(' => stack.push(i),
            b')' => {
                if let Some(open) = stack.pop() {
                    table[open] = Some(i);
                }
            }
            _ => {}
        }
    }
    table
}

/// The RHS of a compound assignment with its bool/comparison subexpression converted to
/// float, and nothing else touched: a ternary is left alone (its condition must stay
/// bool), a root-level comparison/logical wraps whole, and comparisons nested in
/// grouping parens under an arithmetic root wrap in place (`float(a < b) * vec` stays
/// a vec) — except grouping parens that are themselves a condition (followed by `?`,
/// or an `if(`/`while(` header), which must stay bool.
fn wrap_compound_rhs(rhs: &str, bools: &HashSet<String>, conv: &str) -> String {
    wrap_compound_rhs_depth(rhs, bools, conv, 0)
}
fn wrap_compound_rhs_depth(
    rhs: &str,
    bools: &HashSet<String>,
    conv: &str,
    // Named unlike the bracket-depth locals below, which shadow it.
    rec_depth: usize,
) -> String {
    let rhs = rhs.trim();
    if rhs.is_empty() {
        return rhs.to_string();
    }
    // Cast-unwrap (and ternary-group) recursion is one frame per
    // nesting level: `float(float(float(…)))` thousands deep
    // overflowed the stack. Past the cap, fail soft to the text
    // unchanged (each unwinding level then also returns its own
    // cast verbatim), never a stack overflow.
    if rec_depth >= 64 {
        return rhs.to_string();
    }
    // Ternary: wrap the condition (before the top-level `?`) only.
    let mut depth = 0i32;
    let mut question = None;
    for (i, c) in rhs.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            '?' if depth <= 0 => {
                question = Some(i);
                break;
            }
            _ => {}
        }
    }
    if let Some(q) = question {
        // A ternary condition must stay bool: `float(cond) ? a : b` is invalid GLSL.
        // But when a *branch* is a bool-producing comparison/logical, the ternary's
        // result is bool and a compound assignment needs its float: wrap the whole
        // ternary (`float(c ? a < b : d < e)`) — the condition inside stays bool,
        // only the result converts. Branches carrying a value type (vectors) keep
        // the untouched form.
        let rest = &rhs[q + 1..];
        // Branch colon matching this `?` (nested ternaries skipped).
        let mut nested = 0i32;
        let mut d = 0i32;
        let mut colon = None;
        for (i, c) in rest.char_indices() {
            match c {
                '(' | '[' | '{' => d += 1,
                ')' | ']' | '}' => d -= 1,
                '?' if d <= 0 => nested += 1,
                ':' if d <= 0 => {
                    if nested == 0 {
                        colon = Some(q + 1 + i);
                        break;
                    }
                    nested -= 1;
                }
                _ => {}
            }
        }
        // A branch is bool-producing when, after stripping grouping parens and
        // negation runs (`!(a < b)`, `((a < b))`, `!flag`), it is a comparison /
        // logical expression, a bool literal, or a bare known-bool operand
        // (`flag`, `v.x`, `arr[i]` over a declared bool).
        let branch_is_bool = |branch: &str| -> bool {
            let mut b = branch.trim();
            loop {
                let before_len = b.len();
                while b.starts_with('(')
                    && matching_close_paren(b, 0).is_some_and(|c| c == b.len() - 1)
                {
                    b = b[1..b.len() - 1].trim();
                }
                b = b.trim_start();
                while let Some(rest) = b.strip_prefix('!') {
                    if rest.starts_with('=') {
                        break;
                    }
                    b = rest.trim_start();
                }
                if b.len() == before_len {
                    break;
                }
            }
            if matches!(b, "true" | "false") {
                return true;
            }
            if has_top_level_comparison(b) {
                return true;
            }
            // Bare known-bool operand (member/index chains over a bool base).
            let mut chars = b.char_indices();
            if let Some((_, first)) = chars.next() {
                if !(first.is_ascii_alphabetic() || first == '_') {
                    return false;
                }
                let base_end = b
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(b.len());
                if !bools.contains(&b[..base_end]) {
                    return false;
                }
                let mut rest = &b[base_end..];
                loop {
                    rest = rest.trim_start();
                    if rest.is_empty() {
                        return true;
                    }
                    if let Some(after) = rest.strip_prefix('.') {
                        let id_len = after
                            .chars()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .map(char::len_utf8)
                            .sum::<usize>();
                        if id_len == 0 {
                            return false;
                        }
                        rest = &after[id_len..];
                    } else if let Some(stripped) = rest.strip_prefix('[') {
                        // Balanced close (nested index `idx[0]` inside).
                        match matching_close_bracket(rest, 0) {
                            Some(at) => rest = &rest[at + 1..],
                            None => return false,
                        }
                        let _ = stripped;
                    } else {
                        return false;
                    }
                }
            }
            false
        };
        if let Some(c) = colon {
            let then_branch = &rhs[q + 1..c];
            let else_branch = &rhs[c + 1..];
            let (then_bool, else_bool) = (branch_is_bool(then_branch), branch_is_bool(else_branch));
            if then_bool && else_bool {
                // The whole ternary is the rvalue: convert in the target
                // family (`int(c ? a < b : d < e)` for an int target).
                return format!("{conv}({rhs})");
            }
            if then_bool || else_bool {
                // Mismatched branches: wrapping the whole ternary (`float(c ?
                // a < b : 0.0)`) still fails naga — GLSL unifies the branch
                // types before the outer conversion applies. Convert only the
                // bool-producing branch to float so both branches agree.
                let wrap_branch = |branch: &str, is_bool: bool| {
                    let branch = branch.trim();
                    if is_bool {
                        // Target family, not always float: an int/uint
                        // target's other branch is int/uint-typed, and
                        // GLSL ternary branches must unify — `float(a<b)`
                        // beside `0`/`0u` never does, whatever outer
                        // conversion wraps the whole ternary afterwards.
                        format!("{conv}({branch})")
                    } else {
                        branch.to_string()
                    }
                };
                let ternary = format!(
                    "{} ? {} : {}",
                    rhs[..q].trim_end(),
                    wrap_branch(then_branch, then_bool),
                    wrap_branch(else_branch, else_bool)
                );
                // Branches unify through float above; an int/uint target
                // then takes the whole (now numeric) ternary through its
                // own constructor instead of storing a float.
                return if conv == "float" {
                    ternary
                } else {
                    format!("{conv}({ternary})")
                };
            }
        }
        return rhs.to_string();
    }
    if has_top_level_comparison(rhs) {
        // Whole-rvalue conversion in the target family: an int/uint target
        // takes `int(a > b)`/`uint(a > b)` (a `float(...)` store there is
        // rejected by naga).
        if rhs.starts_with(&format!("{conv}(")) && call_spans_whole_expression(rhs) {
            return rhs.to_string();
        }
        return format!("{conv}({rhs})");
    }
    // A whole-RHS cast (`float(…)`, and for int/uint targets `int(…)` /
    // `uint(…)`) whose inner ternary branches mismatch
    // (`float(c ? a < b : 0.0)`, `int(c ? a < b : 0)`): the outer
    // conversion does not rescue the branch-type unification naga
    // performs inside it. Unwrap, convert the bool branch individually
    // (recursion, target-typed), and let the result stand.
    for cast in [conv, "float", "int", "uint"] {
        let prefix = format!("{cast}(");
        if rhs.starts_with(&prefix) && call_spans_whole_expression(rhs) {
            let inner = rhs[prefix.len()..rhs.len() - 1].trim();
            let processed = wrap_compound_rhs_depth(inner, bools, conv, rec_depth + 1);
            if processed != inner {
                return processed;
            }
            return rhs.to_string();
        }
    }
    // Comparisons only inside grouping parens: wrap those groups (not call arguments).
    let bytes = rhs.as_bytes();
    let mut out = String::with_capacity(rhs.len() + 8);
    // Enclosing frames for bracket context: a parenthesised
    // comparison that is itself an index (`arr[(a<b)]`) converts
    // through `int(...)`, never the float family — a float index is
    // invalid GLSL. Call arguments inside a bracket keep the
    // target conversion (their type is the callee's).
    #[derive(Clone, Copy, PartialEq)]
    enum CmpFrame {
        Call,
        Group,
        Bracket,
    }
    let mut frames: Vec<CmpFrame> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            let prev = rhs[..i].trim_end().chars().next_back();
            let is_call = prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == '_');
            let in_bracket_index = frames
                .iter()
                .rev()
                .find_map(|f| match f {
                    CmpFrame::Bracket => Some(true),
                    CmpFrame::Call => Some(false),
                    CmpFrame::Group => None,
                })
                .unwrap_or(false);
            // A parenthesised comparison/logical group next to a
            // bitwise/shift operator (`(a < b) & 1`, `(c ? a<b : d<e) << 1`)
            // is an integral context: converting it through the target
            // family (`float(a < b) & 1`) is invalid GLSL where the
            // `int(...)` group is the HLSL bool-to-int value. Doubled
            // `&&`/`||` neighbours are logical and keep the group bool
            // (no conversion here at all).
            let integral_group = matching_close_paren(rhs, i).is_some_and(|close| {
                let after = rhs[close + 1..].trim_start();
                let next_integral = after.starts_with("<<")
                    || after.starts_with(">>")
                    || (matches!(after.chars().next(), Some('&' | '|' | '^'))
                        && !after.starts_with("&&")
                        && !after.starts_with("||"));
                let before = rhs[..i].trim_end().trim_end_matches('!').trim_end();
                let prev_integral = before.ends_with("<<")
                    || before.ends_with(">>")
                    || ((before.ends_with('&') && !before.ends_with("&&"))
                        || (before.ends_with('|') && !before.ends_with("||"))
                        || before.ends_with('^'));
                next_integral || prev_integral
            });
            let group_conv = if in_bracket_index || (integral_group && conv != "uint") {
                "int"
            } else {
                conv
            };
            if !is_call {
                if let Some(close) = matching_close_paren(rhs, i) {
                    let inner = &rhs[i + 1..close];
                    // A group that is a condition — followed by `?`, or directly after
                    // an `if`/`while` header — must stay bool, not become `float(...)`.
                    let next_non_space = rhs[close + 1..].trim_start().chars().next();
                    let before_group = rhs[..i].trim_end();
                    let header_before = ["if", "while"].iter().any(|kw| {
                        before_group.strip_suffix(kw).is_some_and(|pre| {
                            pre.chars()
                                .next_back()
                                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
                        })
                    });
                    let is_condition = next_non_space == Some('?') || header_before;
                    // A group that is itself a ternary (`(c ? vecA : vecB)`): its
                    // branches carry the vector type, so float-wrapping the group would
                    // collapse it — bare comparison groups get the wrap below, and
                    // ternary groups get their branches converted individually
                    // (recursion: a bool branch becomes `float(...)`, a
                    // both-bool ternary becomes one `float(...)` result).
                    let mut inner_depth = 0i32;
                    let inner_is_ternary = inner.bytes().any(|b| match b {
                        b'(' | b'[' | b'{' => {
                            inner_depth += 1;
                            false
                        }
                        b')' | b']' | b'}' => {
                            inner_depth -= 1;
                            false
                        }
                        b'?' => inner_depth <= 0,
                        _ => false,
                    });
                    if !is_condition && inner_is_ternary {
                        // Parenthesised ternary group in a value position:
                        // convert its bool-producing branches in place
                        // (`(c ? a < b : 0.0) * x` ->
                        // `(c ? float(a < b) : 0.0) * x`) instead of skipping
                        // the group whole, which left the bool branch to fail
                        // branch unification. A vector ternary recurses to
                        // itself unchanged and stays untouched.
                        let processed =
                            wrap_compound_rhs_depth(inner, bools, group_conv, rec_depth + 1);
                        let processed = processed.trim();
                        if processed != inner.trim() {
                            // A `!` directly before the group negates the
                            // ternary result: when both branches were bool
                            // the recursion produced one `float(ternary)`,
                            // so lift the negation run into that wrap
                            // (`float(!(c ? a < b : d < e))`) rather than
                            // negating the float.
                            let mut negs = 0usize;
                            let mut run = 0usize;
                            for last in out.chars().rev() {
                                if last == '!' {
                                    negs += 1;
                                    run += 1;
                                } else if last.is_whitespace() {
                                    run += 1;
                                } else {
                                    break;
                                }
                            }
                            if negs > 0
                                && processed.starts_with(&format!("{group_conv}("))
                                && call_spans_whole_expression(processed)
                            {
                                for _ in 0..run {
                                    out.pop();
                                }
                                let ternary =
                                    processed[group_conv.len() + 1..processed.len() - 1].trim();
                                out.push_str(&format!(
                                    "{group_conv}({}({}))",
                                    "!".repeat(negs),
                                    ternary
                                ));
                            } else {
                                out.push_str(&format!("({processed})"));
                            }
                            i = close + 1;
                            continue;
                        }
                    }
                    if !is_condition
                        && !inner_is_ternary
                        && has_top_level_comparison(inner)
                        && !inner.trim_start().starts_with(&format!("{group_conv}("))
                    {
                        // A `!` directly before the group negates the *comparison*:
                        // `!float(a < b)` applies `!` to a float (invalid GLSL), so
                        // lift the negation run into the wrap — for a compound RHS
                        // the whole group converts: `v *= !(a < b)` ->
                        // `v *= float(!(a < b))`.
                        let mut negs = 0usize;
                        let mut run = 0usize;
                        for last in out.chars().rev() {
                            if last == '!' {
                                negs += 1;
                                run += 1;
                            } else if last.is_whitespace() {
                                run += 1;
                            } else {
                                break;
                            }
                        }
                        if negs > 0 {
                            for _ in 0..run {
                                out.pop();
                            }
                        }
                        // Target conversion, not always `float`: an int/uint
                        // compound target takes `int(!(a < b))` (a float
                        // store there is rejected by naga; the ternary arm
                        // above already keys off `conv`).
                        if negs > 0 {
                            out.push_str(&format!(
                                "{group_conv}({}({}))",
                                "!".repeat(negs),
                                inner.trim()
                            ));
                        } else {
                            out.push_str(&format!("{group_conv}({})", inner.trim()));
                        }
                        i = close + 1;
                        continue;
                    }
                }
            }
        }
        match bytes[i] {
            b'(' => {
                let prev = rhs[..i].trim_end().chars().next_back();
                let is_call = prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == '_');
                frames.push(if is_call {
                    CmpFrame::Call
                } else {
                    CmpFrame::Group
                });
            }
            b'[' => frames.push(CmpFrame::Bracket),
            b')' => {
                if matches!(frames.last(), Some(CmpFrame::Call | CmpFrame::Group)) {
                    frames.pop();
                }
            }
            b']' => {
                if matches!(frames.last(), Some(CmpFrame::Bracket)) {
                    frames.pop();
                }
            }
            _ => {}
        }
        let ch_len = rhs[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        out.push_str(&rhs[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// `(a < b) * x` / `x * (a < b)` -> `float(a < b) * x`; HLSL converts the bool implicitly.
fn comparison_arithmetic(line: &str) -> String {
    // Any arithmetic operator (not just `*`) converts the bool in HLSL. The group only
    // needs a comparison in *any* `&&`/`||` segment (`(a < b && flag) * x` converts the
    // whole group once). The scan is balance-aware rather than a char-class regex:
    // the old inner pattern `[^(),?:;]+?` stopped at the first nested paren or
    // call comma, so `(mix(a, b) < c) * x` and `(a < f(x, y)) * z` slipped through
    // unwrapped. A group qualifies when it is not a call's argument list, contains
    // a comparison, has no top-level ternary, and sits next to an arithmetic
    // operator on either side.
    // Token-aware: `<<`/`>>` (and `<<=`/`>>=`) are shifts, not comparisons —
    // the old `<|>` regex wrapped `(a << b) * 2.0` as `float(a << b)`.
    let has_comparison = |s: &str| {
        // Depth-0 only: a comparison nested in a call/group inside this
        // group (`(f(a < b)) * x`, `(a + g(b < c)) * x`) does not type the
        // group bool — wrapping the whole group in `float(...)` would
        // corrupt a vector/scalar call result. A genuinely parenthesised
        // comparison (`((a < b)) * x`) is still caught when the scan
        // reaches the inner group itself.
        let b = s.as_bytes();
        let mut depth = 0i32;
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b'<' | b'>' if depth <= 0 => {
                    if i + 1 < b.len() && b[i + 1] == b[i] {
                        i += 2;
                        continue;
                    }
                    return true;
                }
                b'=' | b'!' if depth <= 0 && i + 1 < b.len() && b[i + 1] == b'=' => return true,
                _ => {}
            }
            i += 1;
        }
        false
    };
    // A group whose top-level operator is `&&`/`||` is bool-producing even
    // with no comparison inside (`(flag && ok) * 2.0`): HLSL converts it to
    // float in arithmetic, GLSL needs the explicit `float(...)` wrap just
    // like a comparison group. Only depth-0 logical operators count — one
    // nested in a call (`(f(a && b)) * x`) types the call, not the group.
    let has_top_level_logical = |s: &str| {
        let b = s.as_bytes();
        let mut depth = 0i32;
        let mut i = 0usize;
        while i < b.len() {
            match b[i] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b'&' | b'|' if depth <= 0 && i + 1 < b.len() && b[i + 1] == b[i] => return true,
                _ => {}
            }
            i += 1;
        }
        false
    };
    // `((a && b))`: the logical sits at depth 1 of the outer group, so the
    // depth-0 check on the raw inner text misses it — unwrap whole-paren
    // layers (grouping only, never call arguments) before re-testing.
    let has_logical_unwrapped = |s: &str| -> bool {
        let mut t = s.trim();
        loop {
            if t.starts_with('(') && matching_close_paren(t, 0).is_some_and(|c| c == t.len() - 1) {
                t = t[1..t.len() - 1].trim();
                continue;
            }
            break;
        }
        has_top_level_logical(t)
    };
    // `((a < b))`: same whole-paren nesting for comparisons — the outer
    // group's inner text `(a < b)` reads the comparison at depth 1, and
    // the inner group alone fails the arithmetic-neighbour gate (its
    // neighbour is the outer `)`), so without unwrapping neither layer
    // converted. Call interiors never unwrap (not whole-paren text).
    let has_comparison_unwrapped = |s: &str| -> bool {
        let mut t = s.trim();
        loop {
            if t.starts_with('(') && matching_close_paren(t, 0).is_some_and(|c| c == t.len() - 1) {
                t = t[1..t.len() - 1].trim();
                continue;
            }
            break;
        }
        has_comparison(t)
    };
    let is_arith = |c: char| matches!(c, '*' | '+' | '-' | '/' | '%');
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len() + 8);
    // Enclosing frames for bracket context (mirrors `wrap_compound_rhs`):
    // a parenthesised comparison inside an index bracket converts
    // through `int(...)`, never the float family — `arr[float(a < b) + 1]`
    // is an invalid float index. Call arguments inside a bracket keep
    // the float/modulo conversions (the callee's type governs there).
    #[derive(Clone, Copy, PartialEq)]
    enum CmpFrame {
        Call,
        Group,
        Bracket,
    }
    let mut frames: Vec<CmpFrame> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            let prev = line[..i].trim_end().chars().next_back();
            // A call's argument list is not a grouping paren — unless the word
            // before `(` is a keyword (`return (a < b) * x` is a group, as after
            // `if`/`while` an arithmetic neighbour still converts it).
            let prev_word: String = line[..i]
                .trim_end()
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            let is_call = prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == '_')
                && !matches!(
                    prev_word.as_str(),
                    "return"
                        | "if"
                        | "while"
                        | "for"
                        | "switch"
                        | "else"
                        | "do"
                        | "case"
                        | "default"
                );
            let in_bracket_index = frames
                .iter()
                .rev()
                .find_map(|f| match f {
                    CmpFrame::Bracket => Some(true),
                    CmpFrame::Call => Some(false),
                    CmpFrame::Group => None,
                })
                .unwrap_or(false);
            if !is_call {
                if let Some(close) = matching_close_paren(line, i) {
                    let inner = &line[i + 1..close];
                    let after_group = line[close + 1..].trim_start();
                    let next = after_group.chars().next();
                    let before_op = prev.is_some_and(is_arith);
                    // Bitwise/shift neighbours (`&`, `|`, `^`, `<<`,
                    // `>>`, incl. their compound-assign spellings) are
                    // integral contexts, like `%`: `float(a < b) & 1`
                    // is invalid GLSL where `int(a < b) & 1` is the
                    // HLSL bool-to-int value. Single `&`/`|` count,
                    // doubled `&&`/`||` are logical operators and the
                    // group correctly stays bool there.
                    let integral_next = after_group.starts_with("<<")
                        || after_group.starts_with(">>")
                        || (next == Some('&') && !after_group.starts_with("&&"))
                        || (next == Some('|') && !after_group.starts_with("||"))
                        || next == Some('^');
                    let before_group = line[..i].trim_end();
                    let before_core = {
                        let mut b = before_group;
                        loop {
                            let trimmed = b.trim_end_matches('!').trim_end();
                            if trimmed.len() == b.len() {
                                break b;
                            }
                            b = trimmed;
                        }
                    };
                    let integral_prev = before_core.ends_with("<<=")
                        || before_core.ends_with(">>=")
                        || before_core.ends_with("&=")
                        || before_core.ends_with("|=")
                        || before_core.ends_with("^=")
                        || before_core.ends_with("<<")
                        || before_core.ends_with(">>")
                        || (before_core.ends_with('&') && !before_core.ends_with("&&"))
                        || (before_core.ends_with('|') && !before_core.ends_with("||"))
                        || before_core.ends_with('^');
                    let integral = integral_next || integral_prev;
                    // A `%` neighbour converts through `int(...)`, not
                    // `float(...)`: GLSL `%` is an integer operator, so
                    // `float(a < b) % 2` is invalid where `int(a < b) % 2`
                    // is the HLSL bool-to-int value.
                    // In a bracket index there is no float wrap and no
                    // `mod()` rewrite either: `int(a < b) % 2` is a valid
                    // integer index expression, `mod(float(..), ..)` is not.
                    let modulo = !in_bracket_index && (prev == Some('%') || next == Some('%'));
                    let conv = if modulo || in_bracket_index || integral {
                        "int"
                    } else {
                        "float"
                    };
                    // A top-level ternary inside keeps its bool branches: wrapping
                    // the whole group would collapse a vector ternary.
                    let inner_depth = {
                        let mut d = 0i32;
                        let mut ternary = false;
                        for c in inner.chars() {
                            match c {
                                '(' | '[' | '{' => d += 1,
                                ')' | ']' | '}' => d -= 1,
                                '?' if d <= 0 => ternary = true,
                                _ => {}
                            }
                        }
                        ternary
                    };
                    if (has_comparison(inner)
                        || has_comparison_unwrapped(inner)
                        || has_top_level_logical(inner)
                        || has_logical_unwrapped(inner))
                        && !inner_depth
                        && (before_op || next.is_some_and(is_arith) || integral)
                        && !inner.trim_start().starts_with(&format!("{conv}("))
                    {
                        // Lift a directly preceding `!` run into the wrap:
                        // `!float(a < b)` negates a float (invalid); the group
                        // negation converts as a whole, `float(!(a < b))`.
                        let mut ng = 0usize;
                        if prev == Some('!') {
                            let mut run = 0usize;
                            for c in out.chars().rev() {
                                if c == '!' {
                                    ng += 1;
                                    run += 1;
                                } else if c.is_whitespace() {
                                    run += 1;
                                } else {
                                    break;
                                }
                            }
                            for _ in 0..run {
                                out.pop();
                            }
                        }
                        // A `%` neighbour rewrites to `mod()` with typed
                        // operands: `int(a < b) % 2.0` (the old wrap) is
                        // still invalid GLSL when the other operand is a
                        // float. Only simple-operand shapes rewrite — the
                        // group as the whole left operand of `%` (nothing
                        // multiplicative before it) or the whole right
                        // operand (nothing multiplicative or `%`-chained
                        // after it); the int-wrap below stays as fallback.
                        // An integral (bitwise/shift) neighbour keeps the
                        // int-wrap instead: `mod(float(..), ..)` beside
                        // `& 1` would still be a float bitwise operand.
                        if modulo && !integral {
                            fn primary_end(s: &str, mut j: usize) -> Option<usize> {
                                let b = s.as_bytes();
                                while j < b.len() && b[j].is_ascii_whitespace() {
                                    j += 1;
                                }
                                while j < b.len() && matches!(b[j], b'+' | b'-' | b'!') {
                                    j += 1;
                                    while j < b.len() && b[j].is_ascii_whitespace() {
                                        j += 1;
                                    }
                                }
                                if j >= b.len() {
                                    return None;
                                }
                                if b[j] == b'(' {
                                    j = matching_close_paren(s, j)? + 1;
                                } else if b[j].is_ascii_alphanumeric()
                                    || b[j] == b'_'
                                    || b[j] >= 0x80
                                {
                                    while j < b.len()
                                        && (b[j].is_ascii_alphanumeric()
                                            || b[j] == b'_'
                                            || b[j] == b'.'
                                            || b[j] >= 0x80
                                            // Exponent sign (`1e-3`): part of
                                            // the numeric token, not a binary
                                            // operator ending the operand.
                                            || (matches!(b[j], b'+' | b'-')
                                                && j >= 2
                                                && matches!(b[j - 1], b'e' | b'E')
                                                && (b[j - 2].is_ascii_digit()
                                                    || b[j - 2] == b'.')
                                                && b
                                                    .get(j + 1)
                                                    .is_some_and(|d| d.is_ascii_digit())))
                                    {
                                        j += 1;
                                    }
                                } else {
                                    return None;
                                }
                                loop {
                                    let save = j;
                                    while j < b.len() && b[j].is_ascii_whitespace() {
                                        j += 1;
                                    }
                                    if j >= b.len() {
                                        j = save;
                                        break;
                                    }
                                    match b[j] {
                                        b'.' => {
                                            j += 1;
                                            let name_start = j;
                                            while j < b.len()
                                                && (b[j].is_ascii_alphanumeric()
                                                    || b[j] == b'_'
                                                    || b[j] >= 0x80)
                                            {
                                                j += 1;
                                            }
                                            if j == name_start {
                                                j = save;
                                                break;
                                            }
                                        }
                                        b'[' => {
                                            let mut depth = 0i32;
                                            let mut closed = false;
                                            while j < b.len() {
                                                match b[j] {
                                                    b'[' => depth += 1,
                                                    b']' => {
                                                        depth -= 1;
                                                        if depth == 0 {
                                                            closed = true;
                                                            j += 1;
                                                            break;
                                                        }
                                                    }
                                                    _ => {}
                                                }
                                                j += 1;
                                            }
                                            if !closed {
                                                return None;
                                            }
                                        }
                                        b'(' => {
                                            j = matching_close_paren(s, j)? + 1;
                                        }
                                        _ => {
                                            j = save;
                                            break;
                                        }
                                    }
                                }
                                Some(j)
                            }
                            fn float_wrap(x: &str) -> String {
                                let x = x.trim();
                                if x.starts_with("float(")
                                    && matching_close_paren(x, 5).is_some_and(|c| c == x.len() - 1)
                                {
                                    x.to_string()
                                } else {
                                    format!("float({x})")
                                }
                            }
                            fn mod_left_start(s: &str) -> Option<usize> {
                                let t = s.trim_end();
                                if !t.ends_with('%') {
                                    return None;
                                }
                                let tb = t.as_bytes();
                                let pct = t.len() - 1;
                                let mut depth = 0i32;
                                let mut sep: Option<(usize, u8)> = None;
                                for (idx, &ch) in tb[..pct].iter().enumerate() {
                                    match ch {
                                        b'(' | b'[' | b'{' => depth += 1,
                                        b')' | b']' | b'}' => depth -= 1,
                                        b';' | b',' | b'=' | b'+' | b'-' | b'*' | b'/' | b'%'
                                        | b'?' | b':' | b'&' | b'|'
                                            if depth <= 0 =>
                                        {
                                            // Exponent sign (`1e-3 % …`): the
                                            // `e` follows a digit/`.` and a
                                            // digit follows the sign — not a
                                            // separator (taking it truncated
                                            // the LHS to the exponent digits).
                                            let exponent_sign = matches!(ch, b'+' | b'-')
                                                && idx >= 2
                                                && matches!(tb[idx - 1], b'e' | b'E')
                                                && (tb[idx - 2].is_ascii_digit()
                                                    || tb[idx - 2] == b'.')
                                                && tb
                                                    .get(idx + 1)
                                                    .is_some_and(|d| d.is_ascii_digit());
                                            if !exponent_sign {
                                                sep = Some((idx, ch));
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                let start = match sep {
                                    Some((idx, ch)) => {
                                        if matches!(ch, b'*' | b'/' | b'%') {
                                            return None;
                                        }
                                        if matches!(ch, b'+' | b'-') {
                                            // Unary sign belongs to the operand.
                                            let mut p = idx;
                                            while p > 0 && tb[p - 1].is_ascii_whitespace() {
                                                p -= 1;
                                            }
                                            let unary = p == 0
                                                || matches!(
                                                    tb[p - 1],
                                                    b'(' | b','
                                                        | b'='
                                                        | b';'
                                                        | b'['
                                                        | b'{'
                                                        | b'?'
                                                        | b':'
                                                        | b'+'
                                                        | b'-'
                                                        | b'*'
                                                        | b'/'
                                                        | b'%'
                                                        | b'<'
                                                        | b'>'
                                                        | b'!'
                                                        | b'&'
                                                        | b'|'
                                                );
                                            if unary {
                                                idx
                                            } else {
                                                idx + 1
                                            }
                                        } else {
                                            idx + 1
                                        }
                                    }
                                    None => 0,
                                };
                                let lhs_raw = &t[start..pct];
                                let lhs = lhs_raw.trim();
                                if lhs.is_empty() {
                                    return None;
                                }
                                let tstart = start + (lhs_raw.len() - lhs_raw.trim_start().len());
                                let tend = primary_end(t, tstart)?;
                                if t[tend..pct].trim().is_empty() {
                                    Some(tstart)
                                } else {
                                    None
                                }
                            }
                            let group_operand = if ng > 0 {
                                format!("float({}({}))", "!".repeat(ng), inner.trim())
                            } else {
                                float_wrap(inner)
                            };
                            let eff_prev = out.trim_end().chars().next_back();
                            // Group is the left operand: `(a < b) % rhs`.
                            if next == Some('%') && !matches!(eff_prev, Some('*' | '/' | '%')) {
                                let after_close = &line[close + 1..];
                                let j = close
                                    + 1
                                    + (after_close.len() - after_close.trim_start().len());
                                if bytes.get(j) == Some(&b'%') && bytes.get(j + 1) != Some(&b'=') {
                                    if let Some(rhs_end) = primary_end(line, j + 1) {
                                        // `primary_end` must span the whole
                                        // RHS primary: a cast operand
                                        // (`% (int)x` — the parenthesised
                                        // type stops the scan at `x`) or a
                                        // postfix `++`/`--` continues the
                                        // primary past `rhs_end`, and
                                        // rewriting the truncated text
                                        // corrupts both shapes
                                        // (`float((int))x`, `mod(...)++`).
                                        // Decline to the int-wrap fallback,
                                        // which keeps them intact.
                                        let after = line[rhs_end..].trim_start();
                                        let rhs_continues = after.starts_with("++")
                                            || after.starts_with("--")
                                            || after.chars().next().is_some_and(|c| {
                                                c.is_ascii_alphanumeric()
                                                    || c == '_'
                                                    || c == '.'
                                                    || (c as u32) >= 0x80
                                            });
                                        if !rhs_continues {
                                            let rhs_text = line[j + 1..rhs_end].trim();
                                            out.push_str(&format!(
                                                "mod({group_operand}, {})",
                                                float_wrap(rhs_text)
                                            ));
                                            i = rhs_end;
                                            continue;
                                        }
                                    }
                                }
                            }
                            // Group is the right operand: `lhs % (a < b)`.
                            if eff_prev == Some('%') && !matches!(next, Some('*' | '/' | '%')) {
                                if let Some(start) = mod_left_start(&out) {
                                    let pct = out.trim_end().len() - 1;
                                    let lhs = out[start..pct].trim().to_string();
                                    out.truncate(start);
                                    out.push_str(&format!(
                                        "mod({}, {group_operand})",
                                        float_wrap(&lhs)
                                    ));
                                    i = close + 1;
                                    continue;
                                }
                            }
                        }
                        if ng > 0 {
                            out.push_str(&format!("{conv}({}({}))", "!".repeat(ng), inner.trim()));
                        } else {
                            out.push_str(&format!("{conv}({})", inner.trim()));
                        }
                        i = close + 1;
                        continue;
                    }
                }
            }
        }
        match bytes[i] {
            b'(' => {
                let prev = line[..i].trim_end().chars().next_back();
                let is_call = prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == '_');
                frames.push(if is_call {
                    CmpFrame::Call
                } else {
                    CmpFrame::Group
                });
            }
            b'[' => frames.push(CmpFrame::Bracket),
            b')' => {
                if matches!(frames.last(), Some(CmpFrame::Call | CmpFrame::Group)) {
                    frames.pop();
                }
            }
            b']' => {
                if matches!(frames.last(), Some(CmpFrame::Bracket)) {
                    frames.pop();
                }
            }
            _ => {}
        }
        let ch_len = line[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        out.push_str(&line[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// Scalar and vector widths an HLSL-style overload may mix.
/// Width 0 stands for an `int` scalar (`step(x, 1)`), offered for two-argument functions only.
const WIDTHS: [usize; 5] = [1, 2, 3, 4, 0];

fn glsl_type(width: usize) -> String {
    if width == 0 {
        "int".to_string()
    } else if width == 1 {
        "float".to_string()
    } else {
        format!("vec{width}")
    }
}

/// Overloads `tpMix` / `tpStep` / ... of the GLSL builtins for every mix of scalar and vector
/// arguments; the result has the width of the shortest vector argument (HLSL truncation). Only
/// the functions `source` calls are emitted. Returns the definitions followed by the `#define`s
/// that route the builtin names to them.
pub fn lax_builtin_overloads(source: &str) -> String {
    const FUNCTIONS: &[(&str, usize)] = &[
        ("mix", 3),
        ("clamp", 3),
        ("smoothstep", 3),
        ("step", 2),
        ("min", 2),
        ("max", 2),
        ("pow", 2),
    ];
    // Decide from the comment/string-masked source: a `mix(`/`lerp(`
    // mention inside a comment or string literal must not emit the
    // overload set (and the `#define` route that hijacks the name for
    // the whole stage).
    let masked_source = {
        let mut in_block = false;
        source
            .split('\n')
            .map(|l| mask_comments_line_stateful(l, &mut in_block))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut defs = String::new();
    let mut routes = String::new();
    for &(name, arity) in FUNCTIONS {
        let called = |spell: &str| {
            Regex::new(&format!(r"\b{spell}\s*\("))
                .map(|r| r.is_match(&masked_source))
                .unwrap_or(false)
        };
        // `lerp` is the HLSL spelling of `mix` (the preamble aliases it), so a shader
        // that only calls `lerp(...)` still needs the `tp_mix` overload set.
        let lerp_called = name == "mix" && called("lerp");
        if !called(name) && !lerp_called {
            continue;
        }
        let tp = format!("tp_{name}");
        let kinds: usize = if arity == 2 { 5 } else { 4 };
        let combos = kinds.pow(arity as u32);
        for code in 0..combos {
            let widths: Vec<usize> = (0..arity)
                .map(|k| WIDTHS[(code / kinds.pow(k as u32)) % kinds])
                .collect();
            // Return width follows the argument types: the all-int
            // overload (`min(int, int)`, `max`, `step`, `pow`) returns
            // `int` (width 0), not `float` — a float result hijacked
            // every int store (`int x = min(a, b)` failed to compile).
            // Mixed int/float scalars keep the float result.
            let w = if widths.iter().all(|&w| w == 0) {
                0
            } else {
                widths.iter().copied().filter(|&w| w > 1).min().unwrap_or(1)
            };
            let params: Vec<String> = widths
                .iter()
                .enumerate()
                .map(|(k, &wk)| format!("{} a{k}", glsl_type(wk)))
                .collect();
            let args: Vec<String> = widths
                .iter()
                .enumerate()
                .map(|(k, &wk)| match (wk, w) {
                    (a, b) if a == b => format!("a{k}"),
                    (0, 1) => format!("float(a{k})"),
                    (0 | 1, b) => format!("vec{b}(a{k})"),
                    (_, b) => format!("a{k}.{}", &"xyzw"[..b]),
                })
                .collect();
            // `step`/`pow` are float-only builtins: called with int
            // arguments they promote to float, so the int overload
            // converts the result back (`min`/`max` stay direct — the
            // builtin already returns int there).
            let call = if w == 0 && matches!(name, "step" | "pow") {
                format!("int({name}({}))", args.join(", "))
            } else {
                format!("{name}({})", args.join(", "))
            };
            defs.push_str(&format!(
                "{} {tp}({}) {{ return {call}; }}\n",
                glsl_type(w),
                params.join(", "),
            ));
        }
        routes.push_str(&format!("#undef {name}\n#define {name} {tp}\n"));
        if lerp_called {
            routes.push_str(&format!("#undef lerp\n#define lerp {tp}\n"));
        }
    }
    format!("{defs}{routes}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_ternary_condition_becomes_a_bool() {
        let bools: HashSet<String> = ["flag".to_string()].into_iter().collect();
        assert_eq!(
            ternary_condition_bool("vec4 f = outside ? a : b;", &bools),
            "vec4 f = bool(outside) ? a : b;"
        );
        assert_eq!(
            ternary_condition_bool("mask = INVERT ? 1 - mask : mask;", &bools),
            "mask = bool(INVERT) ? 1 - mask : mask;"
        );
        assert_eq!(
            ternary_condition_bool("x = flag ? 1.0 : 0.0;", &bools),
            "x = flag ? 1.0 : 0.0;"
        );
        assert_eq!(
            ternary_condition_bool("x = a < b ? 1.0 : 0.0;", &bools),
            "x = a < b ? 1.0 : 0.0;"
        );
    }

    #[test]
    fn round18_index_ternary_bitwise_and_negation_conversions() {
        let no_bools: HashSet<String> = HashSet::new();
        // (14) Parenthesised comparison in an index bracket takes
        // int(), not the float family.
        assert_eq!(
            convert_bool_rvalue("arr[(a < b)]", &no_bools, "float"),
            "arr[int(a < b)]"
        );
        assert_eq!(
            convert_bool_rvalue("arr[(a < b) + 1]", &no_bools, "float"),
            "arr[int(a < b) + 1]"
        );
        // (15) Compound logical ternary conditions convert every
        // float operand, parenthesised or not.
        assert_eq!(
            ternary_condition_bool("x = (outside && ready) ? a : b;", &no_bools),
            "x = (bool(outside) && bool(ready)) ? a : b;"
        );
        assert_eq!(
            ternary_condition_bool("x = outside && ready ? a : b;", &no_bools),
            "x = bool(outside) && bool(ready) ? a : b;"
        );
        let bools: HashSet<String> = ["flag".to_string()].into_iter().collect();
        assert_eq!(
            ternary_condition_bool("x = (flag && ready) ? a : b;", &bools),
            "x = (flag && bool(ready)) ? a : b;"
        );
        // (16) Negation after ==/!= with a parenthesised bool LHS
        // stays bool (no float(!bool(h))).
        for (line, expect_sub) in [
            ("x = (a < b) == !h;", "== !bool(h)"),
            ("x = (flag) == !h;", "== !bool(h)"),
            ("x = (flag) != !h;", "!= !bool(h)"),
        ] {
            let out = negate_non_bool(line, &bools, None, "float", &[], &HashMap::new());
            assert!(out.contains(expect_sub), "{line} -> {out}");
            assert!(!out.contains("float(!bool(h))"), "{line} -> {out}");
        }
        // (17) Bitwise/shift compound assigns convert bool RHS like
        // the arithmetic compounds (int target -> int(...)).
        let decl_types: HashMap<String, &'static str> =
            [("mask".to_string(), "int")].into_iter().collect();
        assert_eq!(
            bool_rvalue_conversion("mask &= flag;", &bools, &decl_types, false, "float", &[]),
            "mask &= int(flag);"
        );
        assert_eq!(
            bool_rvalue_conversion(
                "mask <<= (a < b);",
                &bools,
                &decl_types,
                false,
                "float",
                &[]
            ),
            "mask <<= int(a < b);"
        );
        assert_eq!(
            bool_rvalue_conversion("mask |= flag;", &bools, &decl_types, false, "float", &[]),
            "mask |= int(flag);"
        );
    }

    #[test]
    fn round19_call_args_bracket_comparison_shift_and_texture_conversions() {
        let bools: HashSet<String> = ["flag".to_string()].into_iter().collect();
        let no_bools: HashSet<String> = HashSet::new();
        // (8) Inside a call, only the bare bool argument itself is
        // blocked; arithmetic subexpressions in the arguments convert.
        assert_eq!(
            wrap_bare_bool_operands("f(flag)", &bools, "float"),
            "f(flag)"
        );
        assert_eq!(
            wrap_bare_bool_operands("f(flag * 2.0)", &bools, "float"),
            "f(float(flag) * 2.0)"
        );
        assert_eq!(
            wrap_bare_bool_operands("f(1.0, flag * 2.0)", &bools, "float"),
            "f(1.0, float(flag) * 2.0)"
        );
        assert_eq!(
            wrap_bare_bool_operands("f(arr[flag])", &bools, "float"),
            "f(arr[int(flag)])"
        );
        // (15) Shift/bitwise neighbours are integral contexts.
        assert_eq!(
            wrap_bare_bool_operands("flag << 2", &bools, "float"),
            "int(flag) << 2"
        );
        assert_eq!(
            wrap_bare_bool_operands("2 << flag", &bools, "float"),
            "2 << int(flag)"
        );
        assert_eq!(
            wrap_bare_bool_operands("flag & 1", &bools, "int"),
            "int(flag) & 1"
        );
        assert_eq!(
            wrap_bare_bool_operands("flag | 2", &bools, "uint"),
            "uint(flag) | 2"
        );
        // …while comparisons and logicals stay bool.
        assert_eq!(
            wrap_bare_bool_operands("flag < 2", &bools, "float"),
            "flag < 2"
        );
        assert_eq!(
            wrap_bare_bool_operands("flag && ok", &bools, "float"),
            "flag && ok"
        );
        // (9) A parenthesised comparison with an arithmetic neighbour
        // inside an index bracket takes int(), never float().
        assert_eq!(
            comparison_arithmetic("arr[float(a<b)+1]"),
            "arr[float(a<b)+1]"
        );
        assert_eq!(
            comparison_arithmetic("x = arr[(a < b) + 1];"),
            "x = arr[int(a < b) + 1];"
        );
        assert_eq!(
            comparison_arithmetic("x = arr[(a < b) % 2];"),
            "x = arr[int(a < b) % 2];"
        );
        // Outside a bracket the float wrap is unchanged.
        assert_eq!(
            comparison_arithmetic("x = (a < b) * 2.0;"),
            "x = float(a < b) * 2.0;"
        );
        // (10) Compound logical ternary: call/cast and negated operands.
        assert_eq!(
            ternary_condition_bool("x = f(a) && g(b) ? 1.0 : 0.0;", &no_bools),
            "x = bool(f(a)) && bool(g(b)) ? 1.0 : 0.0;"
        );
        assert_eq!(
            ternary_condition_bool("x = float(h) && ready ? 1.0 : 0.0;", &no_bools),
            "x = bool(float(h)) && bool(ready) ? 1.0 : 0.0;"
        );
        assert_eq!(
            ternary_condition_bool("x = float(!bool(h)) && ready ? 1.0 : 0.0;", &no_bools),
            "x = bool(float(!bool(h))) && bool(ready) ? 1.0 : 0.0;"
        );
        assert_eq!(
            ternary_condition_bool("x = !h && ready ? 1.0 : 0.0;", &no_bools),
            "x = !bool(h) && bool(ready) ? 1.0 : 0.0;"
        );
        assert_eq!(
            ternary_condition_bool("x = bool(h) && ready ? 1.0 : 0.0;", &no_bools),
            "x = bool(h) && bool(ready) ? 1.0 : 0.0;"
        );
        // (11) Scalar fragment varying against a wider vertex varying.
        let vert = "varying vec4 v_X;\n";
        let frag = "varying float v_X;\nvoid main() { x = v_X; }\n";
        let out = localize_fragment_varyings(vert, frag);
        assert!(out.contains("vec4 v_X;"), "{out}");
        assert!(out.contains("tp_local_v_X = v_X.x;"), "{out}");
        // (12) uint/bvec/bool vector declarations truncate like intN.
        let widths: HashMap<String, usize> = [("v4".to_string(), 4usize)].into_iter().collect();
        assert_eq!(
            convert_vector_statement("uint2 m = v4;", &widths, &HashMap::new()),
            "uint2 m = v4.xy;"
        );
        assert_eq!(
            convert_vector_statement("bvec3 m = v4;", &widths, &HashMap::new()),
            "bvec3 m = v4.xyz;"
        );
        assert_eq!(
            convert_vector_statement("uint3 m = 1;", &HashMap::new(), &HashMap::new()),
            "uint3 m = uvec3(1);"
        );
        // (14) Texture samples truncate to vec2/vec3 targets; call
        // interiors (the sampler/uv operands) stay verbatim.
        let widths: HashMap<String, usize> = [("c".to_string(), 3usize)].into_iter().collect();
        assert_eq!(
            convert_vector_statement("vec3 c = texture(s, uv);", &widths, &HashMap::new()),
            "vec3 c = texture(s, uv).xyz;"
        );
        assert_eq!(
            convert_vector_statement("vec2 c = texture(s, uv);", &widths, &HashMap::new()),
            "vec2 c = texture(s, uv).xy;"
        );
        assert_eq!(
            convert_vector_statement("c = texture(s, uv);", &widths, &HashMap::new()),
            "c = texture(s, uv).xyz;"
        );
        assert_eq!(
            convert_vector_statement("c.xy = texture(s, uv);", &widths, &HashMap::new()),
            "c.xy = texture(s, uv).xy;"
        );
        assert_eq!(
            convert_vector_statement("vec4 c = texture(s, uv);", &widths, &HashMap::new()),
            "vec4 c = texture(s, uv);"
        );
        assert_eq!(
            convert_vector_statement("vec3 c = texture(s, uv) * 2.0;", &widths, &HashMap::new()),
            "vec3 c = texture(s, uv).xyz * 2.0;"
        );
        assert_eq!(
            convert_vector_statement("vec3 c = texture(tex, uv).xyzw;", &widths, &HashMap::new()),
            "vec3 c = texture(tex, uv).xyz;"
        );
    }

    #[test]
    fn round19_nonconstant_custom_struct_types() {
        // (13) A struct/custom-typed variable makes a const initializer
        // non-constant (it becomes a plain declaration).
        let out = fixup_hlsl_source(
            "struct S { float x; };\nfloat f(S s) { const float k = s.x; return k; }\n",
        );
        assert!(out.contains("float k = s.x;"), "{out}");
        assert!(!out.contains("const float k"), "{out}");
        let out = fixup_hlsl_source("float f(S s) { const float k = s.x; return k; }\n");
        assert!(out.contains("float k = s.x;"), "{out}");
        // A genuinely constant initializer stays const.
        let out = fixup_hlsl_source("const float k = 1.0;\nfloat f() { return k; }\n");
        assert!(
            !out.contains("float k = 1.0;") || out.contains("const float k"),
            "{out}"
        );
    }

    #[test]
    fn round18_int_vector_decl_varying_spellings_and_struct_main() {
        // (18) int2/3/4 declarations truncate wider operands and
        // scalar-init through ivecN.
        let widths: HashMap<String, usize> = [("v4".to_string(), 4usize)].into_iter().collect();
        assert_eq!(
            convert_vector_statement("int3 v = v4;", &widths, &HashMap::new()),
            "int3 v = v4.xyz;"
        );
        assert_eq!(
            convert_vector_statement("int2 v = 1;", &HashMap::new(), &HashMap::new()),
            "int2 v = ivec2(1);"
        );
        // (19) float4 vertex vs float2 fragment varying localizes
        // with the wider vertex type.
        let vert = "varying float4 v_X;\n";
        let frag = "varying float2 v_X;\nvoid main() { v_X = v_X; }\n";
        let out = localize_fragment_varyings(vert, frag);
        assert!(out.contains("float4 v_X;"), "{out}");
        assert!(out.contains("tp_local_v_X = v_X.xy;"), "{out}");
        // (20) Negated parenthesised for-loop bound converts inside
        // the negation.
        assert_eq!(
            for_loop_int_bounds("for (int i = 0; !(i >= limit); i++) {"),
            "for (int i = 0; !(i >= int(limit)); i++) {"
        );
        // (21) A struct field named main is not renamed (its .main
        // accesses already were preserved); a local main still is.
        let body = "struct S { float main; };\nvoid main() { vec2 main = uv; float s = obj.main + main.x; }\n";
        let out = fixup_hlsl_source(body);
        assert!(out.contains("float main;"), "{out}");
        assert!(out.contains("obj.main"), "{out}");
        assert!(out.contains("tp_main_var"), "{out}");
    }

    #[test]
    fn float_loop_bounds_are_cast_to_int() {
        assert_eq!(
            for_loop_int_bounds("\t\tfor (int i = -iterations; i <= iterations; i++){"),
            "\t\tfor (int i = int(-iterations); i <= int(iterations); i++){"
        );
        assert_eq!(
            for_loop_int_bounds("for (int i = 0; i < 8; i++) {"),
            "for (int i = 0; i < 8; i++) {"
        );
    }

    #[test]
    fn for_loop_bound_stops_at_logical_operators() {
        assert_eq!(
            for_loop_int_bounds("for (int i = 0; i <= radius && flag; i++) {"),
            "for (int i = 0; i <= int(radius) && flag; i++) {"
        );
        assert_eq!(
            for_loop_int_bounds("for (int i = -r; i < limit || done; i++) {"),
            "for (int i = int(-r); i < int(limit) || done; i++) {"
        );
    }

    #[test]
    fn const_depending_on_a_macro_converted_const_becomes_a_macro() {
        let out = fixup_hlsl_source(
            "uniform float u_strength;\nconst float k = -u_strength * 0.1;\nconst float inv = 1.0 / k;\n",
        );
        assert!(out.contains("#define k (-u_strength * 0.1)"), "{out}");
        assert!(out.contains("#define inv (1.0 / k)"), "{out}");
        assert!(!out.contains("const float inv"), "{out}");
    }

    #[test]
    fn matrices_have_no_vector_width() {
        assert_eq!(type_width("mat4"), 0);
        assert_eq!(type_width("mat2"), 0);
        assert_eq!(type_width("vec4"), 4);
        assert_eq!(type_width("ivec3"), 3);
    }

    #[test]
    fn compound_assignment_wraps_only_the_comparison_subexpression() {
        let out = fixup_hlsl_source(
            "v *= x > 0.0 ? vec2(1.0) : vec2(0.0);\nw *= (a < b) * vec2(2.0);\nbar *= x > 0.0 && x < 1.0;\n",
        );
        // A ternary condition must stay bool: `float(x > 0.0) ? ...` would be invalid.
        assert!(
            out.contains("v *= x > 0.0 ? vec2(1.0) : vec2(0.0);"),
            "{out}"
        );
        assert!(out.contains("w *= float(a < b) * vec2(2.0);"), "{out}");
        assert!(out.contains("bar *= float(x > 0.0 && x < 1.0);"), "{out}");
    }

    #[test]
    fn negation_after_equality_is_a_condition_not_a_value() {
        let out = fixup_hlsl_source("x = a == !h;\ny = b != !h;\n");
        // `a`/`b` are not known bools, so the negation is a float value.
        assert!(out.contains("a == float(!bool(h))"), "{out}");
        assert!(out.contains("b != float(!bool(h))"), "{out}");
        // Against a known-bool LHS it stays a bool condition operand.
        let out = fixup_hlsl_source("bool flag;\nx = flag == !h;\n");
        assert!(out.contains("flag == !bool(h)"), "{out}");
    }

    #[test]
    fn ternary_after_index_open_bracket_gets_a_bool() {
        let bools: HashSet<String> = HashSet::new();
        assert_eq!(
            ternary_condition_bool("x = arr[flag ? 0 : 1];", &bools),
            "x = arr[bool(flag) ? 0 : 1];"
        );
    }

    #[test]
    fn localized_globals_come_after_version_and_alias_defines() {
        let frag = "#version 330\n#define float2 vec2\nvarying float2 v_TexCoord;\nvoid main() {\n\tv_TexCoord.y = 1.0;\n}\n";
        let out = localize_fragment_varyings("", frag);
        let version_at = out.find("#version 330").expect("version");
        let define_at = out.find("#define float2 vec2").expect("alias define");
        let global_at = out.find("float2 tp_local_v_TexCoord;").expect("global");
        assert!(version_at < define_at && define_at < global_at, "{out}");
        assert!(out.starts_with("#version 330\n"), "{out}");
    }

    #[test]
    fn lerp_calls_generate_mix_overloads() {
        let out = lax_builtin_overloads("x = lerp(a, b, t);");
        assert!(
            out.contains("vec3 tp_mix(vec4 a0, vec3 a1, float a2)"),
            "{out}"
        );
        assert!(out.contains("#define mix tp_mix"), "{out}");
        assert!(out.contains("#define lerp tp_mix"), "{out}");
    }

    #[test]
    fn user_function_named_like_a_preamble_macro_gets_an_undef() {
        let out = fixup_hlsl_source("float log10(float x) { return log(x) / 2.3; }\n");
        assert!(out.starts_with("#undef log10\n"), "{out}");
    }

    #[test]
    fn local_variable_named_main_is_renamed_but_entry_point_is_not() {
        let out = fixup_hlsl_source(
            "void main() {\n\tvec2 main = uv - pos;\n\tfloat d = length(main);\n}\n",
        );
        assert!(out.contains("void main()"), "{out}");
        assert!(out.contains("vec2 tp_main_var = uv - pos;"), "{out}");
        assert!(out.contains("length(tp_main_var)"), "{out}");
    }

    #[test]
    fn numeric_define_loses_its_trailing_semicolon() {
        let out = fixup_hlsl_source("#define mask 1.0; // full\n#define DO x = 1;\n");
        assert!(out.contains("#define mask 1.0 // full"), "{out}");
        assert!(out.contains("#define DO x = 1;"), "{out}");
    }

    #[test]
    fn unsized_array_alias_becomes_a_define() {
        let out = fixup_hlsl_source("\tfloat spectrum[] = g_AudioSpectrum16Left;\n");
        assert!(
            out.contains("#define spectrum g_AudioSpectrum16Left"),
            "{out}"
        );
    }

    #[test]
    fn non_constant_global_const_becomes_a_macro_and_local_const_is_stripped() {
        let out = fixup_hlsl_source(
            "uniform float u_strength;\nconst float k = -u_strength * 0.1;\nconst vec3 n = normalize(vec3(1.0));\nconst float pi = 3.14;\nconst vec2 v = vec2(1.0, 2.0);\nvoid main() {\n\tconst float z = u_strength;\n}\n",
        );
        assert!(out.contains("#define k (-u_strength * 0.1)"), "{out}");
        assert!(out.contains("#define n (normalize(vec3(1.0)))"), "{out}");
        assert!(out.contains("const float pi = 3.14;"), "{out}");
        assert!(out.contains("const vec2 v = vec2(1.0, 2.0);"), "{out}");
        assert!(out.contains("\tfloat z = u_strength;"), "{out}");
    }

    #[test]
    fn stray_endif_is_dropped_but_balanced_ones_stay() {
        let out = fixup_hlsl_source("#if A\nx;\n#endif\n#endif\n#else\ny;\n");
        assert_eq!(out, "#if A\nx;\n#endif\ny;\n");
    }

    #[test]
    fn comparison_results_are_converted_before_arithmetic() {
        let out = fixup_hlsl_source("\tdepth *= (depth < limit) * 6.0;\n\tx = 2.0 * (a >= b);\n");
        assert!(
            out.contains("depth *= float(depth < limit) * 6.0;"),
            "{out}"
        );
        assert!(out.contains("x = 2.0 * float(a >= b);"), "{out}");
        let call = fixup_hlsl_source("\tx = foo(a < b) * 2.0;\n");
        assert!(call.contains("foo(a < b) * 2.0"), "{call}");
    }

    #[test]
    fn unused_blend_helpers_are_pruned_and_used_ones_kept_transitively() {
        let src = "float BlendNormalf(float b, float l) { return l; }\n\
                   float BlendAddf(float b, float l) { return min(b + l, 1.0); }\n\
                   float BlendOverlayf(float b, float l) { return l; }\n\
                   float BlendHardLightf(float b, float l) { return BlendOverlayf(l, b); }\n\
                   float BlendUnusedf(float b, float l) { return b; }\n\
                   void main() { x = BlendHardLightf(a, b); }\n";
        let out = fixup_hlsl_source(src);
        assert!(out.contains("BlendHardLightf(float"), "{out}");
        assert!(out.contains("BlendOverlayf(float"), "{out}");
        assert!(!out.contains("BlendAddf"), "{out}");
        assert!(!out.contains("BlendUnusedf"), "{out}");
    }

    #[test]
    fn bool_and_comparison_operands_of_compound_assignments_become_floats() {
        let out = fixup_hlsl_source(
            "bool left = y < 0.5;\nbar *= left; bar2 *= other;\nbar *= x > 0.0 && x < 1.0;\n",
        );
        assert!(out.contains("bar *= float(left); bar2 *= other;"), "{out}");
        assert!(out.contains("bar *= float(x > 0.0 && x < 1.0);"), "{out}");
    }

    #[test]
    fn vector_declarations_get_constructors_and_truncation() {
        let out = fixup_hlsl_source(
            "varying vec4 v_P;\nvec2 radial = 0.0, center = c;\nvec2 da = v_P * s * 0.001;\nvec2 k = foo(v_P);\n",
        );
        assert!(
            out.contains("vec2 radial = vec2(0.0), center = c;"),
            "{out}"
        );
        assert!(out.contains("vec2 da = v_P.xy * s * 0.001;"), "{out}");
        assert!(out.contains("vec2 k = foo(v_P);"), "{out}");
    }

    #[test]
    fn sampled_scalars_and_step_ints_follow_hlsl_typing() {
        let out = fixup_hlsl_source(
            "float v = texSample2D(g_Texture1, uv);\nfloat w = texSample2D(t, uv).r;\nint bar = step(a, b);\nint i = 3;\n",
        );
        assert!(
            out.contains("float v = texSample2D(g_Texture1, uv).x;"),
            "{out}"
        );
        assert!(out.contains("float w = texSample2D(t, uv).r;"), "{out}");
        assert!(out.contains("float bar = step(a, b);"), "{out}");
        assert!(out.contains("int i = 3;"), "{out}");
    }

    #[test]
    fn negation_of_a_float_is_a_bool_in_conditions_and_a_float_in_values() {
        let out =
            fixup_hlsl_source("if (!h) {}\nv = vec2(h, !h);\nx = c ? !h : h;\nbool b = !h;\n");
        assert!(out.contains("if (!bool(h)) {}"), "{out}");
        assert!(out.contains("vec2(h, float(!bool(h)))"), "{out}");
        assert!(out.contains("bool(c) ? float(!bool(h)) : h"), "{out}");
        assert!(out.contains("bool b = !bool(h);"), "{out}");
    }

    #[test]
    fn written_fragment_varying_gets_a_local_copy() {
        let out = localize_fragment_varyings(
            "",
            "varying vec2 v_TexCoord;\nvoid main() {\n\tv_TexCoord.y = 1.0 - v_TexCoord.y;\n}\n",
        );
        assert!(out.contains("varying vec2 v_TexCoord;"), "{out}");
        assert!(out.contains("vec2 tp_local_v_TexCoord;"), "{out}");
        assert!(out.contains("{tp_local_v_TexCoord = v_TexCoord; "), "{out}");
        assert!(
            out.contains("tp_local_v_TexCoord.y = 1.0 - tp_local_v_TexCoord.y;"),
            "{out}"
        );
        let untouched = "varying vec2 v_A;\nvoid main() { x = v_A; }\n";
        assert_eq!(localize_fragment_varyings("", untouched), untouched);
    }

    #[test]
    fn fragment_varying_narrower_than_the_vertex_one_takes_the_vertex_type() {
        let vert = "varying vec4 v_TexCoord;\nvoid main() { v_TexCoord.xy = a; }\n";
        let frag = "varying vec2 v_TexCoord;\nvoid main() { x = tex(v_TexCoord); }\n";
        let out = localize_fragment_varyings(vert, frag);
        assert!(out.contains("varying vec4 v_TexCoord;"), "{out}");
        assert!(out.contains("vec2 tp_local_v_TexCoord;"), "{out}");
        assert!(
            out.contains("tp_local_v_TexCoord = v_TexCoord.xy;"),
            "{out}"
        );
        assert!(out.contains("tex(tp_local_v_TexCoord)"), "{out}");
    }

    #[test]
    fn double_negation_keeps_its_polarity() {
        let out = fixup_hlsl_source("if (!!h) {}\nv = vec2(h, !!h);\nx = a != b;\n");
        assert!(out.contains("if (bool(h)) {}"), "{out}");
        assert!(out.contains("vec2(h, float(bool(h)))"), "{out}");
        assert!(out.contains("a != b"), "{out}");
    }

    #[test]
    fn comparison_results_convert_for_all_arithmetic_operators() {
        let out =
            fixup_hlsl_source("x = (a < b) + 1.0;\ny = 2.0 - (c >= d);\nz = (e == f) / 2.0;\n");
        assert!(out.contains("float(a < b) + 1.0"), "{out}");
        assert!(out.contains("2.0 - float(c >= d)"), "{out}");
        assert!(out.contains("float(e == f) / 2.0"), "{out}");
    }

    #[test]
    fn integer_vector_widths_are_recorded_and_truncated() {
        let out =
            fixup_hlsl_source("varying ivec4 v_P;\nivec2 k = v_P;\nivec2 m = 0;\nvec2 f = v_P;\n");
        assert!(out.contains("ivec2 k = v_P.xy;"), "{out}");
        assert!(out.contains("ivec2 m = ivec2(0);"), "{out}");
        assert!(out.contains("vec2 f = v_P.xy;"), "{out}");
    }

    #[test]
    fn localized_varying_globals_precede_helper_functions() {
        let frag = "varying vec2 v_TexCoord;\nfloat shade() { return tp_local_v_TexCoord.x; }\nvoid main() {\n\tv_TexCoord.y = 1.0;\n}\n";
        // The helper above only compiles if the global is declared before it; the local
        // rename inside `shade` is produced by referencing the pre-renamed name here.
        let out = localize_fragment_varyings("", frag);
        let global_at = out.find("vec2 tp_local_v_TexCoord;").expect("global");
        let helper_at = out.find("float shade()").expect("helper");
        assert!(global_at < helper_at, "{out}");
    }

    #[test]
    fn negation_is_target_typed_for_decls_assignments_and_returns() {
        let out = fixup_hlsl_source(
            "const bool b = !h;\nbool flag;\nflag = !h;\nfloat xf = !h;\nfloat ff(float h) { return !h; }\nbool gf(float h) { return !h; }\n",
        );
        // `h` is a parameter: the global const initializer is not a
        // constant expression, so it converts (to a macro at global scope,
        // the existing global-const conversion) instead of staying `const`.
        assert!(out.contains("#define b (!h)"), "{out}");
        assert!(out.contains("flag = !bool(h);"), "{out}");
        assert!(out.contains("float xf = float(!bool(h));"), "{out}");
        assert!(out.contains("return float(!bool(h));"), "{out}");
        assert!(out.contains("return !bool(h);"), "{out}");
    }

    #[test]
    fn negation_stays_bool_in_index_and_nested_condition_contexts() {
        let out = fixup_hlsl_source("x = arr[!i];\nif((!h)) {}\nx = (!h) ? a : b;\n");
        // GLSL indices are int, so the index negation converts to int
        // (conditions still stay in bool form).
        assert!(out.contains("arr[int(!bool(i))]"), "{out}");
        assert!(out.contains("if((!bool(h))) {}"), "{out}");
        assert!(out.contains("x = (!bool(h)) ? a : b;"), "{out}");
    }

    #[test]
    fn ternary_conditions_cover_paren_member_and_index_forms() {
        let bools: HashSet<String> = HashSet::new();
        assert_eq!(
            ternary_condition_bool("x = (flag) ? a : b;", &bools),
            "x = (bool(flag)) ? a : b;"
        );
        assert_eq!(
            ternary_condition_bool("x = v.x ? a : b;", &bools),
            "x = bool(v.x) ? a : b;"
        );
        assert_eq!(
            ternary_condition_bool("x = arr[i] ? a : b;", &bools),
            "x = bool(arr[i]) ? a : b;"
        );
        // A call result is the condition, not its argument: a bare call
        // condition wraps whole in `bool(...)` (valid for float/int/bool
        // returns), never its argument.
        assert_eq!(
            ternary_condition_bool("x = f(flag) ? a : b;", &bools),
            "x = bool(f(flag)) ? a : b;"
        );
        let bools: HashSet<String> = ["flag".to_string()].into_iter().collect();
        assert_eq!(
            ternary_condition_bool("x = (flag) ? a : b;", &bools),
            "x = (flag) ? a : b;"
        );
    }

    #[test]
    fn compound_ternary_wraps_mismatched_bool_branches_individually() {
        let out = fixup_hlsl_source(
            "bool flag;\nv *= c ? a < b : 0.0;\nw *= c ? !(a < b) : !(d < e);\nu *= c ? flag : 1.0;\nz *= float(c ? a < b : 0.0);\n",
        );
        assert!(out.contains("v *= bool(c) ? float(a < b) : 0.0;"), "{out}");
        assert!(
            out.contains("w *= float(bool(c) ? !(a < b) : !(d < e));"),
            "{out}"
        );
        assert!(out.contains("u *= bool(c) ? float(flag) : 1.0;"), "{out}");
        assert!(out.contains("z *= bool(c) ? float(a < b) : 0.0;"), "{out}");
    }

    #[test]
    fn scalar_decls_and_inline_statements_truncate() {
        let out = fixup_hlsl_source(
            "varying vec4 color;\nfloat x = color;\nfloat y = color.xy;\nfloat z = color.zw;\nvoid main() { float q = color; bar *= a > 0.0 && b < 1.0; }\n",
        );
        assert!(out.contains("float x = color.x;"), "{out}");
        assert!(out.contains("float y = color.x;"), "{out}");
        assert!(out.contains("float z = color.z;"), "{out}");
        assert!(out.contains("{ float q = color.x;"), "{out}");
        assert!(out.contains("bar *= float(a > 0.0 && b < 1.0);"), "{out}");
    }

    #[test]
    fn shifts_are_not_comparisons_and_modulo_converts() {
        let out = fixup_hlsl_source("x = (a << b) * 2.0;\ny = (a < b) % 2.0;\n");
        assert!(out.contains("x = (a << b) * 2.0;"), "{out}");
        // A comparison group next to `%` rewrites to `mod()` with typed
        // operands (`int(a < b) % 2.0` would still be invalid GLSL).
        assert!(out.contains("y = mod(float(a < b), float(2.0));"), "{out}");
    }

    #[test]
    fn loop_bounds_convert_inside_preserved_parens() {
        assert_eq!(
            for_loop_int_bounds("for (int i = 0; i < 8 && (i >= min || flag); i++) {"),
            "for (int i = 0; i < 8 && (i >= int(min) || flag); i++) {"
        );
    }

    #[test]
    fn lax_overloads_cover_mixed_widths_and_only_called_functions() {
        let out = lax_builtin_overloads("x = mix(a, b, t);");
        assert!(
            out.contains("vec3 tp_mix(vec4 a0, vec3 a1, float a2)"),
            "{out}"
        );
        assert!(out.contains("#define mix tp_mix"), "{out}");
        assert!(!out.contains("tp_step"), "{out}");
        let step = lax_builtin_overloads("v = step(a, 1);");
        assert!(step.contains("vec2 tp_step(vec2 a0, int a1)"), "{step}");
        assert!(step.contains("float tp_step(int a0, float a1)"), "{step}");
    }

    #[test]
    fn round8_const_plain_bool_negation_and_midline_conversions() {
        // Const declarators end at the first semicolon; following statements survive.
        let out =
            fixup_hlsl_source("uniform float u_x;\nconst float a = u_x; float b = a + 1.0;\n");
        assert!(out.contains("#define a (u_x)"), "{out}");
        assert!(out.contains("float b = a + 1.0;"), "{out}");
        assert!(!out.contains("(u_x); float b = a + 1.0)"), "{out}");
        // Plain assignments/declarations and compound `/=` / parenthesised
        // RHS get the HLSL bool->float conversion; a bool target keeps bool.
        let out = fixup_hlsl_source(
            "bool flag;\nfloat x = flag * 2.0;\ny = (flag && ok) * 2.0;\nbar /= flag;\nbaz *= (flag);\nbool b = flag && ok;\n",
        );
        assert!(out.contains("float x = float(flag) * 2.0;"), "{out}");
        assert!(out.contains("y = float(flag && ok) * 2.0;"), "{out}");
        assert!(out.contains("bar /= float(flag);"), "{out}");
        assert!(out.contains("baz *= (float(flag));"), "{out}");
        assert!(out.contains("bool b = flag && ok;"), "{out}");
        // Parenthesised negation operands convert target-typed.
        let out = fixup_hlsl_source(
            "bool flag;\nfloat x = !(a < b);\nbool b = !(flag);\nif (!(a < b)) {}\n",
        );
        assert!(out.contains("float x = float(!(a < b));"), "{out}");
        assert!(out.contains("bool b = !(flag);"), "{out}");
        assert!(out.contains("if (!(a < b)) {}"), "{out}");
        // For-loop bounds: mid-line anchoring and `==` bounds.
        assert_eq!(
            for_loop_int_bounds("if (c) for (int i = 0; i == r; i++) {"),
            "if (c) for (int i = 0; i == int(r); i++) {"
        );
        // Sampled scalars on multi-statement lines take `.x` at their own
        // call end, not the last `)` on the line.
        let out = fixup_hlsl_source("float x = texture(t, uv); y = f(z);\n");
        assert!(out.contains("float x = texture(t, uv).x;"), "{out}");
        assert!(out.contains("y = f(z);"), "{out}");
        // Mid-line vector declarations are recorded.
        let widths = vector_widths("void m() { vec3 a; x = 1.0; vec2 b, c; }\n");
        assert_eq!(widths.get("a"), Some(&3), "{widths:?}");
        assert_eq!(widths.get("b"), Some(&2), "{widths:?}");
        assert_eq!(widths.get("c"), Some(&2), "{widths:?}");
    }

    #[test]
    fn round10_alias_main_int_targets_and_braceless_conversions() {
        // Unsized-array alias: trailing text after the first `;` survives.
        let out = fixup_hlsl_source("\tfloat spectrum[] = g_S; float y = 1.0;\n");
        assert!(out.contains("#define spectrum g_S"), "{out}");
        assert!(out.contains("float y = 1.0;"), "{out}");
        // Compact one-liner: locals named `main` rename, the signature stays.
        let out = fixup_hlsl_source("void main() { vec2 main = uv; float d = length(main); }\n");
        assert!(out.contains("void main()"), "{out}");
        assert!(out.contains("vec2 tp_main_var = uv;"), "{out}");
        assert!(out.contains("length(tp_main_var)"), "{out}");
        // Target-typed bool conversion: int/uint targets take int()/uint().
        let out = fixup_hlsl_source("bool flag;\nint x = flag * 2;\nuint y = flag + 1;\n");
        assert!(out.contains("int x = int(flag) * 2;"), "{out}");
        assert!(out.contains("uint y = uint(flag) + 1;"), "{out}");
        // Grouped continuators and last parameters carry their declared type.
        let out = fixup_hlsl_source("bool flag;\nint a, b;\nb = flag * 2;\n");
        assert!(out.contains("b = int(flag) * 2;"), "{out}");
        let out = fixup_hlsl_source("bool flag;\nvoid g(uint q) { q = flag * 2; }\n");
        assert!(out.contains("q = uint(flag) * 2;"), "{out}");
        // Negation typing follows int targets (declared and assigned).
        let out = fixup_hlsl_source("int x = !h;\nint y;\ny = !h;\nuint z = !h;\n");
        assert!(out.contains("int x = int(!bool(h));"), "{out}");
        assert!(out.contains("y = int(!bool(h));"), "{out}");
        assert!(out.contains("uint z = uint(!bool(h));"), "{out}");
        // `&&`/`||`-only groups are bool-producing in arithmetic.
        let out = fixup_hlsl_source("x = (a && b) * 2.0;\n");
        assert!(out.contains("x = float(a && b) * 2.0;"), "{out}");
        // Mid-line const after a brace-less substatement prefix.
        let out =
            fixup_hlsl_source("uniform float u;\nvoid main() { if (c) const float k = u; }\n");
        assert!(out.contains("if (c)"), "{out}");
        assert!(out.contains("float k = u;"), "{out}");
        // Sampled `.x` for a brace-less substatement assignment.
        let out = fixup_hlsl_source(
            "varying vec4 color;\nfloat v;\nvoid main() { if (c) v = texture(t, uv); }\n",
        );
        assert!(out.contains("v = texture(t, uv).x;"), "{out}");
    }

    #[test]
    fn round11_alias_midline_braceless_decl_types_and_member_main() {
        // Alias after a `{` boundary, with trailing statements preserved.
        let out = fixup_hlsl_source("void main() { float spectrum[] = g_S; float y = 1.0; }\n");
        assert!(out.contains("#define spectrum g_S"), "{out}");
        assert!(out.contains("float y = 1.0;"), "{out}");
        // Two aliases on one line both convert.
        let out = fixup_hlsl_source("float a[] = g_A; float b[] = g_B;\n");
        assert!(out.contains("#define a g_A"), "{out}");
        assert!(out.contains("#define b g_B"), "{out}");
        // Brace-less alias: the header keeps its own (empty) body.
        let out = fixup_hlsl_source("void m() { if (c) float s[] = g_S; y = 1.0; }\n");
        assert!(out.contains("if (c) {}"), "{out}");
        assert!(out.contains("#define s g_S"), "{out}");
        assert!(out.contains("y = 1.0;"), "{out}");
        // Grouped continuators split across lines + brace-less decls carry
        // their declared int type into bool/negation target typing.
        let out = fixup_hlsl_source("bool flag;\nint a,\n b;\nb = flag * 2;\n");
        assert!(out.contains("b = int(flag) * 2;"), "{out}");
        let out = fixup_hlsl_source("bool flag;\nvoid m() { if (c) int q = flag * 2; }\n");
        assert!(out.contains("int q = int(flag) * 2;"), "{out}");
        let out = fixup_hlsl_source("void m() { if (c) int q = !h; }\n");
        assert!(out.contains("int q = int(!bool(h));"), "{out}");
        let out = fixup_hlsl_source("void m() { else_dummy = 0; }\nint r = !h;\n");
        assert!(out.contains("int r = int(!bool(h));"), "{out}");
        // Double-parenthesised &&-only group is bool-producing.
        let out = fixup_hlsl_source("x = ((a && b)) * 2.0;\n");
        assert!(
            out.contains("float((a && b))") || out.contains("float(a && b)"),
            "{out}"
        );
        // Brace-less const after `else` / `for (…)` headers.
        let out = fixup_hlsl_source(
            "uniform float u;\nvoid main() { if (c) x = 1.0; else const float k = u; }\n",
        );
        assert!(out.contains("float k = u;"), "{out}");
        let out = fixup_hlsl_source(
            "uniform float u;\nvoid main() { for (i = 0; i < 3; i++) const float k = u; }\n",
        );
        assert!(out.contains("float k = u;"), "{out}");
        // Sampled `.x` after `else` too.
        let out = fixup_hlsl_source(
            "float v;\nvoid main() { if (c) x = 1.0; else v = texture(t, uv); }\n",
        );
        assert!(out.contains("v = texture(t, uv).x;"), "{out}");
        // Member named `main` is not the renamed local.
        let out = fixup_hlsl_source(
            "void main() { vec2 main = uv; float d = obj.main + length(main); }\n",
        );
        assert!(out.contains("obj.main"), "{out}");
        assert!(out.contains("length(tp_main_var)"), "{out}");
        assert!(out.contains("void main()"), "{out}");
    }

    #[test]
    fn round12_grouped_bools_zero_bool_and_int_targets() {
        // Grouped bool continuators are known bools (whole-body scan).
        let out = fixup_hlsl_source("bool a, b;\nfloat x = b * 2.0;\n");
        assert!(out.contains("float(b)"), "{out}");
        let out = fixup_hlsl_source("bool a,\n b;\nfloat x = b * 2.0;\n");
        assert!(out.contains("float(b)"), "{out}");
        // Zero declared bool variables: comparison rvalues still convert,
        // in the target family.
        let out = fixup_hlsl_source("float x = a > b;\n");
        assert!(out.contains("float x = float(a > b);"), "{out}");
        let out = fixup_hlsl_source("int x = a > b;\n");
        assert!(out.contains("int x = int(a > b);"), "{out}");
        let out = fixup_hlsl_source("uint x = a > b;\n");
        assert!(out.contains("uint x = uint(a > b);"), "{out}");
        // Brace-less return negation is return-typed.
        let out = fixup_hlsl_source("float f() { if (c) return !h; }\n");
        assert!(out.contains("return float(!bool(h))"), "{out}");
        let out = fixup_hlsl_source("float f() { else return !h; }\n");
        assert!(out.contains("return float(!bool(h))"), "{out}");
    }

    #[test]
    fn round12_const_rescan_vector_prefixes_and_whole_body_scans() {
        // Multiple consts on one line: the trailing const rescans and
        // converts (global -> #define, in place).
        let out =
            fixup_hlsl_source("uniform float u;\nconst float a = u;\nconst float b = u * 2.0;\n");
        assert!(out.contains("#define a (u)"), "{out}");
        assert!(out.contains("#define b (u * 2.0)"), "{out}");
        let out =
            fixup_hlsl_source("uniform float u;\nconst float a = u; const float b = u * 2.0;\n");
        assert!(out.contains("#define a (u)"), "{out}");
        assert!(out.contains("#define b (u * 2.0)"), "{out}");
        // Local multi-const line stays local (depth from the opening brace
        // on the same line carries to the trailing const).
        let out = fixup_hlsl_source(
            "uniform float u;\nvoid main() { const float a = u; const float b = u * 2.0; }\n",
        );
        assert!(out.contains("float a = u;"), "{out}");
        assert!(out.contains("float b = u * 2.0;"), "{out}");
        assert!(!out.contains("#define b"), "{out}");
        // Generic vector-statement conversions after `)`/`else` prefixes.
        let out = fixup_hlsl_source("vec4 w;\nvoid main() { if (c) vec2 d = w; }\n");
        assert!(
            out.contains("vec2 d = w.xy;") || out.contains("vec2 d = w.x"),
            "{out}"
        );
        let out = fixup_hlsl_source("vec4 w;\nvec2 d;\nvoid main() { if (c) d = w; }\n");
        assert!(out.contains("d = w.xy;"), "{out}");
        // vector_widths whole-body: a declarator split across lines records.
        let widths = vector_widths("vec2 a,\n b;\n");
        assert_eq!(widths.get("a"), Some(&2));
        assert_eq!(widths.get("b"), Some(&2));
        // uniform_names sees a second declaration on the same line.
        let names = uniform_names("uniform float a; uniform float b;\n");
        assert!(names.contains("a") && names.contains("b"), "{names:?}");
        // ...so a const depending on the second uniform is non-constant and
        // becomes a macro rather than staying a broken const.
        let out = fixup_hlsl_source("uniform float a; uniform float b;\nconst float k = b;\n");
        assert!(out.contains("#define k (b)"), "{out}");
    }

    #[test]
    fn round14_alias_const_rescan_bool_returns_brackets_and_for_init() {
        // Alias pass emits `#define` on its own line: a const later on the
        // same source line must still rescan and convert per segment.
        let out =
            fixup_hlsl_source("uniform float u;\nfloat al[] = g_Arr; const float k = u * 2.0;\n");
        assert!(out.contains("#define al g_Arr"), "{out}");
        assert!(out.contains("#define k (u * 2.0)"), "{out}");
        // Bool-family grouped parameters are known bools: the bvec3
        // continuator converts like a bool continuator.
        let out = fixup_hlsl_source("float f(bvec3 m, flag) { return flag * 2.0; }\n");
        assert!(out.contains("float(flag)"), "{out}");
        let out =
            fixup_hlsl_source("float f(bvec3 m, flag) { return m.x; }\nfloat x = flag * 2.0;\n");
        assert!(out.contains("float x = float(flag) * 2.0;"), "{out}");
        // Bare-bool conversion in returns, typed by the enclosing function.
        let out = fixup_hlsl_source("bool flag;\nfloat f() { return flag * 2.0; }\n");
        assert!(out.contains("return float(flag) * 2.0;"), "{out}");
        let out = fixup_hlsl_source("bool flag;\nfloat arr[4];\nint g() { return arr[flag]; }\n");
        assert!(out.contains("return arr[int(flag)];"), "{out}");
        // Bool-producing bracket indices convert to int.
        let out = fixup_hlsl_source("float arr[4];\nint x = arr[a && b];\nint y = arr[x > y];\n");
        assert!(out.contains("arr[int(a && b)]"), "{out}");
        assert!(out.contains("arr[int(x > y)]"), "{out}");
        // Grouped for-init: every declarator wraps.
        let out = fixup_hlsl_source("for (int i = lo, j = hi; i < n; i++) {}\n");
        assert!(out.contains("int i = int(lo), j = int(hi)"), "{out}");
        // Exponent-sign LHS of a modulo survives whole in the group rewrite.
        let out = comparison_arithmetic("1e-3 % (a < b)");
        assert!(out.contains("mod(float(1e-3)"), "{out}");
        // Negations inside consumed call/index chains convert.
        let out = negate_non_bool(
            "float x = !f(!h);",
            &HashSet::new(),
            None,
            "float",
            &[],
            &HashMap::new(),
        );
        assert!(!out.contains("f(!h)"), "{out}");
        let out = negate_non_bool(
            "float x = !arr[!i];",
            &HashSet::new(),
            None,
            "float",
            &[],
            &HashMap::new(),
        );
        assert!(!out.contains("[!i]"), "{out}");
        // Non-constant scan sees grouped bvec/matrix declarators: a const
        // depending on a grouped matrix continuator converts to a macro.
        let out = fixup_hlsl_source("mat4 a, b;\nconst float k = b[0][0];\n");
        assert!(out.contains("#define k (b[0][0])"), "{out}");
    }

    #[test]
    fn round16_ternary_target_family_qualified_headers_and_paren_unwrap() {
        // Mismatched ternary branches convert in the target family, so
        // the branches unify (`uint(a < b)` beside `0u`, not `float(...)`).
        let out = fixup_hlsl_source("void f() { uint x; x = c ? a < b : 0u; }");
        assert!(out.contains("uint(a < b)"), "{out}");
        assert!(!out.contains("float(a < b) : 0u"), "{out}");
        let out = fixup_hlsl_source("void f() { int x; x = c ? a < b : 0; }");
        assert!(out.contains("int(a < b)"), "{out}");
        // `inline`/`extern` qualified headers track the return type.
        let out = fixup_hlsl_source("inline bool f() { return !(a < b); }");
        assert!(out.contains("return !(a < b);"), "{out}");
        let out = fixup_hlsl_source("inline float f() { return !h; }");
        assert!(out.contains("return float(!bool(h));"), "{out}");
        let out = fixup_hlsl_source("extern bool f() { return !h; }");
        assert!(out.contains("return !bool(h);"), "{out}");
        // Doubly-parenthesised comparisons convert in arithmetic
        // contexts the inner group alone cannot reach (call args,
        // expression statements), like the logical analogue.
        let out = fixup_hlsl_source("void f() { g(((a < b)) * 2.0); }");
        assert!(out.contains("float((a < b)) * 2.0"), "{out}");
        let out = fixup_hlsl_source("void f() { ((a < b)) * 2.0; }");
        assert!(out.contains("float((a < b)) * 2.0"), "{out}");
    }

    #[test]
    fn round20_comparison_guard_bool_index_grouped_varying_and_const_arrays() {
        // (20) Arithmetic neighbour outside a parenthesised comparison
        // must not rescue its operands into float().
        let out = fixup_hlsl_source("bool ready;\nbool flag;\nfloat x = (ready == flag) * 2.0;\n");
        assert!(out.contains("float(ready == flag) * 2.0"), "{out}");
        assert!(!out.contains("float(flag)"), "{out}");
        // (21) A bool index inside a wrapped bool chain converts too.
        let out = fixup_hlsl_source("bool flags[4];\nbool flag;\nfloat x = flags[flag] * 2.0;\n");
        assert!(out.contains("float(flags[int(flag)]) * 2.0"), "{out}");
        // (22) Grouped varying declarators localize per name.
        let out = localize_fragment_varyings(
            "varying vec4 v_A;\nvarying vec4 v_B;\n",
            "varying vec2 v_A, v_B;\nvoid main() { v_A = v_B; v_B = v_A; }\n",
        );
        assert!(out.contains("vec2 tp_local_v_A;"), "{out}");
        assert!(out.contains("vec2 tp_local_v_B;"), "{out}");
        assert!(out.contains("tp_local_v_A = v_A.xy;"), "{out}");
        assert!(out.contains("tp_local_v_B = v_B.xy;"), "{out}");
        // (26) Declaration-line test is word-boundary: the v_Tex write
        // must not rewrite v_TexCoord's declaration type.
        let out = localize_fragment_varyings(
            "varying vec4 v_TexCoord;\n",
            "varying vec2 v_Tex;\nvarying vec2 v_TexCoord;\nvoid main() { v_Tex = v_TexCoord; }\n",
        );
        assert!(out.contains("varying vec2 v_Tex;"), "{out}");
        assert!(out.contains("varying vec4 v_TexCoord;"), "{out}");
        assert!(
            out.contains("tp_local_v_TexCoord = v_TexCoord.xy;"),
            "{out}"
        );
        // (23) Array const declarators convert (brace-aware splitting)
        // by dropping `const`: a `#define w[3]` macro name would break
        // every `w[i]` use, so globals emit a plain declaration too.
        let out = fixup_hlsl_source("uniform float u_x;\nconst float w[3] = {u_x, 1.0, 2.0};\n");
        assert!(out.contains("float w[3] = {u_x, 1.0, 2.0};"), "{out}");
        assert!(!out.contains("#define w[3]"), "{out}");
        assert!(!out.contains("const float w[3]"), "{out}");
        let out = fixup_hlsl_source(
            "uniform float u_x;\nvoid main() { const float w[3] = {u_x, 1.0, 2.0}; }\n",
        );
        assert!(out.contains("float w[3] = {u_x, 1.0, 2.0};"), "{out}");
        assert!(!out.contains("const float w[3]"), "{out}");
    }

    #[test]
    fn round20_struct_main_scope_numeric_defines_and_loop_forms() {
        // (24) A local `main` after a same-line struct closes renames;
        // the struct field itself stays.
        let out = fixup_hlsl_source("struct S{float main;}; void main(){vec2 main=uv;}\n");
        assert!(out.contains("float main;"), "{out}");
        assert!(out.contains("vec2 tp_main_var = uv;"), "{out}");
        assert!(!out.contains("vec2 main ="), "{out}");
        // (25) Numeric defines with exponents / hex / u suffixes strip
        // the trailing semicolon instead of leaking it into the value.
        let out = fixup_hlsl_source("#define EPS 1e-4;\nfloat x = EPS;\n");
        assert!(out.contains("#define EPS 1e-4"), "{out}");
        assert!(!out.contains("1e-4;"), "{out}");
        let out = fixup_hlsl_source("#define MASK 0xFFu;\nuint x = MASK;\n");
        assert!(out.contains("#define MASK 0xFFu"), "{out}");
        assert!(!out.contains("0xFFu;"), "{out}");
        // (27) Predeclared and init-less int loop variables convert.
        let out = fixup_hlsl_source("int i;\nvoid main() { for (i = lo; i <= hi; i++) {} }\n");
        assert!(
            out.contains("for (i = int(lo); i <= int(hi); i++)"),
            "{out}"
        );
        let out = fixup_hlsl_source("void main() { for (int i; i <= hi; i++) {} }\n");
        assert!(out.contains("for (int i; i <= int(hi); i++)"), "{out}");
        assert_eq!(
            for_loop_int_bounds("int i; for (i = lo; i <= hi; i++) {}"),
            "int i; for (i = int(lo); i <= int(hi); i++) {}"
        );
        assert_eq!(
            for_loop_int_bounds("for (int i; i <= hi; i++) {}"),
            "for (int i; i <= int(hi); i++) {}"
        );
    }

    #[test]
    fn round27_brace_const_struct_fields_qualifiers_and_splats() {
        // (1) A brace initializer whose first element is constant must
        // not mark the array constant: `u_x` inside `{}` counts.
        let out = fixup_hlsl_source(
            "uniform float u_x;\nvoid main() { const float w[3] = {1.0, u_x, 2.0}; const float k = w[0]; }\n",
        );
        assert!(out.contains("float w[3] = {1.0, u_x, 2.0};"), "{out}");
        assert!(out.contains("float k = w[0];"), "{out}");
        assert!(!out.contains("const float k"), "{out}");
        // (2) Struct member targets type by field: bool field stays
        // bool (plain and comparison RHS), numeric fields convert by
        // their own family, unknown members are left alone.
        let out = fixup_hlsl_source(
            "struct S { bool valid; float amount; int n; };\nvoid main() { bool flag; S s; s.valid = flag; s.amount = flag; s.n = flag; s.valid = (a > b); s.amount = (a > b); }\n",
        );
        assert!(out.contains("s.valid = flag;"), "{out}");
        assert!(!out.contains("s.valid = float(flag)"), "{out}");
        assert!(out.contains("s.amount = float(flag);"), "{out}");
        assert!(out.contains("s.n = int(flag);"), "{out}");
        assert!(out.contains("s.valid = (a > b);"), "{out}");
        assert!(
            out.contains("s.amount = float((a > b));") || out.contains("s.amount = float(a > b);"),
            "{out}"
        );
        let out = fixup_hlsl_source("void main() { bool flag; U u; u.valid = flag; }\n");
        assert!(out.contains("u.valid = flag;"), "{out}");
        assert!(!out.contains("u.valid = float(flag)"), "{out}");
        // Swizzle targets on vector variables are not struct members:
        // they keep the base-family conversion.
        let out = fixup_hlsl_source("void main() { bool flag; vec4 v; v.x = flag; }\n");
        assert!(out.contains("v.x = float(flag);"), "{out}");
        // (4) `flat`/`static` grouped bools record every declarator.
        let out = fixup_hlsl_source("flat bool a, b;\nvoid main() { float x = a; float y = b; }\n");
        assert!(out.contains("float(a)"), "{out}");
        assert!(out.contains("float(b)"), "{out}");
        let out =
            fixup_hlsl_source("static bool c, d;\nvoid main() { float x = c; float y = d; }\n");
        assert!(out.contains("float(c)"), "{out}");
        assert!(out.contains("float(d)"), "{out}");
        // (5) `static` vector declarations record widths (grouped too).
        let widths = vector_widths("static vec3 v;\n");
        assert_eq!(widths.get("v"), Some(&3));
        let widths = vector_widths("static vec2 a, b;\n");
        assert_eq!(widths.get("a"), Some(&2));
        assert_eq!(widths.get("b"), Some(&2));
        // (6) `static int` continuators type by the declared family.
        let out = fixup_hlsl_source("bool flag;\nstatic int a, b;\nvoid main() { b = flag; }\n");
        assert!(out.contains("b = int(flag);"), "{out}");
        // (3) Every brace-initializer element truncates, not just the first.
        let out = fixup_hlsl_source("void main() { vec4 wide; vec2 d[2] = {wide, wide}; }\n");
        assert!(out.contains("{wide.xy, wide.xy}"), "{out}");
        // (7) Bare bool literals splat like other scalar sources.
        let out = fixup_hlsl_source("void main() { vec2 d = true; }\n");
        assert!(out.contains("vec2 d = vec2(true);"), "{out}");
        let out = fixup_hlsl_source("void main() { vec2 d; d = false; }\n");
        assert!(out.contains("d = vec2(false);"), "{out}");
        // (8) A signed wrapped bool still splats.
        let out = fixup_hlsl_source("void main() { bool flag; vec2 d = -flag; }\n");
        assert!(out.contains("vec2 d = vec2(-float(flag));"), "{out}");
    }

    #[test]
    fn round17_mod_rewrite_declines_cast_and_postfix_rhs() {
        // Cast RHS: `primary_end` stops after `(int)`, so the operand
        // scan must decline the mod() rewrite instead of emitting the
        // truncated `float((int))x`; the int-wrap fallback keeps the
        // cast intact.
        let out = comparison_arithmetic("(a < b) % (int)x");
        assert!(out.contains("int(a < b) % (int)x"), "{out}");
        assert!(!out.contains("float((int))"), "{out}");
        // Postfix RHS: rewriting `x` alone would strand `++` on the
        // mod() call result.
        let out = comparison_arithmetic("(a < b) % x++");
        assert!(out.contains("int(a < b) % x++"), "{out}");
        assert!(!out.contains("mod(float(a < b), float(x))++"), "{out}");
        // Simple RHS primaries still rewrite (guarded shape unchanged).
        let out = comparison_arithmetic("(a < b) % 2.0");
        assert!(out.contains("mod(float(a < b), float(2.0))"), "{out}");
    }

    #[test]
    fn round21_shader_compat_integral_bool_splat_and_label_conversions() {
        // (13) Parenthesised comparison groups next to bitwise/shift
        // operators convert through int(), never float().
        assert_eq!(
            comparison_arithmetic("x = (a < b) & 1;"),
            "x = int(a < b) & 1;"
        );
        assert_eq!(
            comparison_arithmetic("x = 1 << (a < b);"),
            "x = 1 << int(a < b);"
        );
        assert_eq!(
            comparison_arithmetic("x = (a < b) >> 1;"),
            "x = int(a < b) >> 1;"
        );
        assert_eq!(
            comparison_arithmetic("x = (a < b) | 2;"),
            "x = int(a < b) | 2;"
        );
        // Logical neighbours stay bool (no wrap at all).
        assert_eq!(
            comparison_arithmetic("x = (a < b) && flag;"),
            "x = (a < b) && flag;"
        );
        // (14) Grouped fragment varying: only the wider declarator's
        // declaration takes the vertex type; siblings stay grouped.
        let vert = "varying vec4 v_A;\n";
        let frag = "varying vec2 v_A, v_B;\nvoid main() { x = v_A; y = v_B; }\n";
        let out = localize_fragment_varyings(vert, frag);
        assert!(out.contains("varying vec4 v_A;"), "{out}");
        assert!(out.contains("varying vec2 v_B;"), "{out}");
        assert!(!out.contains("varying vec4 v_A, v_B;"), "{out}");
        assert!(!out.contains("varying vec4 v_B"), "{out}");
        assert!(out.contains("tp_local_v_A = v_A.xy;"), "{out}");
        assert!(!out.contains("tp_local_v_B"), "{out}");
        // (15) Plain scalar -> vector assignments splat.
        let widths: HashMap<String, usize> = [("d".to_string(), 2usize), ("s".to_string(), 1usize)]
            .into_iter()
            .collect();
        let no_types: HashMap<String, &'static str> = HashMap::new();
        assert_eq!(
            convert_vector_statement("d = 0.0;", &widths, &no_types),
            "d = vec2(0.0);"
        );
        assert_eq!(
            convert_vector_statement("d.xy = 0.0;", &widths, &no_types),
            "d.xy = vec2(0.0);"
        );
        assert_eq!(
            convert_vector_statement("d = s;", &widths, &no_types),
            "d = vec2(s);"
        );
        // Compound assignments stay component-wise bare.
        assert_eq!(
            convert_vector_statement("d += 0.0;", &widths, &no_types),
            "d += 0.0;"
        );
        // (16) Bool targets wrap numeric rvalues in bool(...); bool
        // rvalues keep their form.
        let bools: HashSet<String> = ["flag".to_string(), "b".to_string()].into_iter().collect();
        let decl_types: HashMap<String, &'static str> =
            [("strength".to_string(), "float")].into_iter().collect();
        assert_eq!(
            bool_rvalue_conversion(
                "bool b = strength;",
                &bools,
                &decl_types,
                false,
                "float",
                &[]
            ),
            "bool b = bool(strength);"
        );
        assert_eq!(
            bool_rvalue_conversion("b = strength;", &bools, &decl_types, false, "float", &[]),
            "b = bool(strength);"
        );
        assert_eq!(
            bool_rvalue_conversion(
                "bool b = flag && ok;",
                &bools,
                &decl_types,
                false,
                "float",
                &[]
            ),
            "bool b = flag && ok;"
        );
        assert_eq!(
            bool_rvalue_conversion(
                "bool f() { return strength; }",
                &bools,
                &decl_types,
                true,
                "float",
                &[]
            ),
            "bool f() { return bool(strength); }"
        );
        assert_eq!(
            bool_rvalue_conversion(
                "bool f() { return flag; }",
                &bools,
                &decl_types,
                true,
                "float",
                &[]
            ),
            "bool f() { return flag; }"
        );
        // (17) Case/default labels are statement boundaries for the
        // segment scans: the assignment/declaration after the label
        // is read at its real type.
        assert_eq!(strip_braceless_prefix("case 1: d = w;"), "d = w;");
        assert_eq!(strip_braceless_prefix("default: d = w;"), "d = w;");
        let out = fixup_hlsl_source(
            "bool flag;\nvoid m() { switch (x) { case 1: float y = flag * 2.0; } }\n",
        );
        assert!(out.contains("float y = float(flag) * 2.0;"), "{out}");
        // (18) Parenthesised numeric defines lose the trailing `;`.
        let out = fixup_hlsl_source("#define EPS (1e-4);\nfloat x = EPS;\n");
        assert!(out.contains("#define EPS (1e-4)\n"), "{out}");
        assert!(!out.contains("(1e-4);"), "{out}");
        // (19) Precision-qualified declarations convert like plain ones.
        let widths: HashMap<String, usize> = [("v4".to_string(), 4usize)].into_iter().collect();
        assert_eq!(
            convert_vector_statement("highp vec2 d = v4;", &widths, &no_types),
            "highp vec2 d = v4.xy;"
        );
        // (20) clamp/min/max/pow (and uint) join the int->float decl
        // conversion for the float-returning builtins.
        let out = fixup_hlsl_source(
            "float f() { int a = clamp(x, lo, hi); uint b = step(e, x); int c = pow(x, 2.0); return a; }\n",
        );
        assert!(out.contains("float a = clamp(x, lo, hi);"), "{out}");
        assert!(out.contains("float b = step(e, x);"), "{out}");
        assert!(out.contains("float c = pow(x, 2.0);"), "{out}");
    }

    #[test]
    fn round22_compat_integral_bool_splat_and_label_conversions() {
        // (7) A parenthesised ternary-comparison group next to a
        // bitwise operator converts through int(), never float().
        let out = fixup_hlsl_source(
            "uniform float a;\nuniform float b;\nuniform float c;\nfloat f() { float x = (c > 0.0 ? a < b : b < a) & 1; return x; }\n",
        );
        assert!(out.contains("int(c > 0.0 ? a < b : b < a)"), "{out}");
        assert!(!out.contains("float(c > 0.0"), "{out}");
        // (9) Plain scalar→vector assignments splat in every float
        // literal form and for single-component chains, incl. after a
        // case label.
        let out = fixup_hlsl_source("void m() { vec2 d; d = 1e-3; }\n");
        assert!(out.contains("d = vec2(1e-3);"), "{out}");
        let out = fixup_hlsl_source("uniform vec2 s;\nvoid m() { vec2 d; d = s.y; }\n");
        assert!(out.contains("d = vec2(s.y);"), "{out}");
        let out = fixup_hlsl_source("void m() { vec2 d; switch (x) { case 1: d = 0.0; } }\n");
        assert!(out.contains("case 1: d = vec2(0.0);"), "{out}");
        // (10) Bool targets wrap numeric rvalues that are calls or
        // signed operands too.
        let out = fixup_hlsl_source("float g();\nvoid m() { bool b = g(); }\n");
        assert!(out.contains("bool b = bool(g());"), "{out}");
        let out = fixup_hlsl_source("uniform float strength;\nvoid m() { bool b = -strength; }\n");
        assert!(out.contains("bool b = bool(-strength);"), "{out}");
        // (11) Case/default labels: declarations after same-line labels
        // truncate (width recorded, colon is a statement boundary).
        let out =
            fixup_hlsl_source("uniform vec4 w;\nvoid m() { switch (x) { case 1: vec2 d = w; } }\n");
        assert!(out.contains("vec2 d = w.xy;"), "{out}");
        let out = fixup_hlsl_source(
            "uniform vec4 w;\nvoid m() { switch (x) { default: vec2 d = w; } }\n",
        );
        assert!(out.contains("vec2 d = w.xy;"), "{out}");
        // (12) Double-parenthesised numeric defines lose the `;`.
        let out = fixup_hlsl_source("#define EPS ((1e-4));\nfloat x = EPS;\n");
        assert!(out.contains("#define EPS ((1e-4))\n"), "{out}");
        // (13) Precision/const qualifier sequences are accepted by the
        // sampled and int→float declaration patterns.
        let out = fixup_hlsl_source(
            "uniform vec4 w;\nvoid m() { highp vec2 d = w; highp float x = w; }\n",
        );
        assert!(out.contains("highp vec2 d = w.xy;"), "{out}");
        assert!(out.contains("highp float x = w.x;"), "{out}");
        let out = fixup_hlsl_source("float f() { const highp uint b = step(e, x); return b; }\n");
        assert!(
            out.contains("highp float b = step(e, x);") || out.contains("float b = step(e, x);"),
            "{out}"
        );
        // (14) Plain assignment to a uint target wraps the float
        // builtin result in uint(...).
        let out = fixup_hlsl_source("float f() { uint b; b = step(e, x); return b; }\n");
        assert!(out.contains("b = uint(step(e, x));"), "{out}");
        // (15) Global array consts emit a plain declaration, not a
        // bracketed macro name.
        let out = fixup_hlsl_source(
            "uniform float u_x;\nconst float w[3] = {u_x, 1.0, 2.0};\nvoid m() { float y = w[0]; }\n",
        );
        assert!(out.contains("float w[3] = {u_x, 1.0, 2.0};"), "{out}");
        assert!(!out.contains("#define w[3]"), "{out}");
        // (16) Bool-target ternaries convert the numeric branch to bool.
        let out = fixup_hlsl_source("bool flag;\nvoid m() { bool b = c ? flag : 1.0; }\n");
        assert!(out.contains("? flag : bool(1.0);"), "{out}");
        let out = fixup_hlsl_source("bool flag;\nbool f() { return c ? 1.0 : flag; }\n");
        assert!(out.contains("? bool(1.0) : flag;"), "{out}");
        // (18) `^` is an integral neighbour for bare bool operands.
        let out = fixup_hlsl_source("bool flag;\nfloat f() { int x = flag ^ 1; return x; }\n");
        assert!(out.contains("int(flag) ^ 1"), "{out}");
        // (19) Declaration splat covers scalar variables and exponent
        // literals.
        let out = fixup_hlsl_source("uniform float s;\nvoid m() { vec2 d = s; vec2 e = 1e-3; }\n");
        assert!(out.contains("vec2 d = vec2(s);"), "{out}");
        assert!(out.contains("vec2 e = vec2(1e-3);"), "{out}");
        // (20) Grouped int→float conversion splits per declarator:
        // only the converted declarator changes type.
        let out = fixup_hlsl_source("float f() { int a = step(e, x), b = 2; return a + b; }\n");
        assert!(out.contains("float a = step(e, x);"), "{out}");
        assert!(out.contains("int b = 2;"), "{out}");
        assert!(!out.contains("float b"), "{out}");
        // (21) Qualified / uint / mid-line preamble-macro definitions
        // get their #undef.
        for src in [
            "static float log10(float x) { return x; }\n",
            "inline float saturate(float x) { return x; }\n",
            "uint log10(float x) { return 0u; }\n",
        ] {
            let out = fixup_hlsl_source(src);
            assert!(out.contains("#undef"), "{src} -> {out}");
        }
        // (8) Precision-qualified and wrapped grouped fragment
        // varyings split per declarator with their own type lines.
        let vert = "varying vec4 v_A;\nvarying vec3 v_B;\n";
        let out = localize_fragment_varyings(
            vert,
            "highp varying vec2 v_A, v_B;\nvoid main() { x = v_A; y = v_B; }\n",
        );
        assert!(out.contains("highp varying vec4 v_A;"), "{out}");
        assert!(out.contains("highp varying vec3 v_B;"), "{out}");
        let out = localize_fragment_varyings(
            vert,
            "varying vec2 v_A,\n v_B;\nvoid main() { x = v_A; y = v_B; }\n",
        );
        assert!(out.contains("varying vec4 v_A;"), "{out}");
        assert!(out.contains("varying vec3 v_B;"), "{out}");
        // (17) Indexed writes localize even at equal widths.
        let out = localize_fragment_varyings(
            "varying vec4 v_P;\n",
            "varying vec4 v_P;\nvoid main() { v_P[0] = x; v_P[0].x += y; }\n",
        );
        assert!(out.contains("tp_local_v_P[0] = x;"), "{out}");
        assert!(out.contains("tp_local_v_P[0].x += y;"), "{out}");
    }

    #[test]
    fn round47_sampler_typedef_struct_shadow_and_ternary_rescan() {
        // A fused sampler call head (`texture2D(s, kk)`) is not a
        // declaration: its first argument must not shadow the macro.
        let out = fixup_hlsl_source(
            "uniform float u_x;\nconst float kk = u_x;\nvoid m() { texture2D(s, kk); }\n",
        );
        assert!(!out.contains("#undef kk"), "{out}");
        // A standalone sampler declaration type still shadows.
        let out =
            fixup_hlsl_source("uniform float u_x;\nconst float kk = u_x;\nuniform sampler2D kk;\n");
        assert!(out.contains("#undef kk"), "{out}");
        // Array typedef alias: `myf` (not the `4` size token) is the
        // alias, so `myf kk;` shadows.
        let out = fixup_hlsl_source(
            "uniform float u_x;\nconst float kk = u_x;\ntypedef float myf[4];\nmyf kk;\n",
        );
        assert!(out.contains("#undef kk"), "{out}");
        // Struct instance after `}` shadows, same-line and multi-line.
        let out = fixup_hlsl_source(
            "uniform float u_x;\nconst float kk = u_x;\nstruct S { float x; } kk;\n",
        );
        assert!(out.contains("#undef kk"), "{out}");
        let out = fixup_hlsl_source(
            "uniform float u_x;\nconst float kk = u_x;\nstruct S {\n float x;\n} kk;\n",
        );
        assert!(out.contains("#undef kk"), "{out}");
        // An assignment after a non-struct block close is no declaration.
        let out = fixup_hlsl_source(
            "uniform float u_x;\nconst float kk = u_x;\nvoid m() { if (c) { } kk = 1.0; }\n",
        );
        assert!(!out.contains("#undef kk"), "{out}");
        // Bool-ternary interiors rescan after the branch fix: the
        // bool branch carries call arithmetic (`flag * 2.0` inside
        // `isEnabled(…)`, reached via the logical `&& ok` form that
        // classifies the branch bool-producing).
        let out = fixup_hlsl_source(
            "bool flag;\nbool ok;\nbool isEnabled(float x) { return x > 0.0; }\nvoid m() { bool b = c ? isEnabled(flag * 2.0) && ok : 1.0; }\n",
        );
        assert!(out.contains("float(flag)"), "{out}");
        assert!(out.contains(": bool(1.0);"), "{out}");
        // Ret-cast arm: a bool bracket interior in a fixed branch
        // rescans to an integral index inside the cast.
        let out = fixup_hlsl_source(
            "bool flag;\nbool flags[4];\nbvec2 f() { return c ? flags[flag] : 1.0; }\n",
        );
        assert!(out.contains("flags[int(flag)]"), "{out}");
    }

    #[test]
    fn round23_int_float_guard_main_splat_and_headers() {
        // (14) Function-header guard: the return type must not flip;
        // the inner local converts instead.
        let out = fixup_hlsl_source(
            "uniform float g_X;\nbool flag;\nint f(float t) { int a = step(0.5, t); return a; }\nfloat g(float t) { return !flag; }\n",
        );
        assert!(out.contains("int f(float t)"), "{out}");
        assert!(out.contains("float a = step(0.5, t);"), "{out}");
        // (19) Second function after `}` on the same line is bool-typed
        // by its own header when it follows on a later line-start too.
        let out = fixup_hlsl_source(
            "bool flag;\nfloat getf() { return 1.0; } bool getb() { return flag; }\n",
        );
        assert!(out.contains("bool getb()"), "{out}");
        // (18) Grouped `main` continuator and uint/ivec/bool locals rename.
        let out = fixup_hlsl_source(
            "vec2 a, main;\nuint main2;\nvoid main() { vec2 p, main; uint q; bool mainb = false; main = p; }\n",
        );
        assert!(out.contains("tp_main_var"), "{out}");
        // (17) float(flag)/float(true) scalar-wrapped splat sources.
        let out = fixup_hlsl_source(
            "bool flag;\nvoid main() { vec2 d = float(flag); vec3 e; e = float(true); }\n",
        );
        assert!(
            out.contains("vec2(float(flag))") || out.contains("vec2 d = vec2(float(flag));"),
            "{out}"
        );
        assert!(out.contains("vec3(float(true))"), "{out}");
        // (24) Exponent/scalar-var splat forms (verify).
        let out =
            fixup_hlsl_source("uniform float g_S;\nvoid main() { vec2 d = 1e-3; vec2 e = g_S; }\n");
        assert!(out.contains("vec2(1e-3)"), "{out}");
        assert!(out.contains("vec2(g_S)"), "{out}");
        // (25) Grouped int siblings: only the float-builtin declarator flips.
        let out = fixup_hlsl_source("void main() { int a = step(0.5, 1.0), b = 2; b = b + 1; }\n");
        assert!(out.contains("float a = step(0.5, 1.0);"), "{out}");
        assert!(out.contains("int b = 2;"), "{out}");
        // (26) `#undef` for a qualified preamble-name definition (verify).
        let out = fixup_hlsl_source("static float log10(float x) { return x; }\n");
        assert!(out.contains("#undef log10"), "{out}");
        // (16) Assignment inside a ternary branch is not the statement
        // assignment: its RHS must not be wrapped across the colon
        // (`x = bool(float(flag) * 2.0 : a)` was the corruption).
        let out = fixup_hlsl_source(
            "bool flag;\nbool c;\nfloat x;\nfloat a;\nvoid main() { c ? x = flag * 2.0 : a; }\n",
        );
        assert!(!out.contains("bool(float(flag) * 2.0 : a)"), "{out}");
        assert!(!out.contains("(float(flag) * 2.0 :"), "{out}");
        // (23) `^` integral neighbours and `^=` convert (verify).
        let out = fixup_hlsl_source(
            "bool flag;\nint mask;\nvoid main() { mask = flag ^ 1; mask ^= flag; }\n",
        );
        assert!(out.contains("int(flag)"), "{out}");
        // (22) Declaration after a case label records its width (verify):
        // a vec4 store into the case-local truncates to its vec2 width.
        let out = fixup_hlsl_source(
            "uniform vec4 g_C;\nuniform int g_I;\nvoid m() { switch (g_I) { case 1: vec2 d = g_C; } }\n",
        );
        assert!(
            out.contains("vec2 d = g_C.xy;") || out.contains("g_C.xy"),
            "{out}"
        );
    }

    #[test]
    fn round23_varying_join_comment_midline_and_compound_writes() {
        // (15) Line comment inside a wrapped grouped varying must not
        // swallow the next declarator when lines are joined.
        let out = localize_fragment_varyings(
            "varying vec4 v_A;\nvarying vec4 v_B;\n",
            "varying vec2 v_A, //note\n v_B;\nvoid main() { v_A = x; v_B = y; }\n",
        );
        assert!(out.contains("tp_local_v_A"), "{out}");
        assert!(out.contains("tp_local_v_B"), "{out}");
        assert!(out.contains("varying vec4 v_B;"), "{out}");
        // (20) Compound-op writes localize (`%=`, `&=`, `<<=` …).
        for op in ["%", "&", "|", "^"] {
            let frag = format!("varying vec4 v_P;\nvoid main() {{ v_P {op}= x; }}\n");
            let out = localize_fragment_varyings("varying vec4 v_P;\n", &frag);
            assert!(out.contains("tp_local_v_P"), "{op}: {out}");
        }
        let out = localize_fragment_varyings(
            "varying vec4 v_P;\n",
            "varying vec4 v_P;\nvoid main() { v_P <<= 1; }\n",
        );
        assert!(out.contains("tp_local_v_P"), "{out}");
        // (21) Mid-line varying after `;` is seen (and writes localize).
        let out = localize_fragment_varyings(
            "varying vec4 v_M;\n",
            "uniform float g_U; varying vec2 v_M;\nvoid main() { v_M = x; }\n",
        );
        assert!(out.contains("tp_local_v_M"), "{out}");
    }

    #[test]
    fn round24_compat_headers_ternary_and_splat_probes() {
        // (7) int->float conversion must never flip a same-line
        // function header's return type, with or without spaces.
        let out = fixup_hlsl_source("int f(){int a=step(0.5,1.0);return a;}\n");
        assert!(out.contains("int f()"), "{out}");
        assert!(
            out.contains("float a=step(0.5,1.0);") || out.contains("float a = step(0.5,1.0);"),
            "{out}"
        );
        // A generic-decl function header keeps its type and body
        // declarations on the same line still convert (splat).
        let out = fixup_hlsl_source("float f(float b) { vec2 d = 0.0; return d.x; }\n");
        assert!(out.contains("float f(float b)"), "{out}");
        assert!(out.contains("vec2(0.0)"), "{out}");
        // (12) Two compact functions on one line: each return is
        // typed by its own header, not the last header on the line.
        let out = fixup_hlsl_source(
            "bool flag;\nfloat getf() { return 1.0; } bool getb() { return flag; }\n",
        );
        assert!(out.contains("return 1.0;"), "{out}");
        assert!(!out.contains("bool(1.0)"), "{out}");
        assert!(out.contains("return flag;"), "{out}");
        // Second header's body continuing on following lines keeps
        // the second function's return typing.
        let out = fixup_hlsl_source(
            "bool flag;\nfloat getf() { return 1.0; } bool getb() {\n return flag;\n}\n",
        );
        assert!(out.contains("return flag;"), "{out}");
        assert!(!out.contains("float(flag)"), "{out}");
        // (9) Assignment inside a ternary branch nested in a call
        // is not the statement assignment.
        let out = fixup_hlsl_source(
            "bool flag;\nbool c;\nfloat x;\nfloat a;\nvoid main() { c ? x = flag * 2.0 : a; }\n",
        );
        assert!(!out.contains("(float(flag) * 2.0 :"), "{out}");
        let out = fixup_hlsl_source(
            "bool flag;\nbool c;\nfloat x;\nfloat a;\nfloat g2(float t) { return t; }\nvoid main() { c ? x = g2(flag * 2.0) : a; }\n",
        );
        assert!(!out.contains(": a)"), "{out}");
        // (11) Grouped `main` continuator without a following space.
        let out = fixup_hlsl_source("vec2 a,main;\nvoid main() { main = a; }\n");
        assert!(out.contains("tp_main_var"), "{out}");
        // (16) `^=` alone converts through the integral target.
        let out = fixup_hlsl_source("bool flag;\nint mask;\nvoid main() { mask ^= flag; }\n");
        assert!(out.contains("int(flag)"), "{out}");
        // (17) Scalar-var splat forms: bare scalar var and swizzle.
        let out = fixup_hlsl_source(
            "uniform float g_S;\nuniform vec4 g_V;\nvoid main() { vec2 d = g_S; vec2 e = g_V.y; }\n",
        );
        assert!(out.contains("vec2(g_S)"), "{out}");
        assert!(out.contains("vec2(g_V.y)"), "{out}");
        // (18) Grouped int split with the float declarator second.
        let out = fixup_hlsl_source("void main() { int b = 2, a = step(0.5, 1.0); }\n");
        assert!(out.contains("int b = 2;"), "{out}");
        assert!(out.contains("float a = step(0.5, 1.0);"), "{out}");
    }

    #[test]
    fn round24_compat_varying_join_and_labels_probes() {
        // (8) Vertex-side wrapped varying join strips the line
        // comment too (wider vertex type for the second declarator).
        let out = localize_fragment_varyings(
            "varying vec4 v_A, //note\n v_B;\n",
            "varying vec2 v_A, v_B;\nvoid main() { v_B = y; }\n",
        );
        assert!(out.contains("tp_local_v_B"), "{out}");
        assert!(out.contains("vec4 v_B;"), "{out}");
        // (13) `>>=` written varying localizes like the other compounds.
        let out = localize_fragment_varyings(
            "varying vec4 v_P;\n",
            "varying vec4 v_P;\nvoid main() { v_P >>= 1; }\n",
        );
        assert!(out.contains("tp_local_v_P"), "{out}");
        // (14) Mid-line varying after `}` (and after `{`) is seen.
        let out = localize_fragment_varyings(
            "varying vec4 v_M;\n",
            "void m() {} varying vec2 v_M;\nvoid main() { v_M = x; }\n",
        );
        assert!(out.contains("tp_local_v_M"), "{out}");
        // (15) A declaration after a `default:` label records its
        // width (vec4 uniform truncates into the vec2 local).
        let out = fixup_hlsl_source(
            "uniform vec4 g_C;\nuniform int g_I;\nvoid m() { switch (g_I) { default: vec2 d = g_C; } }\n",
        );
        assert!(out.contains("g_C.xy"), "{out}");
        // (19) `#undef` for preamble-name definitions behind other
        // qualifier spellings.
        for src in [
            "inline float log10(float x) { return x; }\n",
            "float log10(float x) { return x; }\n",
            "static const float saturate(float x) { return x; }\n",
        ] {
            let out = fixup_hlsl_source(src);
            assert!(out.contains("#undef"), "{src} -> {out}");
        }
    }

    #[test]
    fn round29_nested_index_bvec_static_gl_boolfn_and_depth() {
        // (10) Nested-index ternary condition wraps balanced.
        let out = fixup_hlsl_source(
            "float strength[4];\nint idx[2];\nfloat x;\nvoid main() { x = strength[idx[0]] ? 1.0 : 0.0; }\n",
        );
        assert!(out.contains("bool(strength[idx[0]])"), "{out}");
        // (13) Bool-vector splat assignment and scalar return.
        let out = fixup_hlsl_source("bool flag;\nbvec2 x;\nvoid main() { x = flag; }\n");
        assert!(out.contains("x = bvec2(flag);"), "{out}");
        let out = fixup_hlsl_source("bool flag;\nbvec2 f() { return flag; }\nvoid main() {}\n");
        assert!(out.contains("return bvec2(flag);"), "{out}");
        // (12) `static const` in both orders converts like `const`.
        for src in [
            "uniform float u_x;\nstatic const float k = u_x;\nvoid main() {}\n",
            "uniform float u_x;\nconst static float k = u_x;\nvoid main() {}\n",
        ] {
            let out = fixup_hlsl_source(src);
            assert!(out.contains("#define k"), "{src} -> {out}");
        }
        // (11) `gl_*` builtin values are not constant initializers:
        // the const converts to a macro instead of staying a
        // (naga-rejected) constant declaration.
        let out = fixup_hlsl_source("const float k = gl_FragCoord.x;\nvoid main() {}\n");
        assert!(out.contains("#define k"), "{out}");
        // (14) A bool-returning helper call in arithmetic wraps its result.
        let out = fixup_hlsl_source(
            "bool flag;\nbool isEnabled() { return flag; }\nvoid main() { float x = isEnabled() * 2.0; }\n",
        );
        assert!(out.contains("float(isEnabled())"), "{out}");
        // (15) A bool declaration inside a block comment is not code.
        let out = fixup_hlsl_source("/* bool fake; */\nvoid main() { float x = fake * 2.0; }\n");
        assert!(!out.contains("float(fake)"), "{out}");
        // (9) Deep bracket nesting terminates fail-soft (no stack overflow).
        let deep = format!(
            "void main() {{ float x = arr[{}a < b{}]; }}\n",
            "[".repeat(200),
            "]".repeat(200)
        );
        let out = fixup_hlsl_source(&deep);
        assert!(out.contains("arr["), "{out}");
    }

    #[test]
    fn round30_compat_depth_vec_returns_splats_and_comment_scans() {
        // (8) Deep ternary nesting and long sign chains terminate
        // (depth-capped classifiers, iterative sign stripping).
        let mut e = "flag".to_string();
        for _ in 0..2000 {
            e = format!("c ? {e} : flag");
        }
        let src = format!(
            "bool c;\nbool flag;\nbool b = {e};\nfloat strength;\nbool b2 = {}strength;\n",
            "-".repeat(5000)
        );
        let out = fixup_hlsl_source(&src);
        assert!(out.contains("bool b2"), "{out}");
        // (9) Bool-fn call arguments rescan before the result wraps;
        // a guarded (logical) call keeps its form with inner args fixed.
        let out = fixup_hlsl_source(
            "bool flag;\nbool isEnabled(float x) { return x > 0.0; }\nvoid main() { float x = isEnabled(flag * 2.0) * 2.0; }\n",
        );
        assert!(out.contains("isEnabled(float(flag) * 2.0)"), "{out}");
        assert!(out.contains("float(isEnabled(float(flag) * 2.0))"), "{out}");
        let out = fixup_hlsl_source(
            "bool flag;\nbool ok;\nbool isEnabled(float x) { return x > 0.0; }\nbool g() { return isEnabled(flag * 2.0) && ok; }\n",
        );
        assert!(out.contains("isEnabled(float(flag) * 2.0) && ok"), "{out}");
        assert!(!out.contains("float(isEnabled("), "{out}");
        // (10) Vec/floatN returns splat scalar returns through vec{n}.
        let out = fixup_hlsl_source(
            "bool flag;\nvec4 f() { return flag; }\nvec2 g() { return !flag; }\nfloat4 h() { return flag; }\n",
        );
        assert!(out.contains("return vec4(flag);"), "{out}");
        assert!(out.contains("return vec2("), "{out}");
        assert!(!out.contains("return float(flag)"), "{out}");
        assert!(!out.contains("return float(!"), "{out}");
        // (11) Scalar-expression splats: comparisons, arithmetic on
        // scalars, and scalar-returning calls wrap vec{n}(...) on both
        // declarations and assignments; vector arithmetic stays bare.
        let out = fixup_hlsl_source(
            "bool a;\nbool b;\nfloat s;\nfloat getS() { return s; }\nvec4 wide;\nvoid main() { vec2 d1 = a < b; vec2 d2 = s * 2.0; vec2 d3 = getS(); vec2 d4 = wide * 2.0; }\n",
        );
        assert!(out.contains("vec2(float(a < b))"), "{out}");
        assert!(out.contains("vec2(s * 2.0)"), "{out}");
        assert!(out.contains("vec2(getS())"), "{out}");
        assert!(!out.contains("vec2(wide * 2.0)"), "{out}");
        let out = fixup_hlsl_source("float s;\nvec2 d;\nvoid main() { d = s * 2.0; }\n");
        assert!(out.contains("d = vec2(s * 2.0);"), "{out}");
        // (12) Nested-index assignment/sample targets convert.
        let out = fixup_hlsl_source(
            "vec2 arr[4];\nfloat idx[4];\nvec4 wide;\nvoid main() { arr[idx[0]] = wide; }\n",
        );
        assert!(out.contains("arr[idx[0]] = wide.xy"), "{out}");
        let out = fixup_hlsl_source(
            "vec2 arr[4];\nfloat idx[4];\nvoid main() { arr[idx[0]] = texture(t, uv); }\n",
        );
        assert!(out.contains("arr[idx[0]] = texture(t, uv).xy"), "{out}");
        // (13) Commented declarations do not cancel real widths, and a
        // commented preamble-named fn emits no spurious #undef.
        let widths = vector_widths("// vec2 v;\nvec4 v;\n/* vec2 w; */\nvec3 w;\nvoid m() {}\n");
        assert_eq!(widths.get("v"), Some(&4), "{widths:?}");
        assert_eq!(widths.get("w"), Some(&3), "{widths:?}");
        let out = fixup_hlsl_source("// float saturate(float x) { return x; }\nvoid main() {}\n");
        assert!(!out.contains("#undef saturate"), "{out}");
        let out = fixup_hlsl_source("float saturate(float x) { return x; }\nvoid main() {}\n");
        assert!(out.contains("#undef saturate"), "{out}");
        // (14) A block-comment brace before a header does not inflate
        // fn_stack entry depth (the bool return typing survives).
        let out = fixup_hlsl_source("float strength;\n/* { */ bool f() {\nreturn strength;\n}\n");
        assert!(out.contains("return bool(strength);"), "{out}");
    }

    #[test]
    fn round31_lax_int_overloads_comment_scans_scalars_and_depth_caps() {
        // (5) All-int lax overloads return int, not float.
        let out = lax_builtin_overloads("x = min(a, b) + max(c, d) + step(e, f) + pow(g, h);");
        assert!(
            out.contains("int tp_min(int a0, int a1) { return min(a0, a1); }"),
            "{out}"
        );
        assert!(
            out.contains("int tp_max(int a0, int a1) { return max(a0, a1); }"),
            "{out}"
        );
        assert!(
            out.contains("int tp_step(int a0, int a1) { return int(step(a0, a1)); }"),
            "{out}"
        );
        assert!(
            out.contains("int tp_pow(int a0, int a1) { return int(pow(a0, a1)); }"),
            "{out}"
        );
        assert!(!out.contains("float tp_min(int a0, int a1)"), "{out}");
        // Mixed int/float scalars keep the float overload.
        assert!(
            out.contains("float tp_min(int a0, float a1) { return min(float(a0), a1); }"),
            "{out}"
        );
        // (6) Commented signatures do not poison the paren scans: a
        // commented `bool ghost` parameter is not a known bool.
        let out =
            fixup_hlsl_source("/* void f(bool ghost) */\nvoid main() { float x = ghost * 2.0; }\n");
        assert!(!out.contains("float(ghost)"), "{out}");
        assert!(out.contains("ghost * 2.0"), "{out}");
        // (7) Scalar-result builtins splat into vector stores.
        let widths: HashMap<String, usize> = [
            ("a".to_string(), 3usize),
            ("b".to_string(), 3usize),
            ("v".to_string(), 4usize),
            ("s".to_string(), 1usize),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            convert_vector_statement("vec3 c = dot(a, b);", &widths, &HashMap::new()),
            "vec3 c = vec3(dot(a, b));"
        );
        assert_eq!(
            convert_vector_statement("vec2 c = length(v);", &widths, &HashMap::new()),
            "vec2 c = vec2(length(v));"
        );
        assert_eq!(
            convert_vector_statement("vec2 c = sin(s);", &widths, &HashMap::new()),
            "vec2 c = vec2(sin(s));"
        );
        assert_eq!(
            convert_vector_statement("vec3 c = sqrt(s);", &widths, &HashMap::new()),
            "vec3 c = vec3(sqrt(s));"
        );
        // (8) Nested-index writes localize the varying.
        let out = localize_fragment_varyings(
            "varying vec4 v_P;\n",
            "varying vec4 v_P;\nvoid main() { v_P[idx[0]] = c; }\n",
        );
        assert!(out.contains("tp_local_v_P[idx[0]]"), "{out}");
        assert!(out.contains("vec4 tp_local_v_P;"), "{out}");
        // (9) Deep negation/paren alternation terminates fail-soft.
        let mut nested = "h".to_string();
        for _ in 0..500 {
            nested = format!("!({nested})");
        }
        let bools: HashSet<String> = HashSet::new();
        let out = compound_logical_ternary_condition_bool(
            &format!("x = {nested} && ready ? a : b;"),
            &bools,
        );
        assert!(out.contains("bool("), "{out}");
        // (10) Deep cast unwraps terminate fail-soft, text unchanged.
        let deep_cast = format!("{}(a < b){}", "float(".repeat(500), ")".repeat(500));
        let out = wrap_compound_rhs(&deep_cast, &bools, "float");
        assert_eq!(out, deep_cast.trim(), "{out}");
        // (11) Deep paren/call nesting in bool chains terminates.
        let deep_paren = format!("{}{}flag * 2.0{}", "(".repeat(500), "", ")".repeat(500));
        let bool_flags: HashSet<String> = ["flag".to_string()].into_iter().collect();
        let out = wrap_bool_chain_indices_conv(
            &deep_paren,
            &bool_flags,
            "float",
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(out, deep_paren, "{out}");
        let deep_call = format!("{}flag * 2.0{}", "isEnabled(".repeat(200), ")".repeat(200));
        let bool_fns: HashSet<String> = ["flag".to_string(), "isEnabled".to_string()]
            .into_iter()
            .collect();
        let out = wrap_bare_bool_operands(&deep_call, &bool_fns, "float");
        // Terminates fail-soft below the cap; the outermost bool-call
        // result still wraps exactly once.
        assert_eq!(out, format!("float({deep_call})"), "{out}");
    }

    #[test]
    fn round32_compat_for_loops_truncation_depth_and_types() {
        // (8) A float/malformed first `for` no longer abandons the
        // line: a later int loop on the same line still converts.
        let out = for_loop_int_bounds(
            "for (float f = 0.0; f <= r; f++) {} for (int i = lo; i <= hi; i++) {}",
        );
        assert!(out.contains("for (float f = 0.0; f <= r; f++)"), "{out}");
        assert!(out.contains("int i = int(lo); i <= int(hi); i++"), "{out}");
        let out =
            for_loop_int_bounds("for (int i = 0; i < 8) {} for (int j = lo; j <= hi; j++) {}");
        assert!(out.contains("int j = int(lo); j <= int(hi); j++"), "{out}");
        // (9) Wider ctor/call results truncate to the target width;
        // call interiors stay verbatim.
        let empty: HashMap<String, usize> = HashMap::new();
        let out = convert_vector_statement("float f = vec4(1.0);", &empty, &HashMap::new());
        assert_eq!(out, "float f = vec4(1.0).x;", "{out}");
        let out = convert_vector_statement("vec2 d = vec4(1.0);", &empty, &HashMap::new());
        assert_eq!(out, "vec2 d = vec4(1.0).xy;", "{out}");
        let out = convert_vector_statement("float f = vec4(1.0).xyzw;", &empty, &HashMap::new());
        assert_eq!(out, "float f = vec4(1.0).x;", "{out}");
        let out = convert_vector_statement("vec2 d = vec2(vec4(1.0));", &empty, &HashMap::new());
        assert_eq!(out, "vec2 d = vec2(vec4(1.0));", "{out}");
        let out = convert_vector_statement("vec3 c = texture2D(s, uv);", &empty, &HashMap::new());
        assert_eq!(out, "vec3 c = texture2D(s, uv).xyz;", "{out}");
        // (10) The per-statement recursion is depth-capped (64)
        // fail-soft: a many-statement line converts a prefix and
        // leaves the tail verbatim instead of recursing without bound.
        let mut widths: HashMap<String, usize> = HashMap::new();
        widths.insert("v4".to_string(), 4);
        let line = "vec2 a = v4;".repeat(200);
        let out = convert_vector_statement(&line, &widths, &HashMap::new());
        let converted = out.matches("vec2 a = v4.xy;").count();
        assert!(
            (1..200).contains(&converted),
            "converted {converted}: {out}"
        );
        assert!(
            out.contains("vec2 a = v4;"),
            "tail must stay verbatim: {out}"
        );
        // (11) ivec/uvec returns splat through their family cast
        // instead of collapsing to a scalar int/uint store.
        let out = fixup_hlsl_source("int3 f() { return 1; }\n");
        assert!(out.contains("return ivec3(1)"), "{out}");
        let out = fixup_hlsl_source("ivec3 f() {\nreturn 2;\n}\n");
        assert!(out.contains("return ivec3(2)"), "{out}");
        let out = fixup_hlsl_source("uint2 g() { return 5; }\n");
        assert!(out.contains("return uvec2(5)"), "{out}");
        // (12) Unsized-array aliases generalize beyond float elements.
        let out = fixup_hlsl_source("vec4 cols[] = g_Cols;\nint ids[] = g_Ids;\n");
        assert!(out.contains("#define cols g_Cols"), "{out}");
        assert!(out.contains("#define ids g_Ids"), "{out}");
        assert!(!out.contains("vec4 cols[]"), "{out}");
        // (13) Scalar-returning names after preprocessor lines count
        // (multiline anchor).
        let names =
            scalar_returning_fn_names("#define X 1\n#endif\nfloat getS() { return 1.0; }\n");
        assert!(names.contains("getS"), "{names:?}");
    }

    #[test]
    fn round33_for_loop_recursion_cap() {
        let line = "for (int i = lo; i <= hi; i++) {} ".repeat(200);
        let out = for_loop_int_bounds(&line);
        let converted = out.matches("int i = int(lo); i <= int(hi); i++").count();
        assert!(
            (1..200).contains(&converted),
            "converted {converted}: {out}"
        );
        assert!(
            out.contains("int i = lo; i <= hi; i++"),
            "tail verbatim: {out}"
        );
    }

    #[test]
    fn round33_struct_swizzle_target_bool() {
        let out = fixup_hlsl_source(
            "struct S { vec3 pos; ivec2 n; bvec2 flags; };\nvoid main() { bool flag; S s; s.pos.x = flag; s.n.y = flag; s.flags.x = flag; s.pos.xy = flag; }\n",
        );
        assert!(out.contains("s.pos.x = float(flag)"), "{out}");
        assert!(out.contains("s.n.y = int(flag)"), "{out}");
        assert!(out.contains("s.flags.x = flag;"), "{out}");
        assert!(!out.contains("s.flags.x = float(flag)"), "{out}");
    }

    #[test]
    fn round33_ctor_bool_args() {
        let out = fixup_hlsl_source(
            "void take(bool b);\nvoid main() { bool flag; vec2 d = vec2(flag, 1.0); ivec2 e = ivec2(flag, 2); vec3 f = vec3(a > b, 0.0, 1.0); take(flag); }\n",
        );
        assert!(out.contains("vec2(float(flag), 1.0)"), "{out}");
        assert!(out.contains("ivec2(int(flag), 2)"), "{out}");
        assert!(out.contains("vec3(float(a > b), 0.0, 1.0)"), "{out}");
        assert!(out.contains("take(flag)"), "{out}");
        assert!(!out.contains("take(float(flag))"), "{out}");
    }

    #[test]
    fn round50_brace_init_per_field_types_bool_field_stays_bool() {
        // Struct brace-init elements convert per FIELD type: the bool
        // field's comparison/bare elements stay bool, the float field
        // wraps through float(...). (Previously every element took the
        // assignment family's float cast, ill-typing the bool field.)
        let out = fixup_hlsl_source(
            "struct S { bool valid; float x; };\nvoid main() { bool flag; float a; float b; float c; float d; S s = {a > b, c > d}; S t = {flag, 1.0}; }\n",
        );
        assert!(
            out.contains("{a > b, float(c > d)}"),
            "bool-field comparison stays bool, float-field wraps: {out}"
        );
        assert!(
            out.contains("{flag, 1.0}"),
            "bool-field bare bool stays bare: {out}"
        );
        assert!(
            !out.contains("float(a > b)") && !out.contains("float(flag)"),
            "no float cast on bool fields: {out}"
        );
        // Nested struct field: inner braces type by the inner struct.
        let out = fixup_hlsl_source(
            "struct I { bool ok; int n; }; struct O { I inner; float y; };\nvoid main() { float a; float b; int c; int d; float e; float f; O o = {{a > b, c > d}, e > f}; }\n",
        );
        assert!(
            out.contains("{a > b, int(c > d)}") && out.contains("float(e > f)"),
            "nested per-field conversion: {out}"
        );
    }

    #[test]
    fn round33_brace_initializer_bool_elements() {
        let out = fixup_hlsl_source(
            "void main() { bool flag; float w[3] = {flag, 1.0, flag}; vec2 d[2] = {vec2(flag, 0.0), vec2(0.0)}; }\n",
        );
        assert!(out.contains("{float(flag), 1.0, float(flag)}"), "{out}");
        assert!(out.contains("vec2(float(flag), 0.0)"), "{out}");
    }

    #[test]
    fn round33_struct_and_array_operand_truncation() {
        let out = fixup_hlsl_source(
            "struct S { vec4 color; };\nvoid main() { S s; vec4 palette[4]; vec2 d = s.color; float x = palette[i]; vec2 e = palette[i].xyzw; vec2 g; g = s.color; }\n",
        );
        assert!(out.contains("vec2 d = s.color.xy;"), "{out}");
        assert!(out.contains("float x = palette[i].x;"), "{out}");
        assert!(out.contains("vec2 e = palette[i].xy;"), "{out}");
        assert!(out.contains("g = s.color.xy;"), "{out}");
    }

    #[test]
    fn round33_scalar_from_call_postfix_splat() {
        let out = fixup_hlsl_source(
            "vec4 getPos() { return vec4(1.0); }\nvoid main() { vec2 d = texture(s, uv).r; vec2 e = getPos().y; }\n",
        );
        assert!(out.contains("vec2 d = vec2(texture(s, uv).r);"), "{out}");
        assert!(out.contains("vec2 e = vec2(getPos().y);"), "{out}");
    }

    #[test]
    fn round33_brace_and_truncate_direct() {
        let bools: HashSet<String> = ["flag".to_string()].into_iter().collect();
        let out = wrap_bare_bool_operands_typed(
            "{flag, 1.0, flag}",
            &bools,
            "float",
            &HashMap::new(),
            &HashMap::new(),
        );
        assert!(out.contains("float(flag)"), "{out}");
        let out2 = wrap_bare_bool_operands_typed(
            "vec2(flag, 1.0)",
            &bools,
            "float",
            &HashMap::new(),
            &HashMap::new(),
        );
        assert!(out2.contains("vec2(float(flag), 1.0)"), "{out2}");
        // truncate_operands_typed direct
        let mut widths: HashMap<String, usize> = HashMap::new();
        widths.insert("palette".to_string(), 4);
        let mut fields: Vec<(String, String)> = Vec::new();
        fields.push(("color".to_string(), "vec4".to_string()));
        let mut sf: StructFieldTypes = HashMap::new();
        sf.insert("S".to_string(), fields);
        let mut vs: StructVarTypes = HashMap::new();
        vs.insert("s".to_string(), "S".to_string());
        let mut elems: HashMap<String, usize> = HashMap::new();
        elems.insert("palette".to_string(), 4);
        let t1 = truncate_operands_typed("s.color", 2, &widths, &elems, &sf, &vs);
        assert_eq!(t1, "s.color.xy", "{t1}");
        let t2 = truncate_operands_typed("palette[i]", 1, &widths, &elems, &sf, &vs);
        assert_eq!(t2, "palette[i].x", "{t2}");
        let t3 = truncate_operands_typed("palette[i].xyzw", 2, &widths, &elems, &sf, &vs);
        assert_eq!(t3, "palette[i].xy", "{t3}");
        // Prefix-riding statements convert too: a later bare
        // declarator match must not strand the earlier indexed
        // operand unconverted (`e` before `vec2 g; g = s.color;`).
        let both2 = fixup_hlsl_source("struct S { vec4 color; };\nvoid main() { S s; vec4 palette[4]; vec2 d = s.color; float x = palette[i]; vec2 e = palette[i].xyzw; vec2 g; g = s.color; }\n");
        assert!(both2.contains("palette[i].xy;"), "{both2}");
        assert!(both2.contains("s.color.xy;"), "{both2}");
    }

    #[test]
    fn round33_grouped_for_init_call_initializer() {
        let out =
            for_loop_int_bounds("for (int i = lo, j = step(a, b); i <= hi && j <= hj; i++) {}");
        assert!(
            out.contains("int i = int(lo), j = int(step(a, b))"),
            "{out}"
        );
        assert!(out.contains("j <= int(hj)"), "{out}");
        // Predeclared grouped form (`for (i = lo, j = step(a, b); …)`).
        let out = for_loop_int_bounds(
            "int i, j; for (i = lo, j = step(a, b); i <= hi && j <= hj; i++) {}",
        );
        assert!(out.contains("i = int(lo), j = int(step(a, b))"), "{out}");
        assert!(out.contains("j <= int(hj)"), "{out}");
    }

    #[test]
    fn round35_bvec_bare_return_cast_spellings_const_comment_rename_and_int_flip() {
        // (7)+(12) A bare `bvecN` var at the exact return width stays
        // verbatim (no scalar `bool(t)` wrap); a scalar bool splats
        // through the cast; HLSL/spaced ctor spellings are recognised.
        let bools: HashSet<String> = ["t".to_string(), "flag".to_string()].into_iter().collect();
        let decl_types: HashMap<String, &'static str> =
            [("t".to_string(), "bvec2"), ("flag".to_string(), "float")]
                .into_iter()
                .collect();
        let headers = [(0usize, true, "bvec2", "bvec2".to_string())];
        assert_eq!(
            bool_rvalue_conversion(
                "bvec2 f() { return t; }",
                &bools,
                &decl_types,
                true,
                "bvec2",
                &headers
            ),
            "bvec2 f() { return t; }"
        );
        assert_eq!(
            bool_rvalue_conversion(
                "bvec2 f() { return flag; }",
                &bools,
                &decl_types,
                true,
                "bvec2",
                &headers
            ),
            "bvec2 f() { return bvec2(flag); }"
        );
        let headers3 = [(0usize, true, "bvec3", "bool3".to_string())];
        assert_eq!(
            bool_rvalue_conversion(
                "bool3 f() { return bool3(flag, true, false); }",
                &bools,
                &decl_types,
                true,
                "bvec3",
                &headers3
            ),
            "bool3 f() { return bool3(flag, true, false); }"
        );
        let headersv = [(0usize, false, "vec3", "vec3".to_string())];
        assert_eq!(
            bool_rvalue_conversion(
                "vec3 f() { return vec3 (1.0, 2.0, 0.0); }",
                &bools,
                &decl_types,
                false,
                "vec3",
                &headersv
            ),
            "vec3 f() { return vec3 (1.0, 2.0, 0.0); }"
        );
        // (8) An unterminated trailing block-comment opener survives a
        // const rewrite built from the comment-stripped segment.
        let out = fixup_hlsl_source(
            "uniform float u_x;\nconst float k = u_x; /* dangling\nfloat y = 1.0;\n",
        );
        assert!(out.contains("#define k (u_x)"), "{out}");
        assert!(out.contains("/* dangling"), "{out}");
        // (9) Renames after an earlier lengthening rename still skip
        // struct-field declarations at their original positions.
        let out = localize_fragment_varyings(
            "",
            "varying vec4 v_A;\nvarying vec4 v_B;\nvoid main() { v_A = v_B; v_B = v_A; } struct S { vec4 v_B; }\n",
        );
        assert!(out.contains("struct S { vec4 v_B; }"), "{out}");
        assert!(out.contains("tp_local_v_B"), "{out}");
        // (10) A grouped continuator inherits the `out` qualifier.
        let out = localize_fragment_varyings(
            "",
            "varying vec4 v_B;\nvoid tweak(out vec4 a, b) {}\nvoid main() { tweak(x, v_B); }\n",
        );
        assert!(out.contains("tp_local_v_B"), "{out}");
        // (11) Integral-preserving builtins only flip the decl when the
        // argument requires float; int arguments and always-float
        // builtins keep/flip respectively.
        let out = fixup_hlsl_source(
            "int n;\nfloat f;\nvoid main() { int a = abs(n); int b = abs(f); int c = step(0.5, f); }\n",
        );
        assert!(out.contains("int a = abs(n);"), "{out}");
        assert!(!out.contains("float a = abs(n);"), "{out}");
        assert!(out.contains("float b = abs(f);"), "{out}");
        assert!(out.contains("float c = step(0.5, f);"), "{out}");
    }

    #[test]
    fn round40_compat_vector_widths_struct_fields_and_location_rules() {
        // (8) Struct fields never record widths (named, anonymous,
        // grouped, mid-line), never conflict-cancelling a real variable.
        for src in [
            "struct S { vec4 v; };\nvec2 v;\n",
            "struct S { vec4 v; };\nvec2 v;\nvoid main() { vec2 w = v; }\n",
            "struct { vec4 v; } s;\nvec2 v;\n",
            "struct S {\n vec2 a, b;\n};\nvec4 a;\nvec3 b;\n",
            "struct S { vec4 v; }\nvec2 v;\n",
        ] {
            let widths = vector_widths(src);
            // The real variable keeps its width (the field must neither
            // shadow it nor conflict-cancel it away).
            if src.contains("vec2 v;") || src.contains("vec2 v;\n") {
                assert_eq!(widths.get("v"), Some(&2), "{src:?} -> {widths:?}");
            }
            if src.contains("vec4 a;") {
                assert_eq!(widths.get("a"), Some(&4), "{src:?} -> {widths:?}");
                assert_eq!(widths.get("b"), Some(&3), "{src:?} -> {widths:?}");
            }
        }
        // (12) Non-decimal locations (macro/hex/expr/overflow) are never
        // parsed from a leading digit run; pure decimal parses checked.
        assert_eq!(layout_location_value("layout(location = 3) "), Some(3));
        assert_eq!(layout_location_value("layout(location = -2) "), Some(-2));
        assert_eq!(layout_location_value("layout(location = 0x10) "), None);
        assert_eq!(layout_location_value("layout(location = FOO) "), None);
        assert_eq!(layout_location_value("layout(location = 1 + 2) "), None);
        assert_eq!(
            layout_location_value("layout(location = 99999999999999999999999) "),
            None
        );
        // (11) Grouped-split continuators advance by array elements:
        // `v_A[4]` (vec4) occupies locations 0..3, so `v_B` lands at 4.
        let out = localize_fragment_varyings(
            "varying vec4 v_A[4];\nvarying vec2 v_B;\n",
            "layout(location = 0) varying vec2 v_A[4], v_B;\nvoid main() { v_B = v_A[0].xy; }\n",
        );
        assert!(out.contains("location = 4"), "{out}");
        // (12) A non-decimal location keeps the grouped declaration
        // verbatim (no split-location emit).
        let out = localize_fragment_varyings(
            "varying vec4 v_A;\nvarying vec2 v_B;\n",
            "layout(location = FOO) varying vec2 v_A, v_B;\nvoid main() { v_B = v_A.xy; }\n",
        );
        assert!(out.contains("layout(location = FOO)"), "{out}");
        assert!(out.contains("v_A, v_B"), "{out}");
    }

    #[test]
    fn round41_wrapped_const_split_headers_struct_instances_matrix_for() {
        // (9) Wrapped const declarations convert like same-line ones.
        let out = fixup_hlsl_source("uniform float u_x;\nconst float k =\n u_x;\nfloat y = k;\n");
        assert!(out.contains("#define k (u_x)"), "{out}");
        assert!(!out.contains("const float k"), "{out}");
        let out = fixup_hlsl_source(
            "uniform float u_x;\nvoid main() { const float k =\n u_x; float y = k; }\n",
        );
        assert!(out.contains("float k = u_x;"), "{out}");
        assert!(!out.contains("#define k"), "{out}");
        // (10) Split function headers type returns like same-line ones.
        let same = fixup_hlsl_source("float getW() { vec4 h; return !h; }\n");
        for src in [
            "float\ngetW()\n{\n vec4 h;\n return !h;\n}\n",
            "float getW\n()\n{\n vec4 h;\n return !h;\n}\n",
            "float getW(\n)\n{\n vec4 h;\n return !h;\n}\n",
        ] {
            let out = fixup_hlsl_source(src);
            assert!(out.contains("return float(!bool(h));"), "{src:?} -> {out}");
        }
        assert!(same.contains("return float(!bool(h));"), "{same}");
        // Bool split header: `return !h` converts bool-typed (negation
        // through `bool(...)` only, never the float family wrap).
        let out = fixup_hlsl_source("bool\ngetF()\n{\n vec4 h;\n return !h;\n}\n");
        assert!(out.contains("return !bool(h);"), "{out}");
        assert!(!out.contains("float(!bool(h))"), "{out}");
        // (11) Instances at the definition (named + anonymous) record
        // their struct type; nested anonymous fields resolve.
        let out = fixup_hlsl_source(
            "bool flag;\nstruct S { bool valid; float v; } s;\nvoid main() { s.v = flag; s.valid = flag; }\n",
        );
        assert!(out.contains("s.v = float(flag);"), "{out}");
        assert!(out.contains("s.valid = flag;"), "{out}");
        let out = fixup_hlsl_source(
            "bool flag;\nstruct { bool valid; float v; } a;\nvoid main() { a.v = flag; a.valid = flag; }\n",
        );
        assert!(out.contains("a.v = float(flag);"), "{out}");
        assert!(out.contains("a.valid = flag;"), "{out}");
        let out = fixup_hlsl_source(
            "bool flag;\nstruct S { struct { bool valid; float v; } inner; } s;\nvoid main() { s.inner.v = flag; s.inner.valid = flag; }\n",
        );
        assert!(out.contains("s.inner.v = float(flag);"), "{out}");
        assert!(out.contains("s.inner.valid = flag;"), "{out}");
        // (12) Matrix indexed columns truncate at the column width.
        let out = fixup_hlsl_source(
            "mat4 m;\nvoid main() { vec2 v = m[1]; float x = m[2]; vec4 w = m[0]; float y = m[1][2]; }\n",
        );
        assert!(out.contains("m[1].xy"), "{out}");
        assert!(out.contains("m[2].x"), "{out}");
        assert!(out.contains("w = m[0];"), "{out}");
        assert!(out.contains("y = m[1][2];"), "{out}");
        // (13) Grouped for-init later declarator without initializer
        // still joins the condition wrapping.
        let out = for_loop_int_bounds("for (int i = lo, j; i <= hi && j <= hj; i++) {}");
        assert!(out.contains("j <= int(hj)"), "{out}");
        assert!(out.contains("int i = int(lo), j;"), "{out}");
    }

    #[test]
    fn round48_compat_shadow_restore_known_width_localize_and_struct_ctor() {
        // (1) skip_shadow_quals: varying/attribute are storage quals.
        assert_eq!(skip_shadow_quals("varying vec2 v"), "vec2 v");
        assert_eq!(skip_shadow_quals("attribute vec2 v"), "vec2 v");
        assert_eq!(skip_shadow_quals("flat varying vec2 v"), "vec2 v");
        let active: HashSet<String> = ["flag".to_string()].into_iter().collect();
        let known: HashSet<String> = HashSet::new();
        let mut state = ShadowBraceState::default();
        let found = shadow_decl_names("varying vec2 flag;", &active, &known, &mut state);
        assert_eq!(found, vec!["flag".to_string()]);
        let found = shadow_decl_names("attribute vec2 flag;", &active, &known, &mut state);
        assert_eq!(found, vec!["flag".to_string()]);
        // (2) Unterminated tail after a struct close does not consume
        // the declarator-list flag (declarators on the next line).
        let active: HashSet<String> = ["k".to_string(), "m".to_string()].into_iter().collect();
        let known: HashSet<String> = ["S".to_string()].into_iter().collect();
        let mut state = ShadowBraceState::default();
        let _ = shadow_decl_names("struct S { float x; }", &active, &known, &mut state);
        let found = shadow_decl_names("k, m;", &active, &known, &mut state);
        assert!(found.contains(&"k".to_string()), "{found:?}");
        assert!(found.contains(&"m".to_string()), "{found:?}");
        // (3) macro_defined_active conditional snapshots: each branch
        // (and the code after #endif) sees the pre-#if active set.
        let mut active: HashSet<String> = HashSet::new();
        let mut in_block = false;
        let mut braces = ShadowBraceState::default();
        let out = undef_shadowed_macros_from(
            "#define FOO 1\n#if X\nfloat FOO;\n#else\nfloat FOO;\n#endif\nfloat FOO;",
            &mut active,
            &HashSet::new(),
            &mut in_block,
            &mut braces,
        );
        assert_eq!(out.matches("#undef FOO").count(), 3, "{out}");
        let mut active: HashSet<String> = HashSet::new();
        let mut in_block = false;
        let mut braces = ShadowBraceState::default();
        let out = undef_shadowed_macros_from(
            "#if X\n#define BAR 1\n#endif\nfloat BAR;",
            &mut active,
            &HashSet::new(),
            &mut in_block,
            &mut braces,
        );
        assert!(!out.contains("#undef BAR"), "branch define leaked: {out}");
        // (4) known_call_width: a prefix-nondigit callee falls through
        // to its recorded width (truncate still applies).
        let widths: HashMap<String, usize> = [
            ("floatWide".to_string(), 4usize),
            ("intense".to_string(), 2usize),
        ]
        .into_iter()
        .collect();
        let t1 = truncate_operands_typed(
            "floatWide(x)",
            2,
            &widths,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(t1, "floatWide(x).xy", "{t1}");
        let t2 = truncate_operands_typed(
            "intense(x)",
            1,
            &widths,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(t2, "intense(x).x", "{t2}");
        // (5) Localize varyings: comment-tolerant declaration scans
        // (comment between tokens, comment-led, vertex-side comment).
        let out = localize_fragment_varyings(
            "",
            "varying /*c*/ vec2 v_P;\nvoid main() { v_P = vec2(1.0); }\n",
        );
        assert!(out.contains("tp_local_v_P"), "{out}");
        let out = localize_fragment_varyings(
            "varying /*c*/ vec4 v_R;\n",
            "varying vec2 v_R;\nvoid main() {}\n",
        );
        assert!(out.contains("tp_local_v_R"), "{out}");
        let out = localize_fragment_varyings(
            "",
            "/*lead*/ varying vec2 v_Q;\nvoid main() { v_Q = vec2(1.0); }\n",
        );
        assert!(out.contains("tp_local_v_Q"), "{out}");
        // (6) Struct-ctor bool args convert by field position.
        let bools: HashSet<String> = ["flag".to_string()].into_iter().collect();
        let mut sf: StructFieldTypes = HashMap::new();
        sf.insert(
            "S".to_string(),
            vec![
                ("ok".to_string(), "bool".to_string()),
                ("x".to_string(), "float".to_string()),
            ],
        );
        let mut vs: StructVarTypes = HashMap::new();
        vs.insert("s".to_string(), "S".to_string());
        let out = wrap_bare_bool_operands_typed("S(flag, flag)", &bools, "float", &sf, &vs);
        assert_eq!(out, "S(flag, float(flag))", "{out}");
        let out = fixup_hlsl_source(
            "bool flag;\nstruct S { float x; bool ok; };\nvoid main() { S s = S(flag, flag); }\n",
        );
        assert!(out.contains("S(float(flag), flag)"), "{out}");
    }
}

#[cfg(test)]
mod round52_tests {
    use super::*;

    #[test]
    fn round52_bracket_pass_bitwise_and_unary_operators() {
        assert_eq!(
            wrap_bool_producing_bracket_indices("arr[a & b]"),
            "arr[int(a & b)]"
        );
        assert_eq!(
            wrap_bool_producing_bracket_indices("arr[a | b]"),
            "arr[int(a | b)]"
        );
        assert_eq!(
            wrap_bool_producing_bracket_indices("arr[a ^ b]"),
            "arr[int(a ^ b)]"
        );
        assert_eq!(
            wrap_bool_producing_bracket_indices("arr[!a]"),
            "arr[int(!a)]"
        );
        // End-to-end: the bracket wrap and the negate pass compose to a
        // single int conversion (no int(int(...)) double wrap).
        let out = fixup_hlsl_source("x = arr[!i];\n");
        assert!(out.contains("arr[int(!bool(i))]"), "{out}");
        assert!(!out.contains("int(int("), "{out}");
    }

    #[test]
    fn round52_is_bool_type_name_excludes_registered_structs() {
        let mut sf: StructFieldTypes = HashMap::new();
        sf.insert(
            "boolCfg".to_string(),
            vec![("ok".to_string(), "bool".to_string())],
        );
        assert!(!is_bool_type_name("boolCfg", &sf));
        assert!(is_bool_type_name("bvec2", &sf));
        assert!(is_bool_type_name("bool", &sf));
    }
}

#[cfg(test)]
mod round54_tests {
    use super::*;

    #[test]
    fn round54_float_cast_whole_arg_guard_mirror() {
        // `float(!h + 1.0)` negates only part of the cast argument:
        // the bool form alone would leave a bool arithmetic operand,
        // so the negation converts through `float(…)` itself.
        let bools: HashSet<String> = ["h".to_string()].into_iter().collect();
        let out = negate_non_bool(
            "float x = float(!h + 1.0);",
            &bools,
            None,
            "float",
            &[],
            &HashMap::new(),
        );
        assert!(out.contains("float(float(!h) + 1.0)"), "{out}");
        assert!(!out.contains("float(!h + 1.0)"), "{out}");
        // Whole-arg negation keeps the single enclosing conversion.
        let out = negate_non_bool(
            "float x = float(!h);",
            &bools,
            None,
            "float",
            &[],
            &HashMap::new(),
        );
        assert!(out.contains("float(!h)"), "{out}");
        assert!(!out.contains("float(float(!h))"), "{out}");
    }

    #[test]
    fn round54_bare_bool_index_indexed_chains() {
        // Indexed intermediates resolve through the struct tables:
        // `s.items[0].ok` (array of structs), `s.flags[i]` (bool
        // array field) and `flags[i]` (bool array) are bare bool
        // indices; a float array element is not.
        let bools: HashSet<String> = ["flags".to_string()].into_iter().collect();
        let mut sf: StructFieldTypes = HashMap::new();
        sf.insert(
            "Item".to_string(),
            vec![("ok".to_string(), "bool".to_string())],
        );
        sf.insert(
            "Bag".to_string(),
            vec![
                ("items".to_string(), "Item".to_string()),
                ("flags".to_string(), "bool".to_string()),
                ("vals".to_string(), "float".to_string()),
            ],
        );
        let mut vs: StructVarTypes = HashMap::new();
        vs.insert("b".to_string(), "Bag".to_string());
        assert!(is_bare_bool_index(
            "b.items[0].ok",
            &bools,
            &sf,
            &vs,
            &HashMap::new()
        ));
        assert!(is_bare_bool_index(
            "b.flags[i]",
            &bools,
            &sf,
            &vs,
            &HashMap::new()
        ));
        assert!(is_bare_bool_index(
            "flags[i]",
            &bools,
            &sf,
            &vs,
            &HashMap::new()
        ));
        assert!(!is_bare_bool_index(
            "b.vals[i]",
            &bools,
            &sf,
            &vs,
            &HashMap::new()
        ));
        assert!(!is_bare_bool_index(
            "b.items[0]",
            &bools,
            &sf,
            &vs,
            &HashMap::new()
        ));
        let out = wrap_bool_producing_bracket_indices_typed(
            "arr[b.items[0].ok]",
            &bools,
            &sf,
            &vs,
            &HashMap::new(),
        );
        assert_eq!(out, "arr[int(b.items[0].ok)]");
    }

    #[test]
    fn round54_alias_return_resolution_and_struct_var_canonical() {
        // Typedef-alias returns type by their canonical spelling:
        // a `myb` (bool) return keeps `!h` bool; a split alias
        // header (`mbv\nf()`) keeps the `bvec2` cast family.
        let out = fixup_hlsl_source("typedef bool myb;\nmyb f() { return !h; }\n");
        assert!(out.contains("return !bool(h);"), "{out}");
        let headers = fn_header_types(
            "mbv g() { return v; }",
            None,
            &HashMap::new(),
            &["mbv".to_string()].into_iter().collect(),
            &HashMap::from([("mbv".to_string(), "bvec2".to_string())]),
        );
        assert_eq!(headers.len(), 1, "{headers:?}");
        assert!(headers[0].1, "{headers:?}");
        assert_eq!(headers[0].2, "bvec2");
        assert_eq!(headers[0].3, "mbv");
        // Struct vars declared through an alias record the canonical
        // struct type: member access types by `S`'s fields.
        let out = fixup_hlsl_source(
            "struct S { bool ok; float v; };\ntypedef S Alias;\nAlias a;\nfloat x = a.ok * 2.0;\n",
        );
        assert!(out.contains("float(a.ok)"), "{out}");
    }

    #[test]
    fn round54_localize_peek_skips_comments_and_wraps_deep() {
        // Bare `struct` header split by comment/blank lines with the
        // brace three lines down: globals still land after the
        // definition, not before it.
        let vert = "varying vec4 v_P;\nvoid main() { v_P = vec4(1.0); }\n";
        let frag = "#version 450\nstruct\n// comment\n/* block\ncomment */\nS {\n float f;\n};\nvarying vec2 v_P;\nvoid main() { v_P = vec2(1.0); }\n";
        let out = localize_fragment_varyings(vert, frag);
        let def_at = out.find("struct").expect("struct def kept");
        let global_at = out.find("tp_local").expect("localized global inserted");
        assert!(global_at > def_at, "{out}");
        assert!(out.find("S {").expect("brace kept") < global_at, "{out}");
    }

    #[test]
    fn round55_localize_peek_comment_led_and_trailing_comment_structs() {
        let vert = "varying vec4 v_P;\nvoid main() { v_P = vec4(1.0); }\n";
        // Comment-led definition on one line: the raw-text struct
        // checks never matched `/*c*/ struct …`, so globals landed
        // before the definition.
        let frag = "#version 450\n/*c*/ struct S { float f; };\nvarying vec2 v_P;\nvoid main() { v_P = vec2(1.0); }\n";
        let out = localize_fragment_varyings(vert, frag);
        let global_at = out.find("tp_local").expect("localized global inserted");
        assert!(global_at > out.find("};").expect("struct close"), "{out}");
        assert!(
            out.find("struct S {").expect("def kept") < global_at,
            "{out}"
        );
        // Trailing unterminated block comment on the bare-start
        // line: the name/brace sit after the comment closes on the
        // next line; the peek inherits the in-comment state.
        let frag = "#version 450\nstruct /* open\nstill comment */ S {\n float f;\n};\nvarying vec2 v_P;\nvoid main() { v_P = vec2(1.0); }\n";
        let out = localize_fragment_varyings(vert, frag);
        let global_at = out.find("tp_local").expect("localized global inserted");
        assert!(global_at > out.find("};").expect("struct close"), "{out}");
    }

    #[test]
    fn round55_alias_typed_decls_and_split_alias_headers() {
        // Alias-typed bool variable: the bare-bool conversion sees
        // it (bools scan resolves the alias).
        let out = fixup_hlsl_source("typedef bool myb;\nmyb flag;\nfloat x = flag * 2.0;\n");
        assert!(out.contains("float(flag)"), "{out}");
        // Alias-typed int declaration target: `int(!bool(h))`, not
        // the float form.
        let out = fixup_hlsl_source("typedef int myi;\nmyi x = !h;\n");
        assert!(out.contains("int(!bool(h))"), "{out}");
        // Split alias header (`myb\nf()`): the return stays
        // bool-typed through the pending-header path.
        let out = fixup_hlsl_source("typedef bool myb;\nmyb\nf() { return !h; }\n");
        assert!(out.contains("return !bool(h);"), "{out}");
        // Alias widths: variables and function returns declared
        // through typedef aliases record their canonical widths.
        let aliases = typedef_type_aliases("typedef vec2 v2;\ntypedef vec4 v4;\n");
        let (widths, _, _) =
            vector_and_indexed_widths_with_aliases("typedef vec2 v2;\nv2 d;\nv2 e, f;\n", &aliases);
        assert_eq!(widths.get("d"), Some(&2), "{widths:?}");
        assert_eq!(widths.get("e"), Some(&2), "{widths:?}");
        assert_eq!(widths.get("f"), Some(&2), "{widths:?}");
        let fw = vector_returning_fn_widths_with_aliases(
            "typedef vec4 v4;\nv4 getW() { return vec4(1.0); }\n",
            &aliases,
        );
        assert_eq!(fw.get("getW"), Some(&4), "{fw:?}");
        let sc = scalar_returning_fn_names_with_aliases(
            "typedef float myf;\nmyf getS() { return 1.0; }\n",
            &typedef_type_aliases("typedef float myf;\n"),
        );
        assert!(sc.contains("getS"), "{sc:?}");
    }

    #[test]
    fn round56_alias_threading_and_bool_matrix_cancel() {
        // Alias-typed declaration truncates by its canonical width.
        let out = fixup_hlsl_source("typedef vec3 MyV;\nvec4 wide;\nMyV c = wide;\n");
        assert!(out.contains("wide.xyz"), "{out}");
        // Alias-typed sampled declaration truncates the sample.
        let out = fixup_hlsl_source("typedef vec3 MyV;\nMyV c = texture(s, uv);\n");
        assert!(out.contains("texture(s, uv).xyz"), "{out}");
        // Alias int declaration from a float builtin flips to float.
        let out = fixup_hlsl_source("typedef int MyI;\nMyI x = step(a, b);\n");
        assert!(out.contains("float x = step(a, b)"), "{out}");
        // Unsized-array alias through an alias type becomes a define.
        let out = fixup_hlsl_source("typedef float myf;\nfloat u_arr[4];\nmyf w[] = u_arr;\n");
        assert!(out.contains("#define w u_arr"), "{out}");
        assert!(!out.contains("myf w[]"), "{out}");
        // Preamble-name function through an alias return gets #undef.
        let out = fixup_hlsl_source("typedef float myf;\nmyf log10(float x) { return x; }\n");
        assert!(out.contains("#undef log10"), "{out}");
        // For-loop alias init types convert bounds (canonical conv,
        // authored alias token kept).
        let aliases: HashMap<String, String> = [("myint".to_string(), "int".to_string())]
            .into_iter()
            .collect();
        let decl_types: HashMap<String, &'static str> = HashMap::new();
        let out =
            for_loop_int_bounds_typed("for (myint i = lo; i <= hi; i++) {}", &decl_types, &aliases);
        assert!(out.contains("myint i = int(lo)"), "{out}");
        assert!(out.contains("i <= int(hi)"), "{out}");
        let out = for_loop_int_bounds_typed(
            "myint i; for (i = lo; i <= hi; i++) {}",
            &decl_types,
            &aliases,
        );
        assert!(out.contains("i = int(lo)"), "{out}");
        assert!(out.contains("i <= int(hi)"), "{out}");
        // Bool-cancel: a matrix shadow in a non-square/alias spelling
        // cancels bool typing (negation converts), a plain bool does
        // not. Control first:
        let out = fixup_hlsl_source("bool flag;\nfloat y = !flag;\n");
        assert!(out.contains("float(!flag)"), "{out}");
        for shadow in [
            "bool2x3 flag;",
            "mat2x3 flag;",
            "float3x3 flag;",
            "bmat3 flag;",
        ] {
            let src = format!("bool flag;\n{shadow}\nfloat y = !flag;\n");
            let out = fixup_hlsl_source(&src);
            assert!(
                out.contains("float(!bool(flag))"),
                "shadow {shadow} must cancel bool typing: {out}"
            );
        }
        let out = fixup_hlsl_source("typedef mat3 MyM;\nbool flag;\nMyM flag;\nfloat y = !flag;\n");
        assert!(out.contains("float(!bool(flag))"), "{out}");
    }
}
