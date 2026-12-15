// src-tauri/src/main.rs
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// Whether a `"` at this point *starts* a quoted field value (as opposed
/// to a bare quote in regex content): the previous significant (non-space,
/// unescaped) char is the field's `=` — or the comma that begins the next
/// field — *and* the quote sits at field depth (`at_field_depth`: the
/// typed stack's top frame is the fields `{` brace, or, in the
/// brace-stripped field-body scanners, the stack is empty). Both cases
/// require field depth, not merely an enclosing brace somewhere below:
/// inside `{msg=[a,"b]}` the comma sits in the bracket frame, so the
/// quote after it is regex-class content and must not toggle quote
/// state; likewise an `=` inside a `[...]` class (`{msg=[a="b]}`) or a
/// `(...)` group (`{msg=(a="b)}`, a lookahead's `=`) is regex content,
/// not the field separator. A bare mid-value quote (`{msg=a"b,c}`)
/// likewise is regex content and must not toggle quote state, or it
/// pairs with a later quote across directives and swallows their
/// separating commas.
fn quote_starts_field_value(prev_significant: Option<char>, at_field_depth: bool) -> bool {
    at_field_depth && matches!(prev_significant, Some('=') | Some(','))
}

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
    // Parallel per-frame class stage (only meaningful for `c` frames):
    // 0 = just opened, 1 = after a leading `^`, 2 = content started.
    // A `]` at stage < 2 is the literal first class char (`[]...]` /
    // `[^]...]`), never the class close.
    let mut class_stage: Vec<u8> = Vec::new();
    // Brace-frame count, maintained on push/pop so the class-in-brace
    // test below is O(1) instead of a whole-stack `contains` scan.
    let mut brace_depth = 0usize;
    // Ordinary `[` brackets in a span name (see `find_span_close`): at
    // span-name level a `[`/`(` is name content, not a frame opener.
    let mut span_name_brackets = 0usize;
    let mut in_quote = false;
    let mut escaped = false;
    let mut prev_significant: Option<char> = None;
    let mut start = 0;
    // Verbose (`(?x)`) state per `(` frame (+ base state), so `#`
    // comment content inside a field regex does not pop frames or
    // expose its commas to the splitter (mirrors the field scanners
    // below).
    let mut verbose_frames: Vec<(bool, bool)> = Vec::new();
    let mut base_verbose = false;
    let mut in_comment = false;
    for (i, ch) in raw.char_indices() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
                prev_significant = Some('"');
            }
            continue;
        }
        if escaped {
            // Depth-zero `\,` is a directive separator, not escaped
            // content: outside every bracket/fields frame the backslash
            // has no structural meaning to escape (the caller splits on
            // it like a bare comma), while inside a fields/class frame
            // `\,` is regex content that must stay part of this
            // directive. The backslash itself is dropped with the comma
            // (the returned slices stay contiguous `&str`s).
            if ch == ',' && stack.is_empty() {
                let backslash_at = i.wrapping_sub(1);
                parts.push(&raw[start..backslash_at]);
                // Depth-zero directive boundary: a `(?x)` flag directive in
                // the piece just split must not leak verbose (`#` comment)
                // handling into the next directive.
                base_verbose = false;
                start = i + ch.len_utf8();
                prev_significant = Some(',');
                escaped = false;
                continue;
            }
            // Backslash-escaped char outside a quote (e.g. `\{`/`\}` in a
            // regex value): content, never structure. It must not update
            // `prev_significant` either: the escaped char is not the last
            // significant char for the next quote check — the pre-escape
            // char remains prev (e.g. `=\a"` still has prev `=`).
            if matches!(stack.last(), Some(&'c')) {
                if let Some(stage) = class_stage.last_mut() {
                    *stage = 2;
                }
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        // In-class tracking: a `[` opened while a `{` fields frame is
        // on the stack (or already in a class) is a regex character
        // class, marked `c` — a `{` inside it is class content, never
        // a brace frame (it corrupted the stack: the class `]` then
        // mismatched and the fields `}` popped the in-class brace).
        let in_class = stack.last() == Some(&'c');
        // `]`-first literal rule for class frames (see `class_stage`).
        let class_first_close =
            ch == ']' && in_class && class_stage.last().copied().unwrap_or(2) < 2;
        if in_class {
            if let Some(stage) = class_stage.last_mut() {
                if ch == '^' && *stage == 0 {
                    *stage = 1;
                } else if *stage < 2 {
                    *stage = 2;
                }
            }
        }
        if ch == '#' && !in_class {
            let current_verbose = verbose_frames
                .last()
                .map(|frame| frame.0)
                .unwrap_or(base_verbose);
            if current_verbose {
                in_comment = true;
                continue;
            }
        }
        match ch {
            '"' if quote_starts_field_value(
                prev_significant,
                brace_depth == 1 && stack.last() == Some(&'{'),
            ) =>
            {
                in_quote = true;
            }
            // Span-name level (only the initial `[` frame, no fields
            // brace open yet): `(`/`[` are ordinary name characters
            // (mirror `find_span_close`), so an unbalanced paren in a
            // span name cannot swallow the span's own `]` or a sibling.
            '[' | '(' if stack.len() == 1 && stack[0] == '[' && brace_depth == 0 && !in_class => {
                if ch == '[' {
                    span_name_brackets += 1;
                }
                prev_significant = Some(ch);
            }
            ']' if stack.len() == 1
                && stack[0] == '['
                && brace_depth == 0
                && span_name_brackets > 0 =>
            {
                span_name_brackets -= 1;
                prev_significant = Some(ch);
            }
            '[' => {
                let frame = if in_class || brace_depth > 0 {
                    'c'
                } else {
                    '['
                };
                stack.push(frame);
                class_stage.push(if frame == 'c' { 0 } else { 2 });
                prev_significant = Some(ch);
            }
            '(' if !in_class => {
                let enclosing = verbose_frames
                    .last()
                    .map(|frame| frame.0)
                    .unwrap_or(base_verbose);
                verbose_frames.push(group_header_verbose_str(&raw[i + 1..], enclosing));
                stack.push(ch);
                class_stage.push(2);
                prev_significant = Some(ch);
            }
            '{' if !in_class => {
                // The fields brace ends span-name level (mirror
                // `find_span_close`): reset the ordinary-`[` count so
                // it cannot leak into the fields body.
                if brace_depth == 0 {
                    span_name_brackets = 0;
                }
                stack.push(ch);
                class_stage.push(2);
                brace_depth += 1;
                prev_significant = Some(ch);
            }
            ']' if stack.last().is_some_and(|f| *f == '[' || *f == 'c') && !class_first_close => {
                stack.pop();
                class_stage.pop();
                prev_significant = Some(ch);
            }
            ')' if stack.last() == Some(&'(') => {
                stack.pop();
                class_stage.pop();
                if let Some((frame_verbose, flag_directive)) = verbose_frames.pop() {
                    if flag_directive {
                        match verbose_frames.last_mut() {
                            Some(parent) => parent.0 = frame_verbose,
                            None => base_verbose = frame_verbose,
                        }
                    }
                }
                prev_significant = Some(ch);
            }
            '}' if stack.last() == Some(&'{') => {
                stack.pop();
                class_stage.pop();
                brace_depth -= 1;
                prev_significant = Some(ch);
            }
            ',' if stack.is_empty() => {
                // Depth-zero directive boundary: reset the inline `(?x)`
                // verbose state so a flag set in the piece just split does
                // not turn the next directive's `#` into a comment (each
                // directive is its own regex).
                base_verbose = false;
                parts.push(&raw[start..i]);
                start = i + ch.len_utf8();
                prev_significant = Some(ch);
            }
            _ => {
                if !ch.is_whitespace() {
                    prev_significant = Some(ch);
                }
            }
        }
    }
    parts.push(&raw[start..]);
    parts
}

