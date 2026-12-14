//! Public Steam Workshop metadata client (`ISteamRemoteStorage/GetPublishedFileDetails/v1`).
//!
//! The HTTP call is isolated in [`fetch_workshop_preview`]; response interpretation lives in
//! [`parse_published_file_details`] and is unit-tested with inline JSON.

use crate::workshop_id::parse_workshop_url_or_id;
use crate::WALLPAPER_ENGINE_APP_ID;
use anyhow::{anyhow, bail};
use serde::{Deserialize, Serialize};

pub const PUBLISHED_FILE_DETAILS_URL: &str =
    "https://api.steampowered.com/ISteamRemoteStorage/GetPublishedFileDetails/v1/";

/// Largest metadata response that is read (1 MiB).
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

/// Largest plausible Workshop file size kept from a response (1 TiB):
/// larger declared sizes are absurd (they render as exabyte-scale "GB"
/// in the UI) and drop to the 0 default instead of passing through
/// unchecked. This is deliberately SEPARATE from (and far above) the
/// guest-download archive cap: legitimate Steam items larger than
/// 2 GiB exist and their declared size must survive for display even
/// though the guest downloader would refuse the archive itself.
const MAX_PLAUSIBLE_FILE_SIZE_BYTES: u64 = 1024 * 1024 * 1024 * 1024;

/// Smallest plausible `time_updated` kept from a response (Unix secs):
/// 2001-09-09. Steam/Workshop cannot have an update time before this
/// era (Workshop launched years later), so anything older (e.g. `1`,
/// which renders as a 1970 date in the UI) is implausible and drops to
/// the 0 default, mirroring the future-skew clamp below.
const MIN_PLAUSIBLE_TIME_UPDATED_SECS: u64 = 1_000_000_000;

/// Clock-skew allowance for `time_updated`: a Steam timestamp modestly
/// ahead of the local clock is kept, anything further out is not a
/// plausible update time.
const MAX_TIME_UPDATED_SKEW_SECS: u64 = 24 * 60 * 60;

/// Largest `time_updated` value the UI can turn into a JS `Date`
/// (JS Date max is ±8.64e15 ms; in whole seconds here): anything past
/// it renders as `Invalid Date`.
const MAX_DATE_SECS: u64 = 8_640_000_000_000;

pub(crate) fn plausible_file_size(details: &serde_json::Value) -> u64 {
    u64_field(details, "file_size")
        .filter(|&size| size <= MAX_PLAUSIBLE_FILE_SIZE_BYTES)
        .unwrap_or(0)
}

pub(crate) fn plausible_time_updated(details: &serde_json::Value) -> u64 {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let max = now_secs
        .saturating_add(MAX_TIME_UPDATED_SKEW_SECS)
        .min(MAX_DATE_SECS);
    u64_field(details, "time_updated")
        .filter(|&time| time >= MIN_PLAUSIBLE_TIME_UPDATED_SECS && time <= max)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkshopPreview {
    pub workshop_id: String,
    pub title: String,
    pub description: String,
    pub preview_url: String,
    pub file_size_bytes: u64,
    pub tags: Vec<String>,
    pub time_updated: u64,
}

/// Exact decimal spelling parse: an optional sign, mantissa digits with
/// at most one `.`, and an optional exponent. `nonzero` is exact (any
/// nonzero mantissa digit, so `1e-999` is nonzero even though it
/// underflows f64 to 0); `uint` is `Some` only when the spelling is
/// mathematically a nonnegative integer fitting u64 (`431960.0`,
/// `4.3196e5`), never for near-integers f64 would round to one
/// (`431960.0000000001`, `0.9999999999999999`). This exactness only
/// exists for STRING spellings: a bare JSON number without
/// arbitrary-precision parsing has already been rounded to f64 by
/// serde_json before it reaches us (`431960.00000000001` arrives as
/// exactly `431960.0`, `1e-999` as `0.0`), so float-typed bare numbers
/// are rejected fail-closed at the gates below instead of being judged
/// by their post-rounding `to_string()` spelling.
struct ExactDecimal {
    nonzero: bool,
    uint: Option<u64>,
}

fn parse_exact_decimal(raw: &str) -> Option<ExactDecimal> {
    let t = raw.trim();
    let bytes = t.as_bytes();
    let (negative, mut i) = match bytes.first() {
        Some(b'-') => (true, 1),
        Some(b'+') => (false, 1),
        _ => (false, 0),
    };
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = &t[int_start..i];
    let mut frac_digits = "";
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = &t[frac_start..i];
    }
    if int_digits.is_empty() && frac_digits.is_empty() {
        return None;
    }
    let mut exponent: i64 = 0;
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        let exp_negative = match bytes.get(i) {
            Some(b'-') => {
                i += 1;
                true
            }
            Some(b'+') => {
                i += 1;
                false
            }
            _ => false,
        };
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            // Saturate far past any shift a u64 could absorb.
            exponent = (exponent * 10 + (bytes[i] - b'0') as i64).min(10_000_000);
            i += 1;
        }
        if exp_start == i {
            return None;
        }
        if exp_negative {
            exponent = -exponent;
        }
    }
    if i != bytes.len() {
        return None;
    }
    let digits = format!("{int_digits}{frac_digits}");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Some(ExactDecimal {
            nonzero: false,
            uint: Some(0),
        });
    }
    if negative {
        return Some(ExactDecimal {
            nonzero: true,
            uint: None,
        });
    }
    let shift = exponent - frac_digits.len() as i64;
    let uint = if shift >= 0 {
        let total = significant.len() as i64 + shift;
        if total > 20 {
            None
        } else {
            let mut s = significant.to_string();
            s.extend(std::iter::repeat_n('0', shift as usize));
            s.parse::<u64>().ok()
        }
    } else {
        let keep = significant.len() as i64 + shift;
        if keep <= 0
            || !significant[significant.len() - (-shift as usize)..]
                .bytes()
                .all(|b| b == b'0')
        {
            None
        } else {
            significant[..keep as usize].parse::<u64>().ok()
        }
    };
    Some(ExactDecimal {
        nonzero: true,
        uint,
    })
}

