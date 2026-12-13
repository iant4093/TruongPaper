//! Minimal JSON value + parser used by the shader preprocessor (`// [COMBO]` / uniform comment
//! metadata) and the particle system (`particles/*.json`).
//!
//! NOTE: the scene loaders were written against `serde_json::Value`, but `serde`/`serde_json` are
//! not dependencies of `truongpaper-renderer`. This module mirrors the small subset of the
//! `serde_json::Value` API the spec code relies on (`get`, `as_str`, `as_f64`, `as_i64`, `as_u64`).
//! If `serde_json` is later added to this crate, this module can be replaced by `serde_json::Value`.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Value {
    #[default]
    Null,
    Bool(bool),
    Number(f64),
    /// A plain-integer lexeme whose magnitude exceeds 2^53 (where f64 stops being
    /// exact), kept verbatim so serialization round-trips it losslessly. The f64 is
    /// the nearest double (for `as_f64`); `as_i64`/`as_u64` parse the lexeme exactly.
    BigNumber(f64, String),
    String(String),
    Array(Vec<Value>),
    /// Insertion-ordered key/value pairs. Lookups return the last duplicate (like `serde_json`).
    Object(Vec<(String, Value)>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonError {
    pub message: String,
    pub offset: usize,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON error at byte {}: {}", self.offset, self.message)
    }
}

impl std::error::Error for JsonError {}

impl Value {
    /// Parses a complete JSON document (trailing whitespace allowed).
    pub fn parse(src: &str) -> Result<Value, JsonError> {
        // Leading UTF-8 BOMs (common in WE effect/material/particle
        // files) are stripped here so every `from_json_str` entry point
        // accepts them, mirroring the scene lenient path. Repeated BOMs
        // strip too (`trim_start_matches`), unbounded like we-formats.
        let src = src.trim_start_matches('\u{FEFF}');
        let mut p = Parser {
            bytes: src.as_bytes(),
            pos: 0,
            depth: 0,
        };
        p.skip_ws();
        let v = p.parse_value()?;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return Err(p.err("trailing characters"));
        }
        Ok(v)
    }

    /// Lenient scene-document parse sharing `parse_scene_json`'s
    /// preprocessing (in `truongpaper-we-formats`): a leading BOM is
    /// stripped, and on failure numeric literals overflowing f64 are
    /// clamped to a finite same-sign literal (`±1e308`) and the parse
    /// retried — the same retry the typed scene parse performs, so the
    /// raw tree (camera objects, `general`, animations) resolves from
    /// exactly the documents the typed parse accepts instead of
    /// silently falling back to defaults over one BOM or one huge
    /// scalar.
    pub fn parse_scene_lenient(src: &str) -> Result<Value, JsonError> {
        let text = src.trim_start_matches('\u{FEFF}');
        match Self::parse(text) {
            Ok(v) => Ok(v),
            Err(e) => {
                // Mirror the typed parser's salvage retry: separator-
                // position FEFFs (outside strings) are stripped on the
                // clamped text too, so a nested BOM neither fails the
                // retry nor drops its containing member in salvage.
                let clamped = strip_feff_outside_strings(&clamp_out_of_range_numbers(text));
                match Self::parse(&clamped) {
                    Ok(v) => Ok(v),
                    // Member-drop salvage mirroring the typed scene
                    // parser (`parse_value_first` in truongpaper-we-formats):
                    // one deep/invalid top-level member must not lose the
                    // whole raw tree (camera/general/animation resolution)
                    // when the typed parse already accepted the document
                    // by dropping that member.
                    Err(_) => salvage_top_level_members(&clamped).ok_or(e),
                }
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(entries) => entries.iter().rev().find(|(k, _)| k == key).map(|e| &e.1),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Number(n) | Value::BigNumber(n, _) => Some(*n),
            _ => None,
        }
    }

    /// `Some` only for integral numbers within `i64` range (matches `serde_json` semantics).
    /// Bounds are strict (`< 2^63`): `i64::MAX as f64` rounds to 2^63, so a `<=` check would
    /// accept 2^63 and saturate to `i64::MAX` instead of returning `None`.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Number(n)
                if n.fract() == 0.0
                    && *n >= -9223372036854775808.0_f64
                    && *n < 9223372036854775808.0_f64 =>
            {
                Some(*n as i64)
            }
            // Exact from the lexeme (the f64 may have rounded past 2^53).
            Value::BigNumber(_, lexeme) => {
                lexeme_to_i128(lexeme).and_then(|v| i64::try_from(v).ok())
            }
            _ => None,
        }
    }

    /// `Some` only for non-negative integral numbers within `u64` range (strict `< 2^64`).
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::Number(n)
                if n.fract() == 0.0 && *n >= 0.0 && *n < 18446744073709551616.0_f64 =>
            {
                Some(*n as u64)
            }
            Value::BigNumber(_, lexeme) => {
                lexeme_to_i128(lexeme).and_then(|v| u64::try_from(v).ok())
            }
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn is_object(&self) -> bool {
        matches!(self, Value::Object(_))
    }

    /// Serializes to compact JSON. Non-finite numbers become `null`. Besides the mandatory
    /// escapes, `<`, `>`, `&`, U+2028 and U+2029 are written as `\uXXXX` so the output is safe to
    /// embed in a `<script>` block or in JavaScript passed to `evaluate_script`.
    pub fn to_json_string(&self) -> String {
        let mut out = String::new();
        write_value(&mut out, self);
        out
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_json_string())
    }
}