/// Directives longer than this skip normalization entirely (the caller
/// falls back to the default filter when nothing else parses) instead
/// of paying a full scan — and, before the O(1) in-value lookup below,
/// a whole-stack rescan per whitespace run — on an oversized input.
const MAX_NORMALIZE_DIRECTIVE_BYTES: usize = 64 * 1024;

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
        Brace,
        Paren,
        /// A regex character class opened inside a field value: a `{`
        /// here is class content, never a brace frame (its in-value
        /// state would corrupt the field tracking above).
        Class,
    }
    // Cap the normalization scan (see `normalize_directive`): a huge
    // directive is dropped by the caller instead of paying a linear
    // scan here, and the in-value lookup below is O(1) per whitespace
    // run via this parallel brace stack rather than a whole-stack
    // rescan per run (which was O(n^2) on a deep/long directive).
    if directive.len() > MAX_NORMALIZE_DIRECTIVE_BYTES {
        return directive.trim().to_string();
    }
    let chars: Vec<char> = directive.chars().collect();
    let punctuation = |c: char| matches!(c, '[' | ']' | '{' | '}' | '=' | ',');
    let mut out = String::with_capacity(directive.len());
    let mut in_quote = false;
    let mut escaped = false;
    let mut stack: Vec<Frame> = Vec::new();
    // Parallel stack of just the brace frames' in-value state, kept in
    // sync on every push/pop/`=`/`,` below: the top is the nearest
    // enclosing brace's state, so a whitespace run reads it in O(1)
    // instead of rescanning the whole typed stack per run. Each entry
    // also carries that frame's own stack depth (the `stack.len()` with
    // the frame on top): boundary punctuation only counts at the field
    // frame's depth — a `,` inside a nested `[...]`/`{...}` value is
    // value content, not the field separator.
    let mut brace_in_values: Vec<(bool, usize)> = Vec::new();
    // Indices into `brace_in_values` of the frames currently in a value,
    // in increasing order (only the top brace frame's state ever changes,
    // and it is the largest index, so push/pop at the end maintains the
    // order): the last entry is the nearest in-value brace in O(1),
    // instead of rescanning the whole stack per whitespace run.
    let mut in_value_brace_indices: Vec<usize> = Vec::new();
    // Brace-frame count for the O(1) class-in-brace test below (kept in
    // sync on Brace push/pop, like `brace_in_values`), plus the parallel
    // per-frame class stage (`[]...]`/`[^]...]` first-`]` literal rule:
    // 0 = just opened, 1 = after leading `^`, 2 = content started).
    let mut brace_depth = 0usize;
    // Ordinary `[` brackets in a span name (mirror `find_span_close`).
    let mut span_name_brackets = 0usize;
    let mut class_stage: Vec<u8> = Vec::new();
    // Previous significant char for the quote check, tracked explicitly:
    // an escaped char (`\a`, `\{`) is pushed verbatim to `out` but must
    // NOT become prev — deriving prev by scanning `out` backwards found
    // the escaped char instead of the pre-escape char, so e.g. `=\a"..."`
    // missed that the quote starts a field value.
    let mut prev_significant: Option<char> = None;
    // Whether the most recent significant `=` was the field frame's
    // separator (the first `=` that put the frame in-value): only THAT
    // `=` hugs a boundary for the whitespace trim below. A later
    // value-internal `=` (`{msg=a= b}`) is regex content, and the run
    // after it is value whitespace to preserve, not padding to drop.
    let mut prev_eq_was_separator = false;
    // Verbose (`(?x)`) state per `(` frame (+ base state), so `#`
    // comment content is preserved verbatim and pushes/pops nothing,
    // toggles no quotes, and its whitespace is never trimmed.
    let mut verbose_frames: Vec<(bool, bool)> = Vec::new();
    let mut base_verbose = false;
    let mut in_comment = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_comment {
            out.push(ch);
            prev_eq_was_separator = false;
            if ch == '\n' {
                in_comment = false;
            }
            i += 1;
            continue;
        }
        if in_quote {
            out.push(ch);
            prev_eq_was_separator = false;
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
                prev_significant = Some('"');
            }
            i += 1;
            continue;
        }
        if escaped {
            // `\{`/`\}` (or any escaped char) outside a quote is content:
            // keep it verbatim without touching the frame stack, and
            // without updating `prev_significant` (see its declaration).
            // It does start class content, though: a later `]` closes.
            if matches!(stack.last(), Some(Frame::Class)) {
                if let Some(stage) = class_stage.last_mut() {
                    *stage = 2;
                }
            }
            escaped = false;
            prev_eq_was_separator = false;
            out.push(ch);
            i += 1;
            continue;
        }
        // `]`-first literal rule for class frames (see `class_stage`):
        // applied to every char reaching here (including the first char
        // of a whitespace run and quote/backslash chars) exactly once.
        let class_first_close = ch == ']'
            && matches!(stack.last(), Some(Frame::Class))
            && class_stage.last().copied().unwrap_or(2) < 2;
        if matches!(stack.last(), Some(Frame::Class)) {
            if let Some(stage) = class_stage.last_mut() {
                if ch == '^' && *stage == 0 {
                    *stage = 1;
                } else if *stage < 2 {
                    *stage = 2;
                }
            }
        }
        if ch == '#' && !matches!(stack.last(), Some(Frame::Class)) {
            let current_verbose = verbose_frames
                .last()
                .map(|frame| frame.0)
                .unwrap_or(base_verbose);
            if current_verbose {
                in_comment = true;
                out.push(ch);
                i += 1;
                continue;
            }
        }
        if ch == '\\' {
            escaped = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' {
            // Only a quote that starts a field value (after `=`, or after a
            // `,` at a brace-frame top) opens quote state; a bare
            // mid-value quote is regex content (see
            // `quote_starts_field_value`).
            let stack_top_is_brace = matches!(stack.last(), Some(Frame::Brace));
            if quote_starts_field_value(
                prev_significant,
                stack_top_is_brace && brace_in_values.len() == 1,
            ) {
                in_quote = true;
            }
            prev_significant = Some('"');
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
            // In-value state of the nearest enclosing brace frame that is
            // actually in a value — not merely the nearest brace: a nested
            // `{...}` inside a field value (a regex quantifier `{2, 3}`, a
            // nested class) carries no field state of its own, and its
            // commas are value content. The field frame's depth still
            // gates boundary runs below, so whitespace hugging a comma
            // inside the nested frame stays verbatim value content.
            let (in_value, field_depth) = in_value_brace_indices
                .last()
                .and_then(|&idx| brace_in_values.get(idx).copied())
                .map(|(_, depth)| (true, depth))
                .unwrap_or((false, usize::MAX));
            let prev = out.chars().last();
            // An escaped char is content, never structure: `\{`/`\=`/`\,`
            // in a regex value does not hug a boundary, so a whitespace
            // run after it is value content that must be preserved, not
            // padding to drop. The scanner consumes the char after a
            // backslash as escaped (see the `escaped` branch above);
            // in the output that is an odd run of backslashes
            // immediately before `prev` (`\\{` is an escaped backslash
            // followed by a structural `{`).
            let prev_escaped = prev.is_some_and(|p| p != '\\') && {
                let mut backslashes = 0usize;
                for c in out.chars().rev().skip(1) {
                    if c == '\\' {
                        backslashes += 1;
                    } else {
                        break;
                    }
                }
                backslashes % 2 == 1
            };
            let next = chars.get(j).copied();
            if in_value {
                // Strictly inside a field value: preserve verbatim,
                // except a run hugging the value's boundaries (`=` on
                // the left, `,`/`}` on the right) — that is padding
                // around a structural char, not value content.
                // Boundary only at the field frame's own depth: a `,`
                // (or `}`/`=`/`{`) inside a nested bracket/brace of the
                // value is content, and whitespace hugging it is value
                // whitespace, not padding.
                let at_field_depth = stack.len() == field_depth;
                let boundary = at_field_depth
                    && ((!prev_escaped
                        && prev.is_some_and(|p| {
                            matches!(p, '{' | ',') || (p == '=' && prev_eq_was_separator)
                        }))
                        || next.is_some_and(|n| matches!(n, ',' | '}')));
                if !boundary {
                    out.extend(&chars[i..j]);
                }
            } else {
                // `::` separators in target/span names: at depth zero
                // (`my_crate :: module`) and at span-bracket depth
                // (`t[my_crate :: module]`, where the stack top is the
                // span `[...]` frame): padding around them otherwise
                // reaches the parser inside the name token and never
                // matches. Deeper contexts (a field value's regex
                // class/parens/braces) keep their whitespace verbatim —
                // the in-value branch above already handles brace
                // values, and a class/paren top here is never a span
                // name. Drop a run adjacent to a `:` only when the
                // colon sits between identifier chars (or another
                // `:`), so a stray colon in other content is untouched.
                let colon_adjacent = (stack.is_empty()
                    || matches!(stack.last(), Some(Frame::Bracket)))
                    && !prev_escaped
                    && ((prev == Some(':')
                        && next.is_some_and(|n| n.is_alphanumeric() || n == '_' || n == ':'))
                        || (next == Some(':')
                            && prev.is_some_and(|p| p.is_alphanumeric() || p == '_' || p == ':')));
                // Inside the span-name brackets every run is name
                // content (including runs hugging an ordinary
                // `(`/`[` ordinary name char), except `::` padding
                // (the colon rule above still drops it) and runs
                // hugging the STRUCTURAL delimiters — the span's own
                // opening `[`, its closing `]`, or the fields `{` —
                // which remain padding to drop.
                let in_span_name = stack.len() == 1
                    && matches!(stack.first(), Some(Frame::Bracket))
                    && brace_depth == 0;
                // Only a STRUCTURAL delimiter hugs: an ordinary `[`/`]`
                // inside the span name (`span_name_brackets > 0`) is name
                // content, so padding next to it is preserved verbatim.
                // The fields `{` is exempt from that gate: it ends the
                // span-name level (and resets the ordinary-`[` count) at
                // ANY bracket depth, so padding before it is structural
                // padding even inside an ordinary `[…` name run.
                let structural_hug = next == Some('{')
                    || (span_name_brackets == 0
                        && ((!prev_escaped && prev == Some('[')) || next == Some(']')));
                let adjacent = (!in_span_name || structural_hug)
                    && ((!prev_escaped && prev.is_some_and(punctuation))
                        || next.is_some_and(punctuation))
                    || colon_adjacent;
                if !adjacent && prev.is_some() && next.is_some() {
                    // Internal whitespace runs in names (span/target names
                    // with spaces) are preserved verbatim — collapsing a
                    // run to one space renamed `my  span` to a different
                    // span. Only punctuation-adjacent padding is dropped.
                    out.extend(&chars[i..j]);
                }
            }
            i = j;
            continue;
        }
        let mut eq_was_separator = false;
        match ch {
            // Span-name level: `(`/`[` are ordinary name characters
            // (mirror `find_span_close`).
            '[' | '('
                if stack.len() == 1
                    && matches!(stack.first(), Some(Frame::Bracket))
                    && brace_depth == 0 =>
            {
                if ch == '[' {
                    span_name_brackets += 1;
                }
            }
            ']' if stack.len() == 1
                && matches!(stack.first(), Some(Frame::Bracket))
                && brace_depth == 0
                && span_name_brackets > 0 =>
            {
                span_name_brackets -= 1;
            }
            '[' => {
                let in_class = matches!(stack.last(), Some(Frame::Class));
                let frame = if in_class || brace_depth > 0 {
                    Frame::Class
                } else {
                    Frame::Bracket
                };
                let is_class_frame = matches!(frame, Frame::Class);
                stack.push(frame);
                class_stage.push(if is_class_frame { 0 } else { 2 });
            }
            '(' => {
                if !matches!(stack.last(), Some(Frame::Class)) {
                    let enclosing = verbose_frames
                        .last()
                        .map(|frame| frame.0)
                        .unwrap_or(base_verbose);
                    verbose_frames.push(group_verbose_state(&chars, i + 1, enclosing));
                    stack.push(Frame::Paren);
                    class_stage.push(2);
                }
            }
            '{' => {
                if !matches!(stack.last(), Some(Frame::Class)) {
                    // The fields brace ends span-name level (mirror
                    // `find_span_close`): reset the ordinary-`[`
                    // count so it cannot leak into the fields body.
                    if brace_depth == 0 {
                        span_name_brackets = 0;
                    }
                    stack.push(Frame::Brace);
                    class_stage.push(2);
                    brace_depth += 1;
                    brace_in_values.push((false, stack.len()));
                }
            }
            ']' => {
                if matches!(stack.last(), Some(Frame::Bracket | Frame::Class)) && !class_first_close
                {
                    stack.pop();
                    class_stage.pop();
                }
            }
            ')' => {
                if matches!(stack.last(), Some(Frame::Paren)) {
                    stack.pop();
                    class_stage.pop();
                    if let Some((frame_verbose, flag_directive)) = verbose_frames.pop() {
                        if flag_directive {
                            match verbose_frames.last_mut() {
                                Some(parent) => parent.0 = frame_verbose,
                                None => base_verbose = frame_verbose,
                            }
                        }
                    }
                }
            }
            '}' => {
                if matches!(stack.last(), Some(Frame::Brace)) {
                    stack.pop();
                    class_stage.pop();
                    brace_depth -= 1;
                    // The popped frame is the largest brace index, so when
                    // it was in a value it is the last in-value index.
                    if brace_in_values.last().is_some_and(|(v, _)| *v) {
                        in_value_brace_indices.pop();
                    }
                    brace_in_values.pop();
                }
            }
            '=' => {
                // Only the fields frame's first `=` is the separator:
                // a nested brace inside a value (a quantifier or
                // alternation group) carries no field state, and
                // marking it in-value corrupted the boundary rule
                // for the runs that follow it.
                if matches!(stack.last(), Some(Frame::Brace)) && brace_in_values.len() == 1 {
                    if let Some(top) = brace_in_values.last_mut() {
                        if !top.0 {
                            // The first `=` at this frame is the field
                            // separator (see `prev_eq_was_separator`).
                            eq_was_separator = true;
                            top.0 = true;
                            let idx = brace_in_values.len() - 1;
                            in_value_brace_indices.push(idx);
                        }
                    }
                }
            }
            ',' => {
                if matches!(stack.last(), Some(Frame::Brace)) && brace_in_values.len() == 1 {
                    if let Some(top) = brace_in_values.last_mut() {
                        if top.0 {
                            top.0 = false;
                            let idx = brace_in_values.len() - 1;
                            if in_value_brace_indices.last() == Some(&idx) {
                                in_value_brace_indices.pop();
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        // Non-whitespace, non-escaped structural/content char (whitespace
        // runs are handled above): it is the new prev_significant.
        prev_significant = Some(ch);
        prev_eq_was_separator = ch == '=' && eq_was_separator;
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
    let mut class_stage: Vec<u8> = Vec::new();
    let mut brace_depth = 0usize;
    let mut span_name_brackets = 0usize;
    let mut in_quote = false;
    let mut escaped = false;
    let mut prev_significant: Option<char> = None;
    // Verbose (`(?x)`) state per `(` frame (+ base state), so a `}`/
    // `]` inside an x-mode comment cannot pop the span/fields frames
    // and expose the field's `=` as the level separator.
    let mut verbose_frames: Vec<(bool, bool)> = Vec::new();
    let mut base_verbose = false;
    let mut in_comment = false;
    for (i, ch) in directive.char_indices() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
                prev_significant = Some('"');
            }
            continue;
        }
        if escaped {
            // Escaped char is content, never structure/significant: prev
            // remains the pre-escape char for the next quote check.
            if matches!(stack.last(), Some(&'c')) {
                if let Some(stage) = class_stage.last_mut() {
                    *stage = 2;
                }
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        let in_class = stack.last() == Some(&'c');
        let class_first_close =
            ch == ']' && in_class && class_stage.last().copied().unwrap_or(2) < 2;
        if in_class {
            if let Some(stage) = class_stage.last_mut() {
                if ch == '^' && *stage == 0 {
                    *stage = 1;
                } else if *stage < 2 {
                    *stage = 2;
                }
            }
        }
        if ch == '#' && !in_class {
            let current_verbose = verbose_frames
                .last()
                .map(|frame| frame.0)
                .unwrap_or(base_verbose);
            if current_verbose {
                in_comment = true;
                continue;
            }
        }
        match ch {
            '"' if quote_starts_field_value(
                prev_significant,
                brace_depth == 1 && stack.last() == Some(&'{'),
            ) =>
            {
                in_quote = true;
            }
            '[' | '(' if stack.len() == 1 && stack[0] == '[' && brace_depth == 0 && !in_class => {
                if ch == '[' {
                    span_name_brackets += 1;
                }
                prev_significant = Some(ch);
            }
            ']' if stack.len() == 1
                && stack[0] == '['
                && brace_depth == 0
                && span_name_brackets > 0 =>
            {
                span_name_brackets -= 1;
                prev_significant = Some(ch);
            }
            '[' => {
                let frame = if in_class || brace_depth > 0 {
                    'c'
                } else {
                    '['
                };
                stack.push(frame);
                class_stage.push(if frame == 'c' { 0 } else { 2 });
                prev_significant = Some(ch);
            }
            '(' if !in_class => {
                let enclosing = verbose_frames
                    .last()
                    .map(|frame| frame.0)
                    .unwrap_or(base_verbose);
                verbose_frames.push(group_header_verbose_str(&directive[i + 1..], enclosing));
                stack.push(ch);
                class_stage.push(2);
                prev_significant = Some(ch);
            }
            '{' if !in_class => {
                // The fields brace ends span-name level (mirror
                // `find_span_close`): reset the ordinary-`[` count.
                if brace_depth == 0 {
                    span_name_brackets = 0;
                }
                stack.push(ch);
                class_stage.push(2);
                brace_depth += 1;
                prev_significant = Some(ch);
            }
            ']' if stack.last().is_some_and(|f| *f == '[' || *f == 'c') && !class_first_close => {
                stack.pop();
                class_stage.pop();
                prev_significant = Some(ch);
            }
            ')' if stack.last() == Some(&'(') => {
                stack.pop();
                class_stage.pop();
                if let Some((frame_verbose, flag_directive)) = verbose_frames.pop() {
                    if flag_directive {
                        match verbose_frames.last_mut() {
                            Some(parent) => parent.0 = frame_verbose,
                            None => base_verbose = frame_verbose,
                        }
                    }
                }
                prev_significant = Some(ch);
            }
            '}' if stack.last() == Some(&'{') => {
                stack.pop();
                class_stage.pop();
                brace_depth -= 1;
                prev_significant = Some(ch);
            }
            '=' if stack.is_empty() => return Some(i),
            _ => {
                if !ch.is_whitespace() {
                    prev_significant = Some(ch);
                }
            }
        }
    }
    None
}

/// Normalizes one directive: removes punctuation-adjacent padding, then
/// drops an empty target or level side (`"=debug"`, `"target="`).
/// Whitespace-only directives normalize to empty and are dropped by the
/// caller.
fn normalize_directive(directive: &str) -> String {
    // Oversized input falls back (to nothing here, to the default
    // filter in the caller when nothing else parses) before any scan.
    if directive.len() > MAX_NORMALIZE_DIRECTIVE_BYTES {
        return String::new();
    }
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
    let mut class_stage: Vec<u8> = Vec::new();
    let mut brace_depth = 0usize;
    let mut span_name_brackets = 0usize;
    let mut in_quote = false;
    let mut escaped = false;
    let mut prev_significant: Option<char> = None;
    // Verbose (`(?x)`) state per `(` frame (+ base state), so `#`
    // comment content pushes/pops nothing and toggles no quotes.
    let mut verbose_frames: Vec<(bool, bool)> = Vec::new();
    let mut base_verbose = false;
    let mut in_comment = false;
    for (i, ch) in segment.char_indices() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
                prev_significant = Some('"');
            }
            continue;
        }
        if escaped {
            // Escaped char is content, never structure/significant: prev
            // remains the pre-escape char for the next quote check.
            if matches!(stack.last(), Some(&'c')) {
                if let Some(stage) = class_stage.last_mut() {
                    *stage = 2;
                }
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        let in_class = stack.last() == Some(&'c');
        let class_first_close =
            ch == ']' && in_class && class_stage.last().copied().unwrap_or(2) < 2;
        if in_class {
            if let Some(stage) = class_stage.last_mut() {
                if ch == '^' && *stage == 0 {
                    *stage = 1;
                } else if *stage < 2 {
                    *stage = 2;
                }
            }
        }
        if ch == '#' && !in_class {
            let current_verbose = verbose_frames
                .last()
                .map(|frame| frame.0)
                .unwrap_or(base_verbose);
            if current_verbose {
                in_comment = true;
                continue;
            }
        }
        match ch {
            '"' if quote_starts_field_value(
                prev_significant,
                brace_depth == 1 && stack.last() == Some(&'{'),
            ) =>
            {
                in_quote = true;
            }
            '[' | '(' if stack.len() == 1 && stack[0] == '[' && brace_depth == 0 && !in_class => {
                if ch == '[' {
                    span_name_brackets += 1;
                }
                prev_significant = Some(ch);
            }
            ']' if stack.len() == 1
                && stack[0] == '['
                && brace_depth == 0
                && span_name_brackets > 0 =>
            {
                span_name_brackets -= 1;
                prev_significant = Some(ch);
            }
            '[' => {
                let frame = if in_class || brace_depth > 0 {
                    'c'
                } else {
                    '['
                };
                stack.push(frame);
                class_stage.push(if frame == 'c' { 0 } else { 2 });
                prev_significant = Some(ch);
            }
            '(' if !in_class => {
                let enclosing = verbose_frames
                    .last()
                    .map(|frame| frame.0)
                    .unwrap_or(base_verbose);
                verbose_frames.push(group_header_verbose_str(&segment[i + 1..], enclosing));
                stack.push(ch);
                class_stage.push(2);
                prev_significant = Some(ch);
            }
            '{' if !in_class => {
                // The fields brace ends span-name level (mirror
                // `find_span_close`): reset the ordinary-`[` count.
                if brace_depth == 0 {
                    span_name_brackets = 0;
                }
                stack.push(ch);
                class_stage.push(2);
                brace_depth += 1;
                prev_significant = Some(ch);
            }
            ']' if stack.last().is_some_and(|f| *f == '[' || *f == 'c') && !class_first_close => {
                stack.pop();
                class_stage.pop();
                prev_significant = Some(ch);
            }
            ')' if stack.last() == Some(&'(') => {
                stack.pop();
                class_stage.pop();
                if let Some((frame_verbose, flag_directive)) = verbose_frames.pop() {
                    if flag_directive {
                        match verbose_frames.last_mut() {
                            Some(parent) => parent.0 = frame_verbose,
                            None => base_verbose = frame_verbose,
                        }
                    }
                }
                prev_significant = Some(ch);
            }
            '}' if stack.last() == Some(&'{') => {
                stack.pop();
                class_stage.pop();
                brace_depth -= 1;
                prev_significant = Some(ch);
            }
            _ => {
                if !ch.is_whitespace() {
                    prev_significant = Some(ch);
                }
            }
        }
    }
    !stack.is_empty() || in_quote || in_comment
}

/// Splits a salvage segment on its raw commas, but not on commas
/// inside a quoted span value: `t[{msg="a,b"}]` is one field whose
/// quoted comma (and any quoted `}`) is content, so a quote-blind
/// `split(',')` would shred it and end the value early. Backslash
/// escapes are consumed like in [`split_directives`].
fn split_salvage_pieces(segment: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut stack: Vec<char> = Vec::new();
    let mut class_stage: Vec<u8> = Vec::new();
    let mut brace_depth = 0usize;
    let mut span_name_brackets = 0usize;
    let mut in_quote = false;
    let mut escaped = false;
    let mut prev_significant: Option<char> = None;
    let mut start = 0;
    // Verbose (`(?x)`) state per `(` frame (+ base state), so `#`
    // comment content splits nothing, pushes/pops nothing, and
    // toggles no quotes.
    let mut verbose_frames: Vec<(bool, bool)> = Vec::new();
    let mut base_verbose = false;
    let mut in_comment = false;
    for (i, ch) in segment.char_indices() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
                prev_significant = Some('"');
            }
            continue;
        }
        if escaped {
            // Escaped char is content, never structure/significant: prev
            // remains the pre-escape char for the next quote check.
            if matches!(stack.last(), Some(&'c')) {
                if let Some(stage) = class_stage.last_mut() {
                    *stage = 2;
                }
            }
            escaped = false;
            continue;
        }
        let in_class = stack.last() == Some(&'c');
        let class_first_close =
            ch == ']' && in_class && class_stage.last().copied().unwrap_or(2) < 2;
        if in_class {
            if let Some(stage) = class_stage.last_mut() {
                if ch == '^' && *stage == 0 {
                    *stage = 1;
                } else if *stage < 2 {
                    *stage = 2;
                }
            }
        }
        if ch == '#' && !in_class {
            let current_verbose = verbose_frames
                .last()
                .map(|frame| frame.0)
                .unwrap_or(base_verbose);
            if current_verbose {
                in_comment = true;
                continue;
            }
        }
        match ch {
            '\\' => escaped = true,
            '"' if quote_starts_field_value(
                prev_significant,
                brace_depth == 1 && stack.last() == Some(&'{'),
            ) =>
            {
                in_quote = true;
            }
            '[' | '(' if stack.len() == 1 && stack[0] == '[' && brace_depth == 0 && !in_class => {
                if ch == '[' {
                    span_name_brackets += 1;
                }
                prev_significant = Some(ch);
            }
            ']' if stack.len() == 1
                && stack[0] == '['
                && brace_depth == 0
                && span_name_brackets > 0 =>
            {
                span_name_brackets -= 1;
                prev_significant = Some(ch);
            }
            '[' => {
                let frame = if in_class || brace_depth > 0 {
                    'c'
                } else {
                    '['
                };
                stack.push(frame);
                class_stage.push(if frame == 'c' { 0 } else { 2 });
                prev_significant = Some(ch);
            }
            '(' if !in_class => {
                let enclosing = verbose_frames
                    .last()
                    .map(|frame| frame.0)
                    .unwrap_or(base_verbose);
                verbose_frames.push(group_header_verbose_str(&segment[i + 1..], enclosing));
                stack.push(ch);
                class_stage.push(2);
                prev_significant = Some(ch);
            }
            '{' if !in_class => {
                // The fields brace ends span-name level (mirror
                // `find_span_close`): reset the ordinary-`[` count.
                if brace_depth == 0 {
                    span_name_brackets = 0;
                }
                stack.push(ch);
                class_stage.push(2);
                brace_depth += 1;
                prev_significant = Some(ch);
            }
            ']' if stack.last().is_some_and(|f| *f == '[' || *f == 'c') && !class_first_close => {
                stack.pop();
                class_stage.pop();
                prev_significant = Some(ch);
            }
            ')' if stack.last() == Some(&'(') => {
                stack.pop();
                class_stage.pop();
                if let Some((frame_verbose, flag_directive)) = verbose_frames.pop() {
                    if flag_directive {
                        match verbose_frames.last_mut() {
                            Some(parent) => parent.0 = frame_verbose,
                            None => base_verbose = frame_verbose,
                        }
                    }
                }
                prev_significant = Some(ch);
            }
            '}' if stack.last() == Some(&'{') => {
                stack.pop();
                class_stage.pop();
                brace_depth -= 1;
                prev_significant = Some(ch);
            }
            ',' => {
                pieces.push(&segment[start..i]);
                start = i + ch.len_utf8();
                prev_significant = Some(ch);
            }
            _ => {
                if !ch.is_whitespace() {
                    prev_significant = Some(ch);
                }
            }
        }
    }
    if in_quote || in_comment {
        // Unclosed quote (or unterminated verbose-mode `#` comment) at
        // the end: the aware scan above never split on commas after the
        // quote/comment opened, so the whole tail is one piece and no
        // sibling after it can salvage. Fall back to a raw comma split
        // for the current piece (the one holding the quote/comment):
        // pieces already split before it stay as they are, and the raw
        // split of the tail at least exposes the absorbed siblings as
        // pieces.
        for piece in segment[start..].split(',') {
            pieces.push(piece);
        }
    } else {
        pieces.push(&segment[start..]);
    }
    pieces
}