fn exact_u64_spelling(raw: &str) -> Option<u64> {
    parse_exact_decimal(raw).and_then(|d| d.uint)
}

fn u64_field(details: &serde_json::Value, key: &str) -> Option<u64> {
    details.get(key).and_then(|v| {
        // Integer JSON numbers (`as_u64`) and exact STRING spellings
        // only: a float-typed bare number has already lost its original
        // token to f64 rounding, so near-integers that rounded to an
        // exact integer (`431960.00000000001` → `431960.0`) would pass
        // an exact-spelling check on the rounded text. Fail closed.
        v.as_u64()
            .or_else(|| v.as_str().and_then(exact_u64_spelling))
    })
}

/// Recognized `banned` encodings: bool, any nonzero number (`1`, `1.0`, `-1`), or a
/// trimmed string (`"true"`/`"false"`/`"1"`/`"0"`/numeric). Anything else is `None`.
/// Numeric nonzero is decided by exact decimal spelling, so `1e-999`
/// (f64-underflows to 0) is banned and `0.0`/`-0e5` are not.
fn recognized_banned_flag(value: &serde_json::Value) -> Option<bool> {
    match value {
        serde_json::Value::Bool(b) => Some(*b),
        // Any float-typed bare number is malformed here: its original
        // token was rounded to f64 (`1e-999` → `0.0` would read as
        // not-banned). Fail closed as banned.
        serde_json::Value::Number(n) if n.is_f64() => Some(true),
        serde_json::Value::Number(n) => parse_exact_decimal(&n.to_string()).map(|d| d.nonzero),
        serde_json::Value::String(s) => {
            let t = s.trim().to_ascii_lowercase();
            match t.as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => parse_exact_decimal(&t).map(|d| d.nonzero),
            }
        }
        _ => None,
    }
}

fn str_field(details: &serde_json::Value, key: &str) -> Option<String> {
    details.get(key).and_then(|v| v.as_str()).map(String::from)
}