/// Exact integer value of a JSON number lexeme (plain, fraction or exponent form),
/// when it is integral and fits in `i128`. `None` for non-integral values and for
/// magnitudes beyond `i128` (which are certainly beyond `i64`/`u64` too).
fn lexeme_to_i128(lexeme: &str) -> Option<i128> {
    let (sign, rest) = match lexeme.strip_prefix('-') {
        Some(r) => (-1i128, r),
        None => (1i128, lexeme.strip_prefix('+').unwrap_or(lexeme)),
    };
    let (mantissa, exp) = match rest.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().ok()?),
        None => (rest, 0),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if int_part.is_empty()
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut digits: String = format!("{int_part}{frac_part}");
    let exp10 = exp.checked_sub(frac_part.len() as i32)?;
    // Strip leading zeros; an all-zero mantissa is exactly 0 regardless of exponent.
    let trimmed: String = digits.trim_start_matches('0').to_string();
    if trimmed.is_empty() {
        return Some(0);
    }
    digits = trimmed;
    if exp10 >= 0 {
        let zeros = exp10 as usize;
        // i128 holds at most 39 significant digits; more is out of range either way.
        if digits.len() + zeros > 39 {
            return None;
        }
        for _ in 0..zeros {
            digits.push('0');
        }
    } else {
        let need = (-exp10) as usize;
        if need >= digits.len() {
            return None;
        }
        if !digits[digits.len() - need..].bytes().all(|b| b == b'0') {
            return None;
        }
        digits.truncate(digits.len() - need);
    }
    let magnitude: i128 = digits.parse().ok()?;
    Some(sign * magnitude)
}

/// Raw `(key, value)` spans of a top-level JSON object, string- and
/// nesting-aware (iterative). `None` when the text is not a
/// well-formed-enough object for span extraction (mirrors
/// `top_level_object_members` in truongpaper-we-formats).
fn top_level_object_members(json: &str) -> Option<Vec<(&str, &str)>> {
    let bytes = json.as_bytes();
    // Separator whitespace: ASCII whitespace plus a stray U+FEFF BOM
    // (EF BB BF) — a BOM in any separator position (leading, after a
    // comma/colon, before the closing brace) used to fail the whole
    // span extraction and with it the salvage parse.
    let skip_ws = |mut i: usize| loop {
        if i + 3 <= bytes.len() && bytes[i..i + 3] == [0xEF, 0xBB, 0xBF] {
            i += 3;
        } else if i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        } else {
            return i;
        }
    };
    let scan_string = |start: usize| -> Option<usize> {
        let mut i = start + 1;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            i += 1;
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                return Some(i);
            }
        }
        None
    };
    let trailing_is_whitespace = |from: usize| {
        let mut i = from;
        while i < bytes.len() {
            if i + 3 <= bytes.len() && bytes[i..i + 3] == [0xEF, 0xBB, 0xBF] {
                i += 3;
            } else if matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r') {
                i += 1;
            } else {
                return false;
            }
        }
        true
    };
    let mut i = skip_ws(0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    let mut members = Vec::new();
    loop {
        i = skip_ws(i);
        match bytes.get(i) {
            Some(b'}') => return trailing_is_whitespace(i + 1).then_some(members),
            Some(b'"') => {}
            _ => return None,
        }
        let key_end = scan_string(i)?;
        let key = &json[i..key_end];
        i = skip_ws(key_end);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(i + 1);
        let value_start = i;
        let mut depth = 0usize;
        let mut value_end = None;
        while i < bytes.len() {
            match bytes[i] {
                b'"' => {
                    i = scan_string(i)?;
                }
                b'{' | b'[' => {
                    depth += 1;
                    i += 1;
                }
                b'}' | b']' => {
                    if depth == 0 {
                        value_end = Some(i);
                        break;
                    }
                    depth -= 1;
                    i += 1;
                }
                b',' if depth == 0 => {
                    value_end = Some(i);
                    break;
                }
                _ => i += 1,
            }
        }
        let value_end = value_end.or((i >= bytes.len()).then_some(i))?;
        // `trim` does not strip U+FEFF (not Unicode whitespace): a BOM
        // between the value and its comma (`123<BOM>,`) was retained in
        // the salvaged span and failed the member parse. Trim FEFF at
        // the span end first, then whitespace again (mirrors the typed
        // salvage in `scene_schema`).
        let mut raw_value = json[value_start..value_end].trim();
        // Alternate FEFF/whitespace trailing trims until stable: a
        // BOM-ws-BOM tail (`123<BOM> <BOM>,`) needs a second pass —
        // the first FEFF trim exposes whitespace whose trim in turn
        // exposes the earlier BOM, which a single pass retained.
        loop {
            let next = raw_value.trim_end_matches('\u{FEFF}').trim_end();
            if next.len() == raw_value.len() {
                break;
            }
            raw_value = next;
        }
        members.push((key, raw_value));
        i = skip_ws(value_end);
        match bytes.get(i) {
            Some(b',') => i += 1,
            Some(b'}') => return trailing_is_whitespace(i + 1).then_some(members),
            _ => return None,
        }
    }
}