/// Whether `piece` (one comma-separated salvage piece after the first)
/// starts a fresh bracketed directive — any directive-start bracket
/// pattern, so an absorbed sibling is detected in every spelling:
/// `valid[{y=2}]=debug` (target + fields), `valid[span{y=2}]=debug`
/// (target + named span), `valid[span]=debug` (span-only, no fields),
/// `[{y=2}]=debug` (empty target), `[span{y=2}]=debug` /
/// `[span]=debug` (empty-target span-only), and padded forms of any of
/// these (` valid [{y=2}]`, `[ span {y=2} ]`, ...). A field continuation
/// piece either carries its own `=` before any bracket or has
/// brackets/`=` in the head, so it does not qualify: the head scan stops
/// at the first `=`/brace and requires a `[` next.
fn fresh_bracketed_directive_piece(piece: &str) -> bool {
    let piece = piece.trim_start();
    if piece.is_empty() {
        return false;
    }
    // One `[...]` group starting at `group` (pointing at `[`): after `[`
    // and any padding, either `{` (field list) or a span name followed by
    // padding and `{` (span + fields) or `]` (span-only). Anything else
    // (a regex class, `[]=`, ...) is not a directive start.
    fn bracket_group_is_directive_start(group: &str) -> bool {
        // A pure regex range class (`a-z`, `a-zA-Z`, `0-9`, …): repeated
        // single-char `-` single-char ranges over ASCII alphanumerics,
        // nothing else. A span *named* exactly that is indistinguishable
        // from the class in a field's regex value (`{msg=[a-z]}`), so
        // the class reading wins for the span-only form.
        fn is_pure_range_class(name: &str) -> bool {
            let name = name.strip_prefix('^').unwrap_or(name);
            let chars: Vec<char> = name.chars().collect();
            chars.len() >= 3
                && chars.len() % 3 == 0
                && chars.iter().enumerate().all(|(idx, &c)| {
                    if idx % 3 == 1 {
                        c == '-'
                    } else {
                        c.is_ascii_alphanumeric()
                    }
                })
        }
        let after_open = group[1..].trim_start();
        if after_open.starts_with('{') {
            return true;
        }
        // Span name candidate: any run of chars other than the group
        // delimiters (`]`/`{`/`}`), trimmed — so spaced (`my span`),
        // colon (`ns:span`) and unicode span names count, where the old
        // ASCII identifier-ish run missed them entirely. `=` is NOT a
        // delimiter: upstream span names may contain `=` (and start with
        // a digit), and the span+fields form is told apart from a field
        // list by the `{` that follows the name — a fields-only group
        // starts with `{` outright (handled above), so an `=`-bearing or
        // digit-starting name followed by `{` is a named span, never a
        // field. The looser name is therefore only accepted for the
        // span+fields (`{`) form below; the span-only (`]`) form keeps
        // the strict letter/`_` start and no `=`, so a regex class
        // (`[a-z]}…`, `[^a-z]…`, `[0-9]…`) is still never a directive
        // start there.
        // Balance ordinary `[` inside the name candidate: a nested
        // `]`/`}` is name content until its `[` closes, so those
        // delimiters only count at bracket depth zero
        // (`[a[b]c]=debug` is a span named `a[b]c`, not a class ending
        // at the inner `]`). A `{` is different: it opens the fields
        // list, so it ends the span name at ANY bracket depth
        // (`[a[b{c]=…` is a span named `a[b` with fields, not a name
        // swallowing the brace as nested content).
        let mut bracket_depth = 0usize;
        let Some((name_end, delimiter)) = after_open.char_indices().find(|&(_, c)| match c {
            '[' => {
                bracket_depth += 1;
                false
            }
            ']' if bracket_depth > 0 => {
                bracket_depth -= 1;
                false
            }
            '{' => true,
            ']' | '}' => bracket_depth == 0,
            _ => false,
        }) else {
            return false;
        };
        let name = after_open[..name_end].trim();
        let Some(first) = name.chars().next() else {
            return false;
        };
        match delimiter {
            '{' => true,
            ']' => {
                if !(first.is_alphabetic() || first == '_')
                    || is_pure_range_class(name)
                    || name.contains('=')
                {
                    return false;
                }
                // Span-only form: the closing `]` must be the directive's
                // own — followed by padding, then `=` (the level
                // separator). A bare `[bar]` piece (nothing after the
                // `]`) is a regex-class piece of some field value, not
                // a span-only directive start: class pieces appear as
                // whole salvage fragments (`…,[bar],…`), and treating
                // one as a fresh directive split real siblings at the
                // class. A class `]` inside a value is likewise
                // followed by `}`/`]` content, never by `=`.
                let after_close = after_open[name_end + delimiter.len_utf8()..].trim_start();
                after_close.starts_with('=')
            }
            _ => false,
        }
    }
    let bytes = piece.as_bytes();
    if bytes[0] == b'[' {
        return bracket_group_is_directive_start(piece);
    }
    // Bare target head: identifier/path chars up to the first `[`, with
    // padding allowed between the head and the bracket — and around the
    // `::` module-path separators inside the head (`my_crate :: module
    // [{y=2}]`): the contiguous scan below used to stop at the padding
    // before `::` and never reach the bracket. An `=` or brace in the
    // head means this piece is a field continuation, not a head.
    let is_head_byte = |b: u8| {
        // Bytes >= 0x80 are the lead/continuation bytes of a UTF-8
        // multibyte name char (e.g. `café[...]`): accept them as target
        // name chars byte-wise, where an ASCII-only head scan stopped at
        // `caf` and missed the bracketed directive entirely.
        b >= 0x80 || (b as char).is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.')
    };
    let mut i = 0;
    loop {
        while i < bytes.len() && is_head_byte(bytes[i]) {
            i += 1;
        }
        if i == 0 {
            return false;
        }
        // Padding run: resume the head only when it precedes a `:` (the
        // rest of a padded `::` separator); otherwise it is the padding
        // between the head and the bracket, handled after the loop.
        let mut j = i;
        while j < bytes.len() && (bytes[j] as char).is_whitespace() {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b':' {
            i = j;
            while i < bytes.len() && bytes[i] == b':' {
                i += 1;
            }
            while i < bytes.len() && (bytes[i] as char).is_whitespace() {
                i += 1;
            }
            continue;
        }
        // Padding after a `::` already consumed as head bytes
        // (`valid:: module [...]`): the head run above stopped at the
        // padding right after the colons, so resume the head at the
        // next segment instead of mistaking it for the bracket padding.
        if i > 0 && bytes[i - 1] == b':' && j < bytes.len() && is_head_byte(bytes[j]) {
            i = j;
            continue;
        }
        i = j;
        break;
    }
    i < bytes.len() && bytes[i] == b'[' && bracket_group_is_directive_start(&piece[i..])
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
/// Bounded piece salvage for an unbalanced segment (see the salvage
/// comment in [`collect_directives`]): re-split on raw commas and try
/// longest combinations first. The candidate-byte *and* parse-attempt
/// budgets are *per start piece*: an oversized/exhausted candidate is
/// skipped (shorter combinations from the same start, then later
/// starts, still get their turn) instead of aborting the whole
/// salvage, and both budgets reset at each start so early longest
/// joins from a broken head cannot exhaust it for the valid directives
/// starting later.
fn salvage_unbalanced_directive(
    directive: &str,
    valid: &mut Vec<tracing_subscriber::filter::Directive>,
) {
    if !directive_has_unbalanced(directive) {
        return;
    }
    let pieces: Vec<&str> = split_salvage_pieces(directive);
    // Bounded salvage: the longest-first search below is O(pieces^3) in
    // candidate bytes, so a multi-KB unbalanced `RUST_LOG` (one segment
    // absorbing thousands of comma pieces) would stall startup joining
    // and re-parsing ever-longer candidates. Cap the pieces considered
    // and, per start, the parse attempts and candidate bytes joined;
    // past the pieces cap the segment simply yields nothing (the
    // caller falls back to the default filter when nothing else
    // parsed).
    const MAX_SALVAGE_PIECES: usize = 64;
    // Parse attempts are counted TOTAL across all starts (a per-start cap
    // of 256 could never bind: with the 64-piece cap a start tries at most
    // 64 joins, so the old per-start budget was dead code). The total cap
    // is the natural bound of the search itself — every (start, end) pair
    // once is 64*65/2 = 2080 attempts at the piece cap — so a valid
    // sibling at the last start is never starved by earlier starts'
    // longest-first joins, while the whole salvage stays bounded.
    const MAX_SALVAGE_TOTAL_ATTEMPTS: usize = 4096;
    const MAX_SALVAGE_CANDIDATE_BYTES: usize = 64 * 1024;
    if pieces.len() < 2 || pieces.len() > MAX_SALVAGE_PIECES {
        return;
    }
    // Prefix sums of piece lengths, so a candidate's joined length is
    // estimated BEFORE allocating the join: oversized candidates are
    // skipped without paying the join allocation at all (the old
    // post-join length check paid it first, and the cumulative byte
    // budget after it rarely bound anything).
    let mut prefix_lens: Vec<usize> = Vec::with_capacity(pieces.len() + 1);
    prefix_lens.push(0);
    for piece in &pieces {
        prefix_lens.push(prefix_lens.last().copied().unwrap_or(0) + piece.len());
    }
    let estimated_len = |start: usize, end: usize| -> usize {
        (prefix_lens[end] - prefix_lens[start]) + (end - start - 1)
    };
    let mut total_attempts = 0usize;
    let mut start = 0;
    while start < pieces.len() {
        // Per-start byte budget (reset): see the fn doc above. Parse
        // attempts are counted across starts (`total_attempts`).
        let mut candidate_bytes = 0usize;
        let mut consumed = None;
        for end in (start + 1..=pieces.len()).rev() {
            total_attempts += 1;
            if total_attempts > MAX_SALVAGE_TOTAL_ATTEMPTS {
                // Per-start exhaustion, not whole-salvage failure: abandon
                // this start's remaining joins and move to the next start
                // (each later start likewise breaks on its first attempt
                // while the total budget stays spent, so the scan still
                // terminates promptly).
                break;
            }
            if estimated_len(start, end) > MAX_SALVAGE_CANDIDATE_BYTES {
                // Oversized candidate: skip it WITHOUT allocating the
                // join, and try shorter combinations from this start
                // (and later starts) instead of losing every sibling.
                continue;
            }
            let joined = pieces[start..end].join(",");
            let candidate = normalize_directive(&joined);
            if candidate.is_empty() {
                continue;
            }
            if let Some(parsed) = parse_directive_lenient(&candidate) {
                // The cumulative candidate-byte budget counts only
                // candidates that actually parse: failed longest joins
                // are bounded by the attempt budget above, and counting
                // their bytes broke out of this start's longest loop
                // before the shorter same-start candidates (often the
                // valid directive) were ever tried. A parsed but
                // over-budget candidate is skipped for a shorter one
                // from this same start instead of abandoning the start.
                candidate_bytes += joined.len();
                if candidate_bytes > MAX_SALVAGE_CANDIDATE_BYTES {
                    continue;
                }
                // Longest-first must not let a broken head swallow a
                // bracketed sibling as one of its fields
                // (`bad[{x=1,valid[{y=2}]=debug` parses as `bad` with a
                // bogus field instead of yielding `valid[...]`): when
                // a later piece starts a fresh bracketed directive,
                // split there first and let the sibling parse on its
                // own instead of accepting the swallowing candidate.
                if let Some(split_at) =
                    (start + 1..end).find(|&k| fresh_bracketed_directive_piece(pieces[k]))
                {
                    consumed = Some(split_at);
                    break;
                }
                valid.push(parsed);
                consumed = Some(end);
                break;
            }
        }
        start = consumed.unwrap_or(start + 1);
    }
}

/// One field of a custom-parsed directive segment (see
/// [`parse_directive_lenient`]).
struct SegmentField {
    name: String,
    value: Option<String>,
}

/// The byte index of the `]` matching the `[` at `open`, using the same
/// typed-stack/quote discipline as [`split_directives`].
fn find_span_close(s: &str, open: usize) -> Option<usize> {
    let mut stack: Vec<char> = vec!['['];
    let mut class_stage: Vec<u8> = vec![2];
    // Ordinary `[` brackets seen in the span name itself (see the
    // span-name-level arms below): their balancing `]` is name content.
    let mut span_name_brackets = 0usize;
    let mut brace_depth = 0usize;
    let mut in_quote = false;
    let mut escaped = false;
    let mut prev_significant: Option<char> = None;
    // Verbose (`(?x)`) state per `(` frame (plus the base state bare
    // directives at zero paren depth propagate to), so `#` comment
    // content is skipped for frame purposes: a `(`, `)` or `]` inside
    // an x-mode comment is not span structure.
    let mut verbose_frames: Vec<(bool, bool)> = Vec::new();
    let mut base_verbose = false;
    let mut in_comment = false;
    for (offset, ch) in s[open..].char_indices() {
        let i = open + offset;
        if offset == 0 {
            continue;
        }
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
                prev_significant = Some('"');
            }
            continue;
        }
        if escaped {
            if matches!(stack.last(), Some(&'c')) {
                if let Some(stage) = class_stage.last_mut() {
                    *stage = 2;
                }
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        let in_class = stack.last() == Some(&'c');
        let class_first_close =
            ch == ']' && in_class && class_stage.last().copied().unwrap_or(2) < 2;
        if in_class {
            if let Some(stage) = class_stage.last_mut() {
                if ch == '^' && *stage == 0 {
                    *stage = 1;
                } else if *stage < 2 {
                    *stage = 2;
                }
            }
        }
        if ch == '#' && !in_class {
            let current_verbose = verbose_frames
                .last()
                .map(|frame| frame.0)
                .unwrap_or(base_verbose);
            if current_verbose {
                in_comment = true;
                continue;
            }
        }
        match ch {
            '"' if quote_starts_field_value(
                prev_significant,
                brace_depth == 1 && stack.last() == Some(&'{'),
            ) =>
            {
                in_quote = true;
            }
            // At the span-name level (only the initial `[` frame, no
            // fields brace open yet) parens/brackets are ordinary name
            // characters: a span named `a(b)` or `a[b]` must not open a
            // group/class frame whose closer never comes (or worse,
            // consumes the span's own `]`). Frame tracking resumes
            // inside the fields `{...}` (`brace_depth > 0`), where
            // parens/classes are regex structure again.
            '[' | '(' if stack.len() == 1 && brace_depth == 0 && !in_class => {
                if ch == '[' {
                    span_name_brackets += 1;
                }
                prev_significant = Some(ch);
            }
            ']' if stack.len() == 1 && brace_depth == 0 && span_name_brackets > 0 => {
                // The `]` balancing an ordinary `[` in the span name.
                span_name_brackets -= 1;
                prev_significant = Some(ch);
            }
            '[' => {
                let frame = if in_class || brace_depth > 0 {
                    'c'
                } else {
                    '['
                };
                stack.push(frame);
                class_stage.push(if frame == 'c' { 0 } else { 2 });
                prev_significant = Some(ch);
            }
            '(' if !in_class => {
                let enclosing = verbose_frames
                    .last()
                    .map(|frame| frame.0)
                    .unwrap_or(base_verbose);
                verbose_frames.push(group_header_verbose_str(&s[i + 1..], enclosing));
                stack.push(ch);
                class_stage.push(2);
                prev_significant = Some(ch);
            }
            '{' if !in_class => {
                // The fields brace ends span-name level: any ordinary
                // `[` in the name is done, so reset its bracket count
                // instead of letting it leak into the fields body.
                if brace_depth == 0 {
                    span_name_brackets = 0;
                }
                stack.push(ch);
                class_stage.push(2);
                brace_depth += 1;
                prev_significant = Some(ch);
            }
            ']' if stack.last().is_some_and(|f| *f == '[' || *f == 'c') && !class_first_close => {
                stack.pop();
                class_stage.pop();
                if stack.is_empty() {
                    return Some(i);
                }
                prev_significant = Some(ch);
            }
            ')' if stack.last() == Some(&'(') => {
                stack.pop();
                class_stage.pop();
                if let Some((frame_verbose, flag_directive)) = verbose_frames.pop() {
                    if flag_directive {
                        match verbose_frames.last_mut() {
                            Some(parent) => parent.0 = frame_verbose,
                            None => base_verbose = frame_verbose,
                        }
                    }
                }
                prev_significant = Some(ch);
            }
            '}' if stack.last() == Some(&'{') => {
                stack.pop();
                class_stage.pop();
                brace_depth -= 1;
                prev_significant = Some(ch);
            }
            _ => {
                if !ch.is_whitespace() {
                    prev_significant = Some(ch);
                }
            }
        }
    }
    None
}

/// Splits a field-list body on top-level commas (field-frame depth),
/// respecting nested brackets/braces, quoted values and escapes — the
/// grammar the upstream tokenizer should have used for regex values
/// (`value` runs until the next top-level `,` or the closing `}`).
fn split_field_pieces(body: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut stack: Vec<char> = Vec::new();
    let mut class_stage: Vec<u8> = Vec::new();
    let mut in_quote = false;
    let mut escaped = false;
    let mut prev_significant: Option<char> = None;
    let mut start = 0;
    // Verbose (`(?x)`) state per `(` frame (+ base state for bare
    // directives), so `#` comment content is skipped for frame/
    // splitting purposes: a comma or paren inside an x-mode comment
    // does not split the field or open a group.
    let mut verbose_frames: Vec<(bool, bool)> = Vec::new();
    let mut base_verbose = false;
    let mut in_comment = false;
    for (i, ch) in body.char_indices() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
                prev_significant = Some('"');
            }
            continue;
        }
        if escaped {
            if matches!(stack.last(), Some(&'[')) {
                if let Some(stage) = class_stage.last_mut() {
                    *stage = 2;
                }
            }
            escaped = false;
            continue;
        }
        // `]`-first literal rule for the `[` class frames.
        let class_first_close = ch == ']'
            && matches!(stack.last(), Some(&'['))
            && class_stage.last().copied().unwrap_or(2) < 2;
        if matches!(stack.last(), Some(&'[')) {
            if let Some(stage) = class_stage.last_mut() {
                if ch == '^' && *stage == 0 {
                    *stage = 1;
                } else if *stage < 2 {
                    *stage = 2;
                }
            }
        }
        if ch == '#' && stack.last() != Some(&'[') {
            let current_verbose = verbose_frames
                .last()
                .map(|frame| frame.0)
                .unwrap_or(base_verbose);
            if current_verbose {
                in_comment = true;
                continue;
            }
        }
        match ch {
            '\\' => escaped = true,
            '"' if quote_starts_field_value(prev_significant, stack.is_empty()) => {
                in_quote = true;
            }
            // Paren nesting depth: a comma inside a `(...)` group is
            // regex content, not the field separator (the old
            // bracket/brace-only stack split `(a,b)` mid-value). Inside
            // a `[...]` character class (stack top `[`) neither `(` nor
            // `{` opens a frame — both are class content.
            '[' => {
                stack.push(ch);
                class_stage.push(0);
                prev_significant = Some(ch);
            }
            '(' if stack.last() != Some(&'[') => {
                let enclosing = verbose_frames
                    .last()
                    .map(|frame| frame.0)
                    .unwrap_or(base_verbose);
                verbose_frames.push(group_header_verbose_str(&body[i + 1..], enclosing));
                stack.push(ch);
                class_stage.push(2);
                prev_significant = Some(ch);
            }
            '{' if stack.last() != Some(&'[') => {
                stack.push(ch);
                class_stage.push(2);
                prev_significant = Some(ch);
            }
            ']' if stack.last() == Some(&'[') && !class_first_close => {
                stack.pop();
                class_stage.pop();
                prev_significant = Some(ch);
            }
            ')' if stack.last() == Some(&'(') => {
                stack.pop();
                class_stage.pop();
                if let Some((frame_verbose, flag_directive)) = verbose_frames.pop() {
                    if flag_directive {
                        match verbose_frames.last_mut() {
                            Some(parent) => parent.0 = frame_verbose,
                            None => base_verbose = frame_verbose,
                        }
                    }
                }
                prev_significant = Some(ch);
            }
            '}' if stack.last() == Some(&'{') => {
                stack.pop();
                class_stage.pop();
                prev_significant = Some(ch);
            }
            ',' if stack.is_empty() => {
                pieces.push(&body[start..i]);
                start = i + ch.len_utf8();
                prev_significant = Some(ch);
            }
            _ => {
                if !ch.is_whitespace() {
                    prev_significant = Some(ch);
                }
            }
        }
    }
    pieces.push(&body[start..]);
    pieces
}

