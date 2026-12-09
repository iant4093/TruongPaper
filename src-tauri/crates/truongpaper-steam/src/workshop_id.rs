//! Steam Workshop URL / `steam://` URI / raw numeric ID parser.

use anyhow::bail;

/// Hosts accepted for `http(s)` Workshop links.
const STEAM_COMMUNITY_HOSTS: [&str; 2] = ["steamcommunity.com", "www.steamcommunity.com"];

/// Canonical numeric Workshop id: ASCII digits with leading zeros stripped, result
/// 6–12 digits and non-zero (all-zero inputs are rejected). Steam's own ids are
/// canonical, so normalizing keeps "0002841928371" and "2841928371" the same item.
pub(crate) fn normalize_workshop_id(s: &str) -> Option<String> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let stripped = s.trim_start_matches('0');
    if stripped.is_empty() || !(6..=12).contains(&stripped.len()) {
        return None;
    }
    Some(stripped.to_string())
}

/// Recursion cap for nested `steam://openurl/steam://openurl/…` wrappers.
const MAX_STEAM_URL_DEPTH: usize = 4;

/// Extracts a numeric Steam Workshop `publishedfileid` from:
/// - `https://steamcommunity.com/sharedfiles/filedetails/?id=<ID>` (also `/workshop/filedetails/`)
/// - `steam://url/CommunityFilePage/<ID>`
/// - `steam://openurl/<one of the above>`
/// - a raw numeric ID (6 to 12 digits)
pub fn parse_workshop_id(input: &str) -> Option<String> {
    parse_workshop_id_depth(input, 0)
}

