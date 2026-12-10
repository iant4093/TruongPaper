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

/// Preamble macros that a shader may legitimately re-define as functions.
const PREAMBLE_NAMES: &[&str] = &[
    "log10", "saturate", "fmod", "mul", "ddx", "ddy", "atan2", "frac", "lerp",
];

/// Applies every source-level fix to an include-expanded shader body.
pub fn fixup_hlsl_source(body: &str) -> String {
    let uniforms: HashSet<String> = uniform_names(body);
    let widths = vector_widths(body);
    let bools: HashSet<String> = re!(r"\bbool\s+(\w+)")
        .captures_iter(body)
        .map(|c| c[1].to_string())
        .collect();
    let main_variable = re!(r"\b(?:vec[234]|float[234]?|int)\s+main\b").is_match(body);

    let mut out_lines: Vec<String> = Vec::new();
    for name in PREAMBLE_NAMES {
        let defines_function = Regex::new(&format!(
            r"(?m)^\s*(?:float|int|bool|void|vec[234]|float[234]|mat[234])\s+{name}\s*\("
        ))
        .map(|r| r.is_match(body))
        .unwrap_or(false);
        if defines_function {
            out_lines.push(format!("#undef {name}"));
        }
    }

    let mut depth = 0i32;
    let mut conditionals = 0i32;
    // Names turned into `#define`s by this pass (`const float k = ...` at global scope, the
    // unsized-array alias below). A later `const` initializer mentioning one expands to the
    // same non-constant expression, so it must be treated as non-constant too even though
    // the token itself is neither a uniform nor `g_*`.
    let mut macro_converted: HashSet<String> = HashSet::new();
    for line in body.lines() {
        let trimmed = line.trim_start();
        // A stray `#endif` / `#else` (the shader author's typo) is ignored by Wallpaper Engine.
        if re!(r"^#\s*if").is_match(trimmed) {
            conditionals += 1;
        } else if re!(r"^#\s*(?:endif|else|elif)\b").is_match(trimmed) {
            if conditionals == 0 {
                continue;
            }
            if re!(r"^#\s*endif\b").is_match(trimmed) {
                conditionals -= 1;
            }
        }
        let mut l = line.to_string();
        if let Some(c) = re!(r"^(\s*)float\s+(\w+)\s*\[\s*\]\s*=\s*(\w+)\s*;").captures(&l.clone())
        {
            macro_converted.insert(c[2].to_string());
            l = format!("{}#define {} {}", &c[1], &c[2], &c[3]);
        } else if let Some(c) =
            re!(r"^(\s*#\s*define\s+\w+\s+[-+]?[0-9.]+f?)\s*;(.*)$").captures(&l.clone())
        {
            l = format!("{}{}", &c[1], &c[2]);
        }
        if main_variable && !re!(r"\bvoid\s+main\b").is_match(&l) {
            l = re!(r"\bmain\b").replace_all(&l, "tp_main_var").into_owned();
        }
        if let Some(c) = re!(r"^(\s*)const\s+(\w+)\s+(.+?)\s*;\s*(?://.*)?$").captures(&l.clone()) {
            // Grouped declarators (`const float a = u_x, b = 2.0;`) are split per
            // declarator: capturing the whole rest as one RHS turned `b`'s
            // initializer into part of `a`'s macro and dropped `b` entirely.
            let (indent, ty) = (c[1].to_string(), c[2].to_string());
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
            for declarator in split_top_level(&c[3]) {
                let declarator = declarator.trim();
                if declarator.is_empty() {
                    continue;
                }
                let converted_decl = plain_eq(declarator).and_then(|eq| {
                    let (name, rhs) = (declarator[..eq].trim(), declarator[eq + 1..].trim());
                    if !name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                        || name.is_empty()
                        || is_constant_initializer(rhs, &uniforms, &macro_converted)
                    {
                        return None;
                    }
                    // GLSL (and naga) only allow constant expressions here; HLSL does
                    // not mind. A global becomes a macro so every function sees the
                    // value; a local loses its `const`.
                    Some(if depth == 0 {
                        macro_converted.insert(name.to_string());
                        format!("{indent}#define {name} ({rhs})")
                    } else {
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
            if !ordered.is_empty() {
                if !kept.is_empty() {
                    ordered.push(format!("{indent}const {ty} {};", kept.join(", ")));
                }
                l = ordered.join("\n");
            }
        }
        l = comparison_arithmetic(&l);
        if !bools.is_empty() {
            l = re!(r"((?:\w+(?:\s*\.\s*\w+|\s*\[[^\]]*\])*)\s*(?:\*=|\+=|-=)\s*)(\w+)(\s*;)")
                .replace_all(&l, |c: &regex::Captures| {
                    if bools.contains(&c[2]) {
                        format!("{}float({}){}", &c[1], &c[2], &c[3])
                    } else {
                        c[0].to_string()
                    }
                })
                .into_owned();
        }
        if let Some(c) = re!(r"^(\s*)(\w+(?:\.\w+|\[[^\]]*\])*)\s*(\*=|\+=|-=)\s*(.+?)\s*;(.*)$")
            .captures(&l.clone())
        {
            // `bar *= a > 0.0 && b < 1.0;` multiplies by a bool in HLSL. Only the
            // comparison subexpression is wrapped: wrapping the whole RHS turns a vec2
            // ternary/arithmetic RHS into `float(vec2)`, which collapses the value.
            if re!(r"<|>|==|!=|&&|\|\|").is_match(&c[4]) {
                let wrapped = wrap_compound_rhs(&c[4]);
                if wrapped != c[4].trim() {
                    l = format!("{}{} {} {};", &c[1], &c[2], &c[3], wrapped);
                    if !c[5].trim().is_empty() {
                        l.push_str(&c[5]);
                    }
                }
            }
        }
        if !l.trim_start().starts_with('#') {
            l = negate_non_bool(&l, &bools);
            l = ternary_condition_bool(&l, &bools);
            l = for_loop_int_bounds(&l);
            l = convert_vector_statement(&l, &widths);
        }

        let code = l.split("//").next().unwrap_or("");
        depth += code.matches('{').count() as i32 - code.matches('}').count() as i32;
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
    match ty {
        "float" | "int" | "uint" | "bool" => 1,
        // Matrices have no vector width: the trailing digit is their dimension, and
        // recording e.g. `mat4` as width 4 made truncation append swizzles to matrices.
        t if t.starts_with("mat") => 0,
        t if t.ends_with(|c: char| c.is_ascii_digit()) => t[t.len() - 1..].parse().unwrap_or(0),
        _ => 0,
    }
}

/// Width of every vector variable declared in the shader; names declared with two different
/// widths (shadowing) are left out.
fn vector_widths(body: &str) -> HashMap<String, usize> {
    let decl = re!(
        r"(?m)^\s*(?:(?:varying|uniform|in|out|attribute|const)\s+)*(?:(?:highp|mediump|lowp)\s+)?(vec[234]|[ibu]vec[234]|float[234]?|int|uint|bool|mat[234])\s+(\w+)\s*[;=,]"
    );
    let mut widths: HashMap<String, Option<usize>> = HashMap::new();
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
    for c in decl.captures_iter(body) {
        // Scalars and matrices are recorded too so a shadowing declaration cancels the entry.
        // Every `*vecN`/`floatN` type takes its width from the trailing digit; the previous
        // match only recognised float vectors, leaving ivec/bvec/uvec at width 0.
        let width = type_width(&c[1]);
        record(&c[2], width, &mut widths);
    }
    // Grouped declarators (`vec2 a = x, b = y;`): record every name, not just the first.
    let grouped = re!(
        r"(?m)^\s*(?:(?:varying|uniform|in|out|attribute|const)\s+)*(?:(?:highp|mediump|lowp)\s+)?(vec[234]|[ibu]vec[234]|float[234]?|int|uint|bool)\s+(.+?);\s*(?://.*)?$"
    );
    for c in grouped.captures_iter(body) {
        let width = type_width(&c[1]);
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
                }
            }
        }
    }
    widths
        .into_iter()
        .filter_map(|(name, w)| w.map(|w| (name, w)))
        .collect()
}

/// Every name declared by `uniform` lines (grouped declarators included).
fn uniform_names(body: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    for line in body.lines() {
        let Some(rest) = line.trim().strip_prefix("uniform ") else {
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
    names
}

/// `cond ? a : b` where `cond` is a bare identifier: HLSL accepts a float or int condition, GLSL
/// needs a bool, so `outside ? a : b` becomes `bool(outside) ? a : b`.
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
    let ternary =
        re!(r"(^\s*|[^<>=!]\s*=\s*|[(,:?\[]\s*|\breturn\s+|&&\s*|\|\|\s*)([A-Za-z_]\w*)(\s*\?)");
    ternary
        .replace_all(line, |c: &regex::Captures| {
            let name = &c[2];
            if bools.contains(name) || matches!(name, "true" | "false") {
                c[0].to_string()
            } else {
                format!("{}bool({name}){}", &c[1], &c[3])
            }
        })
        .into_owned()
}

/// `for (int i = -radius; i <= radius; ...)` where the bounds are floats: HLSL converts them
/// implicitly, GLSL does not, so the initialiser and the compared bound get an `int(...)`.
fn for_loop_int_bounds(line: &str) -> String {
    let Some(c) = re!(
        r"^(\s*for\s*\(\s*int\s+(\w+)\s*=\s*)([^;]+);\s*(\w+)\s*(<=|>=|<|>|!=)\s*([^;]+);(.*)$"
    )
    .captures(line) else {
        return line.to_string();
    };
    let literal = re!(r"^[-+]?\d+$");
    if c[2] != c[4] {
        return line.to_string();
    }
    let wrap = |e: &str| {
        let e = e.trim();
        if literal.is_match(e) || e.starts_with("int(") && call_spans_whole_expression(e) {
            e.to_string()
        } else {
            format!("int({e})")
        }
    };
    // The bound capture runs to the next `;`, so a compound condition is split at
    // every top-level `&&`/`||`: the first segment is the captured bound, and each
    // later segment that compares against the loop variable gets its bound wrapped
    // too (`i <= a && i >= b` casts both `a` and `b`, not just the first).
    let var = c[2].to_string();
    let mut condition = String::new();
    let mut rest = &c[6];
    let mut first = true;
    loop {
        let (segment, separator) = match top_level_logical_split(rest) {
            Some(at) => (&rest[..at], Some(&rest[at..at + 2])),
            None => (rest, None),
        };
        if first {
            condition.push_str(&wrap(segment));
            first = false;
        } else {
            // Parenthesized comparisons (`(i <= radius)`) match after stripping the
            // redundant outer parens; bounds stay wrapped either way.
            let seg_owned;
            let seg = {
                let mut s = segment.trim();
                while s.starts_with('(')
                    && matching_close_paren(s, 0).is_some_and(|c| c == s.len() - 1)
                    // `(i >= min || flag)` is one parenthesised *condition*, not a
                    // parenthesised comparison: stripping its parens promotes
                    // `min || flag` into the bound slot and wraps it as
                    // `int(min || flag)`. Only strip when the inside is a single
                    // comparison (no top-level logical operator).
                    && top_level_logical_split(&s[1..s.len() - 1]).is_none()
                {
                    s = s[1..s.len() - 1].trim();
                }
                seg_owned = s;
                &seg_owned
            };
            let seg_re = re!(r"^(\w+)\s*(<=|>=|<|>|!=)\s*(.+)$");
            let flipped = re!(r"^(.+?)\s*(<=|>=|<|>|!=)\s*(\w+)$");
            if let Some(s) = seg_re
                .captures(seg)
                .filter(|s| s.get(1).is_some_and(|m| m.as_str() == var.as_str()))
            {
                condition.push_str(&format!(" {} {} {}", &s[1], &s[2], wrap(&s[3])));
            } else if let Some(s) = flipped
                .captures(seg)
                .filter(|s| s.get(3).is_some_and(|m| m.as_str() == var.as_str()))
            {
                condition.push_str(&format!(" {} {} {}", wrap(&s[1]), &s[2], &s[3]));
            } else {
                condition.push_str(&format!(" {seg}"));
            }
        }
        match separator {
            Some(sep) => {
                condition.push_str(&format!(" {sep}"));
                rest = &rest[segment.len() + 2..];
            }
            None => break,
        }
    }
    format!(
        "{}{}; {} {} {};{}",
        &c[1],
        wrap(&c[3]),
        &c[4],
        &c[5],
        condition,
        &c[7]
    )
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

/// HLSL converts a float to bool for `!x`; GLSL requires a bool operand. In value positions
/// (call arguments, ternary branches, arithmetic) the result is a float again, as in HLSL.
fn negate_non_bool(line: &str, bools: &HashSet<String>) -> String {
    // Capture the whole run of `!`s: `!!x` is a double negation (bool(x) in a condition,
    // float(bool(x)) in a value), not a single one — rewriting only the second `!` would
    // invert the meaning.
    let negation = re!(r"(!+)\s*([A-Za-z_]\w*)");
    let bool_decl = line.trim_start().starts_with("bool ");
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
    let captures: Vec<_> = negation
        .captures_iter(line)
        .map(|c| {
            (
                c.get(0).expect("match").range(),
                c[1].len(),
                c.get(2).expect("operand").range(),
            )
        })
        .collect();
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
        if matches!(name, "true" | "false") || (bare && bools.contains(name)) {
            out.push_str(&line[whole.start..operand_end]);
            continue;
        }
        let operand = &line[operand_id.start..operand_end];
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
            bools.contains(&token)
                || bools.contains(&base)
                || matches!(token.as_str(), "true" | "false")
        };
        // A negation directly feeding a ternary (`x = !h ? a : b`) is the condition,
        // never a float value — even after `=`, which otherwise reads as value context.
        let ternary_condition = line[operand_end..].trim_start().starts_with('?');
        // A `(` directly before the negation is a call argument only when an
        // identifier precedes it (`f(!h)`); a lone grouping paren (`x = (!h) * 2`)
        // is a value context too — but an `if(`/`while(` header stays a condition.
        // `[` (an index expression) is likewise a value context.
        let paren_header = before.ends_with('(') && {
            let pre = before[..before.len() - 1].trim_end();
            ["if", "while"].iter().any(|kw| {
                pre.strip_suffix(kw).is_some_and(|head| {
                    head.chars()
                        .next_back()
                        .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
                })
            })
        };
        let value_context = !ternary_condition
            && !bool_decl
            && (before.ends_with([',', '?', ':', '*', '+', '/', '-', '=', '['])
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
                            .is_some_and(|p| matches!(p, '=' | ',' | '*' | '+' | '/' | '-' | '?' | ':' | '[' | '(')))));
        let odd = negs % 2 == 1;
        match (odd, value_context) {
            (true, true) => out.push_str(&format!("float(!bool({operand}))")),
            (true, false) => out.push_str(&format!("!bool({operand})")),
            (false, true) => out.push_str(&format!("float(bool({operand}))")),
            (false, false) => out.push_str(&format!("bool({operand})")),
        }
    }
    out.push_str(&line[last..]);
    out
}

/// Statement-level HLSL conversions around vector widths:
///
/// - `vec2 a = 0.0, b = x;` -> a scalar literal initialising a vector gets its constructor;
/// - `vec2 da = v4 * s;` / `da = v4 * s;` / `da.xy *= v4;` -> a wider vector variable used
///   directly as an operand is truncated to the target width.
fn convert_vector_statement(line: &str, widths: &HashMap<String, usize>) -> String {
    // `float v = texSample2D(...)` keeps the first channel; `int bar = step(...)` is a float in
    // HLSL terms (it later multiplies vectors).
    let sampled = re!(
        r"^(\s*)float\s+(\w+)\s*=\s*((?:texSample2D|texture|texSample2DLod|textureLod)\s*\(.*\))\s*;\s*(//.*)?$"
    );
    if let Some(c) = sampled.captures(line) {
        if call_spans_whole_expression(&c[3]) {
            let comment = c
                .get(4)
                .map(|m| format!(" {}", m.as_str()))
                .unwrap_or_default();
            return format!("{}float {} = {}.x;{comment}", &c[1], &c[2], &c[3]);
        }
    }
    let int_float =
        re!(r"^(\s*)int(\s+\w+\s*=\s*(?:step|smoothstep|sign|saturate|lerp|mix)\s*\(.*)$");
    if let Some(c) = int_float.captures(line) {
        return format!("{}float{}", &c[1], &c[2]);
    }
    let decl = re!(r"^(\s*)(?:const\s+)?(?:vec|float|ivec|uvec)([234])\s+(.+?)\s*;\s*(//.*)?$");
    // LHS may be bare, indexed (`arr[i] = ...`, width from the array's declaration) or
    // carry a 1–4 component swizzle (`da.x = ...` truncates to a scalar).
    let assign = re!(
        r"^(\s*)(\w+)(\[[^\]]*\])?(\.[xyzwrgba]{1,4})?\s*(=|\+=|-=|\*=|/=)\s*([^=].*?)\s*;\s*(//.*)?$"
    );
    if let Some(c) = decl.captures(line) {
        if !c[3].contains('=') {
            return line.to_string();
        }
        let n: usize = c[2].parse().unwrap_or(0);
        let ty = line.split_whitespace().next().unwrap_or("");
        let ty = if ty == "const" {
            line.split_whitespace().nth(1).unwrap_or("")
        } else {
            ty
        };
        let vec_ty = if ty.starts_with("ivec") {
            format!("ivec{n}")
        } else if ty.starts_with("uvec") {
            format!("uvec{n}")
        } else {
            format!("vec{n}")
        };
        let declarators: Vec<String> = split_top_level(&c[3])
            .into_iter()
            .map(|d| match d.split_once('=') {
                Some((name, init)) if !init.starts_with('=') => {
                    let init = init.trim();
                    if re!(r"^[-+]?[0-9]*\.?[0-9]+f?$").is_match(init) {
                        format!("{} = {vec_ty}({init})", name.trim())
                    } else {
                        format!("{} = {}", name.trim(), truncate_operands(init, n, widths))
                    }
                }
                _ => d.trim().to_string(),
            })
            .collect();
        let comment = c
            .get(4)
            .map(|m| format!(" {}", m.as_str()))
            .unwrap_or_default();
        let konst = if line.trim_start().starts_with("const ") {
            "const "
        } else {
            ""
        };
        return format!("{}{konst}{ty} {};{comment}", &c[1], declarators.join(", "));
    }
    if let Some(c) = assign.captures(line) {
        let n = match c.get(4) {
            Some(sw) => sw.as_str().len() - 1,
            None => match widths.get(&c[2]) {
                Some(&w) => w,
                None => return line.to_string(),
            },
        };
        let rhs = truncate_operands(&c[6], n, widths);
        if rhs == c[6] {
            return line.to_string();
        }
        let comment = c
            .get(7)
            .map(|m| format!(" {}", m.as_str()))
            .unwrap_or_default();
        return format!(
            "{}{}{}{} {} {rhs};{comment}",
            &c[1],
            &c[2],
            c.get(3).map(|m| m.as_str()).unwrap_or(""),
            c.get(4).map(|m| m.as_str()).unwrap_or(""),
            &c[5]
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

/// Splits on commas that are not nested in brackets.
fn split_top_level(s: &str) -> Vec<&str> {
    let (mut parts, mut depth, mut start) = (Vec::new(), 0i32, 0usize);
    for (i, ch) in s.char_indices() {
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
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
/// constructor (those take the full vector legitimately).
fn truncate_operands(expr: &str, width: usize, widths: &HashMap<String, usize>) -> String {
    // Width 1 (a `.x` swizzle assignment or a scalar target) truncates wider
    // operands to `.x` exactly like the vector widths truncate to their swizzle;
    // returning early left `da.x = v4;` assigning a vec4 to a component.
    if !(1..=4).contains(&width) {
        return expr.to_string();
    }
    let bytes = expr.as_bytes();
    let mut out = String::with_capacity(expr.len() + 8);
    let mut call_depth = 0usize;
    let mut stack: Vec<bool> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if ch == '(' {
            let prev = expr[..i].trim_end().chars().last();
            let is_call = prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == '_');
            stack.push(is_call);
            call_depth += usize::from(is_call);
        } else if ch == ')' && stack.pop() == Some(true) {
            call_depth -= 1;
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
            if let Some(&w) = widths.get(word) {
                if bare && call_depth == 0 && w > width {
                    out.push('.');
                    out.push_str(&"xyzw"[..width]);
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
        out.push(ch);
        i += 1;
    }
    out
}

/// Fragment shaders may assign to their varyings (HLSL inputs are writable copies) and may
/// declare a varying narrower than the vertex stage writes it (`vec2` against `vec4`); GLSL `in`
/// variables are read-only and pipelines need matching types. Such a varying keeps its name (so
/// linking by name still works) with the vertex stage's type, and all other uses move to a
/// writable global of the declared type that `main` initialises from it.
pub fn localize_fragment_varyings(vert: &str, frag: &str) -> String {
    let decl = re!(r"(?m)^\s*(?:varying|in)\s+(?:(?:highp|mediump|lowp)\s+)?(\w+)\s+(\w+)\s*;");
    let vert_decl =
        re!(r"(?m)^\s*(?:varying|out)\s+(?:(?:highp|mediump|lowp)\s+)?(vec[234])\s+(\w+)\s*;");
    let vert_types: HashMap<&str, &str> = vert_decl
        .captures_iter(vert)
        .map(|c| {
            (
                c.get(2).expect("name").as_str(),
                c.get(1).expect("type").as_str(),
            )
        })
        .collect();
    let width_of = |ty: &str| ty.strip_prefix("vec").and_then(|w| w.parse::<usize>().ok());
    let mut init = String::new();
    let mut globals = String::new();
    let mut result = frag.to_string();
    for c in decl.captures_iter(frag) {
        let (ty, name) = (&c[1], &c[2]);
        let written = Regex::new(&format!(
            r"\b{name}\b(?:\s*\.\s*\w+)?\s*(?:=[^=]|\+=|-=|\*=|/=|\+\+|--)|(?:\+\+|--)\s*{name}\b"
        ))
        .map(|r| r.is_match(frag))
        .unwrap_or(false);
        let wider_in_vertex = vert_types
            .get(name)
            .copied()
            .filter(|vt| width_of(vt) > width_of(ty) && width_of(ty).is_some());
        if !written && wider_in_vertex.is_none() {
            continue;
        }
        let local = format!("tp_local_{name}");
        let word = Regex::new(&format!(r"\b{name}\b")).expect("valid regex");
        let input_type = wider_in_vertex.unwrap_or(ty);
        result = result
            .lines()
            .map(|l| {
                let t = l.trim_start();
                if t.starts_with('#') {
                    l.to_string()
                } else if decl.is_match(l) && l.contains(name) {
                    l.replacen(ty, input_type, 1)
                } else {
                    word.replace_all(l, local.as_str()).into_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        result.push('\n');
        globals.push_str(&format!("{ty} {local};\n"));
        match (wider_in_vertex, width_of(ty)) {
            (Some(_), Some(w)) => init.push_str(&format!("{local} = {name}.{}; ", &"xyzw"[..w])),
            _ => init.push_str(&format!("{local} = {name}; ")),
        }
    }
    if init.is_empty() {
        return frag.to_string();
    }
    let Some(at) = re!(r"\bvoid\s+main\s*\(\s*\)\s*\{")
        .find(&result)
        .map(|m| m.end())
    else {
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
    for line in result.split_inclusive('\n') {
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

/// Whether a `const` initializer is a constant expression: no uniform and no function call other
/// than type constructors.
fn is_constant_initializer(
    rhs: &str,
    uniforms: &HashSet<String>,
    macro_converted: &HashSet<String>,
) -> bool {
    const CONSTRUCTORS: &[&str] = &[
        "float", "int", "uint", "bool", "vec2", "vec3", "vec4", "ivec2", "ivec3", "ivec4", "mat2",
        "mat3", "mat4", "float2", "float3", "float4", "int2", "int3", "int4", "CAST2", "CAST3",
        "CAST4",
    ];
    if re!(r"\w+").find_iter(rhs).any(|m| {
        m.as_str().starts_with("g_")
            || uniforms.contains(m.as_str())
            || macro_converted.contains(m.as_str())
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
            b'<' | b'>' | b'&' | b'|' if depth <= 0 => return true,
            b'=' | b'!' if depth <= 0 && i + 1 < b.len() && b[i + 1] == b'=' => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Byte index of the `)` matching the `(` at `open`, if any.
fn matching_close_paren(s: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, c) in s.char_indices().skip_while(|&(i, _)| i < open) {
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
    }
    None
}

/// The RHS of a compound assignment with its bool/comparison subexpression converted to
/// float, and nothing else touched: a ternary is left alone (its condition must stay
/// bool), a root-level comparison/logical wraps whole, and comparisons nested in
/// grouping parens under an arithmetic root wrap in place (`float(a < b) * vec` stays
/// a vec) — except grouping parens that are themselves a condition (followed by `?`,
/// or an `if(`/`while(` header), which must stay bool.
fn wrap_compound_rhs(rhs: &str) -> String {
    let rhs = rhs.trim();
    if rhs.is_empty() {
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
        let branch_is_bool = |branch: &str| -> bool {
            let mut b = branch.trim();
            while b.starts_with('(') && matching_close_paren(b, 0).is_some_and(|c| c == b.len() - 1)
            {
                b = b[1..b.len() - 1].trim();
            }
            has_top_level_comparison(b)
        };
        if let Some(c) = colon {
            if branch_is_bool(&rhs[q + 1..c]) || branch_is_bool(&rhs[c + 1..]) {
                return format!("float({rhs})");
            }
        }
        return rhs.to_string();
    }
    if has_top_level_comparison(rhs) {
        if rhs.starts_with("float(") && call_spans_whole_expression(rhs) {
            return rhs.to_string();
        }
        return format!("float({rhs})");
    }
    // Comparisons only inside grouping parens: wrap those groups (not call arguments).
    let bytes = rhs.as_bytes();
    let mut out = String::with_capacity(rhs.len() + 8);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            let prev = rhs[..i].trim_end().chars().next_back();
            let is_call = prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == '_');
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
                    // collapse it — only bare comparison groups get the wrap.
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
                    if !is_condition
                        && !inner_is_ternary
                        && has_top_level_comparison(inner)
                        && !inner.trim_start().starts_with("float(")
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
                        if negs > 0 {
                            out.push_str(&format!("float({}({}))", "!".repeat(negs), inner.trim()));
                        } else {
                            out.push_str(&format!("float({})", inner.trim()));
                        }
                        i = close + 1;
                        continue;
                    }
                }
            }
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
    let has_comparison = |s: &str| re!(r"<=|>=|==|!=|<|>").is_match(s);
    let is_arith = |c: char| matches!(c, '*' | '+' | '-' | '/');
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len() + 8);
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
                    "return" | "if" | "while" | "for" | "switch" | "else" | "do"
                );
            if !is_call {
                if let Some(close) = matching_close_paren(line, i) {
                    let inner = &line[i + 1..close];
                    let next = line[close + 1..].trim_start().chars().next();
                    let before_op = prev.is_some_and(is_arith);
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
                    if has_comparison(inner)
                        && !inner_depth
                        && (before_op || next.is_some_and(is_arith))
                        && !inner.trim_start().starts_with("float(")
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
                        if ng > 0 {
                            out.push_str(&format!("float({}({}))", "!".repeat(ng), inner.trim()));
                        } else {
                            out.push_str(&format!("float({})", inner.trim()));
                        }
                        i = close + 1;
                        continue;
                    }
                }
            }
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
    let mut defs = String::new();
    let mut routes = String::new();
    for &(name, arity) in FUNCTIONS {
        let called = |spell: &str| {
            Regex::new(&format!(r"\b{spell}\s*\("))
                .map(|r| r.is_match(source))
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
            let w = widths.iter().copied().filter(|&w| w > 1).min().unwrap_or(1);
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
            defs.push_str(&format!(
                "{} {tp}({}) {{ return {name}({}); }}\n",
                glsl_type(w),
                params.join(", "),
                args.join(", ")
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
}