/// Pushes the brace-free codepoint escape body (`uXXXX` / `UXXXXXXXX`)
/// for `cp` (the leading `\` is already in `out`).
fn push_codepoint_body(out: &mut String, cp: u32) {
    if cp <= 0xFFFF {
        out.push_str(&format!("u{cp:04x}"));
    } else {
        out.push_str(&format!("U{cp:08x}"));
    }
}

/// Advances `i` past x-mode whitespace and `#` comments (no-op when
/// not verbose): in verbose mode the engine ignores such runs even
/// between an escape letter and its body (`\x 41`, `\p {L}`), so the
/// rewrite consumes the escape whole-atom across them and emits the
/// body contiguously (the skipped run is dropped from `out`, which is
/// match-equivalent — the engine ignored it).
fn skip_escape_pad(chars: &[char], i: &mut usize, verbose: bool) {
    if !verbose {
        return;
    }
    loop {
        match chars.get(*i) {
            Some(c) if c.is_whitespace() => *i += 1,
            Some('#') => {
                while *i < chars.len() && chars[*i] != '\n' {
                    *i += 1;
                }
            }
            _ => return,
        }
    }
}

/// The single-letter brace-free general-category abbreviation for a
/// braced `\p{…}`/`\P{…}` interior (`Letter`/`gc=Letter`/`gc:Letter`/
/// `General_Category:Letter`/`L` -> `L`), or `None` when the interior
/// does not map to a SINGLE-letter abbreviation — a script name, a
/// binary property, a non-`gc` key=value form, or a category whose
/// abbreviation is two letters (`Nd`/`Ll`/…): only single-letter
/// results have a brace-free spelling (`\pNd` would read as `\pN`
/// followed by a literal `d`), so two-letter results stay verbatim
/// (`\p{Nd}`). Long names and abbreviations both map,
/// case-insensitively, ignoring `_`/space separators and an optional
/// `gc=`/`gc:`/`generalcategory=`/`generalcategory:` prefix.
fn general_category_abbrev(interior: &str) -> Option<&'static str> {
    // Loose Unicode property-name matching ignores `-`/`_`/space
    // separators, so `general-category=Letter` and `spacing-mark`
    // normalize like their separator-free spellings.
    let normalized: String = interior
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ' ' | '\t'))
        .flat_map(|c| c.to_lowercase())
        .collect();
    let name = normalized
        .strip_prefix("generalcategory=")
        .or_else(|| normalized.strip_prefix("generalcategory:"))
        .or_else(|| normalized.strip_prefix("gc="))
        .or_else(|| normalized.strip_prefix("gc:"))
        .unwrap_or(&normalized);
    let abbr = match name {
        "l" | "letter" => "L",
        "ll" | "lowercaseletter" => "Ll",
        "lu" | "uppercaseletter" => "Lu",
        "lt" | "titlecaseletter" => "Lt",
        "lm" | "modifierletter" => "Lm",
        "lo" | "otherletter" => "Lo",
        "m" | "mark" | "combiningmark" => "M",
        "mn" | "nonspacingmark" => "Mn",
        "mc" | "spacingmark" => "Mc",
        "me" | "enclosingmark" => "Me",
        "n" | "number" => "N",
        "nd" | "decimalnumber" | "digit" => "Nd",
        "nl" | "letternumber" => "Nl",
        "no" | "othernumber" => "No",
        "p" | "punctuation" => "P",
        "pc" | "connectorpunctuation" => "Pc",
        "pd" | "dashpunctuation" => "Pd",
        "ps" | "openpunctuation" => "Ps",
        "pe" | "closepunctuation" => "Pe",
        "pi" | "initialpunctuation" => "Pi",
        "pf" | "finalpunctuation" => "Pf",
        "po" | "otherpunctuation" => "Po",
        "s" | "symbol" => "S",
        "sm" | "mathsymbol" => "Sm",
        "sc" | "currencysymbol" => "Sc",
        "sk" | "modifiersymbol" => "Sk",
        "so" | "othersymbol" => "So",
        "z" | "separator" => "Z",
        "zs" | "spaceseparator" => "Zs",
        "zl" | "lineseparator" => "Zl",
        "zp" | "paragraphseparator" => "Zp",
        "c" | "other" => "C",
        "cc" | "control" => "Cc",
        "cf" | "format" => "Cf",
        "cs" | "surrogate" => "Cs",
        "co" | "privateuse" => "Co",
        "cn" | "unassigned" | "notassigned" => "Cn",
        _ => return None,
    };
    // Only single-letter abbreviations have a brace-free spelling:
    // `\pNd` would parse as `\pN` + literal `d`, so two-letter results
    // stay verbatim (`\p{Nd}`) via the caller's unmappable path.
    (abbr.len() == 1).then_some(abbr)
}

/// Consumes one escape body in [`rewrite_field_value`]: `chars[*i]` is
/// the char after the backslash (already pushed to `out`), advanced past
/// the whole escape. Codepoint escapes are consumed as ONE atom
/// end-to-end: `\xHH` verbatim, braced `\x{..}`/`\u{..}`/`\U{..}`
/// converted to the brace-free `\uXXXX`/`\UXXXXXXXX` form (a literal
/// `{`/`}` pair would end the field at the upstream tokenizer), and
/// unbraced `\uXXXX`/`\UXXXXXXXX` consumed at full width (a following
/// quantifier must expand over the whole escape, not its last digit).
/// Braced `\p{..}`/`\P{..}` likewise consume whole-atom: general
/// categories mapping to a single-letter abbreviation (`\p{Letter}`)
/// become the brace-free `\pL` form (see [`general_category_abbrev`]);
/// two-letter results (`\p{Nd}`) and unmappable
/// interiors keep their braces (and interior) LITERAL in the rebuilt
/// pattern: hex-escaping them (`\p\x7bL\x7d`) is not a
/// Unicode-property escape at all — the regex parser reads `\p`
/// followed by `\x7b…` and rejects it (`UnicodeClassInvalid`,
/// verified against tracing-subscriber), so the hex form could
/// never match what the author wrote. Escaped field separators
/// (`\,`/`\}`/`\{`/`\=`)
/// become hex escapes. `None` on a malformed escape. `verbose` is
/// the x-mode state in force at the escape (false inside a character
/// class, where whitespace is literal): it gates the pad skipping
/// after the `\x`/`\u`/`\U`/`\p`/`\P` letter (see
/// [`skip_escape_pad`]).
fn consume_escape_body(
    chars: &[char],
    i: &mut usize,
    out: &mut String,
    verbose: bool,
) -> Option<()> {
    let c = chars[*i];
    let mut probe = *i + 1;
    skip_escape_pad(chars, &mut probe, verbose);
    if matches!(c, 'x' | 'u' | 'U') && chars.get(probe) == Some(&'{') {
        let mut j = probe + 1;
        while j < chars.len() && chars[j] != '}' {
            j += 1;
        }
        if j >= chars.len() {
            return None;
        }
        let content = &chars[probe + 1..j];
        if content.is_empty() || content.iter().any(|ch| !ch.is_ascii_hexdigit()) {
            return None;
        }
        let hex: String = content.iter().collect();
        let cp = u32::from_str_radix(&hex, 16).ok()?;
        char::from_u32(cp)?;
        push_codepoint_body(out, cp);
        *i = j + 1;
        return Some(());
    }
    match c {
        'x' => {
            out.push('x');
            *i += 1;
            skip_escape_pad(chars, i, verbose);
            for _ in 0..2 {
                if *i < chars.len() && chars[*i].is_ascii_hexdigit() {
                    out.push(chars[*i]);
                    *i += 1;
                } else {
                    return None;
                }
            }
        }
        'u' | 'U' => {
            let digits = if c == 'u' { 4 } else { 8 };
            out.push(c);
            *i += 1;
            skip_escape_pad(chars, i, verbose);
            for _ in 0..digits {
                if *i < chars.len() && chars[*i].is_ascii_hexdigit() {
                    out.push(chars[*i]);
                    *i += 1;
                } else {
                    return None;
                }
            }
        }
        'p' | 'P' => {
            out.push(c);
            *i += 1;
            skip_escape_pad(chars, i, verbose);
            if *i < chars.len() && chars[*i] == '{' {
                let mut j = *i + 1;
                while j < chars.len() && chars[j] != '}' {
                    j += 1;
                }
                if j >= chars.len() {
                    return None;
                }
                // General categories with a single-letter abbreviation
                // become the brace-free `\pL` equivalent, so no literal
                // `{`/`}` reaches the upstream field tokenizer (which
                // would end the field at the inner `}`). Two-letter
                // results (`\p{Nd}` — `\pNd` would misparse) and
                // unmappable interiors (scripts, binary properties,
                // `sc=…` forms) keep their braces verbatim — hex-escaping after
                // `\p`/`\P` destroys the Unicode-property syntax, and
                // no brace-free spelling exists for them.
                let interior: String = chars[*i + 1..j].iter().collect();
                if let Some(abbr) = general_category_abbrev(&interior) {
                    out.push_str(abbr);
                } else {
                    out.push('{');
                    out.push_str(&interior);
                    out.push('}');
                }
                *i = j + 1;
            } else if *i < chars.len() {
                out.push(chars[*i]);
                *i += 1;
            } else {
                return None;
            }
        }
        // Escaped separators: hex-escape (`\` already pushed).
        ',' => {
            out.push_str("x2c");
            *i += 1;
        }
        '}' => {
            out.push_str("x7d");
            *i += 1;
        }
        '{' => {
            out.push_str("x7b");
            *i += 1;
        }
        '=' => {
            out.push_str("x3d");
            *i += 1;
        }
        _ => {
            out.push(c);
            *i += 1;
        }
    }
    Some(())
}

/// The char at byte offset `pos` in `s`, without allocating a suffix
/// copy (the scanners below probe group headers on the live string).
fn str_char_at(s: &str, pos: usize) -> Option<char> {
    s.get(pos..)?.chars().next()
}

/// Advances `pos` past a run of x-mode whitespace and `#` line
/// comments (to the terminating newline, which is itself whitespace
/// and consumed by the same loop) — a no-op when `verbose` is false,
/// since the engine only ignores such runs in verbose mode.
fn skip_ws_comments_str(s: &str, pos: &mut usize, verbose: bool) {
    if !verbose {
        return;
    }
    loop {
        match str_char_at(s, *pos) {
            Some(c) if c.is_whitespace() => *pos += c.len_utf8(),
            Some('#') => {
                while *pos < s.len() {
                    match str_char_at(s, *pos) {
                        Some('\n') | None => break,
                        Some(c) => *pos += c.len_utf8(),
                    }
                }
            }
            _ => return,
        }
    }
}

/// The verbose state a group whose `(` is immediately before `rest`
/// carries, plus whether it is a bare flag directive (`(?x)`) whose
/// flags propagate to the enclosing group on close — the `&str`
/// twin of [`group_verbose_state`] for the directive scanners
/// ([`find_span_close`], [`split_field_pieces`], the fields-brace
/// scan in [`rewrite_problematic_directive`]), which track verbose
/// state per `(` frame so `#` comment content is skipped there too.
/// Single-pass over the header only: whitespace/comments are skipped
/// exactly where the `chars` version skips them (while the state in
/// force — enclosing or a flag already seen — is verbose).
fn group_header_verbose_str(rest: &str, enclosing: bool) -> (bool, bool) {
    let mut pos = 0usize;
    skip_ws_comments_str(rest, &mut pos, enclosing);
    if str_char_at(rest, pos) != Some('?') {
        return (enclosing, false);
    }
    pos += 1;
    skip_ws_comments_str(rest, &mut pos, enclosing);
    // Named groups `(?P<name>` / `(?<name>` (lookbehinds included)
    // carry no flags.
    if str_char_at(rest, pos) == Some('P') {
        let mut k = pos + 1;
        skip_ws_comments_str(rest, &mut k, enclosing);
        if str_char_at(rest, k) == Some('<') {
            return (enclosing, false);
        }
    }
    if str_char_at(rest, pos) == Some('<') {
        return (enclosing, false);
    }
    let mut verbose = enclosing;
    let mut negated = false;
    let mut saw_flag = false;
    loop {
        skip_ws_comments_str(rest, &mut pos, verbose);
        let Some(c) = str_char_at(rest, pos) else {
            return (enclosing, false);
        };
        match c {
            '-' if !negated => {
                negated = true;
                saw_flag = true;
            }
            ':' => return (verbose, false),
            ')' => return (verbose, saw_flag),
            c if c.is_ascii_alphabetic() => {
                if c == 'x' {
                    verbose = !negated;
                }
                saw_flag = true;
            }
            _ => return (enclosing, false),
        }
        pos += c.len_utf8();
    }
}

/// Byte index just past the `>` of a named-group opening at
/// `atom[open]` (`(`), or `None` when the `(` at `open` does not open
/// a named group. Handles the x-mode spaced forms (`(? P <name>`,
/// `(? <name>`, with `#` comments between header tokens — whitespace
/// and comments are ignored by the engine in verbose mode); the
/// unspaced forms are the zero-whitespace case. Lookbehinds
/// (`(?<=…)` / `(?<!…)`, spaced or not) and backreferences
/// (`(?P=name)`) are not named openings.
fn spaced_named_group_end(
    atom: &str,
    open: usize,
    enclosing_verbose: bool,
    next_gt: &[Option<usize>],
) -> Option<usize> {
    // `next_gt[pos]` is the first `>` at or after byte `pos`, precomputed
    // once per atom (see `noncapturing_named_copy`): probing every `(`
    // with a fresh forward `>` scan was O(n^2) on a paren-dense atom.
    // Whitespace/comment skipping between header
    // tokens only happens when the enclosing context is verbose
    // (`(?x)` in force): in non-verbose mode `( ?P<x>a){2}` is not a
    // named opening and must not be rewritten to `(?:`.
    let rest = atom.get(open..)?;
    let mut pos = 0usize;
    skip_ws_comments_str(rest, &mut pos, enclosing_verbose);
    if str_char_at(rest, pos) != Some('(') {
        return None;
    }
    pos += 1;
    skip_ws_comments_str(rest, &mut pos, enclosing_verbose);
    if str_char_at(rest, pos) != Some('?') {
        return None;
    }
    pos += 1;
    skip_ws_comments_str(rest, &mut pos, enclosing_verbose);
    if str_char_at(rest, pos) == Some('P') {
        pos += 1;
        skip_ws_comments_str(rest, &mut pos, enclosing_verbose);
    }
    if str_char_at(rest, pos) != Some('<') {
        return None;
    }
    pos += 1;
    skip_ws_comments_str(rest, &mut pos, enclosing_verbose);
    if matches!(str_char_at(rest, pos), Some('=') | Some('!')) {
        return None; // lookbehind, not a named group
    }
    // First `>` at/after the name start (`>` is ASCII, so its end is
    // index + 1) — O(1) from the per-atom precompute.
    let gt = next_gt.get(open + pos).copied().flatten()?;
    Some(gt + 1)
}

