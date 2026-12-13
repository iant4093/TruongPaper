// src-tauri/src/main.rs
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// Splits a `RUST_LOG` value on commas that sit at bracket depth zero:
/// commas inside span/filter brackets or braces (`target[{a=1,b=2}]`) or
/// inside a quoted span value belong to that one directive, so a naive
/// `split(',')` would shred them into invalid fragments.
fn split_directives(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut in_quote = false;
    let mut escaped = false;
    let mut start = 0;
    for (i, ch) in raw.char_indices() {
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
            }
            continue;
        }
        match ch {
            '"' => in_quote = true,
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&raw[start..i]);
                start = i + ch.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&raw[start..]);
    parts
}

/// Drops whitespace runs that sit next to directive punctuation
/// (`[ ] { } = ,`) — padded span syntax (`"[{field=value}] = debug"`,
/// `"target[ span ] = debug"`) otherwise reaches the parser with the
/// padding inside the bracket/level tokens and never matches. Whitespace
/// inside a quoted span value is content and is preserved.
fn trim_punctuation_padding(directive: &str) -> String {
    let chars: Vec<char> = directive.chars().collect();
    let punctuation = |c: char| matches!(c, '[' | ']' | '{' | '}' | '=' | ',');
    let mut out = String::with_capacity(directive.len());
    let mut in_quote = false;
    let mut escaped = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_quote {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_quote = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch.is_whitespace() {
            // Measure the whole run so the decision sees the characters
            // on both sides of it.
            let mut j = i;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            let prev = out.chars().last();
            let next = chars.get(j).copied();
            let adjacent = prev.is_some_and(punctuation) || next.is_some_and(punctuation);
            if !adjacent && prev.is_some() && next.is_some() {
                out.push(' ');
            }
            i = j;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out.trim().to_string()
}

/// The byte index of the `level` separator `=` in a directive: the first
/// `=` at bracket depth zero (outside quotes). A span directive's inner
/// `[{field=value}]` carries its own `=` at depth ≥ 1, which must not be
/// mistaken for the target/level separator.
fn level_separator_index(directive: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_quote = false;
    let mut escaped = false;
    for (i, ch) in directive.char_indices() {
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
            }
            continue;
        }
        match ch {
            '"' => in_quote = true,
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            '=' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

/// Normalizes one directive: removes punctuation-adjacent padding, then
/// drops an empty target or level side (`"=debug"`, `"target="`).
/// Whitespace-only directives normalize to empty and are dropped by the
/// caller.
fn normalize_directive(directive: &str) -> String {
    let directive = trim_punctuation_padding(directive);
    match level_separator_index(&directive) {
        Some(eq) => {
            let (target, level) = directive.split_at(eq);
            let level = &level[1..];
            if target.is_empty() {
                level.to_string()
            } else if level.is_empty() {
                target.to_string()
            } else {
                directive
            }
        }
        None => directive,
    }
}

fn main() {
    // Keep startup/render/download failures visible in local test logs.
    // An empty or separators-only `RUST_LOG` (e.g. `""`, `" "`, `",,,"`) parses
    // to an *empty* `EnvFilter`, which turns every target off and would bypass
    // the default-info directives below — treat it as unset instead.
    let default_filter =
        "truongpaper=info,truongpaper_platform=info,truongpaper_audio=info,scenescript=warn";
    let env_filter = match std::env::var("RUST_LOG") {
        // Normalize per-directive before parsing: padded directives
        // (`" info"`, `"info "`) must not reach the parser un-trimmed (they
        // become never-matching targets and silently turn logging off),
        // and empty/whitespace-only segments mixed with valid ones
        // (`"debug, "`) must be dropped instead of failing the whole parse
        // and losing the requested level to the default fallback.
        Ok(raw) => {
            // Parse each directive segment on its own and keep the valid
            // ones: a single invalid directive (a typo'd level, a stray
            // token) must not discard every valid directive with it via
            // one all-or-nothing `try_new` over the joined string. Only
            // when *no* segment parses does the default filter apply.
            let mut valid: Vec<String> = Vec::new();
            for directive in split_directives(&raw) {
                let directive = normalize_directive(directive);
                if directive.is_empty() {
                    continue;
                }
                if tracing_subscriber::EnvFilter::try_new(&directive).is_ok() {
                    valid.push(directive);
                }
            }
            if valid.is_empty() {
                tracing_subscriber::EnvFilter::new(default_filter)
            } else {
                tracing_subscriber::EnvFilter::try_new(valid.join(","))
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter))
            }
        }
        Err(_) => tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter)),
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();
    truongpaper_lib::run();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_trims_padding_around_punctuation() {
        assert_eq!(
            normalize_directive(" truongpaper = debug "),
            "truongpaper=debug"
        );
        assert_eq!(
            normalize_directive("[{field=value}] = debug"),
            "[{field=value}]=debug"
        );
        assert_eq!(
            normalize_directive("truongpaper[ span { field = value } ] = debug"),
            "truongpaper[span{field=value}]=debug"
        );
        assert_eq!(normalize_directive("=debug"), "debug");
        assert_eq!(normalize_directive("truongpaper="), "truongpaper");
        assert_eq!(normalize_directive("  "), "");
        // Whitespace inside a quoted span value is content, not padding.
        assert_eq!(
            normalize_directive("t[{msg=\"a b\"}] = debug"),
            "t[{msg=\"a b\"}]=debug"
        );
    }

    #[test]
    fn splitting_respects_bracket_commas() {
        assert_eq!(
            split_directives("a=debug, t[{x=1,y=2}]=info, b"),
            vec!["a=debug", " t[{x=1,y=2}]=info", " b"]
        );
        // The inner span `=` is not the level separator.
        assert_eq!(
            normalize_directive("t[{x=1,y=2}] = info"),
            "t[{x=1,y=2}]=info"
        );
        assert_eq!(normalize_directive("[{x=1}]"), "[{x=1}]");
    }

    #[test]
    fn salvaged_directives_parse_and_invalid_ones_drop() {
        // One bad segment must not discard the valid ones.
        let raw = "truongpaper = debug, !!!not-a-directive!!!, scenescript=warn";
        let valid: Vec<String> = split_directives(raw)
            .iter()
            .map(|d| normalize_directive(d))
            .filter(|d| !d.is_empty())
            .filter(|d| tracing_subscriber::EnvFilter::try_new(d).is_ok())
            .collect();
        assert_eq!(valid, vec!["truongpaper=debug", "scenescript=warn"]);
        assert!(tracing_subscriber::EnvFilter::try_new(valid.join(",")).is_ok());
    }
}