/// Interprets a full `GetPublishedFileDetails` response body for `workshop_id` and verifies the
/// item belongs to Wallpaper Engine (`consumer_app_id == 431960`).
pub fn parse_published_file_details(
    workshop_id: &str,
    resp: &serde_json::Value,
) -> anyhow::Result<WorkshopPreview> {
    let details = resp
        .pointer("/response/publishedfiledetails/0")
        .ok_or_else(|| anyhow!("Missing publishedfiledetails in Steam response"))?;

    // Steam reports `result: 1` for success and e.g. `9` (file not found) otherwise. The
    // field is always sent by the live API, so a missing/malformed value fails closed.
    let result = u64_field(details, "result")
        .ok_or_else(|| anyhow!("Steam response for #{workshop_id} has no result code"))?;
    if result != 1 {
        bail!("Workshop item #{workshop_id} was not found (Steam result code {result})");
    }
    // Banned items answer `result: 1` with `banned: 1`. Like `result` above, the flag
    // must be present in a recognizable form (bool, number incl. `1.0`/negatives, or a
    // padded `"true"`/`"1"`/`"false"`/`"0"`/numeric string): missing or unrecognized
    // fails closed instead of silently treating the item as not banned.
    let banned = details.get("banned").and_then(recognized_banned_flag);
    let Some(banned) = banned else {
        bail!("Steam response for #{workshop_id} has no recognizable banned flag");
    };
    if banned {
        bail!("Workshop item #{workshop_id} is banned on Steam");
    }

    // The response must describe the item that was asked for. A float-spelled
    // string/number id ("2841928371.0", "2.841928371e9") is canonicalized by
    // EXACT decimal parse first, so it compares equal to the requested digit
    // id below — a near-integer spelling within half an f64 ulp
    // ("2841928371.0000001") is not mathematically that integer and fails.
    let returned_id = details.get("publishedfileid").and_then(|v| {
        v.as_str()
            .map(|s| {
                let t = s.trim();
                if crate::workshop_id::normalize_workshop_id(t).is_some() {
                    t.to_string()
                } else {
                    exact_u64_spelling(t)
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| t.to_string())
                }
            })
            // Float-typed bare numbers are rejected here (`as_u64` is
            // `None` for them): the original token already rounded to
            // f64, so a near-integer id could alias the requested one.
            // Integer numbers and exact float STRING spellings above
            // still canonicalize.
            .or_else(|| v.as_u64().map(|n| n.to_string()))
    });
    // Normalize both sides (leading zeros differ between spellings of the same id).
    let returned_normalized = returned_id
        .as_deref()
        .and_then(crate::workshop_id::normalize_workshop_id);
    let requested_normalized = crate::workshop_id::normalize_workshop_id(workshop_id);
    if returned_normalized.is_none()
        || requested_normalized.is_none()
        || returned_normalized != requested_normalized
    {
        bail!("Steam returned details for a different Workshop item");
    }

    // Compare as u64 (no truncation aliasing), and require the item to be a Wallpaper Engine
    // item proper: collections answer here with creator_app_id 766 and must be rejected.
    let consumer_app_id = u64_field(details, "consumer_app_id").unwrap_or(0);
    if consumer_app_id != u64::from(WALLPAPER_ENGINE_APP_ID) {
        bail!(
            "Workshop item #{workshop_id} belongs to AppID {consumer_app_id}, not Wallpaper Engine ({WALLPAPER_ENGINE_APP_ID})"
        );
    }
    let creator_app_id = u64_field(details, "creator_app_id").unwrap_or(0);
    if creator_app_id != u64::from(WALLPAPER_ENGINE_APP_ID) {
        bail!(
            "Workshop item #{workshop_id} is not a Wallpaper Engine item (creator AppID {creator_app_id}); it may be a collection"
        );
    }

    let tags = details
        .get("tags")
        .and_then(|t| t.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("tag").and_then(|s| s.as_str()))
                // Trim padding and drop whitespace-only tag names.
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    Ok(WorkshopPreview {
        // Store the NORMALIZED id (leading zeros stripped), never the caller's raw
        // spelling — callers key/dedupe on this and must meet the canonical form.
        workshop_id: requested_normalized.expect("checked above"),
        title: str_field(details, "title")
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "Untitled Workshop Wallpaper".to_string()),
        description: str_field(details, "description").unwrap_or_default(),
        preview_url: crate::browse::trusted_image_url(
            &str_field(details, "preview_url").unwrap_or_default(),
        ),
        file_size_bytes: plausible_file_size(details),
        tags,
        time_updated: plausible_time_updated(details),
    })
}