fn parse_workshop_id_depth(input: &str, depth: usize) -> Option<String> {
    if depth > MAX_STEAM_URL_DEPTH {
        return None;
    }
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(normalized) = normalize_workshop_id(trimmed) {
        return Some(normalized);
    }

    // Tolerate a pasted link without a scheme (host matching is case-insensitive).
    let lowered = trimmed.to_ascii_lowercase();
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else if lowered.starts_with("steamcommunity.com/")
        || lowered.starts_with("www.steamcommunity.com/")
    {
        format!("https://{trimmed}")
    } else {
        return None;
    };

    let parsed = url::Url::parse(&candidate).ok()?;
    match parsed.scheme() {
        "http" | "https" => {
            let host = parsed.host_str()?.to_ascii_lowercase();
            if !STEAM_COMMUNITY_HOSTS.contains(&host.as_str()) {
                return None;
            }
            let path = parsed.path().to_ascii_lowercase();
            let path_ok = ["/sharedfiles/filedetails", "/workshop/filedetails"]
                .iter()
                .any(|prefix| {
                    path == *prefix
                        || path
                            .strip_prefix(prefix)
                            .is_some_and(|rest| rest.starts_with('/'))
                });
            if !path_ok {
                return None;
            }
            parsed
                .query_pairs()
                .find(|(k, _)| k == "id")
                .and_then(|(_, v)| normalize_workshop_id(&v))
        }
        "steam" => {
            let host = parsed.host_str()?.to_ascii_lowercase();
            match host.as_str() {
                "url" => {
                    let mut segs = parsed.path_segments()?;
                    if !segs.next()?.eq_ignore_ascii_case("CommunityFilePage") {
                        return None;
                    }
                    let id = segs.next()?;
                    // No extra non-empty segments after the id (one trailing slash is fine).
                    if segs.any(|seg| !seg.is_empty()) {
                        return None;
                    }
                    normalize_workshop_id(id)
                }
                "openurl" => {
                    // steam://openurl/https://steamcommunity.com/... (case-insensitive)
                    let rest = candidate.get("steam://openurl/".len()..).filter(|_| {
                        candidate.len() >= "steam://openurl/".len()
                            && candidate[.."steam://openurl/".len()]
                                .eq_ignore_ascii_case("steam://openurl/")
                    })?;
                    // Mirror the url crate's preprocessing before the nested-steam
                    // guard/recursion: remove ALL tab/LF/CR anywhere, then strip
                    // leading/trailing C0 controls and space. Without this, padding
                    // like `ste\tam://` or `\x01steam://` (which `Url::parse` above
                    // already stripped) would smuggle a nested `steam://` past the
                    // raw trimmed check.
                    let cleaned: String = rest
                        .chars()
                        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
                        .collect();
                    let rest = cleaned.trim_matches(|c: char| c <= ' ');
                    if rest.to_ascii_lowercase().starts_with("steam://") {
                        return None;
                    }
                    parse_workshop_id_depth(rest, depth + 1)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Like [`parse_workshop_id`] but returns a descriptive error.
pub fn parse_workshop_url_or_id(input: &str) -> anyhow::Result<String> {
    match parse_workshop_id(input) {
        Some(id) => Ok(id),
        None => bail!("Invalid Steam Workshop URL or ID: {}", input.trim()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_steam_workshop_urls_and_ids() {
        assert_eq!(
            parse_workshop_id("https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371"),
            Some("2841928371".to_string())
        );
        assert_eq!(
            parse_workshop_id("steam://url/CommunityFilePage/2841928371"),
            Some("2841928371".to_string())
        );
        assert_eq!(
            parse_workshop_id("2841928371"),
            Some("2841928371".to_string())
        );
    }

    #[test]
    fn parses_url_variants() {
        let id = Some("2841928371".to_string());
        assert_eq!(
            parse_workshop_id(
                "  https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371&searchtext=neon  "
            ),
            id
        );
        assert_eq!(
            parse_workshop_id("https://steamcommunity.com/workshop/filedetails/?id=2841928371"),
            id
        );
        assert_eq!(
            parse_workshop_id("steamcommunity.com/sharedfiles/filedetails/?id=2841928371"),
            id
        );
        assert_eq!(
            parse_workshop_id(
                "steam://openurl/https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371"
            ),
            id
        );
        assert_eq!(
            parse_workshop_id("steam://url/CommunityFilePage/2841928371/"),
            id
        );
    }

    #[test]
    fn rejects_invalid_input() {
        for bad in [
            "",
            "   ",
            "abc",
            "12345",
            "1234567890123",
            "28419x8371",
            "https://steamcommunity.com/sharedfiles/filedetails/?id=abc",
            "https://steamcommunity.com/sharedfiles/filedetails/",
            "https://steamcommunity.com/profiles/76561198000000000",
            "https://example.com/sharedfiles/filedetails/?id=2841928371",
            "https://steamcommunity.com.evil.com/sharedfiles/filedetails/?id=2841928371",
            "steam://url/StoreAppPage/431960",
            "steam://run/431960",
            "ftp://steamcommunity.com/sharedfiles/filedetails/?id=2841928371",
        ] {
            assert_eq!(parse_workshop_id(bad), None, "should reject {bad:?}");
            assert!(parse_workshop_url_or_id(bad).is_err());
        }
    }

    #[test]
    fn normalizes_leading_zeros_and_case_and_caps_nesting() {
        let id = Some("2841928371".to_string());
        assert_eq!(parse_workshop_id("0002841928371"), id);
        assert_eq!(
            parse_workshop_id("steam://url/communityfilepage/2841928371"),
            id
        );
        assert_eq!(parse_workshop_id("0000000000"), None);
        assert_eq!(parse_workshop_id("000000"), None);
        // Nested openurl wrappers beyond the depth cap are rejected, not recursed forever.
        let nested = format!(
            "steam://openurl/steam://openurl/steam://openurl/steam://openurl/steam://openurl/https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371"
        );
        assert_eq!(parse_workshop_id(&nested), None);
        // Whitespace-padded nested steam:// is still caught by the guard.
        assert_eq!(
            parse_workshop_id("steam://openurl/  steam://url/CommunityFilePage/2841928371"),
            None
        );
    }

    #[test]
    fn url_or_id_returns_error_message() {
        let err = parse_workshop_url_or_id("nope").unwrap_err().to_string();
        assert!(err.contains("Invalid Steam Workshop URL or ID"));
    }
}
