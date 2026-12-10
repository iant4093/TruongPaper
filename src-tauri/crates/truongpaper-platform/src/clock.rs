//! Whether the user's clock shows 24-hour time (Windows region format, macOS "24-hour time").
//!
//! Callers (the render thread) never wait for the system: the answer is cached and refreshed
//! every few minutes on a background thread (reading it on macOS starts a `defaults` process).

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const CACHE_FOR: Duration = Duration::from_secs(300);

static CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
static REFRESHING: AtomicBool = AtomicBool::new(false);

/// `true` when the system clock is set to 24-hour time. Returns the cached answer at once
/// (`false` until the first read finishes) and starts a background refresh when it is stale.
pub fn uses_24_hour_clock() -> bool {
    let cached = *CACHE.lock();
    let stale = cached.is_none_or(|(at, _)| at.elapsed() >= CACHE_FOR);
    if stale && !REFRESHING.swap(true, Ordering::AcqRel) {
        // Drop guard: even a panic inside the refresh clears the flag, so one bad read can
        // never wedge clock-format refreshes for the rest of the process.
        struct RefreshGuard;
        impl Drop for RefreshGuard {
            fn drop(&mut self) {
                REFRESHING.store(false, Ordering::Release);
            }
        }
        let spawned = std::thread::Builder::new()
            .name("clock-format".into())
            .spawn(|| {
                let _guard = RefreshGuard;
                let value = read_system_setting();
                *CACHE.lock() = Some((Instant::now(), value));
            });
        if spawned.is_err() {
            REFRESHING.store(false, Ordering::Release);
        }
    }
    cached.is_some_and(|(_, value)| value)
}

/// A Windows short-time pattern uses 24-hour time when its hours are `H` / `HH`
/// (0-23) or `k` (1-24) outside single-quoted literal text (`''` inside a
/// literal is an escaped quote, not its end).
pub fn pattern_is_24_hour(pattern: &str) -> bool {
    let mut chars = pattern.chars().peekable();
    let mut in_literal = false;
    while let Some(c) = chars.next() {
        if c == '\'' {
            if in_literal && chars.peek() == Some(&'\'') {
                chars.next();
            } else {
                in_literal = !in_literal;
            }
        } else if !in_literal && (c == 'H' || c == 'k') {
            return true;
        }
    }
    false
}

/// Regions whose default clock is 12-hour (CLDR preferred hour cycle `h`; used on macOS
/// when the user has not forced either). Covers the full CLDR `h` territory list (e.g.
/// `AE`, `HK`, `KW`, `QA`, and the Latin-America generic region `419`), except where a
/// language+region locale overrides it (see [`locale_defaults_to_12_hour`]: `fr_CA` is
/// 24-hour even though `CA` defaults to 12-hour). CLDR 49 moved `AR`, `CL`, `PY`, `UY`
/// and `ZM` to preferred `H` (24-hour), so they are no longer listed here.
pub fn region_defaults_to_12_hour(region: &str) -> bool {
    matches!(
        region.to_ascii_uppercase().as_str(),
        // CLDR supplementalData <hours preferred="h"> region codes.
        "419"
            | "AE"
            | "AG"
            | "AL"
            | "AS"
            | "AU"
            | "BB"
            | "BD"
            | "BH"
            | "BM"
            | "BN"
            | "BO"
            | "BS"
            | "BT"
            | "CA"
            | "CO"
            | "CR"
            | "CU"
            | "CY"
            | "DJ"
            | "DM"
            | "DO"
            | "DZ"
            | "EC"
            | "EG"
            | "EH"
            | "ER"
            | "ET"
            | "FJ"
            | "FM"
            | "GD"
            | "GH"
            | "GM"
            | "GR"
            | "GT"
            | "GU"
            | "GY"
            | "HK"
            | "HN"
            | "IN"
            | "IQ"
            | "JM"
            | "JO"
            | "KH"
            | "KI"
            | "KN"
            | "KP"
            | "KR"
            | "KW"
            | "KY"
            | "LB"
            | "LC"
            | "LR"
            | "LS"
            | "LY"
            | "MH"
            | "MO"
            | "MP"
            | "MR"
            | "MW"
            | "MX"
            | "MY"
            | "NA"
            | "NI"
            | "NZ"
            | "OM"
            | "PA"
            | "PE"
            | "PG"
            | "PH"
            | "PK"
            | "PR"
            | "PS"
            | "PW"
            | "QA"
            | "SA"
            | "SB"
            | "SD"
            | "SG"
            | "SL"
            | "SO"
            | "SS"
            | "SV"
            | "SY"
            | "SZ"
            | "TC"
            | "TD"
            | "TN"
            | "TO"
            | "TT"
            | "TW"
            | "UM"
            | "US"
            | "VC"
            | "VE"
            | "VG"
            | "VI"
            | "VU"
            | "WS"
            | "YE"
    )
}