/// Replaces unpaired-surrogate `\uXXXX` escapes inside strings with the
/// `\uFFFD` escape — exactly the substitution this parser itself makes
/// (see `parse_string`), but applied to the raw text so a probe or
/// assembled document built from it is also accepted by parsers that
/// reject lone surrogates (the `serde_json` typed salvage probe): an
/// unpaired surrogate in a member used to drop the whole member from
/// the typed parse while the raw parse kept it (as U+FFFD), so typed
/// defaults diverged. Valid surrogate pairs pass through untouched,
/// and a high surrogate followed by a non-low escape is replaced alone
/// (the following escape is then scanned on its own, mirroring
/// `parse_string`).
fn sanitize_unpaired_surrogates(text: &str) -> String {
    let bytes = text.as_bytes();
    let hex4 = |at: usize| -> Option<u32> {
        let s = text.get(at..at + 4)?;
        s.bytes()
            .all(|b| b.is_ascii_hexdigit())
            .then(|| u32::from_str_radix(s, 16).ok())
            .flatten()
    };
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if !in_string {
            let ch_len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            out.push_str(&text[i..i + ch_len]);
            if b == b'"' {
                in_string = true;
            }
            i += ch_len;
            continue;
        }
        if b == b'\\' && bytes.get(i + 1) == Some(&b'u') {
            if let Some(cp) = hex4(i + 2) {
                let escape = &text[i..i + 6];
                if (0xD800..0xDC00).contains(&cp) {
                    // High surrogate: valid only paired with an
                    // immediately following low-surrogate escape.
                    let paired = bytes.get(i + 6) == Some(&b'\\')
                        && bytes.get(i + 7) == Some(&b'u')
                        && hex4(i + 8).is_some_and(|lo| (0xDC00..0xE000).contains(&lo));
                    if paired {
                        out.push_str(escape);
                        out.push_str(&text[i + 6..i + 12]);
                        i += 12;
                    } else {
                        out.push_str("\\uFFFD");
                        i += 6;
                    }
                    continue;
                }
                if (0xDC00..0xE000).contains(&cp) {
                    out.push_str("\\uFFFD");
                    i += 6;
                    continue;
                }
                out.push_str(escape);
                i += 6;
                continue;
            }
        }
        // Copy the (possibly multibyte) char verbatim, honouring `\"`.
        let ch_len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        let ch = &text[i..i + ch_len];
        out.push_str(ch);
        if b == b'"' {
            in_string = false;
        }
        i += ch_len;
        // Skip the escaped char after a backslash so `\"` / `\\u` cannot
        // be misread as a string end or a `\u` escape start.
        if b == b'\\' && i < bytes.len() {
            let esc_len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            out.push_str(&text[i..i + esc_len]);
            i += esc_len;
        }
    }
    out
}

