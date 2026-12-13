// src-tauri/src/main.rs
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// Splits a `RUST_LOG` value on commas that sit at bracket depth zero:
/// commas inside span/filter brackets or braces (`target[{a=1,b=2}]`) or
/// inside a quoted span value belong to that one directive, so a naive
/// `split(',')` would shred them into invalid fragments.
fn split_directives(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    // Typed opener stack, not one depth counter: a `]` inside a `{...}`
    // regex value (or a `}` inside a `[...]` span) must not pop the other
    // bracket type and expose an inner comma to the splitter. Mismatched
    // closers are ignored (regex content), matched ones pop their opener.
    let mut stack: Vec<char> = Vec::new();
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
        if escaped {
            // Backslash-escaped char outside a quote (e.g. `\{`/`\}` in a
            // regex value): content, never structure.
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        match ch {
            '"' => in_quote = true,
            '[' | '{' => stack.push(ch),
            ']' if stack.last() == Some(&'[') => {
                stack.pop();
            }
            '}' if stack.last() == Some(&'{') => {
                stack.pop();
            }
            ',' if stack.is_empty() => {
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
/// inside a quoted span value is content and is preserved. Inside a
/// `{...}` field list the padding around structural characters is also
/// dropped (`{ x = 1 , y = 2 }` → `{x=1,y=2}`): preserving the run after
/// `{` or `,` turned the following field name into `" y"`, which never
/// matches. The exception is whitespace strictly inside a field *value*
/// — after a field's `=` and before the `,`/`}` that ends it — which is
/// unquoted regex content (`{msg=foo [bar]}`, `{msg=a  b}`) and is
/// preserved verbatim; boundary runs next to the `=`/`}` take the drop
/// rule. A typed stack tracks each brace frame's in-value state (set by
/// the field's first `=` at that frame, reset by a `,` at that frame),
/// so a regex value containing `[...]`/`{...}` does not reset it.
fn trim_punctuation_padding(directive: &str) -> String {
    /// One opener on the typed stack. Only brace frames carry in-value
    /// state; a comma/`=` inside a nested `[...]` regex class belongs to
    /// the enclosing field's value and must not reset/set it.
    enum Frame {
        Bracket,
        Brace { in_value: bool },
    }
    let chars: Vec<char> = directive.chars().collect();
    let punctuation = |c: char| matches!(c, '[' | ']' | '{' | '}' | '=' | ',');
    let mut out = String::with_capacity(directive.len());
    let mut in_quote = false;
    let mut escaped = false;
    let mut stack: Vec<Frame> = Vec::new();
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
        if escaped {
            // `\{`/`\}` (or any escaped char) outside a quote is content:
            // keep it verbatim without touching the frame stack.
            escaped = false;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            out.push(ch);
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
            let in_value = matches!(
                stack.iter().rev().find_map(|frame| match frame {
                    Frame::Brace { in_value } => Some(*in_value),
                    Frame::Bracket => None,
                }),
                Some(true)
            );
            let prev = out.chars().last();
            let next = chars.get(j).copied();
            if in_value {
                // Strictly inside a field value: preserve verbatim,
                // except a run hugging the value's boundaries (`=` on
                // the left, `,`/`}` on the right) — that is padding
                // around a structural char, not value content.
                let boundary = prev.is_some_and(|p| matches!(p, '{' | '=' | ','))
                    || next.is_some_and(|n| matches!(n, ',' | '}'));
                if !boundary {
                    out.extend(&chars[i..j]);
                }
            } else {
                let adjacent = prev.is_some_and(punctuation) || next.is_some_and(punctuation);
                if !adjacent && prev.is_some() && next.is_some() {
                    out.push(' ');
                }
            }
            i = j;
            continue;
        }
        match ch {
            '[' => stack.push(Frame::Bracket),
            '{' => stack.push(Frame::Brace { in_value: false }),
            ']' => {
                if matches!(stack.last(), Some(Frame::Bracket)) {
                    stack.pop();
                }
            }
            '}' => {
                if matches!(stack.last(), Some(Frame::Brace { .. })) {
                    stack.pop();
                }
            }
            '=' => {
                if let Some(Frame::Brace { in_value }) = stack.last_mut() {
                    *in_value = true;
                }
            }
            ',' => {
                if let Some(Frame::Brace { in_value }) = stack.last_mut() {
                    *in_value = false;
                }
            }
            _ => {}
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
    // Typed stack like `split_directives`: a mismatched closer inside a
    // regex value must not expose the span's inner `=` as the level
    // separator by popping the wrong opener.
    let mut stack: Vec<char> = Vec::new();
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
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        match ch {
            '"' => in_quote = true,
            '[' | '{' => stack.push(ch),
            ']' if stack.last() == Some(&'[') => {
                stack.pop();
            }
            '}' if stack.last() == Some(&'{') => {
                stack.pop();
            }
            '=' if stack.is_empty() => return Some(i),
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

/// Whether `segment` ends inside an unclosed bracket/brace or quote, so
/// the depth-zero splitter absorbed any following directives into it.
fn directive_has_unbalanced(segment: &str) -> bool {
    // Typed stack (see `split_directives`): leftover openers (or an open
    // quote) mean absorbed siblings; a mismatched closer is regex
    // content and does not unbalance the segment.
    let mut stack: Vec<char> = Vec::new();
    let mut in_quote = false;
    let mut escaped = false;
    for ch in segment.chars() {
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
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        match ch {
            '"' => in_quote = true,
            '[' | '{' => stack.push(ch),
            ']' if stack.last() == Some(&'[') => {
                stack.pop();
            }
            '}' if stack.last() == Some(&'{') => {
                stack.pop();
            }
            _ => {}
        }
    }
    !stack.is_empty() || in_quote
}

/// Parses one directive segment into `valid`, salvaging absorbed siblings
/// when the segment does not parse as a whole.
///
/// The parse is per-directive (`Directive`'s `FromStr`): `EnvFilter`'s
/// multi-directive parser splits its input on every comma, so a segment
/// whose span/field brackets legitimately contain commas
/// (`target[{x=1,y=2}]=info`) can never validate — or be rebuilt by
/// joining validated segments and re-parsing the whole string. Parsing
/// each segment as one `Directive` and adding the directives to the
/// filter one by one avoids that re-split entirely.
fn collect_directives(segment: &str, valid: &mut Vec<tracing_subscriber::filter::Directive>) {
    let directive = normalize_directive(segment);
    if directive.is_empty() {
        return;
    }
    if let Ok(parsed) = directive.parse::<tracing_subscriber::filter::Directive>() {
        valid.push(parsed);
        return;
    }
    // Salvage: an unclosed bracket/quote absorbed the directives after it
    // into this one segment (the depth-zero splitter never saw their
    // commas). Re-split the segment on its raw commas and salvage the
    // pieces — longest combinations first, so a bracketed directive
    // starting at a later piece still parses as one — instead of losing
    // every absorbed sibling to the one broken segment. A *balanced*
    // but invalid segment (a typo'd level) yields no salvage: its pieces
    // are fragments of the one directive, not siblings.
    if !directive_has_unbalanced(&directive) {
        return;
    }
    let pieces: Vec<&str> = directive.split(',').collect();
    // Bounded salvage: the longest-first search below is O(pieces^3) in
    // candidate bytes, so a multi-KB unbalanced `RUST_LOG` (one segment
    // absorbing thousands of comma pieces) would stall startup joining
    // and re-parsing ever-longer candidates. Cap the pieces considered,
    // the parse attempts, and the total candidate bytes joined; past
    // any cap the segment simply yields nothing (the caller falls back
    // to the default filter when nothing else parsed).
    const MAX_SALVAGE_PIECES: usize = 64;
    const MAX_SALVAGE_ATTEMPTS: usize = 256;
    const MAX_SALVAGE_CANDIDATE_BYTES: usize = 64 * 1024;
    if pieces.len() < 2 || pieces.len() > MAX_SALVAGE_PIECES {
        return;
    }
    let mut attempts = 0usize;
    let mut candidate_bytes = 0usize;
    let mut start = 0;
    while start < pieces.len() {
        let mut consumed = None;
        for end in (start + 1..=pieces.len()).rev() {
            attempts += 1;
            if attempts > MAX_SALVAGE_ATTEMPTS {
                return;
            }
            let joined = pieces[start..end].join(",");
            candidate_bytes += joined.len();
            if candidate_bytes > MAX_SALVAGE_CANDIDATE_BYTES {
                return;
            }
            let candidate = normalize_directive(&joined);
            if candidate.is_empty() {
                continue;
            }
            if let Ok(parsed) = candidate.parse::<tracing_subscriber::filter::Directive>() {
                valid.push(parsed);
                consumed = Some(end);
                break;
            }
        }
        start = consumed.unwrap_or(start + 1);
    }
}

/// Builds the launch `EnvFilter` from a `RUST_LOG` value: each segment is
/// normalized and parsed as a single directive (see [`collect_directives`])
/// and the valid ones are added to the filter individually — the joined
/// string is never re-parsed, so commas protected inside brackets/quotes
/// survive. Only when *no* segment parses does the default filter apply.
fn build_env_filter(raw: &str, default_filter: &str) -> tracing_subscriber::EnvFilter {
    let mut valid: Vec<tracing_subscriber::filter::Directive> = Vec::new();
    for directive in split_directives(raw) {
        collect_directives(directive, &mut valid);
    }
    if valid.is_empty() {
        return tracing_subscriber::EnvFilter::new(default_filter);
    }
    let mut filter = tracing_subscriber::EnvFilter::builder()
        .parse("")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter));
    for directive in valid {
        filter = filter.add_directive(directive);
    }
    filter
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
        Ok(raw) => build_env_filter(&raw, default_filter),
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
        // Padding outside the braces is dropped, and so is padding
        // around the structural chars inside `{...}` (after `{`, around
        // `=`, before `,`/`}`) — preserving it made the field name
        // `" field"` inert. Whitespace strictly inside a field value
        // (past the `=` boundary run, before the `,`/`}` boundary run)
        // is preserved verbatim below.
        assert_eq!(
            normalize_directive("truongpaper[ span { field = value } ] = debug"),
            "truongpaper[span{field=value}]=debug"
        );
        assert_eq!(
            normalize_directive("t[{ x = 1 , y = 2 }] = debug"),
            "t[{x=1,y=2}]=debug"
        );
        assert_eq!(
            normalize_directive("t[{msg = hello  world }] = debug"),
            "t[{msg=hello  world}]=debug"
        );
        // An escaped brace in a regex value is content, not structure:
        // it neither opens a frame nor ends the value.
        assert_eq!(
            normalize_directive(r"t[{msg=a\{b}] = debug"),
            r"t[{msg=a\{b}]=debug"
        );
        // Unquoted field values keep their whitespace exactly: the run
        // before `[` and the double run are regex content, not padding.
        assert_eq!(
            normalize_directive("t[{msg=foo [bar]}] = debug"),
            "t[{msg=foo [bar]}]=debug"
        );
        assert_eq!(
            normalize_directive("t[{msg=a  b}] = debug"),
            "t[{msg=a  b}]=debug"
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
        // Typed stack: a `]`/`}` inside the other bracket type (regex
        // content) does not pop it, and `\{` never opens a frame, so
        // the commas after the real closers still split the directives.
        assert_eq!(
            split_directives("t[{msg=a]b}c}]=info, a=debug"),
            vec!["t[{msg=a]b}c}]=info", " a=debug"]
        );
        assert_eq!(
            split_directives(r"t[{msg=a\{b}]=info, a=debug"),
            vec![r"t[{msg=a\{b}]=info", " a=debug"]
        );
    }

    #[test]
    fn oversized_unbalanced_segment_salvage_is_bounded() {
        // One unclosed bracket absorbing hundreds of pieces must fall
        // back to the default quickly instead of the O(n^3) candidate
        // search joining ever-longer strings.
        let mut raw = String::from("bad[{x=1");
        for n in 0..200 {
            raw.push_str(&format!(",p{n}=debug"));
        }
        let filter = build_env_filter(&raw, "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("truongpaper=info"), "{text}");
        assert!(!text.contains("p199"), "{text}");
    }

    #[test]
    fn salvaged_directives_parse_and_invalid_ones_drop() {
        // One bad segment must not discard the valid ones.
        let raw = "truongpaper = debug, !!!not-a-directive!!!, scenescript=warn";
        let filter = build_env_filter(raw, "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("truongpaper=debug"), "{text}");
        assert!(text.contains("scenescript=warn"), "{text}");
    }

    #[test]
    fn bracket_commas_survive_filter_build() {
        // Commas inside span/field brackets belong to one directive: the
        // multi-directive parser re-splits on every comma, so the filter
        // must be built directive-by-directive to keep this one intact.
        let filter = build_env_filter("t[{x=1,y=2}]=info, a=debug", "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("t[{x=1,y=2}]=info"), "{text}");
        assert!(text.contains("a=debug"), "{text}");
    }

    #[test]
    fn unclosed_bracket_salvages_following_directives() {
        // The unclosed `[{` absorbs `valid=debug` into the broken segment;
        // the sibling must still survive instead of being lost with it.
        let filter = build_env_filter("bad[{x=1,valid=debug", "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("valid=debug"), "{text}");
        assert!(!text.contains("bad"), "{text}");
    }

    #[test]
    fn balanced_invalid_directive_yields_no_salvage() {
        // A typo'd level in a balanced directive: its comma-separated
        // fragments are not directives, so nothing salvages and only the
        // default filter remains (no invented `y=warn` from `y=2`).
        let filter = build_env_filter("t[{x=1,y=2}]=boguslevel", "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("truongpaper=info"), "{text}");
        assert!(!text.contains("y=2"), "{text}");
    }
}