/// First value subtag of a BCP47 Unicode locale extension key in a
/// hyphenated locale (`-u-hc-h23`, `-u-rg-gbzzzz`): keys are 2-char subtags
/// after the `u` singleton, a key's values are the following 3-8 char
/// subtags up to the next key (or another singleton ending `-u-`), and
/// attributes before the first key are skipped. Only the part before any
/// `@` variant is scanned (the `@key=value` forms are parsed separately).
/// The `x` private-use singleton ends all registered extensions: a `u`
/// after it (`en-x-u-hc-h23`) is private-use text, not the Unicode
/// extension, and must never match.
fn unicode_extension_value(locale: &str, key: &str) -> Option<String> {
    let base = locale.split('@').next().unwrap_or_default();
    let subtags: Vec<&str> = base.split('-').collect();
    let mut u_at = None;
    for (idx, s) in subtags.iter().enumerate() {
        if s.len() == 1 && s.eq_ignore_ascii_case("x") {
            break; // private-use sequence: no Unicode extension beyond this
        }
        if s.len() == 1 && s.eq_ignore_ascii_case("u") {
            u_at = Some(idx);
            break;
        }
    }
    let u_at = u_at?;
    let mut i = u_at + 1;
    while i < subtags.len() {
        let token = subtags[i];
        if token.len() == 1 {
            break; // another extension singleton ends `-u-`
        }
        if token.len() != 2 {
            i += 1; // attribute before the first key
            continue;
        }
        let is_key = token.eq_ignore_ascii_case(key);
        i += 1;
        let mut first: Option<String> = None;
        while i < subtags.len() {
            let value = subtags[i];
            if value.len() == 1 || value.len() == 2 {
                break; // next key / singleton
            }
            if first.is_none() {
                first = Some(value.to_string());
            }
            i += 1;
        }
        if is_key {
            return first;
        }
    }
    None
}

/// Region prefix of an `rg` override value: its first 3 chars when they are
/// digits (`419ZZ`/`419zzzz`), else its first 2 chars when alphabetic
/// (`GBZZ`/`gbzzzz`); the remainder (`ZZ`/`zzzz`) is discarded.
fn region_prefix(value: &str) -> Option<String> {
    let value = value.trim();
    if value.len() >= 3 && value.as_bytes()[..3].iter().all(|b| b.is_ascii_digit()) {
        Some(value[..3].to_ascii_uppercase())
    } else if value.len() >= 2
        && value.as_bytes()[..2]
            .iter()
            .all(|b| b.is_ascii_alphabetic())
    {
        Some(value[..2].to_ascii_uppercase())
    } else {
        None
    }
}

/// Extracts the region override from a locale string: the `@rg=` keyword of
/// an `AppleLocale` (`en_US@rg=GBZZ`, `en@calendar=gregorian;rg=USZZ`) or
/// the BCP47 `-u-rg-` extension of a hyphenated locale
/// (`en-US-u-rg-gbzzzz`). Only the region prefix of the value is used.
fn region_override(locale: &str) -> Option<String> {
    if let Some(variant) = locale.split_once('@').map(|(_, variant)| variant) {
        for part in variant.split(';') {
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            if !key.trim().eq_ignore_ascii_case("rg") {
                continue;
            }
            if let Some(region) = region_prefix(value) {
                return Some(region);
            }
        }
    }
    unicode_extension_value(locale, "rg").and_then(|value| region_prefix(&value))
}

/// Whether an hour-cycle value names the 12-hour family (`h11`/`h12`, or the
/// `c12` clock-12 skeleton family) or the 24-hour family (`h23`/`h24`, or
/// `c24`). `None` for unrecognised values.
fn hour_cycle_family(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "h23" | "h24" | "c24" => Some(false),
        "h11" | "h12" | "c12" => Some(true),
        _ => None,
    }
}

