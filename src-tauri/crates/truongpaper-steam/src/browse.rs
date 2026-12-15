//! Guest Workshop discovery from Steam Community's public server-rendered JSON.
//! No Steam cookies, Web API keys, or remote JavaScript enter the Studio webview.
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, time::Duration};

use crate::{WorkshopPreview, WALLPAPER_ENGINE_APP_ID};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkshopSort {
    #[default]
    Trending,
    MostSubscribed,
    Newest,
    TopRated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkshopBrowseQuery {
    pub search: String,
    pub sort: WorkshopSort,
    pub page: u32,
    pub days: i32,
    pub tags: Vec<String>,
}

impl Default for WorkshopBrowseQuery {
    fn default() -> Self {
        Self {
            search: String::new(),
            sort: WorkshopSort::Trending,
            page: 1,
            days: 7,
            tags: vec![],
        }
    }
}

/// Serializes an interned author as a plain JSON string (the wire
/// format is unchanged by the `Arc<str>` storage).
fn serialize_author<S>(author: &std::sync::Arc<str>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(author)
}

fn deserialize_author<'de, D>(deserializer: D) -> Result<std::sync::Arc<str>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(std::sync::Arc::from)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkshopBrowseItem {
    #[serde(flatten)]
    pub preview: WorkshopPreview,
    /// Interned persona name: one allocation per distinct author,
    /// shared (`Arc` clone = refcount bump, no string copy) by every
    /// item from that author. Cloning a whole browse page therefore
    /// retains O(distinct authors) author bytes — bounded by the
    /// response size — instead of one persona-name copy per item.
    #[serde(
        serialize_with = "serialize_author",
        deserialize_with = "deserialize_author"
    )]
    pub author: std::sync::Arc<str>,
    pub subscribers: u64,
    pub rating: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkshopTag {
    pub tag: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkshopTagGroup {
    pub name: String,
    pub tags: Vec<WorkshopTag>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkshopBrowsePage {
    pub items: Vec<WorkshopBrowseItem>,
    pub page: u32,
    pub total_pages: u32,
    pub total_items: u64,
    pub tag_groups: Vec<WorkshopTagGroup>,
}

fn browse_url(query: &WorkshopBrowseQuery) -> Result<url::Url> {
    ensure!(
        (1..=1000).contains(&query.page),
        "Workshop page must be between 1 and 1000"
    );
    ensure!(
        [7, 30, 90, 365, -1].contains(&query.days),
        "Invalid trending period"
    );
    ensure!(
        query.search.chars().count() <= 200 && !query.search.chars().any(char::is_control),
        "Search is too long or contains control characters"
    );
    ensure!(
        query.tags.len() <= 16
            && query.tags.iter().all(|tag| !tag.is_empty()
                && tag.chars().count() <= 80
                && !tag.chars().any(char::is_control)),
        "Invalid Workshop filters"
    );
    let mut url = url::Url::parse("https://steamcommunity.com/workshop/browse/")?;
    let sort = match query.sort {
        WorkshopSort::Trending => "trend",
        WorkshopSort::MostSubscribed => "totaluniquesubscribers",
        WorkshopSort::Newest => "mostrecent",
        WorkshopSort::TopRated => "toprated",
    };
    {
        let mut params = url.query_pairs_mut();
        params
            .append_pair("appid", &WALLPAPER_ENGINE_APP_ID.to_string())
            .append_pair("section", "readytouseitems")
            .append_pair("l", "english")
            .append_pair("browsesort", sort)
            .append_pair("p", &query.page.to_string())
            .append_pair("days", &query.days.to_string())
            .append_pair("searchtext", query.search.trim())
            .append_pair("requiredtags[]", "Wallpaper");
        for tag in &query.tags {
            if tag != "Wallpaper" {
                params.append_pair("requiredtags[]", tag);
            }
        }
    }
    Ok(url)
}

/// A bounded, timed public request. Steam may alter this undocumented page format;
/// fail visibly if that happens rather than returning invented or partial results.
pub async fn browse_workshop(
    client: &reqwest::Client,
    query: &WorkshopBrowseQuery,
) -> Result<WorkshopBrowsePage> {
    let url = browse_url(query)?;
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(25))
        .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .send()
        .await
        .context("Cannot reach Steam Workshop")?
        .error_for_status()?;
    const MAX_BYTES: usize = 4 * 1024 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_BYTES,
            "Steam Workshop response is too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    parse_browse_page(std::str::from_utf8(&bytes).context("Invalid Steam page encoding")?)
}

/// Lenient u64 coercion for Steam's loosely-typed numeric fields: unsigned ints,
/// integer-valued floats (JSON `431960.0`), and strings (trimmed; plain integers,
/// then integer-valued floats like `"431960.0"`). Anything else is 0.
fn number(value: &Value) -> u64 {
    fn float_int(f: f64) -> Option<u64> {
        // Strict < 2^64 (see required_u64): u64::MAX as f64 rounds up to 2^64.
        (f >= 0.0 && f.fract() == 0.0 && f < 18446744073709551616.0).then_some(f as u64)
    }
    if let Some(n) = value.as_u64() {
        return n;
    }
    if let Some(f) = value.as_f64().and_then(float_int) {
        return f;
    }
    if let Some(s) = value.as_str() {
        let t = s.trim();
        if let Ok(n) = t.parse::<u64>() {
            return n;
        }
        if let Some(f) = t.parse::<f64>().ok().and_then(float_int) {
            return f;
        }
    }
    0
}

/// Canonical decimal integer string for a non-negative integer given as plain
/// digits (`"0123"`) or a float spelling (`"123.0"`, `"1.23e3"`), computed with
/// exact decimal string arithmetic — NEVER via `f64`, which rounds 17-digit
/// Steam IDs (> 2^53) to a different integer. `None` when the value is not a
/// non-negative integer (signs, fractions with a non-zero tail, huge exponents).
fn canonical_uint_string(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.bytes().all(|b| b.is_ascii_digit()) {
        let stripped = t.trim_start_matches('0');
        return Some(if stripped.is_empty() {
            "0".to_string()
        } else {
            stripped.to_string()
        });
    }
    // Float spelling: mantissa ["." frac] [("e"|"E") [sign] exp].
    let (mantissa, exp) = match t.find(['e', 'E']) {
        Some(pos) => {
            let exp: i64 = t[pos + 1..].parse().ok()?;
            if !(-1000..=1000).contains(&exp) {
                return None;
            }
            (&t[..pos], exp)
        }
        None => (t, 0),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut digits = format!("{int_part}{frac_part}");
    digits = digits.trim_start_matches('0').to_string();
    if digits.is_empty() {
        return Some("0".to_string());
    }
    let scale = exp - frac_part.len() as i64;
    let result = if scale >= 0 {
        let mut out = digits;
        out.push_str(&"0".repeat(scale as usize));
        out
    } else {
        let drop = (-scale) as usize;
        if digits.len() <= drop || !digits[digits.len() - drop..].bytes().all(|b| b == b'0') {
            return None;
        }
        digits[..digits.len() - drop].to_string()
    };
    // Refuse absurd magnitudes (the f64 fallback in callers keeps small spellings).
    (result.len() <= 64)
        .then_some(result)
        .filter(|r| !r.is_empty())
}

/// Exact-decimal identity spelling of a JSON value for appid /
/// publishedfileid checks: a bare unsigned-integer number, or a STRING
/// spelling canonicalized by [`canonical_uint_string`] exactly
/// (`"431960.0"`, `"4.3196e5"`). No `f64` fallback anywhere: a
/// near-integer string spelling that `f64` would round onto the id
/// (`431960.0000000001` parses to exactly `431960.0`) is rejected,
/// and a float-typed bare number is rejected fail-closed (mirroring
/// `metadata::u64_field`: serde already rounded its original token
/// to `f64`, so its post-rounding spelling cannot be trusted as the
/// exact identity the sender wrote).
fn exact_uint_string(value: &Value) -> Option<String> {
    if let Some(n) = value.as_u64() {
        return Some(n.to_string());
    }
    value.as_str().and_then(canonical_uint_string)
}

/// Whether `value` is exactly the Wallpaper Engine appid, judged by
/// [`exact_uint_string`] (never by the lenient `f64` coercion in
/// `number`, which other non-identity fields still use).
fn exact_appid_matches(value: &Value) -> bool {
    exact_uint_string(value).is_some_and(|s| {
        s.parse::<u64>()
            .is_ok_and(|n| n == u64::from(WALLPAPER_ENGINE_APP_ID))
    })
}

/// Author-map key for a steamid/creator field: Steam sends these as strings in
/// some payloads and bare numbers in others; both must meet at one key.
fn author_key(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        let t = s.trim();
        // Numeric-canonicalize string keys so "0123" and "123.0" meet the bare
        // number 123 at one key (a steamid sent either way must match). The
        // canonicalization is exact string arithmetic: going through `f64` would
        // ROUND 17-digit steamids (> 2^53) to a neighboring integer.
        if let Some(c) = canonical_uint_string(t) {
            return c;
        }
        if let Ok(f) = t.parse::<f64>() {
            if f.is_finite() && f.fract() == 0.0 && f >= 0.0 && f < 18446744073709551616.0 {
                return (f as u64).to_string();
            }
        }
        return t.to_string();
    }
    if let Some(n) = value.as_u64() {
        return n.to_string();
    }
    if let Some(n) = value.as_i64() {
        return n.to_string();
    }
    match value.as_f64() {
        Some(f) if f.is_finite() && f.fract() == 0.0 && f >= 0.0 && f < 18446744073709551616.0 => {
            (f as u64).to_string()
        }
        _ => String::new(),
    }
}

/// Strict u64 for fields whose absence must fail visibly instead of defaulting to 0:
/// accepts unsigned ints, integer strings, and integer-valued floats.
fn required_u64(value: &Value, field: &str) -> Result<u64> {
    if let Some(n) = value.as_u64() {
        return Ok(n);
    }
    if let Some(s) = value.as_str() {
        let t = s.trim();
        if let Ok(n) = t.parse::<u64>() {
            return Ok(n);
        }
        // Integer-float strings ("2.0") count, like the lenient `number` coercion.
        if let Ok(f) = t.parse::<f64>() {
            if f >= 0.0 && f.fract() == 0.0 && f < 18446744073709551616.0 {
                return Ok(f as u64);
            }
        }
    }
    if let Some(f) = value.as_f64() {
        // Strict < 2^64: `u64::MAX as f64` rounds UP to exactly 2^64, which would
        // saturate-cast to u64::MAX and admit an out-of-range value.
        if f >= 0.0 && f.fract() == 0.0 && f < 18446744073709551616.0 {
            return Ok(f as u64);
        }
    }
    bail!("Steam returned an invalid {field}")
}

fn string(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// Truthy flags as Steam encodes them across endpoints: `true`, `1`/`1.0`, `"true"`, `"1"`.
fn is_truthy_flag(value: &Value) -> bool {
    match value {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => {
            let t = s.trim().to_ascii_lowercase();
            t == "true" || t.parse::<f64>().is_ok_and(|f| f.is_finite() && f != 0.0)
        }
        _ => false,
    }
}

fn decoded(value: &Value) -> Result<Value> {
    match value.as_str() {
        Some(raw) => Ok(serde_json::from_str(raw)?),
        None => Ok(value.clone()),
    }
}

fn thumbnail(value: &Value) -> String {
    trusted_image_url(value.as_str().unwrap_or_default())
}

/// Returns `raw` when it is an https Steam CDN image URL without credentials, else `""`.
pub(crate) fn trusted_image_url(raw: &str) -> String {
    let Ok(url) = url::Url::parse(raw) else {
        return String::new();
    };
    let host = url.host_str().unwrap_or_default();
    let trusted = ["steamusercontent.com", "steamstatic.com", "akamaihd.net"]
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")));
    if url.scheme() == "https" && trusted && url.username().is_empty() && url.password().is_none() {
        raw.to_owned()
    } else {
        String::new()
    }
}

/// HTML tag attribute state machine over lowercased bytes. Tracks whether the
/// scanner is between attributes, reading an attribute NAME, expecting a value
/// (after `=`), in an unquoted value, or in a quoted value — the distinctions the
/// marker search needs: `id=` inside a quoted value is data, `=` inside an
/// unquoted value is data (it does not re-arm value expectation), a quote only
/// opens a value in expecting-value state, and `>` ends the tag from every
/// non-quoted state (including expecting-value). Attribute names are collected
/// only in name state (boundaries: whitespace, `/`, post-quoted-value, `=`), and
/// completed `id` names are counted so a duplicate-id decoy is detectable.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TagAttrState {
    BetweenAttrs,
    AttrName,
    /// After-attribute-name: whitespace followed a completed name, but the
    /// pending name is RETAINED — a following `=` (after optional ws) still
    /// assigns the value to that name (`id = "…"`), while any other byte
    /// starts the next attribute.
    AfterAttrName,
    ExpectingValue,
    UnquotedValue,
    QuotedValue(u8),
}

#[derive(Default)]
struct TagAttrScanner {
    state: TagAttrState,
    attr_name: String,
    /// Attribute whose value is currently being read.
    value_attr: String,
    /// The current value began with a literal `=` (a doubled `=` after
    /// the attribute name, e.g. `id==valve-ssr-data`): per HTML's
    /// before-attribute-value state the first `=` assigns and the
    /// second `=` is the first character of an UNQUOTED value, so the
    /// value is `=valve-ssr-data`, never the marker. A following quote
    /// is ordinary unquoted-value text, not an opening quote.
    value_starts_with_eq: bool,
    /// Completed `id` attribute names seen in this tag.
    id_count: usize,
}

impl Default for TagAttrState {
    fn default() -> Self {
        TagAttrState::BetweenAttrs
    }
}

impl TagAttrScanner {
    fn complete_attr_name(&mut self) {
        if self.attr_name == "id" {
            self.id_count += 1;
        }
    }

    /// Feeds one lowercased byte; returns `true` when the byte is the tag-ending
    /// `>` (outside any quoted value).
    fn feed(&mut self, b: u8) -> bool {
        match self.state {
            TagAttrState::QuotedValue(q) => {
                if b == q {
                    self.state = TagAttrState::BetweenAttrs;
                    self.attr_name.clear();
                }
                false
            }
            TagAttrState::ExpectingValue => {
                if b.is_ascii_whitespace() {
                    // stay expecting
                } else if b == b'\'' || b == b'"' {
                    self.value_starts_with_eq = false;
                    self.state = TagAttrState::QuotedValue(b);
                    return false;
                } else if b == b'>' {
                    return true;
                } else {
                    // A second `=` here is the first character of the
                    // unquoted value (the assigning `=` was consumed
                    // when this state was entered), not another
                    // assignment: record it so the marker verdict can
                    // never collapse `id==valve-ssr-data` to the marker.
                    self.value_starts_with_eq = b == b'=';
                    self.state = TagAttrState::UnquotedValue;
                }
                false
            }
            TagAttrState::UnquotedValue => {
                if b == b'>' {
                    return true;
                }
                if b.is_ascii_whitespace() {
                    self.state = TagAttrState::BetweenAttrs;
                    self.attr_name.clear();
                }
                false
            }
            TagAttrState::AfterAttrName => match b {
                b'>' => true,
                b'=' => {
                    // `name = value`: the pending name (retained across the
                    // whitespace) owns the value about to be read.
                    self.complete_attr_name();
                    self.value_attr = self.attr_name.clone();
                    self.value_starts_with_eq = false;
                    self.state = TagAttrState::ExpectingValue;
                    false
                }
                b if b.is_ascii_whitespace() => false,
                b'/' => {
                    self.complete_attr_name();
                    self.attr_name.clear();
                    self.state = TagAttrState::BetweenAttrs;
                    false
                }
                _ => {
                    // A new attribute begins: the pending (valueless) name
                    // completes first.
                    self.complete_attr_name();
                    self.attr_name.clear();
                    self.state = TagAttrState::AttrName;
                    self.attr_name.push(b as char);
                    false
                }
            },
            TagAttrState::BetweenAttrs | TagAttrState::AttrName => {
                let in_name = self.state == TagAttrState::AttrName;
                match b {
                    b'>' => true,
                    b'=' if in_name => {
                        self.complete_attr_name();
                        self.value_attr = self.attr_name.clone();
                        self.value_starts_with_eq = false;
                        self.state = TagAttrState::ExpectingValue;
                        false
                    }
                    b'=' => {
                        // Between attributes a stray `=` starts an attribute whose
                        // name begins with `=` (HTML before-attribute-name state);
                        // it must not arm value expectation for a following quote.
                        self.state = TagAttrState::AttrName;
                        self.attr_name.push('=');
                        false
                    }
                    b if b.is_ascii_whitespace() => {
                        if in_name {
                            // Whitespace after a name does NOT finish the
                            // attribute: HTML's after-attribute-name state
                            // keeps the pending name for a possible `=`.
                            self.state = TagAttrState::AfterAttrName;
                        }
                        false
                    }
                    b'/' => {
                        if in_name {
                            self.complete_attr_name();
                        }
                        self.state = TagAttrState::BetweenAttrs;
                        self.attr_name.clear();
                        false
                    }
                    _ => {
                        self.state = TagAttrState::AttrName;
                        self.attr_name.push(b as char);
                        false
                    }
                }
            }
        }
    }
}

/// Whether an end/start tag with the given lowercase `prefix` (e.g. `</script`
/// or `<script`) starts at `i`, with a delimiter (whitespace, `/`, `>`) right
/// after the name — `</scriptx>` is text, not a tag.
fn html_tag_at(lower: &[u8], i: usize, prefix: &[u8]) -> bool {
    lower[i..].starts_with(prefix)
        && matches!(
            lower.get(i + prefix.len()),
            Some(&b) if b.is_ascii_whitespace() || b == b'/' || b == b'>'
        )
}

/// Order-statistic index over STABLE slot ids (Fenwick tree over the
/// alive flags): each pushed entry takes the next slot id, which never
/// changes for the entry's lifetime. `rank(slot)` is the entry's
/// current stack index (number of alive slots below it);
/// `slot_at_rank(rank)` inverts it. Middle removals (the in-body
/// `</form>` rule) therefore cost O(log n) in every index instead of
/// shifting/decrementing the recorded positions of EVERY entry above
/// the removal in EVERY per-name list — with many distinct names and
/// repeated form removals that scan was quadratic. The tree capacity
/// is a power of two, doubled (with a linear rebuild) as slots are
/// allocated, so growth is amortized O(1) per push.
#[derive(Default)]
struct SlotOrder {
    alive: Vec<bool>,
    tree: Vec<usize>,
    cap: usize,
    total: usize,
}

impl SlotOrder {
    fn ensure(&mut self, slot: usize) {
        if slot >= self.alive.len() {
            self.alive.resize(slot + 1, false);
        }
        if slot >= self.cap {
            let mut new_cap = if self.cap == 0 { 16 } else { self.cap };
            while new_cap <= slot {
                new_cap *= 2;
            }
            self.cap = new_cap;
            self.tree = vec![0; new_cap + 2];
            for (i, &a) in self.alive.iter().enumerate() {
                if a {
                    self.tree[i + 1] = 1;
                }
            }
            for i in 1..=new_cap {
                let j = i + (i & i.wrapping_neg());
                if j <= new_cap {
                    let v = self.tree[i];
                    self.tree[j] += v;
                }
            }
        }
    }

    fn set(&mut self, slot: usize, alive: bool) {
        self.ensure(slot);
        if self.alive[slot] == alive {
            return;
        }
        self.alive[slot] = alive;
        if alive {
            self.total += 1;
        } else {
            self.total -= 1;
        }
        let mut i = slot + 1;
        while i <= self.cap {
            if alive {
                self.tree[i] += 1;
            } else {
                self.tree[i] -= 1;
            }
            i += i & i.wrapping_neg();
        }
    }

    /// Number of alive slots with id < `slot` (the current stack index
    /// of the entry holding `slot`, when it is alive).
    fn rank(&self, slot: usize) -> usize {
        if slot == 0 {
            return 0;
        }
        let mut i = slot.min(self.cap);
        let mut sum = 0usize;
        while i > 0 {
            sum += self.tree[i];
            i -= i & i.wrapping_neg();
        }
        // Slots beyond the tree capacity cannot exist (allocation
        // grows `cap` past every issued slot), but keep the answer
        // total-ordered if asked anyway.
        if slot > self.cap {
            sum = self.total;
        }
        sum
    }

    /// Slot id of the alive entry currently at `rank`, if any.
    fn slot_at_rank(&self, rank: usize) -> Option<usize> {
        if rank >= self.total {
            return None;
        }
        // Fenwick find_kth (1-based target `rank + 1`): `cap` is a
        // power of two, so binary lifting over the tree works.
        let mut idx = 0usize;
        let mut kth = rank + 1;
        let mut bit = self.cap;
        while bit > 0 {
            let next = idx + bit;
            if next <= self.cap && self.tree[next] < kth {
                idx = next;
                kth -= self.tree[next];
            }
            bit >>= 1;
        }
        // Fenwick position `idx + 1` holds the target; its 0-based
        // slot id is `idx`.
        Some(idx)
    }

    fn len(&self) -> usize {
        self.total
    }
}

/// HTML elements open inside foreign content, with their foreign-root
/// depths, plus the incremental indexes the marker scanner consults per
/// tag: per-depth tag counts (segment membership tests), per-depth entry
/// totals (below-HTML tests), and segment starts.
///
/// Before this, every tag re-derived its segment by rescanning the whole
/// HTML-in-foreign stack (`foreign_html_segment_start` walking back over
/// the segment, `any` scans for a depth/select/form/p entry): 800k
/// nested `<div>`s inside `<svg><foreignObject>` made the scan quadratic
/// (~1e12 operations on a 4 MiB page, hanging well past the fetch
/// timeout). All mutations now go through `push`/`pop`/`truncate`, which
/// keep the indexes in sync in amortized O(1) per entry: a truncated
/// entry is un-counted exactly once, when it leaves. Segment starts use
/// binary search over the depths (nondecreasing as long as every push
/// appends a depth >= the previous top — tracked by `depths_sorted`,
/// with the original backward suffix scan as the fallback if a push ever
/// breaks the ordering).
/// HTML elements that stop an in-body "has element in scope" search
/// (default scope list, HTML part), duplicated here for the stack's
/// incremental scope-stop index (the marker scanner's copy drives the
/// pop-through verdicts).
const FOREIGN_HTML_SCOPE_STOP_TAGS: [&str; 9] = [
    "applet", "caption", "html", "table", "td", "th", "marquee", "object", "template",
];

// HTML "special" category elements (subset sufficient for the
// current-node test above): an end tag for one of these inside
// foreign content makes it the current node. Retained as the
// reference subset behind the broader HTML-inserted tracking
// above (integration points + breakouts now cover specials and
// non-specials alike).
#[allow(dead_code)]
const SPECIAL_HTML_TAGS: [&str; 83] = [
    "address",
    "applet",
    "area",
    "article",
    "aside",
    "base",
    "basefont",
    "bgsound",
    "blockquote",
    "body",
    "br",
    "button",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "details",
    "dir",
    "div",
    "dl",
    "dt",
    "embed",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hgroup",
    "hr",
    "html",
    "iframe",
    "img",
    "input",
    "keygen",
    "li",
    "link",
    "listing",
    "main",
    "marquee",
    "menu",
    "meta",
    "nav",
    "noembed",
    "noframes",
    "noscript",
    "object",
    "ol",
    "p",
    "param",
    "plaintext",
    "pre",
    "script",
    "search",
    "section",
    "select",
    "source",
    "style",
    "summary",
    "table",
    "tbody",
    "td",
    "template",
    "textarea",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "track",
    "ul",
    "wbr",
    "xmp",
];

#[derive(Default)]
struct ForeignHtmlStack {
    open: Vec<String>,
    depths: Vec<usize>,
    /// Per-name index of STABLE SLOT ids (see `SlotOrder`; parallel
    /// semantics to `NameIndex`): the nearest entry below a
    /// foreign-root depth is answered from this list instead of
    /// rescanning `open` per failed in-body end tag (round-24:
    /// repeated failed pop-throughs over a deep stack were quadratic),
    /// and a middle removal (`</form>`) touches only the removed
    /// entry's own name list — every other list keeps its slot ids,
    /// whose ranks the Fenwick re-derives in O(log n).
    slot_lists: HashMap<String, Vec<usize>>,
    /// Slot ids of scope-stop entries (subset of `open`, ascending): a
    /// scope-stop-above-a-target query is a binary search, not a scan.
    scope_stop_slots: Vec<usize>,
    /// Slot ids of `button` entries: the extra stop for button scope
    /// (default scope list + `button`, used when closing a `p`/`button`).
    button_scope_slots: Vec<usize>,
    /// Slot ids of `ol`/`ul` entries: the extra stops for list-item scope
    /// (default scope list + `ol`/`ul`, used when closing an `li`).
    list_scope_slots: Vec<usize>,
    /// Slot ids of `html`/`table`/`template` entries: table scope (used
    /// when closing a `table`; `td`/`th` and the other default stops do
    /// NOT bound a table-scope search).
    table_scope_slots: Vec<usize>,
    /// Stable-slot order index: slot id <-> current stack index.
    order: SlotOrder,
    next_slot: usize,
    /// Per-entry push stamps (parallel to `open`): every push gets a fresh
    /// stamp, so an entry rebuilt at the same index after a truncate/pop
    /// carries a different stamp. The segment-special cache validates its
    /// blocker by stamp in O(1) — pushes/pops ABOVE the blocker (which
    /// cannot change the verdict) leave the stamp untouched, while any
    /// removal/rebuild of the blocker slot invalidates the entry.
    stamps: Vec<u64>,
    /// `foreign_elem_stack.len()` when each entry was pushed (parallel to
    /// `open`): the foreign elements inserted AFTER an HTML ancestor are
    /// exactly the tail above this length, which is what an in-body
    /// pop-through-ancestor must remove (and what its scope check walks).
    elem_lens: Vec<usize>,
    /// Global ancestry sequence numbers (parallel to `open`), shared
    /// with the ordinary HTML ancestor stack's parallel seq vec: seqs
    /// increase strictly by stack index within each stack, and compare
    /// ACROSS stacks in true open-element ancestry order (breakout
    /// splits ancestry across the two stacks). Pop-through scope
    /// checks compare seqs, never stack-local positions.
    seqs: Vec<u64>,
    /// Live counts by `elem_len` (ordered): the maximum answers "any
    /// HTML element inserted after foreign element at pos?" in O(log n)
    /// instead of rescanning every entry per generic end tag.
    elem_len_counts: std::collections::BTreeMap<usize, usize>,
    next_stamp: u64,
    counts: HashMap<usize, HashMap<String, usize>>,
    /// Live totals per foreign-root depth, keyed in order so the
    /// deepest live depth (the `has_depth_gt` gate on an svg/math
    /// close) is O(log n), never a scan of the distinct depths.
    depth_totals: std::collections::BTreeMap<usize, usize>,
    depths_sorted: bool,
    /// The segment's TOPMOST SPECIAL element (the any-other end-tag
    /// blocker), cached PER SEGMENT DEPTH and SPECIAL-total
    /// (key `(depth, special_total)`, several totals per depth cached
    /// side by side so alternating totals cannot evict each other) —
    /// the blocker position is
    /// independent of the end-tag name (the any-other walk stops at
    /// the first SPECIAL above its match whatever the tag), so every
    /// distinct tag at a depth reuses this one entry instead of
    /// rescanning the segment per tag (M distinct tags × N segment
    /// entries was quadratic). Valued by the blocker's STABLE SLOT id
    /// (see `SlotOrder`) plus its (stamp, name) — or `None` when the
    /// segment has no SPECIAL element — plus the segment's total
    /// SPECIAL count at cache time. Keying by slot (never by stack
    /// index) makes a middle removal (`</form>`) an O(1) non-event for
    /// every cached entry except one whose blocker slot IS the removed
    /// entry: a removed entry below/above the blocker only shifts
    /// ranks, which the Fenwick re-derives from the unchanged slot at
    /// lookup, so `remove_entry` never rebuilds or re-keys this map.
    /// A hit requires the slot to still be alive holding the same
    /// entry (stamp + name + depth), the SPECIAL total to be
    /// unchanged, and the slot to still be the segment's topmost
    /// SPECIAL (checked against the per-name slot lists) — so trivial
    /// push/pop pairs ABOVE the blocker (e.g. interleaved `<i></i>`
    /// between repeats — which cannot unblock the verdict) do NOT
    /// invalidate it, while popping/rebuilding the blocker changes
    /// its stamp/aliveness and pushing a new SPECIAL above it fails
    /// the topmost check.
    segment_special_top: HashMap<(usize, usize), (Option<(usize, u64, String)>, usize)>,
}

impl ForeignHtmlStack {
    fn push_entry(&mut self, name: String, depth: usize, elem_len: usize, seq: u64) {
        // No segment_special_top clear: a push appends ABOVE every cached
        // blocker, which cannot unblock a verdict (a push of a SPECIAL
        // element itself is caught by the cached segment SPECIAL total
        // at lookup).
        self.next_stamp = self.next_stamp.wrapping_add(1);
        if self.next_stamp == 0 {
            self.next_stamp = 1;
        }
        let stamp = self.next_stamp;
        if self.depths.last().is_some_and(|&d| d > depth) {
            self.depths_sorted = false;
        }
        if self.open.is_empty() {
            self.depths_sorted = true;
        }
        *self.depth_totals.entry(depth).or_insert(0) += 1;
        let per_tag = self.counts.entry(depth).or_default();
        match per_tag.get_mut(&name) {
            Some(count) => *count += 1,
            None => {
                per_tag.insert(name.clone(), 1);
            }
        }
        *self.elem_len_counts.entry(elem_len).or_insert(0) += 1;
        let slot = self.next_slot;
        self.next_slot += 1;
        self.order.set(slot, true);
        if FOREIGN_HTML_SCOPE_STOP_TAGS.contains(&name.as_str()) {
            self.scope_stop_slots.push(slot);
        }
        if name == "button" {
            self.button_scope_slots.push(slot);
        }
        if name == "ol" || name == "ul" {
            self.list_scope_slots.push(slot);
        }
        if matches!(name.as_str(), "html" | "table" | "template") {
            self.table_scope_slots.push(slot);
        }
        self.slot_lists.entry(name.clone()).or_default().push(slot);
        self.open.push(name);
        self.depths.push(depth);
        self.stamps.push(stamp);
        self.elem_lens.push(elem_len);
        self.seqs.push(seq);
    }

    fn uncount_elem_len(counts: &mut std::collections::BTreeMap<usize, usize>, elem_len: usize) {
        if let Some(count) = counts.get_mut(&elem_len) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&elem_len);
            }
        }
    }

    fn uncount_in(
        counts: &mut HashMap<usize, HashMap<String, usize>>,
        depth_totals: &mut std::collections::BTreeMap<usize, usize>,
        name: &str,
        depth: usize,
    ) {
        if let Some(total) = depth_totals.get_mut(&depth) {
            *total -= 1;
            if *total == 0 {
                depth_totals.remove(&depth);
            }
        }
        if let Some(per_tag) = counts.get_mut(&depth) {
            if let Some(count) = per_tag.get_mut(name) {
                *count -= 1;
                if *count == 0 {
                    per_tag.remove(name);
                }
            }
            if per_tag.is_empty() {
                counts.remove(&depth);
            }
        }
    }

    fn pop_entry(&mut self) -> Option<String> {
        // No segment_special_top clear: popping ABOVE a cached blocker
        // cannot change its verdict; popping the blocker itself (or
        // rebuilding its slot) is caught by the stamp check at lookup.
        let removed_idx = self.open.len().checked_sub(1)?;
        let removed_slot = self.order.slot_at_rank(removed_idx);
        let name = self.open.pop()?;
        let depth = self.depths.pop().expect("depths parallel to open");
        self.stamps.pop();
        let elem_len = self.elem_lens.pop().expect("elem_lens parallel to open");
        self.seqs.pop();
        Self::uncount_elem_len(&mut self.elem_len_counts, elem_len);
        if FOREIGN_HTML_SCOPE_STOP_TAGS.contains(&name.as_str()) {
            self.scope_stop_slots.pop();
        }
        if name == "button" && self.button_scope_slots.last() == removed_slot.as_ref() {
            self.button_scope_slots.pop();
        }
        if (name == "ol" || name == "ul") && self.list_scope_slots.last() == removed_slot.as_ref() {
            self.list_scope_slots.pop();
        }
        if matches!(name.as_str(), "html" | "table" | "template")
            && self.table_scope_slots.last() == removed_slot.as_ref()
        {
            self.table_scope_slots.pop();
        }
        if let Some(list) = self.slot_lists.get_mut(&name) {
            list.pop();
            if list.is_empty() {
                self.slot_lists.remove(&name);
            }
        }
        if let Some(slot) = removed_slot {
            self.order.set(slot, false);
        }
        Self::uncount_in(&mut self.counts, &mut self.depth_totals, &name, depth);
        Some(name)
    }

    fn truncate(&mut self, new_len: usize) {
        if new_len >= self.open.len() {
            return;
        }
        // As in pop_entry: cached blockers below `new_len` are untouched
        // (their stamps survive); removed/rebuilt slots fail the stamp
        // check at lookup.
        // Disjoint field borrows: `open`/`depths` read while the indexes
        // are mutated, one removed entry at a time.
        for idx in new_len..self.open.len() {
            let depth = self.depths[idx];
            Self::uncount_in(
                &mut self.counts,
                &mut self.depth_totals,
                &self.open[idx],
                depth,
            );
            let elem_len = self.elem_lens[idx];
            Self::uncount_elem_len(&mut self.elem_len_counts, elem_len);
        }
        // Slot ids of the removed suffix (physical order), captured
        // before any index mutation.
        let removed_slots: Vec<usize> = (new_len..self.open.len())
            .filter_map(|idx| self.order.slot_at_rank(idx))
            .collect();
        // Drop the removed slots from the per-name lists (each name's
        // removals are its list tail, top-down) and the scope-slot
        // indexes (a prefix keep below the first removed slot).
        for idx in (new_len..self.open.len()).rev() {
            let name = self.open[idx].clone();
            if let Some(list) = self.slot_lists.get_mut(&name) {
                list.pop();
                if list.is_empty() {
                    self.slot_lists.remove(&name);
                }
            }
        }
        if let Some(&first_removed) = removed_slots.first() {
            for slots in [
                &mut self.scope_stop_slots,
                &mut self.button_scope_slots,
                &mut self.list_scope_slots,
                &mut self.table_scope_slots,
            ] {
                let keep = slots.partition_point(|&s| s < first_removed);
                slots.truncate(keep);
            }
        }
        for slot in removed_slots {
            self.order.set(slot, false);
        }
        self.open.truncate(new_len);
        self.depths.truncate(new_len);
        self.stamps.truncate(new_len);
        self.elem_lens.truncate(new_len);
        self.seqs.truncate(new_len);
    }

    /// Remove exactly the entry at `idx`, leaving every entry above it
    /// in place (the in-body `</form>` rule removes the form node from
    /// the stack of open elements without popping its children).
    /// Entries above keep their stamps/seqs/depths and their STABLE
    /// SLOT ids: only the removed entry's own per-name list and the
    /// scope lists that held it lose the slot, and the Fenwick order
    /// re-ranks every survivor in O(log n) — no other name's list is
    /// scanned or shifted (the old decrement-every-list pass was
    /// quadratic over repeated form removals under many distinct
    /// names).
    fn remove_entry(&mut self, idx: usize) {
        if idx >= self.open.len() {
            return;
        }
        let name = self.open[idx].clone();
        let depth = self.depths[idx];
        let elem_len = self.elem_lens[idx];
        Self::uncount_in(&mut self.counts, &mut self.depth_totals, &name, depth);
        Self::uncount_elem_len(&mut self.elem_len_counts, elem_len);
        if let Some(slot) = self.order.slot_at_rank(idx) {
            let mut name_list_empty = false;
            if let Some(list) = self.slot_lists.get_mut(&name) {
                let at = list.partition_point(|&s| s < slot);
                if list.get(at) == Some(&slot) {
                    list.remove(at);
                }
                name_list_empty = list.is_empty();
            }
            if name_list_empty {
                self.slot_lists.remove(&name);
            }
            for list in [
                &mut self.scope_stop_slots,
                &mut self.button_scope_slots,
                &mut self.list_scope_slots,
                &mut self.table_scope_slots,
            ] {
                let at = list.partition_point(|&s| s < slot);
                if list.get(at) == Some(&slot) {
                    list.remove(at);
                }
            }
            self.order.set(slot, false);
        }
        self.open.remove(idx);
        self.depths.remove(idx);
        self.stamps.remove(idx);
        self.elem_lens.remove(idx);
        self.seqs.remove(idx);
        // No segment-special cache update here: entries are keyed by
        // the blocker's STABLE SLOT id, and a removal changes only
        // ranks (re-derived from slots by the Fenwick at lookup), never
        // slot identities. The one entry whose blocker slot IS the
        // removed slot fails its aliveness/stamp check at the next
        // lookup and recomputes; every other entry — including `None`
        // entries, whose total key is re-derived from the live segment
        // counts — stays valid untouched. (The previous index-keyed
        // cache rebuilt/re-keyed the WHOLE map on every removal:
        // O(cache) per `</form>`, quadratic over repeated form cycles
        // under a deep segment.)
    }

    /// Start index of the contiguous suffix segment at `depth` (the
    /// original `foreign_html_segment_start` semantics): `open.len()`
    /// when the top entry is not at `depth` (empty segment).
    fn segment_start(&self, depth: usize) -> usize {
        if self.depths.last() != Some(&depth) {
            return self.open.len();
        }
        if self.depths_sorted {
            self.depths.partition_point(|&d| d < depth)
        } else {
            let mut start = self.depths.len();
            while start > 0 && self.depths[start - 1] == depth {
                start -= 1;
            }
            start
        }
    }

    /// Whether the segment at `depth` contains `tag` (O(1)).
    fn seg_has(&self, depth: usize, tag: &str) -> bool {
        self.counts
            .get(&depth)
            .is_some_and(|per_tag| per_tag.contains_key(tag))
    }

    /// Count of `tag` in the segment at `depth` (O(1)).
    fn seg_count(&self, depth: usize, tag: &str) -> usize {
        self.counts
            .get(&depth)
            .and_then(|per_tag| per_tag.get(tag))
            .copied()
            .unwrap_or(0)
    }

    /// Index of the segment at `depth`'s topmost SPECIAL element (the
    /// any-other end-tag blocker), or `None` when the segment holds no
    /// SPECIAL element. Cached PER DEPTH by stable slot (see
    /// `segment_special_top`): the per-name slot-list resolution runs
    /// once per depth/SPECIAL-total, then every distinct end-tag name
    /// at that depth reuses the position — the blocker is the first
    /// SPECIAL met scanning down from the segment top, independent of
    /// the tag being closed. A cached entry is exact while the
    /// segment's SPECIAL total is unchanged, the blocker slot still
    /// holds the same entry (stamp + name + depth — a pop/rebuild of
    /// that slot changes the stamp), and the slot is still the
    /// segment's topmost SPECIAL slot;
    /// push/pop of non-SPECIAL entries above the blocker leaves both
    /// untouched and keeps hitting. The memo is keyed by
    /// `(depth, special_total)` — MULTIPLE entries per depth — so the
    /// alternation between two totals (a transient SPECIAL pushed
    /// above the segment between repeats, then popped: `<div></x>`
    /// … `</div>` … `</x>` …) cannot alternately evict a single
    /// per-depth slot and rescan the whole segment on every other
    /// repeat (quadratic): each total keeps its own stamp-validated
    /// entry and hits.
    fn segment_top_special(&mut self, depth: usize, special: &[&str]) -> Option<usize> {
        let start = self.segment_start(depth);
        if start >= self.open.len() {
            return None;
        }
        let special_total: usize = special.iter().map(|name| self.seg_count(depth, name)).sum();
        // The segment's topmost SPECIAL by STABLE SLOT, answered from
        // the per-name slot lists (never a segment walk): for each
        // SPECIAL name its last alive slot is its topmost entry
        // overall, and when that slot's rank reaches into this segment
        // (`rank >= start`) it is also its topmost segment entry — the
        // segment is the contiguous suffix from `start`. The maximum
        // rank over the SPECIAL names is the blocker. This doubles as
        // the cache-validation oracle: a cached slot-keyed blocker is
        // a hit only while it IS this topmost slot, which is exactly
        // what a stale era (a SPECIAL removed below the blocker, then
        // a fresh SPECIAL pushed above it as the total returns to the
        // cached key) would violate.
        let topmost_special_slot = |this: &Self| -> Option<(usize, usize)> {
            let mut best: Option<(usize, usize)> = None; // (rank, slot)
            for name in special {
                if let Some(&slot) = this.slot_lists.get(*name).and_then(|list| list.last()) {
                    let rank = this.order.rank(slot);
                    if rank >= start && best.is_none_or(|(b, _)| rank > b) {
                        best = Some((rank, slot));
                    }
                }
            }
            best.map(|(rank, slot)| (slot, rank))
        };
        if let Some((cached, total)) = self.segment_special_top.get(&(depth, special_total)) {
            if *total == special_total {
                match cached {
                    // A `None` entry is only ever stored under total 0
                    // (the scan that found nothing ran with a zero
                    // SPECIAL count), and this lookup's key carries
                    // that same live total — still no SPECIAL present.
                    None => return None,
                    Some((slot, stamp, name)) => {
                        // Slot-keyed hit: the slot must still be alive
                        // (a middle removal of the blocker itself —
                        // the ONLY removal that invalidates — flips
                        // this), still hold the same entry at its
                        // re-derived rank (stamp + name + depth), and
                        // still be the topmost SPECIAL slot.
                        if self.order.alive.get(*slot).copied() == Some(true) {
                            let idx = self.order.rank(*slot);
                            if idx >= start
                                && self.open.get(idx) == Some(name)
                                && self.depths.get(idx) == Some(&depth)
                                && self.stamps.get(idx) == Some(&stamp)
                                && topmost_special_slot(self).map(|(s, _)| s) == Some(*slot)
                            {
                                return Some(idx);
                            }
                        }
                    }
                }
            }
        }
        // Cache miss/stale: resolve through the per-name slot lists
        // (no segment walk), falling back to the top-down walk only if
        // the index somehow disagrees with a nonzero SPECIAL total.
        let found: Option<(usize, u64, String)> = match topmost_special_slot(self) {
            Some((slot, idx)) => Some((slot, self.stamps[idx], self.open[idx].clone())),
            None if special_total == 0 => None,
            None => {
                let mut found: Option<(usize, u64, String)> = None;
                let mut i = self.open.len();
                while i > start {
                    i -= 1;
                    if special.binary_search(&self.open[i].as_str()).is_ok() {
                        let slot = self
                            .order
                            .slot_at_rank(i)
                            .expect("alive entry at a live rank has a slot");
                        found = Some((slot, self.stamps[i], self.open[i].clone()));
                        break;
                    }
                }
                found
            }
        };
        let result = found.as_ref().map(|(slot, _, _)| self.order.rank(*slot));
        self.segment_special_top
            .insert((depth, special_total), (found, special_total));
        result
    }

    /// Whether any entry named `tag` sits above index `idx`.
    fn has_name_after(&self, idx: usize, tag: &str) -> bool {
        self.slot_lists
            .get(tag)
            .and_then(|list| list.last())
            .is_some_and(|&slot| self.order.rank(slot) > idx)
    }

    /// Whether the topmost entry named `tag` was inserted after `seq`
    /// (its ancestry seq exceeds `seq`).
    fn has_name_seq_gt(&self, tag: &str, seq: u64) -> bool {
        self.slot_lists
            .get(tag)
            .and_then(|list| list.last())
            .is_some_and(|&slot| self.seqs[self.order.rank(slot)] > seq)
    }

    /// Whether `tag` is present in any segment of this stack.
    fn contains_name(&self, tag: &str) -> bool {
        self.slot_lists.contains_key(tag)
    }

    /// Whether the segment at `depth` holds a `tag` match blocked by a
    /// scope stop above it (the segment handler's own scope verdict,
    /// reused by the breakout `</p>` fallback: a blocked segment `p`
    /// must not fall through to closing an ordinary `p` below).
    fn segment_scope_blocked(&self, depth: usize, tag: &str) -> bool {
        self.segment_rposition(depth, tag)
            .is_some_and(|pos| self.scope_stop_above_for(tag, pos))
    }

    /// Whether any entry sits at `depth` (the old zip+`any` below-HTML
    /// test): O(1) via the totals index.
    fn has_depth(&self, depth: usize) -> bool {
        self.depth_totals.contains_key(&depth)
    }

    /// Whether any entry sits at a depth greater than `pos`: the
    /// svg/math close gate. An HTML entry in a DEEPER nested root
    /// (depth > pos + 1) blocks the close exactly like one in the
    /// root's own segment (depth pos + 1) — checking only
    /// `has_depth(pos + 1)` let an outer close truncate through
    /// HTML opened inside an inner root. O(log n) via the ordered
    /// totals index (the maximum live depth decides).
    fn has_depth_gt(&self, pos: usize) -> bool {
        self.depth_totals
            .keys()
            .next_back()
            .is_some_and(|&depth| depth > pos)
    }

    /// Index of the first entry with depth > `pos` (the old linear
    /// `position` scans at foreign-root closes).
    fn first_depth_gt(&self, pos: usize) -> Option<usize> {
        if self.depths_sorted {
            let idx = self.depths.partition_point(|&d| d <= pos);
            (idx < self.depths.len()).then_some(idx)
        } else {
            self.depths.iter().position(|&d| d > pos)
        }
    }

    /// Index of the first entry with ancestry seq > `seq`: the
    /// outermost `</template>` truncation point — only entries opened
    /// INSIDE the template (seq greater than the template element's
    /// own seq) leave with it. Same-depth entries opened BEFORE the
    /// template (`depth == template_root_base`, seq below the
    /// template's) must survive, which a depth-based truncation
    /// wrongly deleted. Seqs increase strictly by index, so this is a
    /// partition point.
    fn first_seq_gt(&self, seq: u64) -> Option<usize> {
        let idx = self.seqs.partition_point(|&s| s <= seq);
        (idx < self.seqs.len()).then_some(idx)
    }

    /// Topmost entry index named `tag` at a depth below `depth`: walks
    /// the per-name position list from the top (entries at the current
    /// depth cannot be present when this is consulted after a missed
    /// segment match, so the first hit is at/below the segment).
    fn rposition_below(&self, tag: &str, depth: usize) -> Option<usize> {
        let list = self.slot_lists.get(tag)?;
        if self.depths_sorted {
            // Depths over this per-name slot list are nondecreasing (a
            // subsequence of the sorted depth vec, ranks increasing
            // with slot), so the topmost entry below `depth` is a
            // partition-point lookup, matching `segment_rposition`:
            // a scope-blocked pop-through performs no mutation, and the old
            // reverse linear scan rescanned the per-name list on every
            // repeat (quadratic over a deep stack).
            let below = list.partition_point(|&slot| self.depths[self.order.rank(slot)] < depth);
            below.checked_sub(1).map(|i| self.order.rank(list[i]))
        } else {
            list.iter()
                .rev()
                .copied()
                .find(|&slot| self.depths[self.order.rank(slot)] < depth)
                .map(|slot| self.order.rank(slot))
        }
    }

    /// Topmost index named `tag` inside the segment at `depth`
    /// (the old `open[start..].iter().rposition(...)` scan domain),
    /// answered from the per-name position index in O(log n): the
    /// first position >= the segment start is the segment's first
    /// entry of that name, so the list tail from there is the
    /// nearest match. A scope-blocked auto-close performs NO
    /// mutation, so rescanning the segment per repeat was O(n^2)
    /// (200k spans/divs above a scope stop) — the index makes each
    /// repeat a binary search instead.
    fn segment_rposition(&self, depth: usize, tag: &str) -> Option<usize> {
        let start = self.segment_start(depth);
        if start >= self.order.len() {
            return None;
        }
        let list = self.slot_lists.get(tag)?;
        let threshold = self.order.slot_at_rank(start)?;
        let from = list.partition_point(|&s| s < threshold);
        list.get(from..)
            .and_then(|rest| rest.last().copied())
            .map(|slot| self.order.rank(slot))
    }

    /// Whether any scope-stop entry sits above index `idx` (the last
    /// scope slot's rank decides).
    fn has_scope_stop_above(&self, idx: usize) -> bool {
        self.scope_stop_slots
            .last()
            .is_some_and(|&slot| self.order.rank(slot) > idx)
    }

    /// Whether any scope-stop entry for `tag`'s scope list sits above
    /// `idx`. Scope lists per the HTML standard: `p`/`button` use button
    /// scope (default + `button`), `li` uses list-item scope (default +
    /// `ol`/`ul`), `table` uses table scope (`html`/`table`/`template`
    /// only), everything else the default scope list.
    fn scope_stop_above_for(&self, tag: &str, idx: usize) -> bool {
        let above = |slots: &[usize]| {
            slots
                .last()
                .is_some_and(|&slot| self.order.rank(slot) > idx)
        };
        match tag {
            "p" | "button" => self.has_scope_stop_above(idx) || above(&self.button_scope_slots),
            "li" => self.has_scope_stop_above(idx) || above(&self.list_scope_slots),
            // Table scope also bounds `td`/`th`/`tr`/section searches
            // (the in-cell/in-row/in-table-body end-tag rules):
            // `html`/`table`/`template` only.
            "table" | "td" | "th" | "tr" | "tbody" | "thead" | "tfoot" => {
                above(&self.table_scope_slots)
            }
            _ => self.has_scope_stop_above(idx),
        }
    }

    /// Tag-scoped variant of [`Self::has_scope_stop_seq_gt`].
    fn has_scope_stop_seq_gt_for(&self, tag: &str, seq: u64) -> bool {
        let seq_gt = |slots: &[usize]| {
            slots
                .last()
                .is_some_and(|&slot| self.seqs[self.order.rank(slot)] > seq)
        };
        match tag {
            "p" | "button" => self.has_scope_stop_seq_gt(seq) || seq_gt(&self.button_scope_slots),
            "li" => self.has_scope_stop_seq_gt(seq) || seq_gt(&self.list_scope_slots),
            "table" | "td" | "th" | "tr" | "tbody" | "thead" | "tfoot" => {
                seq_gt(&self.table_scope_slots)
            }
            _ => self.has_scope_stop_seq_gt(seq),
        }
    }

    /// Whether any entry was inserted after foreign element `pos`
    /// (`elem_len > pos`, i.e. sits ABOVE it in ancestry order — in ANY
    /// segment, not just the deepest): O(log n) via the ordered
    /// elem_len counts (the maximum decides existence).
    fn any_elem_len_gt(&self, pos: usize) -> bool {
        self.elem_len_counts
            .keys()
            .next_back()
            .is_some_and(|&max| max > pos)
    }

    /// Ancestry sequence number of the entry at `idx`.
    fn seq_at(&self, idx: usize) -> u64 {
        self.seqs[idx]
    }

    /// Whether any scope-stop entry has an ancestry seq greater than
    /// `seq` (sits above the target in true ancestry order, across
    /// both stacks). Scope-stop seqs increase with stack index, so
    /// the last stop's seq is the maximum.
    fn has_scope_stop_seq_gt(&self, seq: u64) -> bool {
        self.scope_stop_slots
            .last()
            .is_some_and(|&slot| self.seqs[self.order.rank(slot)] > seq)
    }

    /// The segment's top element: the stack top, but only when it sits
    /// at `depth` (otherwise the segment is empty).
    fn segment_last(&self, depth: usize) -> Option<&str> {
        if self.depths.last() == Some(&depth) {
            self.open.last().map(String::as_str)
        } else {
            None
        }
    }
}

/// Per-name occurrence index for a foreign stack (the root stack
/// `foreign_stack` and the element stack `foreign_elem_stack`): existence
/// of an end-tag match is an O(1) count lookup, and the NEAREST match is
/// answered from per-name lists (binary search) instead of a
/// linear `rposition` rescan. The rescan was quadratic on adversarial
/// repeats: a failed `</template>` search over a deep foreign stack (no
/// truncation, so every repeat rescanned all of it), and a blocked
/// `</svg>`/`</math>` whose only match sits at the stack bottom under
/// hundreds of thousands of nested roots of the other name. Entries
/// are indexed by STABLE SLOT ids (see `SlotOrder`): slots are
/// recorded on push and dropped on pop/truncate, so the index is
/// exact under every mutation interleaving (no version/cache
/// heuristic), and a middle removal touches only its own name's list
/// plus an O(log n) Fenwick update — the old pass decrementing every
/// recorded position above the removal in EVERY distinct-name list
/// was quadratic per `</form>` under many distinct names.
#[derive(Default)]
struct NameIndex {
    counts: HashMap<String, usize>,
    slots: HashMap<String, Vec<usize>>,
    order: SlotOrder,
    next_slot: usize,
}

impl NameIndex {
    fn contains_key(&self, name: &str) -> bool {
        self.counts.contains_key(name)
    }

    fn inc(&mut self, name: &str, _pos: usize) {
        let slot = self.next_slot;
        self.next_slot += 1;
        self.order.set(slot, true);
        *self.counts.entry(name.to_string()).or_insert(0) += 1;
        self.slots.entry(name.to_string()).or_default().push(slot);
    }

    fn dec(&mut self, name: &str) {
        if let Some(count) = self.counts.get_mut(name) {
            *count -= 1;
            if *count == 0 {
                self.counts.remove(name);
            }
        }
        let mut removed_slot = None;
        if let Some(list) = self.slots.get_mut(name) {
            removed_slot = list.pop();
            if list.is_empty() {
                self.slots.remove(name);
            }
        }
        if let Some(slot) = removed_slot {
            self.order.set(slot, false);
        }
    }

    /// Index of the nearest (topmost) occurrence of `name`.
    fn rposition(&self, name: &str) -> Option<usize> {
        self.slots
            .get(name)
            .and_then(|list| list.last().copied())
            .map(|slot| self.order.rank(slot))
    }

    /// Remove exactly the occurrence at `pos` (the `</form>` rule:
    /// remove the form node only, entries above it stay). `pos` is the
    /// occurrence's CURRENT stack index; it is translated to its
    /// stable slot via the order index, removed from `name`'s own list
    /// only, and every survivor's rank re-derives from its unchanged
    /// slot — O(log n), no scan of other names' lists.
    fn remove_at(&mut self, name: &str, pos: usize) {
        if let Some(count) = self.counts.get_mut(name) {
            *count -= 1;
            if *count == 0 {
                self.counts.remove(name);
            }
        }
        let Some(slot) = self.order.slot_at_rank(pos) else {
            return;
        };
        let mut name_list_empty = false;
        let mut found = false;
        if let Some(list) = self.slots.get_mut(name) {
            let at = list.partition_point(|&s| s < slot);
            if list.get(at) == Some(&slot) {
                list.remove(at);
                found = true;
            }
            name_list_empty = list.is_empty();
        }
        if name_list_empty {
            self.slots.remove(name);
        }
        if found {
            self.order.set(slot, false);
        }
    }

    /// Index of the nearest occurrence of `name` at or after `base`
    /// (the stack-slice `rposition` the template scanners used).
    fn rposition_from(&self, name: &str, base: usize) -> Option<usize> {
        if base >= self.order.len() {
            return None;
        }
        let list = self.slots.get(name)?;
        let threshold = self.order.slot_at_rank(base)?;
        let from = list.partition_point(|&s| s < threshold);
        list.get(from..)
            .and_then(|rest| rest.last().copied())
            .map(|slot| self.order.rank(slot))
    }
}

fn foreign_stack_push(stack: &mut Vec<String>, counts: &mut NameIndex, name: String) {
    counts.inc(&name, stack.len());
    stack.push(name);
}

#[allow(dead_code)]
fn foreign_stack_pop(stack: &mut Vec<String>, counts: &mut NameIndex) -> Option<String> {
    let name = stack.pop()?;
    counts.dec(&name);
    Some(name)
}

fn foreign_stack_truncate(stack: &mut Vec<String>, counts: &mut NameIndex, new_len: usize) {
    if new_len >= stack.len() {
        return;
    }
    for name in &stack[new_len..] {
        counts.dec(name);
    }
    stack.truncate(new_len);
}

/// Whether a foreign element is in the default scope list (MathML
/// mi/mo/mn/ms/mtext/annotation-xml, SVG foreignObject/desc/title) —
/// the per-tag scope-stop set for default/button/list-item scopes.
/// Notably a non-HTML `annotation-xml` (integration kind 0) IS a
/// default-scope stop, while table scope has no foreign stops.
fn foreign_elem_is_scope_stop(entry: &(String, u8, String)) -> bool {
    match entry.2.as_str() {
        "svg" => matches!(entry.0.as_str(), "foreignobject" | "desc" | "title"),
        "math" => matches!(
            entry.0.as_str(),
            "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml"
        ),
        _ => false,
    }
}

fn foreign_elem_push(
    stack: &mut Vec<(String, u8, String)>,
    counts: &mut NameIndex,
    integration_positions: &mut Vec<usize>,
    entry: (String, u8, String),
) {
    if foreign_elem_is_scope_stop(&entry) {
        integration_positions.push(stack.len());
    }
    counts.inc(&entry.0, stack.len());
    stack.push(entry);
}

fn foreign_elem_pop(
    stack: &mut Vec<(String, u8, String)>,
    counts: &mut NameIndex,
    integration_positions: &mut Vec<usize>,
) -> Option<(String, u8, String)> {
    let entry = stack.pop()?;
    if foreign_elem_is_scope_stop(&entry) {
        integration_positions.pop();
    }
    counts.dec(&entry.0);
    Some(entry)
}

fn foreign_elem_truncate(
    stack: &mut Vec<(String, u8, String)>,
    counts: &mut NameIndex,
    integration_positions: &mut Vec<usize>,
    new_len: usize,
) {
    if new_len >= stack.len() {
        return;
    }
    for entry in &stack[new_len..] {
        counts.dec(&entry.0);
    }
    let keep = integration_positions.partition_point(|&p| p < new_len);
    integration_positions.truncate(keep);
    stack.truncate(new_len);
}

/// Generic foreign end-tag truncation with root pairing (round-24):
/// truncating the element stack to a match also removes every
/// svg/math ROOT element above the match, so the root stack must
/// shrink to the roots still present in the element stack —
/// otherwise a nested root (e.g. `<svg><g><svg></g>`) leaves a
/// phantom root that desyncs the following `</svg>` and strands the
/// scanner in foreign content.
fn foreign_elem_truncate_with_roots(
    elem_stack: &mut Vec<(String, u8, String)>,
    elem_counts: &mut NameIndex,
    integration_positions: &mut Vec<usize>,
    root_stack: &mut Vec<String>,
    root_counts: &mut NameIndex,
    html_stack: &mut ForeignHtmlStack,
    new_len: usize,
) {
    let kept = new_len.min(elem_stack.len());
    // Remaining roots WITHOUT scanning the retained prefix: every
    // svg/math element in the element stack has exactly one root-stack
    // entry (they are pushed together), so the roots removed are
    // exactly the svg/math entries in the truncated SUFFIX — each such
    // entry is scanned (and removed) once, keeping repeated generic
    // end tags like `</g><g>` over a deep retained stack linear
    // instead of rescanning the whole prefix per tag.
    let removed_roots = elem_stack[kept..]
        .iter()
        .filter(|(name, _, _)| name == "svg" || name == "math")
        .count();
    let remaining_roots = root_stack.len().saturating_sub(removed_roots);
    foreign_elem_truncate(elem_stack, elem_counts, integration_positions, new_len);
    foreign_stack_truncate(root_stack, root_counts, remaining_roots);
    // HTML elements opened inside the removed roots leave with them:
    // truncate the foreign HTML stack at the first entry deeper than
    // the remaining roots, so no stale deeper entries break the
    // sorted-depth invariant (which otherwise forces an O(suffix)
    // segment rescan per end tag).
    if let Some(hpos) = html_stack.first_depth_gt(remaining_roots) {
        html_stack.truncate(hpos);
    }
}

fn parse_browse_page(html: &str) -> Result<WorkshopBrowsePage> {
    // The input-stream decoder skips a leading byte-order mark: strip
    // it up front so the BOM cannot act as a (non-whitespace) text
    // token or interfere with the first markup construct.
    let html = html.strip_prefix('\u{FEFF}').unwrap_or(html);
    // Tolerant extraction: id attribute with either quote style /name case, start-tag end
    // found while skipping quoted attribute values, case-insensitive close tag.
    let lower = html.to_ascii_lowercase();
    // Require an actual `<script … id="valve-ssr-data">` start tag: the marker must be the
    // value of an `id` attribute (any whitespace incl. tabs/newlines around `=`, quoted or
    // unquoted) inside a `<script` tag, with whitespace before the attribute name — so a
    // `data-id="…valve-ssr-data…"` or a stray earlier "id" cannot shadow the real tag.
    let lower_bytes = lower.as_bytes();
    /// Decodes ONE HTML character reference at `i` (an `&` must be there):
    /// numeric decimal/hex references (the tokenizer consumes digits and
    /// an optional `;`) and the named references that can appear in the
    /// attribute values this scanner compares (the marker `id` value and
    /// the annotation-xml `encoding`). Returns the decoded char plus the
    /// index just past the reference, or `None` for an ambiguous
    /// ampersand (literal text). Named-reference names are matched in
    /// both their spec case and the all-lowercase form the lowercased
    /// attribute copy produces (`tag_attrs` reads lowercased bytes); the
    /// extra lowercase names only decode to punctuation that cannot
    /// spell the marker, so they cannot forge a match.
    fn decode_char_ref_at(bytes: &[u8], i: usize) -> Option<(char, usize)> {
        if bytes.get(i) != Some(&b'&') {
            return None;
        }
        if bytes.get(i + 1) == Some(&b'#') {
            let mut j = i + 2;
            let hex = matches!(bytes.get(j), Some(b'x' | b'X'));
            if hex {
                j += 1;
            }
            let start = j;
            let mut val: u32 = 0;
            let mut overflow = false;
            while let Some(&b) = bytes.get(j) {
                let digit = match b {
                    b'0'..=b'9' => Some((b - b'0') as u32),
                    b'a'..=b'f' if hex => Some((b - b'a') as u32 + 10),
                    b'A'..=b'F' if hex => Some((b - b'A') as u32 + 10),
                    _ => None,
                };
                let Some(digit) = digit else { break };
                let radix = if hex { 16 } else { 10 };
                match val.checked_mul(radix).and_then(|v| v.checked_add(digit)) {
                    Some(v) => val = v,
                    None => overflow = true,
                }
                j += 1;
            }
            if j == start {
                return None;
            }
            if bytes.get(j) == Some(&b';') {
                j += 1;
            }
            // Codepoint mapping for the meanings these comparisons can
            // hit: NUL, surrogates, and out-of-range become U+FFFD (the
            // tokenizer's replacements); other values decode as-is (the
            // C1 numeric-reference remap cannot produce marker/encoding
            // characters).
            let ch = if overflow || val == 0 {
                '\u{FFFD}'
            } else {
                char::from_u32(val).unwrap_or('\u{FFFD}')
            };
            return Some((ch, j));
        }
        let mut j = i + 1;
        while j < bytes.len() && bytes[j].is_ascii_alphanumeric() {
            j += 1;
        }
        if j == i + 1 || bytes.get(j) != Some(&b';') {
            return None;
        }
        let ch = match &bytes[i + 1..j] {
            b"amp" => '&',
            b"lt" => '<',
            b"gt" => '>',
            b"quot" => '"',
            b"apos" => '\'',
            // Only the exact-case `&Tab;`/`&NewLine;` are character
            // references; lowercase `&tab;`/`&newline;` are literal text
            // (which, as non-whitespace text at the frameset-ok call
            // site, clears frameset-ok — see the data-state `&` handling).
            b"Tab" => '\t',
            b"NewLine" => '\n',
            b"colon" => ':',
            b"comma" => ',',
            b"period" => '.',
            b"sol" => '/',
            b"plus" => '+',
            b"equals" => '=',
            b"semi" => ';',
            b"lowbar" => '_',
            b"hyphen" => '\u{2010}',
            _ => return None,
        };
        Some((ch, j + 1))
    }

    /// Decodes every character reference in an attribute VALUE (the
    /// tokenizer's attribute-value states decode references; names do
    /// not get this treatment). Used by `tag_attrs` so the encoding/font
    /// searches compare decoded values.
    fn decode_attr_char_refs(value: &str) -> String {
        if !value.contains('&') {
            return value.to_string();
        }
        let bytes = value.as_bytes();
        let mut out = String::with_capacity(value.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'&' {
                if let Some((ch, next)) = decode_char_ref_at(bytes, i) {
                    out.push(ch);
                    i = next;
                    continue;
                }
            }
            let ch_len = value[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            out.push_str(&value[i..i + ch_len]);
            i += ch_len;
        }
        out
    }
    // Tag start = the nearest `<script` (with a name boundary after it) that opens a
    // tag still open at `at`: scanning backwards for `<script` (not merely the last
    // `<`, which may sit inside a quoted attribute value) and requiring no unquoted
    // `>` between the tag open and the marker.
    // Forward context scan to the marker: track comment / tag / quoted-attribute /
    // script-rawtext state from the document start, so a decoy marker inside an
    // HTML comment (`<!-- <script id="valve-ssr-data"> -->`), a quoted attribute
    // value (`<div title="<script id='valve-ssr-data'>">`), or another script's
    // text is rejected — the marker is only real inside an actual `<script …>`
    // start tag.
    //
    // SINGLE PASS over all candidates: `targets` are the decoded-value
    // candidate positions in ascending order, and the verdict for each is
    // recorded from the scanner state as the one forward pass reaches it
    // (see `record_due!` at the loop top). This bounds the total context
    // parse to one linear pass: running this scan from byte 0 per candidate
    // is O(n^2) on a page repeating the marker token (a CPU spin well past
    // the fetch timeout). The trajectory is the same deterministic scan the
    // per-candidate version ran to the LAST target; a target the scan jumps
    // over mid-iteration is verdicted with the post-iteration state, exactly
    // as the per-candidate loop exited with that state.
    let marker_context_ok = |targets: &[usize]| -> Vec<Option<usize>> {
        let limit = targets.last().copied().unwrap_or(0);
        let mut results: Vec<Option<usize>> = Vec::with_capacity(targets.len());
        let mut next_target = 0usize;
        // Document quirks mode (initial insertion mode): only a doctype
        // seen before any other non-whitespace/comment token can set
        // no-quirks/limited-quirks; anything else first (or no doctype
        // at all) is quirks. Decided once from the document prefix —
        // the table p-closer rule consults it at every `<table>` start.
        fn doctype_quoted_id(rest: &[u8], i: &mut usize) -> (Option<String>, bool) {
            let quote = rest[*i];
            *i += 1;
            let start = *i;
            while *i < rest.len() {
                if rest[*i] == quote {
                    let id = String::from_utf8_lossy(&rest[start..*i]).into_owned();
                    *i += 1;
                    return (Some(id), false);
                }
                if rest[*i] == b'>' {
                    // Abrupt emit from the identifier state: force-quirks.
                    let id = String::from_utf8_lossy(&rest[start..*i]).into_owned();
                    return (Some(id), true);
                }
                *i += 1;
            }
            (
                Some(String::from_utf8_lossy(&rest[start..*i]).into_owned()),
                true,
            )
        }
        fn doctype_is_quirks(rest: &[u8]) -> bool {
            fn is_ws(b: u8) -> bool {
                matches!(b, b' ' | b'\t' | b'\n' | 0x0C | b'\r')
            }
            let mut i = 0usize;
            while i < rest.len() && is_ws(rest[i]) {
                i += 1;
            }
            let name_start = i;
            while i < rest.len() && !is_ws(rest[i]) && rest[i] != b'>' {
                i += 1;
            }
            let name = &rest[name_start..i];
            let mut force_quirks = name.is_empty();
            let mut public_id: Option<String> = None;
            let mut system_id: Option<String> = None;
            while i < rest.len() && is_ws(rest[i]) {
                i += 1;
            }
            if i >= rest.len() {
                force_quirks = true;
            } else if rest[i] != b'>' {
                if rest[i..].starts_with(b"public") {
                    i += 6;
                    while i < rest.len() && is_ws(rest[i]) {
                        i += 1;
                    }
                    if i < rest.len() && matches!(rest[i], b'"' | b'\'') {
                        let (id, forced) = doctype_quoted_id(rest, &mut i);
                        public_id = id;
                        force_quirks |= forced;
                    } else {
                        force_quirks = true; // missing public identifier
                    }
                    while i < rest.len() && is_ws(rest[i]) {
                        i += 1;
                    }
                    if i < rest.len() && matches!(rest[i], b'"' | b'\'') {
                        let (id, forced) = doctype_quoted_id(rest, &mut i);
                        system_id = id;
                        force_quirks |= forced;
                    } else if i < rest.len() && rest[i] != b'>' {
                        // Junk after the public identifier where the
                        // system identifier (or `>`) was expected:
                        // the after-public-id state treats anything
                        // else as a bogus DOCTYPE (force-quirks).
                        force_quirks = true;
                    }
                    // Junk after the system identifier is likewise a
                    // bogus DOCTYPE (after-system-id state).
                    while i < rest.len() && is_ws(rest[i]) {
                        i += 1;
                    }
                    if i < rest.len() && rest[i] != b'>' {
                        force_quirks = true;
                    }
                } else if rest[i..].starts_with(b"system") {
                    i += 6;
                    while i < rest.len() && is_ws(rest[i]) {
                        i += 1;
                    }
                    if i < rest.len() && matches!(rest[i], b'"' | b'\'') {
                        let (id, forced) = doctype_quoted_id(rest, &mut i);
                        system_id = id;
                        force_quirks |= forced;
                    } else {
                        force_quirks = true; // missing system identifier
                    }
                    // Junk after the system identifier (see above).
                    while i < rest.len() && is_ws(rest[i]) {
                        i += 1;
                    }
                    if i < rest.len() && rest[i] != b'>' {
                        force_quirks = true;
                    }
                } else {
                    force_quirks = true; // invalid sequence after the name
                }
            }
            if force_quirks {
                return true;
            }
            if name != b"html" {
                return true;
            }
            let pub_lc = public_id.map(|s| s.to_ascii_lowercase());
            let sys_lc = system_id.map(|s| s.to_ascii_lowercase());
            if pub_lc.as_deref() == Some("-//w3o//dtd w3 html strict 3.0//en//")
                || pub_lc.as_deref() == Some("-/w3c/dtd html 4.0 transitional/en")
                || pub_lc.as_deref() == Some("html")
            {
                return true;
            }
            if sys_lc.as_deref()
                == Some("http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd")
            {
                return true;
            }
            // The WHATWG quirks-mode public-identifier prefix list
            // (initial insertion mode), lowercased: exact spellings
            // matter (`html 3//`, the IE 3.0 strict/tables variants,
            // the SoftQuad `…extensions to html 4.0//` tails, the Sun
            // HotJava pair and the 19960712 experimental date were
            // all mistyped here before).
            const QUIRKS_PUBLIC_PREFIXES: &[&str] = &[
                "+//silmaril//dtd html pro v0r11 19970101//",
                "-//as//dtd html 3.0 aswedit + extensions//",
                "-//advasoft ltd//dtd html 3.0 aswedit + extensions//",
                "-//ietf//dtd html 2.0 level 1//",
                "-//ietf//dtd html 2.0 level 2//",
                "-//ietf//dtd html 2.0 strict level 1//",
                "-//ietf//dtd html 2.0 strict level 2//",
                "-//ietf//dtd html 2.0 strict//",
                "-//ietf//dtd html 2.0//",
                "-//ietf//dtd html 2.1e//",
                "-//ietf//dtd html 3.0//",
                "-//ietf//dtd html 3.2 final//",
                "-//ietf//dtd html 3.2//",
                "-//ietf//dtd html 3//",
                "-//ietf//dtd html level 0//",
                "-//ietf//dtd html level 1//",
                "-//ietf//dtd html level 2//",
                "-//ietf//dtd html level 3//",
                "-//ietf//dtd html strict level 0//",
                "-//ietf//dtd html strict level 1//",
                "-//ietf//dtd html strict level 2//",
                "-//ietf//dtd html strict level 3//",
                "-//ietf//dtd html strict//",
                "-//ietf//dtd html//",
                "-//metrius//dtd metrius presentational//",
                "-//microsoft//dtd internet explorer 2.0 html strict//",
                "-//microsoft//dtd internet explorer 2.0 html//",
                "-//microsoft//dtd internet explorer 2.0 tables//",
                "-//microsoft//dtd internet explorer 3.0 html strict//",
                "-//microsoft//dtd internet explorer 3.0 html//",
                "-//microsoft//dtd internet explorer 3.0 tables//",
                "-//netscape comm. corp.//dtd html//",
                "-//netscape comm. corp.//dtd strict html//",
                "-//o'reilly and associates//dtd html 2.0//",
                "-//o'reilly and associates//dtd html extended 1.0//",
                "-//o'reilly and associates//dtd html extended relaxed 1.0//",
                "-//sq//dtd html 2.0 hotmetal + extensions//",
                "-//softquad software//dtd hotmetal pro 6.0::19990601::extensions to html 4.0//",
                "-//softquad//dtd hotmetal pro 4.0::19971010::extensions to html 4.0//",
                "-//spyglass//dtd html 2.0 extended//",
                "-//sun microsystems corp.//dtd hotjava html//",
                "-//sun microsystems corp.//dtd hotjava strict html//",
                "-//w3c//dtd html 3 1995-03-24//",
                "-//w3c//dtd html 3.2 draft//",
                "-//w3c//dtd html 3.2 final//",
                "-//w3c//dtd html 3.2//",
                "-//w3c//dtd html 3.2s draft//",
                "-//w3c//dtd html 4.0 frameset//",
                "-//w3c//dtd html 4.0 transitional//",
                "-//w3c//dtd html experimental 19960712//",
                "-//w3c//dtd html experimental 970421//",
                "-//w3c//dtd w3 html//",
                "-//w3o//dtd w3 html 3.0//",
                "-//webtechs//dtd mozilla html 2.0//",
                "-//webtechs//dtd mozilla html//",
            ];
            if let Some(pub_id) = pub_lc.as_deref() {
                if QUIRKS_PUBLIC_PREFIXES
                    .iter()
                    .any(|prefix| pub_id.starts_with(prefix))
                {
                    return true;
                }
                // HTML 4.01 Frameset/Transitional WITHOUT a system id is
                // quirks; with one it is limited-quirks (not quirks mode).
                // The WHATWG condition is "missing or empty string", so
                // an explicitly empty system identifier counts too.
                if sys_lc.as_deref().is_none_or(|s| s.is_empty())
                    && (pub_id.starts_with("-//w3c//dtd html 4.01 frameset//")
                        || pub_id.starts_with("-//w3c//dtd html 4.01 transitional//"))
                {
                    return true;
                }
            }
            false
        }
        fn document_quirks_mode(lower: &[u8], original: &[u8]) -> bool {
            let mut i = 0usize;
            loop {
                while i < lower.len() && matches!(lower[i], b' ' | b'\t' | b'\n' | 0x0C | b'\r') {
                    i += 1;
                }
                // Character references in initial mode: a reference
                // decoding to HTML whitespace is a whitespace
                // character token (ignored here, the doctype search
                // continues); any other decoded char — or a literal
                // `&` — is an anything-else token (quirks). Decoded
                // on the ORIGINAL bytes (byte-aligned with `lower`)
                // so exact-case `&Tab;`/`&NewLine;` keep their case.
                if lower.get(i) == Some(&b'&') {
                    match decode_char_ref_at(original, i) {
                        Some((ch, next)) if matches!(ch, ' ' | '\t' | '\n' | '\u{000C}' | '\r') => {
                            i = next;
                            continue;
                        }
                        _ => return true,
                    }
                }
                if lower[i..].starts_with(b"<!-->") {
                    i += 5;
                    continue;
                }
                if lower[i..].starts_with(b"<!--->") {
                    i += 6;
                    continue;
                }
                if lower[i..].starts_with(b"<!--") {
                    let rest = &lower[i + 4..];
                    // Single-pass cursor to the EARLIEST comment terminator
                    // (`-->` plain or `--!>` bang): one forward cursor
                    // instead of two whole-comment searches (a leading
                    // comment can be megabytes of attacker text before a
                    // doctype, and re-scanning it twice for the two
                    // spellings doubles that pre-doctype cost). The cursor
                    // jumps to the next `-` (the only byte that can start
                    // a terminator) with a memchr-accelerated search and
                    // never revisits a byte: a failed `--` resumes at its
                    // second dash, so overlapping runs (`--->`, `--!>`)
                    // resolve at the first `--` whose following bytes
                    // complete a terminator, exactly like the two
                    // competing searches' earliest match.
                    let mut scan = 0usize;
                    let mut end = None;
                    while scan < rest.len() {
                        let Some(rel) = rest[scan..].iter().position(|&b| b == b'-') else {
                            break;
                        };
                        let dash = scan + rel;
                        if rest.get(dash + 1) == Some(&b'-') {
                            match rest.get(dash + 2) {
                                Some(b'>') => {
                                    end = Some((dash, 3));
                                    break;
                                }
                                Some(b'!') if rest.get(dash + 3) == Some(&b'>') => {
                                    end = Some((dash, 4));
                                    break;
                                }
                                _ => {}
                            }
                        }
                        scan = dash + 1;
                    }
                    match end {
                        Some((pos, len)) => {
                            i += 4 + pos + len;
                            continue;
                        }
                        None => return true,
                    }
                }
                // `</>` is dropped outright (end-tag-open on `>`):
                // ignored in initial mode, the search continues.
                if lower[i..].starts_with(b"</>") {
                    i += 3;
                    continue;
                }
                // `</` + non-letter is a bogus comment token (ignored
                // in initial mode); `</` + letter is an end-tag token,
                // which is anything-else (quirks) below.
                if lower[i..].starts_with(b"</")
                    && lower.get(i + 2).is_some_and(|b| !b.is_ascii_alphabetic())
                {
                    match lower[i..].iter().position(|&b| b == b'>') {
                        Some(pos) => {
                            i += pos + 1;
                            continue;
                        }
                        None => return true,
                    }
                }
                if lower[i..].starts_with(b"<!doctype") {
                    return doctype_is_quirks(&lower[i + 9..]);
                }
                if lower[i..].starts_with(b"<!") || lower[i..].starts_with(b"<?") {
                    // Bogus comment: a comment token, which does not
                    // decide quirks in the initial insertion mode.
                    match lower[i..].iter().position(|&b| b == b'>') {
                        Some(pos) => {
                            i += pos + 1;
                            continue;
                        }
                        None => return true,
                    }
                }
                // Any other first token (or EOF): quirks.
                return true;
            }
        }
        let quirks_mode = document_quirks_mode(lower_bytes, html.as_bytes());
        // Element contents that are raw text / RCDATA (plus inert template
        // contents): a `<script …>` spelled inside them is text, not a tag, so the
        // scan skips to the matching end tag. `plaintext` never ends.
        // `noscript` is raw text when scripting is enabled (the browser case this
        // extractor models): a marker spelled inside it is text, not a tag.
        const RAW_TEXT_TAGS: [&str; 10] = [
            "script", "style", "title", "textarea", "xmp", "template", "iframe", "noembed",
            "noframes", "noscript",
        ];
        let mut i = 0usize;
        let mut in_comment = false;
        let mut in_bogus_comment = false;
        // DOCTYPE declarations are not bogus comments to the first `>`:
        // a PUBLIC/SYSTEM keyword is matched first, and only then do
        // quotes open quoted identifiers. Inside such an identifier a
        // `>` is NOT data: the WHATWG public/system identifier states
        // abruptly emit the DOCTYPE token at `>` (abrupt-doctype-*
        // -public/system-identifier errors), so the declaration ends
        // there and following markup is tokenised normally. (The
        // earlier "quoted `>` is data" reading let a quote opened in
        // an identifier span — and swallow — a real following tag.)
        let mut bogus_is_doctype = false;
        // A `<?…` construct ends at the first `>` like every other bogus
        // comment: the bogus-comment state ends there, and the processing-
        // instruction data/questionable states emit the token at the
        // first `>` too (a `?` immediately before it is the questionable
        // state, still ending at that same `>`), so requiring `?>` would
        // swallow a following real script tag as PI data.
        let mut bogus_doctype_quote: Option<u8> = None;
        let mut bogus_doctype_phase: u8 = 0;
        // Foreign-content (SVG/MathML) element stack: inside it, HTML
        // raw-text/script tokenisation does not apply (a `<script>` there is
        // a foreign element, not HTML script data) and `<![CDATA[` is a real
        // CDATA section. HTML integration points (foreignObject etc.) ARE
        // modelled for current-node purposes below (a token there is
        // processed as HTML), while raw-text gating on the svg/math stack
        // alone stays on the safe side.
        let mut foreign_stack: Vec<String> = Vec::new();
        // Per-name existence indexes for both foreign stacks (see
        // `foreign_name_count_inc`): unmatched end tags are decided in
        // O(1) instead of rescanning the whole stack per tag.
        let mut foreign_counts = NameIndex::default();
        let mut foreign_elem_counts = NameIndex::default();
        // Indices of default-scope foreign stop entries in
        // `foreign_elem_stack`, ascending (see
        // `foreign_elem_is_scope_stop`): pop-through scope queries
        // ("any foreign scope stop at/above X?") are binary searches /
        // emptiness tests instead of rescans of a deep foreign stack.
        // Table scope has no foreign stops and skips this index.
        let mut foreign_elem_integration: Vec<usize> = Vec::new();
        // Foreign elements currently open inside the foreign content
        // (svg/math roots plus their foreign descendants, e.g. `g`,
        // `circle`, `foreignObject`): the top is the current foreign node,
        // which decides integration-point status. Shared by both scanners.
        // Entries are (tag name, integration kind, ACTUAL namespace):
        // 0 = plain foreign element, 1 = HTML integration point,
        // 2 = MathML text integration point — decided at insertion from
        // the element's ACTUAL namespace, never by tag name alone (a
        // MathML `title` or an SVG `mi` is NOT an integration point;
        // `annotation-xml` only with an HTML encoding). The actual
        // namespace is the enclosing element's namespace for foreign
        // insertions (an `svg` start tag inside MathML content creates a
        // MathML element, so a `desc` below it is a MathML desc), and
        // the tag's own namespace for roots inserted from HTML content
        // (top-level, at/below an HTML node), where HTML processing
        // creates a genuine svg/math element.
        let mut foreign_elem_stack: Vec<(String, u8, String)> = Vec::new();
        // HTML elements opened inside foreign content (at an integration
        // point, below one, or as a breakout element — specials AND
        // non-specials, per the spec open-element stack): while one is the
        // current node, a `</svg>`/`</math>` end tag is ignored by the
        // foreign-content end-tag rule (the loop through the open-element
        // stack hits an HTML element first), so the foreign stack only
        // pops when this is empty. Shared by the main scanner and the
        // template scanner (svg-in-template).
        // HTML elements opened inside foreign content with their
        // foreign-root depths (`foreign_stack.len()` at insertion): HTML
        // elements opened inside an OUTER svg/math root must not make
        // the current node HTML inside a NESTED root (below-HTML resets
        // per root), and a root's end tag is only blocked by HTML
        // elements of its own subtree. The stack carries the incremental
        // segment indexes (see `ForeignHtmlStack`): segment starts and
        // membership tests are O(1)/O(log n), never rescans.
        let mut foreign_html_stack = ForeignHtmlStack::default();
        // Ordinary HTML ancestors opened OUTSIDE foreign content
        // (non-void start tags at an HTML current node): only tracked so
        // an in-body end tag inside foreign content naming such an
        // ancestor can pop through it (and the foreign root above it),
        // like the spec's stack-of-open-elements rules. Normal end tags
        // pop through their match here; start-tag auto-close (p/li/dd/
        // dt/headings/…) IS modelled on pushes (see
        // `html_ancestor_auto_close`) so a spec-closed ancestor (a `dd`
        // closed by a following `dt`) does not linger as a live
        // pop-through target. The per-name `NameIndex` makes unmatched
        // end tags O(1) instead of a linear `rposition` rescan.
        let mut html_ancestor_stack: Vec<String> = Vec::new();
        let mut html_ancestor_counts = NameIndex::default();
        // Global ancestry sequence counter shared by BOTH HTML stacks
        // (ordinary ancestors + foreign-content HTML elements): every
        // push to either stack takes the next seq, so seqs compare in
        // true open-element ancestry order across the breakout split.
        // `html_ancestor_seqs` is parallel to `html_ancestor_stack`
        // (strictly increasing by index: pushes append, pops/truncates
        // drop the suffix).
        let mut ancestry_seq: u64 = 0;
        let mut html_ancestor_seqs: Vec<u64> = Vec::new();
        // Integration-point kind for a foreign element inserted under
        // namespace `ns` ("svg"/"math"): SVG foreignObject/desc/title
        // are HTML integration points (1); MathML mi/mo/mn/ms/mtext are
        // text integration points (2); MathML annotation-xml with an
        // HTML (or XHTML) encoding is an HTML integration point (1) —
        // below it mglyph/malignmark ARE processed as HTML (the
        // text-integration exemption does not apply there); everything
        // else (incl. mglyph/malignmark at a text integration point and
        // cross-namespace name lookalikes) is a plain foreign element.
        let integration_kind = |ns: &str, name: &str, encoding_html: bool| -> u8 {
            match (ns, name) {
                ("svg", "foreignobject" | "desc" | "title") => 1,
                ("math", "mi" | "mo" | "mn" | "ms" | "mtext") => 2,
                ("math", "annotation-xml") if encoding_html => 1,
                _ => 0,
            }
        };
        // --- Foreign HTML-content stack helpers (both scanners) ---
        // The HTML elements open inside one foreign root form the top
        // segment of the stack at that root's depth. All segment queries
        // go through the stack's incremental indexes: starts are binary
        // searches and membership tests are count lookups, so a deep
        // segment (800k nested divs in one foreignObject) stays linear.
        // DOCTYPE scan state machine (shared by the main and template
        // bogus-comment handlers; input is the lowercased copy):
        // `phase` 0 = before-name, 1 = name, 2 = after-name (no keyword
        // yet), 3 = after a PUBLIC keyword, 4 = after a SYSTEM keyword,
        // 5 = bogus, 6..=10 = matching "public" (progress 1..=5),
        // 11..=15 = matching "system" (progress 1..=5). Quotes are
        // literal in phases 0-1 (name characters — a `>` there ends the
        // declaration) and in after-name BEFORE any PUBLIC/SYSTEM
        // keyword has been seen (an invalid character sequence after the
        // name goes bogus, where the next `>` ends it). Only once the
        // keyword has been seen do quotes open quoted identifiers
        // (phase 3/4) — and in those identifier states a `>` abruptly
        // emits the DOCTYPE (WHATWG abrupt-doctype-public/system-
        // identifier), so it closes the declaration exactly like a
        // `>` outside quotes; only the matching quote (or EOF) closes
        // an identifier whose text contains no `>`.
        // Returns true when `b` closes the declaration (`>`, inside or
        // outside a quoted identifier).
        fn doctype_scan_byte(phase: &mut u8, quote: &mut Option<u8>, b: u8) -> bool {
            if let Some(q) = *quote {
                if b == b'>' {
                    // Abrupt emit from the quoted identifier state.
                    *quote = None;
                    return true;
                }
                if b == q {
                    *quote = None;
                    // Identifier closed: a PUBLIC identifier is followed
                    // by the optional SYSTEM identifier (phase 4 also
                    // covers that slot), but after a SYSTEM identifier
                    // (phase 4) quotes/characters are ignored until `>`
                    // (bogus phase 5) — no new identifier opens.
                    match *phase {
                        3 => *phase = 4,
                        4 => *phase = 5,
                        _ => {}
                    }
                }
                return false;
            }
            if b == b'>' {
                return true;
            }
            let is_ws = matches!(b, b' ' | b'\t' | b'\n' | 0x0C | b'\r');
            match *phase {
                0 => {
                    if !is_ws {
                        *phase = 1;
                    }
                }
                1 => {
                    if is_ws {
                        *phase = 2;
                    }
                }
                2 => {
                    if !is_ws {
                        *phase = match b {
                            b'p' => 6,
                            b's' => 11,
                            _ => 5, // invalid sequence after the name: bogus
                        };
                    }
                }
                3 | 4 => {
                    if b == b'"' || b == b'\'' {
                        *quote = Some(b);
                    } else if !is_ws {
                        *phase = 5; // missing quote before identifier: bogus
                    }
                }
                6..=10 => {
                    let want = match *phase {
                        6 => b'u',
                        7 => b'b',
                        8 => b'l',
                        9 => b'i',
                        _ => b'c',
                    };
                    *phase = if b == want {
                        if want == b'c' {
                            3
                        } else {
                            *phase + 1
                        }
                    } else {
                        5
                    };
                }
                11..=15 => {
                    let want = match *phase {
                        11 => b'y',
                        12 => b's',
                        13 => b't',
                        14 => b'e',
                        _ => b'm',
                    };
                    *phase = if b == want {
                        if want == b'm' {
                            4
                        } else {
                            *phase + 1
                        }
                    } else {
                        5
                    };
                }
                _ => {}
            }
            false
        }
        fn pop_implied_foreign_html_end_tags(
            stack: &mut ForeignHtmlStack,
            depth: usize,
            exclude: Option<&str>,
            boundary_seq: u64,
        ) {
            const IMPLIED: [&str; 10] = [
                "dd", "dt", "li", "optgroup", "option", "p", "rb", "rp", "rt", "rtc",
            ];
            loop {
                let Some(top) = stack.segment_last(depth) else {
                    return;
                };
                // Template boundary: implied ends at/below it were opened
                // outside the template and are not generated from inside.
                if stack.seqs.last().is_some_and(|&s| s <= boundary_seq) {
                    return;
                }
                if IMPLIED.contains(&top) && Some(top) != exclude {
                    stack.pop_entry();
                } else {
                    return;
                }
            }
        }
        // Whether a SPECIAL element (address/div/p exempted, per the
        // li/dd/dt start-tag loop) stands above `pos` in the segment:
        // the loop stops there without closing. Answered from the
        // per-name position index (82 binary searches), not a rescan.
        fn foreign_special_barrier_above(
            stack: &ForeignHtmlStack,
            depth: usize,
            pos: usize,
        ) -> bool {
            SPECIAL_HTML_TAGS
                .iter()
                .filter(|name| !matches!(**name, "address" | "div" | "p"))
                .filter_map(|name| stack.segment_rposition(depth, name))
                .any(|p| p > pos)
        }
        // li/dd/dt start-tag close (foreign twin): walk-from-top spec
        // loop modelled as indexed checks — target present, in scope,
        // and no special (non-exempt) barrier above it — BEFORE any
        // implied end tags are generated; only then pop implied ends
        // (except the target name) and truncate through the match.
        fn foreign_html_close_list_item(
            stack: &mut ForeignHtmlStack,
            depth: usize,
            targets: &[&str],
            boundary_seq: u64,
            cross_blocked: &dyn Fn(&str, u64) -> bool,
            cross_special_blocked: &dyn Fn(u64) -> bool,
        ) -> bool {
            let scope_tag = if targets.contains(&"li") { "li" } else { "dd" };
            // Template boundary + cross-stack scope stops: a target at/below
            // `boundary_seq`, or with a scope stop for `scope_tag` above it
            // in the OTHER (ordinary) stack by ancestry seq, is not closable
            // from here (the ordinary `object` over a depth-0 `p`/`li`).
            let find_pos = |stack: &ForeignHtmlStack| {
                targets
                    .iter()
                    .filter_map(|t| stack.segment_rposition(depth, t))
                    .filter(|&p| stack.seq_at(p) > boundary_seq)
                    .max()
            };
            let Some(pos) = find_pos(stack) else {
                return false;
            };
            if stack.scope_stop_above_for(scope_tag, pos)
                || cross_blocked(scope_tag, stack.seq_at(pos))
                || cross_special_blocked(stack.seq_at(pos))
                || foreign_special_barrier_above(stack, depth, pos)
            {
                return false;
            }
            // Generate implied end tags EXCEPT for the encountered
            // dd/dt element (the one the scope loop found at `pos`), not
            // the incoming start-tag name: excluding the incoming name
            // would pop the encountered element as an implied end and
            // then truncate through the NEXT dd/dt below it (past a
            // special barrier), closing elements the spec loop stops at.
            let encountered = stack.open[pos].clone();
            pop_implied_foreign_html_end_tags(stack, depth, Some(&encountered), boundary_seq);
            let Some(pos) = find_pos(stack) else {
                return false;
            };
            if stack.scope_stop_above_for(scope_tag, pos)
                || cross_blocked(scope_tag, stack.seq_at(pos))
                || cross_special_blocked(stack.seq_at(pos))
            {
                return false;
            }
            stack.truncate(pos);
            true
        }
        fn foreign_html_close_in_segment(
            stack: &mut ForeignHtmlStack,
            depth: usize,
            tag: &str,
            boundary_seq: u64,
            cross_blocked: &dyn Fn(&str, u64) -> bool,
        ) -> bool {
            // Pre-check presence + scope BEFORE generating implied
            // ends (mirrors the ordinary specific-end-tag pattern): a
            // missing or scope-blocked target mutates nothing. The
            // lookup is O(log n) via the index, so this stays cheap
            // on repeats. Targets at/below the template boundary and
            // targets with a cross-stack (ordinary) scope stop above
            // them by ancestry seq are likewise not closable here.
            let find_idx = |stack: &ForeignHtmlStack| {
                stack
                    .segment_rposition(depth, tag)
                    .filter(|&p| stack.seq_at(p) > boundary_seq)
            };
            let Some(idx) = find_idx(stack) else {
                return false;
            };
            // Scope-bound (mirrors `html_ancestor_close_in`): a
            // scope-stop element above the target in ancestry
            // order stops the auto-close truncation. The scope
            // list is per-tag (`p` button scope, `li` list-item
            // scope, `table` table scope, else default).
            if stack.scope_stop_above_for(tag, idx) || cross_blocked(tag, stack.seq_at(idx)) {
                return false;
            }
            pop_implied_foreign_html_end_tags(stack, depth, Some(tag), boundary_seq);
            let Some(idx) = find_idx(stack) else {
                return false;
            };
            if stack.scope_stop_above_for(tag, idx) || cross_blocked(tag, stack.seq_at(idx)) {
                return false;
            }
            stack.truncate(idx);
            true
        }
        // Start-tag auto-close for HTML elements inserted inside foreign
        // content (in-body rules): `p` closed by block starts, `li` by
        // `li`, `dd`/`dt` by each other, a heading by a heading start,
        // `button` by `button`, `a` by `a`, option/optgroup by form.
        // Returns false when the token is ignored outright (a second
        // `form` while one is open in the segment).
        // `boundary_seq` bounds EVERY arm (template contents stack): a
        // target at/below it was opened outside the template and is not
        // an auto-close target from inside (0 = unbounded, main scanner).
        // `cross_blocked(tag, seq)` reports an ordinary-stack scope stop
        // above the target by ancestry seq.
        fn foreign_html_auto_close(
            stack: &mut ForeignHtmlStack,
            depth: usize,
            eff: &str,
            boundary_seq: u64,
            quirks_mode: bool,
            form_pointer: bool,
            cross_blocked: &dyn Fn(&str, u64) -> bool,
            cross_special_blocked: &dyn Fn(u64) -> bool,
            cross_any_above: &dyn Fn(u64) -> bool,
        ) -> bool {
            const P_CLOSERS: [&str; 34] = [
                "address",
                "article",
                "aside",
                "blockquote",
                "center",
                "details",
                "dialog",
                "dir",
                "div",
                "dl",
                "fieldset",
                "figcaption",
                "figure",
                "footer",
                "form",
                "header",
                "hgroup",
                "main",
                "menu",
                "nav",
                "ol",
                "p",
                "pre",
                "listing",
                "section",
                "search",
                "summary",
                "ul",
                "hr",
                "xmp",
                "plaintext",
                "h1",
                "h2",
                "h3",
            ];
            // Second-`form` ignore: the explicit form-element pointer
            // (set by an earlier form insertion, including an in-table
            // form that was popped immediately) vetoes even when no
            // form element survives on this segment's stack — other end
            // tags popping the form do NOT clear the pointer.
            if eff == "form"
                && (form_pointer
                    || stack
                        .segment_rposition(depth, "form")
                        .is_some_and(|pos| stack.seq_at(pos) > boundary_seq))
            {
                return false;
            }
            // Segment-top pop (heading/option/optgroup arms): only the
            // actual segment top, only above the template boundary, and
            // only when no cross-stack scope stop sits above it. It
            // must also be the COMBINED current node: no entry in the
            // other stack inserted after it by seq (an other-stack
            // entry above it is the current node instead, and popping
            // this segment top would pop a non-current element).
            let pop_segment_top_if = |stack: &mut ForeignHtmlStack, names: &[&str]| {
                if let Some(top) = stack.segment_last(depth).map(str::to_owned) {
                    if names.contains(&top.as_str()) {
                        let seq = stack.seqs.last().copied().unwrap_or(0);
                        if seq > boundary_seq && !cross_blocked(&top, seq) && !cross_any_above(seq)
                        {
                            stack.pop_entry();
                        }
                    }
                }
            };
            // In-column-group: a pushed colgroup that is the current
            // node is popped by any non-col content (the token is then
            // reprocessed in-table) — `col` itself, `html`, and
            // `template` are the exempt starters.
            if !matches!(eff, "col" | "html" | "template") {
                if stack.segment_last(depth) == Some("colgroup") {
                    let seq = stack.seqs.last().copied().unwrap_or(0);
                    if seq > boundary_seq && !cross_any_above(seq) {
                        stack.pop_entry();
                    }
                }
            }
            // In-select-in-table: a table-family start tag pops an open
            // select (in a table context: a table below the select with
            // no template between — per reset-insertion-mode, a td/th/
            // caption between table and select still resolves to
            // in-select-in-table; only a template ancestor stops the
            // table scan) and is then reprocessed.
            if matches!(
                eff,
                "caption" | "table" | "tbody" | "tfoot" | "thead" | "tr" | "td" | "th"
            ) {
                if let Some(sel_pos) = stack
                    .segment_rposition(depth, "select")
                    .filter(|&p| stack.seq_at(p) > boundary_seq)
                {
                    let sel_seq = stack.seq_at(sel_pos);
                    if !cross_any_above(sel_seq) {
                        if let Some(tab_pos) = stack.segment_rposition(depth, "table") {
                            let tab_seq = stack.seq_at(tab_pos);
                            let template_between = ["template"].iter().any(|n| {
                                stack.segment_rposition(depth, n).is_some_and(|p| {
                                    let s = stack.seq_at(p);
                                    s > tab_seq && s < sel_seq
                                })
                            });
                            if tab_seq < sel_seq && !template_between {
                                foreign_html_close_in_segment(
                                    stack,
                                    depth,
                                    "select",
                                    boundary_seq,
                                    cross_blocked,
                                );
                            }
                        }
                    }
                }
            }
            // Clear the segment stack back to a table context: pop
            // everything above the nearest context element (foster-
            // parented strays above a table/section/row leave with it).
            let clear_to_table_context = |stack: &mut ForeignHtmlStack, contexts: &[&str]| {
                let Some(pos) = contexts
                    .iter()
                    .filter_map(|c| stack.segment_rposition(depth, c))
                    .filter(|&p| stack.seq_at(p) > boundary_seq)
                    .max()
                else {
                    return;
                };
                if cross_blocked("table", stack.seq_at(pos)) {
                    return;
                }
                stack.truncate(pos + 1);
            };
            match eff {
                "li" => {
                    foreign_html_close_in_segment(stack, depth, "p", boundary_seq, cross_blocked);
                    foreign_html_close_list_item(
                        stack,
                        depth,
                        &["li"],
                        boundary_seq,
                        cross_blocked,
                        cross_special_blocked,
                    );
                }
                "dd" | "dt" => {
                    foreign_html_close_in_segment(stack, depth, "p", boundary_seq, cross_blocked);
                    foreign_html_close_list_item(
                        stack,
                        depth,
                        &["dd", "dt"],
                        boundary_seq,
                        cross_blocked,
                        cross_special_blocked,
                    );
                }
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    foreign_html_close_in_segment(stack, depth, "p", boundary_seq, cross_blocked);
                    pop_segment_top_if(stack, &["h1", "h2", "h3", "h4", "h5", "h6"]);
                }
                "input" | "keygen" | "textarea" | "select" => {
                    // In-select starters: input/textarea/keygen pop through
                    // the open select, then the token itself is inserted.
                    // A second `select` start tag pops the open select and
                    // is NOT re-inserted (the in-body select clause inserts
                    // only in its otherwise branch, when no select is in
                    // scope) — signalled by returning false, like the
                    // second-`form` ignore above.
                    let popped = foreign_html_close_in_segment(
                        stack,
                        depth,
                        "select",
                        boundary_seq,
                        cross_blocked,
                    );
                    if eff == "select" && popped {
                        return false;
                    }
                }
                "button" => {
                    // Close a p only when a button is in button scope
                    // (spec button-start rule); an unconditional p-close
                    // here wrongly popped p's with no button open.
                    let button_in_scope =
                        stack.segment_rposition(depth, "button").is_some_and(|pos| {
                            stack.seq_at(pos) > boundary_seq
                                && !stack.scope_stop_above_for("button", pos)
                                && !cross_blocked("button", stack.seq_at(pos))
                        });
                    if button_in_scope {
                        foreign_html_close_in_segment(
                            stack,
                            depth,
                            "p",
                            boundary_seq,
                            cross_blocked,
                        );
                    }
                    foreign_html_close_in_segment(
                        stack,
                        depth,
                        "button",
                        boundary_seq,
                        cross_blocked,
                    );
                }
                "a" => {
                    foreign_html_close_in_segment(stack, depth, "a", boundary_seq, cross_blocked);
                }
                // Table modes: a cell start closes an open cell, a row
                // start closes the open cell and row, and a section
                // start closes the open cell, row, and section (the
                // in-cell / in-row / in-table-body start-tag rules).
                // Each close is scope-bound (table scope for cells)
                // and generates implied ends above its target.
                "td" | "th" => {
                    foreign_html_close_in_segment(stack, depth, "td", boundary_seq, cross_blocked);
                    foreign_html_close_in_segment(stack, depth, "th", boundary_seq, cross_blocked);
                    clear_to_table_context(
                        stack,
                        &["tr", "tbody", "thead", "tfoot", "table", "template"],
                    );
                }
                "tr" => {
                    foreign_html_close_in_segment(stack, depth, "td", boundary_seq, cross_blocked);
                    foreign_html_close_in_segment(stack, depth, "th", boundary_seq, cross_blocked);
                    foreign_html_close_in_segment(stack, depth, "tr", boundary_seq, cross_blocked);
                    clear_to_table_context(
                        stack,
                        &["tbody", "thead", "tfoot", "table", "template"],
                    );
                }
                "tbody" | "thead" | "tfoot" => {
                    foreign_html_close_in_segment(stack, depth, "td", boundary_seq, cross_blocked);
                    foreign_html_close_in_segment(stack, depth, "th", boundary_seq, cross_blocked);
                    foreign_html_close_in_segment(stack, depth, "tr", boundary_seq, cross_blocked);
                    foreign_html_close_in_segment(
                        stack,
                        depth,
                        "tbody",
                        boundary_seq,
                        cross_blocked,
                    );
                    foreign_html_close_in_segment(
                        stack,
                        depth,
                        "thead",
                        boundary_seq,
                        cross_blocked,
                    );
                    foreign_html_close_in_segment(
                        stack,
                        depth,
                        "tfoot",
                        boundary_seq,
                        cross_blocked,
                    );
                    clear_to_table_context(stack, &["table", "template"]);
                }
                // Caption/colgroup/col starts close the open cell, row,
                // and section like a section start (the in-table /
                // in-cell / in-row / in-table-body rules all reprocess
                // them down to in-table), then clear to table context.
                "caption" | "colgroup" | "col" => {
                    foreign_html_close_in_segment(stack, depth, "td", boundary_seq, cross_blocked);
                    foreign_html_close_in_segment(stack, depth, "th", boundary_seq, cross_blocked);
                    foreign_html_close_in_segment(stack, depth, "tr", boundary_seq, cross_blocked);
                    foreign_html_close_in_segment(
                        stack,
                        depth,
                        "tbody",
                        boundary_seq,
                        cross_blocked,
                    );
                    foreign_html_close_in_segment(
                        stack,
                        depth,
                        "thead",
                        boundary_seq,
                        cross_blocked,
                    );
                    foreign_html_close_in_segment(
                        stack,
                        depth,
                        "tfoot",
                        boundary_seq,
                        cross_blocked,
                    );
                    clear_to_table_context(stack, &["table", "template"]);
                }
                "option" => {
                    pop_segment_top_if(stack, &["option"]);
                }
                "optgroup" => {
                    pop_segment_top_if(stack, &["option"]);
                    pop_segment_top_if(stack, &["optgroup"]);
                }
                "hr" => {
                    // In-select `hr` (spec: the token pops through the
                    // open select and is then reprocessed in-body):
                    // pop the SELECT first, then run the in-body `hr`
                    // rule — closing a `p` below the select when one
                    // is in button scope there. Popping the select
                    // first keeps the `p` close from truncating
                    // through it; the scope check inside the `p` close
                    // still permits a stop above that `p`.
                    let select_open = stack
                        .segment_rposition(depth, "select")
                        .is_some_and(|pos| stack.seq_at(pos) > boundary_seq);
                    if select_open {
                        if foreign_html_close_in_segment(
                            stack,
                            depth,
                            "select",
                            boundary_seq,
                            cross_blocked,
                        ) {
                            foreign_html_close_in_segment(
                                stack,
                                depth,
                                "p",
                                boundary_seq,
                                cross_blocked,
                            );
                        }
                    } else {
                        foreign_html_close_in_segment(
                            stack,
                            depth,
                            "p",
                            boundary_seq,
                            cross_blocked,
                        );
                    }
                }
                // In-table nested table start: pop the current table
                // (then reprocess in-body, which inserts the new one)
                // when in a table context (a table in this segment with
                // no td/th/caption/template opened after it — inside a
                // cell/caption/template the nested table is in-body
                // content instead). In-body table start: closes a p in
                // button scope only when NOT in quirks mode.
                "table" => {
                    let in_table_context = stack
                        .segment_rposition(depth, "table")
                        .filter(|&p| stack.seq_at(p) > boundary_seq)
                        .is_some_and(|tab_pos| {
                            let tab_seq = stack.seq_at(tab_pos);
                            !stack.scope_stop_above_for("table", tab_pos)
                                && !cross_blocked("table", tab_seq)
                                && !["td", "th", "caption", "template"].iter().any(|n| {
                                    stack
                                        .segment_rposition(depth, n)
                                        .is_some_and(|p| stack.seq_at(p) > tab_seq)
                                })
                        });
                    if in_table_context {
                        foreign_html_close_in_segment(
                            stack,
                            depth,
                            "table",
                            boundary_seq,
                            cross_blocked,
                        );
                    }
                    if !quirks_mode {
                        foreign_html_close_in_segment(
                            stack,
                            depth,
                            "p",
                            boundary_seq,
                            cross_blocked,
                        );
                    }
                }
                _ if P_CLOSERS.contains(&eff) => {
                    foreign_html_close_in_segment(stack, depth, "p", boundary_seq, cross_blocked);
                }
                _ => {}
            }
            true
        }
        // End-tag handling for HTML elements inside foreign content:
        // specific end tags generate implied end tags, then pop through
        // their match in the segment (headings pop any heading); any
        // other end tag walks the segment top-down and is IGNORED when a
        // special element stands above the match. Returns true when an
        // HTML element was popped by the match.
        fn handle_foreign_html_end_tag(
            stack: &mut ForeignHtmlStack,
            depth: usize,
            tag: &str,
            special: &[&str],
        ) -> bool {
            const SPECIFIC: [&str; 42] = [
                "address",
                "applet",
                "article",
                "aside",
                "blockquote",
                "button",
                "center",
                "details",
                "dialog",
                "dir",
                "div",
                "dl",
                "fieldset",
                "figcaption",
                "figure",
                "footer",
                "header",
                "hgroup",
                "main",
                "marquee",
                "menu",
                "nav",
                "object",
                "ol",
                "pre",
                "listing",
                "search",
                "section",
                "summary",
                "ul",
                "form",
                "caption",
                "table",
                "td",
                "th",
                "tr",
                "tbody",
                "thead",
                "tfoot",
                "p",
                "li",
                "dd",
            ];
            if tag == "br" {
                return false;
            }
            // `</body>`/`</html>` never pop the stack (in-body they only
            // switch the insertion mode), so they are excluded from this
            // segment handler's any-other pop-through as well (mirroring
            // `pop_through_html_ancestor` below): an HTML body/html
            // element inside the segment is left open and the token is
            // ignored here. A FOREIGN element of the same name is not
            // affected (it lives in the foreign-element stack, handled
            // by the caller's foreign pop fallback).
            if matches!(tag, "body" | "html") {
                return false;
            }
            let is_heading = matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
            // In-select stop (mirrors `handle_ordinary_html_end_tag`):
            // an end tag naming an element BELOW an open `select` in
            // this segment must not pop through the select.
            // `</select>` itself is exempt (it closes the select);
            // `</script>` is exempt too — a script end tag pops the
            // script element even in-select (see the any-other arm),
            // so a script ancestor cannot linger as a SPECIAL blocker
            // for a later `</select>`.
            let select_blocked = |stack: &ForeignHtmlStack, pos: usize| {
                !matches!(tag, "select" | "script")
                    && stack
                        .segment_rposition(depth, "select")
                        .is_some_and(|sel| sel > pos)
            };
            // The table family (`td`/`th`/`tr`/sections, in SPECIFIC
            // above) joins the specific branch via the in-cell /
            // in-row / in-table-body rules: they pop through
            // intervening SPECIAL elements (below) instead of taking
            // the any-other SPECIAL-blocked walk.
            if SPECIFIC.contains(&tag) || is_heading || tag == "dt" {
                let exclude = if matches!(tag, "li" | "dd" | "dt" | "p" | "button") {
                    Some(tag)
                } else {
                    None
                };
                // Pre-check target presence + scope BEFORE generating
                // implied ends (mirrors the ordinary twin at its
                // specific-end-tag pattern): an absent or scope-blocked
                // target ignores the token without mutating the stack.
                if is_heading {
                    let Some(pos) = ["h1", "h2", "h3", "h4", "h5", "h6"]
                        .iter()
                        .filter_map(|h| stack.segment_rposition(depth, h))
                        .max()
                    else {
                        return false;
                    };
                    // Scope-bound: a scope-stop element above the
                    // heading match stops the truncation (truncating
                    // through it would pop roots the spec keeps open,
                    // stranding the following marker in foreign content).
                    if stack.has_scope_stop_above(pos) || select_blocked(stack, pos) {
                        return false;
                    }
                    pop_implied_foreign_html_end_tags(stack, depth, exclude, 0);
                    let Some(pos) = ["h1", "h2", "h3", "h4", "h5", "h6"]
                        .iter()
                        .filter_map(|h| stack.segment_rposition(depth, h))
                        .max()
                    else {
                        return false;
                    };
                    if stack.has_scope_stop_above(pos) || select_blocked(stack, pos) {
                        return false;
                    }
                    stack.truncate(pos);
                    return true;
                }
                let Some(pos) = stack.segment_rposition(depth, tag) else {
                    return false;
                };
                // Scope-bound like the heading case above: never
                // truncate through a scope-stop element above the match
                // (per-tag scope list: `p` button scope, `li` list-item,
                // `table` table) — nor through an open `select` above it.
                if stack.scope_stop_above_for(tag, pos) || select_blocked(stack, pos) {
                    return false;
                }
                pop_implied_foreign_html_end_tags(stack, depth, exclude, 0);
                let Some(pos) = stack.segment_rposition(depth, tag) else {
                    return false;
                };
                if stack.scope_stop_above_for(tag, pos) || select_blocked(stack, pos) {
                    return false;
                }
                if tag == "form" {
                    // In-body `</form>` removes the form node from the
                    // stack only (children above it stay open) — never
                    // a pop-through truncation here either.
                    stack.remove_entry(pos);
                    return true;
                }
                stack.truncate(pos);
                return true;
            }
            // Any-other end tag: the top-down walk matches the nearest
            // entry unless a SPECIAL element stands above that match.
            // Both facts are indexed, no walk needed: the nearest match
            // is `segment_rposition`, and the blocker is the segment's
            // TOPMOST SPECIAL element — cached PER DEPTH (its position
            // is independent of `tag`: the walk stops at the first
            // SPECIAL above the match whatever the name), so M distinct
            // tags over an N-deep segment no longer rescan it M×N.
            // A blocker strictly above the match blocks; a blocker AT
            // the match (the tag itself is SPECIAL) or below it does
            // not — the tag check precedes the SPECIAL check in the
            // walk this replaces.
            let Some(match_pos) = stack.segment_rposition(depth, tag) else {
                return false;
            };
            if select_blocked(stack, match_pos) {
                return false;
            }
            // A script end tag pops the script element even in-select
            // (and through a SPECIAL `select` above it): leaving the
            // script ancestor open would let it block a later
            // `</select>` as a SPECIAL element above the match.
            if tag == "script" {
                stack.truncate(match_pos);
                return true;
            }
            match stack.segment_top_special(depth, special) {
                Some(blocker) if blocker > match_pos => false,
                _ => {
                    stack.truncate(match_pos);
                    true
                }
            }
        }
        // Breakout pop: pop plain foreign ancestors (kind 0) until the
        // current node is an integration point (kind != 0), an HTML
        // element below it, or no foreign element is left — the spec's
        // breakout rule stops at an HTML integration point, a MathML
        // text integration point, or an HTML element. HTML opens of
        // popped roots are truncated with them.
        fn pop_foreign_ancestors_for_breakout(
            foreign_stack: &mut Vec<String>,
            foreign_counts: &mut NameIndex,
            foreign_elem_stack: &mut Vec<(String, u8, String)>,
            foreign_elem_counts: &mut NameIndex,
            foreign_elem_integration: &mut Vec<usize>,
            foreign_html_stack: &mut ForeignHtmlStack,
        ) {
            while let Some((name, kind, _)) = foreign_elem_stack.last().cloned() {
                if kind != 0 {
                    break;
                }
                foreign_elem_pop(
                    foreign_elem_stack,
                    foreign_elem_counts,
                    foreign_elem_integration,
                );
                if name == "svg" || name == "math" {
                    if foreign_stack.last().is_some_and(|n| n == &name) {
                        foreign_stack_pop(foreign_stack, foreign_counts);
                    } else if foreign_counts.contains_key(&name) {
                        if let Some(pos) = foreign_counts.rposition(&name) {
                            foreign_stack_truncate(foreign_stack, foreign_counts, pos);
                        }
                    }
                }
            }
            let kept = foreign_stack.len();
            while foreign_html_stack.depths.last().is_some_and(|d| *d > kept) {
                foreign_html_stack.pop_entry();
            }
        }
        // HTML elements that stop an in-body "has element in scope"
        // search (default scope list, HTML part): an end tag naming an
        // ancestor BELOW one of these is ignored, not popped through.
        const HTML_SCOPE_STOP_TAGS: [&str; 9] = [
            "applet", "caption", "html", "table", "td", "th", "marquee", "object", "template",
        ];
        // Button scope (default + `button`): bounds a `p`/`button`
        // in-scope search (`<p><button><svg></p>` must not pop through).
        const BUTTON_SCOPE_STOP_TAGS: [&str; 10] = [
            "applet", "caption", "html", "table", "td", "th", "marquee", "object", "template",
            "button",
        ];
        // List-item scope (default + `ol`/`ul`): bounds an `li` in-scope
        // search (`<li><ol><svg></li>` must not pop through the `ol`).
        const LIST_ITEM_SCOPE_STOP_TAGS: [&str; 11] = [
            "applet", "caption", "html", "table", "td", "th", "marquee", "object", "template",
            "ol", "ul",
        ];
        // Table scope (`html`/`table`/`template` only): bounds a `table`
        // in-scope search (`td`/`th` above a table do not block `</table>`),
        // and is likewise the scope list for `caption`/`td`/`th` searches
        // themselves (the in-table caption rule and the in-cell end-tag
        // rule look their targets up in table scope).
        const TABLE_SCOPE_STOP_TAGS: [&str; 3] = ["html", "table", "template"];
        fn scope_stop_tags_for(tag: &str) -> &'static [&'static str] {
            match tag {
                "p" | "button" => &BUTTON_SCOPE_STOP_TAGS,
                "li" => &LIST_ITEM_SCOPE_STOP_TAGS,
                "caption" | "table" | "td" | "th" | "tr" | "tbody" | "thead" | "tfoot" => {
                    &TABLE_SCOPE_STOP_TAGS
                }
                _ => &HTML_SCOPE_STOP_TAGS,
            }
        }
        // In-body specific end tags (mirrors `handle_foreign_html_end_tag`'s
        // SPECIFIC list plus dt/headings, minus `p` whose foreign-content
        // rule is the br/p breakout above): these pop through their match
        // anywhere in scope, including an HTML ancestor below the current
        // foreign root.
        const IN_BODY_ANCESTOR_END_TAGS: [&str; 48] = [
            "address",
            "applet",
            "article",
            "aside",
            "blockquote",
            "button",
            "center",
            "details",
            "dialog",
            "dir",
            "div",
            "dl",
            "fieldset",
            "figcaption",
            "figure",
            "footer",
            "header",
            "hgroup",
            "main",
            "marquee",
            "menu",
            "nav",
            "object",
            "ol",
            "pre",
            "listing",
            "search",
            "section",
            "summary",
            "ul",
            "form",
            "caption",
            "table",
            "td",
            "th",
            "tr",
            "tbody",
            "thead",
            "tfoot",
            "li",
            "dd",
            "dt",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
        ];
        // "Any other" end tags (the SPECIAL-walk branch of both segment
        // handlers): not in the specific lists (incl. headings/`dt`),
        // not `p` (specific in the foreign handler), not `td`/`th`
        // (in-cell rule pops through SPECIALs), and not `script`
        // (pops through SPECIALs even in-select). For these, a SPECIAL
        // element in EITHER stack above the match (by ancestry seq)
        // blocks the depth-0 consult pop-through.
        fn is_any_other_end_tag(tag: &str) -> bool {
            !IN_BODY_ANCESTOR_END_TAGS.contains(&tag)
                && !matches!(tag, "p" | "td" | "th" | "script" | "br" | "body" | "html")
        }
        // --- Ordinary HTML ancestor stack helpers (both scanners) ---
        // Push/pop/truncate go through the shared `NameIndex` helpers
        // so unmatched end tags are O(1) (`counts.contains_key` /
        // `rposition` from the position lists) instead of the old
        // linear `rposition` rescan per unmatched ordinary end tag.
        fn html_ancestor_push(
            stack: &mut Vec<String>,
            counts: &mut NameIndex,
            seqs: &mut Vec<u64>,
            seq_counter: &mut u64,
            name: String,
        ) {
            *seq_counter += 1;
            seqs.push(*seq_counter);
            foreign_stack_push(stack, counts, name);
        }
        fn html_ancestor_pop(
            stack: &mut Vec<String>,
            counts: &mut NameIndex,
            seqs: &mut Vec<u64>,
        ) -> Option<String> {
            let name = foreign_stack_pop(stack, counts)?;
            seqs.pop();
            Some(name)
        }
        fn html_ancestor_truncate(
            stack: &mut Vec<String>,
            counts: &mut NameIndex,
            seqs: &mut Vec<u64>,
            new_len: usize,
        ) {
            foreign_stack_truncate(stack, counts, new_len);
            seqs.truncate(new_len);
        }
        // Remove exactly the entry at `pos` (the `</form>` rule), leaving
        // entries above it — and their seqs — in place.
        fn html_ancestor_remove(
            stack: &mut Vec<String>,
            counts: &mut NameIndex,
            seqs: &mut Vec<u64>,
            pos: usize,
        ) {
            let name = stack[pos].clone();
            counts.remove_at(&name, pos);
            stack.remove(pos);
            seqs.remove(pos);
        }
        fn html_ancestor_pop_implied(
            stack: &mut Vec<String>,
            counts: &mut NameIndex,
            seqs: &mut Vec<u64>,
            base: usize,
            exclude: Option<&str>,
        ) {
            const IMPLIED: [&str; 10] = [
                "dd", "dt", "li", "optgroup", "option", "p", "rb", "rp", "rt", "rtc",
            ];
            loop {
                let Some(top) = stack.last().map(String::as_str) else {
                    return;
                };
                if stack.len() <= base {
                    return;
                }
                if IMPLIED.contains(&top) && Some(top) != exclude {
                    html_ancestor_pop(stack, counts, seqs);
                } else {
                    return;
                }
            }
        }
        // Whether a scope-stop element for `tag` sits above `pos`
        // (above `base`): the search stops there.
        fn html_scope_stop_above(counts: &NameIndex, base: usize, tag: &str, pos: usize) -> bool {
            scope_stop_tags_for(tag)
                .iter()
                .filter_map(|stop| counts.rposition_from(stop, base))
                .any(|stop_pos| stop_pos > pos)
        }
        // Ordinary twin of `foreign_special_barrier_above`.
        fn html_special_barrier_above(counts: &NameIndex, base: usize, pos: usize) -> bool {
            SPECIAL_HTML_TAGS
                .iter()
                .filter(|name| !matches!(**name, "address" | "div" | "p"))
                .filter_map(|name| counts.rposition_from(name, base))
                .any(|p| p > pos)
        }
        // li/dd/dt start-tag close (ordinary twin of
        // `foreign_html_close_list_item`): presence + scope + special
        // barrier pre-checked before any implied ends are generated.
        fn html_ancestor_close_list_item(
            stack: &mut Vec<String>,
            counts: &mut NameIndex,
            seqs: &mut Vec<u64>,
            base: usize,
            targets: &[&str],
            cross_blocked: &dyn Fn(&str, u64) -> bool,
            cross_special_blocked: &dyn Fn(u64) -> bool,
        ) -> bool {
            let scope_tag = if targets.contains(&"li") { "li" } else { "dd" };
            let Some(pos) = targets
                .iter()
                .filter_map(|t| counts.rposition_from(t, base))
                .max()
            else {
                return false;
            };
            if html_scope_stop_above(counts, base, scope_tag, pos)
                || cross_blocked(scope_tag, seqs[pos])
                || cross_special_blocked(seqs[pos])
                || html_special_barrier_above(counts, base, pos)
            {
                return false;
            }
            // Exclude the ENCOUNTERED dd/dt at `pos` from the implied
            // pops, not the incoming tag name (foreign twin above): the
            // incoming exclusion popped the encountered element as
            // implied and truncated through the next dd/dt below it.
            let encountered = stack[pos].clone();
            html_ancestor_pop_implied(stack, counts, seqs, base, Some(&encountered));
            let Some(pos) = targets
                .iter()
                .filter_map(|t| counts.rposition_from(t, base))
                .max()
            else {
                return false;
            };
            if html_scope_stop_above(counts, base, scope_tag, pos)
                || cross_blocked(scope_tag, seqs[pos])
                || cross_special_blocked(seqs[pos])
            {
                return false;
            }
            html_ancestor_truncate(stack, counts, seqs, pos);
            true
        }
        fn html_ancestor_close_in(
            stack: &mut Vec<String>,
            counts: &mut NameIndex,
            seqs: &mut Vec<u64>,
            base: usize,
            tag: &str,
            cross_blocked: &dyn Fn(&str, u64) -> bool,
        ) -> bool {
            // Pre-check presence + scope BEFORE generating implied
            // ends (mirrors the ordinary specific-end-tag pattern): a
            // missing or scope-blocked target mutates nothing.
            let Some(pos) = counts.rposition_from(tag, base) else {
                return false;
            };
            // Scope-bound: a scope-stop element above the target
            // (e.g. an `object` over the `p` when an `h2` start
            // auto-closes it) stops the search — truncating
            // through it would delete the scope ancestor and a
            // later pop-through would miss its blocker.
            if html_scope_stop_above(counts, base, tag, pos) || cross_blocked(tag, seqs[pos]) {
                return false;
            }
            html_ancestor_pop_implied(stack, counts, seqs, base, Some(tag));
            let Some(pos) = counts.rposition_from(tag, base) else {
                return false;
            };
            if html_scope_stop_above(counts, base, tag, pos) || cross_blocked(tag, seqs[pos]) {
                return false;
            }
            html_ancestor_truncate(stack, counts, seqs, pos);
            true
        }
        // Start-tag auto-close for the ordinary ancestor stack,
        // mirroring `foreign_html_auto_close` over the whole stack
        // above `base` (0 outside templates; the template-content
        // base inside one): `p` closed by block starts, `li` by `li`,
        // `dd`/`dt` by each other (after implied ends), a heading by a
        // heading start, `button`/`a` by themselves, option/optgroup
        // forms, select-popping starters. Returns false when the
        // token is not inserted (a second `form`, a fresh `select`
        // popping an open one).
        fn html_ancestor_auto_close(
            stack: &mut Vec<String>,
            counts: &mut NameIndex,
            seqs: &mut Vec<u64>,
            base: usize,
            eff: &str,
            quirks_mode: bool,
            form_pointer: bool,
            cross_blocked: &dyn Fn(&str, u64) -> bool,
            cross_special_blocked: &dyn Fn(u64) -> bool,
            cross_any_above: &dyn Fn(u64) -> bool,
        ) -> bool {
            const P_CLOSERS: [&str; 34] = [
                "address",
                "article",
                "aside",
                "blockquote",
                "center",
                "details",
                "dialog",
                "dir",
                "div",
                "dl",
                "fieldset",
                "figcaption",
                "figure",
                "footer",
                "form",
                "header",
                "hgroup",
                "main",
                "menu",
                "nav",
                "ol",
                "p",
                "pre",
                "listing",
                "section",
                "search",
                "summary",
                "ul",
                "hr",
                "xmp",
                "plaintext",
                "h1",
                "h2",
                "h3",
            ];
            // Second-`form` ignore (see the foreign twin): the explicit
            // form-element pointer vetoes even when no form survives on
            // this stack — other end tags popping the form do not clear it.
            if eff == "form" && (form_pointer || counts.rposition_from("form", base).is_some()) {
                return false;
            }
            // Stack-top pop (heading/option/optgroup arms) with the
            // cross-stack scope check on the top entry's seq. It must
            // also be the COMBINED current node: no entry in the other
            // stack inserted after it by seq (mirror of
            // `pop_segment_top_if` in the foreign twin).
            let pop_top_if = |stack: &mut Vec<String>,
                              counts: &mut NameIndex,
                              seqs: &mut Vec<u64>,
                              names: &[&str]| {
                if stack.len() > base {
                    if let Some(top) = stack.last().map(String::as_str) {
                        if names.contains(&top) {
                            let top = top.to_string();
                            let seq = seqs.last().copied().unwrap_or(0);
                            if !cross_blocked(&top, seq) && !cross_any_above(seq) {
                                html_ancestor_pop(stack, counts, seqs);
                            }
                        }
                    }
                }
            };
            // In-column-group (see the foreign twin): a current-node
            // colgroup is popped by any non-col content.
            if !matches!(eff, "col" | "html" | "template") && stack.len() > base {
                if stack.last().map(String::as_str) == Some("colgroup") {
                    let seq = seqs.last().copied().unwrap_or(0);
                    if !cross_any_above(seq) {
                        html_ancestor_pop(stack, counts, seqs);
                    }
                }
            }
            // In-select-in-table (see the foreign twin): table-family
            // starts pop an open select in a table context on this stack.
            if matches!(
                eff,
                "caption" | "table" | "tbody" | "tfoot" | "thead" | "tr" | "td" | "th"
            ) {
                if let Some(sel_pos) = counts.rposition_from("select", base) {
                    let sel_seq = seqs[sel_pos];
                    if !cross_any_above(sel_seq) {
                        if let Some(tab_pos) = counts.rposition_from("table", base) {
                            let tab_seq = seqs[tab_pos];
                            let template_between = ["template"].iter().any(|n| {
                                counts.rposition_from(n, base).is_some_and(|p| {
                                    let s = seqs[p];
                                    s > tab_seq && s < sel_seq
                                })
                            });
                            if tab_seq < sel_seq && !template_between {
                                html_ancestor_close_in(
                                    stack,
                                    counts,
                                    seqs,
                                    base,
                                    "select",
                                    cross_blocked,
                                );
                            }
                        }
                    }
                }
            }
            // Clear back to a table context (see the foreign twin).
            let clear_to_table_context =
                |stack: &mut Vec<String>,
                 counts: &mut NameIndex,
                 seqs: &mut Vec<u64>,
                 contexts: &[&str]| {
                    let Some(pos) = contexts
                        .iter()
                        .filter_map(|c| counts.rposition_from(c, base))
                        .max()
                    else {
                        return;
                    };
                    if cross_blocked("table", seqs[pos]) {
                        return;
                    }
                    html_ancestor_truncate(stack, counts, seqs, pos + 1);
                };
            match eff {
                "li" => {
                    html_ancestor_close_in(stack, counts, seqs, base, "p", cross_blocked);
                    html_ancestor_close_list_item(
                        stack,
                        counts,
                        seqs,
                        base,
                        &["li"],
                        cross_blocked,
                        cross_special_blocked,
                    );
                }
                "dd" | "dt" => {
                    html_ancestor_close_in(stack, counts, seqs, base, "p", cross_blocked);
                    html_ancestor_close_list_item(
                        stack,
                        counts,
                        seqs,
                        base,
                        &["dd", "dt"],
                        cross_blocked,
                        cross_special_blocked,
                    );
                }
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    html_ancestor_close_in(stack, counts, seqs, base, "p", cross_blocked);
                    pop_top_if(stack, counts, seqs, &["h1", "h2", "h3", "h4", "h5", "h6"]);
                }
                "input" | "keygen" | "textarea" | "select" => {
                    let popped =
                        html_ancestor_close_in(stack, counts, seqs, base, "select", cross_blocked);
                    if eff == "select" && popped {
                        return false;
                    }
                }
                "button" => {
                    // Close a p only when a button is in button scope
                    // (spec button-start rule); an unconditional p-close
                    // here wrongly popped p's with no button open.
                    let button_in_scope =
                        counts.rposition_from("button", base).is_some_and(|pos| {
                            !html_scope_stop_above(counts, base, "button", pos)
                                && !cross_blocked("button", seqs[pos])
                        });
                    if button_in_scope {
                        html_ancestor_close_in(stack, counts, seqs, base, "p", cross_blocked);
                    }
                    html_ancestor_close_in(stack, counts, seqs, base, "button", cross_blocked);
                }
                "a" => {
                    html_ancestor_close_in(stack, counts, seqs, base, "a", cross_blocked);
                }
                // Table modes: a cell start closes an open cell, a row
                // start closes the open cell and row, and a section
                // start closes the open cell, row, and section (the
                // in-cell / in-row / in-table-body start-tag rules).
                // Each close is scope-bound (table scope for cells)
                // and generates implied ends above its target.
                "td" | "th" => {
                    html_ancestor_close_in(stack, counts, seqs, base, "td", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "th", cross_blocked);
                    clear_to_table_context(
                        stack,
                        counts,
                        seqs,
                        &["tr", "tbody", "thead", "tfoot", "table", "template"],
                    );
                }
                "tr" => {
                    html_ancestor_close_in(stack, counts, seqs, base, "td", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "th", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "tr", cross_blocked);
                    clear_to_table_context(
                        stack,
                        counts,
                        seqs,
                        &["tbody", "thead", "tfoot", "table", "template"],
                    );
                }
                "tbody" | "thead" | "tfoot" => {
                    html_ancestor_close_in(stack, counts, seqs, base, "td", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "th", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "tr", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "tbody", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "thead", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "tfoot", cross_blocked);
                    clear_to_table_context(stack, counts, seqs, &["table", "template"]);
                }
                // Caption/colgroup/col starts close cell/row/section
                // like a section start (see the foreign twin).
                "caption" | "colgroup" | "col" => {
                    html_ancestor_close_in(stack, counts, seqs, base, "td", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "th", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "tr", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "tbody", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "thead", cross_blocked);
                    html_ancestor_close_in(stack, counts, seqs, base, "tfoot", cross_blocked);
                    clear_to_table_context(stack, counts, seqs, &["table", "template"]);
                }
                "option" => {
                    pop_top_if(stack, counts, seqs, &["option"]);
                }
                "optgroup" => {
                    pop_top_if(stack, counts, seqs, &["option"]);
                    pop_top_if(stack, counts, seqs, &["optgroup"]);
                }
                "hr" => {
                    // In-select `hr` (see the foreign twin above): pop
                    // the SELECT first, then reprocess as an in-body
                    // `hr`, closing a `p` below the select when one
                    // is in button scope there.
                    if counts.rposition_from("select", base).is_some() {
                        if html_ancestor_close_in(
                            stack,
                            counts,
                            seqs,
                            base,
                            "select",
                            cross_blocked,
                        ) {
                            html_ancestor_close_in(stack, counts, seqs, base, "p", cross_blocked);
                        }
                    } else {
                        html_ancestor_close_in(stack, counts, seqs, base, "p", cross_blocked);
                    }
                }
                // In-table nested table start (see the foreign twin):
                // pop the current table when in a table context (no
                // td/th/caption/template opened after it), then the
                // in-body p-close runs on the reprocessed token.
                "table" => {
                    let in_table_context =
                        counts.rposition_from("table", base).is_some_and(|tab_pos| {
                            let tab_seq = seqs[tab_pos];
                            !html_scope_stop_above(counts, base, "table", tab_pos)
                                && !cross_blocked("table", tab_seq)
                                && !["td", "th", "caption", "template"].iter().any(|n| {
                                    counts
                                        .rposition_from(n, base)
                                        .is_some_and(|p| seqs[p] > tab_seq)
                                })
                        });
                    if in_table_context {
                        html_ancestor_close_in(stack, counts, seqs, base, "table", cross_blocked);
                    }
                    if !quirks_mode {
                        html_ancestor_close_in(stack, counts, seqs, base, "p", cross_blocked);
                    }
                }
                _ if P_CLOSERS.contains(&eff) => {
                    html_ancestor_close_in(stack, counts, seqs, base, "p", cross_blocked);
                }
                _ => {}
            }
            true
        }
        // In-body end tag on an HTML current node (ordinary ancestor
        // stack, above `base`): specific end tags are scope-bound (a
        // per-tag scope stop above the match — e.g. the `object` in
        // `<section><div><object></div>` — ignores the token instead of
        // truncating through it and erasing the blocker), any-other end
        // tags walk and are ignored when a SPECIAL element stands above
        // the match. `template`/`br` are excluded (their own rules).
        fn handle_ordinary_html_end_tag(
            stack: &mut Vec<String>,
            counts: &mut NameIndex,
            seqs: &mut Vec<u64>,
            base: usize,
            tag: &str,
            special: &[&str],
        ) -> bool {
            const SPECIFIC: [&str; 42] = [
                "address",
                "applet",
                "article",
                "aside",
                "blockquote",
                "button",
                "center",
                "details",
                "dialog",
                "dir",
                "div",
                "dl",
                "fieldset",
                "figcaption",
                "figure",
                "footer",
                "header",
                "hgroup",
                "main",
                "marquee",
                "menu",
                "nav",
                "object",
                "ol",
                "pre",
                "listing",
                "search",
                "section",
                "summary",
                "ul",
                "form",
                "caption",
                "table",
                "td",
                "th",
                "tr",
                "tbody",
                "thead",
                "tfoot",
                "p",
                "li",
                "dd",
            ];
            if tag == "br" || tag == "template" {
                return false;
            }
            // `</body>`/`</html>` never pop the stack (in-body they only
            // switch the insertion mode), so they are excluded from the
            // any-other pop-through below as well (mirroring
            // `pop_through_html_ancestor`): a body/html ancestor on the
            // ordinary stack stays open. A stale `<head>` is likewise
            // not a pop-through target below a foreign root (handled in
            // `pop_through_html_ancestor`); here, on an HTML current
            // node, `</head>` keeps the any-other walk (it is the token
            // that legitimately pops a current head element).
            if matches!(tag, "body" | "html") {
                return false;
            }
            let is_heading = matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
            let rpos_fresh = |counts: &NameIndex, name: &str| counts.rposition_from(name, base);
            // In-select pop-through stop (mirrors `pop_through_html_ancestor`'s
            // `select_blocked` for ancestors below a foreign root): an end
            // tag naming an element BELOW an open `select` must not pop
            // through the select (`</select>` itself is exempt). Callers
            // that reach this handler without the ordinary-stack in-select
            // end gate (the foreign breakout `</p>` fallback, the template
            // twins) rely on this check to keep the select open.
            let select_blocked = |counts: &NameIndex, pos: usize| {
                !matches!(tag, "select" | "script")
                    && rpos_fresh(counts, "select").is_some_and(|sel_pos| sel_pos > pos)
            };
            // The table family (`td`/`th`/`tr`/sections, in SPECIFIC
            // above) joins via the in-cell / in-row / in-table-body
            // rules (table scope, pop through SPECIAL elements), not
            // the any-other walk below.
            if SPECIFIC.contains(&tag) || is_heading || tag == "dt" {
                let scope_blocked = |counts: &NameIndex, pos: usize| {
                    scope_stop_tags_for(tag)
                        .iter()
                        .filter_map(|stop| rpos_fresh(counts, stop))
                        .any(|stop_pos| stop_pos > pos)
                };
                if is_heading {
                    let pos = ["h1", "h2", "h3", "h4", "h5", "h6"]
                        .iter()
                        .filter_map(|h| rpos_fresh(counts, h))
                        .max();
                    let Some(pos) = pos else { return false };
                    if scope_blocked(counts, pos) || select_blocked(counts, pos) {
                        return false;
                    }
                    html_ancestor_pop_implied(stack, counts, seqs, base, None);
                    let pos = ["h1", "h2", "h3", "h4", "h5", "h6"]
                        .iter()
                        .filter_map(|h| rpos_fresh(counts, h))
                        .max();
                    if let Some(pos) = pos {
                        if scope_blocked(counts, pos) {
                            return false;
                        }
                        html_ancestor_truncate(stack, counts, seqs, pos);
                        return true;
                    }
                    return false;
                }
                let Some(pos) = rpos_fresh(counts, tag) else {
                    return false;
                };
                if scope_blocked(counts, pos) || select_blocked(counts, pos) {
                    return false;
                }
                let exclude = if matches!(tag, "li" | "dd" | "dt" | "p" | "button") {
                    Some(tag)
                } else {
                    None
                };
                html_ancestor_pop_implied(stack, counts, seqs, base, exclude);
                let Some(pos) = rpos_fresh(counts, tag) else {
                    return false;
                };
                if scope_blocked(counts, pos) {
                    return false;
                }
                if tag == "form" {
                    // In-body `</form>` removes the form node only
                    // (elements above it stay open) — no truncation.
                    html_ancestor_remove(stack, counts, seqs, pos);
                    return true;
                }
                html_ancestor_truncate(stack, counts, seqs, pos);
                return true;
            }
            // Any-other: ignored through a SPECIAL element above match.
            let Some(pos) = rpos_fresh(counts, tag) else {
                return false;
            };
            // A script end tag pops the script element even in-select:
            // the in-select callers exempt `script` from their end-tag
            // gate, and here it pops through to the script node
            // regardless of a SPECIAL `select` above it — leaving
            // it open would block a later `</select>` (script is
            // SPECIAL above the select match).
            if tag == "script" {
                html_ancestor_truncate(stack, counts, seqs, pos);
                return true;
            }
            if select_blocked(counts, pos)
                || special
                    .iter()
                    .any(|name| counts.rposition_from(name, pos + 1).is_some())
            {
                return false;
            }
            html_ancestor_pop_implied(stack, counts, seqs, base, Some(tag));
            let Some(pos) = rpos_fresh(counts, tag) else {
                return false;
            };
            html_ancestor_truncate(stack, counts, seqs, pos);
            true
        }
        // In-body pop-through for an end tag naming an HTML ancestor
        // BELOW the current SVG/MathML root: the segment handler found
        // no match in the current root's segment, but the spec searches
        // the whole stack of open elements — a `</div>` inside
        // `<svg><g>` (or inside a nested root above a foreignObject div)
        // pops implied ends and then everything up to and including the
        // ancestor, foreign root(s) included, after which the marker
        // script following it is on an HTML current node again. Ignoring
        // the token (the old behaviour) left the foreign root open and
        // the real marker inert. Scope stops gate the search: an
        // integration-point foreign element inserted after the ancestor
        // (foreignObject/desc/title, MathML text integration points,
        // html annotation-xml — kind != 0) or a scope-list HTML element
        // above it ends the search. Returns true when popped through.
        #[allow(clippy::too_many_arguments)]
        fn pop_through_html_ancestor(
            html_ancestor_stack: &mut Vec<String>,
            html_ancestor_counts: &mut NameIndex,
            html_ancestor_seqs: &mut Vec<u64>,
            foreign_html_stack: &mut ForeignHtmlStack,
            foreign_stack: &mut Vec<String>,
            foreign_counts: &mut NameIndex,
            foreign_elem_stack: &mut Vec<(String, u8, String)>,
            foreign_elem_counts: &mut NameIndex,
            foreign_elem_integration: &mut Vec<usize>,
            tag: &str,
        ) -> bool {
            let depth = foreign_stack.len();
            if depth == 0 {
                return false;
            }
            // `</body>`/`</html>` never pop the stack (in-body they only
            // switch the insertion mode), and a stale `<head>` leftover
            // is likewise not a pop-through target: exclude all three
            // from any-other pop-through here.
            if matches!(tag, "body" | "html" | "head") {
                return false;
            }
            // Heading end tags pop through ANY heading ancestor.
            const HEADINGS: [&str; 6] = ["h1", "h2", "h3", "h4", "h5", "h6"];
            let is_heading = HEADINGS.contains(&tag);
            // Any-other end tags (not in the specific list, and not the
            // `p` breakout rule) reprocess in-body here too: the spec
            // walk stops at a SPECIAL element above the match instead
            // of popping through it (checked per branch below), and
            // otherwise pops through the named ancestor, foreign root
            // included (`<span><svg><g></span>`).
            // `</td>`/`</th>` are in-cell end tags, not any-other: they
            // pop through intervening SPECIAL elements (the in-cell rule
            // generates implied ends and pops the cell), so the
            // any-other SPECIAL block below must not stop them.
            let is_any_other = !IN_BODY_ANCESTOR_END_TAGS.contains(&tag)
                && tag != "p"
                && tag != "td"
                && tag != "th";
            // Ancestor inside foreign content (outer segment): pop
            // through it, removing the nested root(s) and foreign
            // elements inserted after it. Every query here is indexed
            // (per-name positions, integration-point positions,
            // scope-stop positions), so a FAILED pop-through over a
            // deep foreign stack costs O(log n), not a rescan.
            let idx_opt = if is_heading {
                HEADINGS
                    .iter()
                    .filter_map(|h| foreign_html_stack.rposition_below(h, depth))
                    .max()
            } else {
                foreign_html_stack.rposition_below(tag, depth)
            };
            if let Some(idx) = idx_opt {
                let elem_base = foreign_html_stack.elem_lens[idx];
                // A foreign element with this name inserted after
                // the ancestor sits above it: it matches first.
                let foreign_above = foreign_elem_counts
                    .rposition(tag)
                    .is_some_and(|pos| pos >= elem_base);
                // Scope stops above the segment ancestor, UNIFIED
                // across both HTML stacks in ancestry order: an
                // integration point at/after `elem_base`, a scope-stop
                // in the foreign HTML stack above the ancestor, or a
                // scope-stop in the ORDINARY stack inserted after it.
                // The ordinary check matters for depth-0 ancestors
                // (breakout elements live in the foreign HTML stack at
                // depth 0 while later ordinary ancestors stack above
                // them in the other stack) — stack-local checks missed
                // those blockers entirely.
                // Foreign scope stops (default list) block every scope
                // except table scope, whose list has no foreign stops.
                let integration_above = !matches!(
                    tag,
                    "table" | "td" | "th" | "tr" | "tbody" | "thead" | "tfoot"
                ) && foreign_elem_integration
                    .partition_point(|&p| p < elem_base)
                    < foreign_elem_integration.len();
                let target_seq = foreign_html_stack.seq_at(idx);
                let ordinary_stop_above = scope_stop_tags_for(tag)
                    .iter()
                    .filter_map(|stop| html_ancestor_counts.rposition(stop))
                    .any(|stop_pos| html_ancestor_seqs[stop_pos] > target_seq);
                // Any-other walk: a SPECIAL element anywhere above the
                // match (foreign segment(s) or the ordinary stack
                // inserted after it) ends the search ignored.
                let special_blocked = is_any_other
                    && (SPECIAL_HTML_TAGS
                        .iter()
                        .any(|name| foreign_html_stack.has_name_after(idx, name))
                        || SPECIAL_HTML_TAGS.iter().any(|name| {
                            html_ancestor_counts
                                .rposition(name)
                                .is_some_and(|stop_pos| html_ancestor_seqs[stop_pos] > target_seq)
                        }));
                let scope_stopped = integration_above
                    || foreign_html_stack.scope_stop_above_for(tag, idx)
                    || ordinary_stop_above;
                // Pop-through stops at an open `select` inserted after
                // the target (in either HTML stack, by ancestry seq):
                // an end tag naming an ancestor below a select must not
                // pop through the select (the select's own end tag is
                // exempt — it closes the select itself).
                let select_blocked = tag != "select"
                    && (foreign_html_stack.has_name_seq_gt("select", target_seq)
                        || html_ancestor_counts
                            .rposition("select")
                            .is_some_and(|p| html_ancestor_seqs[p] > target_seq));
                if !foreign_above && !scope_stopped && !special_blocked && !select_blocked {
                    if tag == "form" {
                        // `</form>` removes the form node only: foreign
                        // content (and everything above the form) stays
                        // open — no pop-through truncation in this branch.
                        foreign_html_stack.remove_entry(idx);
                        return true;
                    }
                    let ancestor_depth = foreign_html_stack.depths[idx];
                    // Cross-stack truncation BY SEQ: entries in either
                    // HTML stack inserted after the target (seq >
                    // target) leave with it — an ordinary_stack entry
                    // above it would otherwise linger as a phantom,
                    // later poppable ancestor.
                    let keep_fh = foreign_html_stack.seqs.partition_point(|&s| s < target_seq);
                    foreign_html_stack.truncate(keep_fh);
                    let keep_ord = html_ancestor_seqs.partition_point(|&s| s < target_seq);
                    html_ancestor_truncate(
                        html_ancestor_stack,
                        html_ancestor_counts,
                        html_ancestor_seqs,
                        keep_ord,
                    );
                    foreign_elem_truncate(
                        foreign_elem_stack,
                        foreign_elem_counts,
                        foreign_elem_integration,
                        elem_base.min(foreign_elem_stack.len()),
                    );
                    foreign_stack_truncate(foreign_stack, foreign_counts, ancestor_depth);
                    return true;
                }
                return false;
            }
            // Ordinary HTML ancestor below every foreign root: every
            // open foreign element sits above it, so a foreign element
            // with the SAME name matches first and blocks the search
            // (the `</g>` in `<g><svg><g>` pops only the inner foreign
            // `g`), and a default-scope foreign stop blocks every
            // scope except table scope. Scope stops are checked below
            // by ancestry seq (a depth-0 foreign scope-stop inserted
            // BEFORE this target sits below it and must not block).
            let foreign_same_name = if is_heading {
                HEADINGS.iter().any(|h| foreign_elem_counts.contains_key(h))
            } else {
                foreign_elem_counts.contains_key(tag)
            };
            if foreign_same_name {
                return false;
            }
            let pos_opt = if is_heading {
                HEADINGS
                    .iter()
                    .filter_map(|h| html_ancestor_counts.rposition(h))
                    .max()
            } else {
                html_ancestor_counts.rposition(tag)
            };
            let Some(pos) = pos_opt else {
                return false;
            };
            // Scope stops across BOTH stacks in ancestry order: a
            // scope-list element in the ordinary ancestor stack ABOVE
            // the target (e.g. the `object` in
            // `<div><object><svg></div>`), or a foreign-stack
            // scope-stop inserted after the target (a depth-0 breakout
            // scope element above it), blocks the pop-through. A
            // foreign scope-stop inserted BEFORE the target sits below
            // it and does not block (seq comparison, not stack-local
            // presence).
            let target_seq = html_ancestor_seqs[pos];
            // Any-other walk: a SPECIAL element above the match (in the
            // foreign HTML stack inserted after it, or in the ordinary
            // stack above it) ends the search ignored.
            let special_blocked = is_any_other
                && (SPECIAL_HTML_TAGS
                    .iter()
                    .any(|name| foreign_html_stack.has_name_seq_gt(name, target_seq))
                    || SPECIAL_HTML_TAGS
                        .iter()
                        .any(|name| html_ancestor_counts.rposition_from(name, pos + 1).is_some()));
            // Pop-through stops at an open `select` above the target
            // (ordinary stack above it, or a foreign-stack select
            // inserted after it by ancestry seq); `</select>` itself
            // is exempt.
            let select_blocked = tag != "select"
                && (html_ancestor_counts
                    .rposition_from("select", pos + 1)
                    .is_some()
                    || foreign_html_stack.has_name_seq_gt("select", target_seq));
            if select_blocked
                || special_blocked
                || (!matches!(
                    tag,
                    "table" | "td" | "th" | "tr" | "tbody" | "thead" | "tfoot"
                ) && !foreign_elem_integration.is_empty())
                || foreign_html_stack.has_scope_stop_seq_gt_for(tag, target_seq)
                || scope_stop_tags_for(tag)
                    .iter()
                    .filter_map(|stop| html_ancestor_counts.rposition(stop))
                    .any(|stop_pos| stop_pos > pos)
            {
                return false;
            }
            if tag == "form" {
                // `</form>` removes the form node only: the foreign
                // content above it (roots and elements) stays open —
                // truncating here would wrongly strand the scanner on
                // an HTML current node for the following marker.
                html_ancestor_remove(
                    html_ancestor_stack,
                    html_ancestor_counts,
                    html_ancestor_seqs,
                    pos,
                );
                return true;
            }
            html_ancestor_truncate(
                html_ancestor_stack,
                html_ancestor_counts,
                html_ancestor_seqs,
                pos,
            );
            // Cross-stack truncation BY SEQ: foreign HTML entries
            // inserted BEFORE the target (seq < target) survive;
            // entries after it leave with it.
            let keep_fh = foreign_html_stack.seqs.partition_point(|&s| s < target_seq);
            foreign_html_stack.truncate(keep_fh);
            foreign_elem_truncate(
                foreign_elem_stack,
                foreign_elem_counts,
                foreign_elem_integration,
                0,
            );
            foreign_stack_truncate(foreign_stack, foreign_counts, 0);
            true
        }
        // Breakout start tags: in foreign content (current node not an
        // integration point) these are processed as HTML tokens, becoming
        // HTML elements below the integration point.
        const BREAKOUT_TAGS: [&str; 44] = [
            "b",
            "big",
            "blockquote",
            "body",
            "br",
            "center",
            "code",
            "dd",
            "div",
            "dl",
            "dt",
            "em",
            "embed",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "head",
            "hr",
            "i",
            "img",
            "li",
            "listing",
            "menu",
            "meta",
            "nobr",
            "ol",
            "p",
            "pre",
            "ruby",
            "s",
            "small",
            "span",
            "strong",
            "strike",
            "sub",
            "sup",
            "table",
            "tt",
            "u",
            "ul",
            "var",
        ];
        // Void HTML elements: never left open as the current node (a void
        // special inside foreign content pops immediately).
        const VOID_HTML_TAGS: [&str; 18] = [
            "area", "base", "basefont", "bgsound", "br", "col", "embed", "frame", "hr", "img",
            "input", "keygen", "link", "meta", "param", "source", "track", "wbr",
        ];
        // Table-part start tags: in-body they are ignored unless a
        // table (or template, whose insertion modes reset to in-table
        // for them) element is open — a stray `<td>`/`<tr>`/… outside
        // that context must not be pushed as an ordinary ancestor.
        const TABLE_PART_TAGS: [&str; 8] = [
            "caption", "colgroup", "tbody", "td", "tfoot", "th", "thead", "tr",
        ];
        // Frameset context (bounded model per spec's "in frameset" /
        // "after frameset" insertion modes, where a script start tag is an
        // ignored token): latched by a `<frameset>` start tag in the main
        // scanner and never cleared — content after a frameset document's
        // frameset is still frameset-context content for script purposes.
        let mut frameset_context = false;
        // The parser's frameset-ok flag: starts "ok", is set "not ok" by
        // non-whitespace text and by most HTML start tags processed in
        // body (head-content tags are exempt), and gates the frameset
        // latch — a `<frameset>` token seen while not-ok is IGNORED
        // (never latches, never inserted). Foreign-content tokens that
        // are processed as foreign elements do not touch it.
        let mut frameset_ok = true;
        // Whether the body element has been inserted (implicitly or by an
        // explicit `<body>` token): the frameset-ok flag resets to "ok"
        // when the body element is inserted IMPLICITLY (the first
        // in-body token that is not head content / a frameset), so a
        // not-ok set by a head-mode token (e.g. `template`) does not carry
        // past implicit body creation.
        let mut body_inserted = false;
        // The form element pointer: set when a form element is inserted
        // (including an in-table form, which is popped immediately), and
        // cleared only by a `</form>` end tag processed in-body. Other
        // end tags that pop the form element off the stack leave the
        // pointer set, so a later `<form>` start is still ignored.
        let mut form_pointer = false;
        // Template-contents form pointer: the template scanner's
        // twin of the main pointer, threaded into its auto-close
        // calls instead of a constant `false`. Set when a form is
        // pushed inside the template, cleared only by an in-template
        // `</form>` processed in-body (other in-template end tags
        // that pop the form leave it set, so a later in-template
        // `<form>` is still ignored). Reset when a template opens
        // and when the outermost template closes.
        let mut template_form_pointer = false;
        let mut in_cdata = false;
        // Consecutive `]` run length (capped at 2) inside a CDATA section:
        // the section-end state machine (`]]>` closes only after at least
        // two consecutive brackets), not a substring search.
        let mut cdata_brackets = 0usize;
        let mut in_tag = false;
        let mut tag_closing = false;
        let mut tag_name = String::new();
        // Start offset of the tag currently being scanned in `in_tag`
        // (the `<'` position): the marker's script start tag is reported
        // from the main forward scanner state (comment/tag/rawtext aware)
        // rather than re-derived by a backward search.
        let mut cur_tag_start = 0usize;
        let mut scanner = TagAttrScanner::default();
        // Raw-text state: the end-tag prefix (`</script` …) that closes it, the tag
        // name, script-data escape state (0 plain, 1 `<!--`-escaped, 2 double-escaped
        // after a nested `<script` inside escaped data), and template nesting depth.
        let mut raw_end: Vec<u8> = Vec::new();
        let mut raw_tag = String::new();
        let mut script_escape = 0u8;
        let mut template_depth = 0usize;
        // Foreign-stack sizes when the current (outermost) template opened:
        // the `</template>` foreign end-tag walk only considers foreign
        // elements opened INSIDE the template (above the HTML template
        // element on the open-element stack).
        let mut template_foreign_base = 0usize;
        let mut template_root_base = 0usize;
        // `html_ancestor_stack` length just after the outermost
        // `<template>` element itself was pushed: end tags and
        // auto-close searches inside the template contents must not
        // reach below this boundary (a pre-template ancestor is not
        // closable from inside the template).
        let mut template_html_base = 0usize;
        // Ancestry seq of the outermost `<template>` element itself
        // (the `ancestry_seq` value its push just took): the depth-1
        // `</template>` foreign-stack truncation keeps every entry
        // with seq <= this (opened before/outside the template).
        let mut template_open_seq: u64 = 0;
        // Previous `template_html_base` values for NESTED templates
        // (HTML-node starts inside template contents): each nested
        // `<template>` pushes a scope marker (`template` onto the
        // ordinary ancestor stack) and updates the boundary, so an
        // end tag inside the nested template cannot truncate elements
        // opened in the OUTER template contents (or below it).
        // Unified nested-template marker stack: each nested
        // `<template>` records WHICH stack its marker lives on
        // (ordinary ancestor stack, with the previous boundary, or
        // the foreign HTML stack, with the marker index), so a close
        // pops only the matching stack's marker. (Separate stacks +
        // popping both on every close let alternating ordinary/
        // foreign nested templates prematurely pop the outer marker.)
        enum TemplateMarker {
            // Previous HTML base, plus the foreign-stack lengths when
            // the nested template opened: closing the inner template
            // pops THROUGH every foreign entry opened inside it (the
            // depth-1 close truncates all three foreign stacks to
            // their template-open bases the same way), so a nested
            // close must restore all of them, not just the ordinary
            // ancestor marker.
            Html(usize, usize, usize, usize),
            Foreign(usize),
        }
        let mut template_marker_stack: Vec<TemplateMarker> = Vec::new();
        macro_rules! push_nested_template_marker {
            () => {{
                template_marker_stack.push(TemplateMarker::Html(
                    template_html_base,
                    foreign_elem_stack.len(),
                    foreign_stack.len(),
                    foreign_html_stack.open.len(),
                ));
                html_ancestor_push(
                    &mut html_ancestor_stack,
                    &mut html_ancestor_counts,
                    &mut html_ancestor_seqs,
                    &mut ancestry_seq,
                    "template".to_string(),
                );
                template_html_base = html_ancestor_stack.len();
            }};
        }
        macro_rules! pop_nested_template_marker {
            () => {{
                if let Some(marker) = template_marker_stack.pop() {
                    match marker {
                        TemplateMarker::Html(
                            prev_base,
                            foreign_elem_base,
                            foreign_root_base,
                            foreign_html_base,
                        ) => {
                            let marker_len = template_html_base.min(html_ancestor_stack.len());
                            if marker_len > 0
                                && html_ancestor_stack.get(marker_len - 1).map(String::as_str)
                                    == Some("template")
                            {
                                html_ancestor_truncate(
                                    &mut html_ancestor_stack,
                                    &mut html_ancestor_counts,
                                    &mut html_ancestor_seqs,
                                    marker_len - 1,
                                );
                                // Pop through the foreign entries opened
                                // inside the inner template too: without
                                // this, `</template>` at depth > 1 left
                                // foreign elements/roots (and HTML
                                // elements inside them) open past the
                                // inner template's close, so following
                                // tokens were still judged as inside
                                // that foreign content. (Gated on the
                                // template entry still being present:
                                // on a desync the recorded bases are
                                // stale and must not eat outer entries
                                // opened after the inner close.)
                                let keep_elem = foreign_elem_base.min(foreign_elem_stack.len());
                                let keep_root = foreign_root_base.min(foreign_stack.len());
                                let keep_html =
                                    foreign_html_base.min(foreign_html_stack.open.len());
                                foreign_elem_truncate(
                                    &mut foreign_elem_stack,
                                    &mut foreign_elem_counts,
                                    &mut foreign_elem_integration,
                                    keep_elem,
                                );
                                foreign_stack_truncate(
                                    &mut foreign_stack,
                                    &mut foreign_counts,
                                    keep_root,
                                );
                                foreign_html_stack.truncate(keep_html);
                            }
                            template_html_base = prev_base.min(html_ancestor_stack.len());
                        }
                        TemplateMarker::Foreign(mpos) => {
                            if mpos < foreign_html_stack.open.len()
                                && foreign_html_stack.open[mpos] == "template"
                            {
                                // The marker entry recorded the
                                // foreign-element/root lengths when the
                                // nested template opened: pop through
                                // foreign entries opened inside it as
                                // well (mirror of the Html arm above).
                                let elem_base = foreign_html_stack.elem_lens[mpos];
                                let root_base = foreign_html_stack.depths[mpos];
                                foreign_html_stack.truncate(mpos);
                                let keep_elem = elem_base.min(foreign_elem_stack.len());
                                let keep_root = root_base.min(foreign_stack.len());
                                foreign_elem_truncate(
                                    &mut foreign_elem_stack,
                                    &mut foreign_elem_counts,
                                    &mut foreign_elem_integration,
                                    keep_elem,
                                );
                                foreign_stack_truncate(
                                    &mut foreign_stack,
                                    &mut foreign_counts,
                                    keep_root,
                                );
                            }
                        }
                    }
                }
            }};
        }
        // Nested contexts INSIDE template contents: a script/style element or a
        // comment within a template has its own raw/comment state (a literal
        // `</template>` inside such a script's text must not close the template).
        let mut template_nested = String::new();
        // Precomputed `</{template_nested}` needle for the current nested
        // raw-text element, keyed by the element name it was built for:
        // rebuilt once when the nested element changes, compared as a
        // slice per byte (the old per-byte `format!` allocated on every
        // byte of a multi-MiB raw-text element inside a template).
        let mut template_nested_needle: Vec<u8> = Vec::new();
        let mut template_nested_needle_for: String = String::new();
        let mut template_in_comment = false;
        let mut template_in_bogus_comment = false;
        let mut template_bogus_is_doctype = false;
        let mut template_bogus_doctype_quote: Option<u8> = None;
        let mut template_bogus_doctype_phase: u8 = 0;
        let mut template_script_escape = 0u8;
        let end_tag_at = |i: usize, prefix: &[u8]| -> bool { html_tag_at(lower_bytes, i, prefix) };
        // Skip the remainder of a tag (attributes through the closing `>`,
        // quoted values respected) starting at `from`; returns the index
        // just past `>` (or `limit` if the tag never closes within the scan).
        // Used for nested end tags inside templates: a quoted `</template>`
        // in an end tag's attributes is attribute text, not a close.
        let skip_tag_tail = |from: usize| -> usize {
            let mut sc = TagAttrScanner::default();
            let mut k = from;
            while k < limit {
                let done = sc.feed(lower_bytes[k]);
                k += 1;
                if done {
                    break;
                }
            }
            k
        };
        // Minimal attribute extraction over one tag segment: structure
        // and attribute NAMES come from the LOWERCASED source (names are
        // lowercased only), while attribute VALUES are decoded from the
        // ORIGINAL-case source at the same byte offsets (the ASCII
        // lowercase copy is length-preserving). Decoding values from the
        // lowercased copy would turn non-references like `&SOL;`/`&PLUS;`
        // into the `&sol;`/`&plus;` spellings and misclassify e.g. an
        // `annotation-xml` encoding as an HTML integration point.
        // Used only for the conditional rules — `font` breakout needs a
        // color/face/size attribute, `annotation-xml` integration needs
        // an HTML `encoding`. Quoted values are respected so a lookalike
        // name inside a value never counts.
        fn tag_attrs(seg: &[u8], seg_orig: &[u8]) -> Vec<(String, String)> {
            fn is_ws(b: u8) -> bool {
                matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0C)
            }
            let mut i = 0usize;
            if seg.get(0) == Some(&b'<') {
                i = 1;
            }
            if seg.get(i) == Some(&b'/') {
                i += 1;
            }
            while i < seg.len() && !is_ws(seg[i]) && seg[i] != b'>' && seg[i] != b'/' {
                i += 1;
            }
            let mut out = Vec::new();
            loop {
                while i < seg.len() && (is_ws(seg[i]) || seg[i] == b'/') {
                    i += 1;
                }
                if i >= seg.len() || seg[i] == b'>' {
                    break;
                }
                let name_start = i;
                // Before-attribute-name state: a leading `=` (parse
                // error) STARTS the attribute name — it becomes the
                // name's first character instead of an empty name whose
                // "value" assignment would swallow the next attribute
                // (`<font = color=…>` keeps `color` parseable). A
                // following `=` still ends the name and opens the value.
                if seg.get(i) == Some(&b'=') {
                    i += 1;
                }
                while i < seg.len()
                    && !is_ws(seg[i])
                    && seg[i] != b'='
                    && seg[i] != b'>'
                    && seg[i] != b'/'
                {
                    i += 1;
                }
                let name = String::from_utf8_lossy(&seg[name_start..i]).into_owned();
                while i < seg.len() && is_ws(seg[i]) {
                    i += 1;
                }
                let mut value = String::new();
                if seg.get(i) == Some(&b'=') {
                    i += 1;
                    while i < seg.len() && is_ws(seg[i]) {
                        i += 1;
                    }
                    match seg.get(i) {
                        Some(q @ (b'"' | b'\'')) => {
                            let q = *q;
                            i += 1;
                            let vstart = i;
                            while i < seg.len() && seg[i] != q {
                                i += 1;
                            }
                            value = String::from_utf8_lossy(
                                seg_orig.get(vstart..i).unwrap_or(&seg[vstart..i]),
                            )
                            .into_owned();
                            if i < seg.len() {
                                i += 1;
                            }
                        }
                        _ => {
                            let vstart = i;
                            while i < seg.len() && !is_ws(seg[i]) && seg[i] != b'>' {
                                i += 1;
                            }
                            value = String::from_utf8_lossy(
                                seg_orig.get(vstart..i).unwrap_or(&seg[vstart..i]),
                            )
                            .into_owned();
                        }
                    }
                }
                if !name.is_empty() {
                    out.push((name, decode_attr_char_refs(&value)));
                }
            }
            out
        }
        // Verdict for each candidate the scan has reached (`targets[next] <= i`
        // at a loop top, i.e. the scanner state after consuming every byte
        // before the candidate — the same state the per-candidate scan
        // verdicted with). The marker must sit inside the script start tag
        // as the value of its (first) `id` attribute: the state machine
        // knows which attribute the current value belongs to, so a quote
        // that merely precedes the marker (e.g. the closing quote of a prior
        // attribute whose quoted value ends with a literal `id=`) is never
        // misread as the id value's opening quote. In a quoted value the
        // preceding byte must be that value's own opening quote; in
        // expecting/unquoted state the value must be the first `id` with no
        // earlier `id` attribute in the tag. A `<script>` whose current node
        // is a PLAIN foreign element (svg/math) is a foreign element, not an
        // HTML script element: never a marker carrier. On an HTML current
        // node — top-level, below an HTML element inside foreign content, or
        // at an integration point, where the script token is processed as
        // HTML — it IS an HTML script element and can carry the marker. The
        // same holds in frameset context (script tokens are ignored there).
        // On a hit, report the script tag's start as tracked by this forward
        // scan (comment/rawtext/template state included), so callers never
        // re-derive it with a state-free backward search.
        macro_rules! record_due {
            () => {{
                while next_target < targets.len() && targets[next_target] <= i {
                    let at = targets[next_target];
                    let value_is_first_id = scanner.value_attr == "id" && scanner.id_count == 1;
                    let quote_ok = match scanner.state {
                        TagAttrState::QuotedValue(q) => {
                            value_is_first_id
                                && !scanner.value_starts_with_eq
                                && at > 0
                                && lower_bytes[at - 1] == q
                        }
                        // A value that itself begins with `=` (doubled
                        // `id==`): the marker text is mid-value, never
                        // the value start, even unquoted or after the
                        // would-be opening quote that is really data.
                        _ => value_is_first_id && !scanner.value_starts_with_eq,
                    };
                    let current_node_is_html = foreign_stack.is_empty()
                        || foreign_html_stack.has_depth(foreign_stack.len())
                        || foreign_elem_stack.last().is_some_and(|(_, k, _)| *k != 0);
                    results.push(
                        if in_tag
                            && tag_name == "script"
                            && !tag_closing
                            && current_node_is_html
                            && !frameset_context
                            && quote_ok
                        {
                            Some(cur_tag_start)
                        } else {
                            None
                        },
                    );
                    next_target += 1;
                }
            }};
        }
        // In-column-group character rule: a non-whitespace character
        // token while a colgroup is the combined current node pops the
        // colgroup (then reprocesses in-table); whitespace stays.
        macro_rules! pop_current_colgroup_for_text {
            () => {{
                let ord_seq = html_ancestor_seqs.last().copied();
                let fh_seq = foreign_html_stack.seqs.last().copied();
                let ord_is_top = match (ord_seq, fh_seq) {
                    (Some(o), Some(f)) => o > f,
                    (Some(_), None) => true,
                    _ => false,
                };
                if ord_is_top {
                    if html_ancestor_stack.last().map(String::as_str) == Some("colgroup") {
                        html_ancestor_pop(
                            &mut html_ancestor_stack,
                            &mut html_ancestor_counts,
                            &mut html_ancestor_seqs,
                        );
                    }
                } else if fh_seq.is_some()
                    && foreign_html_stack.open.last().map(String::as_str) == Some("colgroup")
                {
                    foreign_html_stack.pop_entry();
                }
            }};
        }
        while i < limit {
            record_due!();
            let window = &lower_bytes[i..];
            if in_cdata {
                // Foreign-content CDATA (`<![CDATA[ … ]]>` in SVG/MathML): the
                // contents are character data, so a spelled-out script tag or
                // marker inside is never markup. Section-end state machine:
                // a run of at least two `]` followed by `>` closes (`]]]>`
                // closes at the `>` with the extra bracket as data; a single
                // `]` or a `]` run followed by data does not).
                // Character data here clears frameset-ok like ordinary
                // foreign text (non-whitespace sets it "not ok"), but a
                // CDATA section inside TEMPLATE contents (entered from
                // the template scanner, `template_depth > 0`) is inert
                // template text, not body content: it must not latch
                // `body_inserted`, or the first real in-body token after
                // the template would skip the implicit-body frameset-ok
                // reset (mirroring ordinary template text below, which
                // touches neither flag). A
                // mid-document U+FEFF is an ordinary character token here
                // (only a LEADING BOM is skipped by the decoder, stripped
                // in `parse_browse_page`), so its bytes clear the flag via
                // the default arm below; NUL data is ignored for the
                // flag, as in ordinary text.
                match lower_bytes[i] {
                    b']' => {
                        // A `]` run already at the terminator length
                        // makes THIS bracket surplus character data
                        // (the `]]>` terminator pair itself emits no
                        // character token): surplus brackets are
                        // non-whitespace text and clear frameset-ok
                        // exactly like the default arm below. Brackets
                        // still in the candidate terminator run emit
                        // nothing yet — if a non-`>` byte follows, that
                        // byte's default-arm handling clears the flag.
                        if cdata_brackets >= 2 {
                            if template_depth == 0 {
                                body_inserted = true;
                            }
                            frameset_ok = false;
                        }
                        cdata_brackets = (cdata_brackets + 1).min(2);
                        i += 1;
                    }
                    b'>' if cdata_brackets >= 2 => {
                        in_cdata = false;
                        cdata_brackets = 0;
                        i += 1;
                    }
                    _ => {
                        cdata_brackets = 0;
                        if !matches!(lower_bytes[i], b' ' | b'\t' | b'\n' | 0x0C | b'\r' | 0x00) {
                            if template_depth == 0 {
                                body_inserted = true;
                            }
                            frameset_ok = false;
                        }
                        i += 1;
                    }
                }
                continue;
            }
            if in_bogus_comment {
                // Bogus comment (`<!…`, `<?…`, HTML-namespace `<![CDATA[`):
                // consumed up to and including the first `>` — in a
                // DOCTYPE declaration the PUBLIC/SYSTEM keyword and a
                // quoted identifier are consumed first, but a `>` inside
                // the quotes abruptly emits the DOCTYPE there too
                // (see `doctype_scan_byte`). A `<?…` construct ends at
                // that first `>` as well (bogus-comment and PI data
                // states alike), never only at `?>`.
                let b = lower_bytes[i];
                if bogus_is_doctype {
                    if doctype_scan_byte(&mut bogus_doctype_phase, &mut bogus_doctype_quote, b) {
                        in_bogus_comment = false;
                        bogus_is_doctype = false;
                    }
                } else if b == b'>' {
                    in_bogus_comment = false;
                }
                i += 1;
                continue;
            }
            if in_comment {
                // `-->` closes; `--!>` is the incorrectly-closed form and
                // also closes (abrupt `<!-->`/`<!--->` are handled where the
                // comment opens, below).
                if window.starts_with(b"-->") {
                    in_comment = false;
                    i += 3;
                } else if window.starts_with(b"--!>") {
                    in_comment = false;
                    i += 4;
                } else {
                    i += 1;
                }
                continue;
            }
            if !raw_end.is_empty() {
                if raw_tag == "plaintext" {
                    // `<plaintext>` swallows the rest of the document as text.
                    i += 1;
                    continue;
                }
                if raw_tag == "template" {
                    if template_in_bogus_comment {
                        let b = lower_bytes[i];
                        if template_bogus_is_doctype {
                            if doctype_scan_byte(
                                &mut template_bogus_doctype_phase,
                                &mut template_bogus_doctype_quote,
                                b,
                            ) {
                                template_in_bogus_comment = false;
                                template_bogus_is_doctype = false;
                            }
                        } else if b == b'>' {
                            // First `>` ends it — `<?…` included (see the
                            // main scanner's bogus-comment note).
                            template_in_bogus_comment = false;
                        }
                        i += 1;
                        continue;
                    }
                    if template_in_comment {
                        if window.starts_with(b"-->") {
                            template_in_comment = false;
                            i += 3;
                        } else if window.starts_with(b"--!>") {
                            template_in_comment = false;
                            i += 4;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if template_nested == "script" {
                        if template_script_escape == 1 && end_tag_at(i, b"<script") {
                            template_script_escape = 2;
                            i += 7;
                            continue;
                        }
                        if end_tag_at(i, b"</script") {
                            if template_script_escape == 2 {
                                // Double-escaped `</script`: this end tag is
                                // script DATA, not a tag token — re-enter the
                                // single-escaped state WITHOUT consuming the
                                // tag tail, so the delimiter after the name
                                // is re-consumed in escaped data (mirroring
                                // the main scanner and the dash-state rules:
                                // a following `-->` then exits to plain via
                                // the escaped dash-dash check below, and a
                                // quoted `>` in the would-be attributes stays
                                // data instead of being skipped as a tail).
                                template_script_escape = 1;
                                i += b"</script".len();
                                continue;
                            }
                            let after = skip_tag_tail(i + b"</script".len());
                            template_nested.clear();
                            template_script_escape = 0;
                            i = after;
                            continue;
                        }
                        // Abrupt comment closings in script data return to
                        // PLAIN script data (dash-dash state on `>`), they
                        // do not enter the escaped state.
                        if template_script_escape == 0 && window.starts_with(b"<!-->") {
                            i += 5;
                            continue;
                        }
                        if template_script_escape == 0 && window.starts_with(b"<!--->") {
                            i += 6;
                            continue;
                        }
                        if template_script_escape == 0 && window.starts_with(b"<!--") {
                            template_script_escape = 1;
                            i += 4;
                            continue;
                        }
                        // No `--!>` exit here: per WHATWG §13.2.5.22/29 the
                        // escaped and double-escaped dash-dash states have
                        // no `!` transition — `!` is ordinary escaped data
                        // (anything-else → back to the escaped/double-
                        // escaped state, reconsume), so `--!>` stays in the
                        // current escape state; only `-->` (`>` in the
                        // dash-dash state) returns to plain script data.
                        if template_script_escape > 0 && window.starts_with(b"-->") {
                            template_script_escape = 0;
                            i += 3;
                            continue;
                        }
                        i += 1;
                        continue;
                    }
                    if !template_nested.is_empty() && template_nested != "script" {
                        // Nested raw-text/RCDATA element inside the template
                        // (style, textarea, title, xmp, iframe, noembed,
                        // noframes, noscript): only its own end tag leaves it
                        // — a `</template>` spelled in its text is data.
                        // `plaintext` never leaves (the rest is text).
                        if template_nested == "plaintext" {
                            i += 1;
                            continue;
                        }
                        if template_nested_needle_for != template_nested {
                            template_nested_needle_for = template_nested.clone();
                            template_nested_needle = format!("</{template_nested}").into_bytes();
                        }
                        if end_tag_at(i, &template_nested_needle) {
                            template_nested.clear();
                            i = skip_tag_tail(i + template_nested_needle.len());
                            continue;
                        }
                        i += 1;
                        continue;
                    }
                    if window.starts_with(b"<!-->") {
                        i += 5;
                        continue;
                    }
                    if window.starts_with(b"<!--->") {
                        i += 6;
                        continue;
                    }
                    if window.starts_with(b"<!--") {
                        template_in_comment = true;
                        i += 4;
                        continue;
                    }
                    // CDATA inside foreign content nested in the template
                    // (`<svg><![CDATA[ … ]]>` in template contents) is a real
                    // CDATA section: the shared foreign stack (svg/math
                    // tracked below) makes this a tokenizer-level CDATA
                    // ending at `]]>`, handled by the top-of-loop cdata
                    // state — not a bogus comment ending at the first `>`.
                    // CDATA only when the ADJUSTED current node is foreign:
                    // inside foreign content whose current node is an HTML
                    // element (below an integration point) `<![CDATA[` is
                    // a bogus comment, not a section.
                    if !foreign_stack.is_empty()
                        && !foreign_html_stack.has_depth(foreign_stack.len())
                        && html
                            .as_bytes()
                            .get(i..)
                            .is_some_and(|s| s.starts_with(b"<![CDATA["))
                    {
                        in_cdata = true;
                        cdata_brackets = 0;
                        i += 9;
                        continue;
                    }
                    // Bogus comments inside template contents (`<?…`, `<!…`
                    // other than a real comment, and `</` + non-letter) run
                    // to the first `>`: a `</template>` spelled inside one
                    // must not close the template.
                    if window.starts_with(b"<?") || window.starts_with(b"<!") {
                        template_in_bogus_comment = true;
                        // `<!doctype` in any following char is a DOCTYPE
                        // (no whitespace/`>` required after the keyword);
                        // `<!` + a letter that is not this keyword is a
                        // bogus comment regardless of what follows. A
                        // `<?…` construct ends at the first `>` like any
                        // other bogus comment (never only at `?>`).
                        template_bogus_is_doctype = window.starts_with(b"<!doctype");
                        template_bogus_doctype_quote = None;
                        template_bogus_doctype_phase = 0;
                        i += if template_bogus_is_doctype { 9 } else { 2 };
                        continue;
                    }
                    if window.starts_with(b"</")
                        && lower_bytes
                            .get(i + 2)
                            .is_some_and(|b| *b != b'>' && !b.is_ascii_alphabetic())
                    {
                        template_in_bogus_comment = true;
                        template_bogus_is_doctype = false;
                        template_bogus_doctype_quote = None;
                        i += 2;
                        continue;
                    }
                    // Tokenise nested tags inside the template through the
                    // attribute scanner (quoted values respected): a
                    // `</template>`, `<script` or `<!--` spelled inside a
                    // quoted attribute of a nested tag is data, not markup,
                    // and a nested script/style/raw-text start tag only
                    // takes effect once its own `>` is reached.
                    if lower_bytes[i] == b'<' {
                        let mut j = i + 1;
                        let closing = lower_bytes.get(j) == Some(&b'/');
                        if closing {
                            j += 1;
                        }
                        if lower_bytes.get(j).is_some_and(|b| b.is_ascii_alphabetic()) {
                            let ns = j;
                            while j < limit
                                && !lower_bytes[j].is_ascii_whitespace()
                                && lower_bytes[j] != b'/'
                                && lower_bytes[j] != b'>'
                            {
                                j += 1;
                            }
                            let tname = String::from_utf8_lossy(&lower_bytes[ns..j]).into_owned();
                            let depth1_template_end =
                                closing && tname == "template" && template_depth <= 1;
                            if !depth1_template_end {
                                let mut sc = TagAttrScanner::default();
                                let mut k = j;
                                let mut ended = false;
                                let mut self_closing = false;
                                while k < limit {
                                    let state_before = sc.state;
                                    let done = sc.feed(lower_bytes[k]);
                                    k += 1;
                                    if done {
                                        ended = true;
                                        // Self-closing only when the `>`
                                        // IMMEDIATELY follows the `/` (the
                                        // tokenizer's self-closing-start-tag
                                        // state): whitespace between them or
                                        // a `/` inside a value never counts.
                                        self_closing = matches!(
                                            state_before,
                                            TagAttrState::BetweenAttrs
                                                | TagAttrState::AfterAttrName
                                        ) && lower_bytes.get(k.wrapping_sub(2))
                                            == Some(&b'/');
                                        break;
                                    }
                                }
                                i = k;
                                // HTML ignores the self-closing solidus on
                                // raw-text elements: `<script/>` (etc.) inside
                                // a template still enters its raw text, so a
                                // `</template>` in its text stays data.
                                if ended && !closing {
                                    // Innermost-template bound for the
                                    // in-select checks below (svg root and
                                    // foreign content): the seq of the
                                    // innermost enclosing template — the
                                    // outer `template_open_seq` raised by a
                                    // nested Html template marker (the entry
                                    // at `template_html_base - 1`) or a nested
                                    // Foreign template marker, mirroring the
                                    // `boundary_seq_tpl`/`boundary_seq`
                                    // computations below. A `select` opened
                                    // before a NESTED template (but after the
                                    // outer one) is outside the nested
                                    // template's contents and must not put
                                    // them in-select; bounding by the outer
                                    // seq alone wrongly ignored every start
                                    // tag inside the nested template.
                                    let tpl_innermost_seq = {
                                        let anc_base_tpl0 =
                                            template_html_base.min(html_ancestor_stack.len());
                                        let mut bound = template_open_seq;
                                        if anc_base_tpl0 > 0 {
                                            bound =
                                                bound.max(html_ancestor_seqs[anc_base_tpl0 - 1]);
                                        }
                                        if let Some(TemplateMarker::Foreign(mpos)) =
                                            template_marker_stack.last()
                                        {
                                            if let Some(&s) = foreign_html_stack.seqs.get(*mpos) {
                                                bound = bound.max(s);
                                            }
                                        }
                                        bound
                                    };
                                    if tname == "svg" || tname == "math" {
                                        // Foreign content inside the template
                                        // shares the main foreign stack: a
                                        // `<script>`/`<style>` under it is a
                                        // foreign element (not HTML raw text)
                                        // and `<![CDATA[` is a real section.
                                        // In-select (a select open in this
                                        // foreign segment, or an ordinary
                                        // select opened inside this
                                        // template): the svg/math token is
                                        // ignored outright — no foreign root
                                        // pushed (mirror of the main scanner).
                                        // Bounded within the innermost
                                        // template (seq > tpl_innermost_seq):
                                        // a select opened BEFORE the template
                                        // in this same foreign segment is
                                        // outside the template contents and
                                        // does not put them in-select
                                        // (mirrors the in-select-in-table
                                        // twin below and the ordinary leg,
                                        // which is already bounded by
                                        // `template_html_base`).
                                        let tpl_svg_in_select = foreign_html_stack
                                            .segment_rposition(foreign_stack.len(), "select")
                                            .is_some_and(|pos| {
                                                foreign_html_stack.seq_at(pos) > tpl_innermost_seq
                                            })
                                            || html_ancestor_counts
                                                .rposition_from(
                                                    "select",
                                                    template_html_base
                                                        .min(html_ancestor_stack.len()),
                                                )
                                                .is_some();
                                        if !self_closing && !tpl_svg_in_select {
                                            // In-column-group (template twin of the
                                            // main scanner's svg arm): an svg/math
                                            // start while a colgroup opened inside
                                            // this template is the combined current
                                            // node pops it first. Bounded by the
                                            // innermost template seq — a colgroup
                                            // opened before the template is below
                                            // the template element, not current here.
                                            {
                                                let t_below_cg = foreign_html_stack
                                                    .has_depth(foreign_stack.len());
                                                let t_kind_cg = foreign_elem_stack
                                                    .last()
                                                    .map(|(_, k, _)| *k)
                                                    .unwrap_or(0);
                                                if foreign_stack.len() <= template_root_base
                                                    || t_below_cg
                                                    || t_kind_cg != 0
                                                {
                                                    let ord_seq_cg =
                                                        html_ancestor_seqs.last().copied();
                                                    let fh_seq_cg =
                                                        foreign_html_stack.seqs.last().copied();
                                                    let ord_top_cg = match (ord_seq_cg, fh_seq_cg) {
                                                        (Some(o), Some(f)) => o > f,
                                                        (Some(_), None) => true,
                                                        _ => false,
                                                    };
                                                    if ord_top_cg {
                                                        if html_ancestor_stack
                                                            .last()
                                                            .map(String::as_str)
                                                            == Some("colgroup")
                                                            && ord_seq_cg.is_some_and(|s| {
                                                                s > tpl_innermost_seq
                                                            })
                                                        {
                                                            html_ancestor_pop(
                                                                &mut html_ancestor_stack,
                                                                &mut html_ancestor_counts,
                                                                &mut html_ancestor_seqs,
                                                            );
                                                        }
                                                    } else if fh_seq_cg.is_some()
                                                        && foreign_html_stack
                                                            .open
                                                            .last()
                                                            .map(String::as_str)
                                                            == Some("colgroup")
                                                        && fh_seq_cg
                                                            .is_some_and(|s| s > tpl_innermost_seq)
                                                    {
                                                        foreign_html_stack.pop_entry();
                                                    }
                                                }
                                            }
                                            // Actual namespace: a root inserted
                                            // from HTML content (top-level in
                                            // the template, at/below an HTML
                                            // node) is a genuine svg/math
                                            // element; inserted under a plain
                                            // foreign current node it takes
                                            // that node's namespace instead.
                                            let t_below =
                                                foreign_html_stack.has_depth(foreign_stack.len());
                                            let t_cur_kind = foreign_elem_stack
                                                .last()
                                                .map(|(_, k, _)| *k)
                                                .unwrap_or(0);
                                            let actual_ns = if tname == "svg"
                                                && !t_below
                                                && foreign_elem_stack.last().is_some_and(
                                                    |(n, _, ns)| {
                                                        n == "annotation-xml" && ns == "math"
                                                    },
                                                ) {
                                                // Dispatcher clause (main
                                                // scanner): `svg` under a
                                                // MathML annotation-xml is a
                                                // genuine SVG element.
                                                "svg".to_string()
                                            } else if !foreign_stack.is_empty()
                                                && t_cur_kind == 0
                                                && !t_below
                                            {
                                                foreign_elem_stack
                                                    .last()
                                                    .map(|(_, _, ns)| ns.clone())
                                                    .unwrap_or_else(|| tname.clone())
                                            } else {
                                                tname.clone()
                                            };
                                            foreign_stack_push(
                                                &mut foreign_stack,
                                                &mut foreign_counts,
                                                tname.clone(),
                                            );
                                            foreign_elem_push(
                                                &mut foreign_elem_stack,
                                                &mut foreign_elem_counts,
                                                &mut foreign_elem_integration,
                                                (tname.clone(), 0, actual_ns),
                                            );
                                        }
                                    } else if !foreign_stack.is_empty() {
                                        // Element inside foreign content in
                                        // the template: current-node rules
                                        // mirror the main scanner — HTML-
                                        // inserted at/below an integration
                                        // point or as a breakout (raw-text
                                        // elements then DO enter nested
                                        // template raw-text state, symmetric
                                        // with the main scanner; solidus
                                        // ignored there, voids never left
                                        // open), otherwise a foreign element
                                        // of the enclosing root's namespace.
                                        let cur_kind = foreign_elem_stack
                                            .last()
                                            .map(|(_, k, _)| *k)
                                            .unwrap_or(0);
                                        let below_html =
                                            foreign_html_stack.has_depth(foreign_stack.len());
                                        let at_integration = !below_html && cur_kind != 0;
                                        // Conditional font breakout: only a
                                        // `font` with color/face/size breaks out.
                                        let font_breakout =
                                            tname == "font"
                                                && tag_attrs(
                                                    &lower_bytes[ns..k],
                                                    &html.as_bytes()[ns..k],
                                                )
                                                .iter()
                                                .any(|(n, _)| {
                                                    matches!(n.as_str(), "color" | "face" | "size")
                                                });
                                        let breakout = font_breakout
                                            || BREAKOUT_TAGS.contains(&tname.as_str());
                                        // mglyph/malignmark never process as
                                        // HTML at a MathML text integration point.
                                        let html_inserted = below_html
                                            || breakout
                                            || (at_integration
                                                && !(cur_kind == 2
                                                    && (tname == "mglyph"
                                                        || tname == "malignmark")));
                                        // In-select mode inside foreign
                                        // content in the template (mirror
                                        // of the main scanner's foreign
                                        // gate): most start tags are
                                        // ignored outright (no HTML
                                        // insertion, no foreign element,
                                        // no breakout pop, no raw-text
                                        // entry) while a `select` is open
                                        // in this segment; the
                                        // select-content and
                                        // select-popping starters still
                                        // process normally.
                                        // In-select-in-table (template segment twin):
                                        // cross-stack like the main scanner's (round-56)
                                        // — select/table may sit in the ordinary
                                        // template stack or in this segment, bounded by
                                        // the innermost template (`tpl_innermost_seq`
                                        // for segment entries, `template_html_base`
                                        // for ordinary ones).
                                        let seg_select_in_table_tpl = matches!(
                                            tname.as_str(),
                                            "caption"
                                                | "table"
                                                | "tbody"
                                                | "tfoot"
                                                | "thead"
                                                | "tr"
                                                | "td"
                                                | "th"
                                        ) && {
                                            let depth_now = foreign_stack.len();
                                            let anc_base_st =
                                                template_html_base.min(html_ancestor_stack.len());
                                            let ord_sel_seq = html_ancestor_counts
                                                .rposition_from("select", anc_base_st)
                                                .map(|p| html_ancestor_seqs[p]);
                                            let seg_sel_seq = foreign_html_stack
                                                .segment_rposition(depth_now, "select")
                                                .filter(|&p| {
                                                    foreign_html_stack.seq_at(p) > tpl_innermost_seq
                                                })
                                                .map(|p| foreign_html_stack.seq_at(p));
                                            let sel_seq_opt = [ord_sel_seq, seg_sel_seq]
                                                .into_iter()
                                                .flatten()
                                                .max();
                                            sel_seq_opt.is_some_and(|sel_seq| {
                                                let ord_tab_seq = html_ancestor_counts
                                                    .rposition_from("table", anc_base_st)
                                                    .map(|p| html_ancestor_seqs[p])
                                                    .filter(|s| *s < sel_seq);
                                                let seg_tab_seq = foreign_html_stack
                                                    .segment_rposition(depth_now, "table")
                                                    .map(|p| foreign_html_stack.seq_at(p))
                                                    .filter(|s| {
                                                        *s < sel_seq && *s > tpl_innermost_seq
                                                    });
                                                let Some(tab_seq) = [ord_tab_seq, seg_tab_seq]
                                                    .into_iter()
                                                    .flatten()
                                                    .max()
                                                else {
                                                    return false;
                                                };
                                                let between = |s: u64| s > tab_seq && s < sel_seq;
                                                let ord_block = ["template"].iter().any(|n| {
                                                    html_ancestor_counts
                                                        .rposition_from(n, anc_base_st)
                                                        .is_some_and(|p| {
                                                            between(html_ancestor_seqs[p])
                                                        })
                                                });
                                                let seg_block = ["template"].iter().any(|n| {
                                                    foreign_html_stack
                                                        .segment_rposition(depth_now, n)
                                                        .is_some_and(|p| {
                                                            between(foreign_html_stack.seq_at(p))
                                                        })
                                                });
                                                !ord_block && !seg_block
                                            })
                                        };
                                        // Bounded within the innermost
                                        // template (seq > tpl_innermost_seq,
                                        // like `seg_select_in_table_tpl`
                                        // above): an unbounded `seg_has` also
                                        // saw a select opened BEFORE the
                                        // template in this foreign
                                        // segment/depth and wrongly ignored
                                        // every start tag in the template
                                        // contents, and the outer
                                        // `template_open_seq` bound alone
                                        // still saw a select opened before a
                                        // nested template.
                                        let in_select_ignored_tpl = foreign_html_stack
                                            .segment_rposition(foreign_stack.len(), "select")
                                            .is_some_and(|pos| {
                                                foreign_html_stack.seq_at(pos) > tpl_innermost_seq
                                            })
                                            && !matches!(
                                                tname.as_str(),
                                                "html"
                                                    | "option"
                                                    | "optgroup"
                                                    | "hr"
                                                    | "script"
                                                    | "template"
                                                    | "textarea"
                                                    | "input"
                                                    | "keygen"
                                                    | "select"
                                            )
                                            && !seg_select_in_table_tpl;
                                        if html_inserted && !in_select_ignored_tpl {
                                            // Breakout pop + start-tag
                                            // auto-close (mirrors the main
                                            // scanner): a breakout pops plain
                                            // foreign ancestors to the
                                            // integration/HTML node first.
                                            let breakout_popped =
                                                breakout && !below_html && !at_integration;
                                            if breakout_popped {
                                                pop_foreign_ancestors_for_breakout(
                                                    &mut foreign_stack,
                                                    &mut foreign_counts,
                                                    &mut foreign_elem_stack,
                                                    &mut foreign_elem_counts,
                                                    &mut foreign_elem_integration,
                                                    &mut foreign_html_stack,
                                                );
                                            }
                                            // Template boundary for this
                                            // segment (mirrors the depth-0
                                            // consult below) + ordinary-stack
                                            // cross scope stops; breakout
                                            // reprocessing also auto-closes
                                            // ordinary ancestors below the
                                            // popped roots (bounded by
                                            // `anc_base_tpl`), and an ordinary
                                            // open `form` vetoes BEFORE the
                                            // segment auto-close can close a
                                            // segment `p`.
                                            let anc_base_tpl =
                                                template_html_base.min(html_ancestor_stack.len());
                                            let mut boundary_seq_tpl = template_open_seq;
                                            if anc_base_tpl > 0 {
                                                boundary_seq_tpl = boundary_seq_tpl
                                                    .max(html_ancestor_seqs[anc_base_tpl - 1]);
                                            }
                                            if let Some(TemplateMarker::Foreign(mpos)) =
                                                template_marker_stack.last()
                                            {
                                                if let Some(&s) = foreign_html_stack.seqs.get(*mpos)
                                                {
                                                    boundary_seq_tpl = boundary_seq_tpl.max(s);
                                                }
                                            }
                                            let eff_tpl: &str =
                                                if tname == "image" { "img" } else { &tname };
                                            // In-select-in-table cross-stack pop
                                            // (round-56, template segment twin of the
                                            // main scanner): pop either stack's open
                                            // select (bounded by the template) before
                                            // the auto-closes reprocess the token.
                                            if seg_select_in_table_tpl {
                                                let _ = foreign_html_close_in_segment(
                                                    &mut foreign_html_stack,
                                                    foreign_stack.len(),
                                                    "select",
                                                    boundary_seq_tpl,
                                                    &|tag, seq| {
                                                        scope_stop_tags_for(tag).iter().any(
                                                            |stop| {
                                                                html_ancestor_counts
                                                                    .rposition_from(
                                                                        stop,
                                                                        anc_base_tpl,
                                                                    )
                                                                    .is_some_and(|p| {
                                                                        html_ancestor_seqs[p] > seq
                                                                    })
                                                            },
                                                        )
                                                    },
                                                );
                                                let _ = html_ancestor_close_in(
                                                    &mut html_ancestor_stack,
                                                    &mut html_ancestor_counts,
                                                    &mut html_ancestor_seqs,
                                                    anc_base_tpl,
                                                    "select",
                                                    &|tag, seq| {
                                                        foreign_html_stack
                                                            .has_scope_stop_seq_gt_for(tag, seq)
                                                    },
                                                );
                                            }
                                            let ordinary_form_veto = eff_tpl == "form"
                                                && html_ancestor_counts
                                                    .rposition_from("form", anc_base_tpl)
                                                    .is_some();
                                            let mut auto_ok = !ordinary_form_veto
                                                && foreign_html_auto_close(
                                                    &mut foreign_html_stack,
                                                    foreign_stack.len(),
                                                    eff_tpl,
                                                    boundary_seq_tpl,
                                                    quirks_mode,
                                                    template_form_pointer,
                                                    &|tag, seq| {
                                                        scope_stop_tags_for(tag).iter().any(
                                                            |stop| {
                                                                html_ancestor_counts
                                                                    .rposition_from(
                                                                        stop,
                                                                        anc_base_tpl,
                                                                    )
                                                                    .is_some_and(|p| {
                                                                        html_ancestor_seqs[p] > seq
                                                                    })
                                                            },
                                                        )
                                                    },
                                                    &|seq| {
                                                        SPECIAL_HTML_TAGS
                                                            .iter()
                                                            .filter(|name| {
                                                                !matches!(
                                                                    **name,
                                                                    "address" | "div" | "p"
                                                                )
                                                            })
                                                            .any(|name| {
                                                                html_ancestor_counts
                                                                    .rposition_from(
                                                                        name,
                                                                        anc_base_tpl,
                                                                    )
                                                                    .is_some_and(|p| {
                                                                        html_ancestor_seqs[p] > seq
                                                                    })
                                                            })
                                                    },
                                                    &|seq| {
                                                        html_ancestor_seqs
                                                            .last()
                                                            .is_some_and(|&s| s > seq)
                                                    },
                                                );
                                            // Ordinary reprocessing only
                                            // when the breakout pop exited
                                            // the template's foreign
                                            // content entirely: popping to
                                            // an integration point (a
                                            // foreignObject/svg ancestor
                                            // still open inside the
                                            // template) stops the li/dd/dt
                                            // loop at that SPECIAL element,
                                            // so it must not continue into
                                            // ordinary ancestors below it.
                                            if auto_ok
                                                && breakout_popped
                                                && foreign_elem_stack.len() <= template_foreign_base
                                                && foreign_stack.len() <= template_root_base
                                            {
                                                auto_ok = html_ancestor_auto_close(
                                                    &mut html_ancestor_stack,
                                                    &mut html_ancestor_counts,
                                                    &mut html_ancestor_seqs,
                                                    anc_base_tpl,
                                                    eff_tpl,
                                                    quirks_mode,
                                                    template_form_pointer,
                                                    &|tag, seq| {
                                                        foreign_html_stack
                                                            .has_scope_stop_seq_gt_for(tag, seq)
                                                    },
                                                    &|seq| {
                                                        SPECIAL_HTML_TAGS
                                                            .iter()
                                                            .filter(|name| {
                                                                !matches!(
                                                                    **name,
                                                                    "address" | "div" | "p"
                                                                )
                                                            })
                                                            .any(|name| {
                                                                foreign_html_stack
                                                                    .has_name_seq_gt(name, seq)
                                                            })
                                                    },
                                                    &|seq| {
                                                        foreign_html_stack
                                                            .seqs
                                                            .last()
                                                            .is_some_and(|&s| s > seq)
                                                    },
                                                );
                                            }
                                            // In-table form (template segment twin
                                            // of the main scanner): a form start in a
                                            // table context in this segment (table in
                                            // the segment after the innermost-template
                                            // boundary, no cell/caption/template opened
                                            // after it) inserts the form and pops it
                                            // at once — pointer set, no entry pushed.
                                            let form_in_table_tpl_segment = eff_tpl == "form" && {
                                                let depth_now = foreign_stack.len();
                                                foreign_html_stack
                                                    .segment_rposition(depth_now, "table")
                                                    .map(|p| foreign_html_stack.seq_at(p))
                                                    .is_some_and(|table_seq| {
                                                        table_seq > boundary_seq_tpl
                                                            && !["td", "th", "caption", "template"]
                                                                .iter()
                                                                .any(|n| {
                                                                    foreign_html_stack
                                                                        .segment_rposition(
                                                                            depth_now, n,
                                                                        )
                                                                        .is_some_and(|p| {
                                                                            foreign_html_stack
                                                                                .seq_at(p)
                                                                                > table_seq
                                                                        })
                                                                })
                                                    })
                                            };
                                            if auto_ok && form_in_table_tpl_segment {
                                                template_form_pointer = true;
                                            }
                                            // Raw-text/template entry symmetric
                                            // with the non-foreign branch below.
                                            if !auto_ok {
                                                // Ignored token (second `form`).
                                            } else if tname == "script" {
                                                template_nested = "script".to_string();
                                                template_script_escape = 0;
                                            } else if tname == "template" {
                                                // Scope marker in this segment + depth:
                                                // a later end tag inside the nested
                                                // template must not cross it.
                                                template_depth += 1;
                                                template_marker_stack.push(
                                                    TemplateMarker::Foreign(
                                                        foreign_html_stack.open.len(),
                                                    ),
                                                );
                                                ancestry_seq += 1;
                                                foreign_html_stack.push_entry(
                                                    "template".to_string(),
                                                    foreign_stack.len(),
                                                    foreign_elem_stack.len(),
                                                    ancestry_seq,
                                                );
                                            } else if matches!(
                                                tname.as_str(),
                                                "style"
                                                    | "textarea"
                                                    | "title"
                                                    | "xmp"
                                                    | "iframe"
                                                    | "noembed"
                                                    | "noframes"
                                                    | "noscript"
                                                    | "plaintext"
                                            ) {
                                                template_nested = tname.clone();
                                            } else {
                                                let solidus_ignored =
                                                    at_integration || below_html || breakout;
                                                // `<image>` in HTML content is
                                                // renamed to `img` (void).
                                                let eff_name: &str =
                                                    if tname == "image" { "img" } else { &tname };
                                                if !VOID_HTML_TAGS.contains(&eff_name)
                                                    && !matches!(eff_name, "html" | "body" | "head")
                                                    && (!self_closing || solidus_ignored)
                                                    && !form_in_table_tpl_segment
                                                {
                                                    ancestry_seq += 1;
                                                    foreign_html_stack.push_entry(
                                                        eff_name.to_string(),
                                                        foreign_stack.len(),
                                                        foreign_elem_stack.len(),
                                                        ancestry_seq,
                                                    );
                                                    if eff_name == "form" {
                                                        template_form_pointer = true;
                                                    }
                                                }
                                            }
                                        } else if !in_select_ignored_tpl && !self_closing {
                                            // FIRST `encoding` attribute only
                                            // (the tokenizer drops duplicates):
                                            // a later HTML encoding cannot
                                            // override an earlier plain one.
                                            let encoding_html = tname == "annotation-xml"
                                                && tag_attrs(
                                                    &lower_bytes[ns..k],
                                                    &html.as_bytes()[ns..k],
                                                )
                                                .iter()
                                                .find(|(n, _)| n == "encoding")
                                                .is_some_and(|(_, v)| {
                                                    v.eq_ignore_ascii_case("text/html")
                                                        || v.eq_ignore_ascii_case(
                                                            "application/xhtml+xml",
                                                        )
                                                });
                                            let parent_ns = foreign_elem_stack
                                                .last()
                                                .map(|(_, _, ns)| ns.clone())
                                                .unwrap_or_else(|| {
                                                    foreign_stack
                                                        .last()
                                                        .cloned()
                                                        .unwrap_or_default()
                                                });
                                            let kind =
                                                integration_kind(&parent_ns, &tname, encoding_html);
                                            foreign_elem_push(
                                                &mut foreign_elem_stack,
                                                &mut foreign_elem_counts,
                                                &mut foreign_elem_integration,
                                                (tname.clone(), kind, parent_ns),
                                            );
                                        }
                                    } else if tname == "script" {
                                        template_nested = "script".to_string();
                                        template_script_escape = 0;
                                    } else if tname == "template" {
                                        // HTML ignores the self-closing
                                        // solidus on `<template>` too: a
                                        // nested `<template/>` still opens a
                                        // template element and increments the
                                        // depth its `</template>` must close.
                                        // Push the scope marker + update the
                                        // boundary so end tags inside the
                                        // nested template cannot truncate
                                        // outer-template ancestors.
                                        push_nested_template_marker!();
                                        template_depth += 1;
                                    } else if matches!(
                                        tname.as_str(),
                                        "style"
                                            | "textarea"
                                            | "title"
                                            | "xmp"
                                            | "iframe"
                                            | "noembed"
                                            | "noframes"
                                            | "noscript"
                                            | "plaintext"
                                    ) {
                                        // In-select mode inside the template
                                        // (mirror of the main scanner's raw
                                        // entry): raw-text/RCDATA/plaintext
                                        // starters are ignored while a
                                        // `select` opened inside this
                                        // template is open — no nested
                                        // raw-text state — except the
                                        // select-popping `textarea`, which
                                        // pops through the select first and
                                        // is then processed as RCDATA.
                                        let raw_anc_base =
                                            template_html_base.min(html_ancestor_stack.len());
                                        let raw_in_select = html_ancestor_counts
                                            .rposition_from("select", raw_anc_base)
                                            .is_some();
                                        if raw_in_select && tname == "textarea" {
                                            html_ancestor_close_in(
                                                &mut html_ancestor_stack,
                                                &mut html_ancestor_counts,
                                                &mut html_ancestor_seqs,
                                                raw_anc_base,
                                                "select",
                                                &|tag, seq| {
                                                    foreign_html_stack
                                                        .has_scope_stop_seq_gt_for(tag, seq)
                                                },
                                            );
                                            template_nested = tname;
                                        } else if !raw_in_select {
                                            template_nested = tname;
                                        }
                                    } else {
                                        // Ordinary HTML ancestor inside the
                                        // template (mirror of the main
                                        // scanner's tracking): a later
                                        // in-body end tag inside foreign
                                        // content in the template may pop
                                        // through it.
                                        let eff_name: &str =
                                            if tname == "image" { "img" } else { &tname };
                                        // Auto-close bounded by the template
                                        // boundary, then track (mirror of the
                                        // main scanner).
                                        let anc_base =
                                            template_html_base.min(html_ancestor_stack.len());
                                        // In-select mode inside the
                                        // template (mirror of the main
                                        // scanner's ordinary gate): start
                                        // tags other than the select-content
                                        // tags are ignored while a `select`
                                        // opened inside this template is open.
                                        // The allowed list mirrors the main
                                        // scanner's foreign gate, including
                                        // the select-popping starters
                                        // (`input`/`keygen`/`textarea` pop
                                        // the select in the auto-close below
                                        // and are then processed).
                                        // Template boundary in ancestry
                                        // seqs (mirrors the end-tag twin):
                                        // depth-0 foreign entries at/below
                                        // it were opened outside this
                                        // template and are not auto-close
                                        // targets from inside.
                                        let mut boundary_seq = template_open_seq;
                                        if anc_base > 0 {
                                            boundary_seq =
                                                boundary_seq.max(html_ancestor_seqs[anc_base - 1]);
                                        }
                                        if let Some(TemplateMarker::Foreign(mpos)) =
                                            template_marker_stack.last()
                                        {
                                            if let Some(&s) = foreign_html_stack.seqs.get(*mpos) {
                                                boundary_seq = boundary_seq.max(s);
                                            }
                                        }
                                        let depth0_in_select = foreign_html_stack
                                            .segment_rposition(0, "select")
                                            .is_some_and(|pos| {
                                                foreign_html_stack.seq_at(pos) > boundary_seq
                                            });
                                        // In-select-in-table (template ordinary twin).
                                        let select_in_table_start_tpl = matches!(
                                            eff_name,
                                            "caption"
                                                | "table"
                                                | "tbody"
                                                | "tfoot"
                                                | "thead"
                                                | "tr"
                                                | "td"
                                                | "th"
                                        ) && {
                                            let ord_sel_seq = html_ancestor_counts
                                                .rposition_from("select", anc_base)
                                                .map(|p| html_ancestor_seqs[p]);
                                            let seg_sel_seq = foreign_html_stack
                                                .segment_rposition(0, "select")
                                                .filter(|&p| {
                                                    foreign_html_stack.seq_at(p) > boundary_seq
                                                })
                                                .map(|p| foreign_html_stack.seq_at(p));
                                            let sel_seq_opt = [ord_sel_seq, seg_sel_seq]
                                                .into_iter()
                                                .flatten()
                                                .max();
                                            sel_seq_opt.is_some_and(|sel_seq| {
                                                let ord_tab_seq = html_ancestor_counts
                                                    .rposition_from("table", anc_base)
                                                    .map(|p| html_ancestor_seqs[p])
                                                    .filter(|s| *s < sel_seq);
                                                let seg_tab_seq = foreign_html_stack
                                                    .segment_rposition(0, "table")
                                                    .map(|p| foreign_html_stack.seq_at(p))
                                                    .filter(|s| *s < sel_seq && *s > boundary_seq);
                                                let Some(tab_seq) = [ord_tab_seq, seg_tab_seq]
                                                    .into_iter()
                                                    .flatten()
                                                    .max()
                                                else {
                                                    return false;
                                                };
                                                let between = |s: u64| s > tab_seq && s < sel_seq;
                                                let ord_block = ["template"].iter().any(|n| {
                                                    html_ancestor_counts
                                                        .rposition_from(n, anc_base)
                                                        .is_some_and(|p| {
                                                            between(html_ancestor_seqs[p])
                                                        })
                                                });
                                                let seg_block = ["template"].iter().any(|n| {
                                                    foreign_html_stack
                                                        .segment_rposition(0, n)
                                                        .is_some_and(|p| {
                                                            between(foreign_html_stack.seq_at(p))
                                                        })
                                                });
                                                !ord_block && !seg_block
                                            })
                                        };
                                        let in_select_ignored = (html_ancestor_counts
                                            .rposition_from("select", anc_base)
                                            .is_some()
                                            || depth0_in_select)
                                            && !matches!(
                                                eff_name,
                                                "html"
                                                    | "option"
                                                    | "optgroup"
                                                    | "hr"
                                                    | "script"
                                                    | "template"
                                                    | "textarea"
                                                    | "input"
                                                    | "keygen"
                                                    | "select"
                                            )
                                            && !select_in_table_start_tpl;
                                        // Depth-0 foreign auto-close
                                        // targets for this token, bounded
                                        // by the template boundary (a
                                        // block/heading/list/button start
                                        // closes `p` in the depth-0
                                        // segment; the select-popping
                                        // starters close its `select`).
                                        let depth0_targets: &[&str] = match eff_name {
                                            "li" => &["p", "li"],
                                            "dd" | "dt" => &["p", "dd", "dt"],
                                            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                                                &["p", "h1", "h2", "h3", "h4", "h5", "h6"]
                                            }
                                            "button" => &["button", "p"],
                                            "a" => &["a"],
                                            "option" => &["option"],
                                            "optgroup" => &["option", "optgroup"],
                                            // `form` is also a p-closer
                                            // (its in-body rule closes a
                                            // `p` in button scope unless a
                                            // form is already open): the
                                            // precheck must count a depth-0
                                            // `p` as a target, or the
                                            // auto-close below is skipped
                                            // and the `p` stays open.
                                            "form" => &["form", "p"],
                                            "select" | "input" | "keygen" | "textarea" => {
                                                &["select"]
                                            }
                                            "hr" => &["select", "p"],
                                            _ => &["p"],
                                        };
                                        let depth0_has_target = depth0_targets
                                            .iter()
                                            .filter_map(|t| {
                                                foreign_html_stack.segment_rposition(0, t)
                                            })
                                            .any(|pos| {
                                                foreign_html_stack.seq_at(pos) > boundary_seq
                                            });
                                        // Ordinary `form` veto BEFORE the
                                        // depth-0 auto-close (a second form
                                        // must not close a depth-0 `p`), and
                                        // cross-stack scope stops block the
                                        // depth-0 targets inside it.
                                        let ordinary_form_veto = eff_name == "form"
                                            && html_ancestor_counts
                                                .rposition_from("form", anc_base)
                                                .is_some();
                                        // In-select-in-table cross-stack pop
                                        // (round-56, template ordinary twin of the
                                        // main scanner): pop either stack's open
                                        // select (bounded by the template) before
                                        // the auto-closes reprocess the token.
                                        if select_in_table_start_tpl {
                                            let _ = foreign_html_close_in_segment(
                                                &mut foreign_html_stack,
                                                0,
                                                "select",
                                                boundary_seq,
                                                &|tag, seq| {
                                                    scope_stop_tags_for(tag).iter().any(|stop| {
                                                        html_ancestor_counts
                                                            .rposition_from(stop, anc_base)
                                                            .is_some_and(|p| {
                                                                html_ancestor_seqs[p] > seq
                                                            })
                                                    })
                                                },
                                            );
                                            let _ = html_ancestor_close_in(
                                                &mut html_ancestor_stack,
                                                &mut html_ancestor_counts,
                                                &mut html_ancestor_seqs,
                                                anc_base,
                                                "select",
                                                &|tag, seq| {
                                                    foreign_html_stack
                                                        .has_scope_stop_seq_gt_for(tag, seq)
                                                },
                                            );
                                        }
                                        let depth0_ok = !ordinary_form_veto
                                            && (in_select_ignored
                                                || !depth0_has_target
                                                || foreign_html_auto_close(
                                                    &mut foreign_html_stack,
                                                    0,
                                                    eff_name,
                                                    boundary_seq,
                                                    quirks_mode,
                                                    template_form_pointer,
                                                    &|tag, seq| {
                                                        scope_stop_tags_for(tag).iter().any(
                                                            |stop| {
                                                                html_ancestor_counts
                                                                    .rposition_from(stop, anc_base)
                                                                    .is_some_and(|p| {
                                                                        html_ancestor_seqs[p] > seq
                                                                    })
                                                            },
                                                        )
                                                    },
                                                    &|seq| {
                                                        SPECIAL_HTML_TAGS
                                                            .iter()
                                                            .filter(|name| {
                                                                !matches!(
                                                                    **name,
                                                                    "address" | "div" | "p"
                                                                )
                                                            })
                                                            .any(|name| {
                                                                html_ancestor_counts
                                                                    .rposition_from(name, anc_base)
                                                                    .is_some_and(|p| {
                                                                        html_ancestor_seqs[p] > seq
                                                                    })
                                                            })
                                                    },
                                                    &|seq| {
                                                        html_ancestor_seqs
                                                            .last()
                                                            .is_some_and(|&s| s > seq)
                                                    },
                                                ));
                                        // In-table form (template ordinary twin
                                        // of the main scanner): a table in either
                                        // template stack with no
                                        // cell/caption/template opened after it —
                                        // insert-and-pop, pointer set, no entry.
                                        let in_table_form_tpl = eff_name == "form" && {
                                            let ord_tab_seq = html_ancestor_counts
                                                .rposition_from("table", anc_base)
                                                .map(|p| html_ancestor_seqs[p]);
                                            let seg_tab_seq = foreign_html_stack
                                                .segment_rposition(0, "table")
                                                .filter(|&p| {
                                                    foreign_html_stack.seq_at(p) > boundary_seq
                                                })
                                                .map(|p| foreign_html_stack.seq_at(p));
                                            let table_seq_opt = [ord_tab_seq, seg_tab_seq]
                                                .into_iter()
                                                .flatten()
                                                .max();
                                            table_seq_opt.is_some_and(|ts| {
                                                let blocker_ord =
                                                    ["td", "th", "caption", "template"].iter().any(
                                                        |n| {
                                                            html_ancestor_counts
                                                                .rposition_from(n, anc_base)
                                                                .is_some_and(|p| {
                                                                    html_ancestor_seqs[p] > ts
                                                                })
                                                        },
                                                    );
                                                let blocker_seg =
                                                    ["td", "th", "caption", "template"].iter().any(
                                                        |n| {
                                                            foreign_html_stack
                                                                .segment_rposition(0, n)
                                                                .is_some_and(|p| {
                                                                    foreign_html_stack.seq_at(p)
                                                                        > ts
                                                                })
                                                        },
                                                    );
                                                !blocker_ord && !blocker_seg
                                            })
                                        };
                                        let should_push = !in_select_ignored
                                            && depth0_ok
                                            && html_ancestor_auto_close(
                                                &mut html_ancestor_stack,
                                                &mut html_ancestor_counts,
                                                &mut html_ancestor_seqs,
                                                anc_base,
                                                eff_name,
                                                quirks_mode,
                                                template_form_pointer,
                                                &|tag, seq| {
                                                    foreign_html_stack
                                                        .has_scope_stop_seq_gt_for(tag, seq)
                                                },
                                                &|seq| {
                                                    SPECIAL_HTML_TAGS
                                                        .iter()
                                                        .filter(|name| {
                                                            !matches!(
                                                                **name,
                                                                "address" | "div" | "p"
                                                            )
                                                        })
                                                        .any(|name| {
                                                            foreign_html_stack
                                                                .has_name_seq_gt(name, seq)
                                                        })
                                                },
                                                &|seq| {
                                                    foreign_html_stack
                                                        .seqs
                                                        .last()
                                                        .is_some_and(|&s| s > seq)
                                                },
                                            );
                                        if should_push && in_table_form_tpl {
                                            template_form_pointer = true;
                                        }
                                        if should_push
                                            && !in_table_form_tpl
                                            && !VOID_HTML_TAGS.contains(&eff_name)
                                            && !matches!(eff_name, "html" | "body" | "head")
                                        {
                                            html_ancestor_push(
                                                &mut html_ancestor_stack,
                                                &mut html_ancestor_counts,
                                                &mut html_ancestor_seqs,
                                                &mut ancestry_seq,
                                                eff_name.to_string(),
                                            );
                                            if eff_name == "form" {
                                                template_form_pointer = true;
                                            }
                                        }
                                    }
                                } else if ended && closing {
                                    if tname == "svg" || tname == "math" {
                                        // Same current-node rule as the main
                                        // scanner (per-root): ignored while an
                                        // HTML element of THIS root's subtree
                                        // is open inside it — in its own
                                        // segment or any deeper root.
                                        if foreign_counts.contains_key(&tname) {
                                            if let Some(pos) = foreign_counts.rposition(&tname) {
                                                if !foreign_html_stack.has_depth_gt(pos) {
                                                    if let Some(hpos) =
                                                        foreign_html_stack.first_depth_gt(pos)
                                                    {
                                                        foreign_html_stack.truncate(hpos);
                                                    }
                                                    foreign_stack_truncate(
                                                        &mut foreign_stack,
                                                        &mut foreign_counts,
                                                        pos,
                                                    );
                                                    if foreign_elem_counts.contains_key(&tname) {
                                                        if let Some(pos) =
                                                            foreign_elem_counts.rposition(&tname)
                                                        {
                                                            foreign_elem_truncate(
                                                                &mut foreign_elem_stack,
                                                                &mut foreign_elem_counts,
                                                                &mut foreign_elem_integration,
                                                                pos,
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    } else if tname == "template" && template_depth > 1 {
                                        // Nested `</template>` decrements the
                                        // depth even with foreign content open
                                        // inside the inner template — unless a
                                        // FOREIGN `template` element above the
                                        // outer base matches first, closing only
                                        // itself (mirror of the depth-1 walk).
                                        let base =
                                            template_foreign_base.min(foreign_elem_stack.len());
                                        // Position index, not a rescan: a
                                        // FAILED search mutates only
                                        // `template_depth`, so repeats would
                                        // otherwise rescan the whole foreign
                                        // stack per `</template>` (quadratic
                                        // in depth × foreign elements).
                                        if let Some(pos) =
                                            foreign_elem_counts.rposition_from("template", base)
                                        {
                                            if foreign_html_stack.any_elem_len_gt(pos) {
                                                // HTML element above the matched foreign
                                                // template: the walk switches to HTML
                                                // rules — this closes the nested HTML
                                                // template (depth/markers), not the
                                                // foreign element.
                                                template_depth -= 1;
                                                pop_nested_template_marker!();
                                            } else {
                                                // Truncates the foreign HTML stack too
                                                // (entries in removed roots leave with
                                                // the match, keeping depth order sorted).
                                                foreign_elem_truncate_with_roots(
                                                    &mut foreign_elem_stack,
                                                    &mut foreign_elem_counts,
                                                    &mut foreign_elem_integration,
                                                    &mut foreign_stack,
                                                    &mut foreign_counts,
                                                    &mut foreign_html_stack,
                                                    pos,
                                                );
                                            }
                                        } else {
                                            template_depth -= 1;
                                            pop_nested_template_marker!();
                                        }
                                    } else if !foreign_stack.is_empty() {
                                        // End-tag rules (mirrors the main
                                        // scanner): `</br>`/`</p>` are
                                        // end-tag breakouts from a plain
                                        // foreign current node; specific end
                                        // tags generate implied end tags and
                                        // pop through their match; any-other
                                        // end tags are ignored through a
                                        // SPECIAL element above the match.
                                        let below_now =
                                            foreign_html_stack.has_depth(foreign_stack.len());
                                        let cur_kind_now = foreign_elem_stack
                                            .last()
                                            .map(|(_, k, _)| *k)
                                            .unwrap_or(0);
                                        if (tname == "br" || tname == "p")
                                            && !below_now
                                            && cur_kind_now == 0
                                        {
                                            pop_foreign_ancestors_for_breakout(
                                                &mut foreign_stack,
                                                &mut foreign_counts,
                                                &mut foreign_elem_stack,
                                                &mut foreign_elem_counts,
                                                &mut foreign_elem_integration,
                                                &mut foreign_html_stack,
                                            );
                                            if tname == "p" {
                                                // Template twin of the main
                                                // scanner's cross-stack
                                                // nearest/scope precheck
                                                // (bounded by the template
                                                // base): an ordinary `p`
                                                // nearer by ancestry seq
                                                // than the segment `p`
                                                // wins, and an ordinary
                                                // button-scope stop above
                                                // the segment `p` blocks
                                                // the token outright.
                                                let anc_base = template_html_base
                                                    .min(html_ancestor_stack.len());
                                                let seg_pos = foreign_html_stack
                                                    .segment_rposition(foreign_stack.len(), "p");
                                                let ord_pos = html_ancestor_counts
                                                    .rposition_from("p", anc_base);
                                                let ord_nearer = matches!(
                                                    (seg_pos, ord_pos),
                                                    (Some(sp), Some(op))
                                                        if html_ancestor_seqs[op]
                                                            > foreign_html_stack.seq_at(sp)
                                                );
                                                let seg_cross_blocked = seg_pos.is_some_and(|sp| {
                                                    let seg_seq = foreign_html_stack.seq_at(sp);
                                                    scope_stop_tags_for("p").iter().any(|stop| {
                                                        html_ancestor_counts
                                                            .rposition_from(stop, anc_base)
                                                            .is_some_and(|spos| {
                                                                html_ancestor_seqs[spos] > seg_seq
                                                            })
                                                    })
                                                });
                                                let mut matched = false;
                                                let mut cross_blocked_token = false;
                                                if seg_cross_blocked && !ord_nearer {
                                                    cross_blocked_token = true;
                                                } else if !ord_nearer {
                                                    matched = handle_foreign_html_end_tag(
                                                        &mut foreign_html_stack,
                                                        foreign_stack.len(),
                                                        &tname,
                                                        &SPECIAL_HTML_TAGS,
                                                    );
                                                }
                                                if !matched && !cross_blocked_token {
                                                    // Template twin of the main
                                                    // scanner: close an ordinary
                                                    // `p` below the popped roots
                                                    // (bounded by the template
                                                    // base) instead of leaving
                                                    // it as a phantom ancestor —
                                                    // but only when the segment
                                                    // handler's false is not a
                                                    // button-scope verdict: no
                                                    // button-scope stop above a
                                                    // segment `p`, and none above
                                                    // the ordinary `p` in ancestry
                                                    // order either.
                                                    let segment_blocked = foreign_html_stack
                                                        .segment_scope_blocked(
                                                            foreign_stack.len(),
                                                            "p",
                                                        );
                                                    // Foreign-integration guard (template twin of the
                                                    // main scanner): a foreign integration point
                                                    // (foreignObject/desc/title, MathML text
                                                    // integration point) opened INSIDE this template
                                                    // and still open above the ordinary `p` is a
                                                    // button-scope stop, so the search stops there
                                                    // even though no HTML scope-stop entry sits
                                                    // above the `p`. Integration points at/below
                                                    // the template's foreign base predate the
                                                    // template element and sit below its scope
                                                    // stop, so they do not block.
                                                    let ordinary_blocked = html_ancestor_counts
                                                        .rposition_from("p", anc_base)
                                                        .is_some_and(|opos| {
                                                            foreign_html_stack
                                                                .has_scope_stop_seq_gt_for(
                                                                    "p",
                                                                    html_ancestor_seqs[opos],
                                                                )
                                                                || foreign_elem_integration
                                                                    .iter()
                                                                    .any(|&p| {
                                                                        p >= template_foreign_base
                                                                    })
                                                        });
                                                    if !segment_blocked && !ordinary_blocked {
                                                        handle_ordinary_html_end_tag(
                                                            &mut html_ancestor_stack,
                                                            &mut html_ancestor_counts,
                                                            &mut html_ancestor_seqs,
                                                            anc_base,
                                                            &tname,
                                                            &SPECIAL_HTML_TAGS,
                                                        );
                                                    }
                                                }
                                            }
                                        } else {
                                            // In-select-in-table (template
                                            // segment twin): table-family
                                            // ends pop the segment select.
                                            // Bounded by the INNERMOST
                                            // enclosing template (mirrors the
                                            // start-tag twin's
                                            // `tpl_innermost_seq` and the
                                            // ordinary end-tag twin's
                                            // `boundary_seq` below): the
                                            // outer `template_open_seq` alone
                                            // still saw a select/table opened
                                            // in an OUTER template before a
                                            // nested one, so a table-family
                                            // end inside the nested template
                                            // wrongly popped that select —
                                            // the in-select-in-table reset
                                            // scan stops at the innermost
                                            // template ancestor.
                                            if matches!(
                                                tname.as_str(),
                                                "caption"
                                                    | "table"
                                                    | "tbody"
                                                    | "tfoot"
                                                    | "thead"
                                                    | "tr"
                                                    | "td"
                                                    | "th"
                                            ) {
                                                let anc_base_tpl = template_html_base
                                                    .min(html_ancestor_stack.len());
                                                let mut boundary_seq = template_open_seq;
                                                if anc_base_tpl > 0 {
                                                    boundary_seq = boundary_seq
                                                        .max(html_ancestor_seqs[anc_base_tpl - 1]);
                                                }
                                                if let Some(TemplateMarker::Foreign(mpos)) =
                                                    template_marker_stack.last()
                                                {
                                                    if let Some(&s) =
                                                        foreign_html_stack.seqs.get(*mpos)
                                                    {
                                                        boundary_seq = boundary_seq.max(s);
                                                    }
                                                }
                                                let depth_now = foreign_stack.len();
                                                // Cross-stack (round-56): sel/table may
                                                // sit in the ordinary template stack
                                                // (`anc_base_tpl`) or in this segment
                                                // (`boundary_seq`-bounded), mirroring the
                                                // ordinary end-tag twin below.
                                                let ord_sel_seq = html_ancestor_counts
                                                    .rposition_from("select", anc_base_tpl)
                                                    .map(|p| html_ancestor_seqs[p]);
                                                let seg_sel_seq = foreign_html_stack
                                                    .segment_rposition(depth_now, "select")
                                                    .filter(|&p| {
                                                        foreign_html_stack.seq_at(p) > boundary_seq
                                                    })
                                                    .map(|p| foreign_html_stack.seq_at(p));
                                                let sel_seq_opt = [ord_sel_seq, seg_sel_seq]
                                                    .into_iter()
                                                    .flatten()
                                                    .max();
                                                let cross_select_in_table = sel_seq_opt
                                                    .is_some_and(|sel_seq| {
                                                        let ord_tab_seq = html_ancestor_counts
                                                            .rposition_from("table", anc_base_tpl)
                                                            .map(|p| html_ancestor_seqs[p])
                                                            .filter(|s| *s < sel_seq);
                                                        let seg_tab_seq = foreign_html_stack
                                                            .segment_rposition(depth_now, "table")
                                                            .map(|p| foreign_html_stack.seq_at(p))
                                                            .filter(|s| {
                                                                *s < sel_seq && *s > boundary_seq
                                                            });
                                                        let Some(tab_seq) =
                                                            [ord_tab_seq, seg_tab_seq]
                                                                .into_iter()
                                                                .flatten()
                                                                .max()
                                                        else {
                                                            return false;
                                                        };
                                                        let between =
                                                            |s: u64| s > tab_seq && s < sel_seq;
                                                        let ord_block =
                                                            ["template"].iter().any(|n| {
                                                                html_ancestor_counts
                                                                    .rposition_from(n, anc_base_tpl)
                                                                    .is_some_and(|p| {
                                                                        between(
                                                                            html_ancestor_seqs[p],
                                                                        )
                                                                    })
                                                            });
                                                        let seg_block =
                                                            ["template"].iter().any(|n| {
                                                                foreign_html_stack
                                                                    .segment_rposition(depth_now, n)
                                                                    .is_some_and(|p| {
                                                                        between(
                                                                            foreign_html_stack
                                                                                .seq_at(p),
                                                                        )
                                                                    })
                                                            });
                                                        !ord_block && !seg_block
                                                    });
                                                if cross_select_in_table {
                                                    if let Some(pos) = html_ancestor_counts
                                                        .rposition_from("select", anc_base_tpl)
                                                    {
                                                        html_ancestor_truncate(
                                                            &mut html_ancestor_stack,
                                                            &mut html_ancestor_counts,
                                                            &mut html_ancestor_seqs,
                                                            pos,
                                                        );
                                                    }
                                                    if let Some(pos) = foreign_html_stack
                                                        .segment_rposition(depth_now, "select")
                                                        .filter(|&p| {
                                                            foreign_html_stack.seq_at(p)
                                                                > boundary_seq
                                                        })
                                                    {
                                                        foreign_html_stack.truncate(pos);
                                                    }
                                                }
                                            }
                                            // Segment-select-blocked `</form>`
                                            // (round-56, template twin of the main
                                            // scanner): a select in this segment
                                            // above the segment form (bounded by
                                            // the innermost template) makes the
                                            // handler refuse the pop-through, and
                                            // the form pointer must survive.
                                            let seg_select_blocked_form_tpl = tname == "form" && {
                                                let anc_base_f = template_html_base
                                                    .min(html_ancestor_stack.len());
                                                let mut bound_f = template_open_seq;
                                                if anc_base_f > 0 {
                                                    bound_f = bound_f
                                                        .max(html_ancestor_seqs[anc_base_f - 1]);
                                                }
                                                if let Some(TemplateMarker::Foreign(mpos)) =
                                                    template_marker_stack.last()
                                                {
                                                    if let Some(&s) =
                                                        foreign_html_stack.seqs.get(*mpos)
                                                    {
                                                        bound_f = bound_f.max(s);
                                                    }
                                                }
                                                let depth_f = foreign_stack.len();
                                                foreign_html_stack
                                                    .segment_rposition(depth_f, "select")
                                                    .filter(|&p| {
                                                        foreign_html_stack.seq_at(p) > bound_f
                                                    })
                                                    .is_some_and(|sel_pos| {
                                                        foreign_html_stack
                                                            .segment_rposition(depth_f, "form")
                                                            .is_none_or(|form_pos| {
                                                                sel_pos > form_pos
                                                            })
                                                    })
                                            };
                                            let matched = handle_foreign_html_end_tag(
                                                &mut foreign_html_stack,
                                                foreign_stack.len(),
                                                &tname,
                                                &SPECIAL_HTML_TAGS,
                                            );
                                            // In-body pop-through of an
                                            // HTML ancestor below the
                                            // foreign root (template
                                            // mirror of the main scanner).
                                            let mut popped_ancestor = false;
                                            if !matched
                                                && !matches!(
                                                    tname.as_str(),
                                                    "br" | "template"
                                                        | "svg"
                                                        | "math"
                                                        | "script"
                                                        | "style"
                                                        | "title"
                                                        | "textarea"
                                                        | "xmp"
                                                        | "iframe"
                                                        | "noembed"
                                                        | "noframes"
                                                        | "noscript"
                                                        | "plaintext"
                                                )
                                            {
                                                popped_ancestor = pop_through_html_ancestor(
                                                    &mut html_ancestor_stack,
                                                    &mut html_ancestor_counts,
                                                    &mut html_ancestor_seqs,
                                                    &mut foreign_html_stack,
                                                    &mut foreign_stack,
                                                    &mut foreign_counts,
                                                    &mut foreign_elem_stack,
                                                    &mut foreign_elem_counts,
                                                    &mut foreign_elem_integration,
                                                    &tname,
                                                );
                                            }
                                            // In-template `</form>` reaching the in-body
                                            // handlers clears the template form pointer
                                            // (mirror of the main scanner's foreign clear).
                                            if tname == "form"
                                                && !(seg_select_blocked_form_tpl
                                                    && !matched
                                                    && !popped_ancestor)
                                                && (matched
                                                    || popped_ancestor
                                                    || below_now
                                                    || cur_kind_now != 0
                                                    || foreign_elem_counts
                                                        .rposition("form")
                                                        .is_none_or(|pos| {
                                                            foreign_html_stack.any_elem_len_gt(pos)
                                                        }))
                                            {
                                                template_form_pointer = false;
                                            }
                                            if !matched
                                                && !popped_ancestor
                                                && tname != "br"
                                                && tname != "p"
                                                && !below_now
                                            {
                                                if foreign_elem_counts.contains_key(&tname) {
                                                    if let Some(pos) =
                                                        foreign_elem_counts.rposition(&tname)
                                                    {
                                                        // Blocked when an HTML element in ANY
                                                        // segment sits above the matched foreign
                                                        // element (not just the deepest segment).
                                                        if !foreign_html_stack.any_elem_len_gt(pos)
                                                        {
                                                            foreign_elem_truncate_with_roots(
                                                                &mut foreign_elem_stack,
                                                                &mut foreign_elem_counts,
                                                                &mut foreign_elem_integration,
                                                                &mut foreign_stack,
                                                                &mut foreign_counts,
                                                                &mut foreign_html_stack,
                                                                pos,
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        // Ordinary end tag inside the
                                        // template on an HTML current
                                        // node: in-body rules (scope /
                                        // special walk) bounded by the
                                        // template base — a pre-template
                                        // ancestor (`<div><template></div>`)
                                        // is not closable from inside
                                        // the template, and truncating
                                        // through a scope stop would
                                        // erase a later blocker.
                                        let anc_base =
                                            template_html_base.min(html_ancestor_stack.len());
                                        // Ancestry-seq boundary of the
                                        // innermost template contents:
                                        // depth-0 foreign entries at/below
                                        // it were opened outside this
                                        // template and are not closable
                                        // from inside (mirrors `anc_base`
                                        // for the ordinary stack).
                                        let mut boundary_seq = template_open_seq;
                                        if anc_base > 0 {
                                            boundary_seq =
                                                boundary_seq.max(html_ancestor_seqs[anc_base - 1]);
                                        }
                                        if let Some(TemplateMarker::Foreign(mpos)) =
                                            template_marker_stack.last()
                                        {
                                            if let Some(&s) = foreign_html_stack.seqs.get(*mpos) {
                                                boundary_seq = boundary_seq.max(s);
                                            }
                                        }
                                        let depth0_select_open = foreign_html_stack
                                            .segment_rposition(0, "select")
                                            .is_some_and(|pos| {
                                                foreign_html_stack.seq_at(pos) > boundary_seq
                                            });
                                        // In-select-in-table (template
                                        // ordinary twin): table-family ends
                                        // pop the select and reprocess.
                                        let select_in_table_end_tpl = matches!(
                                            tname.as_str(),
                                            "caption"
                                                | "table"
                                                | "tbody"
                                                | "tfoot"
                                                | "thead"
                                                | "tr"
                                                | "td"
                                                | "th"
                                        ) && {
                                            let ord_sel_seq = html_ancestor_counts
                                                .rposition_from("select", anc_base)
                                                .map(|p| html_ancestor_seqs[p]);
                                            let seg_sel_seq = foreign_html_stack
                                                .segment_rposition(0, "select")
                                                .filter(|&p| {
                                                    foreign_html_stack.seq_at(p) > boundary_seq
                                                })
                                                .map(|p| foreign_html_stack.seq_at(p));
                                            let sel_seq_opt = [ord_sel_seq, seg_sel_seq]
                                                .into_iter()
                                                .flatten()
                                                .max();
                                            sel_seq_opt.is_some_and(|sel_seq| {
                                                let ord_tab_seq = html_ancestor_counts
                                                    .rposition_from("table", anc_base)
                                                    .map(|p| html_ancestor_seqs[p])
                                                    .filter(|s| *s < sel_seq);
                                                let seg_tab_seq = foreign_html_stack
                                                    .segment_rposition(0, "table")
                                                    .map(|p| foreign_html_stack.seq_at(p))
                                                    .filter(|s| *s < sel_seq && *s > boundary_seq);
                                                let Some(tab_seq) = [ord_tab_seq, seg_tab_seq]
                                                    .into_iter()
                                                    .flatten()
                                                    .max()
                                                else {
                                                    return false;
                                                };
                                                let between = |s: u64| s > tab_seq && s < sel_seq;
                                                let ord_block = ["template"].iter().any(|n| {
                                                    html_ancestor_counts
                                                        .rposition_from(n, anc_base)
                                                        .is_some_and(|p| {
                                                            between(html_ancestor_seqs[p])
                                                        })
                                                });
                                                let seg_block = ["template"].iter().any(|n| {
                                                    foreign_html_stack
                                                        .segment_rposition(0, n)
                                                        .is_some_and(|p| {
                                                            between(foreign_html_stack.seq_at(p))
                                                        })
                                                });
                                                !ord_block && !seg_block
                                            })
                                        };
                                        // In-select mode inside the
                                        // template (mirror of the main
                                        // scanner): select-content end
                                        // tags only while a `select`
                                        // opened inside this template is open.
                                        if (html_ancestor_counts
                                            .rposition_from("select", anc_base)
                                            .is_some()
                                            || depth0_select_open)
                                            && !matches!(
                                                tname.as_str(),
                                                "option" | "optgroup" | "select" | "script"
                                            )
                                            && !select_in_table_end_tpl
                                        {
                                            // Ignored in-select end tag.
                                            // `</script>` is exempt (it
                                            // pops the script element even
                                            // in-select, like the main
                                            // scanner's ordinary gate).
                                        } else {
                                            if select_in_table_end_tpl {
                                                if let Some(pos) = html_ancestor_counts
                                                    .rposition_from("select", anc_base)
                                                {
                                                    html_ancestor_truncate(
                                                        &mut html_ancestor_stack,
                                                        &mut html_ancestor_counts,
                                                        &mut html_ancestor_seqs,
                                                        pos,
                                                    );
                                                }
                                                if let Some(pos) = foreign_html_stack
                                                    .segment_rposition(0, "select")
                                                    .filter(|&p| {
                                                        foreign_html_stack.seq_at(p) > boundary_seq
                                                    })
                                                {
                                                    foreign_html_stack.truncate(pos);
                                                }
                                            }
                                            // An in-template `</form>`
                                            // reaching the in-body handlers
                                            // clears the template form
                                            // pointer (mirror of the main
                                            // scanner's ordinary clear),
                                            // even when no form element is
                                            // on the in-template stack.
                                            if tname == "form" {
                                                template_form_pointer = false;
                                            }
                                            // Depth-0 foreign consult
                                            // (mirror of the main
                                            // scanner): entries opened
                                            // inside this template in
                                            // the foreign stack at depth
                                            // 0 handle the pop in their
                                            // segment; nearest-by-seq
                                            // wins, bounded by the
                                            // template boundary, with
                                            // ordinary descendants of
                                            // the target truncated.
                                            let is_heading = matches!(
                                                tname.as_str(),
                                                "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                                            );
                                            let d0_pos = (if is_heading {
                                                ["h1", "h2", "h3", "h4", "h5", "h6"]
                                                    .iter()
                                                    .filter_map(|h| {
                                                        foreign_html_stack.segment_rposition(0, h)
                                                    })
                                                    .max()
                                            } else {
                                                foreign_html_stack.segment_rposition(0, &tname)
                                            })
                                            .filter(|&pos| {
                                                foreign_html_stack.seq_at(pos) > boundary_seq
                                            });
                                            let ord_pos = if is_heading {
                                                ["h1", "h2", "h3", "h4", "h5", "h6"]
                                                    .iter()
                                                    .filter_map(|h| {
                                                        html_ancestor_counts
                                                            .rposition_from(h, anc_base)
                                                    })
                                                    .max()
                                            } else {
                                                html_ancestor_counts
                                                    .rposition_from(&tname, anc_base)
                                            };
                                            let ord_nearer = matches!(
                                                (d0_pos, ord_pos),
                                                (Some(d), Some(o))
                                                    if html_ancestor_seqs[o]
                                                        > foreign_html_stack.seq_at(d)
                                            );
                                            let mut handled_depth0 = false;
                                            if !ord_nearer {
                                                if let Some(dpos) = d0_pos {
                                                    handled_depth0 = true;
                                                    let target_seq =
                                                        foreign_html_stack.seq_at(dpos);
                                                    let cross_blocked = scope_stop_tags_for(&tname)
                                                        .iter()
                                                        .any(|stop| {
                                                            html_ancestor_counts
                                                                .rposition_from(stop, anc_base)
                                                                .is_some_and(|spos| {
                                                                    html_ancestor_seqs[spos]
                                                                        > target_seq
                                                                })
                                                        });
                                                    // Any-other walk: a SPECIAL
                                                    // ordinary entry (inside this
                                                    // template) inserted after
                                                    // the depth-0 target blocks
                                                    // the pop-through too.
                                                    let cross_special_blocked =
                                                        is_any_other_end_tag(&tname)
                                                            && SPECIAL_HTML_TAGS.iter().any(
                                                                |name| {
                                                                    html_ancestor_counts
                                                                        .rposition_from(
                                                                            name, anc_base,
                                                                        )
                                                                        .is_some_and(|spos| {
                                                                            html_ancestor_seqs[spos]
                                                                                > target_seq
                                                                        })
                                                                },
                                                            );
                                                    if !cross_blocked && !cross_special_blocked {
                                                        let matched = handle_foreign_html_end_tag(
                                                            &mut foreign_html_stack,
                                                            0,
                                                            &tname,
                                                            &SPECIAL_HTML_TAGS,
                                                        );
                                                        if matched && tname != "form" {
                                                            let keep = anc_base.max(
                                                                html_ancestor_seqs.partition_point(
                                                                    |&s| s < target_seq,
                                                                ),
                                                            );
                                                            html_ancestor_truncate(
                                                                &mut html_ancestor_stack,
                                                                &mut html_ancestor_counts,
                                                                &mut html_ancestor_seqs,
                                                                keep,
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                            if !handled_depth0 {
                                                let ord_blocked = ord_pos.is_some_and(|opos| {
                                                    foreign_html_stack.has_scope_stop_seq_gt_for(
                                                        &tname,
                                                        html_ancestor_seqs[opos],
                                                    )
                                                });
                                                // Any-other walk, reverse
                                                // direction: a SPECIAL depth-0
                                                // entry inserted after the
                                                // ordinary target blocks it too.
                                                let ord_special_blocked =
                                                    is_any_other_end_tag(&tname)
                                                        && ord_pos.is_some_and(|opos| {
                                                            SPECIAL_HTML_TAGS.iter().any(|name| {
                                                                foreign_html_stack.has_name_seq_gt(
                                                                    name,
                                                                    html_ancestor_seqs[opos],
                                                                )
                                                            })
                                                        });
                                                if !ord_blocked && !ord_special_blocked {
                                                    // Mirror of the depth-0
                                                    // foreign-match path above:
                                                    // a matched ordinary pop
                                                    // cross-truncates the
                                                    // FOREIGN stack by seq —
                                                    // depth-0 entries inserted
                                                    // after the ordinary target
                                                    // are its descendants in
                                                    // the combined stack and
                                                    // leave with it (except
                                                    // `form`, which removes
                                                    // only its own node).
                                                    let target_seq = ord_pos
                                                        .map(|opos| html_ancestor_seqs[opos]);
                                                    let matched = handle_ordinary_html_end_tag(
                                                        &mut html_ancestor_stack,
                                                        &mut html_ancestor_counts,
                                                        &mut html_ancestor_seqs,
                                                        anc_base,
                                                        &tname,
                                                        &SPECIAL_HTML_TAGS,
                                                    );
                                                    if matched && tname != "form" {
                                                        if let Some(target_seq) = target_seq {
                                                            let keep_fh = foreign_html_stack
                                                                .seqs
                                                                .partition_point(|&s| {
                                                                    s < target_seq
                                                                });
                                                            foreign_html_stack.truncate(keep_fh);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            // Depth-1 `</template>`: fall through to the
                            // checks below / generic raw-end handling.
                        }
                    }
                    // Fallthrough recognitions only in HTML content: inside
                    // foreign content in the template a `<script>`/`<style>`
                    // is a foreign element and a `</template>` does not
                    // close the HTML template depth.
                    if foreign_stack.is_empty() && end_tag_at(i, b"<script") {
                        template_nested = "script".to_string();
                        template_script_escape = 0;
                        // Consume the whole start tag (quoted attributes
                        // respected) before entering nested script data:
                        // advancing only past the name left the attribute
                        // area to the byte-wise fallthrough below, where a
                        // `</script>`/`</template>` spelled inside a quoted
                        // value leaked as markup.
                        i = skip_tag_tail(i + 7);
                        continue;
                    }
                    // `<style>` is not a select-content token: while a
                    // `select` opened inside this template is open it is
                    // ignored and must not enter nested raw-text state
                    // (the `<script>`/`<template>` recognitions above and
                    // below ARE select-content tokens and still fire).
                    let style_in_select = html_ancestor_counts
                        .rposition_from("select", template_html_base.min(html_ancestor_stack.len()))
                        .is_some();
                    if foreign_stack.is_empty() && !style_in_select && end_tag_at(i, b"<style") {
                        template_nested = "style".to_string();
                        i = skip_tag_tail(i + 6);
                        continue;
                    }
                    if foreign_stack.is_empty() && end_tag_at(i, b"<template") {
                        push_nested_template_marker!();
                        template_depth += 1;
                        i = skip_tag_tail(i + 9);
                        continue;
                    }
                    if foreign_stack.is_empty() && end_tag_at(i, &raw_end) && template_depth > 1 {
                        template_depth -= 1;
                        pop_nested_template_marker!();
                        // Consume the end tag's tail (quoted attributes
                        // respected): advancing only past the name left
                        // the tail to the byte-wise recognitions above,
                        // where a `</template>` spelled inside a quoted
                        // value decremented the depth a second time.
                        i = skip_tag_tail(i + raw_end.len());
                        continue;
                    }
                    if end_tag_at(i, &raw_end) && template_depth == 1 {
                        // Foreign end-tag walk for a depth-1 `</template>`:
                        // walking the open-element stack top-down, a FOREIGN
                        // element named `template` opened inside this
                        // template matches first and closes only itself (the
                        // HTML template stays open — pop it and stay in the
                        // template);
                        // otherwise the walk reaches the HTML template
                        // element and the token goes to the in-template
                        // rules: fall through to the generic raw-end
                        // handling below, closing the template AND every
                        // foreign element opened inside it.
                        let base = template_foreign_base.min(foreign_elem_stack.len());
                        if let Some(pos) = foreign_elem_counts.rposition_from("template", base) {
                            if !foreign_html_stack.any_elem_len_gt(pos) {
                                // Pop the matched FOREIGN template element (and
                                // anything above it): the HTML template stays
                                // open, the end tag is consumed as a tag, and
                                // the foreign HTML stack truncates with the
                                // removed roots (no stale deeper entries).
                                foreign_elem_truncate_with_roots(
                                    &mut foreign_elem_stack,
                                    &mut foreign_elem_counts,
                                    &mut foreign_elem_integration,
                                    &mut foreign_stack,
                                    &mut foreign_counts,
                                    &mut foreign_html_stack,
                                    pos,
                                );
                                i = skip_tag_tail(i + raw_end.len());
                                continue;
                            }
                            // HTML element above the foreign template: fall
                            // through to the in-template close below.
                        }
                        foreign_elem_truncate(
                            &mut foreign_elem_stack,
                            &mut foreign_elem_counts,
                            &mut foreign_elem_integration,
                            template_foreign_base,
                        );
                        foreign_stack_truncate(
                            &mut foreign_stack,
                            &mut foreign_counts,
                            template_root_base,
                        );
                        let html_keep = foreign_html_stack
                            .first_seq_gt(template_open_seq)
                            .unwrap_or_else(|| foreign_html_stack.open.len());
                        foreign_html_stack.truncate(html_keep);
                    } else if !end_tag_at(i, &raw_end) || !foreign_stack.is_empty() {
                        // Tokenise a following tag instead of byte-skipping
                        // its interior with `i += 1`: a start/end tag that
                        // reaches this fallthrough (the recognitions above
                        // are gated on HTML content) would otherwise have
                        // its attribute area scanned as template text, so a
                        // `</template>`/`<script` spelled inside a quoted
                        // attribute value leaked as markup. Consuming the
                        // tag tail (quotes respected) keeps quoted text
                        // data. Plain text bytes still advance one by one.
                        if lower_bytes[i] == b'<' {
                            let mut j = i + 1;
                            if lower_bytes.get(j) == Some(&b'/') {
                                j += 1;
                            }
                            if lower_bytes.get(j).is_some_and(|b| b.is_ascii_alphabetic()) {
                                while j < limit
                                    && !lower_bytes[j].is_ascii_whitespace()
                                    && lower_bytes[j] != b'/'
                                    && lower_bytes[j] != b'>'
                                {
                                    j += 1;
                                }
                                i = skip_tag_tail(j);
                                continue;
                            }
                        }
                        // In-column-group text (template twin of the main
                        // scanner's character rule): a non-whitespace
                        // character token while a colgroup opened inside
                        // this template is the combined current node pops
                        // it (bounded by the innermost template seq).
                        if !matches!(lower_bytes[i], b' ' | b'\t' | b'\n' | 0x0C | b'\r' | 0x00) {
                            let anc_base_cg = template_html_base.min(html_ancestor_stack.len());
                            let mut bound_cg = template_open_seq;
                            if anc_base_cg > 0 {
                                bound_cg = bound_cg.max(html_ancestor_seqs[anc_base_cg - 1]);
                            }
                            if let Some(TemplateMarker::Foreign(mpos)) =
                                template_marker_stack.last()
                            {
                                if let Some(&s) = foreign_html_stack.seqs.get(*mpos) {
                                    bound_cg = bound_cg.max(s);
                                }
                            }
                            let ord_seq_cg = html_ancestor_seqs.last().copied();
                            let fh_seq_cg = foreign_html_stack.seqs.last().copied();
                            let ord_top_cg = match (ord_seq_cg, fh_seq_cg) {
                                (Some(o), Some(f)) => o > f,
                                (Some(_), None) => true,
                                _ => false,
                            };
                            if ord_top_cg {
                                if html_ancestor_stack.last().map(String::as_str)
                                    == Some("colgroup")
                                    && ord_seq_cg.is_some_and(|s| s > bound_cg)
                                {
                                    html_ancestor_pop(
                                        &mut html_ancestor_stack,
                                        &mut html_ancestor_counts,
                                        &mut html_ancestor_seqs,
                                    );
                                }
                            } else if fh_seq_cg.is_some()
                                && foreign_html_stack.open.last().map(String::as_str)
                                    == Some("colgroup")
                                && fh_seq_cg.is_some_and(|s| s > bound_cg)
                            {
                                foreign_html_stack.pop_entry();
                            }
                        }
                        i += 1;
                        continue;
                    }
                    // Depth-1 `</template>`: fall through to the generic raw-end
                    // handling below, which switches to parsing the end tag.
                }
                let is_script = raw_tag == "script";
                if is_script && script_escape == 1 && end_tag_at(i, b"<script") {
                    // Nested `<script` inside escaped script data: entering the
                    // double-escaped state, where the next `</script>` only drops
                    // back to single-escaped instead of ending the element.
                    script_escape = 2;
                    i += 7;
                    continue;
                }
                if end_tag_at(i, &raw_end) {
                    if is_script && script_escape == 2 {
                        script_escape = 1;
                        i += raw_end.len();
                        continue;
                    }
                    if raw_tag == "template" && template_depth > 1 {
                        template_depth -= 1;
                        pop_nested_template_marker!();
                        // Same tail consumption as the template-contents
                        // recognition above: a quoted `</template>` in
                        // this end tag's attributes is text, not a
                        // second nested close.
                        i = skip_tag_tail(i + raw_end.len());
                        continue;
                    }
                    // Real end tag: switch to parsing it as a (closing) tag.
                    in_tag = true;
                    cur_tag_start = i;
                    tag_closing = true;
                    tag_name = raw_tag.clone();
                    scanner = TagAttrScanner::default();
                    let end_len = raw_end.len();
                    raw_end.clear();
                    raw_tag.clear();
                    script_escape = 0;
                    template_depth = 0;
                    template_marker_stack.clear();
                    template_form_pointer = false;
                    template_nested.clear();
                    template_in_comment = false;
                    template_in_bogus_comment = false;
                    template_bogus_is_doctype = false;
                    template_bogus_doctype_quote = None;
                    template_script_escape = 0;
                    i += end_len;
                    continue;
                }
                if is_script {
                    // Abrupt `<!-->` / `<!--->` in script data: back to
                    // plain script data, NOT the escaped state.
                    if script_escape == 0 && window.starts_with(b"<!-->") {
                        i += 5;
                        continue;
                    }
                    if script_escape == 0 && window.starts_with(b"<!--->") {
                        i += 6;
                        continue;
                    }
                    if script_escape == 0 && window.starts_with(b"<!--") {
                        script_escape = 1;
                        i += 4;
                        continue;
                    }
                    // No `--!>` exit: WHATWG §13.2.5.22/29 escaped and
                    // double-escaped dash-dash states have no `!`
                    // transition (`!` is ordinary escaped data reconsumed
                    // in the same state), so `--!>` does not leave the
                    // escaped/double-escaped state — the following
                    // `</script>` in double-escaped data still only drops
                    // back to single-escaped. Only `-->` exits (to plain).
                    if script_escape > 0 && window.starts_with(b"-->") {
                        script_escape = 0;
                        i += 3;
                        continue;
                    }
                } else if raw_tag == "template" && end_tag_at(i, b"<template") {
                    push_nested_template_marker!();
                    template_depth += 1;
                    // Consume the whole start tag (quoted attributes
                    // respected), mirroring the template-contents
                    // `<template>` recognition at the fallthrough above:
                    // advancing only past the name left the attribute
                    // area to the byte-wise loop below, where a
                    // `</template>`/`<script` spelled inside a quoted
                    // value leaked as markup.
                    i = skip_tag_tail(i + 9);
                    continue;
                }
                i += 1;
                continue;
            }
            if in_tag {
                // Attribute state machine: quotes only open a value after `=`
                // in name state; `=`/quotes inside values or names are data;
                // `>` ends the tag from any non-quoted state.
                let state_before = scanner.state;
                let ended = scanner.feed(lower_bytes[i]);
                i += 1;
                if ended {
                    in_tag = false;
                    // Foreign-content tracking: `<svg>`/`<math>` start tags
                    // (outside foreign content) push; their end tags pop.
                    // Inside foreign content, HTML raw-text elements do not
                    // switch state — a foreign `<script>` is not script data.
                    let was_foreign = !foreign_stack.is_empty();
                    // Self-closing only when `>` immediately follows `/`
                    // (no backward scan across whitespace/values).
                    let self_closing = matches!(
                        state_before,
                        TagAttrState::BetweenAttrs | TagAttrState::AfterAttrName
                    ) && lower_bytes.get(i.wrapping_sub(2)) == Some(&b'/');
                    // Current foreign node BEFORE this tag is processed:
                    // an integration point only when no HTML element of
                    // the CURRENT root is already open below it (below an
                    // HTML element the current node is that element);
                    // HTML elements of OUTER roots (depth < current) do
                    // not count — below-HTML resets per nested root.
                    let cur_kind = foreign_elem_stack.last().map(|(_, k, _)| *k).unwrap_or(0);
                    let below_html = foreign_html_stack.has_depth(foreign_stack.len());
                    let at_integration_point = !below_html && cur_kind != 0;
                    // In-select mode (foreign content): an HTML `select`
                    // open in the current segment switches token handling
                    // to the in-select rules — most start tags (incl.
                    // svg/math roots) are ignored there, and input/
                    // keygen/textarea/a fresh select pop through it.
                    let in_select_now = foreign_html_stack.seg_has(foreign_stack.len(), "select");
                    // `svg`/`math` starts while ANY select is open (this
                    // segment, or the ordinary stack below the foreign
                    // root): in-select mode ignores the token outright,
                    // so no foreign root is pushed from inside a select.
                    let svg_in_select =
                        in_select_now || html_ancestor_counts.contains_key("select");
                    // A `<frameset>` token processed as HTML while
                    // frameset-ok is "not ok" is ignored outright: it must
                    // neither latch frameset context nor be inserted below.
                    let frameset_ignored = !tag_closing
                        && tag_name == "frameset"
                        && !frameset_ok
                        && (!was_foreign || below_html || at_integration_point);
                    if tag_closing {
                        if tag_name == "svg" || tag_name == "math" {
                            // Only pop the matching foreign element when the
                            // current node is foreign: while an HTML element
                            // of THIS root's subtree is still open — in its
                            // own segment OR in any deeper nested root
                            // (`has_depth_gt`, not just depth pos + 1) —
                            // this end tag is ignored and the root stays open.
                            if foreign_counts.contains_key(&tag_name) {
                                // Nearest-root lookup from the position
                                // index: a BLOCKED close (HTML open at or
                                // below the root, in any deeper root)
                                // truncates nothing, so the old linear
                                // rposition rescanned every nested root
                                // on each repeat.
                                if let Some(pos) = foreign_counts.rposition(&tag_name) {
                                    if !foreign_html_stack.has_depth_gt(pos) {
                                        if let Some(hpos) = foreign_html_stack.first_depth_gt(pos) {
                                            foreign_html_stack.truncate(hpos);
                                        }
                                        foreign_stack_truncate(
                                            &mut foreign_stack,
                                            &mut foreign_counts,
                                            pos,
                                        );
                                        if foreign_elem_counts.contains_key(&tag_name) {
                                            if let Some(pos) =
                                                foreign_elem_counts.rposition(&tag_name)
                                            {
                                                foreign_elem_truncate(
                                                    &mut foreign_elem_stack,
                                                    &mut foreign_elem_counts,
                                                    &mut foreign_elem_integration,
                                                    pos,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        } else if was_foreign {
                            // `</br>`/`</p>` from a plain foreign current
                            // node are end-tag BREAKOUTS: pop foreign
                            // ancestors to the integration/HTML node, then
                            // process in-body (a br is inserted void; a p
                            // is closed if one is open there). All other
                            // end tags use the HTML segment rules: specific
                            // tags generate implied end tags and pop
                            // through their match, any-other tags are
                            // ignored through a SPECIAL element above the
                            // match; an unmatched tag on a plain foreign
                            // current node pops the foreign element stack.
                            if (tag_name == "br" || tag_name == "p")
                                && !below_html
                                && !at_integration_point
                            {
                                pop_foreign_ancestors_for_breakout(
                                    &mut foreign_stack,
                                    &mut foreign_counts,
                                    &mut foreign_elem_stack,
                                    &mut foreign_elem_counts,
                                    &mut foreign_elem_integration,
                                    &mut foreign_html_stack,
                                );
                                if tag_name == "p" {
                                    // Cross-stack nearest/scope precheck
                                    // BEFORE the segment handler: ancestry
                                    // seqs order the combined stack, so the
                                    // NEAREST `p` wins — an ordinary `p`
                                    // opened after the segment `p` (depth-0
                                    // segment entries and ordinary entries
                                    // interleave across breakouts) must be
                                    // closed by the ordinary fallback, not
                                    // by popping the older segment `p` here.
                                    // And an ordinary button-scope stop
                                    // opened after the segment `p` blocks
                                    // the segment close (and the whole
                                    // token: the stop sits above every `p`
                                    // below it in the combined search).
                                    let seg_pos = foreign_html_stack
                                        .segment_rposition(foreign_stack.len(), "p");
                                    let ord_pos = html_ancestor_counts.rposition("p");
                                    let ord_nearer = matches!(
                                        (seg_pos, ord_pos),
                                        (Some(sp), Some(op))
                                            if html_ancestor_seqs[op]
                                                > foreign_html_stack.seq_at(sp)
                                    );
                                    let seg_cross_blocked = seg_pos.is_some_and(|sp| {
                                        let seg_seq = foreign_html_stack.seq_at(sp);
                                        scope_stop_tags_for("p").iter().any(|stop| {
                                            html_ancestor_counts.rposition(stop).is_some_and(
                                                |spos| html_ancestor_seqs[spos] > seg_seq,
                                            )
                                        })
                                    });
                                    let mut matched = false;
                                    let mut cross_blocked_token = false;
                                    if seg_cross_blocked && !ord_nearer {
                                        cross_blocked_token = true;
                                    } else if !ord_nearer {
                                        matched = handle_foreign_html_end_tag(
                                            &mut foreign_html_stack,
                                            foreign_stack.len(),
                                            &tag_name,
                                            &SPECIAL_HTML_TAGS,
                                        );
                                    }
                                    if !matched && !cross_blocked_token {
                                        // The open `p` may live in the
                                        // ORDINARY ancestor stack below
                                        // the foreign root(s) just popped
                                        // (`<p><svg><g></p>`): close it
                                        // there too, or it lingers as a
                                        // phantom ancestor for every
                                        // later auto-close/scope search —
                                        // but only when the segment
                                        // handler's false is not a
                                        // button-scope verdict: no
                                        // button-scope stop above a
                                        // segment `p`, and none above the
                                        // ordinary `p` in ancestry order
                                        // either.
                                        let segment_blocked = foreign_html_stack
                                            .segment_scope_blocked(foreign_stack.len(), "p");
                                        // Foreign scope stops count too: an
                                        // SVG foreignObject/desc/title or a
                                        // MathML text integration point
                                        // (mi/mo/mn/ms/mtext/annotation-xml)
                                        // still open above the ordinary `p`
                                        // is on the button-scope stop list,
                                        // so the search stops there even
                                        // though no HTML scope-stop entry in
                                        // either HTML stack sits above it.
                                        // The breakout pop above stops at
                                        // exactly such an integration point,
                                        // and every foreign scope stop still
                                        // open was pushed after the ordinary
                                        // `p` (ordinary entries are only
                                        // pushed with no foreign root open),
                                        // so presence decides, mirroring
                                        // `pop_through_html_ancestor`'s
                                        // integration-point block.
                                        let ordinary_blocked = html_ancestor_counts
                                            .rposition_from("p", 0)
                                            .is_some_and(|opos| {
                                                foreign_html_stack.has_scope_stop_seq_gt_for(
                                                    "p",
                                                    html_ancestor_seqs[opos],
                                                ) || !foreign_elem_integration.is_empty()
                                            });
                                        if !segment_blocked && !ordinary_blocked {
                                            handle_ordinary_html_end_tag(
                                                &mut html_ancestor_stack,
                                                &mut html_ancestor_counts,
                                                &mut html_ancestor_seqs,
                                                0,
                                                &tag_name,
                                                &SPECIAL_HTML_TAGS,
                                            );
                                        }
                                    }
                                }
                            } else {
                                // In-select-in-table (segment twin): a
                                // table-family end tag pops the open
                                // select (table context: table below the
                                // select, no template between) and is
                                // reprocessed. Cross-stack (round-56): the
                                // select/table may sit in the ordinary
                                // ancestors below the foreign root or in
                                // this segment — ancestry seqs order the
                                // combined stack (mirrors the ordinary
                                // end-tag twin below), and either stack's
                                // select is popped before reprocessing.
                                if matches!(
                                    tag_name.as_str(),
                                    "caption"
                                        | "table"
                                        | "tbody"
                                        | "tfoot"
                                        | "thead"
                                        | "tr"
                                        | "td"
                                        | "th"
                                ) {
                                    let depth_now = foreign_stack.len();
                                    let ord_sel_seq = html_ancestor_counts
                                        .rposition("select")
                                        .map(|p| html_ancestor_seqs[p]);
                                    let seg_sel_seq = foreign_html_stack
                                        .segment_rposition(depth_now, "select")
                                        .map(|p| foreign_html_stack.seq_at(p));
                                    let sel_seq_opt =
                                        [ord_sel_seq, seg_sel_seq].into_iter().flatten().max();
                                    let cross_select_in_table =
                                        sel_seq_opt.is_some_and(|sel_seq| {
                                            let ord_tab_seq = html_ancestor_counts
                                                .rposition("table")
                                                .map(|p| html_ancestor_seqs[p])
                                                .filter(|s| *s < sel_seq);
                                            let seg_tab_seq = foreign_html_stack
                                                .segment_rposition(depth_now, "table")
                                                .map(|p| foreign_html_stack.seq_at(p))
                                                .filter(|s| *s < sel_seq);
                                            let Some(tab_seq) = [ord_tab_seq, seg_tab_seq]
                                                .into_iter()
                                                .flatten()
                                                .max()
                                            else {
                                                return false;
                                            };
                                            let between = |s: u64| s > tab_seq && s < sel_seq;
                                            let ord_block = ["template"].iter().any(|n| {
                                                html_ancestor_counts
                                                    .rposition(n)
                                                    .is_some_and(|p| between(html_ancestor_seqs[p]))
                                            });
                                            let seg_block = ["template"].iter().any(|n| {
                                                foreign_html_stack
                                                    .segment_rposition(depth_now, n)
                                                    .is_some_and(|p| {
                                                        between(foreign_html_stack.seq_at(p))
                                                    })
                                            });
                                            !ord_block && !seg_block
                                        });
                                    if cross_select_in_table {
                                        if let Some(pos) = html_ancestor_counts.rposition("select")
                                        {
                                            html_ancestor_truncate(
                                                &mut html_ancestor_stack,
                                                &mut html_ancestor_counts,
                                                &mut html_ancestor_seqs,
                                                pos,
                                            );
                                        }
                                        if let Some(pos) = foreign_html_stack
                                            .segment_rposition(depth_now, "select")
                                        {
                                            foreign_html_stack.truncate(pos);
                                        }
                                    }
                                }
                                // Segment-select-blocked `</form>` (round-56):
                                // when a `select` in this segment sits above
                                // the segment `form` (or no segment form
                                // exists), the segment handler below refuses
                                // the pop-through and the in-select rules
                                // ignore the token — the form pointer must
                                // then survive (see the clear guard below).
                                let seg_select_blocked_form = tag_name == "form"
                                    && foreign_html_stack
                                        .segment_rposition(foreign_stack.len(), "select")
                                        .is_some_and(|sel_pos| {
                                            foreign_html_stack
                                                .segment_rposition(foreign_stack.len(), "form")
                                                .is_none_or(|form_pos| sel_pos > form_pos)
                                        });
                                let matched = handle_foreign_html_end_tag(
                                    &mut foreign_html_stack,
                                    foreign_stack.len(),
                                    &tag_name,
                                    &SPECIAL_HTML_TAGS,
                                );
                                // In-body pop-through: an end tag naming
                                // an HTML ancestor below the current
                                // foreign root pops through that ancestor
                                // (foreign root included) instead of being
                                // ignored with the root stranded open.
                                let mut popped_ancestor = false;
                                if !matched
                                    && !matches!(
                                        tag_name.as_str(),
                                        "br" | "template"
                                            | "svg"
                                            | "math"
                                            | "script"
                                            | "style"
                                            | "title"
                                            | "textarea"
                                            | "xmp"
                                            | "iframe"
                                            | "noembed"
                                            | "noframes"
                                            | "noscript"
                                            | "plaintext"
                                    )
                                {
                                    popped_ancestor = pop_through_html_ancestor(
                                        &mut html_ancestor_stack,
                                        &mut html_ancestor_counts,
                                        &mut html_ancestor_seqs,
                                        &mut foreign_html_stack,
                                        &mut foreign_stack,
                                        &mut foreign_counts,
                                        &mut foreign_elem_stack,
                                        &mut foreign_elem_counts,
                                        &mut foreign_elem_integration,
                                        &tag_name,
                                    );
                                }
                                // `</form>` processed in-body here (segment
                                // match, ancestor pop-through, or an HTML
                                // current node) clears the form pointer —
                                // other end tags popping the form do not.
                                // A form already popped (e.g. by a `</div>`
                                // truncating through it) matches nothing
                                // above, but the token still reaches this
                                // HTML-segment processing when no FOREIGN
                                // `form` element will consume it below:
                                // clear then too, unless a foreign-element
                                // pop-through is about to handle the token
                                // (a `form` in the foreign element stack
                                // with no HTML element above it).
                                if tag_name == "form"
                                    && !(seg_select_blocked_form && !matched && !popped_ancestor)
                                    && (matched
                                        || popped_ancestor
                                        || below_html
                                        || at_integration_point
                                        || foreign_elem_counts.rposition("form").is_none_or(
                                            |pos| foreign_html_stack.any_elem_len_gt(pos),
                                        ))
                                {
                                    form_pointer = false;
                                }
                                if !matched
                                    && !popped_ancestor
                                    && !below_html
                                    && tag_name != "br"
                                    && tag_name != "p"
                                {
                                    if foreign_elem_counts.contains_key(&tag_name) {
                                        if let Some(pos) = foreign_elem_counts.rposition(&tag_name)
                                        {
                                            // Blocked when an HTML element in ANY segment
                                            // (not just the deepest) sits above the matched
                                            // foreign element: the token is then processed
                                            // by the HTML rules, never a foreign pop-through.
                                            if !foreign_html_stack.any_elem_len_gt(pos) {
                                                foreign_elem_truncate_with_roots(
                                                    &mut foreign_elem_stack,
                                                    &mut foreign_elem_counts,
                                                    &mut foreign_elem_integration,
                                                    &mut foreign_stack,
                                                    &mut foreign_counts,
                                                    &mut foreign_html_stack,
                                                    pos,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        } else {
                            // Ordinary end tag on an HTML current node:
                            // in-body rules in the tracked ancestor
                            // stack — scope stops above the match and
                            // SPECIAL elements above an any-other match
                            // ignore the token instead of truncating
                            // through them (`<div><object></div>` must
                            // keep the object). `template` keeps its
                            // unconditional pop (its own algorithm pops
                            // everything above the template element).
                            // In-select-in-table: a table-family end tag
                            // pops an open select in a table context
                            // (table below the select in either HTML
                            // stack, no template between) and is
                            // reprocessed, instead of being ignored by
                            // the in-select gate below.
                            let select_in_table_end = matches!(
                                tag_name.as_str(),
                                "caption"
                                    | "table"
                                    | "tbody"
                                    | "tfoot"
                                    | "thead"
                                    | "tr"
                                    | "td"
                                    | "th"
                            ) && {
                                let ord_sel_seq = html_ancestor_counts
                                    .rposition("select")
                                    .map(|p| html_ancestor_seqs[p]);
                                let seg_sel_seq = foreign_html_stack
                                    .segment_rposition(0, "select")
                                    .map(|p| foreign_html_stack.seq_at(p));
                                let sel_seq_opt =
                                    [ord_sel_seq, seg_sel_seq].into_iter().flatten().max();
                                sel_seq_opt.is_some_and(|sel_seq| {
                                    let ord_tab_seq = html_ancestor_counts
                                        .rposition("table")
                                        .map(|p| html_ancestor_seqs[p])
                                        .filter(|s| *s < sel_seq);
                                    let seg_tab_seq = foreign_html_stack
                                        .segment_rposition(0, "table")
                                        .map(|p| foreign_html_stack.seq_at(p))
                                        .filter(|s| *s < sel_seq);
                                    let Some(tab_seq) =
                                        [ord_tab_seq, seg_tab_seq].into_iter().flatten().max()
                                    else {
                                        return false;
                                    };
                                    let between = |s: u64| s > tab_seq && s < sel_seq;
                                    let ord_block = ["template"].iter().any(|n| {
                                        html_ancestor_counts
                                            .rposition(n)
                                            .is_some_and(|p| between(html_ancestor_seqs[p]))
                                    });
                                    let seg_block = ["template"].iter().any(|n| {
                                        foreign_html_stack
                                            .segment_rposition(0, n)
                                            .is_some_and(|p| between(foreign_html_stack.seq_at(p)))
                                    });
                                    !ord_block && !seg_block
                                })
                            };
                            if tag_name == "template" {
                                if let Some(pos) = html_ancestor_counts.rposition(&tag_name) {
                                    html_ancestor_truncate(
                                        &mut html_ancestor_stack,
                                        &mut html_ancestor_counts,
                                        &mut html_ancestor_seqs,
                                        pos,
                                    );
                                }
                            } else if (html_ancestor_counts.contains_key("select")
                                || foreign_html_stack.seg_has(0, "select"))
                                && !matches!(
                                    tag_name.as_str(),
                                    "option" | "optgroup" | "select" | "script"
                                )
                                && !select_in_table_end
                            {
                                // In-select mode (ordinary stack,
                                // simplified): end tags other than the
                                // select-content tags are ignored while a
                                // `select` is open — they must not pop
                                // through (or truncate) the select or an
                                // ancestor below it. `</script>` is exempt:
                                // it pops the script element even
                                // in-select (see the handler), or the
                                // script ancestor would SPECIAL-block the
                                // later `</select>`.
                            } else {
                                if select_in_table_end {
                                    // Pop the open select (either stack)
                                    // first; the end tag then reprocesses
                                    // through the handlers below.
                                    if let Some(pos) = html_ancestor_counts.rposition("select") {
                                        html_ancestor_truncate(
                                            &mut html_ancestor_stack,
                                            &mut html_ancestor_counts,
                                            &mut html_ancestor_seqs,
                                            pos,
                                        );
                                    }
                                    if let Some(pos) =
                                        foreign_html_stack.segment_rposition(0, "select")
                                    {
                                        foreign_html_stack.truncate(pos);
                                    }
                                }
                                // A `</form>` reaching the in-body handlers
                                // clears the form pointer (even when no
                                // form element is on the stack, e.g. after
                                // an in-table form) — other end tags that
                                // pop the form leave it set.
                                if tag_name == "form" {
                                    form_pointer = false;
                                }
                                // Depth-0 foreign entries (HTML elements
                                // pushed after a breakout popped every
                                // foreign root) are tracked in the
                                // FOREIGN stack, not the ordinary one:
                                // consult them here. The NEAREST match
                                // by ancestry seq wins; a depth-0 match
                                // handles the pop in its own segment
                                // (its handler's scope/SPECIAL/select
                                // verdicts consume the token), with
                                // ordinary descendants of the target
                                // truncated by seq. An ordinary match
                                // likewise stays blocked by a depth-0
                                // scope stop inserted after it.
                                let is_heading = matches!(
                                    tag_name.as_str(),
                                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                                );
                                let d0_pos = if is_heading {
                                    ["h1", "h2", "h3", "h4", "h5", "h6"]
                                        .iter()
                                        .filter_map(|h| foreign_html_stack.segment_rposition(0, h))
                                        .max()
                                } else {
                                    foreign_html_stack.segment_rposition(0, &tag_name)
                                };
                                let ord_pos = if is_heading {
                                    ["h1", "h2", "h3", "h4", "h5", "h6"]
                                        .iter()
                                        .filter_map(|h| html_ancestor_counts.rposition(h))
                                        .max()
                                } else {
                                    html_ancestor_counts.rposition(&tag_name)
                                };
                                let ord_nearer = matches!(
                                    (d0_pos, ord_pos),
                                    (Some(d), Some(o))
                                        if html_ancestor_seqs[o]
                                            > foreign_html_stack.seq_at(d)
                                );
                                let mut handled_depth0 = false;
                                if !ord_nearer {
                                    if let Some(dpos) = d0_pos {
                                        handled_depth0 = true;
                                        let target_seq = foreign_html_stack.seq_at(dpos);
                                        let cross_blocked =
                                            scope_stop_tags_for(&tag_name).iter().any(|stop| {
                                                html_ancestor_counts.rposition(stop).is_some_and(
                                                    |spos| html_ancestor_seqs[spos] > target_seq,
                                                )
                                            });
                                        // Any-other walk: a SPECIAL element
                                        // in the ORDINARY stack inserted
                                        // after the depth-0 target stands
                                        // above it in the combined stack and
                                        // blocks the pop-through too.
                                        let cross_special_blocked = is_any_other_end_tag(&tag_name)
                                            && SPECIAL_HTML_TAGS.iter().any(|name| {
                                                html_ancestor_counts.rposition(name).is_some_and(
                                                    |spos| html_ancestor_seqs[spos] > target_seq,
                                                )
                                            });
                                        if !cross_blocked && !cross_special_blocked {
                                            let matched = handle_foreign_html_end_tag(
                                                &mut foreign_html_stack,
                                                0,
                                                &tag_name,
                                                &SPECIAL_HTML_TAGS,
                                            );
                                            if matched && tag_name != "form" {
                                                let keep = html_ancestor_seqs
                                                    .partition_point(|&s| s < target_seq);
                                                html_ancestor_truncate(
                                                    &mut html_ancestor_stack,
                                                    &mut html_ancestor_counts,
                                                    &mut html_ancestor_seqs,
                                                    keep,
                                                );
                                            }
                                        }
                                    }
                                }
                                if !handled_depth0 {
                                    let ord_blocked = ord_pos.is_some_and(|opos| {
                                        foreign_html_stack.has_scope_stop_seq_gt_for(
                                            &tag_name,
                                            html_ancestor_seqs[opos],
                                        )
                                    });
                                    // Any-other walk, reverse direction: a
                                    // SPECIAL depth-0 entry inserted after
                                    // the ordinary target blocks it too.
                                    let ord_special_blocked = is_any_other_end_tag(&tag_name)
                                        && ord_pos.is_some_and(|opos| {
                                            SPECIAL_HTML_TAGS.iter().any(|name| {
                                                foreign_html_stack
                                                    .has_name_seq_gt(name, html_ancestor_seqs[opos])
                                            })
                                        });
                                    if !ord_blocked && !ord_special_blocked {
                                        // Mirror of the depth-0 foreign-match
                                        // path above: a matched ordinary pop
                                        // cross-truncates the FOREIGN stack
                                        // by seq — depth-0 entries inserted
                                        // after the ordinary target are its
                                        // descendants in the combined stack
                                        // and leave with it (except `form`,
                                        // which removes only its own node).
                                        let target_seq =
                                            ord_pos.map(|opos| html_ancestor_seqs[opos]);
                                        let matched = handle_ordinary_html_end_tag(
                                            &mut html_ancestor_stack,
                                            &mut html_ancestor_counts,
                                            &mut html_ancestor_seqs,
                                            0,
                                            &tag_name,
                                            &SPECIAL_HTML_TAGS,
                                        );
                                        if matched && tag_name != "form" {
                                            if let Some(target_seq) = target_seq {
                                                let keep_fh = foreign_html_stack
                                                    .seqs
                                                    .partition_point(|&s| s < target_seq);
                                                foreign_html_stack.truncate(keep_fh);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else if (tag_name == "svg" || tag_name == "math")
                        && !self_closing
                        && !svg_in_select
                    {
                        // A foreign svg/math start tag outside in-select.
                        // While a select is open the token is IGNORED
                        // (in-select "any other start tag" rule): pushing
                        // a foreign root here bypassed every in-select
                        // gate below and let a script inside the ignored
                        // svg ride foreign content instead of the select.
                        // Per-element entries: EVERY svg/math start tag
                        // pushes (also nested inside foreign content), so
                        // an inner `</svg>` pops only the inner element
                        // (the rposition truncate above), never the outer.
                        // The nested root resets below-HTML for its subtree
                        // (outer HTML entries carry a smaller depth).
                        // In-column-group: an svg/math start token while
                        // a colgroup is the current node pops the
                        // colgroup first (then the token is reprocessed
                        // in-table) — the root push below bypasses the
                        // HTML-inserted auto-close arms that pop it for
                        // other start tags, so it must happen here too.
                        // Only when the current node really is that
                        // colgroup: top-level, below an HTML element of
                        // this root, or at an integration point (never
                        // under a plain foreign current node, where the
                        // token is foreign content instead).
                        if !was_foreign || below_html || at_integration_point {
                            pop_current_colgroup_for_text!();
                        }
                        // Actual namespace (see the template scanner): only
                        // a root inserted from HTML content (not foreign,
                        // or at/below an HTML node) is a genuine element of
                        // its tag namespace; under a plain foreign current
                        // node the new element takes that node's namespace
                        // (an `svg` in MathML content is a MathML element,
                        // so a `desc` below it is a MathML desc).
                        let actual_ns = if tag_name == "svg"
                            && !below_html
                            && foreign_elem_stack
                                .last()
                                .is_some_and(|(n, _, ns)| n == "annotation-xml" && ns == "math")
                        {
                            // Tree-construction dispatcher: an `svg` start
                            // tag under a MathML annotation-xml element
                            // (ANY encoding) is processed by the HTML rules
                            // and inserts a genuine SVG element — it does
                            // NOT take the parent (MathML) namespace, so a
                            // `desc`/`title` below it is an SVG integration
                            // point.
                            "svg".to_string()
                        } else if was_foreign && !at_integration_point && !below_html {
                            foreign_elem_stack
                                .last()
                                .map(|(_, _, ns)| ns.clone())
                                .unwrap_or_else(|| tag_name.clone())
                        } else {
                            tag_name.clone()
                        };
                        foreign_stack_push(
                            &mut foreign_stack,
                            &mut foreign_counts,
                            tag_name.clone(),
                        );
                        foreign_elem_push(
                            &mut foreign_elem_stack,
                            &mut foreign_elem_counts,
                            &mut foreign_elem_integration,
                            (tag_name.clone(), 0, actual_ns),
                        );
                    } else if tag_name == "svg" || tag_name == "math" {
                        // Self-closing svg/math pops IMMEDIATELY wherever
                        // it appears (incl. at/below an integration
                        // point): the HTML solidus-ignored rule below
                        // does not apply to foreign-root elements, so it
                        // must never fall through into the HTML-inserted
                        // bookkeeping and stay open there. An in-select
                        // svg/math start also lands here: ignored, no
                        // foreign root pushed.
                    } else if was_foreign {
                        // Conditional font breakout: `<font>` breaks out
                        // only with a color/face/size attribute present.
                        let font_breakout = tag_name == "font"
                            && tag_attrs(
                                &lower_bytes[cur_tag_start..i],
                                &html.as_bytes()[cur_tag_start..i],
                            )
                            .iter()
                            .any(|(n, _)| matches!(n.as_str(), "color" | "face" | "size"));
                        let breakout = font_breakout || BREAKOUT_TAGS.contains(&tag_name.as_str());
                        // mglyph/malignmark never process as HTML at a
                        // MathML text integration point.
                        let html_inserted = !frameset_ignored
                            && (below_html
                                || breakout
                                || (at_integration_point
                                    && !(cur_kind == 2
                                        && (tag_name == "mglyph" || tag_name == "malignmark"))));
                        // In-select mode: most start tags are ignored
                        // outright (no HTML insertion, no foreign element,
                        // no breakout pop); the select-content tokens
                        // (option/optgroup/hr/script/template and the
                        // select-popping input/keygen/textarea/select)
                        // still process normally.
                        // In-select-in-table: a table-family start in a
                        // table context pops the select and reprocesses
                        // instead of being ignored here. Cross-stack
                        // (round-56): the select may live in this segment
                        // or in the ordinary ancestors below the foreign
                        // root, and the table below it may live in the
                        // other stack — ancestry seqs order the combined
                        // stack, so the nearest select/table by seq win
                        // (mirrors the ordinary twin below). The actual
                        // pop of either stack's select happens just
                        // before the auto-close inside the inserted arm.
                        let seg_select_in_table_start = matches!(
                            tag_name.as_str(),
                            "caption" | "table" | "tbody" | "tfoot" | "thead" | "tr" | "td" | "th"
                        ) && {
                            let depth_now = foreign_stack.len();
                            let ord_sel_seq = html_ancestor_counts
                                .rposition("select")
                                .map(|p| html_ancestor_seqs[p]);
                            let seg_sel_seq = foreign_html_stack
                                .segment_rposition(depth_now, "select")
                                .map(|p| foreign_html_stack.seq_at(p));
                            let sel_seq_opt =
                                [ord_sel_seq, seg_sel_seq].into_iter().flatten().max();
                            sel_seq_opt.is_some_and(|sel_seq| {
                                let ord_tab_seq = html_ancestor_counts
                                    .rposition("table")
                                    .map(|p| html_ancestor_seqs[p])
                                    .filter(|s| *s < sel_seq);
                                let seg_tab_seq = foreign_html_stack
                                    .segment_rposition(depth_now, "table")
                                    .map(|p| foreign_html_stack.seq_at(p))
                                    .filter(|s| *s < sel_seq);
                                let Some(tab_seq) =
                                    [ord_tab_seq, seg_tab_seq].into_iter().flatten().max()
                                else {
                                    return false;
                                };
                                let between = |s: u64| s > tab_seq && s < sel_seq;
                                let ord_block = ["template"].iter().any(|n| {
                                    html_ancestor_counts
                                        .rposition(n)
                                        .is_some_and(|p| between(html_ancestor_seqs[p]))
                                });
                                let seg_block = ["template"].iter().any(|n| {
                                    foreign_html_stack
                                        .segment_rposition(depth_now, n)
                                        .is_some_and(|p| between(foreign_html_stack.seq_at(p)))
                                });
                                !ord_block && !seg_block
                            })
                        };
                        let in_select_ignored = in_select_now
                            && !matches!(
                                tag_name.as_str(),
                                "html"
                                    | "option"
                                    | "optgroup"
                                    | "hr"
                                    | "script"
                                    | "template"
                                    | "textarea"
                                    | "input"
                                    | "keygen"
                                    | "select"
                            )
                            && !seg_select_in_table_start;
                        if html_inserted && !in_select_ignored {
                            // An HTML element inside foreign content becomes
                            // the current node until its end tag. The
                            // self-closing solidus is IGNORED at integration
                            // points (and below an already-HTML node, and
                            // for breakout elements reprocessed as HTML):
                            // a non-void element stays open there. Void
                            // elements are never left as current nodes —
                            // they pop immediately.
                            let solidus_ignored = at_integration_point || below_html || breakout;
                            // `<image>` in HTML content is renamed to
                            // `img` before insertion (void, immediate pop).
                            let eff_name: &str = if tag_name == "image" {
                                "img"
                            } else {
                                &tag_name
                            };
                            // Breakout pop (spec: pop foreign ancestors
                            // until the current node is an integration
                            // point or an HTML element), then start-tag
                            // auto-close in the HTML segment.
                            let breakout_popped = breakout && !below_html && !at_integration_point;
                            if breakout_popped {
                                pop_foreign_ancestors_for_breakout(
                                    &mut foreign_stack,
                                    &mut foreign_counts,
                                    &mut foreign_elem_stack,
                                    &mut foreign_elem_counts,
                                    &mut foreign_elem_integration,
                                    &mut foreign_html_stack,
                                );
                            }
                            // In-select-in-table cross-stack pop
                            // (round-56): the segment auto-close below only
                            // pops a select when both select and table sit
                            // in its own segment, so pop either stack's
                            // open select explicitly here (scope-bound
                            // close helpers, cross-stack stops by seq)
                            // before reprocessing the token.
                            if seg_select_in_table_start {
                                let _ = foreign_html_close_in_segment(
                                    &mut foreign_html_stack,
                                    foreign_stack.len(),
                                    "select",
                                    0,
                                    &|tag, seq| {
                                        scope_stop_tags_for(tag).iter().any(|stop| {
                                            html_ancestor_counts
                                                .rposition(stop)
                                                .is_some_and(|p| html_ancestor_seqs[p] > seq)
                                        })
                                    },
                                );
                                let _ = html_ancestor_close_in(
                                    &mut html_ancestor_stack,
                                    &mut html_ancestor_counts,
                                    &mut html_ancestor_seqs,
                                    0,
                                    "select",
                                    &|tag, seq| {
                                        foreign_html_stack.has_scope_stop_seq_gt_for(tag, seq)
                                    },
                                );
                            }
                            // Breakout reprocessing runs the in-body
                            // auto-close on the WHOLE combined stack: the
                            // segment first, then ordinary ancestors below
                            // the popped roots (`<p><svg><g><div>` closes
                            // the ordinary `p`). An ordinary open `form`
                            // vetoes BEFORE the segment auto-close can
                            // close a segment `p`.
                            let ordinary_form_veto = eff_name == "form"
                                && (form_pointer || html_ancestor_counts.contains_key("form"));
                            let mut auto_ok = !ordinary_form_veto
                                && foreign_html_auto_close(
                                    &mut foreign_html_stack,
                                    foreign_stack.len(),
                                    eff_name,
                                    0,
                                    quirks_mode,
                                    form_pointer,
                                    &|tag, seq| {
                                        scope_stop_tags_for(tag).iter().any(|stop| {
                                            html_ancestor_counts
                                                .rposition(stop)
                                                .is_some_and(|p| html_ancestor_seqs[p] > seq)
                                        })
                                    },
                                    &|seq| {
                                        SPECIAL_HTML_TAGS
                                            .iter()
                                            .filter(|name| {
                                                !matches!(**name, "address" | "div" | "p")
                                            })
                                            .any(|name| {
                                                html_ancestor_counts
                                                    .rposition(name)
                                                    .is_some_and(|p| html_ancestor_seqs[p] > seq)
                                            })
                                    },
                                    &|seq| html_ancestor_seqs.last().is_some_and(|&s| s > seq),
                                );
                            // Ordinary reprocessing only when the
                            // breakout pop exited foreign content
                            // entirely: popping to an integration
                            // point (a foreignObject/svg ancestor
                            // still open) stops the li/dd/dt loop at
                            // that SPECIAL element, so it must not
                            // continue into ordinary ancestors below
                            // it when no foreign ancestor was popped
                            // past the integration point.
                            if auto_ok
                                && breakout_popped
                                && foreign_elem_stack.is_empty()
                                && foreign_stack.is_empty()
                            {
                                auto_ok = html_ancestor_auto_close(
                                    &mut html_ancestor_stack,
                                    &mut html_ancestor_counts,
                                    &mut html_ancestor_seqs,
                                    0,
                                    eff_name,
                                    quirks_mode,
                                    form_pointer,
                                    &|tag, seq| {
                                        foreign_html_stack.has_scope_stop_seq_gt_for(tag, seq)
                                    },
                                    &|seq| {
                                        SPECIAL_HTML_TAGS
                                            .iter()
                                            .filter(|name| {
                                                !matches!(**name, "address" | "div" | "p")
                                            })
                                            .any(|name| {
                                                foreign_html_stack.has_name_seq_gt(name, seq)
                                            })
                                    },
                                    &|seq| foreign_html_stack.seqs.last().is_some_and(|&s| s > seq),
                                );
                            }
                            // In-table form (segment twin): a form start
                            // in a table context (a table in this segment
                            // with no cell/caption/template opened after
                            // it) inserts the form and pops it at once —
                            // the form pointer is set, no entry is pushed.
                            let form_in_table_segment = eff_name == "form" && {
                                let depth_now = foreign_stack.len();
                                foreign_html_stack
                                    .segment_rposition(depth_now, "table")
                                    .map(|p| foreign_html_stack.seq_at(p))
                                    .is_some_and(|table_seq| {
                                        !["td", "th", "caption", "template"].iter().any(|n| {
                                            foreign_html_stack
                                                .segment_rposition(depth_now, n)
                                                .is_some_and(|p| {
                                                    foreign_html_stack.seq_at(p) > table_seq
                                                })
                                        })
                                    })
                            };
                            if auto_ok && form_in_table_segment {
                                form_pointer = true;
                            }
                            if auto_ok
                                && !form_in_table_segment
                                && !VOID_HTML_TAGS.contains(&eff_name)
                                // `html`/`body`/`head` starts never push
                                // an entry (in-body they merge attrs /
                                // are ignored): a phantom entry would
                                // linger as a scope stop and pop-through
                                // target for the rest of the scan.
                                && !matches!(eff_name, "html" | "body" | "head")
                                && (!self_closing || solidus_ignored)
                                // Table-part starts are ignored outside a
                                // table/template context (see the ordinary
                                // twin below): no ancestor entry is pushed.
                                && !(TABLE_PART_TAGS.contains(&eff_name)
                                    && template_depth == 0
                                    && !html_ancestor_counts.contains_key("table")
                                    && !html_ancestor_counts.contains_key("template")
                                    && !foreign_html_stack.contains_name("table")
                                    && !foreign_html_stack.contains_name("template"))
                            {
                                ancestry_seq += 1;
                                foreign_html_stack.push_entry(
                                    eff_name.to_string(),
                                    foreign_stack.len(),
                                    foreign_elem_stack.len(),
                                    ancestry_seq,
                                );
                                if eff_name == "form" {
                                    form_pointer = true;
                                }
                            }
                        } else if !in_select_ignored && !self_closing && !frameset_ignored {
                            // A foreign element of the enclosing root's
                            // namespace: track it (with its integration
                            // kind) as the current foreign node.
                            // FIRST `encoding` attribute only (duplicates
                            // are dropped by the tokenizer), value decoded.
                            let encoding_html = tag_name == "annotation-xml"
                                && tag_attrs(
                                    &lower_bytes[cur_tag_start..i],
                                    &html.as_bytes()[cur_tag_start..i],
                                )
                                .iter()
                                .find(|(n, _)| n == "encoding")
                                .is_some_and(|(_, v)| {
                                    v.eq_ignore_ascii_case("text/html")
                                        || v.eq_ignore_ascii_case("application/xhtml+xml")
                                });
                            let parent_ns = foreign_elem_stack
                                .last()
                                .map(|(_, _, ns)| ns.clone())
                                .unwrap_or_else(|| {
                                    foreign_stack.last().cloned().unwrap_or_default()
                                });
                            let kind = integration_kind(&parent_ns, &tag_name, encoding_html);
                            foreign_elem_push(
                                &mut foreign_elem_stack,
                                &mut foreign_elem_counts,
                                &mut foreign_elem_integration,
                                (tag_name.clone(), kind, parent_ns),
                            );
                        }
                    }
                    // Track ordinary HTML ancestors (non-void start tags
                    // on an HTML current node outside foreign content;
                    // svg/math roots and foreign-inserted elements are
                    // tracked by their own stacks, voids never nest).
                    // The HTML solidus is ignored for non-void elements,
                    // so self-closing spelling still pushes.
                    if !tag_closing
                        && !was_foreign
                        && tag_name != "svg"
                        && tag_name != "math"
                        && !frameset_ignored
                    {
                        let eff_name: &str = if tag_name == "image" {
                            "img"
                        } else {
                            &tag_name
                        };
                        // In-select mode (ordinary stack, simplified):
                        // while a `select` is open here, start tags other
                        // than the select-content tags are ignored — no
                        // auto-close, no push — so they cannot become
                        // pop-through targets or close ancestors from
                        // inside the select. The allowed list mirrors
                        // the foreign-segment gate above: `html`,
                        // `option`/`optgroup` (insert, auto-closing a
                        // previous option/optgroup), `hr`, `script`,
                        // `template`, and the select-popping starters
                        // `input`/`keygen`/`textarea` (the auto-close
                        // below pops through the open select, then the
                        // token itself is processed) and a fresh
                        // `select` (which pops the open select and
                        // inserts nothing for the new token).
                        // In-select-in-table: a table-family start in a
                        // table context (table below the nearest select
                        // in either stack, no template between) pops
                        // the select in the auto-close below and
                        // reprocesses instead of being ignored.
                        let select_in_table_start = matches!(
                            eff_name,
                            "caption" | "table" | "tbody" | "tfoot" | "thead" | "tr" | "td" | "th"
                        ) && {
                            let ord_sel_seq = html_ancestor_counts
                                .rposition("select")
                                .map(|p| html_ancestor_seqs[p]);
                            let seg_sel_seq = foreign_html_stack
                                .segment_rposition(0, "select")
                                .map(|p| foreign_html_stack.seq_at(p));
                            let sel_seq_opt =
                                [ord_sel_seq, seg_sel_seq].into_iter().flatten().max();
                            sel_seq_opt.is_some_and(|sel_seq| {
                                let ord_tab_seq = html_ancestor_counts
                                    .rposition("table")
                                    .map(|p| html_ancestor_seqs[p])
                                    .filter(|s| *s < sel_seq);
                                let seg_tab_seq = foreign_html_stack
                                    .segment_rposition(0, "table")
                                    .map(|p| foreign_html_stack.seq_at(p))
                                    .filter(|s| *s < sel_seq);
                                let Some(tab_seq) =
                                    [ord_tab_seq, seg_tab_seq].into_iter().flatten().max()
                                else {
                                    return false;
                                };
                                let between = |s: u64| s > tab_seq && s < sel_seq;
                                let ord_block = ["template"].iter().any(|n| {
                                    html_ancestor_counts
                                        .rposition(n)
                                        .is_some_and(|p| between(html_ancestor_seqs[p]))
                                });
                                let seg_block = ["template"].iter().any(|n| {
                                    foreign_html_stack
                                        .segment_rposition(0, n)
                                        .is_some_and(|p| between(foreign_html_stack.seq_at(p)))
                                });
                                !ord_block && !seg_block
                            })
                        };
                        let ordinary_in_select_ignored = (html_ancestor_counts
                            .contains_key("select")
                            || foreign_html_stack.seg_has(0, "select"))
                            && !matches!(
                                eff_name,
                                "html"
                                    | "option"
                                    | "optgroup"
                                    | "hr"
                                    | "script"
                                    | "template"
                                    | "textarea"
                                    | "input"
                                    | "keygen"
                                    | "select"
                            )
                            && !select_in_table_start;
                        if !ordinary_in_select_ignored {
                            // Start-tag auto-close (p/li/dd/dt/headings/…)
                            // runs even for voids (`hr` closes an open `p`);
                            // only the push is void-gated. Depth-0
                            // foreign entries (above) sit at the top
                            // of the combined open-element stack, so
                            // their segment auto-close (p-closers,
                            // li/dd/dt, headings, button, …) runs
                            // FIRST; the ordinary stack's auto-close
                            // then searches below them. A depth-0
                            // verdict of `false` (second form, fresh
                            // select popping an open one) ignores the
                            // token outright. An ORDINARY open `form`
                            // vetoes BEFORE the depth-0 auto-close runs
                            // (a second form must not close a depth-0
                            // `p`), and ordinary scope stops above a
                            // depth-0 target block its auto-close.
                            let ordinary_form_veto = eff_name == "form"
                                && (form_pointer || html_ancestor_counts.contains_key("form"));
                            // In-select-in-table cross-stack pop
                            // (round-56): the detection above already
                            // spans both stacks, but each auto-close only
                            // pops a select on its OWN stack (and only
                            // with a table on that same stack) — pop
                            // either stack's open select explicitly here
                            // (scope-bound close helpers) before the
                            // auto-closes reprocess the token.
                            if select_in_table_start {
                                let _ = foreign_html_close_in_segment(
                                    &mut foreign_html_stack,
                                    0,
                                    "select",
                                    0,
                                    &|tag, seq| {
                                        scope_stop_tags_for(tag).iter().any(|stop| {
                                            html_ancestor_counts
                                                .rposition(stop)
                                                .is_some_and(|p| html_ancestor_seqs[p] > seq)
                                        })
                                    },
                                );
                                let _ = html_ancestor_close_in(
                                    &mut html_ancestor_stack,
                                    &mut html_ancestor_counts,
                                    &mut html_ancestor_seqs,
                                    0,
                                    "select",
                                    &|tag, seq| {
                                        foreign_html_stack.has_scope_stop_seq_gt_for(tag, seq)
                                    },
                                );
                            }
                            let depth0_ok = !ordinary_form_veto
                                && foreign_html_auto_close(
                                    &mut foreign_html_stack,
                                    0,
                                    eff_name,
                                    0,
                                    quirks_mode,
                                    form_pointer,
                                    &|tag, seq| {
                                        scope_stop_tags_for(tag).iter().any(|stop| {
                                            html_ancestor_counts
                                                .rposition(stop)
                                                .is_some_and(|p| html_ancestor_seqs[p] > seq)
                                        })
                                    },
                                    &|seq| {
                                        SPECIAL_HTML_TAGS
                                            .iter()
                                            .filter(|name| {
                                                !matches!(**name, "address" | "div" | "p")
                                            })
                                            .any(|name| {
                                                html_ancestor_counts
                                                    .rposition(name)
                                                    .is_some_and(|p| html_ancestor_seqs[p] > seq)
                                            })
                                    },
                                    &|seq| html_ancestor_seqs.last().is_some_and(|&s| s > seq),
                                );
                            let should_push = depth0_ok
                                && html_ancestor_auto_close(
                                    &mut html_ancestor_stack,
                                    &mut html_ancestor_counts,
                                    &mut html_ancestor_seqs,
                                    0,
                                    eff_name,
                                    quirks_mode,
                                    form_pointer,
                                    &|tag, seq| {
                                        foreign_html_stack.has_scope_stop_seq_gt_for(tag, seq)
                                    },
                                    &|seq| {
                                        SPECIAL_HTML_TAGS
                                            .iter()
                                            .filter(|name| {
                                                !matches!(**name, "address" | "div" | "p")
                                            })
                                            .any(|name| {
                                                foreign_html_stack.has_name_seq_gt(name, seq)
                                            })
                                    },
                                    &|seq| foreign_html_stack.seqs.last().is_some_and(|&s| s > seq),
                                );
                            // Table-part starts are ignored outside a
                            // table/template context: with no table/template
                            // open in either HTML stack (and no template
                            // being scanned), the token inserts nothing.
                            let table_part_ignored = TABLE_PART_TAGS.contains(&eff_name)
                                && template_depth == 0
                                && !html_ancestor_counts.contains_key("table")
                                && !html_ancestor_counts.contains_key("template")
                                && !foreign_html_stack.contains_name("table")
                                && !foreign_html_stack.contains_name("template");
                            // In-table form (ordinary twin): a table is
                            // open in either HTML stack with no
                            // cell/caption/template opened after it — the
                            // form is inserted and popped at once, so the
                            // pointer is set but no entry is pushed.
                            let in_table_form = eff_name == "form" && {
                                let ord_table_seq = html_ancestor_counts
                                    .rposition("table")
                                    .map(|p| html_ancestor_seqs[p]);
                                let seg_table_seq = foreign_html_stack
                                    .segment_rposition(0, "table")
                                    .map(|p| foreign_html_stack.seq_at(p));
                                let table_seq =
                                    [ord_table_seq, seg_table_seq].into_iter().flatten().max();
                                table_seq.is_some_and(|ts| {
                                    let blocker_ord =
                                        ["td", "th", "caption", "template"].iter().any(|n| {
                                            html_ancestor_counts
                                                .rposition(n)
                                                .is_some_and(|p| html_ancestor_seqs[p] > ts)
                                        });
                                    let blocker_seg =
                                        ["td", "th", "caption", "template"].iter().any(|n| {
                                            foreign_html_stack
                                                .segment_rposition(0, n)
                                                .is_some_and(|p| foreign_html_stack.seq_at(p) > ts)
                                        });
                                    !blocker_ord && !blocker_seg
                                })
                            };
                            if should_push && in_table_form {
                                form_pointer = true;
                            }
                            if should_push
                                && !in_table_form
                                && !table_part_ignored
                                && !VOID_HTML_TAGS.contains(&eff_name)
                                // `html`/`body`/`head` starts never push
                                // (see the foreign twin above): no
                                // phantom scope-stop/target entries.
                                && !matches!(eff_name, "html" | "body" | "head")
                            {
                                html_ancestor_push(
                                    &mut html_ancestor_stack,
                                    &mut html_ancestor_counts,
                                    &mut html_ancestor_seqs,
                                    &mut ancestry_seq,
                                    eff_name.to_string(),
                                );
                                if eff_name == "form" {
                                    form_pointer = true;
                                }
                            }
                        }
                    }
                    // Current-node check: an HTML element opened inside
                    // foreign content (the foreign HTML stack, incl.
                    // non-special breakout elements) IS the current node,
                    // and at an integration point tokens are processed as
                    // HTML — so frameset/plaintext handling below applies
                    // in both cases even though the foreign stack still
                    // holds the svg/math ancestor (stale-stack bug).
                    let current_is_html = !was_foreign
                        || foreign_html_stack.has_depth(foreign_stack.len())
                        || foreign_elem_stack.last().is_some_and(|(_, k, _)| *k != 0);
                    // Frameset-ok bookkeeping: a start tag processed as
                    // HTML (top-level, at/below an HTML node, or a breakout)
                    // sets frameset-ok to "not ok" — except head-content
                    // tags and the frameset token itself, which consults
                    // the flag first. The latch fires only while ok.
                    let breakout_now = was_foreign
                        && !below_html
                        && !at_integration_point
                        && (tag_name == "font"
                            && tag_attrs(
                                &lower_bytes[cur_tag_start..i],
                                &html.as_bytes()[cur_tag_start..i],
                            )
                            .iter()
                            .any(|(n, _)| matches!(n.as_str(), "color" | "face" | "size"))
                            || BREAKOUT_TAGS.contains(&tag_name.as_str()));
                    let processed_as_html = !tag_closing && (current_is_html || breakout_now);
                    // Implicit body insertion resets frameset-ok to "ok":
                    // the first in-body token that is not head content (and
                    // not the frameset token itself, which consults the
                    // flag first) inserts the body element implicitly and
                    // restores "ok" before its own setter (if any) runs.
                    // An explicit `<body>` token marks insertion WITHOUT
                    // the reset (its setter below sets "not ok").
                    if processed_as_html && !body_inserted {
                        let head_content_tag = matches!(
                            tag_name.as_str(),
                            "html"
                                | "head"
                                | "base"
                                | "basefont"
                                | "bgsound"
                                | "link"
                                | "meta"
                                | "title"
                                | "noscript"
                                | "noframes"
                                | "script"
                                | "style"
                                | "template"
                        );
                        if tag_name == "body" {
                            body_inserted = true;
                        } else if tag_name != "frameset" && !head_content_tag {
                            frameset_ok = true;
                            body_inserted = true;
                        }
                    }
                    // After-head frameset latches UNCONDITIONALLY: a
                    // `<frameset>` token seen before any body element
                    // is inserted (still in after-head) is processed
                    // regardless of the frameset-ok flag (a head
                    // `template` may have set it "not ok" — that only
                    // gates the IN-BODY frameset rule, which is the
                    // `body_inserted` case above).
                    if processed_as_html
                        && tag_name == "frameset"
                        && (frameset_ok || !body_inserted)
                    {
                        // Bounded frameset-context latch (see the variable
                        // declaration): script tags from here on are ignored
                        // tokens, in frameset and in after-frameset alike.
                        frameset_context = true;
                        body_inserted = true;
                    }
                    // Frameset-ok setters are ENUMERATED by the in-body
                    // rules (plus template's in-head rule): only these
                    // start tags set it "not ok" — ordinary content tags
                    // (div, p, span, headings, address, …) do NOT, so a
                    // `<frameset>` after them still latches. `input` sets
                    // it only when its first (decoded) `type` is not
                    // "hidden"; `image` is renamed to `img` first, so it
                    // sets it too. An end tag `</br>` is reprocessed as a
                    // `br` start tag and sets it as well.
                    let input_sets_frameset_ok = tag_name == "input" && {
                        let attrs = tag_attrs(
                            &lower_bytes[cur_tag_start..i],
                            &html.as_bytes()[cur_tag_start..i],
                        );
                        attrs
                            .iter()
                            .find(|(n, _)| n == "type")
                            .map(|(_, v)| !v.eq_ignore_ascii_case("hidden"))
                            .unwrap_or(true)
                    };
                    let frameset_ok_setter = matches!(
                        tag_name.as_str(),
                        "body"
                            | "template"
                            | "pre"
                            | "listing"
                            | "li"
                            | "dd"
                            | "dt"
                            | "button"
                            | "applet"
                            | "marquee"
                            | "object"
                            | "table"
                            | "area"
                            | "br"
                            | "embed"
                            | "img"
                            | "image"
                            | "keygen"
                            | "wbr"
                            | "hr"
                            | "textarea"
                            | "xmp"
                            | "iframe"
                            | "select"
                    ) || input_sets_frameset_ok;
                    // A `</br>` end tag is reprocessed as a `br` start
                    // tag in-body, so the implicit-body insertion runs
                    // for it too (resetting frameset-ok to "ok" and
                    // marking the body inserted) BEFORE its own
                    // not-ok setter below — otherwise a following
                    // `<frameset>` would be judged after-head (no body
                    // inserted) instead of in-body.
                    if tag_closing
                        && tag_name == "br"
                        && !body_inserted
                        && (current_is_html
                            || (was_foreign && !below_html && !at_integration_point))
                    {
                        frameset_ok = true;
                        body_inserted = true;
                    }
                    // A foreign `</br>` end-tag breakout (plain foreign
                    // current node) is reprocessed as a `br` start tag in
                    // body and sets the flag even when the breakout pops
                    // every foreign element (after which the recomputed
                    // current node is no longer HTML).
                    if (processed_as_html && frameset_ok_setter)
                        || (tag_closing
                            && tag_name == "br"
                            && (current_is_html
                                || (was_foreign && !below_html && !at_integration_point)))
                    {
                        frameset_ok = false;
                    }
                    // In-select mode: raw-text/RCDATA starters other than
                    // the select-content raw elements (`script`,
                    // `template`, and the select-popping `textarea`,
                    // whose auto-close above already popped the select)
                    // are ignored while a `select` is open in either HTML
                    // stack — the token inserts nothing and, crucially,
                    // does NOT switch the scanner into raw-text state, so
                    // a following spelled-out marker script is judged by
                    // the ordinary in-select rules instead of being
                    // swallowed as raw text (or vice versa).
                    let in_select_for_raw = html_ancestor_counts.contains_key("select")
                        || foreign_html_stack.seg_has(foreign_stack.len(), "select");
                    if !tag_closing
                        && current_is_html
                        && !frameset_context
                        // RCDATA for `title` only when the title element is
                        // in the HTML namespace: a foreign (SVG/MathML)
                        // title is parsed as foreign content, its contents
                        // are elements/text — not RCDATA.
                        && (tag_name != "title"
                            || !was_foreign
                            || below_html
                            || at_integration_point)
                        && (!in_select_for_raw
                            || matches!(tag_name.as_str(), "script" | "template" | "textarea"))
                        && RAW_TEXT_TAGS.contains(&tag_name.as_str())
                    {
                        raw_end = format!("</{tag_name}").into_bytes();
                        raw_tag = tag_name.clone();
                        script_escape = 0;
                        template_depth = if tag_name == "template" { 1 } else { 0 };
                        if tag_name == "template" {
                            template_foreign_base = foreign_elem_stack.len();
                            template_root_base = foreign_stack.len();
                            template_html_base = html_ancestor_stack.len();
                            // The template element's own push (foreign or
                            // ordinary, just above in this tag's handling)
                            // took the current ancestry_seq.
                            template_open_seq = ancestry_seq;
                            template_marker_stack.clear();
                            template_form_pointer = false;
                        }
                        template_nested.clear();
                        template_in_comment = false;
                        template_in_bogus_comment = false;
                        template_bogus_is_doctype = false;
                        template_bogus_doctype_quote = None;
                        template_script_escape = 0;
                    } else if !tag_closing
                        && current_is_html
                        && !frameset_context
                        && !in_select_for_raw
                        && tag_name == "plaintext"
                    {
                        raw_end = b"</plaintext".to_vec();
                        raw_tag = tag_name.clone();
                    }
                    scanner = TagAttrScanner::default();
                    tag_name.clear();
                    tag_closing = false;
                }
                continue;
            }
            // CDATA sections exist only in foreign content and are
            // case-SENSITIVE (`<![CDATA[` exactly, checked on the original
            // bytes — the lowercased copy cannot distinguish `cdata`): in
            // the HTML namespace `<![CDATA[` (any case) is a bogus comment
            // ending at the first `>`, as are other `<!…`/`<?…` constructs.
            if !foreign_stack.is_empty()
                && !foreign_html_stack.has_depth(foreign_stack.len())
                && html
                    .as_bytes()
                    .get(i..)
                    .is_some_and(|s| s.starts_with(b"<![CDATA["))
            {
                in_cdata = true;
                cdata_brackets = 0;
                i += 9;
                continue;
            }
            if window.starts_with(b"<!-->") {
                i += 5;
                continue;
            }
            if window.starts_with(b"<!--->") {
                i += 6;
                continue;
            }
            if window.starts_with(b"<!--") {
                in_comment = true;
                i += 4;
                continue;
            }
            if window.starts_with(b"<!") || window.starts_with(b"<?") {
                in_bogus_comment = true;
                // A `<?…` construct ends at the first `>` like any other
                // bogus comment (bogus-comment and PI data states alike).
                // `<!doctype` in any following char is a DOCTYPE (no
                // whitespace/`>` required after the keyword); `<!` + a
                // letter that is not this keyword is a bogus comment
                // regardless of what follows.
                bogus_is_doctype = window.starts_with(b"<!doctype");
                bogus_doctype_quote = None;
                bogus_doctype_phase = 0;
                i += if bogus_is_doctype { 9 } else { 2 };
                continue;
            }
            if lower_bytes[i] == b'<' {
                let mut j = i + 1;
                let closing = lower_bytes.get(j) == Some(&b'/');
                if closing {
                    j += 1;
                }
                // `</>` is dropped outright (tokenizer end-tag-open state
                // on `>`: the whole sequence is ignored): it is not a text
                // character and must not touch frameset-ok.
                if closing && lower_bytes.get(j) == Some(&b'>') {
                    i = j + 1;
                    continue;
                }
                // `</` + non-letter (other than `>`) is a bogus comment to
                // the first `>` (tokenizer end-tag-open state): a `<script`
                // spelled inside it is comment text, not markup.
                if closing
                    && lower_bytes
                        .get(j)
                        .is_some_and(|b| *b != b'>' && !b.is_ascii_alphabetic())
                {
                    in_bogus_comment = true;
                    bogus_is_doctype = false;
                    bogus_doctype_quote = None;
                    i = j;
                    continue;
                }
                // `<` not followed by a letter (after optional `/`) is
                // text, not a tag open (`<3`, `< `, `</>`, …): only
                // `<!`/`<?` constructs (handled above) and letter-led tags
                // open markup. Opening a tag here would swallow a following
                // real tag as bogus attributes.
                if !lower_bytes.get(j).is_some_and(|b| b.is_ascii_alphabetic()) {
                    // A `<` that opens no tag is a (non-whitespace) text
                    // character: in-body (and foreign-content) character
                    // rules set frameset-ok "not ok" for it wherever this
                    // data-state text occurs (after the implicit-body
                    // reset when it is the first such token).
                    // Implicit-body reset, immediately superseded by this
                    // character token's own not-ok setting.
                    body_inserted = true;
                    frameset_ok = false;
                    pop_current_colgroup_for_text!();
                    i += 1;
                    continue;
                }
                tag_closing = closing;
                let name_start = j;
                while j < limit
                    && !lower_bytes[j].is_ascii_whitespace()
                    && lower_bytes[j] != b'/'
                    && lower_bytes[j] != b'>'
                {
                    j += 1;
                }
                tag_name = String::from_utf8_lossy(&lower_bytes[name_start..j]).into_owned();
                in_tag = true;
                cur_tag_start = i;
                scanner = TagAttrScanner::default();
                i = j;
                continue;
            }
            // Character references decode to character tokens before the
            // insertion-mode character rules: a reference decoding to
            // ASCII whitespace (`&#32;`, `&Tab;`, …) is whitespace TEXT
            // and does not touch frameset-ok; any other decoded
            // character sets it "not ok" (the reference is consumed as
            // one token, so a decoded `<` never reopens markup).
            if lower_bytes[i] == b'&' {
                if let Some((ch, next)) = decode_char_ref_at(html.as_bytes(), i) {
                    // ASCII whitespace decodes to whitespace text and
                    // never clears frameset-ok. A decoded U+FEFF is NOT
                    // the decoder-skipped leading BOM (that byte sequence
                    // is stripped up front in `parse_browse_page`): it is
                    // an ordinary non-whitespace character token and
                    // clears the flag below like any other.
                    if matches!(ch, ' ' | '\t' | '\n' | '\x0C' | '\r') {
                        i = next;
                        continue;
                    }
                    // Implicit-body reset, immediately superseded by this
                    // character token's own not-ok setting.
                    body_inserted = true;
                    frameset_ok = false;
                    pop_current_colgroup_for_text!();
                    i = next;
                    continue;
                }
            }
            // Body/foreign text rule: ASCII-whitespace characters do not
            // touch frameset-ok; any other character token sets it "not
            // ok" (in-body and foreign-content rules alike). U+0000 is
            // ignored by the in-body character rule (the token is
            // dropped, so it never clears the flag). A mid-document
            // U+FEFF is an ordinary any-other character token and DOES
            // clear it: only a leading BOM is skipped by the decoder,
            // and that one is stripped up front in `parse_browse_page`
            // before this scan starts — every EF BB BF sequence reaching
            // here is mid-document data, so no special case applies.
            if !matches!(lower_bytes[i], b' ' | b'\t' | b'\n' | 0x0C | b'\r' | 0x00) {
                // Implicit-body reset, immediately superseded by this
                // character token's own not-ok setting.
                body_inserted = true;
                frameset_ok = false;
                pop_current_colgroup_for_text!();
            }
            i += 1;
        }
        // Flush candidates the final iteration jumped past (or landed on at
        // `limit`): same post-iteration state the per-candidate scan exited
        // with.
        record_due!();
        results
    };
    // Decoded-value boundary (cheap; runs before the forward context
    // scan so stray `v`/`&` candidates die here): the attribute value
    // starting at `at` must DECODE (character references included —
    // `id="valve-ssr-&#100;ata"` carries the marker in a browser) to
    // exactly `valve-ssr-data`, terminated by the MATCHING closing
    // quote (an `id="valve-ssr-data'` mismatched-quote decoy ends
    // somebody else's string, not this value) or, unquoted,
    // whitespace/`>` right after. A `/` does NOT terminate an
    // unquoted value (it is part of the value:
    // `id=valve-ssr-data/` is a different id), and any extra decoded
    // char (`valve-ssr-dataX`, `…-extra`) is a different value.
    let decoded_marker_ok = |at: usize| -> bool {
        // Doubled `=`: the value must start right after the SINGLE
        // assigning `=` (optional surrounding whitespace, optional
        // opening quote). A second `=` before the value — `id==…`,
        // `id= =…`, `id=="…"` — is the value's first character, so the
        // decoded value starts with `=` and can never equal the marker;
        // the quote in `id=="…"` is unquoted-value data, not an opener.
        {
            let mut i = at;
            if i > 0 && (lower_bytes[i - 1] == b'"' || lower_bytes[i - 1] == b'\'') {
                i -= 1;
            }
            while i > 0 && lower_bytes[i - 1].is_ascii_whitespace() {
                i -= 1;
            }
            if i > 0 && lower_bytes[i - 1] == b'=' {
                i -= 1;
                while i > 0 && lower_bytes[i - 1].is_ascii_whitespace() {
                    i -= 1;
                }
                if i > 0 && lower_bytes[i - 1] == b'=' {
                    return false;
                }
            }
        }
        let opening_quote = (at > 0)
            .then(|| lower_bytes[at - 1])
            .filter(|b| *b == b'"' || *b == b'\'');
        {
            let src = html.as_bytes();
            let target = "valve-ssr-data";
            let mut idx = at;
            let mut decoded_len = 0usize;
            let mut terminated = false;
            while let Some(&b) = src.get(idx) {
                match opening_quote {
                    Some(q) if b == q => {
                        terminated = true;
                        break;
                    }
                    None if b.is_ascii_whitespace() || b == b'>' => {
                        terminated = true;
                        break;
                    }
                    _ => {}
                }
                let (ch, next) = if b == b'&' {
                    decode_char_ref_at(src, idx).unwrap_or(('&', idx + 1))
                } else if b < 0x80 {
                    (b as char, idx + 1)
                } else {
                    return false;
                };
                if target.chars().nth(decoded_len) != Some(ch) {
                    return false;
                }
                decoded_len += 1;
                idx = next;
            }
            if !terminated || decoded_len != target.len() {
                return false;
            }
        }
        true
    };
    // Backward tag checks for a candidate whose context verdict (`tag_start`
    // from the single-pass forward scan above) is `Some`.
    let marker_tag_ok = |at: usize, tag_start: usize| -> bool {
        // The script tag start (`tag_start`, from the forward scanner
        // above) is used for the boundary/id-count checks below; the old
        // state-free backward search could land on a `<script` spelled
        // inside a comment or another context the forward scan tracked.
        // Walk backwards from the marker value: optional quote, whitespace*, `=`,
        // whitespace*, `id`, then whitespace (the attribute-name boundary).
        let mut i = at;
        if i > 0 && (lower_bytes[i - 1] == b'"' || lower_bytes[i - 1] == b'\'') {
            i -= 1;
        }
        while i > 0 && lower_bytes[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        if i == 0 || lower_bytes[i - 1] != b'=' {
            return false;
        }
        i -= 1;
        while i > 0 && lower_bytes[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        // Doubled `=`: the byte before the (single) assigning `=` must
        // not be another `=` — that second `=` is the value's first
        // character (`id==valve-ssr-data` has id `=valve-ssr-data`).
        if i > 0 && lower_bytes[i - 1] == b'=' {
            return false;
        }
        if i < 2 || &lower_bytes[i - 2..i] != b"id" {
            return false;
        }
        i -= 2;
        // Attribute-name boundary before this `id`: whitespace, `/` (after the
        // tag name or a self-closing slash), or a closing quote (post-quoted-
        // value boundary, e.g. `title="x"id="…"`) all start a new attribute.
        if !(i > tag_start
            && (lower_bytes[i - 1].is_ascii_whitespace()
                || lower_bytes[i - 1] == b'/'
                || lower_bytes[i - 1] == b'"'
                || lower_bytes[i - 1] == b'\''))
        {
            return false;
        }
        // No earlier `id` attribute in the same tag: browsers keep the FIRST id,
        // so `<script id="decoy" id="valve-ssr-data">` does not actually carry
        // the marker id — and neither does a BARE earlier `id` (`<script id
        // id="valve-ssr-data">`: the first id wins with an empty value). The
        // state machine only counts `id` read as an attribute NAME (boundaries:
        // whitespace, `/`, post-quoted-value), never `id=` inside a quoted or
        // unquoted value, and `data-id` accumulates as a different name.
        let count_ids_before = |ts: usize| -> usize {
            let mut scanner = TagAttrScanner::default();
            let mut j = ts + 1;
            if lower_bytes.get(j) == Some(&b'/') {
                j += 1;
            }
            while j < i
                && !lower_bytes[j].is_ascii_whitespace()
                && lower_bytes[j] != b'/'
                && lower_bytes[j] != b'>'
            {
                j += 1;
            }
            while j < i {
                if scanner.feed(lower_bytes[j]) {
                    break;
                }
                j += 1;
            }
            scanner.id_count
        };
        // Forward scanner is PRIMARY and sole authority for the tag start:
        // the legacy backward-search fallback
        // could treat a `<script` fragment inside a quoted attribute value
        // (e.g. the mismatched-quote decoy whose unterminated value
        // swallowed a spelling of the opener) as the marker's real tag
        // start. Per the tokenizer, that fragment is attribute text inside
        // the forward-tracked tag, never an opener — so no backward
        // candidate is consulted here at all.
        count_ids_before(tag_start) == 0
    };
    // Candidate positions come from the lowercased copy (tag/attribute NAMES are
    // case-insensitive), but the id VALUE match is case-sensitive: only the exact
    // `valve-ssr-data` spelling in the original document is the marker.
    // Candidate value starts: every `v` in the lowercased copy and every
    // `&` (a numeric reference can decode to the leading `v`, and any
    // char of the marker can be reference-encoded). The decoded-value check
    // is case-sensitive on the ORIGINAL text and rejects almost every
    // candidate cheaply; the survivors go through ONE forward context pass
    // (see `marker_context_ok`), not one scan per candidate.
    let candidates: Vec<usize> = (0..lower_bytes.len())
        .filter(|&at| (lower_bytes[at] == b'v' || lower_bytes[at] == b'&') && decoded_marker_ok(at))
        .collect();
    let contexts = marker_context_ok(&candidates);
    let (marker, tag_start) = candidates
        .iter()
        .copied()
        .zip(contexts.iter().copied())
        .find_map(|(at, ctx)| ctx.and_then(|ts| marker_tag_ok(at, ts).then_some((at, ts))))
        .context(
            "Steam changed its Workshop page format. Try again later or import a direct link.",
        )?;
    let _ = marker;
    // Scan from the tag's `<` (not from inside the id value) with the attribute
    // state machine, so the start tag's real `>` is found even when a quoted
    // value contains one (and a `>` right after `=` still ends the tag).
    // The accepted marker always carries its forward-scanner tag start
    // (the context pass above required it); there is no backward-search
    // fallback — a `<script` fragment the forward scan tracked as attribute
    // text is never an opener.
    let mut scanner = TagAttrScanner::default();
    let mut start = None;
    {
        let mut j = tag_start + 1;
        if lower_bytes.get(j) == Some(&b'/') {
            j += 1;
        }
        while j < lower_bytes.len()
            && !lower_bytes[j].is_ascii_whitespace()
            && lower_bytes[j] != b'/'
            && lower_bytes[j] != b'>'
        {
            j += 1;
        }
        for i in j..lower_bytes.len() {
            if scanner.feed(lower_bytes[i]) {
                start = Some(i + 1);
                break;
            }
        }
    }
    let start = start.context("Missing Workshop data")?;
    // Content end: the same script-data scanner the marker search uses —
    // `</script` counts only with a delimiter after the name (so
    // `</script ws>` / `</script/>` close, `</scriptx>` does not), and the
    // double-escape rule applies (`<!-- <script> … </script>` inside the data
    // only drops back to single-escaped; the element ends at a later
    // `</script>` after `-->` or in plain state).
    let end = {
        let mut script_escape = 0u8;
        let mut found = None;
        let mut i = start;
        while i < lower_bytes.len() {
            if script_escape == 1 && html_tag_at(lower_bytes, i, b"<script") {
                script_escape = 2;
                i += 7;
                continue;
            }
            if html_tag_at(lower_bytes, i, b"</script") {
                if script_escape == 2 {
                    script_escape = 1;
                    i += b"</script".len();
                    continue;
                }
                found = Some(i);
                break;
            }
            if script_escape == 0 && lower_bytes[i..].starts_with(b"<!-->") {
                i += 5;
                continue;
            }
            if script_escape == 0 && lower_bytes[i..].starts_with(b"<!--->") {
                i += 6;
                continue;
            }
            if script_escape == 0 && lower_bytes[i..].starts_with(b"<!--") {
                script_escape = 1;
                i += 4;
                continue;
            }
            // No `--!>` exit (WHATWG §13.2.5.22/29: no `!` transition in
            // the escaped/double-escaped dash-dash states; `!` is
            // ordinary escaped data) — only `-->` leaves the escape.
            if script_escape > 0 && lower_bytes[i..].starts_with(b"-->") {
                script_escape = 0;
                i += 3;
                continue;
            }
            i += 1;
        }
        found.context("Incomplete Workshop data")?
    };
    let outer: Value = serde_json::from_str(&html[start..end]).context("Invalid Workshop data")?;
    let query_data = decoded(&outer["renderContext"]["queryData"])?;
    let query = query_data["queries"]
        .as_array()
        .and_then(|queries| {
            queries.iter().find(|q| {
                q["queryKey"][0] == "workshop_browse"
                    && exact_appid_matches(&q["queryKey"][1]["appid"])
            })
        })
        .context(
            "Steam did not return Workshop results. Try again later or import a direct link.",
        )?;
    let data = &query["state"]["data"];
    ensure!(
        number(&data["eresult"]) == 1,
        "Steam could not load Workshop results"
    );
    let results = data["results"]
        .as_array()
        .context("Missing Workshop results")?;
    // Intern persona names: one allocation per distinct NAME (the set
    // holds the canonical `Arc<str>` and doubles as the dedupe index,
    // keyed by the name itself via `Borrow<str>`), shared by every
    // steamid/item carrying it. Retained author bytes are then
    // bounded by the distinct-author total in this response, not by
    // items × name length.
    let mut authors: HashMap<String, std::sync::Arc<str>> = HashMap::new();
    let mut interned_names: std::collections::HashSet<std::sync::Arc<str>> =
        std::collections::HashSet::new();
    if let Some(details) = data["creator_player_link_details"].as_array() {
        for detail in details {
            // steamid may arrive as a bare number; key it the same way as `creator`.
            let key = author_key(&detail["public_data"]["steamid"]);
            if !key.is_empty() {
                let name = string(&detail["public_data"]["persona_name"]);
                let shared = match interned_names.get(name.as_str()) {
                    Some(existing) => std::sync::Arc::clone(existing),
                    None => {
                        let shared: std::sync::Arc<str> = std::sync::Arc::from(name.as_str());
                        interned_names.insert(std::sync::Arc::clone(&shared));
                        shared
                    }
                };
                authors.insert(key, shared);
            }
        }
    }
    let empty_author: std::sync::Arc<str> = std::sync::Arc::from("");
    let mut items = Vec::new();
    for result in results {
        if !exact_appid_matches(&result["consumer_appid"]) {
            continue;
        }
        // Canonical Workshop id only (6–12 digits, leading zeros stripped, zero rejected),
        // whether Steam sent it as a string or a number — judged by the
        // exact-decimal spelling (`exact_uint_string`): a string id in
        // float spelling ("2841928371.0") canonicalizes via decimal
        // string arithmetic, never via `f64` (which rounds ids above
        // 2^53 and near-integer spellings onto a different id), and a
        // float-typed bare number or a spelling the exact parser
        // rejects ("1234567890.0000000001") yields no id at all.
        let raw_id = exact_uint_string(&result["publishedfileid"]).unwrap_or_default();
        let Some(workshop_id) = crate::workshop_id::normalize_workshop_id(&raw_id) else {
            continue;
        };
        let tags = result["tags"]
            .as_array()
            .map(|tags| {
                tags.iter()
                    .filter_map(|tag| tag["tag"].as_str())
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        items.push(WorkshopBrowseItem {
            preview: WorkshopPreview {
                workshop_id,
                title: {
                    let title = string(&result["title"]);
                    if title.trim().is_empty() {
                        "Untitled Workshop Wallpaper".to_string()
                    } else {
                        title
                    }
                },
                description: string(&result["short_description"]),
                preview_url: thumbnail(&result["preview_url"]),
                file_size_bytes: crate::metadata::plausible_file_size(&result),
                tags,
                time_updated: crate::metadata::plausible_time_updated(&result),
            },
            author: authors
                .get(&author_key(&result["creator"]))
                .map(std::sync::Arc::clone)
                .unwrap_or_else(|| std::sync::Arc::clone(&empty_author)),
            subscribers: number(&result["subscriptions"]),
            rating: number(&result["star_rating"]).min(5) as u8,
        });
    }
    let mut tag_groups = Vec::new();
    if let Some(loaders) = outer["loaderData"].as_array() {
        for loader in loaders {
            let Ok(loader) = decoded(loader) else {
                continue;
            };
            if let Some(groups) = loader["declaredTags"]["readytouse_tags"].as_array() {
                for group in groups {
                    // Trim before the allowlist: a padded " Type " is still the Type group.
                    let name = string(&group["name"]).trim().to_string();
                    if !["Type", "Genre", "Resolution", "Miscellaneous", "Age Rating"]
                        .contains(&name.as_str())
                    {
                        continue;
                    }
                    let tags: Vec<WorkshopTag> = group["tags"]
                        .as_array()
                        .map(|tags| {
                            tags.iter()
                                .filter(|tag| !is_truthy_flag(&tag["admin_only"]))
                                .filter_map(|tag| {
                                    // Empty/whitespace-only tag names are unusable: drop
                                    // them (the group is then skipped if none remain).
                                    let name = tag["name"].as_str()?.trim();
                                    if name.is_empty() {
                                        return None;
                                    }
                                    let label = tag["display_name"]
                                        .as_str()
                                        .map(str::trim)
                                        .filter(|l| !l.is_empty())
                                        .unwrap_or(name);
                                    Some(WorkshopTag {
                                        tag: name.to_owned(),
                                        label: label.to_owned(),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    // A group left with no usable tags must not satisfy the non-empty
                    // tag_groups check below.
                    if tags.is_empty() {
                        continue;
                    }
                    tag_groups.push(WorkshopTagGroup { name, tags });
                }
            }
        }
    }
    ensure!(
        !tag_groups.is_empty(),
        "Steam changed its Workshop page format. Try again later or import a direct link."
    );
    // Range-check as u64 BEFORE narrowing: casting first would truncate values like
    // 2^32+2 into the valid range.
    let page_raw = required_u64(&data["current_page"], "current page")?;
    let total_pages_raw = required_u64(&data["total_pages"], "total pages")?;
    let total_count = required_u64(&data["total_count"], "total count")?;
    if !(1..=1000).contains(&page_raw) {
        bail!("Steam returned an invalid page");
    }
    let page = page_raw as u32;
    if total_count > 0 && total_pages_raw == 0 {
        bail!("Steam returned an invalid page count");
    }
    if total_pages_raw > 0 && u64::from(page) > total_pages_raw {
        bail!("Steam returned a page beyond the last page");
    }
    Ok(WorkshopBrowsePage {
        items,
        page,
        total_pages: (total_pages_raw.min(1000) as u32).max(1),
        total_items: total_count,
        tag_groups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn fixture(results: Value) -> String {
        let outer = json!({"renderContext":{"queryData":json!({"queries":[{"queryKey":["workshop_browse",{"appid":431960}],"state":{"data":{"eresult":1,"current_page":2,"total_pages":2000,"total_count":50000,"results":results,"creator_player_link_details":[{"public_data":{"steamid":"123","persona_name":"Artist"}}]}}}]}).to_string()},"loaderData":[json!({"declaredTags":{"readytouse_tags":[{"name":"Type","tags":[{"name":"Scene","display_name":"Scene"},{"name":"Hidden","admin_only":true}]}]}}).to_string()]});
        format!("<script id=\"valve-ssr-data\" type=\"application/json\">{outer}</script>")
    }
    #[test]
    fn parses_public_data_and_filters_untrusted_items() {
        let html = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"creator":"123","title":"Ocean","file_size":"184467","preview_url":"https://images.steamusercontent.com/ugc/abc/","tags":[{"tag":"Scene"}],"star_rating":4,"subscriptions":42},
            {"publishedfileid":"2222222222","consumer_appid":123},
            {"publishedfileid":"3333333333","consumer_appid":431960,"preview_url":"https://steamusercontent.com.evil.test/image"}
        ]));
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.page, 2);
        assert_eq!(page.total_pages, 1000);
        assert_eq!(&*page.items[0].author, "Artist");
        assert_eq!(page.items[0].preview.file_size_bytes, 184467);
        assert_eq!(page.items[0].preview.tags, vec!["Scene"]);
        assert!(page.items[1].preview.preview_url.is_empty());
        assert_eq!(page.tag_groups[0].tags.len(), 1);
    }
    #[test]
    fn author_names_are_interned_shared_allocations() {
        // Two items by the same author share ONE persona-name
        // allocation (Arc), while the wire format stays a plain
        // JSON string.
        let html = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"creator":"123","title":"One"},
            {"publishedfileid":"2222222222","consumer_appid":431960,"creator":"123","title":"Two"},
            {"publishedfileid":"3333333333","consumer_appid":431960,"title":"Three"}
        ]));
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items.len(), 3);
        assert!(std::sync::Arc::ptr_eq(
            &page.items[0].author,
            &page.items[1].author
        ));
        assert_eq!(&*page.items[2].author, "");
        let json = serde_json::to_string(&page.items[0]).unwrap();
        assert!(json.contains("\"author\":\"Artist\""), "{json}");
        let round_trip: WorkshopBrowseItem = serde_json::from_str(&json).unwrap();
        assert_eq!(&*round_trip.author, "Artist");
    }
    #[test]
    fn encodes_search_and_restricts_pages_and_filters() {
        let query = WorkshopBrowseQuery {
            search: "a&appid=123".into(),
            page: 2,
            tags: vec!["1920 x 1080".into()],
            ..Default::default()
        };
        let url = browse_url(&query).unwrap();
        let pairs: Vec<_> = url.query_pairs().collect();
        assert_eq!(pairs.iter().filter(|(k, _)| k == "appid").count(), 1);
        assert!(pairs
            .iter()
            .any(|(k, v)| k == "searchtext" && v == "a&appid=123"));
        assert!(pairs
            .iter()
            .any(|(k, v)| k == "requiredtags[]" && v == "Wallpaper"));
        assert!(browse_url(&WorkshopBrowseQuery {
            page: 1001,
            ..query.clone()
        })
        .is_err());
        assert!(browse_url(&WorkshopBrowseQuery {
            search: "bad\nquery".into(),
            ..query
        })
        .is_err());
    }
    #[test]
    fn float_spelled_ids_and_pages_and_author_keys_canonicalize() {
        assert_eq!(required_u64(&json!("2.0"), "page").unwrap(), 2);
        assert_eq!(author_key(&json!("0123")), "123");
        assert_eq!(author_key(&json!("123.0")), "123");
        let html = fixture(json!([
            {"publishedfileid":"1234567890.0","consumer_appid":431960,"creator":"0123","title":"Ocean"}
        ]));
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items[0].preview.workshop_id, "1234567890");
        assert_eq!(&*page.items[0].author, "Artist");
        // 17-digit steamids (> 2^53) canonicalize EXACTLY, never through f64.
        assert_eq!(
            canonical_uint_string("76561198012345678.0").as_deref(),
            Some("76561198012345678")
        );
        assert_eq!(
            author_key(&json!("076561198012345678")),
            author_key(&json!("76561198012345678.0"))
        );
        // An apostrophe inside an UNQUOTED attribute value must not open a quoted
        // string that hides the tag end or the marker.
        let html = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]))
        .replacen("<script", "<script data-x=don't", 1);
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
    }

    #[test]
    fn round54_appid_and_publishedfileid_use_exact_decimal_only() {
        // Exact string spellings still count for both identity fields.
        let html = fixture(json!([
            {"publishedfileid":"1234567890.0","consumer_appid":"431960.0","title":"Ocean"}
        ]));
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].preview.workshop_id, "1234567890");
        // Near-integer spellings that f64 would round onto the identity
        // are rejected: no f64 fallback for appid or publishedfileid.
        for result in [
            json!({"publishedfileid":"1234567890.0000000001","consumer_appid":431960,"title":"Ocean"}),
            json!({"publishedfileid":"1234567890","consumer_appid":"431960.0000000001","title":"Ocean"}),
            json!({"publishedfileid":1234567890.0,"consumer_appid":431960,"title":"Ocean"}),
            json!({"publishedfileid":"1234567890","consumer_appid":431960.0,"title":"Ocean"}),
        ] {
            let html = fixture(json!([result]));
            let page = parse_browse_page(&html).unwrap();
            assert!(
                page.items.is_empty(),
                "non-exact identity spelling must yield no item: {html}"
            );
        }
        assert_eq!(
            exact_uint_string(&json!("4.3196e5")).as_deref(),
            Some("431960")
        );
        assert_eq!(
            exact_uint_string(&json!(431960)),
            Some("431960".to_string())
        );
        assert_eq!(exact_uint_string(&json!(431960.0)), None);
    }

    #[test]
    fn marker_search_stays_linear_on_token_repeated_pages() {
        // ~3 MiB of decoded-ok marker tokens before the real script: a
        // per-candidate forward context rescan is O(n^2) here (tens of
        // seconds); the single-pass context scan must find the real marker
        // promptly.
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let filler = "valve-ssr-data ".repeat(200_000);
        let html = format!("{filler}{real}");
        let started = std::time::Instant::now();
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn deeply_nested_divs_in_foreignobject_stay_linear() {
        // 200k nested <div> inside <svg><foreignObject>: every div start
        // used to rescan the whole HTML-in-foreign segment (segment
        // start, p/form/select membership, below-HTML) — quadratic,
        // hanging past any fetch timeout on a ~4 MiB page. The forward
        // scan must stay linear and still find the real marker after it.
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let html = format!(
            "<svg><foreignObject>{}</foreignObject></svg>{real}",
            "<div>".repeat(200_000)
        );
        let started = std::time::Instant::now();
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn repeated_failed_template_close_over_deep_foreign_stack_stays_linear() {
        // 60k nested <template> depths over 60k foreign elements, then
        // 60k failed </template> searches: each search used to rescan
        // the whole foreign-element stack without mutating it
        // (quadratic in depth x elements). The position index answers
        // each in O(log n).
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let html = format!(
            "<template>{}<svg>{}</svg>{}</template>{real}",
            "<template>".repeat(60_000),
            "<g>".repeat(60_000),
            "</template>".repeat(60_000),
        );
        let started = std::time::Instant::now();
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn repeated_blocked_root_close_over_deep_foreign_stack_stays_linear() {
        // A <math> root at the bottom is BLOCKED by an HTML element at
        // its depth (annotation-xml html integration point + div), so
        // every </math> is ignored without truncating; with 60k nested
        // <svg> roots above it, the nearest-math search used to rescan
        // all of them per repeat (quadratic).
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let html = format!(
            "<math><annotation-xml encoding=\"text/html\"><div>{}{}{}</div></math>{real}",
            "<svg>".repeat(60_000),
            "</math>".repeat(60_000),
            "</svg>".repeat(60_000),
        );
        let started = std::time::Instant::now();
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn repeated_special_blocked_end_tag_with_trivial_interleave_stays_linear() {
        // </b> with a div SPECIAL blocker under 60k spans, repeated
        // with a trivial <i></i> push/pop interleaved: the old cache
        // cleared on every mutation, so each repeat rescanned the
        // whole segment past the spans to the blocker (quadratic).
        // The stamp+count cache survives push/pop above the blocker.
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let html = format!(
            "<svg><foreignObject><b><div>{}</div></foreignObject></svg>{real}",
            "<span>".repeat(60_000) + &"</b><i></i>".repeat(60_000),
        );
        let started = std::time::Instant::now();
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn lowercase_tab_reference_is_literal_text_for_frameset_ok() {
        // `&tab;` is NOT a character reference (only `&Tab;` is): it is
        // literal non-whitespace text, so it clears frameset-ok and a
        // following <frameset> is ignored — the script marker after it
        // is real. `&Tab;` decodes to whitespace text, frameset-ok
        // stays set, the frameset latches, and the marker is ignored.
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        // The fixture's real script tag follows the frameset construct.
        let literal = format!("&tab;<frameset>{real}");
        let page = parse_browse_page(&literal).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        let decoded = format!("&Tab;<frameset>{real}");
        assert!(parse_browse_page(&decoded).is_err());
    }

    #[test]
    fn processing_instruction_ends_at_first_gt_not_only_question_gt() {
        // `<?…` ends at the first `>` (bogus-comment / PI-data states),
        // never only at `?>`: a bare `>` right after the PI must expose
        // the following real marker script. (Requiring `?>` swallowed
        // the real tag as PI data.)
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let page = parse_browse_page(&format!("<?processing instruction>{real}")).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        // A decoy script spelled inside the PI (before its first `>`)
        // stays inert text; the real marker after the PI still counts.
        let decoy = format!("<?foo <script id=\"valve-ssr-data\">{{}}</script> ?>{real}");
        let page = parse_browse_page(&decoy).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Same inside template contents (the template bogus-comment twin).
        let templated = format!("<template><?foo bar>{real}</template>");
        assert!(parse_browse_page(&templated).is_err());
    }

    #[test]
    fn doctype_quoted_gt_abruptly_emits_and_real_marker_after_counts() {
        // Round-47 slice-80: in the WHATWG public/system identifier
        // states a `>` abruptly emits the DOCTYPE — it does not stay
        // quoted data. A quote opened in the identifier therefore
        // cannot span (and swallow) a following real marker tag:
        // after the quoted `>` the doctype has ended, a decoy marker
        // in a comment there stays inert, and the real marker after
        // the comment is accepted. (With `>` as quoted data the
        // single-quoted decoy (and the real tag's double quotes)
        // never closed the identifier before the real tag's own
        // `>`, so the real marker was swallowed as doctype text.)
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        for doctype in [
            "<!doctype html PUBLIC \"a><!-- <script id='valve-ssr-data'>{}</script> -->",
            "<!doctype html SYSTEM \"a><!-- <script id='valve-ssr-data'>{}</script> -->",
            "<!doctype html SYSTEM 'a><!-- <script id=\"valve-ssr-data\">{}</script> -->",
        ] {
            let page = parse_browse_page(&format!("{doctype}{real}")).unwrap_or_else(|e| {
                panic!("quoted-> doctype {doctype:?} swallowed real marker: {e}")
            });
            assert_eq!(page.items.len(), 1, "doctype: {doctype}");
            assert_eq!(page.items[0].preview.title, "Ocean");
        }
        // Template twin (shared doctype_scan_byte): the template's
        // doctype ends at the quoted `>`, so its `</template>` still
        // closes the template and the real marker after it counts.
        // (As quoted data, the template quote spanned both the close
        // tag and the real marker's tag.)
        let templated = format!("<template><!doctype html PUBLIC \"a>junk</template>{real}");
        let page = parse_browse_page(&templated)
            .unwrap_or_else(|e| panic!("template quoted-> doctype swallowed real marker: {e}"));
        assert_eq!(page.items[0].preview.title, "Ocean");
    }

    #[test]
    fn mid_document_feff_clears_frameset_ok_but_nul_does_not() {
        // Only a LEADING BOM is skipped by the decoder (stripped up
        // front): a mid-document U+FEFF (literal bytes or a character
        // reference) is an ordinary non-whitespace character token and
        // clears frameset-ok, so the frameset is ignored and the marker
        // counts. A literal NUL is ignored by the in-body character
        // rule and does NOT clear the flag, so the frameset latches.
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        for clearing in [" \u{FEFF}", "&#xFEFF;", "&#65279;"] {
            let page = parse_browse_page(&format!("{clearing}<frameset>{real}</frameset>"))
                .unwrap_or_else(|e| {
                    panic!("mid-doc FEFF {clearing:?} must clear frameset-ok: {e}")
                });
            assert_eq!(page.items[0].preview.title, "Ocean");
        }
        let nul_framed = format!(" \0<frameset>{real}</frameset>");
        assert!(
            parse_browse_page(&nul_framed).is_err(),
            "literal NUL must not clear frameset-ok"
        );
        // A leading BOM is still decoder-skipped: the frameset latches.
        let leading = format!("\u{FEFF}<frameset>{real}</frameset>");
        assert!(
            parse_browse_page(&leading).is_err(),
            "leading BOM must be skipped, letting the frameset latch"
        );
    }

    #[test]
    fn body_html_head_end_tags_do_not_pop_through_foreign_root() {
        // `</body>`/`</html>` never pop the stack, and a stale `<head>`
        // is not a pop-through target: none of them closes the svg
        // root from inside, so the marker script after it stays inside
        // foreign content (inert). Ordinary `<div>` DOES pop through
        // (asserted in the positive cases below).
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        for tag in ["body", "html", "head"] {
            let page = format!("<{tag}><svg><g></{tag}>{real}");
            assert!(
                parse_browse_page(&page).is_err(),
                "</{tag}> must not pop through the foreign root"
            );
        }
    }

    #[test]
    fn ordinary_select_blocks_pop_through_and_ignores_contents() {
        // In-select (ordinary stack): a start tag inside an open
        // `select` is ignored (no ancestor push) — `svg`/`math` starts
        // included: no foreign root is pushed from inside a select, so
        // a script token after the ignored `<svg>` is processed IN the
        // select (script is a select-content token) and carries the
        // marker. (The pre-fix behaviour pushed the svg root, making
        // that script foreign/inert — the bypass this test now pins
        // shut.) An end tag naming an ancestor BELOW the select likewise
        // stops at the select instead of popping through it.
        let decoy = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Decoy"}
        ]));
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        // `<svg>`/`<g>` inside the select are ignored outright; the
        // marker script inside the select then counts.
        let page = parse_browse_page(&format!(
            "<div><select><svg><g></div>{decoy}</g></svg></select></div>{real}"
        ))
        .unwrap();
        assert_eq!(page.items[0].preview.title, "Decoy");
        // The `<div>` inside the select is ignored outright too, and
        // the `<svg>` after it: the decoy script counts in-select.
        let page = parse_browse_page(&format!(
            "<select><div><svg><g></div>{decoy}</g></svg></select>{real}"
        ))
        .unwrap();
        assert_eq!(page.items[0].preview.title, "Decoy");
        // Foreign-segment twin: `</div>` names the div below the select
        // IN THE SAME foreign segment — the foreign end-tag handler's
        // select stop keeps the select open, the nested `<svg>` is
        // ignored in-select, and the decoy script counts. (Without the
        // select stop, `</div>` would truncate through the select, the
        // `<svg>` would push a foreign root, and the decoy would stay
        // inert with the real marker winning.)
        let page = parse_browse_page(&format!(
            "<svg><foreignObject><div><select></div><svg>{decoy}</svg></select></div></foreignObject></svg>{real}"
        ))
        .unwrap();
        assert_eq!(page.items[0].preview.title, "Decoy");
        // The same in-select svg inside a foreignObject select (the
        // round-35 decoy shape): the `{}` script token inside it is an
        // in-select HTML script now, so its payload is the marker —
        // and is not a Workshop catalog.
        assert!(
            parse_browse_page(
                "<svg><foreignObject><select><svg><script id=\"valve-ssr-data\">{}</script></svg></select></foreignObject></svg>"
            )
            .is_err(),
            "in-select svg must be ignored, leaving the script an HTML marker"
        );
        // `</script>` pops a script element opened inside the select,
        // so it cannot SPECIAL-block the `</select>` that follows:
        // the script below is a complete (empty-payload) element and
        // the real marker after `</select>` still counts.
        let page =
            parse_browse_page(&format!("<select><script>ignored</script></select>{real}")).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        // An `hr` inside the select pops through the select (only):
        // the `<svg>` after it then pushes a genuine foreign root and
        // keeps the decoy script inert. (If the hr instead ran the
        // generic p-closing auto-close it would leave the select open
        // below this scanner's ancestor model and the svg would be
        // ignored in-select, letting the decoy count.)
        let page =
            parse_browse_page(&format!("<select><hr><svg>{decoy}</svg></select>{real}")).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        // The select-popping starters `input`/`keygen`/`textarea` are
        // allowed in-select: each pops through the open select, so the
        // `<svg>` after it pushes a genuine foreign root (decoy inert,
        // real marker wins) instead of being ignored in-select.
        for starter in ["<input>", "<keygen>", "<textarea></textarea>"] {
            let page =
                parse_browse_page(&format!("<select>{starter}<svg>{decoy}</svg>{real}")).unwrap();
            assert_eq!(page.items[0].preview.title, "Ocean", "starter {starter}");
        }
        // Select-content tags still process: options insert/auto-close
        // and `</select>` closes the select, after which the real
        // marker counts.
        let page =
            parse_browse_page(&format!("<select><option>one<option>two</select>{real}")).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
    }

    #[test]
    fn in_select_raw_text_starters_ignored_and_textarea_pops_select() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        // `style` is not a select-content token: while a `select` is
        // open it is ignored AND does not enter raw-text state, so the
        // script tag spelled inside its (never-opened) text is parsed
        // as a real script start tag — the decoy becomes the marker
        // and its `{}` payload fails extraction. (With the old
        // raw-entry behaviour the style text swallowed the decoy and
        // the real marker won.)
        let style_in_select = format!(
            "<select><style><script id=\"valve-ssr-data\">{{}}</script></style></select>{real}"
        );
        assert!(
            parse_browse_page(&style_in_select).is_err(),
            "style ignored in-select must not enter raw text"
        );
        // `textarea` is a select-popping starter: it pops through the
        // open select and is then processed as RCDATA, so the script
        // spelled inside it stays inert text and the real marker wins.
        let page = parse_browse_page(&format!(
            "<select><textarea><script id=\"valve-ssr-data\">{{}}</script></textarea></select>{real}"
        ))
        .unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Template twin: a `style` inside a select opened inside a
        // template is likewise ignored without entering nested
        // raw-text state; the script spelled inside is consumed as a
        // nested script (inert), never reaching the marker verdict as
        // style text, and the real marker after the template wins.
        let page = parse_browse_page(&format!(
            "<template><select><style><script id=\"valve-ssr-data\">{{}}</script></style></select></template>{real}"
        ))
        .unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Template textarea pops the template-local select into RCDATA.
        let page = parse_browse_page(&format!(
            "<template><select><textarea><script id=\"valve-ssr-data\">{{}}</script></textarea></select></template>{real}"
        ))
        .unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
    }

    #[test]
    fn round53_template_foreign_in_select_is_bounded_within_template() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        // A `select` opened BEFORE the template in the same foreign
        // segment (inside the svg `foreignObject`, at the same foreign
        // depth the template contents still sit at) must not put the
        // template contents in-select: the `<style>` at the integration
        // point inside the template is processed and enters raw text,
        // so the `</template>` spelled in its text (and the real marker
        // after it, still style text) never closes/counts — no marker
        // remains. (The unbounded `seg_has` saw the pre-template select,
        // ignored the style in-select, and the in-style `</template>`
        // closed the template early, letting the real marker count.)
        let page = format!(
            "<svg><foreignObject><select><template><style></template>{real}</style></template></select></foreignObject></svg>"
        );
        assert!(
            parse_browse_page(&page).is_err(),
            "pre-template select must not in-select-ignore the template's style"
        );
        // Control: a `select` opened INSIDE the template (same foreign
        // segment, seq after the template opened) still in-select-ignores
        // the style — it never enters raw text, the `</template>` closes
        // the template, and the real marker counts.
        let page = parse_browse_page(&format!(
            "<svg><foreignObject><template><select><style></template>{real}</style></select></template></foreignObject></svg>"
        ))
        .unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
    }

    #[test]
    fn round54_template_foreign_in_select_bounded_by_innermost_template() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        // A `select` opened inside the OUTER template but BEFORE a nested
        // template (same foreign segment) must not put the nested
        // template's contents in-select: bounding by the outer
        // `template_open_seq` alone saw that select (seq greater than the
        // outer template's) and ignored the nested `<style>`, so the
        // `</template>`s spelled in its text closed both templates and
        // the real marker counted. Bounded by the innermost template
        // marker seq, the style enters raw text and the marker stays
        // inert style text — no marker remains.
        let page = format!(
            "<svg><foreignObject><template><select><template><style></template></template>{real}</style></template></select></template></foreignObject></svg>"
        );
        assert!(
            parse_browse_page(&page).is_err(),
            "pre-nested-template select must not in-select-ignore the nested style"
        );
        // Control: a `select` opened INSIDE the nested template still
        // in-select-ignores the style — it never enters raw text, the two
        // `</template>`s close both templates, and the real marker counts.
        let page = parse_browse_page(&format!(
            "<svg><foreignObject><template><template><select><style></template></template>{real}</style></select></template></template></foreignObject></svg>"
        ))
        .unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
    }

    #[test]
    fn round55_template_foreign_in_select_in_table_bounded_by_innermost_template() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        // In-select-in-table END tag in the template's foreign segment: a
        // table-family end inside a NESTED template must not pop a `select`
        // (and its table) opened in the OUTER template before the nested
        // one — the reset scan from the select stops at the innermost
        // template ancestor. Bounding the segment select by the OUTER
        // `template_open_seq` alone saw that select (seq greater than the
        // outer template's), so the nested `</table>` truncated the
        // segment through it; back in the OUTER template the following
        // `<style>` then entered raw text instead of being
        // in-select-ignored, the `</template>` in its text stayed inert,
        // and the real marker was lost. Bounded by the innermost
        // template, the select survives: back in the outer template the
        // style is in-select-ignored, `</template>` closes the outer
        // template, and the real marker counts.
        let page = parse_browse_page(&format!(
            "<svg><foreignObject><template><table><select><template></table></template><style></template>{real}</style></select></table></template></foreignObject></svg>"
        ))
        .unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Control: a `select` (and its table) opened INSIDE the nested
        // template: `</table>` there is a genuine in-select-in-table end
        // — it pops the select, so back in the outer template the style
        // enters raw text, the `</template>` in its text closes nothing,
        // and the real marker stays inert style text (no marker remains).
        let page = format!(
            "<svg><foreignObject><template><template><table><select></table></template><style></template>{real}</style></select></table></template></template></foreignObject></svg>"
        );
        assert!(
            parse_browse_page(&page).is_err(),
            "nested-template select must still pop on its own table end"
        );
    }

    #[test]
    fn round56_cross_stack_select_in_table_and_form_pointer_cases() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let decoy = "<script id=\"valve-ssr-data\">{}</script>";
        let ok_title =
            |page: &str| parse_browse_page(page).map(|p| p.items[0].preview.title.clone());

        // Cross-stack in-select-in-table START (foreign segment select,
        // ordinary table below the foreign root): `<td>` pops the
        // segment select and inserts, so the following svg root exists
        // and the decoy inside it is inert.
        let page = format!(
            "<table><svg><foreignObject><select><td><svg><g>{decoy}</td></foreignObject></svg></table>{real}"
        );
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "cross-stack td start pops segment select"
        );
        // Cross-stack in-select-in-table END: `</table>` in the segment
        // pops the segment select (ordinary table below), then
        // reprocesses through the ordinary table.
        let page =
            format!("<table><svg><foreignObject><select></table><svg><g>{decoy}</g></svg>{real}");
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "cross-stack table end pops segment select"
        );
        // Segment-select-blocked `</form>`: F1 is popped by `</div>`
        // (pointer stays set), then a segment `select` blocks the
        // intervening `</form>` (ignored in-select), so the pointer
        // survives and the second form is vetoed (it does not close
        // the p, which SPECIAL-blocks the `</span>` pop-through;
        // decoy inert). Without the guard that `</form>` clears the
        // pointer, F2 is allowed, closes the p, and the decoy is taken.
        let page = format!(
            "<svg><foreignObject><div><form></div><select></form></select><span><p><form></form><svg><g></span>{decoy}</g></svg></foreignObject></svg>{real}"
        );
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "select-blocked form end keeps pointer"
        );
        // Template segment twin (cross-stack start): table in the
        // ordinary template stack, select in the template's foreign
        // segment — `<td>` pops the segment select.
        let page = format!(
            "<template><table><svg><foreignObject><select><td><svg><g>{decoy}</td></foreignObject></svg></table></template>{real}"
        );
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "template cross-stack td start"
        );
        // Template in-table form (foreign segment twin of the ordinary
        // in-table form pointer test): inserted-and-popped form sets
        // the pointer, the next form is ignored and does not close
        // the p, so the decoy stays inert inside the svg.
        let page = format!(
            "<template><svg><foreignObject><span><p><table><form></table><form></form><svg><g></span>{decoy}</g></svg></foreignObject></svg></template>{real}"
        );
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "template in-table form pointer"
        );
        // Template colgroup: an svg start (and non-whitespace text)
        // while a colgroup opened inside the template is current pops
        // it; the svg root still exists and the decoy stays inert.
        let page = format!(
            "<template><table><colgroup><svg><g>{decoy}</g></svg></table></template>{real}"
        );
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "template svg pops colgroup"
        );
        let page = format!(
            "<template><table><colgroup>x<svg><g>{decoy}</g></svg></table></template>{real}"
        );
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "template text pops colgroup"
        );
    }

    #[test]
    fn decoy_markers_outside_a_real_script_tag_are_ignored() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        for decoy in [
            "<!-- <script id=\"valve-ssr-data\">{}</script> -->",
            "<div title=\"<script id='valve-ssr-data'>\"></div>",
            "<script id=\"decoy\" id=\"valve-ssr-data\">{}</script>",
            "<script>var s = \"<script id='valve-ssr-data'>\";</script>",
            // Id VALUE matching is case-sensitive (only names fold case).
            "<script id=\"VALVE-SSR-DATA\">{}</script>",
            // A `/` is part of an unquoted value, so this id is `valve-ssr-data/`.
            "<script id=valve-ssr-data/>{}</script>",
            // Doubled `=`: the second `=` is the first character of an
            // unquoted value, so the id is `=valve-ssr-data` (or
            // `="valve-ssr-data"` with the quote as data) — never the
            // marker, however the whitespace is spaced.
            "<script id==valve-ssr-data>{}</script>",
            "<script id==\"valve-ssr-data\">{}</script>",
            "<script id= =valve-ssr-data>{}</script>",
            "<script id = = \"valve-ssr-data\">{}</script>",
            // A bare earlier `id` wins (empty value) over the later marker id.
            "<script id id=\"valve-ssr-data\">{}</script>",
            // Script-like markup inside other raw-text/RCDATA elements is text.
            "<style><script id=\"valve-ssr-data\">{}</script></style>",
            "<title><script id=\"valve-ssr-data\">{}</script></title>",
            "<textarea><script id=\"valve-ssr-data\">{}</script></textarea>",
            "<xmp><script id=\"valve-ssr-data\">{}</script></xmp>",
            "<template><script id=\"valve-ssr-data\">{}</script></template>",
            // `</scriptx>` does not end script raw text (no delimiter after name):
            // the marker script tag after it is still inside the first script's text.
            "<script>var s = \"</scriptx><script id='valve-ssr-data'>\";</script>",
            // Double-escaped script data: the inner `</script>` only drops back to
            // single-escaped; the marker script tag stays inert text until `-->`.
            "<script><!--<script></script><script id=\"valve-ssr-data\">{}</script>--></script>",
            // `--!>` in double-escaped script data has NO exit (WHATWG
            // §13.2.5.29: `!` in the double-escaped dash-dash state is
            // ordinary data reconsumed in the double-escaped state), so
            // the following `</script>` only drops back to single-escaped
            // and the marker tag after it stays inert text.
            "<script><!--<script>--!></script><script id=\"valve-ssr-data\">{}</script>--></script>",
            // A quote still open (not the id value's own) at the marker: the marker
            // sits inside another attribute's quoted value.
            "<script data-x=\"oops <script id='valve-ssr-data'>\"></script>",
            // Foreign content: a `<script>` inside SVG is not HTML script data.
            "<svg><script id=\"valve-ssr-data\">{}</script></svg>",
            // HTML-namespace `<![cdata[` is a bogus comment to the first `>`.
            "<![cdata[<script id=\"valve-ssr-data\">{}</script>]]>",
            // A `</template>` inside a quoted attribute of a nested tag does
            // not close the template; the script inside stays inert.
            "<template><div title=\"</template>\"><script id=\"valve-ssr-data\">{}</script></div></template>",
            // Same for a nested `<template>` START tag's quoted attribute
            // (the fallthrough recognition consuming the whole tag tail):
            // the quoted close must not close the outer template, so the
            // script after the real nested close stays inert.
            "<template><template title=\"</template>\"></template><script id=\"valve-ssr-data\">{}</script></template>",
            // And for a nested `</template>` END tag's quoted attribute
            // (tail consumed past the name only at depth > 1): the quoted
            // second close must not decrement the depth again.
            "<template><template></template title=\"</template>\"><script id=\"valve-ssr-data\">{}</script></template>",
            // Nested `<template/>`: the solidus is ignored, so the inner
            // template still needs its own `</template>` — the single close
            // here only closes the inner one and the marker stays inert.
            "<template><template/></template><script id=\"valve-ssr-data\">{}</script></template>",
            // Foreign content inside a template shares the foreign stack:
            // a `<script>` under `<svg>` in template contents is a foreign
            // element, not HTML script data.
            "<template><svg><script id=\"valve-ssr-data\">{}</script></svg></template>",
            // A FOREIGN `template` element inside the template matches the
            // `</template>` foreign end-tag walk first: it closes only
            // itself, the script under the svg stays foreign/inert.
            "<template><svg><template></template><script id=\"valve-ssr-data\">{}</script></svg></template>",
            // Opposite-namespace insertion: the `svg` element inside MathML
            // content is a MathML element, so the `desc` below it is a
            // MathML desc (plain foreign), and the script under it is a
            // foreign element, not a marker.
            "<math><svg><desc><script id=\"valve-ssr-data\">{}</script></desc></svg></math>",
            // MathML `title` is a plain foreign element (no RCDATA, no
            // integration point): the script under it stays foreign.
            "<math><title><script id=\"valve-ssr-data\">{}</script></title></math>",
            // annotation-xml without an HTML encoding is not an HTML
            // integration point.
            "<math><annotation-xml encoding=\"text/plain\"><script id=\"valve-ssr-data\">{}</script></annotation-xml></math>",
            // Double-escaped script data inside a template: the inner
            // `</script>` only drops back to single-escaped.
            "<template><script><!--<script></script><script id=\"valve-ssr-data\">{}</script>--></script></template>",
            // (An `svg` start tag inside an HTML select is IGNORED
            // in-select — no foreign root — so a script token inside it
            // is an in-select HTML script marker, asserted in
            // `ordinary_select_blocks_pop_through_and_ignores_contents`
            // instead of here.)
            // `</svg>` is ignored while an HTML element inserted AT an
            // integration point (`div` inside `foreignObject` here) is the
            // current node: the marker script below it is still inside
            // that HTML element — but as an HTML script it WOULD be a real
            // marker, so this shapes as a positive case below instead of a
            // decoy. (Breakout elements like `div`/`span` directly under
            // `<svg>` pop the foreign ancestors and become HTML content
            // outright — likewise positive, asserted below.)
        ] {
            let page = parse_browse_page(&format!("{decoy}{real}"))
                .unwrap_or_else(|e| panic!("decoy {decoy:?} accepted as marker: {e}"));
            assert_eq!(page.items.len(), 1, "decoy: {decoy}");
            assert_eq!(page.items[0].preview.title, "Ocean");
        }
        // Positive foreign-content cases: a marker script on an HTML
        // current node inside foreign content IS an HTML script element —
        // below an HTML element inserted at an integration point
        // (`div` in `foreignObject`), directly at an integration point,
        // and inside a breakout element (`div`/`span` under `<svg>` pop
        // the foreign ancestors and become HTML content).
        for positive in [
            format!("<svg><foreignObject><div>{real}</div></foreignObject></svg>"),
            format!("<svg><foreignObject>{real}</foreignObject></svg>"),
            format!("<svg><div>{real}</div></svg>"),
            format!("<svg><span>{real}</span></svg>"),
            // MathML text integration point (`mi`): script is HTML there.
            format!("<math><mi>{real}</mi></math>"),
            // MathML annotation-xml with HTML encoding is an HTML
            // integration point (not a text integration point).
            format!("<math><annotation-xml encoding=\"text/html\">{real}</annotation-xml></math>"),
            // SVG `title` is an HTML integration point but NOT RCDATA: a
            // script token inside it is processed as HTML.
            format!("<svg><title>{real}</title></svg>"),
            // Frameset-ok is "not ok" after `pre` (an enumerated setter),
            // so the frameset token is ignored there and the real marker
            // inside it still counts. (A plain `div` does NOT set it —
            // asserted as a negative below.)
            format!("<pre></pre><frameset>{real}</frameset>"),
            // Dispatcher clause: `svg` under a MathML annotation-xml (any
            // encoding) is a genuine SVG element, so `desc` below it is an
            // HTML integration point and the script is HTML.
            format!("<math><annotation-xml><svg><desc>{real}</desc></svg></annotation-xml></math>"),
            // `</template>` inside foreign content walks to the HTML
            // template element and closes it (and the svg inside it).
            format!("<template><svg></template>{real}"),
            // Depth-1 `</template>` pops the matched FOREIGN template
            // element only; the outer `</template>` then closes the HTML
            // template and the real marker counts.
            format!("<template><svg><template></template></svg></template>{real}"),
            // Nested `</template>` at depth > 1 decrements even with
            // foreign content open inside the inner template.
            format!("<template><template><svg></template></svg></template>{real}"),
            // Foreign `</br>` breakout sets frameset-ok "not ok" even
            // though it pops every foreign element, so the frameset
            // token is ignored and the marker inside it still counts.
            format!("<svg></br><frameset>{real}</frameset>"),
            // In-body pop-through: `</div>` inside the svg names the
            // ordinary HTML ancestor below the root — it pops through
            // the ancestor AND the foreign root, so the marker after
            // it is back on an HTML current node.
            format!("<div><svg><g></div>{real}"),
            // Same, with the ancestor an HTML element inside
            // foreignObject and the root a NESTED svg: `</div>` pops
            // through the div and the inner root; the marker sits at
            // the foreignObject integration point.
            format!("<svg><foreignObject><div><svg><g></div>{real}</foreignObject></svg>"),
            // Template mirror: the ancestor div is inside the template,
            // the svg inside it; `</div>` pops through both.
            format!("<template><div><svg><g></div></template>{real}"),
        ] {
            let page = parse_browse_page(&positive)
                .unwrap_or_else(|e| panic!("positive case {positive:?} rejected: {e}"));
            assert_eq!(page.items.len(), 1, "positive: {positive}");
            assert_eq!(page.items[0].preview.title, "Ocean");
        }
        // Frameset context: script tokens are ignored in frameset /
        // after-frameset, so a marker script inside a frameset document
        // (even the otherwise-real fixture) is never a marker.
        let framed = format!("<frameset>{real}</frameset>");
        assert!(
            parse_browse_page(&framed).is_err(),
            "script inside frameset context must be ignored"
        );
        // A `div` does not set frameset-ok "not ok" (only the enumerated
        // in-body setters do), so the frameset after it still latches and
        // the marker inside is frameset-context script text.
        let div_framed = format!("<div></div><frameset>{real}</frameset>");
        assert!(
            parse_browse_page(&div_framed).is_err(),
            "frameset after a non-setter tag must latch frameset context"
        );
        // Implicit body insertion resets frameset-ok to "ok": `template`
        // (head content) sets it "not ok", but the following `div`
        // inserts the body implicitly (and does not itself set the
        // flag), so the frameset token latches again.
        let implicit_body = format!("<template></template><div></div><frameset>{real}</frameset>");
        assert!(
            parse_browse_page(&implicit_body).is_err(),
            "implicit body creation must reset frameset-ok before the frameset token"
        );
        // `</>` is dropped outright (not text): it must not set
        // frameset-ok "not ok", so the frameset token still latches.
        let dropped_end = format!("</><frameset>{real}</frameset>");
        assert!(
            parse_browse_page(&dropped_end).is_err(),
            "</> must be dropped without touching frameset-ok"
        );
        // Whitespace character references are whitespace text: they do
        // not set frameset-ok "not ok", so the frameset token latches.
        for ws_ref in ["&#32;", "&#x9;", "&Tab;"] {
            let ws_framed = format!("{ws_ref}<frameset>{real}</frameset>");
            assert!(
                parse_browse_page(&ws_framed).is_err(),
                "whitespace char-ref {ws_ref} must not clear frameset-ok"
            );
        }
        // Mismatched-quote decoy: the forward scanner merges the decoy tag
        // and the real opener into one tag (the decoy's quoted id value
        // only closes at the real tag's opening quote), so the real marker
        // is attribute-name text inside the merged tag — NOT a marker. The
        // legacy backward-search fallback that rescued it treated the
        // quoted `<script` fragment as an opener; that is removed, so the
        // page now fails closed instead of extracting the merged content.
        let merged = format!("<script id=\"valve-ssr-data' >{{}}</script>{real}");
        assert!(
            parse_browse_page(&merged).is_err(),
            "merged-tag fragment must not be treated as the marker opener"
        );
        // `<plaintext>` inside a special HTML element inside `<svg>`: the
        // current node is HTML (the div), so plaintext swallows the rest
        // of the document even though the foreign stack is stale-nonempty —
        // the real marker after the svg close must NOT be accepted.
        let swallowed = format!("<svg><div><plaintext></div></svg>{real}");
        assert!(
            parse_browse_page(&swallowed).is_err(),
            "plaintext must swallow the rest of the document"
        );
        // `<plaintext>` at an HTML integration point (inside
        // `<foreignObject>`) is an HTML token: it swallows the rest too.
        let swallowed_at_integration =
            format!("<svg><foreignObject><plaintext></foreignObject></svg>{real}");
        assert!(
            parse_browse_page(&swallowed_at_integration).is_err(),
            "plaintext at an integration point must swallow the rest"
        );
        // A void special inside foreign content (`<br>`) is not left as
        // the current node: `</svg>` pops normally and the real marker
        // after it is accepted.
        let void_popped = format!("<svg><br></svg>{real}");
        let page = parse_browse_page(&void_popped).expect("void-pop marker page parses");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Whitespace around `=` (after-attribute-name state): the pending
        // `id` name still owns the quoted marker value.
        let spaced = real.replacen("id=\"valve-ssr-data\"", "id = \"valve-ssr-data\"", 1);
        let page = parse_browse_page(&spaced).expect("spaced `=` marker page parses");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Character references in the id value decode before matching:
        // `valve-ssr-&#100;ata` and leading-numeric forms carry the marker.
        for encoded in [
            real.replacen("valve-ssr-data", "valve-ssr-&#100;ata", 1),
            real.replacen("valve-ssr-data", "&#118;alve-ssr-data", 1),
            real.replacen("valve-ssr-data", "valve&#45;ssr&#x2d;data", 1),
        ] {
            let page = parse_browse_page(&encoded).expect("char-ref encoded marker page parses");
            assert_eq!(page.items.len(), 1, "encoded marker: {encoded}");
            assert_eq!(page.items[0].preview.title, "Ocean");
        }
    }

    #[test]
    fn round25_scope_unification_template_boundary_and_linear_generic_close() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let decoy = "<script id=\"valve-ssr-data\">{}</script>";
        // Generic foreign truncation guard across ALL segments: the
        // `</circle>` match sits in the OUTER segment below an HTML
        // `div` (outer segment) with a nested root open above it — the
        // tag must not pop the nested root/outer elements through the
        // div, so the decoy stays foreign/inert.
        let outer_guard = format!(
            "<svg><circle><foreignObject><div><svg></circle>{decoy}</svg></div></foreignObject></svg>{real}"
        );
        let page = parse_browse_page(&outer_guard).expect("outer-segment guard parses via real");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Scope-bound auto-close: the `h2` start must not close the `p`
        // through the intervening `object` scope stop, so the later
        // pop-through `</div>` inside the svg stays blocked (decoy inert).
        let scoped_autoclose = format!(
            "<div><p><object><h2><svg><g></div>{decoy}</g></svg></h2></object></p></div>{real}"
        );
        let page = parse_browse_page(&scoped_autoclose).expect("scoped auto-close parses via real");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Unified pop-through scope (missed blocker): a breakout `div`
        // lives in the foreign HTML stack at depth 0; an `object`
        // pushed afterwards lives in the ordinary stack ABOVE it and
        // blocks the pop-through `</div>` inside the nested svg.
        let depth0_blocker =
            format!("<svg><g><div><object><svg><g></div>{decoy}</g></svg></object></div>{real}");
        let page = parse_browse_page(&depth0_blocker).expect("depth-0 blocker parses via real");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Unified pop-through scope (over-block): a depth-0 breakout
        // `table` scope-stop sits BELOW the ordinary `div` target, so
        // it must not block the pop-through — the real marker counts.
        let depth0_below = format!("<svg><g><table><div><svg><g></div>{real}");
        let page = parse_browse_page(&depth0_below).expect("depth-0 below-target parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Nested template boundary: the inner `</div>` (inside the
        // nested template) must not truncate the outer-template `div`,
        // so the later pop-through `</div>` inside the svg still finds
        // it and the real marker counts.
        let nested_tpl =
            format!("<template><div><template></div></template><svg><g></div></template>{real}");
        let page = parse_browse_page(&nested_tpl).expect("nested template boundary parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Linear generic foreign close: repeated `</g><g>` over a deep
        // retained foreign stack must not rescan the retained prefix
        // counting roots per tag.
        let html = format!(
            "<svg>{}{}{}</svg>{real}",
            "<g>".repeat(60_000),
            "</g><g>".repeat(60_000),
            "</g>".repeat(60_000)
        );
        let started = std::time::Instant::now();
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn pop_through_scope_phantom_template_and_autoclose_cases() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let decoy = "<script id=\"valve-ssr-data\">{}</script>";
        // Scope stop in the ORDINARY ancestor stack blocks pop-through:
        // `<div><object><svg></div>` — the object above the div is a
        // scope element, so the script after `</div>` stays inside the
        // svg (inert decoy); the real marker after the closes counts.
        let scoped = format!("<div><object><svg><g></div>{decoy}</g></svg></object></div>{real}");
        let page = parse_browse_page(&scoped).expect("scope-blocked page parses via real");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Generic foreign end pairing: `</g>` pops the nested svg root
        // element above it too, so the following `</svg>` closes the
        // OUTER root (no phantom root strands the marker).
        let phantom = format!("<svg><g><svg></g></svg>{real}");
        let page = parse_browse_page(&phantom).expect("phantom-root page parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Template boundary: `</div>` inside the template must not
        // truncate the pre-template div from the shared ancestor
        // stack, so the later legit pop-through `</div>` inside the
        // svg still finds it and the real marker counts.
        let templated = format!("<div><template></div></template><svg><g></div>{real}");
        let page = parse_browse_page(&templated).expect("template-boundary page parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Auto-close: `<dt>` spec-closes the open `<dd>`, so `</dd>`
        // inside the svg has no live dd ancestor to pop through and
        // the decoy stays inert inside the foreign content.
        let autoclose = format!("<dl><dd><dt><svg><g></dd>{decoy}</g></svg></dt></dl>{real}");
        let page = parse_browse_page(&autoclose).expect("dd/dt auto-close page parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
    }

    #[test]
    fn unmatched_ordinary_end_tags_and_failed_pop_throughs_stay_linear() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        // 200k nested divs then 200k unmatched `</span>`: every unmatched
        // ordinary end tag used to linearly rescan the ancestor stack.
        let html = format!(
            "{}{}{real}",
            "<div>".repeat(200_000),
            "</span>".repeat(200_000)
        );
        let started = std::time::Instant::now();
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        // Repeated failed pop-throughs (`</div>` with no div ancestor)
        // over a deep `<svg><g>` stack: every failed verdict used to
        // rescan the foreign element stack for integration points.
        let html = format!(
            "<svg>{}</div>{}</svg>{real}",
            "<g>".repeat(60_000),
            "</div>".repeat(59_999)
        );
        let started = std::time::Instant::now();
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn round27_scope_any_other_table_applet_and_search_cases() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let decoy = "<script id=\"valve-ssr-data\">{}</script>";
        // List-item scope: the `ol` between `li` and the svg bounds the
        // `li` search, so `</li>` inside the svg must not pop through
        // (decoy inert); without the `ol` it pops through to real.
        let li_blocked = format!("<li><ol><svg><g></li>{decoy}</g></svg></ol></li>{real}");
        let page = parse_browse_page(&li_blocked).expect("li-scope page parses via real");
        assert_eq!(page.items[0].preview.title, "Ocean");
        let li_allowed = format!("<li><svg><g></li>{real}");
        let page = parse_browse_page(&li_allowed).expect("li pop-through parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Any-other reprocess: `</span>` naming an ordinary ancestor
        // below the foreign root pops through it (root included) when
        // no SPECIAL element intervenes; a `div` (or `search`) special
        // above the match blocks the walk and the decoy stays inert.
        let span = format!("<span><svg><g></span>{real}");
        let page = parse_browse_page(&span).expect("any-other span pop-through parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        let span_div = format!("<span><div><svg><g></span>{decoy}</g></svg></div></span>{real}");
        let page = parse_browse_page(&span_div).expect("span/div special-blocked parses via real");
        assert_eq!(page.items[0].preview.title, "Ocean");
        let span_search =
            format!("<span><search><svg><g></span>{decoy}</g></svg></search></span>{real}");
        let page =
            parse_browse_page(&span_search).expect("span/search special-blocked parses via real");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Template twin of the any-other reprocess.
        let span_tpl = format!("<template><span><svg><g></span></template>{real}");
        let page = parse_browse_page(&span_tpl).expect("template any-other parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Table scope: a `td` above the table does not bound the
        // table-scope search, so `</table>` pops through td+svg.
        let table = format!("<table><td><svg><g></table>{real}");
        let page = parse_browse_page(&table).expect("table-scope pop-through parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Applet specific end tag in a foreign segment: implied ends
        // (`p`) generate, then applet pops, so the foreignObject (and
        // svg) close normally and the marker is real.
        let applet =
            format!("<svg><foreignObject><applet><p></applet></foreignObject></svg>{real}");
        let page = parse_browse_page(&applet).expect("applet specific pop parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // `search` closes an open `p` on its start tag (P_CLOSERS): after
        // `</search>` the segment is empty and the roots close cleanly.
        let search_p =
            format!("<svg><foreignObject><p><search></search></foreignObject></svg>{real}");
        let page = parse_browse_page(&search_p).expect("search p-closer parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Repeated scope-blocked pop-throughs over a deep per-name stack
        // stay linear via the `rposition_below` binary search.
        let html = format!(
            "<svg><foreignObject>{}<td><svg>{}</svg></td></foreignObject></svg>{real}",
            "<div>".repeat(60_000),
            "</div>".repeat(60_000)
        );
        let started = std::time::Instant::now();
        let page = parse_browse_page(&html).unwrap();
        assert_eq!(page.items[0].preview.title, "Ocean");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn round35_form_remove_only_td_table_scope_and_leading_equals_cases() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let decoy = "<script id=\"valve-ssr-data\">{}</script>";
        // `</form>` below a foreign root removes the FORM NODE ONLY:
        // the svg stays open, so the decoy script inside it is inert
        // foreign content and the real marker after `</svg>` counts.
        // (Pop-through truncation would strand the decoy on an HTML
        // current node and it would be taken as the marker.)
        let form_below_svg = format!("<form><svg><g></form>{decoy}</g></svg>{real}");
        let page = parse_browse_page(&form_below_svg).expect("form remove-only parses via real");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Segment twin: `</form>` inside a foreignObject segment removes
        // only the form, leaving the `div` above it open as a SPECIAL
        // blocker — the later `</span>`/`</foreignObject>`/`</svg>` are
        // all ignored through it, so the decoy script below the div is
        // on an HTML current node and IS taken as the marker (whose
        // `{}` payload then fails extraction).
        let form_segment = format!(
            "<svg><foreignObject><span><form><div></form></span></foreignObject>{decoy}</svg>{real}"
        );
        assert!(
            parse_browse_page(&form_segment).is_err(),
            "segment form removal leaves div blocker, decoy is the marker"
        );
        // Ordinary `</form>` (no foreign content): form node removed,
        // the div above it stays and is then closed by its own end tag.
        let form_ordinary = format!("<form><div></form></div>{real}");
        let page = parse_browse_page(&form_ordinary).expect("ordinary form remove-only parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // `td` searches use TABLE scope: an `object` (a default-scope
        // stop) inside the cell does not bound the in-cell `</td>`
        // search, so it pops through object+svg and the real marker
        // lands on an HTML current node.
        let td_object = format!("<table><td><object><svg><g></td>{real}");
        let page = parse_browse_page(&td_object).expect("td table-scope pop-through parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Leading `=` in tag_attrs: `<font = color="red">` — the `=` is
        // an attribute NAME (before-attribute-name state), so `color`
        // is still parsed and the font breaks out of the svg; the
        // decoy on the resulting HTML current node is the marker and
        // its `{}` payload fails extraction.
        let font_eq = format!("<svg><g><font = color=\"red\"></font>{decoy}</g></svg>{real}");
        assert!(
            parse_browse_page(&font_eq).is_err(),
            "leading-= font breakout makes the decoy the marker"
        );
    }

    #[test]
    fn round48_table_family_template_popthrough_and_cdata_bracket_cases() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        // `</tr>` / `</tbody>` are table-scope specific end tags: they
        // pop through the open cell and the foreign root (like the
        // in-cell `</td>`), landing the real marker on an HTML node.
        for end in ["tr", "tbody"] {
            let page = parse_browse_page(&format!("<table><tbody><tr><td><svg><g></{end}>{real}"))
                .unwrap_or_else(|e| panic!("</{end}> pop-through must parse: {e}"));
            assert_eq!(page.items[0].preview.title, "Ocean", "</{end}>");
        }
        // Cell/row/section START tags auto-close the open cell, row,
        // and section: the second `<td>` closes the first cell (and
        // the div inside it), so the later `</td>` pops the SECOND
        // cell through the svg and the real marker counts.
        let cell_start = format!("<table><tr><td><div><td><svg><g></td></tr></table>{real}");
        let page = parse_browse_page(&cell_start).expect("td start auto-close parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        let row_start = format!("<table><tr><td><svg><g><tr><td></td></tr></table>{real}");
        let page = parse_browse_page(&row_start).expect("tr start auto-close parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // Nested `</template>` (depth > 1) pops through foreign
        // entries opened inside the INNER template: the svg opened
        // inside the inner template leaves with its close, so the
        // outer close and the real marker parse cleanly.
        let nested_foreign =
            format!("<template><template><svg><foreignObject><div></template></template>{real}");
        let page = parse_browse_page(&nested_foreign).expect("nested template pop-through parses");
        assert_eq!(page.items[0].preview.title, "Ocean");
        // CDATA surplus bracket: `]]]>` emits the extra `]` as
        // character data (non-whitespace), clearing frameset-ok so
        // the frameset is ignored and the real marker counts. An
        // EMPTY CDATA section emits no characters: frameset-ok
        // survives, the frameset latches, and the marker is inert.
        let surplus = format!("<svg><![CDATA[]]]]> </svg><frameset>{real}</frameset>");
        let page = parse_browse_page(&surplus).expect("surplus CDATA bracket clears frameset-ok");
        assert_eq!(page.items[0].preview.title, "Ocean");
        let empty = format!("<svg><![CDATA[]]></svg><frameset>{real}</frameset>");
        assert!(
            parse_browse_page(&empty).is_err(),
            "empty CDATA section emits no character token, frameset latches"
        );
    }

    #[test]
    fn round49_table_quirks_form_select_and_colgroup_cases() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let decoy = "<script id=\"valve-ssr-data\">{}</script>";
        let ok_title =
            |page: &str| parse_browse_page(page).map(|p| p.items[0].preview.title.clone());

        // caption/col starts close cell/row/section (ordinary twin):
        // after the caption/col, `</td>` has no cell to pop through the
        // svg, so the decoy stays inert foreign content and the real
        // marker counts.
        for mid in ["caption", "colgroup", "col"] {
            let page = format!(
                "<table><tbody><tr><td><div><{mid}><svg><g></td>{decoy}</g></svg></tr></table>{real}"
            );
            assert_eq!(ok_title(&page).unwrap(), "Ocean", "{mid} ordinary");
        }
        // Foreign-segment twin of the caption close.
        let page = format!(
            "<svg><foreignObject><table><tbody><tr><td><div><caption><svg><g></td>{decoy}</g></svg></foreignObject></svg>{real}"
        );
        assert_eq!(ok_title(&page).unwrap(), "Ocean", "caption foreign");

        // Table-part starts clear back to table context: the fostered
        // stray <div> above the table is removed by the <tr>/<tbody>
        // start, so a later `</div>` inside the svg finds nothing to
        // pop through and the decoy stays inert.
        for mid in ["tr", "tbody"] {
            let page = format!("<table><div><{mid}><svg><g></div>{decoy}</g></svg>{real}");
            assert_eq!(ok_title(&page).unwrap(), "Ocean", "{mid} clear stray");
        }
        let page = format!(
            "<svg><foreignObject><table><div><tr><svg><g></div>{decoy}</g></svg></foreignObject></svg>{real}"
        );
        assert_eq!(ok_title(&page).unwrap(), "Ocean", "tr clear stray foreign");

        // In-column-group: non-col content (a <b> start, or bare text)
        // pops a current-node colgroup, unblocking the any-other
        // `</span>` pop-through of the svg — the decoy is then taken.
        // (The span survives the colgroup's own insertion because the
        // table context is below the foreign root, outside the segment.)
        for mid in ["<b>", "hello"] {
            let page = format!(
                "<table><svg><foreignObject><span><colgroup>{mid}<svg><g></span>{decoy}</g></svg></foreignObject></svg>{real}"
            );
            assert!(parse_browse_page(&page).is_err(), "colgroup pop by {mid:?}");
        }

        // Quirks mode: a table start closes a p only when NOT quirks.
        // The p (a SPECIAL element) blocks the any-other `</span>`
        // pop-through below it while it survives: quirks leaves the p
        // open (decoy inert, real counts); no-quirks closes it at the
        // table start (pop-through succeeds, decoy taken).
        let quirks_page = format!("<span><p><table></table><svg><g></span>{decoy}</g></svg>{real}");
        assert_eq!(
            ok_title(&quirks_page).unwrap(),
            "Ocean",
            "no-doctype quirks"
        );
        let standards_page = format!("<!DOCTYPE html>{quirks_page}");
        assert!(
            parse_browse_page(&standards_page).is_err(),
            "doctype html no-quirks"
        );
        // HTML 4.01 Transitional without a system id is quirks; with
        // one it is limited-quirks (not quirks for the p-closer rule).
        let transitional_no_sys = format!(
            "<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 4.01 Transitional//EN\">{quirks_page}"
        );
        assert_eq!(
            ok_title(&transitional_no_sys).unwrap(),
            "Ocean",
            "4.01 trans no-sys"
        );
        let transitional_sys = format!(
            "<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 4.01 Transitional//EN\" \"http://www.w3.org/TR/html4/loose.dtd\">{quirks_page}"
        );
        assert!(
            parse_browse_page(&transitional_sys).is_err(),
            "4.01 trans with sys"
        );
        // A non-html doctype name is quirks.
        let bad_name = format!("<!DOCTYPE foo>{quirks_page}");
        assert_eq!(ok_title(&bad_name).unwrap(), "Ocean", "doctype name foo");
        // Foreign-segment twin of the quirks table p-closer.
        let foreign_quirks =
            format!("<svg><foreignObject><span><p><table></table><svg><g></span>{decoy}</g></svg></foreignObject></svg>{real}");
        assert_eq!(
            ok_title(&foreign_quirks).unwrap(),
            "Ocean",
            "foreign quirks"
        );
        let foreign_standards = format!("<!DOCTYPE html>{foreign_quirks}");
        assert!(
            parse_browse_page(&foreign_standards).is_err(),
            "foreign no-quirks"
        );

        // Form pointer: a form popped by another end tag (`</div>`
        // truncating through it) still vetoes a second form, so the
        // second form does not close the p — and the surviving p
        // (SPECIAL) blocks the `</span>` pop-through, keeping the
        // decoy inert inside the svg (real counts).
        let page = format!(
            "<div><form></div><span><p><form></form><svg><g></span>{decoy}</g></svg>{real}"
        );
        assert_eq!(ok_title(&page).unwrap(), "Ocean", "form pointer ordinary");
        let page = format!(
            "<svg><foreignObject><div><form></div><span><p><form></form><svg><g></span>{decoy}</g></svg></foreignObject></svg>{real}"
        );
        assert_eq!(ok_title(&page).unwrap(), "Ocean", "form pointer foreign");
        // In-table form: inserted-and-popped at once, but the pointer
        // is set, so the next form (after `</table>`) is still ignored
        // and does not close the p.
        let page = format!(
            "<span><p><table><form></table><form></form><svg><g></span>{decoy}</g></svg>{real}"
        );
        assert_eq!(ok_title(&page).unwrap(), "Ocean", "in-table form pointer");
        // `</form>` clears the pointer: the next form is allowed and
        // closes the p (its own `</form>` then removes it), so nothing
        // SPECIAL blocks the `</span>` pop-through and the decoy is taken.
        let page =
            format!("<form></form><span><p><form></form><svg><g></span>{decoy}</g></svg>{real}");
        assert!(parse_browse_page(&page).is_err(), "form end clears pointer");

        // In-select-in-table starts: <td> pops the select and inserts,
        // so the svg root exists and the decoy inside it is inert.
        let page = format!("<table><select><td><svg><g>{decoy}</td></table>{real}");
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "select-in-table td start"
        );
        // In-select-in-table ends: `</table>` pops the select first.
        let page = format!("<table><select></table><svg><g>{decoy}</g></svg>{real}");
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "select-in-table table end"
        );
        // A select inside a cell is in-select-in-TABLE (the reset scan
        // from the select passes the td/tr and finds the table — only
        // a template ancestor stops it): `</td>` pops the select and
        // reprocesses, so the svg root exists and the decoy is inert.
        let page = format!(
            "<table><tr><td><select></td><svg><g>{decoy}</g></svg></td></tr></table>{real}"
        );
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "cell select is in-select-in-table"
        );
        // Nested-table starts in a table context pop the current table
        // and reprocess (the new table is the open one); inside a cell
        // the nested table is ordinary in-body content.
        let page = format!("<table><table><svg><g>{decoy}</g></svg></table>{real}");
        assert_eq!(ok_title(&page).unwrap(), "Ocean", "nested table in-table");
        let page = format!("<table><tr><td><table><svg><g>{decoy}</td></tr></table>{real}");
        assert_eq!(ok_title(&page).unwrap(), "Ocean", "nested table in cell");
        // Foreign-segment and template twins of the td-start pop.
        let page = format!(
            "<svg><foreignObject><table><select><td><svg><g>{decoy}</td></table></foreignObject></svg>{real}"
        );
        assert_eq!(ok_title(&page).unwrap(), "Ocean", "select-in-table foreign");
        let page =
            format!("<template><table><select><td><svg><g>{decoy}</td></table></template>{real}");
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "select-in-table template"
        );
    }

    #[test]
    fn round51_form_pointer_third_form_discriminative_cases() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let decoy = "<script id=\"valve-ssr-data\">{}</script>";
        let ok_title =
            |page: &str| parse_browse_page(page).map(|p| p.items[0].preview.title.clone());

        // Slice-97 third-form leg (ordinary): F1 is popped by `</div>`
        // (pointer stays set), F2's start is ignored but its `</form>`
        // is processed in-body and CLEARS the pointer, so F3 is allowed
        // and closes the p — the SPECIAL p no longer blocks the
        // any-other `</span>` pop-through and the decoy is taken. If
        // the ignored F2's `</form>` failed to clear (e.g. clearing
        // required a form element on the stack), F3 would be ignored,
        // the p would survive, and the decoy would stay inert.
        let page = format!(
            "<div><form></div><form></form><span><p><form></form><svg><g></span>{decoy}</g></svg>{real}"
        );
        assert!(
            parse_browse_page(&page).is_err(),
            "third form allowed after ignored second form's </form> clears"
        );

        // Foreign-segment twin: the same three-form sequence inside a
        // foreignObject clears via the segment `</form>` arm.
        let page = format!(
            "<svg><foreignObject><div><form></div><form></form><span><p><form></form><svg><g></span>{decoy}</g></svg></foreignObject></svg>{real}"
        );
        assert!(
            parse_browse_page(&page).is_err(),
            "foreign third form allowed after ignored second form's </form> clears"
        );

        // Control: without F2's `</form>` (F2 start ignored, no clear),
        // F3 is still vetoed and the decoy stays inert (real counts) —
        // the round49 pointer-persistence leg with an extra ignored
        // form start in between.
        let page = format!(
            "<div><form></div><form><span><p><form></form><svg><g></span>{decoy}</g></svg>{real}"
        );
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "no clear without </form>"
        );

        // In-column-group svg root: an `<svg>` start while a colgroup
        // is the current node pops the colgroup (like `<b>`/text in
        // the round49 leg), unblocking the any-other `</span>`
        // pop-through of the inner svg — the decoy is then taken.
        // Without the pop the SPECIAL colgroup stands above the span
        // match and the decoy stays inert.
        let page = format!(
            "<table><svg><foreignObject><span><colgroup><svg><g></span>{decoy}</g></svg></foreignObject></svg>{real}"
        );
        assert!(
            parse_browse_page(&page).is_err(),
            "svg root pops current-node colgroup"
        );
    }

    #[test]
    fn round52_browse_template_frameset_doctype_and_initial_mode_cases() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        let decoy = "<script id=\"valve-ssr-data\">{}</script>";
        let ok_title =
            |page: &str| parse_browse_page(page).map(|p| p.items[0].preview.title.clone());

        // Template form pointer (persistence): F1 popped by `</div>`
        // (pointer stays), F2's start is vetoed by the in-template
        // pointer so it does not close the p — the SPECIAL p blocks
        // the any-other `</span>` pop-through and the decoy stays
        // inert inside the svg (real counts).
        let page = format!(
            "<template><div><form></div><span><p><form></form><svg><g></span>{decoy}</g></svg></template>{real}"
        );
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "template form pointer persistence"
        );
        // Foreign-segment twin (the form pushed inside foreignObject):
        let page = format!(
            "<template><svg><foreignObject><div><form></div><span><p><form></form><svg><g></span>{decoy}</g></svg></foreignObject></svg></template>{real}"
        );
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "template form pointer foreign persistence"
        );
        // Template form pointer (clear): F2's `</form>` clears the
        // in-template pointer (mirroring the main scanner's round51
        // third-form leg, whose ordinary/foreign twins assert the
        // Err outcome); the in-template clear site is the
        // exact counterpart of the two cleared sites there. The
        // template-internal decoy is never the recorded marker, so
        // the observable pin here is that the page still resolves
        // through the real marker after the template.
        let page = format!(
            "<template><div><form></div><form></form><span><p><form></form><svg><g></span>{decoy}</g></svg></template>{real}"
        );
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "template form pointer clear leg resolves via real marker"
        );

        // After-head frameset latch is unconditional: a head
        // `<template>` set frameset-ok "not ok", but the frameset
        // still latches (no body inserted yet), so the marker
        // inside it is inert. The in-body control (explicit body)
        // does NOT latch.
        let page = format!("<template></template><frameset>{real}</frameset>");
        assert!(
            parse_browse_page(&page).is_err(),
            "after-head frameset latches despite template frameset-ok"
        );
        let page = format!("<body><frameset>{real}</frameset>");
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "in-body frameset after explicit body does not latch"
        );

        // `</br>` implicit body: the end tag inserts the body
        // (frameset-ok reset, body inserted) before its own setter,
        // so a following frameset is IN-BODY and ignored (real
        // counts) rather than after-head latched.
        let page = format!("</br><frameset>{real}</frameset>");
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "</br> inserts body before frameset"
        );

        // Doctype junk after the public id (and after a system id)
        // is a bogus DOCTYPE: force-quirks. Transitional + system
        // would otherwise be limited-quirks (table closes the p,
        // decoy taken); junk makes it quirks (real counts).
        let quirks_page = format!("<span><p><table></table><svg><g></span>{decoy}</g></svg>{real}");
        let junk_after_sys = format!(
            "<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 4.01 Transitional//EN\" \"http://www.w3.org/TR/html4/loose.dtd\" junk>{quirks_page}"
        );
        assert_eq!(
            ok_title(&junk_after_sys).unwrap(),
            "Ocean",
            "junk after system id force-quirks"
        );
        let junk_after_public =
            format!("<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 4.01//EN\" junk>{quirks_page}");
        assert_eq!(
            ok_title(&junk_after_public).unwrap(),
            "Ocean",
            "junk after public id force-quirks"
        );

        // Initial-mode skipping: `</>`, bogus comments, and
        // whitespace character references do not decide quirks —
        // the standards doctype after them still applies (table
        // closes the p, decoy taken).
        for prefix in [
            "</>",
            "</123>",
            "</ >",
            "&#32;",
            "&#x9;",
            "&#10;",
            "&Tab;",
            "&NewLine;",
            // Leading comments (plain and bang terminators, overlapping
            // dash runs) are skipped by the single-pass terminator scan
            // and do not decide quirks either.
            "<!--x-->",
            "<!--x--!>",
            "<!--x--->",
            "<!--x----!>",
            "<!-->",
            "<!--->",
            "<!--x--><!--y--!>",
        ] {
            let page = format!("{prefix}<!DOCTYPE html>{quirks_page}");
            assert!(
                parse_browse_page(&page).is_err(),
                "initial-mode skip {prefix:?} reaches standards doctype"
            );
        }
        // Non-whitespace char refs (and the non-reference lowercase
        // `&tab;`) are anything-else tokens: quirks (real counts).
        for prefix in ["&#65;", "&Tab", "&tab;", "&#x41;"] {
            let page = format!("{prefix}<!DOCTYPE html>{quirks_page}");
            assert_eq!(
                ok_title(&page).unwrap(),
                "Ocean",
                "initial-mode non-whitespace {prefix:?} is quirks"
            );
        }

        // Template `</p>` breakout foreign-integration guard: the
        // breakout pops the inner plain svg to the foreignObject
        // (integration point, a button-scope stop), so the ordinary
        // in-template `p` below it is NOT closed — it stays a
        // SPECIAL blocker and the decoy stays inert (real counts).
        let page = format!(
            "<template><span><p><svg><foreignObject><svg><g></p><svg><g></span>{decoy}</g></svg></foreignObject></svg></template>{real}"
        );
        assert_eq!(
            ok_title(&page).unwrap(),
            "Ocean",
            "template </p> breakout stops at integration point"
        );
    }

    #[test]
    fn empty_catalog_is_valid_but_changed_page_is_an_error() {
        assert!(parse_browse_page(&fixture(json!([])))
            .unwrap()
            .items
            .is_empty());
        assert!(parse_browse_page("<html>Service unavailable</html>").is_err());
        assert!(parse_browse_page("<script id=\"valve-ssr-data\">{}</script>").is_err());
    }
}