/// Maximum bracket nesting depth of a JSON text fragment outside
/// strings (scalar fragments are depth 0), counted like the parser's
/// `enter` steps. Used to check a salvaged member's depth in its
/// assembled document without the probe wrapper's extra levels.
fn json_value_depth(text: &str) -> usize {
    let mut depth = 0usize;
    let mut max_depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for b in text.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => {
                in_string = true;
            }
            b'[' | b'{' => {
                depth += 1;
                max_depth = max_depth.max(depth);
            }
            b']' | b'}' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    max_depth
}

/// Assembles a document from the top-level members of `json` whose own
/// value parses (in assembled shape), dropping the rest — the member-drop
/// salvage of the typed scene parser. Duplicate keys account by decoded
/// key, last span wins (a dropped last span drops its earlier duplicates
/// too), mirroring `parse_value_first`.
fn salvage_top_level_members(json: &str) -> Option<Value> {
    let members = top_level_object_members(json)?;
    let decoded_key = |key: &str| -> String {
        match Value::parse(key) {
            Ok(Value::String(s)) => s,
            _ => key.to_string(),
        }
    };
    let mut last_span: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (idx, (key, _)) in members.iter().enumerate() {
        last_span.insert(decoded_key(key), idx);
    }
    let mut kept = String::from("{");
    let mut first = true;
    for (idx, (key, raw)) in members.iter().enumerate() {
        if last_span.get(&decoded_key(key)) != Some(&idx) {
            continue;
        }
        // Sanitize unpaired surrogates pre-probe (and in the assembled
        // text) so the probe and the kept spans agree with a strict
        // parser's reading — the typed `serde_json` salvage probe drops
        // a member carrying one, while this parser keeps it as U+FFFD.
        let clean_key = sanitize_unpaired_surrogates(key);
        let clean_raw = sanitize_unpaired_surrogates(raw);
        // Probe the raw value alone (plus the key), then check the
        // assembled depth separately: wrapping in `[{key:raw}]` added
        // two enclosing levels, so a member whose assembled depth is
        // exactly `MAX_DEPTH` (127) read as 129-ish to the probe and
        // was dropped despite fitting the assembled document. The
        // assembled document adds one level (the outer object) over
        // the value's own nesting.
        //
        // The probe verdict must match the assembled form for BOMs:
        // `Value::parse` strips a leading FEFF standalone, but
        // assembled mid-document a BOM is not JSON whitespace and the
        // assembled parse fails — keeping such a member verbatim lost
        // every sibling (`salvage … None`), not just this member.
        // Reject BOM-prefixed spans here so only that member drops.
        let probe_ok = !clean_raw.starts_with('\u{FEFF}')
            && !clean_key.starts_with('\u{FEFF}')
            && Value::parse(&clean_raw).is_ok()
            && Value::parse(&clean_key).is_ok()
            && json_value_depth(&clean_raw) + 1 <= MAX_DEPTH;
        if probe_ok {
            if !first {
                kept.push(',');
            }
            first = false;
            kept.push_str(&clean_key);
            kept.push(':');
            kept.push_str(&clean_raw);
        }
    }
    kept.push('}');
    Value::parse(&kept).ok()
}