/// Queries the unauthenticated Steam Web API and returns a verified Wallpaper Engine preview.
pub async fn fetch_workshop_preview(
    client: &reqwest::Client,
    url_or_id: &str,
) -> anyhow::Result<WorkshopPreview> {
    let workshop_id = parse_workshop_url_or_id(url_or_id)?;
    let form = [
        ("itemcount", "1"),
        ("publishedfileids[0]", workshop_id.as_str()),
    ];

    let mut response = client
        .post(PUBLISHED_FILE_DETAILS_URL)
        .timeout(std::time::Duration::from_secs(20))
        .form(&form)
        .send()
        .await?
        .error_for_status()?;
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES)
    {
        bail!("Steam returned an oversized response");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() as u64 + chunk.len() as u64 > MAX_RESPONSE_BYTES {
            bail!("Steam returned an oversized response");
        }
        body.extend_from_slice(&chunk);
    }
    let resp: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|_| anyhow!("Steam returned an unreadable response"))?;

    parse_published_file_details(&workshop_id, &resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample(consumer: u64) -> serde_json::Value {
        json!({"response": {"result": 1, "resultcount": 1, "publishedfiledetails": [{
            "publishedfileid": "2841928371",
            "result": 1,
            "banned": 0,
            "consumer_app_id": consumer,
            "creator_app_id": consumer,
            "title": "Neon City",
            "description": "A neon scene",
            "preview_url": "https://images.steamusercontent.com/x/",
            "file_size": "1048576",
            "time_updated": 1700000000u64,
            "tags": [{"tag": "Scene"}, {"tag": "Anime"}]
        }]}})
    }

    #[test]
    fn parses_wallpaper_engine_item() {
        let p = parse_published_file_details("2841928371", &sample(431960)).unwrap();
        assert_eq!(p.workshop_id, "2841928371");
        assert_eq!(p.title, "Neon City");
        assert_eq!(p.file_size_bytes, 1_048_576);
        assert_eq!(p.time_updated, 1_700_000_000);
        assert_eq!(p.tags, vec!["Scene", "Anime"]);
    }

    #[test]
    fn float_spelled_publishedfileid_matches_the_requested_item() {
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["publishedfileid"] = json!("2841928371.0");
        let p = parse_published_file_details("2841928371", &body).unwrap();
        assert_eq!(p.workshop_id, "2841928371");
    }

    #[test]
    fn rejects_mismatched_id_and_untrusted_preview_host() {
        assert!(parse_published_file_details("999", &sample(431960)).is_err());
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["preview_url"] =
            json!("https://evil.example.com/x.png");
        let p = parse_published_file_details("2841928371", &body).unwrap();
        assert_eq!(p.preview_url, "");
        let ok = parse_published_file_details("2841928371", &sample(431960)).unwrap();
        assert_eq!(ok.preview_url, "https://images.steamusercontent.com/x/");
    }

    #[test]
    fn rejects_other_apps() {
        let err = parse_published_file_details("2841928371", &sample(730))
            .unwrap_err()
            .to_string();
        assert!(err.contains("AppID 730"), "{err}");
    }

    #[test]
    fn rejects_banned_collections_and_missing_result() {
        let mut banned = sample(431960);
        banned["response"]["publishedfiledetails"][0]["banned"] = json!(1);
        assert!(parse_published_file_details("2841928371", &banned).is_err());
        let mut collection = sample(431960);
        collection["response"]["publishedfiledetails"][0]["creator_app_id"] = json!(766);
        assert!(parse_published_file_details("2841928371", &collection).is_err());
        let mut no_result = sample(431960);
        no_result["response"]["publishedfiledetails"][0]
            .as_object_mut()
            .unwrap()
            .remove("result");
        assert!(parse_published_file_details("2841928371", &no_result).is_err());
        // Banned encodings fail closed: float 1.0, "true", negatives, padded strings,
        // and a missing/unrecognized flag are all rejected; "0"/false pass.
        for bad in [
            json!(1.0),
            // Any float-typed bare number is malformed (its token already
            // rounded to f64): even 0.0 fails closed as banned.
            json!(0.0),
            json!(-1),
            json!("true"),
            json!(" 1 "),
            json!("1.0"),
            json!("yes"),
        ] {
            let mut b = sample(431960);
            b["response"]["publishedfiledetails"][0]["banned"] = bad.clone();
            assert!(
                parse_published_file_details("2841928371", &b).is_err(),
                "banned={bad} must be rejected"
            );
        }
        for good in [
            json!(0),
            json!(false),
            json!("0"),
            json!("0.0"),
            json!(" false "),
        ] {
            let mut b = sample(431960);
            b["response"]["publishedfiledetails"][0]["banned"] = good.clone();
            assert!(
                parse_published_file_details("2841928371", &b).is_ok(),
                "banned={good} must pass"
            );
        }
        let mut missing_banned = sample(431960);
        missing_banned["response"]["publishedfiledetails"][0]
            .as_object_mut()
            .unwrap()
            .remove("banned");
        assert!(parse_published_file_details("2841928371", &missing_banned).is_err());
        // A consumer_app_id that only aliases 431960 after u32 truncation is rejected.
        let mut alias = sample(431960);
        alias["response"]["publishedfiledetails"][0]["consumer_app_id"] =
            json!(u64::from(WALLPAPER_ENGINE_APP_ID) + (1u64 << 32));
        assert!(parse_published_file_details("2841928371", &alias).is_err());
        // Float-typed bare numbers fail closed at every gate: a
        // consumer_app_id spelled 431960.0, and a numeric
        // publishedfileid in float form, are both rejected (the token
        // already rounded to f64; exact spellings live in strings).
        let mut float_consumer = sample(431960);
        float_consumer["response"]["publishedfiledetails"][0]["consumer_app_id"] = json!(431960.0);
        assert!(parse_published_file_details("2841928371", &float_consumer).is_err());
        let mut float_id = sample(431960);
        float_id["response"]["publishedfiledetails"][0]["publishedfileid"] = json!(2841928371.0f64);
        assert!(parse_published_file_details("2841928371", &float_id).is_err());
    }

    #[test]
    fn rejects_missing_item_and_bad_body() {
        let not_found = json!({"response": {"publishedfiledetails": [{"result": 9}]}});
        assert!(parse_published_file_details("1234567", &not_found).is_err());
        assert!(parse_published_file_details("1234567", &json!({})).is_err());
    }

    #[test]
    fn absurd_file_size_and_time_updated_are_dropped() {
        // u64-max / far-future timestamps must not reach the UI as
        // absurd GB sizes or `Invalid Date` values.
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["file_size"] = json!(u64::MAX);
        body["response"]["publishedfiledetails"][0]["time_updated"] = json!(u64::MAX);
        let p = parse_published_file_details("2841928371", &body).unwrap();
        assert_eq!(p.file_size_bytes, 0);
        assert_eq!(p.time_updated, 0);
        // A legitimate >2 GiB item keeps its size (the cap is decoupled
        // from the 2 GiB guest-download archive cap), while an
        // implausibly PAST update time (1 = 1970 in the UI) drops to 0
        // like the future clamp.
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["file_size"] = json!(5 * 1024 * 1024 * 1024u64);
        body["response"]["publishedfiledetails"][0]["time_updated"] = json!(1u64);
        let p = parse_published_file_details("2841928371", &body).unwrap();
        assert_eq!(p.file_size_bytes, 5 * 1024 * 1024 * 1024);
        assert_eq!(p.time_updated, 0);
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["time_updated"] =
            json!(MIN_PLAUSIBLE_TIME_UPDATED_SECS - 1);
        let p = parse_published_file_details("2841928371", &body).unwrap();
        assert_eq!(p.time_updated, 0);
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["time_updated"] =
            json!(MIN_PLAUSIBLE_TIME_UPDATED_SECS);
        let p = parse_published_file_details("2841928371", &body).unwrap();
        assert_eq!(p.time_updated, MIN_PLAUSIBLE_TIME_UPDATED_SECS);
        // Just over the plausible file-size cap drops to the default;
        // a far-future (year 2100) update time drops too.
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["file_size"] =
            json!(MAX_PLAUSIBLE_FILE_SIZE_BYTES + 1);
        body["response"]["publishedfiledetails"][0]["time_updated"] = json!(4_102_444_800u64);
        let p = parse_published_file_details("2841928371", &body).unwrap();
        assert_eq!(p.file_size_bytes, 0);
        assert_eq!(p.time_updated, 0);
        // In-range values (including a timestamp slightly ahead of the
        // local clock, within the skew allowance) are kept verbatim.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["file_size"] =
            json!(MAX_PLAUSIBLE_FILE_SIZE_BYTES);
        body["response"]["publishedfiledetails"][0]["time_updated"] = json!(now + 3600);
        let p = parse_published_file_details("2841928371", &body).unwrap();
        assert_eq!(p.file_size_bytes, MAX_PLAUSIBLE_FILE_SIZE_BYTES);
        assert_eq!(p.time_updated, now + 3600);
    }

    #[test]
    fn exact_decimal_scientific_and_near_integer_spellings() {
        // Slice-97.5: STRING spellings are judged by exact decimal
        // arithmetic, never by f64 rounding — scientific spellings of
        // exact integers convert, near-integers that f64 would round
        // to an integer do not.
        for (spelling, expected) in [
            ("431960", Some(431960)),
            ("431960.0", Some(431960)),
            ("431960.000", Some(431960)),
            ("4.3196e5", Some(431960)),
            ("4.3196E5", Some(431960)),
            ("  +004.3196e+5  ", Some(431960)),
            ("2841928371.0", Some(2841928371)),
            ("2.841928371e9", Some(2841928371)),
            ("1.7e9", Some(1_700_000_000)),
            ("1048576.00", Some(1_048_576)),
            ("0", Some(0)),
            ("-0", Some(0)),
            ("-0.0e5", Some(0)),
            ("0e999", Some(0)),
            ("18446744073709551615", Some(u64::MAX)),
            ("18446744073709551615.0", Some(u64::MAX)),
            ("1.8446744073709551615e19", Some(u64::MAX)),
            (".5e1", Some(5)),
            ("50e-1", Some(5)),
            // Near-integers: mathematically not integers, however
            // close (several round to the integer under f64).
            ("431960.0000000001", None),
            ("431959.9999999999", None),
            ("0.9999999999999999", None),
            ("2841928371.0000001", None),
            ("1.5", None),
            ("5.0e-1", None),
            ("1e-999", None),
            ("-1", None),
            ("-431960.0", None),
            // Overflow / malformed spellings.
            ("1e20", None),
            ("18446744073709551616", None),
            ("1.8446744073709552e19", None),
            ("", None),
            ("e5", None),
            ("4.3.2", None),
            ("431960e", None),
            ("0x431960", None),
        ] {
            assert_eq!(
                exact_u64_spelling(spelling),
                expected,
                "exact_u64_spelling({spelling:?})"
            );
        }
        // Exact nonzero: underflow-to-zero spellings are still nonzero.
        for (spelling, expected) in [
            ("1e-999", true),
            ("0.0000001", true),
            ("-1", true),
            ("0", false),
            ("0.0", false),
            ("-0e5", false),
            ("0.000", false),
        ] {
            assert_eq!(
                parse_exact_decimal(spelling).map(|d| d.nonzero),
                Some(expected),
                "nonzero({spelling:?})"
            );
        }

        // Through the published-details gates: scientific STRING
        // spellings of the exact ids/result/size are accepted…
        let mut body = sample(431960);
        let d = &mut body["response"]["publishedfiledetails"][0];
        d["publishedfileid"] = json!("2.841928371e9");
        d["result"] = json!("1e0");
        d["consumer_app_id"] = json!("4.3196e5");
        d["creator_app_id"] = json!("431960.0");
        d["file_size"] = json!("1.048576e6");
        d["time_updated"] = json!("1.7e9");
        let p = parse_published_file_details("2841928371", &body).unwrap();
        assert_eq!(p.workshop_id, "2841928371");
        assert_eq!(p.file_size_bytes, 1_048_576);
        assert_eq!(p.time_updated, 1_700_000_000);

        // …while near-integer STRING spellings are rejected/dropped at
        // every gate instead of aliasing the exact integer.
        for field in ["consumer_app_id", "creator_app_id"] {
            let mut body = sample(431960);
            body["response"]["publishedfiledetails"][0][field] = json!("431960.0000000001");
            assert!(
                parse_published_file_details("2841928371", &body).is_err(),
                "{field} near-integer string must be rejected"
            );
        }
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["publishedfileid"] =
            json!("2841928371.0000001");
        assert!(parse_published_file_details("2841928371", &body).is_err());
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["result"] = json!("1.0000000001");
        assert!(parse_published_file_details("2841928371", &body).is_err());
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["file_size"] = json!("1048575.9999999999");
        let p = parse_published_file_details("2841928371", &body).unwrap();
        assert_eq!(
            p.file_size_bytes, 0,
            "near-integer size drops to the 0 default"
        );
        // Banned by exact spelling: "1e-999" is nonzero (banned) even
        // though f64 reads it as 0.0; "-0e5" is exactly zero (passes).
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["banned"] = json!("1e-999");
        assert!(parse_published_file_details("2841928371", &body).is_err());
        let mut body = sample(431960);
        body["response"]["publishedfiledetails"][0]["banned"] = json!("-0e5");
        assert!(parse_published_file_details("2841928371", &body).is_ok());
    }

    #[test]
    fn numeric_file_size_and_defaults() {
        let body = json!({"response": {"publishedfiledetails": [
            {"publishedfileid": 1234567u64, "result": 1, "consumer_app_id": 431960, "creator_app_id": 431960, "banned": 0, "file_size": 42}
        ]}});
        let p = parse_published_file_details("1234567", &body).unwrap();
        assert_eq!(p.file_size_bytes, 42);
        assert_eq!(p.title, "Untitled Workshop Wallpaper");
        assert!(p.tags.is_empty());
    }
}
