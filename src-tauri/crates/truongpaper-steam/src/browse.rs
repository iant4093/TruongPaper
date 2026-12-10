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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkshopBrowseItem {
    #[serde(flatten)]
    pub preview: WorkshopPreview,
    pub author: String,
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

/// Author-map key for a steamid/creator field: Steam sends these as strings in
/// some payloads and bare numbers in others; both must meet at one key.
fn author_key(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        let t = s.trim();
        // Numeric-canonicalize string keys so "0123" and "123.0" meet the bare
        // number 123 at one key (a steamid sent either way must match).
        if let Ok(n) = t.parse::<u64>() {
            return n.to_string();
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

fn parse_browse_page(html: &str) -> Result<WorkshopBrowsePage> {
    // Tolerant extraction: id attribute with either quote style /name case, start-tag end
    // found while skipping quoted attribute values, case-insensitive close tag.
    let lower = html.to_ascii_lowercase();
    // Require an actual `<script … id="valve-ssr-data">` start tag: the marker must be the
    // value of an `id` attribute (any whitespace incl. tabs/newlines around `=`, quoted or
    // unquoted) inside a `<script` tag, with whitespace before the attribute name — so a
    // `data-id="…valve-ssr-data…"` or a stray earlier "id" cannot shadow the real tag.
    let lower_bytes = lower.as_bytes();
    // Tag start = the nearest `<script` (with a name boundary after it) that opens a
    // tag still open at `at`: scanning backwards for `<script` (not merely the last
    // `<`, which may sit inside a quoted attribute value) and requiring no unquoted
    // `>` between the tag open and the marker.
    let find_script_tag_start = |at: usize| -> Option<usize> {
        let mut search_end = at;
        loop {
            let rel = lower[..search_end].rfind("<script")?;
            let boundary_ok = matches!(
                lower_bytes.get(rel + 7),
                Some(&b) if b.is_ascii_whitespace() || b == b'/' || b == b'>'
            );
            if boundary_ok {
                let mut in_single = false;
                let mut in_double = false;
                let mut closed = false;
                for &b in &lower_bytes[rel..at] {
                    match b {
                        b'\'' if !in_double => in_single = !in_single,
                        b'"' if !in_single => in_double = !in_double,
                        b'>' if !in_single && !in_double => {
                            closed = true;
                            break;
                        }
                        _ => {}
                    }
                }
                if !closed {
                    return Some(rel);
                }
            }
            if rel == 0 {
                return None;
            }
            search_end = rel;
        }
    };
    // Forward context scan to the marker: track comment / tag / quoted-attribute /
    // script-rawtext state from the document start, so a decoy marker inside an
    // HTML comment (`<!-- <script id="valve-ssr-data"> -->`), a quoted attribute
    // value (`<div title="<script id='valve-ssr-data'>">`), or another script's
    // text is rejected — the marker is only real inside an actual `<script …>`
    // start tag. (Bounded: this runs at most once per candidate occurrence.)
    let marker_context_ok = |at: usize| -> bool {
        let mut i = 0usize;
        let mut in_comment = false;
        let mut in_tag = false;
        let mut tag_closing = false;
        let mut tag_name = String::new();
        let mut in_single = false;
        let mut in_double = false;
        let mut in_rawtext = false;
        while i < at {
            let window = &lower_bytes[i..];
            if in_comment {
                if window.starts_with(b"-->") {
                    in_comment = false;
                    i += 3;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_rawtext {
                if window.len() >= 8 && &window[..8] == b"</script" {
                    in_rawtext = false;
                    in_tag = true;
                    tag_closing = true;
                    tag_name = "script".to_string();
                    i += 8;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_single {
                if lower_bytes[i] == b'\'' {
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if in_double {
                if lower_bytes[i] == b'"' {
                    in_double = false;
                }
                i += 1;
                continue;
            }
            if in_tag {
                match lower_bytes[i] {
                    b'\'' => in_single = true,
                    b'"' => in_double = true,
                    b'>' => {
                        in_tag = false;
                        if tag_name == "script" && !tag_closing {
                            in_rawtext = true;
                        }
                        tag_name.clear();
                        tag_closing = false;
                    }
                    _ => {}
                }
                i += 1;
                continue;
            }
            if window.starts_with(b"<!--") {
                in_comment = true;
                i += 4;
                continue;
            }
            if lower_bytes[i] == b'<' {
                let mut j = i + 1;
                if lower_bytes.get(j) == Some(&b'/') {
                    tag_closing = true;
                    j += 1;
                } else {
                    tag_closing = false;
                }
                let name_start = j;
                while j < at && lower_bytes[j].is_ascii_alphanumeric() {
                    j += 1;
                }
                tag_name = String::from_utf8_lossy(&lower_bytes[name_start..j]).into_owned();
                in_tag = true;
                i = j;
                continue;
            }
            i += 1;
        }
        in_tag && tag_name == "script" && !tag_closing
    };
    let is_marker_at = |at: usize| -> bool {
        if !marker_context_ok(at) {
            return false;
        }
        // End boundary: the marker must be the WHOLE id value — the MATCHING
        // closing quote (an `id="valve-ssr-data'` mismatched-quote decoy ends
        // somebody else's string, not this value), or (unquoted)
        // whitespace/`>`/`/` right after.
        // `valve-ssr-dataX` / `valve-ssr-data-extra` are different values.
        let end = at + "valve-ssr-data".len();
        let opening_quote = (at > 0)
            .then(|| lower_bytes[at - 1])
            .filter(|b| *b == b'"' || *b == b'\'');
        match (opening_quote, lower_bytes.get(end)) {
            (Some(q), Some(&b)) if b == q => {}
            (Some(_), _) => return false,
            (None, Some(&b)) if b.is_ascii_whitespace() || b == b'>' || b == b'/' => {}
            _ => return false,
        }
        let Some(tag_start) = find_script_tag_start(at) else {
            return false;
        };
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
        if i < 2 || &lower_bytes[i - 2..i] != b"id" {
            return false;
        }
        i -= 2;
        if !(i > tag_start && lower_bytes[i - 1].is_ascii_whitespace()) {
            return false;
        }
        // No SECOND `id=` attribute earlier in the same tag (outside quoted values):
        // browsers keep the FIRST id, so `<script id="decoy" id="valve-ssr-data">`
        // does not actually carry the marker id. A `data-id=` does not count (its
        // name is not preceded by whitespace).
        let mut seen_in_single = false;
        let mut seen_in_double = false;
        let mut j = tag_start;
        while j < i {
            let b = lower_bytes[j];
            match b {
                b'\'' if !seen_in_double => seen_in_single = !seen_in_single,
                b'"' if !seen_in_single => seen_in_double = !seen_in_double,
                b'i' if !seen_in_single
                    && !seen_in_double
                    && j > tag_start
                    && lower_bytes[j - 1].is_ascii_whitespace()
                    && lower_bytes[j..].starts_with(b"id") =>
                {
                    let mut k = j + 2;
                    while k < lower_bytes.len() && lower_bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if lower_bytes.get(k) == Some(&b'=') {
                        return false;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        true
    };
    let marker = lower
        .match_indices("valve-ssr-data")
        .map(|(at, _)| at)
        .find(|&at| is_marker_at(at))
        .context(
            "Steam changed its Workshop page format. Try again later or import a direct link.",
        )?;
    // Scan from the tag's `<` (not from inside the id value) so quote tracking starts even.
    let tag_start = find_script_tag_start(marker).unwrap_or(marker);
    let mut in_single = false;
    let mut in_double = false;
    let mut start = None;
    for (i, c) in html[tag_start..].char_indices() {
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '>' if !in_single && !in_double => {
                start = Some(tag_start + i + 1);
                break;
            }
            _ => {}
        }
    }
    let start = start.context("Missing Workshop data")?;
    let end = lower[start..]
        .find("</script>")
        .map(|n| start + n)
        .context("Incomplete Workshop data")?;
    let outer: Value = serde_json::from_str(&html[start..end]).context("Invalid Workshop data")?;
    let query_data = decoded(&outer["renderContext"]["queryData"])?;
    let query = query_data["queries"]
        .as_array()
        .and_then(|queries| {
            queries.iter().find(|q| {
                q["queryKey"][0] == "workshop_browse"
                    && number(&q["queryKey"][1]["appid"]) == u64::from(WALLPAPER_ENGINE_APP_ID)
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
    let mut authors = HashMap::new();
    if let Some(details) = data["creator_player_link_details"].as_array() {
        for detail in details {
            // steamid may arrive as a bare number; key it the same way as `creator`.
            let key = author_key(&detail["public_data"]["steamid"]);
            if !key.is_empty() {
                authors.insert(key, string(&detail["public_data"]["persona_name"]));
            }
        }
    }
    let mut items = Vec::new();
    for result in results {
        if number(&result["consumer_appid"]) != u64::from(WALLPAPER_ENGINE_APP_ID) {
            continue;
        }
        // Canonical Workshop id only (6–12 digits, leading zeros stripped, zero rejected),
        // whether Steam sent it as a string or a number.
        let raw_id = result["publishedfileid"]
            .as_str()
            .map(|s| s.trim().to_owned())
            .or_else(|| result["publishedfileid"].as_u64().map(|n| n.to_string()))
            .or_else(|| {
                result["publishedfileid"]
                    .as_f64()
                    .filter(|f| f.is_finite() && f.fract() == 0.0 && *f >= 0.0)
                    .map(|f| (f as u64).to_string())
            })
            .unwrap_or_default();
        // A string id in float spelling ("2841928371.0") normalizes via the
        // float-int parse before the canonical digit check below.
        let raw_id = if crate::workshop_id::normalize_workshop_id(&raw_id).is_some() {
            raw_id
        } else {
            raw_id
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite() && f.fract() == 0.0 && *f >= 0.0)
                .map(|f| (f as u64).to_string())
                .unwrap_or(raw_id)
        };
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
                title: string(&result["title"]),
                description: string(&result["short_description"]),
                preview_url: thumbnail(&result["preview_url"]),
                file_size_bytes: number(&result["file_size"]),
                tags,
                time_updated: number(&result["time_updated"]),
            },
            author: authors
                .get(&author_key(&result["creator"]))
                .cloned()
                .unwrap_or_default(),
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
        assert_eq!(page.items[0].author, "Artist");
        assert_eq!(page.items[0].preview.file_size_bytes, 184467);
        assert_eq!(page.items[0].preview.tags, vec!["Scene"]);
        assert!(page.items[1].preview.preview_url.is_empty());
        assert_eq!(page.tag_groups[0].tags.len(), 1);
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
        assert_eq!(page.items[0].author, "Artist");
    }

    #[test]
    fn decoy_markers_outside_a_real_script_tag_are_ignored() {
        let real = fixture(json!([
            {"publishedfileid":"1234567890","consumer_appid":431960,"title":"Ocean"}
        ]));
        for decoy in [
            "<!-- <script id=\"valve-ssr-data\">{}</script> -->",
            "<div title=\"<script id='valve-ssr-data'>\"></div>",
            "<script id=\"valve-ssr-data' >{}</script>",
            "<script id=\"decoy\" id=\"valve-ssr-data\">{}</script>",
            "<script>var s = \"<script id='valve-ssr-data'>\";</script>",
        ] {
            let page = parse_browse_page(&format!("{decoy}{real}")).unwrap();
            assert_eq!(page.items.len(), 1, "decoy: {decoy}");
            assert_eq!(page.items[0].preview.title, "Ocean");
        }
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