/// One repeat copy of `atom` with every named-group opening
/// (`(?P<name>` / `(?<name>`) rewritten to a non-capturing `(?:`: a
/// quantified named group (`(?P<x>a){3}`) expanded textually would
/// otherwise redefine `x` on every copy after the first (which the
/// regex crate rejects). The first copy keeps its name verbatim;
/// repeats are match-identical without the capture. Character-class
/// content and escaped chars are never treated as group openings.
fn noncapturing_named_copy(atom: &str, enclosing_verbose: bool) -> String {
    // First `>` at/after each byte index, computed once (`>` is ASCII
    // and never appears inside a multibyte UTF-8 sequence): every `(`
    // probe in `spaced_named_group_end` then resolves its name-end in
    // O(1) instead of rescanning to the next `>` (O(n^2) on a
    // paren-dense atom with no `>` at all).
    let mut next_gt: Vec<Option<usize>> = vec![None; atom.len() + 1];
    {
        let mut next: Option<usize> = None;
        for idx in (0..atom.len()).rev() {
            if atom.as_bytes()[idx] == b'>' {
                next = Some(idx);
            }
            next_gt[idx] = next;
        }
    }
    let mut out = String::with_capacity(atom.len());
    let mut i = 0usize;
    // Per-depth class stages (0 = just opened, 1 = after leading `^`,
    // 2 = content), mirroring the directive scanners: `]` at stage < 2
    // is literal, and a nested `[` pushes a fresh stage.
    let mut class_stages: Vec<u8> = Vec::new();
    // Verbose (`(?x)`) state per `(` frame (+ base state), passed to
    // `spaced_named_group_end`: spaced named forms only rewrite under
    // an enclosing x-mode, and `#` comment content is never a group.
    // The base state is the caller's enclosing frame state at the
    // quantifier (the atom alone may carry no `(?x)` of its own, e.g.
    // `(?x)(? P <x> a){2}`).
    let mut verbose_frames: Vec<(bool, bool)> = Vec::new();
    let mut base_verbose = enclosing_verbose;
    let mut in_comment = false;
    while i < atom.len() {
        let ch = atom[i..].chars().next().unwrap();
        if in_comment {
            out.push(ch);
            if ch == '\n' {
                in_comment = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if ch == '\\' {
            out.push(ch);
            i += ch.len_utf8();
            if i < atom.len() {
                let escaped = atom[i..].chars().next().unwrap();
                out.push(escaped);
                i += escaped.len_utf8();
            }
            if let Some(stage) = class_stages.last_mut() {
                *stage = 2;
            }
            continue;
        }
        if !class_stages.is_empty() {
            // In a class: only stage bookkeeping, never a group opening.
            let stage = *class_stages.last().unwrap();
            match ch {
                ']' if stage < 2 => *class_stages.last_mut().unwrap() = 2,
                ']' => {
                    class_stages.pop();
                }
                '^' if stage == 0 => *class_stages.last_mut().unwrap() = 1,
                '[' => {
                    *class_stages.last_mut().unwrap() = 2;
                    class_stages.push(0);
                }
                _ => *class_stages.last_mut().unwrap() = 2,
            }
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if ch == '[' {
            class_stages.push(0);
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if ch == '#' {
            let current_verbose = verbose_frames
                .last()
                .map(|frame| frame.0)
                .unwrap_or(base_verbose);
            if current_verbose {
                in_comment = true;
                out.push(ch);
                i += ch.len_utf8();
                continue;
            }
        }
        // Named openings, including the x-mode spaced forms
        // (`(? P <name>` — see `spaced_named_group_end`), rewritten
        // only when the enclosing context admits the spaced form.
        if ch == '(' {
            let enclosing = verbose_frames
                .last()
                .map(|frame| frame.0)
                .unwrap_or(base_verbose);
            if let Some(end) = spaced_named_group_end(atom, i, enclosing, &next_gt) {
                verbose_frames.push(group_header_verbose_str(&atom[i + 1..], enclosing));
                out.push_str("(?:");
                i = end;
                continue;
            }
            verbose_frames.push(group_header_verbose_str(&atom[i + 1..], enclosing));
        }
        if ch == ')' {
            if let Some((frame_verbose, flag_directive)) = verbose_frames.pop() {
                if flag_directive {
                    match verbose_frames.last_mut() {
                        Some(parent) => parent.0 = frame_verbose,
                        None => base_verbose = frame_verbose,
                    }
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// The verbose (`x`) state a group opened at `chars[paren_next..]`
/// (just past its `(`) carries, plus whether it is a bare flag
/// directive (`(?x)`) whose flags must propagate to the enclosing
/// group on close. A scoped group's (`(?x:...)`) flags end at its
/// close; a directive's apply to the rest of the enclosing group.
/// Named groups and non-flag groups inherit the enclosing state.
fn group_verbose_state(chars: &[char], paren_next: usize, enclosing: bool) -> (bool, bool) {
    // In verbose mode the regex engine ignores whitespace (and `#`
    // comments) everywhere outside a class — including inside a group
    // header, so `(? x : …)`, `(?x # c\n : …)` and the spaced named
    // forms `(? P <name>…)` parse with the same flags. Skip such runs
    // whenever the state *currently in force* is verbose (the enclosing
    // state, or `x` already seen in this header); in non-verbose mode
    // they are not ignored by the engine, so nothing is skipped.
    fn skip_ws_comments(chars: &[char], j: &mut usize, verbose: bool) {
        if !verbose {
            return;
        }
        loop {
            match chars.get(*j) {
                Some(c) if c.is_whitespace() => *j += 1,
                Some('#') => {
                    while *j < chars.len() && chars[*j] != '\n' {
                        *j += 1;
                    }
                }
                _ => return,
            }
        }
    }
    // Skip whitespace/comments right after the `(` too (enclosing
    // verbose only): `( ?-x:…)`, `( ?x)` and `( #c\n ?-x:…)` under an
    // enclosing `(?x)` are flag groups/directives in the engine, not
    // plain groups — checking `?` at `paren_next` verbatim read them
    // as inheriting the enclosing state, so a spaced `(?x)( ?-x:…)`
    // scope never actually turned verbose off inside.
    let mut j = paren_next;
    skip_ws_comments(chars, &mut j, enclosing);
    if chars.get(j) != Some(&'?') {
        return (enclosing, false);
    }
    j += 1;
    skip_ws_comments(chars, &mut j, enclosing);
    // Named groups: `(?P<name>` / `(?<name>` (and their x-mode spaced
    // forms `(? P <name>` / `(? <name>`) carry no flags.
    if chars.get(j) == Some(&'P') {
        let mut k = j + 1;
        skip_ws_comments(chars, &mut k, enclosing);
        if chars.get(k) == Some(&'<') {
            return (enclosing, false);
        }
    }
    if chars.get(j) == Some(&'<') {
        return (enclosing, false);
    }
    let mut verbose = enclosing;
    let mut negated = false;
    let mut saw_flag = false;
    while j < chars.len() {
        skip_ws_comments(chars, &mut j, verbose);
        if j >= chars.len() {
            break;
        }
        match chars[j] {
            '-' if !negated => {
                negated = true;
                saw_flag = true;
            }
            ':' => return (verbose, false),
            ')' => return (verbose, saw_flag),
            c if c.is_ascii_alphabetic() => {
                if c == 'x' {
                    verbose = !negated;
                }
                saw_flag = true;
            }
            _ => return (enclosing, false),
        }
        j += 1;
    }
    (enclosing, false)
}

/// Rewrites one field regex value into a form upstream's field tokenizer
/// accepts without changing what it matches: `,`/`}`/`=` literals become
/// hex escapes (`\x2c`/`\x7d`/`\x3d`, also inside character classes and
/// quoted spans), a literal `{` likewise, and a quantifier `{n[,m]}`
/// (whose closing brace / inner comma would end the field upstream) is
/// expanded over its preceding atom (`a{2,3}` -> `(?:aa(?:a)?)`) wrapped
/// in a non-capturing group so a stacked quantifier still applies to the
/// whole expansion.
/// Returns `None` when the value uses a form this rewrite cannot expand
/// confidently — the caller then falls back to the upstream parse.
fn rewrite_field_value(value: &str) -> Option<String> {
    struct Frame {
        atoms: Vec<usize>,
        group_start: usize,
        verbose: bool,
        flag_directive: bool,
    }
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len() + 16);
    let mut frames: Vec<Frame> = vec![Frame {
        atoms: Vec::new(),
        group_start: 0,
        verbose: false,
        flag_directive: false,
    }];
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                let start = out.len();
                out.push('\\');
                i += 1;
                if i >= chars.len() {
                    return None;
                }
                // Whole-atom escape consumption (codepoint forms,
                // `\p{..}`, escaped separators): see
                // `consume_escape_body`. Verbose state is the current
                // frame's (x-mode pad after the escape letter).
                let verbose = frames.last().is_some_and(|f| f.verbose);
                consume_escape_body(&chars, &mut i, &mut out, verbose)?;
                frames.last_mut()?.atoms.push(start);
            }
            '[' => {
                let start = out.len();
                out.push('[');
                i += 1;
                // Per-depth class stage stack (0 = just opened, 1 = after
                // a leading `^`, 2 = content started), mirroring the
                // directive scanners: a `]` at stage < 2 is the literal
                // first class char (`[]...]`, `[^]...]`, and likewise for
                // a nested class), never the class close. The old single
                // `first` flag was cleared by the *outer* class's first
                // content char, so a nested class whose first char was
                // `]` misclosed at that `]` and shifted every following
                // depth with it.
                let mut stages: Vec<u8> = vec![0];
                while i < chars.len() && !stages.is_empty() {
                    let ch = chars[i];
                    let stage = *stages.last()?;
                    if ch == '\\' {
                        out.push('\\');
                        i += 1;
                        if i >= chars.len() {
                            return None;
                        }
                        // Class loop, same whole-atom escape consumption
                        // as outside classes (`consume_escape_body`):
                        // codepoint forms, `\p{..}`, escaped separators.
                        // Not verbose in here: whitespace inside a
                        // class is literal, never x-mode pad.
                        consume_escape_body(&chars, &mut i, &mut out, false)?;
                        if let Some(top) = stages.last_mut() {
                            *top = 2;
                        }
                        continue;
                    }
                    if ch == ']' && stage < 2 {
                        // Literal first class char (`[]...]` / `[^]...]`).
                        out.push(']');
                        i += 1;
                        if let Some(top) = stages.last_mut() {
                            *top = 2;
                        }
                        continue;
                    }
                    if ch == '^' && stage == 0 {
                        out.push('^');
                        i += 1;
                        if let Some(top) = stages.last_mut() {
                            *top = 1;
                        }
                        continue;
                    }
                    if ch == '[' {
                        // The `[` is content of the enclosing class: it
                        // ends that class's first-char stage, then opens
                        // the nested class at stage 0.
                        if let Some(top) = stages.last_mut() {
                            *top = 2;
                        }
                        stages.push(0);
                        out.push('[');
                        i += 1;
                        continue;
                    }
                    if ch == ']' {
                        stages.pop();
                        out.push(']');
                        i += 1;
                        continue;
                    }
                    match ch {
                        ',' => out.push_str("\\x2c"),
                        '}' => out.push_str("\\x7d"),
                        '{' => out.push_str("\\x7b"),
                        '=' => out.push_str("\\x3d"),
                        _ => out.push(ch),
                    }
                    i += 1;
                    if let Some(top) = stages.last_mut() {
                        *top = 2;
                    }
                }
                if !stages.is_empty() {
                    return None;
                }
                frames.last_mut()?.atoms.push(start);
            }
            '(' => {
                let group_start = out.len();
                out.push('(');
                i += 1;
                let enclosing_verbose = frames.last().map(|f| f.verbose).unwrap_or(false);
                let (verbose, flag_directive) = group_verbose_state(&chars, i, enclosing_verbose);
                frames.push(Frame {
                    atoms: Vec::new(),
                    group_start,
                    verbose,
                    flag_directive,
                });
            }
            ')' => {
                if frames.len() <= 1 {
                    return None;
                }
                out.push(')');
                i += 1;
                let frame = frames.pop()?;
                if frame.flag_directive {
                    // A bare `(?x)`/`(?-x)` directive applies to the rest
                    // of the enclosing group, not just its own frame.
                    if let Some(parent) = frames.last_mut() {
                        parent.verbose = frame.verbose;
                    }
                }
                frames.last_mut()?.atoms.push(frame.group_start);
            }
            '|' => {
                out.push('|');
                i += 1;
                frames.last_mut()?.atoms.clear();
            }
            '{' => {
                // `\b{start}` / `\b{end}` / `\b{start-half}` /
                // `\b{end-half}` are the regex crate's Unicode word-
                // boundary *assertion* syntax, not a literal `{`: the
                // preceding atom is exactly the `\b` escape. Preserving
                // the braces verbatim breaks the rebuild (upstream's
                // field tokenizer ends the field at the inner `}` and
                // the whole directive is dropped), while hex-escaping
                // them (`\b\x7bstart\x7d`) would match the literal text
                // instead of the assertion — and the regex crate has
                // no lookaround spelling for a word-boundary start.
                // So abandon the rewrite for this field entirely
                // (`None` below): the caller then falls back to the
                // plain upstream parse of the ORIGINAL value. Residual
                // (verified against tracing-subscriber): upstream's
                // field tokenizer truncates the value at the inner
                // `}` (the regex compiler sees an unclosed `\b{start`),
                // so a field directive carrying a boundary assertion
                // is dropped by the upstream parse with or without our
                // rewrite, and a quantifier in the same field keeps
                // upstream's quantifier limitation too. Skipping the
                // rewrite is still the right choice: it never
                // literalizes the assertion into a wrong-matching
                // directive, and every other field/directive is
                // unaffected. (Preserving the braces verbatim in a
                // rebuilt directive broke the same upstream parse —
                // the directive was dropped either way, but with the
                // quantifier expansions of OTHER fields in it also
                // lost to the failed rebuild parse.)
                // The `\b` atom was already registered by the escape arm;
                // the assertion extends that same atom.
                let boundary_assertion = frames
                    .last()
                    .and_then(|f| f.atoms.last())
                    .is_some_and(|start| out.get(*start..) == Some("\\b"))
                    && {
                        let mut j = i + 1;
                        while j < chars.len() && chars[j] != '}' {
                            j += 1;
                        }
                        j < chars.len()
                            && matches!(
                                chars[i + 1..j].iter().collect::<String>().as_str(),
                                "start" | "end" | "start-half" | "end-half"
                            )
                    };
                if boundary_assertion {
                    // Skip our rewrite entirely for this field (see the
                    // comment above): the caller falls back to the
                    // upstream parse of the original value.
                    return None;
                }
                // Try a quantifier `{n}` / `{n,}` / `{n,m}` (+ lazy suffix),
                // allowing padding spaces (`{2, 3}`, `{ 2 , 3 }`): the
                // directive normalization preserves value-internal padding
                // inside a nested quantifier brace, so a spaceless-only
                // parse literalized those braces instead of expanding.
                // In x-mode the padding may also carry `#` comments
                // before the digits, around the comma, and (below)
                // before the lazy `?`: the engine ignores them there,
                // so skip comments too while the frame is verbose.
                let quant_verbose = frames.last().is_some_and(|f| f.verbose);
                let skip_quant_pad = |j: &mut usize| loop {
                    match chars.get(*j) {
                        Some(c) if c.is_whitespace() => *j += 1,
                        Some('#') if quant_verbose => {
                            while *j < chars.len() && chars[*j] != '\n' {
                                *j += 1;
                            }
                        }
                        _ => break,
                    }
                };
                let mut j = i + 1;
                skip_quant_pad(&mut j);
                let mut min_s = String::new();
                while j < chars.len() && chars[j].is_ascii_digit() {
                    min_s.push(chars[j]);
                    j += 1;
                }
                skip_quant_pad(&mut j);
                let mut is_range = false;
                let mut max_s = String::new();
                if j < chars.len() && chars[j] == ',' {
                    is_range = true;
                    j += 1;
                    skip_quant_pad(&mut j);
                    while j < chars.len() && chars[j].is_ascii_digit() {
                        max_s.push(chars[j]);
                        j += 1;
                    }
                    skip_quant_pad(&mut j);
                }
                let quantifier = if !min_s.is_empty() && j < chars.len() && chars[j] == '}' {
                    let min: u32 = min_s.parse().ok()?;
                    let max: Option<Option<u32>> = if !is_range {
                        Some(Some(min))
                    } else if max_s.is_empty() {
                        Some(None)
                    } else {
                        // Max overflow abandons the whole rewrite,
                        // symmetric with the `min` parse above (the old
                        // `.ok()` degraded it to a literal quantifier).
                        Some(Some(max_s.parse().ok()?))
                    };
                    max.map(|m| (min, m, j))
                } else {
                    None
                };
                match quantifier {
                    Some((min, max, close)) => {
                        let frame = frames.last_mut()?;
                        let atom_start = frame.atoms.pop()?;
                        let atom = out[atom_start..].to_string();
                        if atom.is_empty() || min > 10_000 || max.is_some_and(|m| m > 10_000) {
                            return None;
                        }
                        let mut k = close + 1;
                        // X-mode padding/comments between the closing
                        // brace and the lazy `?` are ignored by the
                        // engine (`a{2} #c\n ?` is the lazy form), so
                        // skip them before the lazy check in verbose
                        // mode only — in non-verbose mode that space
                        // is a literal atom the `?` quantifies.
                        if quant_verbose {
                            skip_quant_pad(&mut k);
                        }
                        if k < chars.len() && chars[k] == '?' {
                            // Lazy suffix on this quantifier: dropping
                            // it cannot change match existence (only
                            // preference among equally-matching spans),
                            // which is all a filter directive observes.
                            k += 1;
                        }
                        // A `+` here is NOT a possessive suffix to
                        // consume: the regex crate has no possessive
                        // quantifiers, so `a{2}+` is a *stacked*
                        // repetition — the `+` applies to the whole
                        // preceding atom (here, the wrapped expansion
                        // pushed below as one atom). Leave `k` on the
                        // `+` so the main loop's quantifier-suffix arm
                        // emits it after the expansion: `(?:aa)+`.
                        // Swallowing it (the old lazy/possessive
                        // treatment) silently changed `a{2}+` to `aa`.
                        // Cumulative OUTPUT cap checked *during* expansion
                        // (before allocating/pushing the expanded form):
                        // nested quantifiers multiply — each expansion
                        // repeats an atom that may itself be a previous
                        // expansion — so per-quantifier count caps alone
                        // let one field grow without bound. Exceeding the
                        // cap rejects the rewrite (caller fall back).
                        const MAX_REWRITTEN_FIELD_BYTES: usize = 1024 * 1024;
                        // Past this many extra repetitions the optional
                        // tail goes FLAT (see the estimate below) instead
                        // of nesting one group per repetition.
                        const MAX_NESTED_OPTIONAL_TAIL: usize = 16;
                        let expansion_len = match max {
                            Some(m) => {
                                if m < min {
                                    return None;
                                }
                                let extra = (m - min) as usize;
                                if extra > 1000 {
                                    return None;
                                }
                                // `min` copies + the optional tail per
                                // extra repetition: nested (`(?:atom<tail>)?`,
                                // +6/copy) for small counts, flat independent
                                // optionals (`(?:atom)?` sequential, +5/copy)
                                // past `MAX_NESTED_OPTIONAL_TAIL` — the nested
                                // form's depth equals the count, so a large
                                // bound like `a{0,100}` would exceed the regex
                                // parser's nest limit and fail to compile; the
                                // flat form is depth-2 at any count and matches
                                // the same language (any number of identical
                                // optional copies in sequence).
                                let per_extra = if extra > MAX_NESTED_OPTIONAL_TAIL {
                                    atom.len().saturating_add(5)
                                } else {
                                    atom.len().saturating_add(6)
                                };
                                atom.len().checked_mul(min as usize).and_then(|base| {
                                    extra
                                        .checked_mul(per_extra)
                                        .and_then(|tail| base.checked_add(tail))
                                })
                            }
                            None => atom.len().checked_mul(min as usize).and_then(|base| {
                                base.checked_add(atom.len()).and_then(|v| v.checked_add(7))
                            }),
                        };
                        let Some(expansion_len) = expansion_len else {
                            return None;
                        };
                        // The whole expansion is wrapped in a
                        // non-capturing group (`(?:...)`) and kept as the
                        // frame's new atom. The wrapper does three jobs:
                        // (1) a bare digit atom (`1{3}`) stays a regex
                        // (`(?:111)`) instead of being re-read upstream as
                        // a `u64` literal; (2) a bare bool/float-shaped
                        // expansion (`true`/`false`/`inf`/`-inf`/`NaN`
                        // from e.g. `(true){1}`) likewise stays a regex
                        // instead of being reclassified as a bool/f64
                        // literal field value; (3) a *stacked* quantifier
                        // (`a{2}{3}`, `a{2}*`) applies to the whole
                        // expansion as one atom instead of only its last
                        // copy. The wrapper's 5 bytes are charged against
                        // the cap above (named-group repeat copies below
                        // only ever shrink the atom, so the estimate
                        // stays an upper bound).
                        let expansion_len = expansion_len.checked_add(5);
                        let Some(expansion_len) = expansion_len else {
                            return None;
                        };
                        if atom_start
                            .checked_add(expansion_len)
                            .is_none_or(|total| total > MAX_REWRITTEN_FIELD_BYTES)
                        {
                            return None;
                        }
                        out.truncate(atom_start);
                        // Copy `index` (0-based) of the repeated atom: the
                        // first copy verbatim, later copies with named
                        // groups de-captured (see
                        // `noncapturing_named_copy`).
                        let repeat_copy = |index: usize| -> String {
                            if index == 0 {
                                atom.clone()
                            } else {
                                noncapturing_named_copy(&atom, quant_verbose)
                            }
                        };
                        let mut expansion = String::new();
                        match max {
                            Some(m) => {
                                for copy in 0..min {
                                    expansion.push_str(&repeat_copy(copy as usize));
                                }
                                let extra = m - min;
                                let mut tail = String::new();
                                if extra as usize > MAX_NESTED_OPTIONAL_TAIL {
                                    // Flat bounded-repeat form: sequential
                                    // independent optionals (`(?:atom)?` per
                                    // extra copy) — constant nesting depth, so
                                    // `a{0,100}` stays within the parser nest
                                    // limit (the nested form's depth would be
                                    // the count itself). Language-equivalent:
                                    // the copies are identical, so any count
                                    // 0..=extra of leading copies matches the
                                    // same strings.
                                    for idx in 0..extra {
                                        let copy = repeat_copy((min + idx) as usize);
                                        tail.push_str("(?:");
                                        tail.push_str(&copy);
                                        tail.push_str(")?");
                                        if tail.len() > MAX_REWRITTEN_FIELD_BYTES {
                                            return None;
                                        }
                                    }
                                } else {
                                    // Build inside-out so the textual copy
                                    // order (and thus which copy is first)
                                    // is preserved: the outermost wrap holds
                                    // the first tail copy.
                                    for idx in (0..extra).rev() {
                                        let copy = repeat_copy((min + idx) as usize);
                                        tail = format!("(?:{}{})?", copy, tail);
                                        if tail.len() > MAX_REWRITTEN_FIELD_BYTES {
                                            return None;
                                        }
                                    }
                                }
                                expansion.push_str(&tail);
                            }
                            None => {
                                for copy in 0..min {
                                    expansion.push_str(&repeat_copy(copy as usize));
                                }
                                expansion.push_str(&format!("(?:{})*", repeat_copy(min as usize)));
                            }
                        }
                        out.push_str("(?:");
                        out.push_str(&expansion);
                        out.push(')');
                        if out.len() > MAX_REWRITTEN_FIELD_BYTES {
                            return None;
                        }
                        // Keep the wrapped expansion as the current atom
                        // (do not clear): a stacked quantifier expands
                        // over the whole expansion next.
                        frames.last_mut()?.atoms.push(atom_start);
                        i = k;
                    }
                    None => {
                        let start = out.len();
                        out.push_str("\\x7b");
                        i += 1;
                        frames.last_mut()?.atoms.push(start);
                    }
                }
            }
            '}' => {
                let start = out.len();
                out.push_str("\\x7d");
                i += 1;
                frames.last_mut()?.atoms.push(start);
            }
            ',' => {
                let start = out.len();
                out.push_str("\\x2c");
                i += 1;
                frames.last_mut()?.atoms.push(start);
            }
            '=' => {
                let start = out.len();
                out.push_str("\\x3d");
                i += 1;
                frames.last_mut()?.atoms.push(start);
            }
            // A `#` in a group/directive header (`(?x #…`, `(?-x #…`)
            // is judged by the HEADER's own x-flag — the frame's
            // verbose state, which `group_verbose_state` already
            // computed from the header's flags: `(?x` turns x-mode on
            // for the `#` (comment to end-of-line), `(?-x` under an
            // enclosing `(?x)` turns it off (the `#` is a literal
            // atom). Judging by the enclosing frame instead inverted
            // both spellings. Everywhere else the innermost frame's
            // state is likewise the in-force state.
            '#' if frames.last().is_some_and(|f| f.verbose) => {
                // Verbose-mode comment: `#` runs to end-of-line and the
                // engine ignores the whole span. STRIP it from `out`
                // (the terminating newline is handled by the
                // whitespace arm below, and a comment may also run to
                // EOF): copying it verbatim into the rebuilt directive
                // let comment content act as directive structure for
                // upstream's tokenizer — a `,`/`}`/`=`/`[` inside the
                // comment split or ended the rebuilt field even though
                // the regex engine ignores it. Dropping the span is
                // match-equivalent (the engine ignored it) and keeps
                // no separators for the tokenizer to misread. Register
                // no atom and open no frames for its content either:
                // `(`, `{`, `,` etc. inside a comment are not pattern
                // structure — letting them register shifted every
                // following quantifier expansion and group depth.
                // Class and escaped `\#` never reach this arm.
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            _ => {
                // Verbose (`(?x)`) whitespace is ignored by the regex
                // engine: it is not an atom, so a following quantifier
                // expands over the previous real atom (`a {2}` in x-mode
                // is `aa`, not two spaces). The char stays in `out`
                // (a newline there still terminates a `#` comment for
                // the engine, and the engine ignores the whitespace
                // wherever it lands inside a repeated atom copy) but
                // registers no atom. Escaped whitespace and class
                // whitespace never reach this arm.
                if c.is_whitespace() && frames.last().is_some_and(|f| f.verbose) {
                    out.push(c);
                    i += 1;
                    continue;
                }
                let start = out.len();
                out.push(c);
                i += 1;
                let frame = frames.last_mut()?;
                if matches!(c, '?' | '*' | '+') && !frame.atoms.is_empty() {
                    // Quantifier suffix: extends the previous atom's span.
                } else {
                    frame.atoms.push(start);
                }
            }
        }
    }
    if frames.len() != 1 {
        return None;
    }
    Some(out)
}

/// Parses a normalized directive with our own depth-aware scanner and,
/// when a field value carries characters upstream's tokenizer would
/// mis-split (`{2,3}` quantifiers, quoted commas, `=` in values), rebuilds
/// an equivalent directive string whose field values are rewritten by
/// [`rewrite_field_value`] and parses THAT upstream. Simple directives
/// (no field value needs rewriting) and anything our scanner cannot parse
/// confidently keep the plain upstream parse.
fn parse_directive_lenient(candidate: &str) -> Option<tracing_subscriber::filter::Directive> {
    let rewritten = rewrite_problematic_directive(candidate);
    if let Some(built) = rewritten {
        if let Ok(parsed) = built.parse::<tracing_subscriber::filter::Directive>() {
            return Some(parsed);
        }
    }
    candidate.parse().ok()
}

fn rewrite_problematic_directive(candidate: &str) -> Option<String> {
    use std::str::FromStr as _;
    let s = candidate.trim();
    // Level separator at bracket depth zero (existing scanner).
    let (head, level) = match level_separator_index(s) {
        Some(eq) => {
            let level = &s[eq + 1..];
            if level.is_empty() || tracing_subscriber::filter::LevelFilter::from_str(level).is_err()
            {
                return None;
            }
            (&s[..eq], Some(level.to_string()))
        }
        None => (s, None),
    };
    let bracket = head.find('[')?;
    let target = &head[..bracket];
    let close = find_span_close(head, bracket)?;
    if close != head.len() - 1 {
        return None;
    }
    let inside = &head[bracket + 1..close];
    // Field list: the first `{` at the span level (normalized directives
    // have padding stripped, so span-name text before it is verbatim).
    let mut fields: Vec<SegmentField> = Vec::new();
    let mut span_name: Option<String> = None;
    #[allow(clippy::characters_last)]
    if let Some(brace) = inside.find('{') {
        // The fields brace must close at the very end of the span body.
        let fields_body_with_brace = &inside[brace..];
        // Find its matching `}` (typed scan over the substring).
        let mut stack: Vec<char> = Vec::new();
        let mut class_stage: Vec<u8> = Vec::new();
        let mut close_brace: Option<usize> = None;
        let mut escaped = false;
        // Quote-aware (mirroring `find_span_close`/`split_field_pieces`):
        // a `}` inside a quoted field value is content, not the fields
        // brace close — the old quote-blind scan ended the field list at
        // that inner `}` and rejected (or mis-split) the directive.
        let mut in_quote = false;
        let mut prev_significant: Option<char> = None;
        // Verbose (`(?x)`) state per `(` frame (+ base state), so a
        // `}` inside an x-mode comment does not end the field list.
        let mut verbose_frames: Vec<(bool, bool)> = Vec::new();
        let mut base_verbose = false;
        let mut in_comment = false;
        for (off, ch) in fields_body_with_brace.char_indices() {
            if in_comment {
                if ch == '\n' {
                    in_comment = false;
                }
                continue;
            }
            if in_quote {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_quote = false;
                    prev_significant = Some('"');
                }
                continue;
            }
            if escaped {
                if matches!(stack.last(), Some(&'[')) {
                    if let Some(stage) = class_stage.last_mut() {
                        *stage = 2;
                    }
                }
                escaped = false;
                continue;
            }
            // `]`-first literal rule for the `[` class frames.
            let class_first_close = ch == ']'
                && matches!(stack.last(), Some(&'['))
                && class_stage.last().copied().unwrap_or(2) < 2;
            if matches!(stack.last(), Some(&'[')) {
                if let Some(stage) = class_stage.last_mut() {
                    if ch == '^' && *stage == 0 {
                        *stage = 1;
                    } else if *stage < 2 {
                        *stage = 2;
                    }
                }
            }
            if ch == '#' && stack.last() != Some(&'[') {
                let current_verbose = verbose_frames
                    .last()
                    .map(|frame| frame.0)
                    .unwrap_or(base_verbose);
                if current_verbose {
                    in_comment = true;
                    continue;
                }
            }
            match ch {
                '\\' => escaped = true,
                // Field depth in this brace-stripped scan is exactly the
                // fields brace alone on the stack: a quote after `=`/`,`
                // inside a nested quantifier brace, class or paren is
                // regex content, not a quoted field value.
                '"' if quote_starts_field_value(
                    prev_significant,
                    stack.len() == 1 && stack.last() == Some(&'{'),
                ) =>
                {
                    in_quote = true;
                }
                // Paren frames join the typed stack (as in
                // `split_field_pieces`): a `}` inside a `(...)` group is
                // regex content, not the fields-brace close. Inside a
                // `[...]` class (top `[`) neither `(` nor `{` opens a
                // frame.
                '[' => {
                    stack.push(ch);
                    class_stage.push(0);
                    prev_significant = Some(ch);
                }
                '(' if stack.last() != Some(&'[') => {
                    let enclosing = verbose_frames
                        .last()
                        .map(|frame| frame.0)
                        .unwrap_or(base_verbose);
                    verbose_frames.push(group_header_verbose_str(
                        &fields_body_with_brace[off + 1..],
                        enclosing,
                    ));
                    stack.push(ch);
                    class_stage.push(2);
                    prev_significant = Some(ch);
                }
                '{' if stack.last() != Some(&'[') => {
                    stack.push(ch);
                    class_stage.push(2);
                    prev_significant = Some(ch);
                }
                ']' if stack.last() == Some(&'[') && !class_first_close => {
                    stack.pop();
                    class_stage.pop();
                    prev_significant = Some(ch);
                }
                ')' if stack.last() == Some(&'(') => {
                    stack.pop();
                    class_stage.pop();
                    if let Some((frame_verbose, flag_directive)) = verbose_frames.pop() {
                        if flag_directive {
                            match verbose_frames.last_mut() {
                                Some(parent) => parent.0 = frame_verbose,
                                None => base_verbose = frame_verbose,
                            }
                        }
                    }
                    prev_significant = Some(ch);
                }
                '}' => {
                    if stack.last() == Some(&'{') {
                        stack.pop();
                        class_stage.pop();
                        prev_significant = Some(ch);
                        if stack.is_empty() {
                            close_brace = Some(off);
                            break;
                        }
                    } else if stack.is_empty() {
                        close_brace = Some(off);
                        break;
                    }
                }
                _ => {
                    if !ch.is_whitespace() {
                        prev_significant = Some(ch);
                    }
                }
            }
        }
        let close_brace = close_brace?;
        if brace + close_brace != inside.len() - 1 {
            return None;
        }
        let span_part = &inside[..brace];
        if !span_part.is_empty() {
            span_name = Some(span_part.to_string());
        }
        let body = &inside[brace + 1..brace + close_brace];
        for piece in split_field_pieces(body) {
            if piece.is_empty() {
                return None;
            }
            match piece.find('=') {
                Some(eq) => {
                    if eq == 0 {
                        return None;
                    }
                    fields.push(SegmentField {
                        name: piece[..eq].to_string(),
                        value: Some(piece[eq + 1..].to_string()),
                    });
                }
                None => fields.push(SegmentField {
                    name: piece.to_string(),
                    value: None,
                }),
            }
        }
    } else if !inside.is_empty() {
        span_name = Some(inside.to_string());
    }
    if fields.is_empty() {
        return None;
    }
    let mut rebuilt_fields: Vec<String> = Vec::with_capacity(fields.len());
    let mut needs_rewrite = false;
    // Aggregate rebuilt-directive size cap: each field's rewrite is
    // individually capped (see `rewrite_field_value`), but a directive
    // with many rewritten fields could still rebuild far past the
    // normalize cap — track the running total (target/span/level
    // overhead + per-field bytes + separators) and abandon the
    // rewrite (caller falls back to the plain parse) past it.
    let mut rebuilt_len = target.len()
        + span_name.as_ref().map_or(0, String::len)
        + level.as_ref().map_or(0, |level| level.len() + 1)
        + 4;
    for (idx, field) in fields.iter().enumerate() {
        match &field.value {
            Some(value) => {
                let rewritten = rewrite_field_value(value)?;
                if rewritten != *value {
                    needs_rewrite = true;
                }
                rebuilt_len += field.name.len() + 1 + rewritten.len() + usize::from(idx > 0);
                if rebuilt_len > MAX_NORMALIZE_DIRECTIVE_BYTES {
                    return None;
                }
                rebuilt_fields.push(format!("{}={}", field.name, rewritten));
            }
            None => {
                rebuilt_len += field.name.len() + usize::from(idx > 0);
                if rebuilt_len > MAX_NORMALIZE_DIRECTIVE_BYTES {
                    return None;
                }
                rebuilt_fields.push(field.name.clone());
            }
        }
    }
    if !needs_rewrite {
        return None;
    }
    let mut out = String::with_capacity(candidate.len() + 32);
    out.push_str(target);
    out.push('[');
    if let Some(span) = &span_name {
        out.push_str(span);
    }
    out.push('{');
    out.push_str(&rebuilt_fields.join(","));
    out.push_str("}]");
    if let Some(level) = &level {
        out.push('=');
        out.push_str(level);
    }
    if out.len() > MAX_NORMALIZE_DIRECTIVE_BYTES {
        return None;
    }
    Some(out)
}

fn collect_directives(segment: &str, valid: &mut Vec<tracing_subscriber::filter::Directive>) {
    // Oversized segments normalize to empty (the >64 KiB guard in
    // `normalize_directive`), but that must not drop absorbed siblings
    // sight-unseen: route the raw segment through the bounded piece
    // salvage above instead (its piece/attempt/byte caps bound the
    // work, and each candidate is normalized — and so size-guarded —
    // on its own).
    if segment.len() > MAX_NORMALIZE_DIRECTIVE_BYTES {
        salvage_unbalanced_directive(segment, valid);
        return;
    }
    let directive = normalize_directive(segment);
    if directive.is_empty() {
        return;
    }
    if let Some(parsed) = parse_directive_lenient(&directive) {
        // An unbalanced whole must not swallow a bracketed sibling as
        // a field (`bad[{x=1,valid[{y=2}]=debug` parses as one `bad`
        // directive): when a later comma piece starts a fresh
        // bracketed directive, fall through to the salvage split
        // below instead of accepting the swallowing candidate. A
        // balanced whole parse is accepted as-is (its `[{` pieces are
        // field/regex content of the one directive).
        let swallows_sibling = directive_has_unbalanced(&directive)
            && split_salvage_pieces(&directive)
                .iter()
                .skip(1)
                .any(|piece| fresh_bracketed_directive_piece(piece));
        if !swallows_sibling {
            valid.push(parsed);
            return;
        }
    }
    // Salvage: an unclosed bracket/quote absorbed the directives after it
    // into this one segment (the depth-zero splitter never saw their
    // commas). Re-split the segment on its raw commas and salvage the
    // pieces — longest combinations first, so a bracketed directive
    // starting at a later piece still parses as one — instead of losing
    // every absorbed sibling to the one broken segment. A *balanced*
    // but invalid segment (a typo'd level) yields no salvage: its pieces
    // are fragments of the one directive, not siblings.
    salvage_unbalanced_directive(&directive, valid);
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
        // A comma inside a nested `[...]` of the value is content, not
        // the field separator: whitespace hugging it stays verbatim.
        assert_eq!(
            normalize_directive("t[{msg=a[ , b]}] = debug"),
            "t[{msg=a[ , b]}]=debug"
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
        // A depth-zero `(?x)` flag in one directive must not leak verbose
        // comment handling across the directive comma: the `#` in the
        // next directive is a literal, so its following comma still
        // splits.
        assert_eq!(split_directives("a(?x)b,c#d,e"), vec!["a(?x)b", "c#d", "e"]);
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
    fn escaped_brace_does_not_drop_following_value_space() {
        // `\{` is regex content, not a structural brace: the space
        // after it is strictly inside the field value and survives.
        assert_eq!(
            normalize_directive(r"t[{msg=a\{ b}] = debug"),
            r"t[{msg=a\{ b}]=debug"
        );
    }

    #[test]
    fn colon_padding_at_depth_zero_is_dropped() {
        assert_eq!(
            normalize_directive("my_crate :: module = debug"),
            "my_crate::module=debug"
        );
        assert_eq!(
            normalize_directive("my_crate:: module::sub = debug"),
            "my_crate::module::sub=debug"
        );
    }

    #[test]
    fn salvage_split_respects_quoted_commas() {
        assert_eq!(
            split_salvage_pieces(r#"bad[{msg="a,b}c",valid=debug"#),
            vec![r#"bad[{msg="a,b}c""#, "valid=debug"]
        );
    }

    #[test]
    fn bracketed_sibling_is_not_swallowed_as_a_field() {
        let filter = build_env_filter("bad[{x=1,valid[{y=2}]=debug", "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("valid[{y=2}]=debug"), "{text}");
        assert!(!text.contains("bad"), "{text}");
    }

    #[test]
    fn oversized_directive_normalizes_to_nothing() {
        let huge = "t".repeat(MAX_NORMALIZE_DIRECTIVE_BYTES + 1);
        assert_eq!(normalize_directive(&huge), "");
    }

    #[test]
    fn fresh_bracketed_piece_covers_span_and_empty_target_forms() {
        // Every directive-start bracket pattern counts: target+fields,
        // target+named span, span-only (no fields), empty target, and
        // padded spellings of each.
        for piece in [
            "valid[{y=2}]=debug",
            "valid[span{y=2}]=debug",
            "valid[span]=debug",
            "[{y=2}]=debug",
            "[span{y=2}]=debug",
            "[span]=debug",
            " valid [{y=2}]=debug",
            " valid [ span {y=2} ]=debug",
            "[ {y=2} ]=debug",
            "[ span ]=debug",
            // Ordinary `[` inside the span name balances: the inner
            // `]` is name content, the outer `]` is the directive's.
            "[a[b]c]=debug",
            "[a[b]c{y=2}]=debug",
            "valid[a[b]c]=debug",
            // A `{` opens the fields list at any bracket depth: the
            // span name is `a[b`, not a name swallowing the brace.
            "[a[b{y=2}]=debug",
            "valid[a[b{y=2}]=debug",
        ] {
            assert!(fresh_bracketed_directive_piece(piece), "{piece:?}");
        }
        // Field continuations are not fresh directive starts.
        for piece in ["y=2", "msg=foo[bar]", "plain"] {
            assert!(!fresh_bracketed_directive_piece(piece), "{piece:?}");
        }
    }

    #[test]
    fn span_only_fresh_detection_rejects_regex_classes_and_widens_span_names() {
        // A regex class inside a field value is not a span-only start:
        // `[a-z]}…` (class `]` then the field's `}`), a pure range class
        // even in `]=` form, a negated class, and a digit-start class.
        for piece in [
            "[a-z]}]=debug",
            "[a-z]=debug",
            "[0-9]=debug",
            "[^a-z]=debug",
            "valid[a-z]=debug",
            "[span]}]=debug",
        ] {
            assert!(!fresh_bracketed_directive_piece(piece), "{piece:?}");
        }
        // Spaced, colon and unicode span names are valid span tokens.
        for piece in [
            "[my span]=debug",
            "[my span{y=2}]=debug",
            "[ns:span]=debug",
            "valid[ns:span]=debug",
            "[\u{30b9}\u{30d1}\u{30f3}]=debug",
            "[span] = debug",
        ] {
            assert!(fresh_bracketed_directive_piece(piece), "{piece:?}");
        }
        // A bare class piece (nothing after `]`) is not a span-only
        // start, even though the same spelling with `=level` is.
        for piece in ["[bar]", "[span]", "valid[bar]"] {
            assert!(!fresh_bracketed_directive_piece(piece), "{piece:?}");
        }
    }

    #[test]
    fn bracketed_span_sibling_is_not_swallowed_as_a_field() {
        let filter = build_env_filter("bad[{x=1,valid[span{y=2}]=debug", "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("valid[span{y=2}]=debug"), "{text}");
        assert!(!text.contains("bad"), "{text}");
    }

    #[test]
    fn unclosed_quote_falls_back_to_raw_split_for_salvage() {
        assert_eq!(
            split_salvage_pieces(r#"bad[{msg="a,valid=debug"#),
            vec![r#"bad[{msg="a"#, "valid=debug"]
        );
        let filter = build_env_filter(r#"bad[{msg="a,valid=debug"#, "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("valid=debug"), "{text}");
        assert!(!text.contains("bad"), "{text}");
    }

    #[test]
    fn eof_verbose_comment_falls_back_to_raw_comma_split_for_salvage() {
        // An unterminated verbose-mode comment at EOF absorbs every
        // following comma exactly like an unclosed quote: the salvage
        // split must fall back to raw commas for the tail so the
        // absorbed sibling still salvages.
        assert_eq!(
            split_salvage_pieces("bad[{msg=(?x)a # note,valid=debug"),
            vec!["bad[{msg=(?x)a # note", "valid=debug"]
        );
        let filter = build_env_filter("bad[{msg=(?x)a # note,valid=debug", "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("valid=debug"), "{text}");
        assert!(!text.contains("bad"), "{text}");
    }

    #[test]
    fn bare_mid_value_quote_does_not_toggle_quote_state() {
        // A bare `"` inside an unquoted regex value is literal: it must
        // not pair across directives and swallow their commas.
        assert_eq!(
            split_directives(r#"t[{msg=a"b}]=info, valid=debug"#),
            vec![r#"t[{msg=a"b}]=info"#, " valid=debug"]
        );
        assert_eq!(
            split_directives(r#"t[{msg=a"b}]=info, u[{msg=c"d}]=info, valid=debug"#),
            vec![
                r#"t[{msg=a"b}]=info"#,
                r#" u[{msg=c"d}]=info"#,
                " valid=debug"
            ]
        );
        assert!(!directive_has_unbalanced(r#"t[{msg=a"b}]=info"#));
        // A quote that starts the field value (after `=`) still quotes.
        assert_eq!(
            split_directives(r#"t[{msg="a,b"}]=info, valid=debug"#),
            vec![r#"t[{msg="a,b"}]=info"#, " valid=debug"]
        );
    }

    #[test]
    fn escaped_char_does_not_update_prev_significant_for_next_quote() {
        // `\a` is escaped content: the quote after it still sees the
        // pre-escape `=` as prev_significant, so it starts the field
        // value and the quoted comma stays inside the one directive in
        // every scanner (splitter, trim, level scan, balance, salvage).
        let raw = r#"t[{msg=\a"a,b"}]=info, valid=debug"#;
        assert_eq!(
            split_directives(raw),
            vec![r#"t[{msg=\a"a,b"}]=info"#, " valid=debug"]
        );
        assert!(!directive_has_unbalanced(r#"t[{msg=\a"a,b"}]=info"#));
        assert_eq!(
            split_salvage_pieces(r#"bad[{msg=\a"a,b}",valid=debug"#),
            vec![r#"bad[{msg=\a"a,b}""#, "valid=debug"]
        );
        // The trim scanner preserves the quoted value (and its comma)
        // as one field value instead of treating the quote as bare.
        assert_eq!(
            normalize_directive(r#"t[{msg=\a"a,b"}] = info"#),
            r#"t[{msg=\a"a,b"}]=info"#
        );
        // A UTF-8 target head is a fresh bracketed directive start.
        assert!(fresh_bracketed_directive_piece("café[span{y=2}]=debug"));
        assert!(fresh_bracketed_directive_piece("café[{y=2}]=debug"));
        assert!(fresh_bracketed_directive_piece("über[span]=debug"));
    }

    #[test]
    fn salvage_budget_is_per_start_not_cumulative_abort() {
        // Early longest joins from the broken head each fit the byte cap
        // individually but exhaust it cumulatively; the valid sibling at
        // a later start must still salvage on its fresh budget.
        let raw = format!(
            "bad[,p={},q={},valid=debug",
            "a".repeat(30_000),
            "b".repeat(30_000)
        );
        let filter = build_env_filter(&raw, "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("valid=debug"), "{text}");
        assert!(!text.contains("bad"), "{text}");
    }

    #[test]
    fn salvage_attempts_budget_is_per_start_not_global_abort() {
        // Dozens of failing pieces each burn their longest-first joins
        // from their own start — far past the old global attempt cap in
        // aggregate — yet the valid sibling at the last start must
        // still salvage on its fresh per-start budget.
        let mut raw = String::from("bad[{x=1");
        for n in 0..60 {
            raw.push_str(&format!(",p{n}=boguslevel"));
        }
        raw.push_str(",valid=debug");
        let filter = build_env_filter(&raw, "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("valid=debug"), "{text}");
        assert!(!text.contains("bad"), "{text}");
        assert!(!text.contains("boguslevel"), "{text}");
    }

    #[test]
    fn comma_quote_inside_regex_class_does_not_start_a_quoted_value() {
        // The comma before the quote sits inside a `[...]` regex class
        // nested in the brace frame: the stack top is `[`, not `{`, so
        // the quote is class content and must not swallow the following
        // directive's comma.
        let raw = r#"t[{msg=[a,"b]}]=info, valid=debug"#;
        assert_eq!(
            split_directives(raw),
            vec![r#"t[{msg=[a,"b]}]=info"#, " valid=debug"]
        );
        assert!(!directive_has_unbalanced(r#"t[{msg=[a,"b]}]=info"#));
        // A comma at a brace-frame top still starts the next field's
        // quoted value.
        assert_eq!(
            split_directives(r#"t[{msg=a,x="b,c"}]=info, valid=debug"#),
            vec![r#"t[{msg=a,x="b,c"}]=info"#, " valid=debug"]
        );
    }

    #[test]
    fn fresh_bracketed_piece_allows_padding_around_colons_and_loose_span_names() {
        // Padding around `::` in the target head still reaches the bracket.
        for piece in [
            "valid :: module [{y=2}]=debug",
            "valid :: module [span]=debug",
            "valid::module [{y=2}]=debug",
            "valid ::module[span{y=2}]=debug",
        ] {
            assert!(fresh_bracketed_directive_piece(piece), "{piece:?}");
        }
        // Span+fields names may start with a digit or contain `=`: the
        // following `{` is what marks the span+fields form.
        for piece in [
            "[0span{y=2}]=debug",
            "valid[0span{y=2}]=debug",
            "[span=name{y=2}]=debug",
            "valid[span=name{y=2}]=debug",
        ] {
            assert!(fresh_bracketed_directive_piece(piece), "{piece:?}");
        }
        // The span-only form stays strict: digit-start, `=`-bearing and
        // pure-range-class names are not directive starts.
        for piece in ["[0span]=debug", "[span=name]=debug", "[a=b]=debug"] {
            assert!(!fresh_bracketed_directive_piece(piece), "{piece:?}");
        }
    }

    #[test]
    fn salvage_shorter_same_start_candidate_survives_cumulative_budget() {
        // From the `valid=debug` start, the two longest joins each fit
        // the byte cap alone but exhaust it cumulatively; the valid
        // shortest same-start candidate must still be tried (failed
        // joins are bounded by the attempt budget, not by cumulative
        // bytes counted against this start).
        let raw = format!(
            "bad[{{x=1,valid=debug,{},{}",
            "a".repeat(30_000),
            "b".repeat(30_000)
        );
        let filter = build_env_filter(&raw, "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("valid=debug"), "{text}");
        assert!(!text.contains("bad"), "{text}");
    }

    #[test]
    fn oversized_segment_routes_through_bounded_salvage() {
        // >64 KiB segment normalizes to empty, but its absorbed sibling
        // past the huge piece must still salvage (bounded caps apply).
        let raw = format!("bad[{{x=1,{},valid=debug", "a".repeat(70_000));
        let filter = build_env_filter(&raw, "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("valid=debug"), "{text}");
        assert!(!text.contains("bad"), "{text}");
    }

    #[test]
    fn name_whitespace_runs_are_preserved_verbatim() {
        // Internal runs in span names are name content, not padding:
        // collapsing `my  span` to `my span` renames the span.
        assert_eq!(
            normalize_directive("t[my  span]=debug"),
            "t[my  span]=debug"
        );
        // Punctuation-adjacent padding is still dropped.
        assert_eq!(
            normalize_directive("t[ my span ] = debug"),
            "t[my span]=debug"
        );
        // The fields `{` hugs at any ordinary-`[` depth: it ends the
        // span-name level, so padding before it drops even though the
        // `[` before it is ordinary span-name content.
        assert_eq!(
            normalize_directive("t[a[b {x=1}]=debug"),
            "t[a[b{x=1}]=debug"
        );
    }

    #[test]
    fn nested_quantifier_brace_keeps_value_whitespace() {
        // A `{2, 3}` quantifier inside a field value is value content:
        // the space after its comma hugs no field boundary (the field
        // frame is deeper than the nested brace frame), so it survives.
        assert_eq!(
            normalize_directive("t[{msg=a{2, 3}}] = debug"),
            "t[{msg=a{2, 3}}]=debug"
        );
        assert_eq!(
            normalize_directive("t[{msg=a[ , b]}] = debug"),
            "t[{msg=a[ , b]}]=debug"
        );
    }

    #[test]
    fn field_values_with_quantifiers_equals_and_quoted_commas_survive() {
        // Upstream's field tokenizer ends a field at any `,`/`}` and
        // truncates values at a second `=`; our custom parse rewrites
        // those values (quantifier expansion, hex escapes) so the whole
        // directive still parses as ONE directive with its level intact.
        let filter = build_env_filter("t[{msg=a{2,3}}]=info, valid=debug", "dflt=info");
        let text = filter.to_string();
        assert!(
            text.contains("t[{msg=(?:aa"),
            "quantifier expanded (wrapped as one atom): {text}"
        );
        assert!(text.contains("]=info"), "{text}");
        assert!(text.contains("valid=debug"), "sibling survives: {text}");
        assert!(!text.contains("dflt"), "not the fallback: {text}");

        let filter = build_env_filter("t[{msg=a=b}]=info", "dflt=info");
        let text = filter.to_string();
        assert!(text.contains("x3d"), "= encoded, not truncated: {text}");
        assert!(text.contains("]=info"), "{text}");
        assert!(!text.contains("dflt"), "not the fallback: {text}");

        let filter = build_env_filter(r#"t[{msg="a,b"}]=info"#, "dflt=info");
        let text = filter.to_string();
        assert!(text.contains("x2c"), "quoted comma encoded: {text}");
        assert!(text.contains("]=info"), "{text}");
        assert!(!text.contains("dflt"), "not the fallback: {text}");
    }

    #[test]
    fn char_class_brace_is_not_a_frame_in_scanners() {
        // `{` inside a regex character class is content: it must not
        // push a brace frame (which made the class `]` mismatch and
        // absorbed following directives into the broken segment).
        let raw = r"t[{msg=[a{]}]=info, valid=debug";
        assert_eq!(
            split_directives(raw),
            vec![r"t[{msg=[a{]}]=info", " valid=debug"]
        );
        assert!(!directive_has_unbalanced(r"t[{msg=[a{]}]=info"));
        assert_eq!(
            normalize_directive(r"t[{msg=[a{]}] = info"),
            r"t[{msg=[a{]}]=info"
        );
        let filter = build_env_filter(raw, "dflt=info");
        let text = filter.to_string();
        assert!(text.contains("valid=debug"), "{text}");
        assert!(text.contains("]=info"), "{text}");
    }

    #[test]
    fn paren_nesting_protects_commas_and_braces_in_field_scans() {
        // Commas inside `(...)` are regex content in split_field_pieces.
        assert_eq!(
            split_field_pieces("msg=(a,b),x=1"),
            vec!["msg=(a,b)", "x=1"]
        );
        assert_eq!(
            split_field_pieces("msg=(?:a,(b,c)),x=1"),
            vec!["msg=(?:a,(b,c))", "x=1"]
        );
        // A `}` inside parens does not close the fields brace in the
        // rewrite scan (it is escaped as a literal by the rewrite).
        let filter = build_env_filter(r"t[{msg=(a}b),x=1}]=info", "dflt=info");
        let text = filter.to_string();
        assert!(text.contains("]=info"), "{text}");
        assert!(!text.contains("dflt"), "{text}");
        // Verbose `#` comments are skipped in all three field
        // scanners: separators/frames inside the comment (`)`, `}`,
        // `]`, `,`) neither split the field, close the fields brace,
        // nor end the span.
        assert_eq!(
            split_field_pieces("msg=(?x)a # , ) } \n b,x=1"),
            vec!["msg=(?x)a # , ) } \n b", "x=1"]
        );
        let span = "t[{msg=(?x)a # ]}\n b}]";
        assert_eq!(find_span_close(span, 1), Some(span.len() - 1));
        assert_eq!(
            rewrite_problematic_directive("t[{msg=(?x)a # },]\n b{2},x=1}]=info").as_deref(),
            Some("t[{msg=(?x)a \n (?:bb),x=1}]=info")
        );
    }

    #[test]
    fn paren_frames_and_class_first_close_in_all_scanners() {
        // A `]` as the first class char (after `[` or `[^`) is literal
        // class content: the class closes at the *second* `]`, so the
        // inner field `=` never surfaces as the level separator.
        let raw = r"t[{msg=[}],x=1}]=info";
        assert_eq!(level_separator_index(raw), Some(raw.rfind('=').unwrap()));
        assert!(!directive_has_unbalanced(raw));
        let raw = r"t[{msg=[^}]],x=1}]=info";
        assert_eq!(level_separator_index(raw), Some(raw.rfind('=').unwrap()));
        // Whitespace hugging a comma inside a `(...)` group is regex
        // content (the paren frame is deeper than the field frame), so
        // the trim scanner preserves it instead of dropping it as
        // field-separator padding.
        assert_eq!(
            normalize_directive("t[{msg=(a , b)}] = debug"),
            "t[{msg=(a , b)}]=debug"
        );
        // A `)`-group's `}` is content in the directive splitter too:
        // the segment stays one directive and balances.
        assert_eq!(
            split_directives(r"t[{msg=(a}b),x=1}]=info, valid=debug"),
            vec![r"t[{msg=(a}b),x=1}]=info", " valid=debug"]
        );
        assert!(!directive_has_unbalanced(r"t[{msg=(a}b),x=1}]=info"));
    }

    #[test]
    fn span_close_treats_parens_and_brackets_in_span_name_as_ordinary() {
        // `(`/`[` (and their balancing `]`/` )`) inside a span name are
        // name characters, not frames: the close is the span's own
        // final `]`, and the fields rewrite still applies past them.
        for raw in ["t[a(b)]", "t[a[b]c]", "t[a(b[c])]"] {
            assert_eq!(find_span_close(raw, 1), Some(raw.len() - 1), "{raw}");
        }
        let rewritten = rewrite_problematic_directive("t[a(b){msg=x{2}}]=info")
            .expect("paren span name rewrites");
        assert!(rewritten.contains("a(b)"), "{rewritten}");
        assert!(rewritten.contains("(?:xx)"), "{rewritten}");
        let rewritten = rewrite_problematic_directive("t[a[b]c{msg=x{2}}]=info")
            .expect("bracket span name rewrites");
        assert!(rewritten.contains("a[b]c"), "{rewritten}");
    }

    #[test]
    fn span_name_paren_is_ordinary_in_all_scanners() {
        // Round 51: an unbalanced `(` in a span name is ordinary
        // everywhere (not only in `find_span_close`), so the span's
        // `]` still closes and siblings still split.
        for raw in ["t[a(b]=info", "t[a(b){x=1}]=info", "t[a)b]=info"] {
            assert!(!directive_has_unbalanced(raw), "{raw}");
            assert!(find_span_close(raw, 1).is_some(), "{raw}");
        }
        assert_eq!(
            split_directives("t[a(b]=info, valid=debug"),
            vec!["t[a(b]=info", " valid=debug"]
        );
        assert_eq!(level_separator_index("t[a(b]=info"), Some("t[a(b]".len()));
        assert_eq!(normalize_directive("t[ a(b ] = info"), "t[a(b]=info");
        assert_eq!(
            split_salvage_pieces("bad[a(b,c{d=1"),
            vec!["bad[a(b", "c{d=1"]
        );
        // Padded head resumed after a consumed `::`.
        for piece in [
            "valid:: module [{y=2}]=debug",
            "valid:: module[span]=debug",
            "valid:: module :: sub [{y=2}]=debug",
        ] {
            assert!(fresh_bracketed_directive_piece(piece), "{piece:?}");
        }
        // Quantifier max overflow abandons the whole rewrite (like min).
        assert_eq!(rewrite_field_value("a{1,99999999999}"), None);
        assert_eq!(rewrite_field_value("a{99999999999}"), None);
        // ...while in-range ranges still rewrite.
        assert!(rewrite_field_value("a{1,3}").is_some());
    }

    #[test]
    fn value_internal_equals_whitespace_is_preserved_in_trim() {
        // Only the FIRST `=` (the field separator) hugs a trim
        // boundary: whitespace after a value-internal `=` is regex
        // content and survives normalization verbatim, while padding
        // around the separator/`}` still drops.
        assert_eq!(
            normalize_directive("t[{msg=a= b}] = debug"),
            "t[{msg=a= b}]=debug"
        );
        assert_eq!(
            normalize_directive("t[{msg= a= b }] = debug"),
            "t[{msg=a= b}]=debug"
        );
        assert_eq!(
            normalize_directive("t[{msg==  x}] = debug"),
            "t[{msg==  x}]=debug"
        );
    }

    #[test]
    fn large_bounded_repeat_uses_flat_tail_within_nest_limit() {
        let rw = |v: &str| rewrite_field_value(v).unwrap();
        // Small counts keep the nested-optional tail.
        assert_eq!(rw("a{0,3}"), "(?:(?:a(?:a(?:a)?)?)?)");
        // Large counts go flat: sequential independent optionals at
        // constant depth, so `a{0,100}` stays within the parser nest
        // limit instead of nesting 100 groups deep.
        let expected = format!("(?:{})", "(?:a)?".repeat(100));
        assert_eq!(rw("a{0,100}"), expected);
        let expected = format!("(?:aa{})", "(?:a)?".repeat(50));
        assert_eq!(rw("a{2,52}"), expected);
        // The flat form still parses upstream as one directive.
        assert!(parse_directive_lenient("t[{msg=a{0,100}}]=info").is_some());
    }

    #[test]
    fn rebuilt_directive_aggregate_size_cap_abandons_rewrite() {
        // Many individually-capped field expansions must not rebuild
        // a directive past the aggregate normalize cap.
        let small = "t[{msg=a{0,100}}]=info";
        assert!(rewrite_problematic_directive(small).is_some());
        let fields: Vec<String> = (0..200).map(|i| format!("f{i}=a{{0,100}}")).collect();
        let huge = format!("t[{{{}}}]=info", fields.join(","));
        assert!(
            rewrite_problematic_directive(&huge).is_none(),
            "aggregate rebuilt size past the cap must abandon the rewrite"
        );
    }

    #[test]
    fn braced_unicode_properties_map_to_brace_free_categories() {
        let rw = |v: &str| rewrite_field_value(v).unwrap();
        // Mappable general categories drop the braces (a literal
        // `{`/`}` would end the field at the upstream tokenizer).
        assert_eq!(rw(r"\p{Letter}"), r"\pL");
        assert_eq!(rw(r"\p{L}"), r"\pL");
        // Two-letter abbreviations have no brace-free spelling
        // (`\pNd` would read as `\pN` + literal `d`): stay verbatim.
        assert_eq!(rw(r"\p{Nd}"), r"\p{Nd}");
        assert_eq!(rw(r"\p{Decimal_Number}"), r"\p{Decimal_Number}");
        assert_eq!(rw(r"\p{gc=Letter}"), r"\pL");
        assert_eq!(rw(r"\p{gc:Letter}"), r"\pL");
        assert_eq!(rw(r"\p{General_Category:Letter}"), r"\pL");
        assert_eq!(rw(r"\p{gc:Nd}"), r"\p{gc:Nd}");
        assert_eq!(rw(r"\P{Number}"), r"\PN");
        assert_eq!(rw(r"\p{Lowercase_Letter}"), r"\p{Lowercase_Letter}");
        // Unmappable interiors (scripts, non-gc forms) stay verbatim.
        assert_eq!(rw(r"\p{Greek}"), r"\p{Greek}");
        assert_eq!(rw(r"\p{sc=Cyrillic}"), r"\p{sc=Cyrillic}");
        // Brace-free and quantifier forms are unchanged/whole-atom.
        assert_eq!(rw(r"\pL"), r"\pL");
        assert_eq!(rw(r"\p{Letter}{2}"), r"(?:\pL\pL)");
    }

    #[test]
    fn trim_preserves_span_name_spaces_and_nested_brace_equals() {
        // Spaces inside the span-name brackets are name content,
        // even next to an ordinary-bracket char in the name.
        assert_eq!(
            normalize_directive("t[my (span) name{x=1}]=debug"),
            "t[my (span) name{x=1}]=debug"
        );
        // A nested quantifier brace's `=`/`,` are value content: only
        // the fields frame's first `=` is the separator, so the run
        // after a nested-brace `=` is preserved value whitespace.
        assert_eq!(
            normalize_directive("t[{msg=a{2, 3}b}] = debug"),
            "t[{msg=a{2, 3}b}]=debug"
        );
    }

    #[test]
    fn escaped_separators_hex_escape_in_rebuilt_values() {
        let rw = |v: &str| rewrite_field_value(v).unwrap();
        assert_eq!(rw(r"a\,b\}c\=d\{e"), r"a\x2cb\x7dc\x3dd\x7be");
        assert_eq!(rw(r"[\,\}\=\{]"), r"[\x2c\x7d\x3d\x7b]");
    }

    #[test]
    fn codepoint_escapes_consume_whole_atoms_end_to_end() {
        let rw = |v: &str| rewrite_field_value(v).unwrap();
        // Braced forms convert to brace-free \uXXXX/\UXXXXXXXX.
        assert_eq!(rw(r"\x{41}"), r"\u0041");
        assert_eq!(rw(r"\u{2c}"), r"\u002c");
        assert_eq!(rw(r"\U{1F600}"), r"\U0001f600");
        // Unbraced forms consume at full width.
        assert_eq!(rw(r"\u0041"), r"\u0041");
        assert_eq!(rw(r"\U00000041"), r"\U00000041");
        assert_eq!(rw(r"\x41"), r"\x41");
        // A quantifier expands over the WHOLE escape atom, not its
        // last digit/hex letter.
        assert_eq!(rw(r"\u0041{2}"), r"(?:\u0041\u0041)");
        assert_eq!(rw(r"\x{41}{2}"), r"(?:\u0041\u0041)");
        assert_eq!(rw(r"\U00000041{2}"), r"(?:\U00000041\U00000041)");
        // Same inside character classes.
        assert_eq!(rw(r"[\x{41}]"), r"[\u0041]");
        assert_eq!(rw(r"[\u0041]"), r"[\u0041]");
        // The converted form parses upstream as one directive.
        let filter = build_env_filter(r"t[{msg=\x{2c}}]=info", "dflt=info");
        let text = filter.to_string();
        assert!(text.contains("u002c"), "{text}");
        assert!(text.contains("]=info"), "{text}");
        assert!(!text.contains("dflt"), "{text}");
    }

    #[test]
    fn braced_property_escapes_keep_literal_braces_in_rebuilt_values() {
        // Mappable general categories become brace-free (`\p{L}` ->
        // `\pL`): literal braces would end the field at the upstream
        // tokenizer, and hex-escaping after `\p` breaks the property
        // syntax entirely (`\p\x7bL\x7d` is `UnicodeClassInvalid`).
        // Unmappable interiors (scripts) keep literal braces verbatim.
        let rw = |v: &str| rewrite_field_value(v).unwrap();
        assert_eq!(rw(r"\p{L}"), r"\pL");
        assert_eq!(rw(r"\P{L}"), r"\PL");
        assert_eq!(rw(r"\p{gc=Letter}"), r"\pL");
        assert_eq!(rw(r"[\p{L}]"), r"[\pL]");
        assert_eq!(rw(r"\p{Greek}"), r"\p{Greek}");
        // Still one whole atom: a quantifier expands over the whole
        // property escape, not over its closing brace.
        assert_eq!(rw(r"\p{L}{2}"), r"(?:\pL\pL)");
    }

    #[test]
    fn salvage_attempts_reach_natural_bound_for_last_piece() {
        // 62 failing pieces burn their longest-first joins (past the
        // old 2048 total cap in aggregate); the valid sibling in the
        // last piece must still salvage within the natural bound.
        let mut raw = String::from("bad[{x=1");
        for n in 0..62 {
            raw.push_str(&format!(",p{n}=boguslevel"));
        }
        raw.push_str(",valid=debug");
        let filter = build_env_filter(&raw, "truongpaper=info");
        let text = filter.to_string();
        assert!(text.contains("valid=debug"), "{text}");
        assert!(!text.contains("bad"), "{text}");
    }

    #[test]
    fn quote_after_equals_inside_class_or_paren_does_not_start_a_value() {
        // An `=` inside a regex class or a `(...)` group is content, not
        // the field separator: the quote after it must not toggle quote
        // state (it would otherwise pair across the directive and
        // swallow the following comma).
        for raw in [
            r#"t[{msg=[a="b]}]=info, valid=debug"#,
            r#"t[{msg=(a="b)}]=info, valid=debug"#,
        ] {
            let parts = split_directives(raw);
            assert_eq!(parts.len(), 2, "{raw:?} -> {parts:?}");
            assert!(parts[1].trim() == "valid=debug", "{raw:?} -> {parts:?}");
            assert!(!directive_has_unbalanced(parts[0].trim()), "{raw:?}");
        }
        // `::` padding inside a span name (bracket depth > 0) drops like
        // the depth-zero target case, while deeper regex content keeps
        // its whitespace.
        assert_eq!(
            normalize_directive("t[my_crate :: module]=debug"),
            "t[my_crate::module]=debug"
        );
        assert_eq!(
            normalize_directive("t[my span :: sub {x=1}]=debug"),
            "t[my span::sub{x=1}]=debug"
        );
    }

    #[test]
    fn digit_atom_expansion_is_group_wrapped_and_nested_class_first_close() {
        let rw = |v: &str| rewrite_field_value(v).unwrap();
        // A bare digit expansion stays a regex upstream (`(?:111)`), not
        // a bare `u64` literal (`111`).
        assert_eq!(rw("1{3}"), "(?:111)");
        assert_eq!(rw("1{2,3}"), "(?:11(?:1)?)");
        assert_eq!(rw("1{2,}"), "(?:11(?:1)*)");
        assert_eq!(rw("12{2}"), "1(?:22)");
        // Every expansion is one non-capturing atom (stacked-quantifier
        // and bool/float-literal safety), digit or not.
        assert_eq!(rw("a{3}"), "(?:aaa)");
        assert_eq!(rw("(true){1}"), "(?:(true))");
        // A nested class whose first char is `]` keeps that `]` as
        // literal class content; the class still closes at the matching
        // outer `]`, and separators inside stay hex-escaped.
        assert_eq!(rw(r"[[],]]"), r"[[]\x2c]]");
        assert_eq!(rw(r"[^],]"), r"[^]\x2c]");
    }

    #[test]
    fn depth_zero_escaped_comma_splits_and_boundary_assertions_survive() {
        // `\,` at bracket depth zero separates directives (the escape
        // is consumed with the comma); inside a fields frame it is
        // regex content and the directive stays whole.
        assert_eq!(
            split_directives(r"a=debug\,b=info, c=warn"),
            vec!["a=debug", "b=info", " c=warn"]
        );
        assert_eq!(
            split_directives(r"t[{msg=a\,b}]=info, valid=debug"),
            vec![r"t[{msg=a\,b}]=info", " valid=debug"]
        );
        // regex-crate `\b{start}`-family assertions: preserving the
        // braces verbatim breaks the rebuilt directive (upstream's
        // field tokenizer ends the field at the inner `}`), and
        // hex-escaping them would match literal text — so our rewrite
        // is SKIPPED for any field carrying one (`None`), and the
        // caller falls back to the upstream parse of the original
        // value, which handles the assertion correctly. (Residual,
        // documented in `rewrite_field_value`: a boundary assertion
        // combined with a `{n,m}` quantifier in one field keeps
        // upstream's quantifier mis-split.)
        assert_eq!(rewrite_field_value(r"\b{start}a{2}"), None);
        assert_eq!(rewrite_field_value(r"\b{end-half}x"), None);
        assert_eq!(rewrite_field_value(r"a\b{end}"), None);
        // Residual (verified against tracing-subscriber): upstream's
        // field tokenizer truncates the value at the assertion's
        // inner `}` (`\b{start` fails regex compilation), so a field
        // directive carrying `\b{…}` is dropped by the upstream parse
        // with or without our rewrite — skipping the rewrite at
        // least never literalizes the assertion into a
        // wrong-matching directive, and directives without boundary
        // assertions are unaffected.
    }

    #[test]
    fn quantified_named_groups_and_stacked_quantifiers_expand_safely() {
        let rw = |v: &str| rewrite_field_value(v).unwrap();
        // Repeats past the first de-capture the named group.
        assert_eq!(rw(r"(?P<x>a){2}"), r"(?:(?P<x>a)(?:a))");
        assert_eq!(rw(r"(?<x>a){2,3}"), r"(?:(?<x>a)(?:a)(?:(?:a))?)");
        // A stacked quantifier expands over the whole previous
        // expansion (kept as one wrapped atom).
        assert_eq!(rw("a{2}{2}"), "(?:(?:aa)(?:aa))");
        assert_eq!(rw("a{2}*"), "(?:aa)*");
        // Verbose-mode whitespace is not an atom: the quantifier
        // expands over `a` (the space stays in the output for the
        // engine to ignore, trailing the repeated copies), scoped and
        // directive forms alike.
        assert_eq!(rw(r"(?x)a {2}"), r"(?x)(?:a a )");
        assert_eq!(rw(r"(?x:a {2})"), r"(?x:(?:a a ))");
        assert_eq!(rw(r"(?-x:(?x)a {2})"), r"(?-x:(?x)(?:a a ))");
        // Outside x-mode a space IS the quantified atom.
        assert_eq!(rw("a {2}"), "a(?:  )");
        // A `+` after a `{n,m}` quantifier is a STACKED repetition on
        // the whole expansion (the regex crate has no possessive
        // quantifiers), not a suffix to swallow: `a{2}+` is `(?:aa)+`,
        // and a following lazy `?` rides along in the output.
        assert_eq!(rw("a{2}+"), "(?:aa)+");
        assert_eq!(rw("a{2}+?"), "(?:aa)+?");
        // Verbose-mode `#` comments run to end-of-line: their content
        // opens no frames and registers no atoms (the `( {2}` inside
        // the comment is inert), while a quantifier after the comment
        // still expands over its real preceding atom. The comment span
        // is stripped from the rebuilt value (only the preceding space
        // and the terminating newline remain), so separators inside a
        // comment can never act as directive structure upstream.
        assert_eq!(rw("(?x)a # ( {2}\n b{2}"), "(?x)a \n (?:bb)");
        // A `#` inside the bare-directive header is judged by the
        // header's own x-flag: `(?x` turns x-mode on for it, so the
        // comment is stripped (not judged by the enclosing frame).
        assert_eq!(rw("(?x #c\n) a{2}"), "(?x \n) (?:aa)");
        // Hyphen separators in general-category names normalize like
        // `_`/space: `general-category=Letter` is the single-letter
        // `L` category, while a hyphenated two-letter category stays
        // verbatim braced.
        assert_eq!(rw(r"\p{general-category=Letter}"), r"\pL");
        assert_eq!(rw(r"\p{spacing-mark}"), r"\p{spacing-mark}");
        assert_eq!(rw("(?x)a # ,}=[]\n b{2}"), "(?x)a \n (?:bb)");
        // X-mode spaced group headers: whitespace/comments after `(?`
        // still parse the flags (`(? x : …)` is verbose inside), and a
        // spaced named group de-captures on repeat copies.
        assert_eq!(rw(r"(?x:(? x : a {2}))"), r"(?x:(? x : (?:a a )))");
        assert_eq!(rw(r"(?x)(? P <x> a){2}"), r"(?x)(?:(? P <x> a)(?: a))");
        // Whitespace/comments right after `(` (enclosing verbose) are
        // header spacing too: a spaced `(?x)( ?-x:…)` scope turns
        // verbose OFF inside (the space quantifies), and a spaced
        // bare directive propagates that off to the enclosing group.
        assert_eq!(rw(r"(?x)( ?-x: a {2})"), r"(?x)( ?-x: a(?:  ))");
        assert_eq!(rw(r"(?x)( ?-x) a {2}"), r"(?x)( ?-x) a(?:  )");
        // X-mode comments/spaces inside a counted quantifier (before
        // the digits, around the comma) and between `}` and the lazy
        // `?` are padding the engine ignores.
        assert_eq!(rw("(?x)a{ #c\n 2 }"), "(?x)(?:aa)");
        assert_eq!(rw("(?x)a{#\n2,3}"), "(?x)(?:aa(?:a)?)");
        assert_eq!(rw("(?x)a{2} #c\n ?b"), "(?x)(?:aa)b");
        // X-mode pad after an escape letter: `\x 41` / `\p {L}` are
        // whole atoms (quantifiers expand over them, pad dropped).
        assert_eq!(rw(r"(?x)\x 41{2}"), r"(?x)(?:\x41\x41)");
        assert_eq!(rw(r"(?x)\p {L}{2}"), r"(?x)(?:\pL\pL)");
        assert_eq!(rw(r"(?x)\u 0061{2}"), r"(?x)(?:\u0061\u0061)");
        // Outside x-mode the pad is literal: `\x 41` stays malformed.
        assert_eq!(rewrite_field_value(r"\x 41"), None);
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