/// Extracts an hour-cycle keyword from a locale string: `@hc=` / `@hours=`
/// (`en_US@hc=h23`, `de_DE@hours=h12`) or the BCP47 `-u-hc-` extension
/// (`en-US-u-hc-h23`): `h23`/`h24` (and `c24`) are 24-hour, `h11`/`h12`
/// (and `c12`) are 12-hour. This explicit keyword overrides any
/// region-derived default.
fn hour_cycle_override(locale: &str) -> Option<bool> {
    if let Some(variant) = locale.split_once('@').map(|(_, variant)| variant) {
        for part in variant.split(';') {
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            let key = key.trim();
            if !key.eq_ignore_ascii_case("hc") && !key.eq_ignore_ascii_case("hours") {
                continue;
            }
            if let Some(is_12) = hour_cycle_family(value) {
                return Some(is_12);
            }
        }
    }
    unicode_extension_value(locale, "hc").and_then(|value| hour_cycle_family(&value))
}

/// Likely region for a regionless locale language (CLDR likely-subtag
/// maximization, common languages only): `fr` -> `FR` (24-hour), `de` ->
/// `DE`, `es` -> `ES`, `zh_Hans` -> `CN` (24-hour), `zh_Hant` -> `TW`.
/// The caller keeps the `US` fallback only for `en` and for languages not
/// listed here, instead of defaulting every regionless locale to the US
/// 12-hour clock. `script` is the locale's 4-letter script subtag when
/// present (`Hans`/`Hant`, `Latn`, ...).
fn likely_region(language: &str, script: Option<&str>) -> Option<&'static str> {
    match language {
        // `en-Shaw` maximizes to GB (CLDR 49 likelySubtags: `en-Shaw-GB`);
        // other regionless English keeps the US fallback.
        "en" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Shaw")) {
                "GB"
            } else {
                "US"
            },
        ),
        "fr" => Some("FR"),
        "de" => Some("DE"),
        "es" => Some("ES"),
        // Catalan maximizes to Spain (24-hour), not a 12-hour Latin-American region.
        "ca" => Some("ES"),
        // Croatian maximizes to Croatia (24-hour).
        "hr" => Some("HR"),
        "it" => Some("IT"),
        "pt" => Some("PT"),
        "nl" => Some("NL"),
        "da" => Some("DK"),
        "sv" => Some("SE"),
        "no" | "nb" | "nn" => Some("NO"),
        "fi" => Some("FI"),
        "pl" => Some("PL"),
        "cs" => Some("CZ"),
        "sk" => Some("SK"),
        "hu" => Some("HU"),
        "ro" => Some("RO"),
        "bg" => Some("BG"),
        "uk" => Some("UA"),
        "el" => Some("GR"),
        "tr" => Some("TR"),
        "ru" => Some("RU"),
        "ja" => Some("JP"),
        "ko" => Some("KR"),
        "zh" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Hant")
                || s.eq_ignore_ascii_case("Bopo")
                || s.eq_ignore_ascii_case("Hanb"))
            {
                // `zh-Hant`, `zh-Bopo` and `zh-Hanb` maximize to TW (CLDR 49).
                "TW"
            } else {
                // `zh_Hans` (and bare `zh`) maximizes to mainland China.
                "CN"
            },
        ),
        // Chinese varieties maximizing to mainland China (CLDR 49
        // likelySubtags: `wuu-Hans-CN`, `gan-Hans-CN`, `hsn-Hans-CN`,
        // `cdo-Hans-CN`, `lzh-Hant-CN`).
        "wuu" | "gan" | "hsn" | "lzh" | "cdo" => Some("CN"),
        // Hakka/Min Nan are script-guarded (CLDR 49): Hant script
        // maximizes to TW (12-hour); Hans (and any other/no script) to CN.
        "hak" | "nan" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Hant")) {
                "TW"
            } else {
                "CN"
            },
        ),
        // Cantonese maximizes to HK (12-hour), except Hans script, which
        // maximizes to CN (`yue-Hant-HK` / `yue-Hans-CN` in CLDR 49).
        "yue" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Hans")) {
                "CN"
            } else {
                "HK"
            },
        ),
        "ar" => Some("EG"),
        "he" => Some("IL"),
        "fa" => Some("IR"),
        "hi" => Some("IN"),
        "ur" => Some("PK"),
        "th" => Some("TH"),
        "vi" => Some("VN"),
        "id" => Some("ID"),
        "ms" => Some("MY"),
        "fil" | "tl" => Some("PH"),
        "af" => Some("ZA"),
        "sr" => Some("RS"),
        "is" => Some("IS"),
        "et" => Some("EE"),
        "lv" => Some("LV"),
        "lt" => Some("LT"),
        "sl" => Some("SI"),
        "mk" => Some("MK"),
        "bs" => Some("BA"),
        "ga" => Some("IE"),
        // Basque/Galician maximize to Spain; Welsh to GB (all 24-hour).
        "eu" | "gl" => Some("ES"),
        "cy" => Some("GB"),
        // European/Caucasus languages (CLDR likely regions, all 24-hour).
        "ab" | "ka" | "os" => Some("GE"),
        "an" | "ast" => Some("ES"),
        "av" | "ba" | "ce" | "cv" | "kv" | "tt" => Some("RU"),
        "az" => Some("AZ"),
        "be" => Some("BY"),
        "br" | "co" | "oc" => Some("FR"),
        "fo" => Some("FO"),
        "fur" | "sc" | "scn" | "vec" => Some("IT"),
        "fy" | "li" => Some("NL"),
        "gd" | "kw" => Some("GB"),
        "gv" => Some("IM"),
        "hy" => Some("AM"),
        "lb" => Some("LU"),
        "mt" => Some("MT"),
        "rm" => Some("CH"),
        "se" => Some("NO"),
        "wa" => Some("BE"),
        "yi" => Some("UA"),
        // Central Asian languages (all 24-hour).
        "kk" => Some("KZ"),
        "ky" => Some("KG"),
        "mn" => Some("MN"),
        // Tajik maximizes to TJ, except Arabic script, which maximizes to
        // PK (`tg-Arab-PK` in CLDR 49; PK prefers `h`, TJ prefers `H`).
        "tg" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Arab")) {
                "PK"
            } else {
                "TJ"
            },
        ),
        "tk" => Some("TM"),
        "uz" => Some("UZ"),
        // Tibetan/Divehi/Yi/Javanese/Lao/Burmese/Nepali/Pashto/Sinhala/
        // Sundanese/Uyghur/Zhuang (all 24-hour; note Burmese `my` -> MM,
        // not Malay `ms` -> MY, which is 12-hour).
        "bo" | "ii" | "ug" | "za" => Some("CN"),
        "dv" => Some("MV"),
        "jv" | "su" => Some("ID"),
        "lo" => Some("LA"),
        "my" => Some("MM"),
        "ne" => Some("NP"),
        "ps" => Some("AF"),
        "si" => Some("LK"),
        // Kurdish maximizes to Latn/TR (24-hour), except Arabic script,
        // which maximizes to Arab/IQ (12-hour).
        "ku" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Arab")) {
                "IQ"
            } else {
                "TR"
            },
        ),
        // African languages (CLDR likely regions, all 24-hour).
        "bm" => Some("ML"),
        "ff" | "wo" => Some("SN"),
        "ha" | "ig" | "kr" | "yo" => Some("NG"),
        "kg" | "ln" | "lu" => Some("CD"),
        "ki" => Some("KE"),
        "lg" => Some("UG"),
        "mg" => Some("MG"),
        "nd" | "sn" => Some("ZW"),
        "nr" | "ss" | "st" | "tn" | "ts" | "ve" | "xh" | "zu" => Some("ZA"),
        "rn" => Some("BI"),
        "rw" => Some("RW"),
        "sw" => Some("TZ"),
        // Haitian Creole, Greenlandic, Nauru, Tahitian (all 24-hour).
        "ht" => Some("HT"),
        "kl" => Some("GL"),
        "na" => Some("NR"),
        "ty" => Some("PF"),
        // CLDR 49 likely subtags (all maximize to 24-hour regions except
        // script-guarded `pi-Deva-IN` below): `ae-Avst-IR`, `cu-Cyrl-RU`,
        // `eo-Latn-001`, `gn-Latn-PY`, `ia-Latn-001`, `ie-Latn-EE`,
        // `io-Latn-001`, `la-Latn-VA`, `pi-Latn-GB`, `sg-Latn-CF`,
        // `vo-Latn-001`.
        "ae" => Some("IR"),
        "cu" => Some("RU"),
        "eo" => Some("001"),
        "gn" => Some("PY"),
        "ia" => Some("001"),
        "ie" => Some("EE"),
        "io" => Some("001"),
        "la" => Some("VA"),
        // Pali: Devanagari script maximizes to IN (12-hour); Latn (and
        // bare/other) maximizes to GB (24-hour).
        "pi" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Deva")) {
                "IN"
            } else {
                "GB"
            },
        ),
        "sg" => Some("CF"),
        "vo" => Some("001"),
        _ => None,
    }
}