/// Strips U+FEFF bytes outside string literals (mirrors
/// `strip_feff_outside_strings` in `truongpaper-we-formats`): a FEFF
/// inside a string is data and is preserved verbatim.
fn strip_feff_outside_strings(text: &str) -> String {
    if !text.contains('\u{FEFF}') {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(text.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        if in_string {
            out.push(bytes[i]);
            if escaped {
                escaped = false;
            } else if bytes[i] == b'\\' {
                escaped = true;
            } else if bytes[i] == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_string = true;
            out.push(b'"');
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"\xEF\xBB\xBF") {
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// Replaces f64-overflowing numeric literals outside strings with a
/// clamped finite literal of the same sign (mirrors the clamp retry in
/// `truongpaper-we-formats`' scene parsing).
fn clamp_out_of_range_numbers(json: &str) -> String {
    let bytes = json.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(json.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push(b'"');
            i += 1;
            continue;
        }
        let starts_number = b.is_ascii_digit()
            || (b == b'-' && bytes.get(i + 1).is_some_and(|n| n.is_ascii_digit()));
        if !starts_number {
            out.push(b);
            i += 1;
            continue;
        }
        let mut j = i;
        if bytes[j] == b'-' {
            j += 1;
        }
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b'.' {
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
        }
        if j < bytes.len() && (bytes[j] == b'e' || bytes[j] == b'E') {
            let mut k = j + 1;
            if k < bytes.len() && (bytes[k] == b'+' || bytes[k] == b'-') {
                k += 1;
            }
            if k < bytes.len() && bytes[k].is_ascii_digit() {
                j = k;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
            }
        }
        let token = &json[i..j];
        match token.parse::<f64>() {
            Ok(v) if v.is_finite() => out.extend_from_slice(token.as_bytes()),
            _ => out.extend_from_slice(if token.starts_with('-') {
                b"-1e308"
            } else {
                b"1e308"
            }),
        }
        i = j;
    }
    String::from_utf8(out).unwrap_or_else(|_| json.to_string())
}

fn write_value(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => write_number(out, *n),
        // Echo the original lexeme: the f64 has already lost low-order digits.
        Value::BigNumber(_, lexeme) => out.push_str(lexeme),
        Value::String(s) => write_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, item);
            }
            out.push(']');
        }
        Value::Object(entries) => {
            out.push('{');
            for (i, (k, item)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(out, k);
                out.push(':');
                write_value(out, item);
            }
            out.push('}');
        }
    }
}

fn write_number(out: &mut String, n: f64) {
    use std::fmt::Write;
    /// 2^53: integers up to this magnitude are exact in f64.
    const MAX_EXACT_INT: f64 = 9_007_199_254_740_992.0;
    if !n.is_finite() {
        out.push_str("null");
    } else if n == 0.0 && n.is_sign_negative() {
        // Preserve the sign bit: JS observes -0 via Object.is / reciprocals.
        out.push_str("-0");
    } else if n.fract() == 0.0 && n.abs() <= MAX_EXACT_INT {
        let _ = write!(out, "{}", n as i64);
    } else {
        // `Debug` gives the shortest round-trip form and switches to exponent notation for very
        // large/small magnitudes (`1e300`), both of which are valid JSON numbers.
        let _ = write!(out, "{n:?}");
    }
}