/// Whether a macOS locale (`en_US`, `zh_Hans_US`, `en_US@rg=GBZZ`, ...) defaults to
/// 12-hour time. An `@rg=` region override wins over the locale's region subtag, a
/// regionless locale takes its language's likely region (see
/// [`likely_region`]: bare `fr` is `fr_FR`, 24-hour — not the US fallback),
/// and language+region entries win over the bare region (CLDR: `fr_CA`
/// prefers `H` although `CA` prefers `h`, and `en_001` prefers `h`
/// although `001` prefers `H`).
pub fn locale_defaults_to_12_hour(locale: &str) -> bool {
    // An explicit `@hc=`/`@hours=` keyword or `-u-hc-` extension wins over region.
    if let Some(is_12) = hour_cycle_override(locale) {
        return is_12;
    }
    // Language+region preferred-hour-cycle overrides that contradict the bare region.
    fn locale_override(language: &str, region: &str) -> Option<bool> {
        match (language, region) {
            ("fr", "CA") => Some(false),
            // Kurdish (Syria) prefers `H` although bare `SY` prefers `h`.
            ("ku", "SY") => Some(false),
            ("en", "001") => Some(true),
            // `ar_001` (Arabic, world) prefers `h` although `001` prefers `H`.
            ("ar", "001") => Some(true),
            _ => None,
        }
    }
    let base = locale.split('@').next().unwrap_or_default();
    let subtags: Vec<&str> = base.split(['_', '-']).collect();
    let language = subtags
        .first()
        .copied()
        .unwrap_or_default()
        .to_ascii_lowercase();
    // Legacy ISO language codes canonicalize before any lookup (`in` is
    // Indonesian `id`, not a region; `iw`/`ji`/`jw`/`mo` likewise, as are
    // the Serbo-Croatian aliases `scc`->`sr`, `scr`->`hr` and
    // `sh`->`sr_Latn` — the last keeps language `sr` with an implied
    // `Latn` script, applied below when no script subtag is present).
    let sh_implies_latn = language == "sh";
    let language = match language.as_str() {
        "in" => "id".to_string(),
        "iw" => "he".to_string(),
        "ji" => "yi".to_string(),
        "jw" => "jv".to_string(),
        "mo" => "ro".to_string(),
        "scc" => "sr".to_string(),
        "scr" => "hr".to_string(),
        "sh" => "sr".to_string(),
        _ => language,
    };
    // Only pre-extension subtags name script/region: after the first
    // singleton (e.g. `-u-` in `en-US-u-hc-h23`) tokens are extension
    // keys/values, so `hc`/`rg` must not be misread as a region subtag.
    let extension_at = subtags
        .iter()
        .position(|s| s.len() == 1)
        .unwrap_or(subtags.len());
    let rest = subtags.get(1..extension_at.max(1)).unwrap_or_default();
    let region_from_subtag = rest.iter().copied().find(|sub| {
        (sub.len() == 2 && sub.bytes().all(|b| b.is_ascii_alphabetic()))
            || (sub.len() == 3 && sub.bytes().all(|b| b.is_ascii_digit()))
    });
    let script_from_subtag = rest
        .iter()
        .copied()
        .find(|sub| sub.len() == 4 && sub.bytes().all(|b| b.is_ascii_alphabetic()))
        .or(if sh_implies_latn { Some("Latn") } else { None });
    let region = region_override(locale)
        .or_else(|| region_from_subtag.map(|r| r.to_ascii_uppercase()))
        .or_else(|| likely_region(&language, script_from_subtag).map(str::to_string))
        // US fallback only for `en` (mapped above) and unknown languages.
        .unwrap_or_else(|| "US".to_string());
    if let Some(is_12) = locale_override(&language, &region) {
        return is_12;
    }
    region_defaults_to_12_hour(&region)
}