fn write_string(out: &mut String, s: &str) {
    use std::fmt::Write;
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || matches!(c, '<' | '>' | '&' | '\u{2028}' | '\u{2029}') => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Matches `serde_json`'s effective document nesting limit (127): at 128
/// the typed parse dropped a deep member the raw parse kept.
const MAX_DEPTH: usize = 127;

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl Parser<'_> {
    fn err(&self, msg: &str) -> JsonError {
        JsonError {
            message: msg.to_string(),
            offset: self.pos,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn expect_literal(&mut self, lit: &str, v: Value) -> Result<Value, JsonError> {
        if self.bytes[self.pos..].starts_with(lit.as_bytes()) {
            self.pos += lit.len();
            Ok(v)
        } else {
            Err(self.err("invalid literal"))
        }
    }

    fn parse_value(&mut self) -> Result<Value, JsonError> {
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => Ok(Value::String(self.parse_string()?)),
            Some(b't') => self.expect_literal("true", Value::Bool(true)),
            Some(b'f') => self.expect_literal("false", Value::Bool(false)),
            Some(b'n') => self.expect_literal("null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(_) => Err(self.err("unexpected character")),
            None => Err(self.err("unexpected end of input")),
        }
    }

    fn enter(&mut self) -> Result<(), JsonError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.err("nesting too deep"));
        }
        Ok(())
    }

    fn parse_object(&mut self) -> Result<Value, JsonError> {
        self.enter()?;
        self.pos += 1; // '{'
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Value::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("expected object key"));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.err("expected ':'"));
            }
            self.pos += 1;
            self.skip_ws();
            let v = self.parse_value()?;
            entries.push((key, v));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(Value::Object(entries));
                }
                _ => return Err(self.err("expected ',' or '}'")),
            }
        }
    }

    fn parse_array(&mut self) -> Result<Value, JsonError> {
        self.enter()?;
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Value::Array(items));
        }
        loop {
            self.skip_ws();
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(self.err("expected ',' or ']'")),
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u32, JsonError> {
        let s = self
            .bytes
            .get(self.pos..self.pos + 4)
            .and_then(|b| std::str::from_utf8(b).ok())
            .ok_or_else(|| self.err("truncated \\u escape"))?;
        // `from_str_radix` alone accepts a leading `+`, so `\u+123` would slip through.
        if !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(self.err("invalid \\u escape"));
        }
        let v = u32::from_str_radix(s, 16).map_err(|_| self.err("invalid \\u escape"))?;
        self.pos += 4;
        Ok(v)
    }

    fn parse_string(&mut self) -> Result<String, JsonError> {
        self.pos += 1; // opening quote
        let mut out = String::new();
        loop {
            let start = self.pos;
            while let Some(b) = self.peek() {
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.pos += 1;
            }
            // Input is a &str and we only split at ASCII bytes, so this slice is valid UTF-8.
            out.push_str(std::str::from_utf8(&self.bytes[start..self.pos]).unwrap_or(""));
            match self.peek() {
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.pos += 1;
                    let esc = self.peek().ok_or_else(|| self.err("truncated escape"))?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.parse_hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi)
                                && self.bytes[self.pos..].starts_with(b"\\u")
                            {
                                // Only an actual low surrogate (DC00..DFFF) pairs: anything
                                // else emits U+FFFD for the high half and the following
                                // escape is reprocessed on its own (never masked into a
                                // bogus astral code point).
                                let save = self.pos;
                                self.pos += 2;
                                let lo = self.parse_hex4()?;
                                if (0xDC00..0xE000).contains(&lo) {
                                    0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                                } else {
                                    self.pos = save;
                                    0xFFFD
                                }
                            } else {
                                hi
                            };
                            out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                        }
                        _ => return Err(self.err("invalid escape")),
                    }
                }
                Some(_) => return Err(self.err("control character in string")),
                None => return Err(self.err("unterminated string")),
            }
        }
    }

    fn parse_number(&mut self) -> Result<Value, JsonError> {
        // Strict JSON grammar: -?(0|[1-9]\d*)(\.\d+)?([eE][+-]?\d+)? — the old scan accepted
        // leading zeros (`01`), `1.`, `1e`, stray signs, anything `f64::parse` tolerated.
        let start = self.pos;
        let invalid = |p: &Parser<'_>| JsonError {
            message: "invalid number".to_string(),
            offset: p.pos,
        };
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(invalid(self)),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(invalid(self));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(invalid(self));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).unwrap_or("");
        let parsed: Result<f64, _> = s.parse();
        match parsed {
            Ok(v) if v.is_finite() => {
                // Integers beyond 2^53 are not exact in f64: keep the lexeme. That
                // covers plain integers (digit count/compare, sign included) and
                // exponent/fraction forms whose integral value reaches 2^53
                // (`9007199254740993e0`, `9.007199254740992e15`).
                let digits = s.strip_prefix('-').unwrap_or(s);
                let plain_beyond = !s.contains(['.', 'e', 'E'])
                    && (digits.len() > 16 || (digits.len() == 16 && digits > "9007199254740992"));
                let form_beyond = s.contains(['.', 'e', 'E'])
                    && v.fract() == 0.0
                    && v.abs() >= 9_007_199_254_740_992.0;
                if plain_beyond || form_beyond {
                    Ok(Value::BigNumber(v, s.to_string()))
                } else {
                    Ok(Value::Number(v))
                }
            }
            // Overflow (1e999) parses to ±inf: reject at the boundary instead of letting a
            // non-finite value flow into every numeric consumer downstream.
            _ => Err(JsonError {
                message: format!("invalid number '{s}'"),
                offset: start,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_documents() {
        let v = Value::parse(
            r#"{"combo":"BLEND","default":2,"f":-1.5e1,"arr":[1,"a\n\u00e9",null,true],"o":{}}"#,
        )
        .unwrap();
        assert_eq!(v.get("combo").and_then(Value::as_str), Some("BLEND"));
        assert_eq!(v.get("default").and_then(Value::as_i64), Some(2));
        assert_eq!(v.get("f").and_then(Value::as_f64), Some(-15.0));
        assert_eq!(v.get("f").and_then(Value::as_i64), Some(-15));
        assert_eq!(v.get("f").and_then(Value::as_u64), None);
        let arr = v.get("arr").and_then(Value::as_array).unwrap();
        assert_eq!(arr[1].as_str(), Some("a\né"));
        assert!(arr[2].is_null());
        assert_eq!(arr[3].as_bool(), Some(true));
    }

    #[test]
    fn serializes_round_trip_and_escapes_script_text() {
        let src = r#"{"a":[1,-2.5,1e300,true,null],"s":"q\"\\\n</script>\u2028é","o":{}}"#;
        let v = Value::parse(src).unwrap();
        let out = v.to_json_string();
        assert_eq!(
            out,
            r#"{"a":[1,-2.5,1e300,true,null],"s":"q\"\\\n\u003c/script\u003e\u2028é","o":{}}"#
        );
        assert_eq!(Value::parse(&out).unwrap(), v);
        assert_eq!(Value::Number(f64::NAN).to_string(), "null");
        assert_eq!(Value::Number(0.1).to_string(), "0.1");
    }

    #[test]
    fn big_integers_round_trip_losslessly() {
        // 9007199254740993 = 2^53 + 1 rounds to ...992 in f64.
        let v = Value::parse("[9007199254740993,-9007199254740993,9007199254740992]").unwrap();
        let out = v.to_json_string();
        assert_eq!(out, "[9007199254740993,-9007199254740993,9007199254740992]");
        let arr = v.as_array().unwrap();
        assert_eq!(arr[0].as_i64(), Some(9_007_199_254_740_993));
        assert_eq!(arr[1].as_i64(), Some(-9_007_199_254_740_993));
        assert_eq!(arr[2].as_i64(), Some(9_007_199_254_740_992));
        assert_eq!(arr[0].as_f64(), Some(9_007_199_254_740_992.0));
        assert_eq!(Value::parse(&out).unwrap(), v);
    }

    #[test]
    fn exponent_form_big_integers_keep_their_lexeme() {
        // Integral exponent/fraction forms beyond 2^53 round-trip verbatim and convert
        // exactly (including the negative side and beyond-i64 magnitudes).
        let v =
            Value::parse("[9007199254740993e0,-9007199254740993.0,1e20,9999999999999999999999]")
                .unwrap();
        let out = v.to_json_string();
        assert_eq!(
            out,
            "[9007199254740993e0,-9007199254740993.0,1e20,9999999999999999999999]"
        );
        let arr = v.as_array().unwrap();
        assert_eq!(arr[0].as_i64(), Some(9_007_199_254_740_993));
        assert_eq!(arr[1].as_i64(), Some(-9_007_199_254_740_993));
        assert_eq!(arr[1].as_u64(), None);
        assert_eq!(arr[2].as_i64(), None); // 1e20 > i64::MAX
        assert_eq!(arr[2].as_u64(), None); // 1e20 > u64::MAX too
        assert_eq!(arr[3].as_i64(), None);
        assert_eq!(arr[3].as_u64(), None);
        assert_eq!(Value::parse(&out).unwrap(), v);
    }

    #[test]
    fn exponent_big_integers_stay_exact_or_none() {
        // 1e30 and negative big integers: round-trip verbatim, exact where they
        // fit i64/u64, `None` (never a saturated f64 cast) where they do not.
        let v = Value::parse("[1e30,-1e30,-9007199254740993e0,9007199254740993]").unwrap();
        let out = v.to_json_string();
        assert_eq!(out, "[1e30,-1e30,-9007199254740993e0,9007199254740993]");
        let arr = v.as_array().unwrap();
        assert_eq!(arr[0].as_i64(), None); // 1e30 > i64::MAX
        assert_eq!(arr[0].as_u64(), None); // 1e30 > u64::MAX
        assert_eq!(arr[1].as_i64(), None);
        assert_eq!(arr[1].as_u64(), None);
        assert_eq!(arr[2].as_i64(), Some(-9_007_199_254_740_993));
        assert_eq!(arr[2].as_u64(), None);
        assert_eq!(arr[3].as_i64(), Some(9_007_199_254_740_993));
        assert_eq!(arr[3].as_u64(), Some(9_007_199_254_740_993));
        assert_eq!(Value::parse(&out).unwrap(), v);
    }

    #[test]
    fn parses_bom_prefixed_documents() {
        let v = Value::parse("\u{FEFF}{\"a\":1}").unwrap();
        assert_eq!(v.get("a").and_then(Value::as_i64), Some(1));
    }

    #[test]
    fn round29_span_extraction_skips_bom_separators() {
        // BOM in separator positions (leading / after comma / after
        // colon) is whitespace to the span extractor, not a failure.
        for (src, expected) in [
            ("\u{FEFF}{\"a\":1,\"b\":2}", 2),
            ("{\"a\":1,\u{FEFF}\"b\":2}", 2),
            ("{\"a\":\u{FEFF}1,\"b\":2}", 2),
            ("{\"a\":1}\u{FEFF}", 1),
        ] {
            let members =
                top_level_object_members(src).unwrap_or_else(|| panic!("spans for {src:?}"));
            assert_eq!(members.len(), expected, "{src:?} -> {members:?}");
        }
    }

    #[test]
    fn lenient_scene_parse_drops_one_invalid_member() {
        // One member nested past MAX_DEPTH fails the raw parse; the typed
        // parser drops that member, so the lenient raw parse must keep
        // its siblings instead of losing the whole tree.
        let deep = "[".repeat(200) + &"]".repeat(200);
        let src = format!(r#"{{"camera":{{"eye":"0 0 0"}},"bad":{deep},"general":{{}}}}"#);
        let v = Value::parse_scene_lenient(&src).unwrap();
        assert!(v.get("camera").is_some());
        assert!(v.get("general").is_some());
        assert!(v.get("bad").is_none());
        let v = Value::parse_scene_lenient(&format!("\u{FEFF}{src}")).unwrap();
        assert!(v.get("camera").is_some());
    }

    #[test]
    fn lenient_salvage_probe_accounts_for_assembled_depth() {
        // Raw value nested 126 deep assembles to exactly MAX_DEPTH
        // (127 with the outer object): the old `[{key:raw}]` probe
        // added two more levels and dropped the member.
        let deep126 = "[".repeat(126) + &"]".repeat(126);
        let src = format!(r#"{{"deep":{deep126},"b":1}}"#);
        let v = Value::parse_scene_lenient(&src).unwrap();
        assert!(v.get("deep").is_some(), "126-deep member must be kept");
        assert_eq!(v.get("b").and_then(Value::as_i64), Some(1));
        // One level deeper does not fit the assembled document: the
        // member drops, but its siblings survive the salvage.
        let deep127 = "[".repeat(127) + &"]".repeat(127);
        let src = format!(r#"{{"bad":{deep127},"b":1}}"#);
        let v = Value::parse_scene_lenient(&src).unwrap();
        assert!(v.get("bad").is_none());
        assert_eq!(v.get("b").and_then(Value::as_i64), Some(1));
    }

    #[test]
    fn round32_salvage_span_trims_bom_ws_bom_tail() {
        // (26) BOM-ws-BOM trailing tail: the first FEFF trim exposes
        // whitespace whose trim re-exposes the earlier BOM — the
        // alternating loop (not a single pass) reaches the value.
        let src = "{\"a\":123\u{FEFF} \u{FEFF},\"b\":1}";
        let v = Value::parse_scene_lenient(src).unwrap();
        assert_eq!(v.get("a").and_then(Value::as_i64), Some(123), "{v:?}");
        assert_eq!(v.get("b").and_then(Value::as_i64), Some(1));
        let src = "{\"a\":123 \u{FEFF} \u{FEFF} ,\"b\":1}";
        let v = Value::parse_scene_lenient(src).unwrap();
        assert_eq!(v.get("a").and_then(Value::as_i64), Some(123), "{v:?}");
    }

    #[test]
    fn round30_salvage_span_trims_trailing_bom() {
        // (23) A BOM between a salvaged member's value and its comma is
        // trimmed from the span end (`trim` alone keeps U+FEFF).
        let src = "{\"a\":123\u{FEFF},\"b\":1}";
        let v = Value::parse_scene_lenient(src).unwrap();
        assert_eq!(v.get("a").and_then(Value::as_i64), Some(123), "{v:?}");
        assert_eq!(v.get("b").and_then(Value::as_i64), Some(1));
    }

    #[test]
    fn rejects_malformed_input() {
        assert!(Value::parse("{\"a\":}").is_err());
        assert!(Value::parse("[1,2").is_err());
        assert!(Value::parse("1 2").is_err());
        assert!(Value::parse(&"[".repeat(500)).is_err());
    }

    #[test]
    fn rejects_non_json_number_and_escape_forms() {
        for bad in [
            "01", "[01]", "[-]", "[1.]", "[1e]", "[1e+]", "[.5]", "[+1]", "00", "-01",
        ] {
            assert!(Value::parse(bad).is_err(), "{bad}");
        }
        assert!(Value::parse(r#""\u+123""#).is_err());
        assert!(Value::parse(r#""\u12g4""#).is_err());
        for good in [
            "0",
            "-0",
            "10",
            "-1.5e-3",
            "1E+10",
            "[0.25,9007199254740993]",
        ] {
            assert!(Value::parse(good).is_ok(), "{good}");
        }
    }
}