#[cfg(target_os = "windows")]
fn read_system_setting() -> bool {
    use windows::core::w;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

    let mut buf = [0u16; 80];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: `buf` and `len` outlive the call; `len` is the buffer size in bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Control Panel\International"),
            w!("sShortTime"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        )
    };
    if status != ERROR_SUCCESS {
        return false;
    }
    let chars = (len as usize / 2).min(buf.len());
    let pattern = String::from_utf16_lossy(&buf[..chars]);
    pattern_is_24_hour(pattern.trim_end_matches('\0'))
}

#[cfg(target_os = "macos")]
fn read_system_setting() -> bool {
    // Bounded `defaults` invocations: a hung child must not wedge the refresh thread (or
    // the REFRESHING flag) forever.
    fn read(key: &str) -> Option<String> {
        let mut child = std::process::Command::new("/usr/bin/defaults")
            .args(["read", "-g", key])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
        let out = child.wait_with_output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
    if read("AppleICUForce24HourTime").as_deref() == Some("1") {
        return true;
    }
    if read("AppleICUForce12HourTime").as_deref() == Some("1") {
        return false;
    }
    let locale = read("AppleLocale").unwrap_or_default();
    // `@rg=` region override wins over the region subtag; language+region entries
    // (e.g. `fr_CA` -> `H`) win over the bare region. See
    // [`locale_defaults_to_12_hour`]: `zh_Hans_US` -> US, `pa_Guru_IN` -> IN,
    // `en_US@rg=GBZZ` -> GB, `fr_CA` -> 24-hour.
    !locale_defaults_to_12_hour(&locale)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn read_system_setting() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_windows_patterns() {
        assert!(pattern_is_24_hour("HH:mm"));
        assert!(pattern_is_24_hour("H:mm"));
        // `k` is the 1-24 hour symbol (24-hour family), like `H`.
        assert!(pattern_is_24_hour("k:mm"));
        assert!(pattern_is_24_hour("kk:mm"));
        assert!(!pattern_is_24_hour("h:mm 'k'"));
        assert!(!pattern_is_24_hour("h:mm tt"));
        // Quoted literals are not hour specifiers (and '' inside a literal is an escape).
        assert!(!pattern_is_24_hour("h:mm 'H'"));
        assert!(!pattern_is_24_hour("h:mm 'o''H clock'"));
        assert!(pattern_is_24_hour("h:mm 'H' HH"));
    }

    #[test]
    fn knows_12_hour_regions() {
        assert!(region_defaults_to_12_hour("US"));
        assert!(!region_defaults_to_12_hour("DE"));
        assert!(!region_defaults_to_12_hour("gb"));
        // CLDR `h` regions that were missing from the old short table.
        for r in ["AE", "HK", "419", "KW", "QA", "SA", "EG", "KR", "MX", "PH"] {
            assert!(region_defaults_to_12_hour(r), "{r}");
        }
        // CLDR 49 moved these to preferred `H` (24-hour).
        for r in ["AR", "CL", "PY", "UY", "ZM"] {
            assert!(!region_defaults_to_12_hour(r), "{r}");
        }
    }

    #[test]
    fn locale_lookup_honours_rg_override_and_language_region() {
        // `@rg=` region override beats the locale's own region (previously discarded
        // by split('@')).
        assert!(!locale_defaults_to_12_hour("en_US@rg=GBZZ"));
        assert!(locale_defaults_to_12_hour("en_GB@rg=USZZ"));
        assert!(!locale_defaults_to_12_hour("en@calendar=gregorian;rg=DEZZ"));
        assert!(locale_defaults_to_12_hour("es@rg=419ZZ"));
        assert_eq!(region_override("en_US@rg=GBZZ").as_deref(), Some("GB"));
        assert_eq!(region_override("en_US").as_deref(), None);
        // Language+region preferred cycle wins over the bare region: fr_CA is `H`.
        assert!(!locale_defaults_to_12_hour("fr_CA"));
        assert!(locale_defaults_to_12_hour("en_CA"));
        // Kurdish/Syria overrides bare SY (12-hour) to 24-hour.
        assert!(!locale_defaults_to_12_hour("ku_SY"));
        assert!(locale_defaults_to_12_hour("en_SY"));
        assert!(!locale_defaults_to_12_hour("fr_FR"));
        // `ar_001` prefers `h` although bare `001` prefers `H`.
        assert!(locale_defaults_to_12_hour("ar_001"));
        assert!(!region_defaults_to_12_hour("001"));
        // `@hc=`/`@hours=` hour-cycle keywords override the region.
        assert!(!locale_defaults_to_12_hour("en_US@hc=h23"));
        assert!(!locale_defaults_to_12_hour("en_US@hc=h24"));
        assert!(locale_defaults_to_12_hour("en_US@hc=h12"));
        assert!(locale_defaults_to_12_hour("en_US@hc=h11"));
        assert!(!locale_defaults_to_12_hour("en_US@hours=h24"));
        assert!(locale_defaults_to_12_hour("de_DE@hours=h12"));
        assert!(!locale_defaults_to_12_hour("en@calendar=gregorian;hc=h23"));
        assert!(locale_defaults_to_12_hour("fr_FR@hc=h12"));
        // `c12`/`c24` name the 12-/24-hour skeleton families.
        assert!(locale_defaults_to_12_hour("en_US@hc=c12"));
        assert!(!locale_defaults_to_12_hour("en_US@hc=c24"));
        // A `u` after the private-use `x` singleton is not the Unicode
        // extension: it must not override the region default.
        assert_eq!(unicode_extension_value("en-US-x-u-hc-h23", "hc"), None);
        assert_eq!(unicode_extension_value("en-x-u-rg-uszzzz", "rg"), None);
        assert!(locale_defaults_to_12_hour("en-US-x-u-hc-h23"));
        assert!(!locale_defaults_to_12_hour("en-GB-x-u-hc-h12"));
        // BCP47 `-u-hc-`/`-u-rg-` extensions in hyphenated locales.
        assert!(!locale_defaults_to_12_hour("en-US-u-hc-h23"));
        assert!(locale_defaults_to_12_hour("en-US-u-hc-h12"));
        assert!(locale_defaults_to_12_hour("de-DE-u-hc-c12"));
        assert!(!locale_defaults_to_12_hour("en-US-u-hc-c24"));
        assert_eq!(hour_cycle_override("en-US-u-hc-h23"), Some(false));
        assert_eq!(region_override("en-US-u-rg-gbzzzz").as_deref(), Some("GB"));
        // `-u-rg-` wins over the region subtag, and extension keys (`rg`)
        // are not misread as a region when no region subtag is present.
        assert!(locale_defaults_to_12_hour("en-GB-u-rg-uszzzz"));
        assert!(locale_defaults_to_12_hour("en-u-rg-uszzzz"));
        assert!(!locale_defaults_to_12_hour("en-u-rg-gbzzzz"));
        assert!(!locale_defaults_to_12_hour("en-US-u-ca-gregory-rg-gbzzzz"));
        // Script subtags are skipped when looking for the region.
        assert!(locale_defaults_to_12_hour("zh_Hans_US"));
        assert!(!locale_defaults_to_12_hour("de_DE"));
    }

    #[test]
    fn regionless_locales_use_the_likely_region_not_us() {
        // Bare language tags maximize to their likely region (CLDR), whose
        // clock may be 24-hour — the US 12-hour fallback is only for
        // `en`/unknown languages.
        assert!(!locale_defaults_to_12_hour("fr")); // fr_FR
        assert!(!locale_defaults_to_12_hour("de")); // de_DE
        assert!(!locale_defaults_to_12_hour("es")); // es_ES
        assert!(!locale_defaults_to_12_hour("ca")); // ca_ES (24-hour)
        assert!(!locale_defaults_to_12_hour("hr")); // hr_HR (24-hour)
        assert!(!locale_defaults_to_12_hour("zh_Hans")); // zh_Hans_CN
        assert!(!locale_defaults_to_12_hour("zh")); // zhHans -> CN
        assert!(locale_defaults_to_12_hour("zh_Hant")); // zh_Hant -> TW (`h`)
        assert!(!locale_defaults_to_12_hour("it")); // it_IT
        assert!(!locale_defaults_to_12_hour("ja")); // ja_JP
        assert!(locale_defaults_to_12_hour("ko")); // ko_KR (`h`)
        assert!(locale_defaults_to_12_hour("hi")); // hi_IN (`h`)
                                                   // Round-8 likely regions (af_ZA, sr_RS, is_IS, et_EE, lv_LV, lt_LT,
                                                   // sl_SI, mk_MK, bs_BA, ga_IE): none is a bare `h` region above.
        for lang in ["af", "sr", "is", "et", "lv", "lt", "sl", "mk", "bs", "ga"] {
            assert!(!locale_defaults_to_12_hour(lang), "{lang}");
        }
        assert!(!locale_defaults_to_12_hour("eu")); // eu_ES (24-hour)
        assert!(!locale_defaults_to_12_hour("gl")); // gl_ES (24-hour)
        assert!(!locale_defaults_to_12_hour("cy")); // cy_GB (24-hour)
                                                    // Round-12 likely regions: European/Caucasus, Central Asian,
                                                    // bo/dv/ii/jv/lo/my/ne/ps/si/su/ug/za, African, and ht/kl/na/ty
                                                    // all maximize to 24-hour regions.
        for lang in [
            "ab", "an", "ast", "av", "az", "ba", "be", "br", "ce", "co", "cv", "fo", "fur", "fy",
            "gd", "gv", "hy", "ka", "kv", "kw", "lb", "li", "mt", "oc", "os", "rm", "sc", "scn",
            "se", "tt", "vec", "wa", "yi", "kk", "ky", "mn", "tg", "tk", "uz", "bo", "dv", "ii",
            "jv", "lo", "my", "ne", "ps", "si", "su", "ug", "za", "bm", "ff", "ha", "ig", "kg",
            "ki", "kr", "lg", "ln", "lu", "mg", "nd", "nr", "rn", "rw", "sn", "ss", "st", "sw",
            "tn", "ts", "ve", "wo", "xh", "yo", "zu", "ht", "kl", "na", "ty",
        ] {
            assert!(!locale_defaults_to_12_hour(lang), "{lang}");
        }
        // Kurdish: Latn (and bare) maximize to TR (24-hour); Arab script
        // maximizes to IQ (12-hour), guarded by the script subtag.
        assert!(!locale_defaults_to_12_hour("ku"));
        assert!(!locale_defaults_to_12_hour("ku_Latn"));
        assert!(locale_defaults_to_12_hour("ku_Arab"));
        // An explicit region still beats the script-based likely region.
        assert!(!locale_defaults_to_12_hour("ku_Arab_TR"));
        // Round-13 (CLDR 49 likelySubtags): ae-IR, cu-RU, eo-001, gn-PY,
        // ia-001, ie-EE, io-001, la-VA, pi-GB, sg-CF, vo-001 and the Chinese
        // varieties -> CN all maximize to 24-hour regions.
        for lang in [
            "ae", "cu", "eo", "gn", "ia", "ie", "io", "la", "pi", "sg", "vo", "wuu", "gan", "hsn",
            "hak", "nan", "lzh", "cdo",
        ] {
            assert!(!locale_defaults_to_12_hour(lang), "{lang}");
        }
        // Cantonese: Hans script -> CN (24-hour); bare/Hant -> HK (`h`).
        assert!(!locale_defaults_to_12_hour("yue_Hans"));
        assert!(locale_defaults_to_12_hour("yue"));
        assert!(locale_defaults_to_12_hour("yue_Hant"));
        // Tajik: Arab script -> PK (`h`); Cyrl/bare -> TJ (24-hour).
        assert!(locale_defaults_to_12_hour("tg_Arab"));
        assert!(!locale_defaults_to_12_hour("tg_Cyrl"));
        // zh Bopo/Hanb scripts maximize to TW (`h`), like Hant.
        assert!(locale_defaults_to_12_hour("zh_Bopo"));
        assert!(locale_defaults_to_12_hour("zh_Hanb"));
        // Shavian English maximizes to GB (24-hour); Latn/bare -> US (`h`).
        assert!(!locale_defaults_to_12_hour("en_Shaw"));
        assert!(locale_defaults_to_12_hour("en_Latn"));
        // Legacy language aliases canonicalize (in->id, iw->he, ji->yi,
        // jw->jv, mo->ro) before the likely-region lookup.
        for lang in ["in", "iw", "ji", "jw", "mo"] {
            assert!(!locale_defaults_to_12_hour(lang), "{lang}");
        }
        // Serbo-Croatian aliases canonicalize (scc->sr_RS, scr->hr_HR,
        // sh->sr_Latn_RS): all 24-hour, not the unknown-language US fallback.
        for lang in ["scc", "scr", "sh", "sh_Latn"] {
            assert!(!locale_defaults_to_12_hour(lang), "{lang}");
        }
        // Hakka/Min Nan script guards: Hant -> TW (`h`); Hans/other -> CN.
        assert!(locale_defaults_to_12_hour("hak_Hant"));
        assert!(locale_defaults_to_12_hour("nan_Hant"));
        assert!(!locale_defaults_to_12_hour("hak_Hans"));
        assert!(!locale_defaults_to_12_hour("nan_Hans"));
        assert!(!locale_defaults_to_12_hour("hak"));
        assert!(!locale_defaults_to_12_hour("nan"));
        // Pali script guard: Deva -> IN (`h`); Latn/bare default GB (`H`).
        assert!(locale_defaults_to_12_hour("pi_Deva"));
        assert!(!locale_defaults_to_12_hour("pi_Latn"));
        assert!(!locale_defaults_to_12_hour("pi"));
        assert!(locale_defaults_to_12_hour("en")); // en -> US fallback
        assert!(locale_defaults_to_12_hour("xx")); // unknown -> US fallback
        assert!(locale_defaults_to_12_hour("")); // empty -> US fallback
                                                 // An explicit region still wins over the likely region.
        assert!(!locale_defaults_to_12_hour("fr_CA"));
        assert!(locale_defaults_to_12_hour("es_MX")); // es_MX is `h`, not es_ES
    }

    #[test]
    fn the_system_setting_can_be_read() {
        // Either answer is fine; the first call returns at once and the background read
        // fills the cache soon after.
        let _ = uses_24_hour_clock();
        let deadline = Instant::now() + Duration::from_secs(10);
        while CACHE.lock().is_none() {
            assert!(Instant::now() < deadline, "clock format was never read");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
