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
    // POSIX codeset suffix (`en-US-u-hc-h23.UTF-8`, `.utf8`, `.ISO8859-1`):
    // it is glued to the last subtag (`h23.UTF-8` -> the `hc` value would be
    // read as `h23.UTF`, which `hour_cycle_family` cannot match, silently
    // dropping the explicit override). Strip the `.…` suffix (any case)
    // before splitting, like `locale_defaults_to_12_hour` does for its
    // base; BCP47 subtags never contain a dot, so this is unambiguous.
    let base = base.split('.').next().unwrap_or_default();
    // Split on both separators: locales reach this function in mixed
    // forms (`en_US-u-hc-h23`, `en-US_u_hc_h23`) where `-`-only splitting
    // leaves the `u` singleton glued to a neighbouring subtag.
    // Empty subtags from leading/duplicate/trailing separators are
    // filtered (round-41): they are not keys, values or singletons,
    // and counting them shifts every index-based read below.
    let subtags: Vec<&str> = base.split(['-', '_']).filter(|s| !s.is_empty()).collect();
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
    let prefix = if value.len() >= 3 && value.as_bytes()[..3].iter().all(|b| b.is_ascii_digit()) {
        Some(value[..3].to_ascii_uppercase())
    } else if value.len() >= 2
        && value.as_bytes()[..2]
            .iter()
            .all(|b| b.is_ascii_alphabetic())
    {
        Some(value[..2].to_ascii_uppercase())
    } else {
        None
    };
    // `ZZ` is the unknown-region sentinel (BCP47 `ZZ`, and an
    // all-`Z` `rg` value such as `ZZZZ`/`zzzz` — `GBZZ`/`gbzzzz`
    // keep their real `GB` prefix and are unaffected): strip it so
    // the caller falls through to the subtag/likely-region logic
    // instead of treating `ZZ` as a real (24-hour) region
    // (round-41).
    match prefix {
        Some(p) if p == "ZZ" => None,
        other => other,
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
        // `cdo-Hans-CN`, `lzh-Hant-CN`). The remaining `zh` extlang
        // varieties (`zh-cjy`, `zh-cnp`, `zh-cpx`, `zh-csp`, `zh-czh`,
        // `zh-czo`, `zh-hnm`, `zh-luh`, `zh-mnp`, `zh-sjc`) maximize to
        // CN too; `cmn` canonicalizes to `zh` before this lookup.
        "wuu" | "gan" | "hsn" | "lzh" | "cdo" | "cjy" | "cnp" | "cpx" | "csp" | "czh" | "czo"
        | "hnm" | "luh" | "mnp" | "sjc" => Some("CN"),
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
        // Arabic extlang varieties maximizing to a 24-hour region, unlike
        // the `ar` macrolanguage (`abh-Arab-TJ`, `auz-Arab-UZ` in CLDR 49);
        // the other `ar` extlangs maximize to 12-hour regions (like EG),
        // so they keep the US fallback, which is also 12-hour.
        "abh" => Some("TJ"),
        "auz" => Some("UZ"),
        "he" => Some("IL"),
        "fa" => Some("IR"),
        "hi" => Some("IN"),
        "ur" => Some("PK"),
        "th" => Some("TH"),
        // Malay extlangs maximizing to Thailand (24-hour), unlike the
        // `ms` macrolanguage (`mfa-Arab-TH`, `urk-Thai-TH` in CLDR 49).
        "mfa" | "urk" => Some("TH"),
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
        // Uzbek extlangs (24-hour either way): Northern -> UZ (like the
        // macrolanguage), Southern -> AF (`uzs-Arab-AF` in CLDR 49).
        "uzn" => Some("UZ"),
        "uzs" => Some("AF"),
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
        // Swahili extlangs (both 24-hour regions, unlike a US fallback).
        "swc" => Some("CD"),
        "swh" => Some("KE"),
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
        // Aramaic/Bantawa/Limbu (CLDR 49: `arc-Armi-IR`, `bap-Deva-NP`,
        // `lif-Deva-NP`), with their 12-hour script variants guarded:
        // `arc-Hatr-IQ`/`arc-Nbat-JO`/`arc-Palm-SY`, `bap-Krai-IN`,
        // `lif-Limb-IN`.
        "arc" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Hatr")) {
                "IQ"
            } else if matches!(script, Some(s) if s.eq_ignore_ascii_case("Nbat")) {
                "JO"
            } else if matches!(script, Some(s) if s.eq_ignore_ascii_case("Palm")) {
                "SY"
            } else {
                "IR"
            },
        ),
        "bap" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Krai")) {
                "IN"
            } else {
                "NP"
            },
        ),
        "lif" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Limb")) {
                "IN"
            } else {
                "NP"
            },
        ),
        // Script-crossing languages (CLDR 49): bare `hnj` is `hnj-Hmnp-US`
        // (`h`); `hnj-Hmng-LA` is 24-hour. Bare `man` is `man-Latn-GM`
        // (`h`); `man-Nkoo-GN` is 24-hour. Bare `mey` is `mey-Arab-DZ`
        // (`h`); `mey-Latn-SN` is 24-hour. Bare `pnt` is `pnt-Grek-GR`
        // (`h`); `pnt-Cyrl-RU` / `pnt-Latn-TR` by script are 24-hour.
        // Bare `unr` is `unr-Beng-IN` (`h`); `unr-Deva-NP` is 24-hour.
        "hnj" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Hmng")) {
                "LA"
            } else {
                "US"
            },
        ),
        "man" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Nkoo")) {
                "GN"
            } else {
                "GM"
            },
        ),
        "mey" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Latn")) {
                "SN"
            } else {
                "DZ"
            },
        ),
        "pnt" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Cyrl")) {
                "RU"
            } else if matches!(script, Some(s) if s.eq_ignore_ascii_case("Latn")) {
                "TR"
            } else {
                "GR"
            },
        ),
        "unr" => Some(
            if matches!(script, Some(s) if s.eq_ignore_ascii_case("Deva")) {
                "NP"
            } else {
                "IN"
            },
        ),
        // CLDR 49 main-data languages: every language with `common/main`
        // locale data whose language-only likelySubtags entry maximizes
        // to a region that is not a bare 12-hour (`h`) region above, and
        // that was not already listed — 110 languages (e.g. `gsw-Latn-CH`,
        // `dsb`/`hsb-Latn-DE`, `nso-Latn-ZA`, `pap-Latn-CW`,
        // `ary-Arab-MA`, `mfe-Latn-MU`, `tok-Latn-001`), grouped by
        // their maximized region. Languages maximizing to a 12-hour
        // region are intentionally absent: the caller falls back to
        // `US`, which is also 12-hour, so the answer is unchanged.
        "blo" => Some("BJ"),
        "hrx" | "kgp" | "yrl" => Some("BR"),
        "gsw" | "wae" => Some("CH"),
        "arn" => Some("CL"),
        "agq" | "bas" | "bss" | "dua" | "ewo" | "jgo" | "ken" | "kkj" | "ksf" | "mgo" | "mua"
        | "nmg" | "nnh" | "yav" => Some("CM"),
        "kea" => Some("CV"),
        "pap" => Some("CW"),
        "dsb" | "frr" | "hsb" | "ksh" | "nds" => Some("DE"),
        "smn" | "sms" => Some("FI"),
        "nqo" | "sus" => Some("GN"),
        "bew" => Some("ID"),
        // Malay (`ms`) extlang varieties maximizing to Indonesia
        // (24-hour), unlike the macrolanguage's MY (12-hour): CLDR 49
        // `bjn-Latn-ID`, `min-Latn-ID`, `max-Latn-ID`, etc. The `ms`
        // extlangs maximizing to MY/BN/AU keep the US fallback (also
        // 12-hour), so they need no entry here.
        "bjn" | "btj" | "bve" | "bvu" | "dup" | "hji" | "jax" | "kvb" | "kvr" | "lce" | "lcf"
        | "liw" | "max" | "mfb" | "min" | "mqg" | "mui" | "pel" | "pse" | "vkk" | "vkt" | "xmm" => {
            Some("ID")
        }
        "bqi" | "lrc" | "mzn" | "sdh" => Some("IR"),
        "lij" | "lld" | "lmo" | "mhn" | "pms" => Some("IT"),
        "dav" | "ebu" | "guz" | "kam" | "kln" | "luo" | "luy" | "mas" | "mer" | "saq" => Some("KE"),
        "sgs" => Some("LT"),
        "ltg" | "lvs" => Some("LV"),
        "ary" | "rif" | "shi" | "tzm" | "zgh" => Some("MA"),
        "khq" | "ses" => Some("ML"),
        "rhg" | "shn" => Some("MM"),
        "mfe" => Some("MU"),
        "mgh" | "seh" | "vmw" => Some("MZ"),
        "dje" | "twq" => Some("NE"),
        "ann" | "cch" | "kaj" | "kcg" | "pcm" => Some("NG"),
        "suz" => Some("NP"),
        "prg" | "szl" => Some("PL"),
        "ady" | "bua" | "kbd" | "mdf" | "myv" | "sah" | "tyv" | "xdq" => Some("RU"),
        "sma" | "smj" => Some("SE"),
        "dyo" => Some("SN"),
        "lzz" => Some("TR"),
        "asa" | "bez" | "jmc" | "kde" | "ksb" | "lag" | "rof" | "rwk" | "sbp" | "vun" => Some("TZ"),
        "cgg" | "nyn" | "teo" | "xog" => Some("UG"),
        "kaa" => Some("UZ"),
        "blt" => Some("VN"),
        "nso" => Some("ZA"),
        "bem" => Some("ZM"),
        "isv" | "jbo" | "tok" => Some("001"),
        // Undetermined language with a script: CLDR 49 `und_<Script>`
        // likelySubtags entries, all of them, grouped by maximized
        // region (`und-Hans-CN`, `und-Cyrl-RU`, `und-Hebr-IL`,
        // `und-Thai-TH`, ...). Bare `und` (no script) keeps the
        // caller's US fallback (`und` maximizes to `en-Latn-US`).
        "und" => {
            let script = script?;
            let lower = script.to_ascii_lowercase();
            let mut chars = lower.chars();
            let canonical = match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => lower,
            };
            match canonical.as_str() {
                "Elba" | "Todr" | "Vith" => Some("AL"),
                "Armn" => Some("AM"),
                "Aghb" => Some("AZ"),
                "Beng" | "Cakm" | "Mroo" | "Sylo" => Some("BD"),
                "Glag" => Some("BG"),
                "Cans" => Some("CA"),
                "Bamu" => Some("CM"),
                "Hani" | "Hans" | "Jurc" | "Kits" | "Lisu" | "Mani" | "Marc" | "Mong" | "Ougr"
                | "Phag" | "Phlp" | "Plrd" | "Seal" | "Tale" | "Talu" | "Tang" | "Tibt"
                | "Yiii" => Some("CN"),
                "Cpmn" | "Cprt" => Some("CY"),
                "Arab" | "Copt" | "Egyp" => Some("EG"),
                "Ethi" => Some("ET"),
                "Brai" | "Dupl" => Some("FR"),
                "Shaw" => Some("GB"),
                "Geor" | "Yezi" => Some("GE"),
                "Adlm" | "Nkoo" => Some("GN"),
                "Grek" | "Lina" | "Linb" => Some("GR"),
                "Hung" => Some("HU"),
                "Bali" | "Batk" | "Bugi" | "Java" | "Kawi" | "Maka" | "Rjng" | "Sund" => Some("ID"),
                "Ogam" => Some("IE"),
                "Hebr" | "Samr" => Some("IL"),
                "Ahom" | "Bhks" | "Brah" | "Deva" | "Dogr" | "Gong" | "Gonm" | "Gran" | "Gujr"
                | "Guru" | "Khoj" | "Knda" | "Krai" | "Kthi" | "Lepc" | "Limb" | "Mahj"
                | "Mlym" | "Modi" | "Mtei" | "Nagm" | "Nand" | "Olck" | "Onao" | "Orya"
                | "Saur" | "Shrd" | "Sidd" | "Sind" | "Sora" | "Takr" | "Taml" | "Telu"
                | "Tirh" | "Tnsa" | "Tols" | "Toto" | "Tutg" | "Wara" | "Wcho" => Some("IN"),
                "Hatr" | "Pcun" | "Syrc" | "Xsux" => Some("IQ"),
                "Armi" | "Avst" | "Elym" | "Mand" | "Phli" | "Prti" | "Xpeo" => Some("IR"),
                "Ital" => Some("IT"),
                "Nbat" => Some("JO"),
                "Hira" | "Jpan" | "Kana" => Some("JP"),
                "Khmr" => Some("KH"),
                "Hang" | "Jamo" | "Kore" => Some("KR"),
                "Hmng" | "Laoo" => Some("LA"),
                "Phnx" => Some("LB"),
                "Sinh" => Some("LK"),
                "Bass" | "Vaii" => Some("LR"),
                "Tfng" => Some("MA"),
                "Kali" | "Mymr" | "Pauc" | "Rohg" => Some("MM"),
                "Orkh" | "Soyo" | "Zanb" => Some("MN"),
                "Diak" | "Thaa" => Some("MV"),
                "Medf" => Some("NG"),
                "Gukh" | "Newa" | "Sunu" => Some("NP"),
                "Buhd" | "Hano" | "Tagb" | "Tglg" => Some("PH"),
                "Khar" | "Mult" => Some("PK"),
                "Cyrl" | "Perm" => Some("RU"),
                "Narb" => Some("SA"),
                "Berf" | "Merc" | "Mero" => Some("SD"),
                "Runr" => Some("SE"),
                "Mend" => Some("SL"),
                "Gara" => Some("SN"),
                "Osma" => Some("SO"),
                "Palm" | "Ugar" => Some("SY"),
                "Lana" | "Thai" => Some("TH"),
                "Cari" | "Hluw" | "Lyci" | "Lydi" | "Sidt" => Some("TR"),
                "Bopo" | "Hanb" | "Hant" => Some("TW"),
                "Goth" => Some("UA"),
                "Cher" | "Hmnp" | "Osge" | "Sgnw" => Some("US"),
                "Chrs" | "Sogd" | "Sogo" => Some("UZ"),
                "Cham" | "Tavt" | "Tayo" => Some("VN"),
                "Sarb" => Some("YE"),
                _ => None,
            }
        }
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
    // POSIX charset suffix (`en_US.UTF-8`, `de_DE.ISO8859-1@euro`): the
    // `.UTF-8`-style segment is glued to the last language/script/region
    // subtag (`US.UTF-8`, `Hans.UTF-8`), which would defeat the exact
    // length checks below and drop the region (`es_MX.UTF-8` would fall
    // back to `es_ES`) or the script (`zh_Hant.UTF-8` to bare `zh`).
    // Strip it before splitting; `@`-variant keywords are parsed from the
    // full locale separately and are unaffected.
    let base = base.split('.').next().unwrap_or_default();
    // Empty subtags from leading/duplicate/trailing separators are
    // filtered (round-41): `-en_US`, `en__US`, `en_US_` must read
    // exactly like `en_US` — an empty first/second subtag otherwise
    // becomes the language (unknown → US fallback) or displaces the
    // real region/script read below.
    let subtags: Vec<&str> = base.split(['_', '-']).filter(|s| !s.is_empty()).collect();
    let first_lower = subtags
        .first()
        .copied()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let second_lower = subtags.get(1).map(|s| s.to_ascii_lowercase());
    // Canonicalized first subtag, computed once and reused by BOTH the
    // grandfathered match below and the extlang prefix match (round-42
    // for extlang, round-43 for grandfathered): the legacy/639-3 aliases
    // of the macrolanguage prefixes (`ara`->`ar`, `zho`/`chi`->`zh`,
    // `msa`/`may`->`ms`, `lav`->`lv`, `uzb`->`uz`, `swa`->`sw` — the same
    // mappings the canonicalization match below applies) must promote
    // too, so `ara-ary` reads as Moroccan `ary` (MA), `zho-yue` as
    // Cantonese (`yue` -> HK), and `zho-guoyu`/`chi-hakka` as the
    // grandfathered `zh-*` tags' languages instead of falling through to
    // the bare macrolanguage. Canonicalizing only afterwards applied
    // `ara`->`ar` too late for either promotion.
    let first_prefix = match first_lower.as_str() {
        "ara" => "ar",
        "zho" | "chi" => "zh",
        "msa" | "may" => "ms",
        "lav" => "lv",
        "uzb" => "uz",
        "swa" => "sw",
        _ => first_lower.as_str(),
    };
    // Grandfathered tags whose language spans two subtags (`i-hak` /
    // `i_hak` -> `hak`, `i-lux` -> `lb`, `art-lojban` -> `jbo`,
    // `cel-gael` -> `gd`, `zh-guoyu` -> `cmn` (then `zh`), `zh-hakka` -> `hak`,
    // `zh-min`/`zh-min-nan` -> `nan`, `zh-xiang` -> `hsn`): the
    // second subtag is language, not a script/region candidate, and the
    // leading `i`/`art` must not be taken as the extension singleton
    // that ends the pre-extension region/script scan below. Matched on
    // the canonicalized first subtag (`first_prefix`, above), so the
    // `zho`/`chi` spellings of the `zh-*` tags promote identically.
    let grandfathered_language = match (first_prefix, second_lower.as_deref()) {
        ("i", Some("hak")) => Some("hak"),
        ("i", Some("lux")) => Some("lb"),
        ("art", Some("lojban")) => Some("jbo"),
        ("cel", Some("gael")) => Some("gd"),
        ("zh", Some("guoyu")) => Some("cmn"),
        ("zh", Some("hakka")) => Some("hak"),
        ("zh", Some("min")) => Some("nan"),
        ("zh", Some("xiang")) => Some("hsn"),
        _ => None,
    };
    // Leading private-use singleton (`x-DE`, `x-GB`, `x-Hans-CN`): `x` is
    // not a language subtag, so the following subtags are private-use
    // text, not a language/script/region to read a clock from. The
    // language is unknown, so no script/region subtag may be picked up
    // from the private-use sequence (below) and the caller keeps the
    // unknown-language US fallback (12-hour) instead of misreading
    // `DE`/`GB`/… as the region.
    let leading_private_use = first_lower == "x";
    // Extended language subtag (BCP47 extlang): a macrolanguage prefix
    // (`ar`, `zh`, `ms`, …) followed by a registered 3-letter extlang
    // (`ar-ary`, `zh-yue`) names the *second* subtag's language, whose
    // likely region may differ from the macrolanguage's (`ary` -> MA,
    // 24-hour, not `ar` -> EG, 12-hour; `yue` -> HK, 12-hour, not
    // `zh` -> CN, 24-hour). Promotion is by the IANA extlang registry
    // (prefix + extlang pairs below, preferred value == the extlang
    // subtag itself), not by any 3-letter second subtag, and the
    // following script/region is then read after it (`zh-yue-Latn` ->
    // `yue` + `Latn`). Sign-language (`sgn`) extlangs are omitted: CLDR
    // carries no likely-subtag data for them, so they would only fall
    // back to US exactly like the `sgn` prefix itself.
    // The prefix matched here is the canonicalized first subtag computed
    // above (`first_prefix`, shared with the grandfathered match).
    let extlang_language = match (first_prefix, second_lower.as_deref()) {
        (
            "ar",
            Some(
                "aao" | "abh" | "abv" | "acm" | "acq" | "acw" | "acx" | "acy" | "adf" | "aeb"
                | "aec" | "afb" | "ajp" | "apc" | "apd" | "arb" | "arq" | "ars" | "ary" | "arz"
                | "auz" | "avl" | "ayh" | "ayl" | "ayn" | "ayp" | "bbz" | "pga" | "shu" | "ssh",
            ),
        )
        | (
            "zh",
            Some(
                "cdo" | "cjy" | "cmn" | "cnp" | "cpx" | "csp" | "czh" | "czo" | "gan" | "hak"
                | "hnm" | "hsn" | "luh" | "lzh" | "mnp" | "nan" | "sjc" | "wuu" | "yue",
            ),
        )
        | (
            "ms",
            Some(
                "bjn" | "btj" | "bve" | "bvu" | "coa" | "dup" | "hji" | "jak" | "jax" | "kvb"
                | "kvr" | "kxd" | "lce" | "lcf" | "liw" | "max" | "meo" | "mfa" | "mfb" | "min"
                | "mqg" | "msi" | "mui" | "orn" | "ors" | "pel" | "pse" | "tmw" | "urk" | "vkk"
                | "vkt" | "xmm" | "zlm" | "zmi" | "zsm",
            ),
        )
        | ("lv", Some("ltg" | "lvs"))
        | ("uz", Some("uzn" | "uzs"))
        | ("kok", Some("gom" | "knn"))
        | ("sw", Some("swc" | "swh")) => second_lower.clone(),
        _ => None,
    };
    let language_start = if leading_private_use {
        // Skip the whole private-use sequence: nothing after the leading
        // `x` singleton is a script/region candidate.
        subtags.len()
    } else if grandfathered_language.is_some() || extlang_language.is_some() {
        2
    } else {
        1
    };
    // Legacy ISO language codes canonicalize before any lookup (`in` is
    // Indonesian `id`, not a region; `iw`/`ji`/`jw`/`mo` likewise, as are
    // the Serbo-Croatian aliases `scc`->`sr`, `scr`->`hr`, `sh`->`sr_Latn`
    // and `hbs`->`sr_Latn` — the `Latn` ones keep language `sr` with an
    // implied `Latn` script, applied below when no script subtag is
    // present — plus `cnr`->`sr_ME`, whose implied `ME` region is applied
    // below when no explicit region is present). ISO 639-2/B bibliographic
    // codes (`fre`->`fr`, `ger`->`de`, `chi`->`zh`, …), ISO 639-2/T and
    // ISO 639-3 primary codes for languages that have a 639-1 code
    // (`dan`->`da`, `zho`->`zh`, `ces`->`cs`, …), and the Mandarin/variety
    // code canonicalize too (`cmn`->`zh`, `fra`->`fr`, `deu`->`de`,
    // `spa`->`es`, `arm`->`hy`), so a regionless/script-only alias locale
    // takes its canonical language's likely region below instead of the
    // unknown-language US 12-hour fallback. Canonical 639-1 codes are
    // identity (no arm needed).
    let latn_implying_alias = first_lower == "sh" || first_lower == "hbs";
    let cnr_implies_me = first_lower == "cnr";
    // The raw language is the grandfathered/extlang-promoted subtag when
    // present (`zh-yue` -> `yue`, `zh-guoyu` -> `cmn`), else the first
    // subtag; legacy aliases canonicalize through the same match either
    // way (`cmn` -> `zh`, `fra` -> `fr`, …). A leading private-use `x`
    // falls through as-is: `likely_region` has no `x` entry and the
    // script/region scan above is already disabled, so only the US
    // fallback (or an explicit `@rg=`/`-u-rg-` override, which
    // `region_override` reads independently) can name a region.
    let raw_language = grandfathered_language
        .map(str::to_string)
        .or(extlang_language)
        .unwrap_or_else(|| first_lower.clone());
    let language = match raw_language.as_str() {
        "in" => "id".to_string(),
        "iw" => "he".to_string(),
        "ji" => "yi".to_string(),
        "jw" => "jv".to_string(),
        "mo" => "ro".to_string(),
        "scc" => "sr".to_string(),
        "scr" => "hr".to_string(),
        "sh" | "hbs" | "cnr" => "sr".to_string(),
        "cmn" => "zh".to_string(),
        "fra" => "fr".to_string(),
        "deu" => "de".to_string(),
        "spa" => "es".to_string(),
        "arm" => "hy".to_string(),
        // ISO 639-2/B bibliographic codes -> canonical 639-1 codes.
        "fre" => "fr".to_string(),
        "ger" => "de".to_string(),
        "dut" => "nl".to_string(),
        "chi" => "zh".to_string(),
        "bur" => "my".to_string(),
        "baq" => "eu".to_string(),
        "cze" => "cs".to_string(),
        "geo" => "ka".to_string(),
        "ice" => "is".to_string(),
        "mac" => "mk".to_string(),
        "per" => "fa".to_string(),
        "rum" => "ro".to_string(),
        "slo" => "sk".to_string(),
        "tib" => "bo".to_string(),
        "wel" => "cy".to_string(),
        // ISO 639-3 (+ 639-2/T) primary codes for 639-1 languages.
        "dan" => "da".to_string(),
        "nob" => "nb".to_string(),
        "nno" => "nn".to_string(),
        "nor" => "no".to_string(),
        "hrv" => "hr".to_string(),
        "srp" => "sr".to_string(),
        "bos" => "bs".to_string(),
        "mkd" => "mk".to_string(),
        "isl" => "is".to_string(),
        "ces" => "cs".to_string(),
        "slk" => "sk".to_string(),
        "ron" => "ro".to_string(),
        "fas" => "fa".to_string(),
        "zho" => "zh".to_string(),
        "hye" => "hy".to_string(),
        "eus" => "eu".to_string(),
        "kat" => "ka".to_string(),
        "mya" => "my".to_string(),
        "heb" => "he".to_string(),
        "ind" => "id".to_string(),
        "jav" => "jv".to_string(),
        "aze" => "az".to_string(),
        "bel" => "be".to_string(),
        "bul" => "bg".to_string(),
        "cat" => "ca".to_string(),
        "est" => "et".to_string(),
        "fin" => "fi".to_string(),
        "gle" => "ga".to_string(),
        "glg" => "gl".to_string(),
        "hun" => "hu".to_string(),
        "lav" => "lv".to_string(),
        "lit" => "lt".to_string(),
        "mlt" => "mt".to_string(),
        "pol" => "pl".to_string(),
        "por" => "pt".to_string(),
        "slv" => "sl".to_string(),
        "swa" => "sw".to_string(),
        "swe" => "sv".to_string(),
        "tur" => "tr".to_string(),
        "ukr" => "uk".to_string(),
        "vie" => "vi".to_string(),
        "yor" => "yo".to_string(),
        "zul" => "zu".to_string(),
        // Round-21 completeness audit: every remaining ISO 639-3 primary
        // code for a 639-1 language present in the `likely_region` table
        // (plus `gre`/`may`, the 639-2/B forms of `el`/`ms`), so a
        // regionless/script-only alias locale takes its canonical
        // language's likely region (and script guards, e.g. `kur_Arab`
        // -> `ku_Arab` IQ, `ara_001` -> `ar_001`, `eng_Shaw` ->
        // `en_Shaw` GB) instead of the unknown-language US fallback.
        // Named in round 21: rus, ita, jpn, nld, tha, afr, cym, bod,
        // div, lao, nep, pus, sin, kur (all below).
        "abk" => "ab".to_string(),
        "afr" => "af".to_string(),
        "ara" => "ar".to_string(),
        "arg" => "an".to_string(),
        "ava" => "av".to_string(),
        "ave" => "ae".to_string(),
        "bak" => "ba".to_string(),
        "bam" => "bm".to_string(),
        "bod" => "bo".to_string(),
        "bre" => "br".to_string(),
        "che" => "ce".to_string(),
        "chu" => "cu".to_string(),
        "chv" => "cv".to_string(),
        "cor" => "kw".to_string(),
        "cos" => "co".to_string(),
        "cym" => "cy".to_string(),
        "div" => "dv".to_string(),
        "ell" => "el".to_string(),
        "eng" => "en".to_string(),
        "epo" => "eo".to_string(),
        "fao" => "fo".to_string(),
        "fry" => "fy".to_string(),
        "ful" => "ff".to_string(),
        "gla" => "gd".to_string(),
        "glv" => "gv".to_string(),
        "gre" => "el".to_string(),
        "grn" => "gn".to_string(),
        "hat" => "ht".to_string(),
        "hau" => "ha".to_string(),
        "hin" => "hi".to_string(),
        "ibo" => "ig".to_string(),
        "ido" => "io".to_string(),
        "iii" => "ii".to_string(),
        "ile" => "ie".to_string(),
        "ina" => "ia".to_string(),
        "ita" => "it".to_string(),
        "jpn" => "ja".to_string(),
        "kal" => "kl".to_string(),
        "kau" => "kr".to_string(),
        "kaz" => "kk".to_string(),
        "kik" => "ki".to_string(),
        "kin" => "rw".to_string(),
        "kir" => "ky".to_string(),
        "kom" => "kv".to_string(),
        "kon" => "kg".to_string(),
        "kor" => "ko".to_string(),
        "kur" => "ku".to_string(),
        "lao" => "lo".to_string(),
        "lat" => "la".to_string(),
        "lim" => "li".to_string(),
        "lin" => "ln".to_string(),
        "lug" => "lg".to_string(),
        "lub" => "lu".to_string(),
        "ltz" => "lb".to_string(),
        "may" => "ms".to_string(),
        "mlg" => "mg".to_string(),
        "mon" => "mn".to_string(),
        "msa" => "ms".to_string(),
        "nau" => "na".to_string(),
        "nbl" => "nr".to_string(),
        "nde" => "nd".to_string(),
        "nep" => "ne".to_string(),
        "nld" => "nl".to_string(),
        "oci" => "oc".to_string(),
        "oss" => "os".to_string(),
        "pli" => "pi".to_string(),
        "pus" => "ps".to_string(),
        "roh" => "rm".to_string(),
        "run" => "rn".to_string(),
        "rus" => "ru".to_string(),
        "sag" => "sg".to_string(),
        "sin" => "si".to_string(),
        "sme" => "se".to_string(),
        "sna" => "sn".to_string(),
        "sot" => "st".to_string(),
        "srd" => "sc".to_string(),
        "ssw" => "ss".to_string(),
        "sun" => "su".to_string(),
        "tah" => "ty".to_string(),
        "tat" => "tt".to_string(),
        "tgk" => "tg".to_string(),
        "tgl" => "tl".to_string(),
        "tha" => "th".to_string(),
        "tuk" => "tk".to_string(),
        "tso" => "ts".to_string(),
        "tsn" => "tn".to_string(),
        "uig" => "ug".to_string(),
        "urd" => "ur".to_string(),
        "uzb" => "uz".to_string(),
        "ven" => "ve".to_string(),
        "vol" => "vo".to_string(),
        "wln" => "wa".to_string(),
        "wol" => "wo".to_string(),
        "xho" => "xh".to_string(),
        "yid" => "yi".to_string(),
        "zha" => "za".to_string(),
        "mol" => "ro".to_string(),
        _ => raw_language,
    };
    // Only pre-extension subtags name script/region: after the first
    // singleton (e.g. `-u-` in `en-US-u-hc-h23`) tokens are extension
    // keys/values, so `hc`/`rg` must not be misread as a region subtag.
    // The scan starts after the language subtag(s): a grandfathered
    // leading `i` is one of the language subtags, not that singleton.
    let extension_at = subtags
        .iter()
        .enumerate()
        .skip(language_start)
        .find(|(_, s)| s.len() == 1)
        .map(|(idx, _)| idx)
        .unwrap_or(subtags.len());
    let rest = subtags
        .get(language_start..extension_at.max(language_start))
        .unwrap_or_default();
    // `ZZ` is the unknown-region sentinel (round-41, mirroring
    // `region_prefix`): skip it so an `en_ZZ` locale falls through to
    // the likely-region fallback instead of a literal `ZZ` (24-hour)
    // region. A later real region subtag, if any, still wins.
    let region_from_subtag = rest.iter().copied().find(|sub| {
        !sub.eq_ignore_ascii_case("ZZ")
            && ((sub.len() == 2 && sub.bytes().all(|b| b.is_ascii_alphabetic()))
                || (sub.len() == 3 && sub.bytes().all(|b| b.is_ascii_digit())))
    });
    let script_from_subtag = rest
        .iter()
        .copied()
        .find(|sub| sub.len() == 4 && sub.bytes().all(|b| b.is_ascii_alphabetic()))
        .or(if latn_implying_alias {
            Some("Latn")
        } else {
            None
        });
    let region = region_override(locale)
        .or_else(|| region_from_subtag.map(|r| r.to_ascii_uppercase()))
        .or_else(|| cnr_implies_me.then_some("ME".to_string()))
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
    use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

    // Upper bound for the `sShortTime` retry buffer (in UTF-16 units): a
    // time pattern is short, but a corrupt/huge registry value must not
    // force an unbounded allocation — past the cap the read simply fails
    // and the caller keeps the 12-hour default.
    const MAX_PATTERN_UNITS: usize = 4096;
    let mut buf = vec![0u16; 80];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: `buf` and `len` outlive the call; `len` is the buffer size in bytes.
    let mut status = unsafe {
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
    // A pattern longer than the initial buffer reports ERROR_MORE_DATA
    // with `len` set to the *required* size in bytes: retry with a
    // len-sized buffer (bounded iterations in case the value grows
    // between calls) and parse hour specifiers from the real pattern,
    // instead of defaulting to 12-hour for every long pattern. Only a
    // true failure (any other status, or a required size past the cap)
    // keeps the 12-hour default.
    let mut attempts = 0;
    while status == ERROR_MORE_DATA && attempts < 3 {
        attempts += 1;
        let needed = len.div_ceil(2).max(1) as usize;
        if needed > MAX_PATTERN_UNITS {
            return false;
        }
        if needed > buf.len() {
            buf.resize(needed, 0);
        }
        len = (buf.len() * 2) as u32;
        // SAFETY: `buf` and `len` outlive the call; `len` is the buffer size in bytes.
        status = unsafe {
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
    }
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
        // Mixed separators in the Unicode extension (`_` and `-` alike).
        assert_eq!(
            unicode_extension_value("en_US_u_hc_h23", "hc").as_deref(),
            Some("h23")
        );
        assert!(!locale_defaults_to_12_hour("en_US_u_hc_h23"));
        assert!(locale_defaults_to_12_hour("en-US_u-hc_h12"));
        assert!(!locale_defaults_to_12_hour("en_US-u_rg_gbzzzz"));
        // POSIX charset suffixes must not swallow the region/script.
        assert!(!locale_defaults_to_12_hour("en_GB.UTF-8"));
        assert!(locale_defaults_to_12_hour("es_MX.UTF-8"));
        assert!(locale_defaults_to_12_hour("zh_Hant.UTF-8"));
        assert!(!locale_defaults_to_12_hour("de_DE.ISO8859-1"));
        assert!(!locale_defaults_to_12_hour("en_US.UTF-8@rg=GBZZ"));
        assert!(locale_defaults_to_12_hour("fr_FR.UTF-8@hc=h12"));
    }

    #[test]
    fn zz_sentinel_region_is_unknown_and_empty_subtags_are_filtered() {
        // `ZZ` is not a real region: it must fall through to the
        // likely-region fallback (en -> US 12-hour, fr -> FR 24-hour),
        // never short-circuit to a literal `ZZ` (24-hour) region.
        assert!(locale_defaults_to_12_hour("en_ZZ"));
        assert!(locale_defaults_to_12_hour("en-zz"));
        assert!(!locale_defaults_to_12_hour("fr_ZZ"));
        assert_eq!(region_override("en_US@rg=ZZZZ"), None);
        assert_eq!(region_override("en_US@rg=zzzz"), None);
        assert_eq!(region_override("en-US-u-rg-zzzz"), None);
        // A sentinel `rg=` override falls through to the locale's
        // own region subtag (GB -> 24-hour), then to likely-region.
        assert!(!locale_defaults_to_12_hour("en_GB@rg=ZZZZ"));
        // Real prefixes keep working: `GBZZ` is `GB`, not the sentinel.
        assert_eq!(region_override("en_US@rg=GBZZ").as_deref(), Some("GB"));
        assert!(!locale_defaults_to_12_hour("en_US@rg=GBZZ"));
        // Empty subtags from leading/duplicate/trailing separators
        // must not displace the language/region/value reads.
        assert!(locale_defaults_to_12_hour("-en_US"));
        assert!(locale_defaults_to_12_hour("_en_US"));
        assert!(locale_defaults_to_12_hour("en__US"));
        assert!(locale_defaults_to_12_hour("en--US"));
        assert!(locale_defaults_to_12_hour("en_US_"));
        assert!(!locale_defaults_to_12_hour("en__GB"));
        assert!(!locale_defaults_to_12_hour("de_DE_"));
        assert!(!locale_defaults_to_12_hour("-de_DE"));
        assert_eq!(
            unicode_extension_value("en--US-u--hc--h23", "hc").as_deref(),
            Some("h23")
        );
        assert_eq!(
            unicode_extension_value("-en_US_u_hc_h23", "hc").as_deref(),
            Some("h23")
        );
        assert!(!locale_defaults_to_12_hour("en--US--u--hc--h23"));
        assert!(!locale_defaults_to_12_hour("en_US__u__hc__h23"));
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
        // CLDR 49 main-data languages maximizing to a 24-hour region
        // (110 languages, complete list): none may fall back to US.
        for lang in [
            "ady", "agq", "ann", "arn", "ary", "asa", "bas", "bem", "bew", "bez", "blo", "blt",
            "bqi", "bss", "bua", "cch", "cgg", "dav", "dje", "dsb", "dua", "dyo", "ebu", "ewo",
            "frr", "gsw", "guz", "hrx", "hsb", "isv", "jbo", "jgo", "jmc", "kaa", "kaj", "kam",
            "kbd", "kcg", "kde", "kea", "ken", "kgp", "khq", "kkj", "kln", "ksb", "ksf", "ksh",
            "lag", "lij", "lld", "lmo", "lrc", "ltg", "luo", "luy", "lzz", "mas", "mdf", "mer",
            "mfe", "mgh", "mgo", "mhn", "mua", "myv", "mzn", "nds", "nmg", "nnh", "nqo", "nso",
            "nyn", "pap", "pcm", "pms", "prg", "rhg", "rif", "rof", "rwk", "sah", "saq", "sbp",
            "sdh", "seh", "ses", "sgs", "shi", "shn", "sma", "smj", "smn", "sms", "sus", "suz",
            "szl", "teo", "tok", "twq", "tyv", "tzm", "vmw", "vun", "wae", "xdq", "xog", "yav",
            "yrl", "zgh",
        ] {
            assert!(!locale_defaults_to_12_hour(lang), "{lang}");
        }
        // Aramaic/Bantawa/Limbu: default 24-hour regions, 12-hour scripts.
        assert!(!locale_defaults_to_12_hour("arc"));
        assert!(locale_defaults_to_12_hour("arc_Hatr"));
        assert!(locale_defaults_to_12_hour("arc_Nbat"));
        assert!(locale_defaults_to_12_hour("arc_Palm"));
        assert!(!locale_defaults_to_12_hour("bap"));
        assert!(locale_defaults_to_12_hour("bap_Krai"));
        assert!(!locale_defaults_to_12_hour("lif"));
        assert!(locale_defaults_to_12_hour("lif_Limb"));
        // Script-crossing languages: the script-guarded variant decides.
        assert!(!locale_defaults_to_12_hour("hnj_Hmng")); // LA
        assert!(locale_defaults_to_12_hour("hnj")); // Hmnp/US
        assert!(locale_defaults_to_12_hour("hnj_Hmnp"));
        assert!(!locale_defaults_to_12_hour("man_Nkoo")); // GN
        assert!(locale_defaults_to_12_hour("man")); // GM
        assert!(locale_defaults_to_12_hour("man_Latn"));
        assert!(!locale_defaults_to_12_hour("mey_Latn")); // SN
        assert!(locale_defaults_to_12_hour("mey")); // DZ
        assert!(locale_defaults_to_12_hour("mey_Arab"));
        assert!(!locale_defaults_to_12_hour("pnt_Cyrl")); // RU
        assert!(!locale_defaults_to_12_hour("pnt_Latn")); // TR
        assert!(locale_defaults_to_12_hour("pnt")); // Grek/GR
        assert!(locale_defaults_to_12_hour("pnt_Grek"));
        assert!(!locale_defaults_to_12_hour("unr_Deva")); // NP
        assert!(locale_defaults_to_12_hour("unr")); // Beng/IN
                                                    // Undetermined language + script: CLDR `und_<Script>` entries.
        assert!(!locale_defaults_to_12_hour("und_Hans")); // CN
        assert!(!locale_defaults_to_12_hour("und_Cyrl")); // RU
        assert!(!locale_defaults_to_12_hour("und_Hebr")); // IL
        assert!(!locale_defaults_to_12_hour("und_Thai")); // TH
        assert!(!locale_defaults_to_12_hour("und_Tfng")); // MA
        assert!(!locale_defaults_to_12_hour("und_Adlm")); // GN
        assert!(!locale_defaults_to_12_hour("und_Hmng")); // LA
        assert!(locale_defaults_to_12_hour("und_Deva")); // IN
        assert!(locale_defaults_to_12_hour("und_Hant")); // TW
        assert!(locale_defaults_to_12_hour("und_Arab")); // EG
        assert!(locale_defaults_to_12_hour("und_Latn")); // no entry: US fallback
        assert!(locale_defaults_to_12_hour("und"));
        // Language aliases canonicalize before the likely-region lookup
        // (hbs->sr_Latn, cnr->sr_ME, cmn->zh, fra->fr, deu->de, spa->es,
        // arm->hy, i_hak/i-hak->hak, i_lux/i-lux->lb,
        // art_lojban/art-lojban->jbo): all 24-hour, not the US fallback.
        for lang in [
            "hbs",
            "cnr",
            "cmn",
            "fra",
            "deu",
            "spa",
            "arm",
            "i_hak",
            "i-hak",
            "i_lux",
            "i-lux",
            "art_lojban",
            "art-lojban",
        ] {
            assert!(!locale_defaults_to_12_hour(lang), "{lang}");
        }
        assert!(locale_defaults_to_12_hour("cmn_Hant")); // zh_Hant -> TW
        assert!(locale_defaults_to_12_hour("i_hak_Hant")); // hak_Hant -> TW
        assert!(locale_defaults_to_12_hour("i-hak-Hant"));
        assert!(locale_defaults_to_12_hour("cnr_US")); // explicit region wins
        assert!(locale_defaults_to_12_hour("en")); // en -> US fallback
        assert!(locale_defaults_to_12_hour("xx")); // unknown -> US fallback
        assert!(locale_defaults_to_12_hour("")); // empty -> US fallback
                                                 // An explicit region still wins over the likely region.
        assert!(!locale_defaults_to_12_hour("fr_CA"));
        assert!(locale_defaults_to_12_hour("es_MX")); // es_MX is `h`, not es_ES
    }

    #[test]
    fn iso6392b_and_iso6393_aliases_canonicalize_before_likely_region() {
        // ISO 639-2/B bibliographic codes: regionless/script-only alias
        // locales take the canonical language's likely region (all
        // 24-hour here), not the unknown-language US 12-hour fallback.
        for lang in [
            "fre", "ger", "dut", "chi", "bur", "baq", "cze", "geo", "ice", "mac", "per", "rum",
            "slo", "tib", "wel",
        ] {
            assert!(!locale_defaults_to_12_hour(lang), "{lang}");
        }
        // ISO 639-3 (+ 639-2/T) primary codes for 639-1 languages.
        for lang in [
            "dan", "nob", "nno", "nor", "hrv", "srp", "bos", "mkd", "isl", "ces", "slk", "ron",
            "fas", "zho", "hye", "eus", "kat", "mya", "heb", "ind", "jav", "aze", "bel", "bul",
            "cat", "est", "fin", "gle", "glg", "hun", "lav", "lit", "mlt", "pol", "por", "slv",
            "swa", "swe", "tur", "ukr", "vie", "yor", "zul", "mol",
        ] {
            assert!(!locale_defaults_to_12_hour(lang), "{lang}");
        }
        // Script-only alias locales follow the canonical language's
        // script guard: `chi_Hant` is `zh_Hant` (TW, 12-hour), while
        // `chi_Hans` is `zh_Hans` (CN, 24-hour); `nob` is `nb` (NO).
        assert!(locale_defaults_to_12_hour("chi_Hant"));
        assert!(!locale_defaults_to_12_hour("chi_Hans"));
        assert!(!locale_defaults_to_12_hour("zho_Hans"));
        assert!(locale_defaults_to_12_hour("zho_Hant"));
        assert!(!locale_defaults_to_12_hour("nob_Latn"));
        // An explicit region still wins over the alias's likely region.
        assert!(locale_defaults_to_12_hour("fre_US"));
        assert!(!locale_defaults_to_12_hour("ger_DE"));
        assert!(locale_defaults_to_12_hour("dan_US"));
        // Round-21 completeness audit: every remaining ISO 639-3 primary
        // code for a 639-1 language in the `likely_region` table,
        // including the named rus/ita/jpn/nld/tha/afr/cym/bod/div/lao/
        // nep/pus/sin/kur. Regionless forms take the canonical likely
        // region (24-hour for every code here; ell/gre -> el -> GR is
        // 12-hour and is asserted with that group below).
        for lang in [
            "rus", "ita", "jpn", "nld", "tha", "afr", "cym", "bod", "div", "lao", "nep", "pus",
            "sin", "kur", "abk", "arg", "ava", "ave", "bak", "bam", "bre", "che", "chu", "chv",
            "cor", "cos", "epo", "fao", "fry", "ful", "gla", "glv", "grn", "hat", "hau", "ibo",
            "ido", "iii", "ile", "ina", "kal", "kau", "kaz", "kik", "kin", "kir", "kom", "kon",
            "lat", "lim", "lin", "lug", "lub", "ltz", "mlg", "mon", "nau", "nbl", "nde", "oci",
            "oss", "pli", "roh", "run", "sag", "sme", "sna", "sot", "srd", "ssw", "sun", "tah",
            "tat", "tgk", "tuk", "tso", "tsn", "uig", "uzb", "ven", "vol", "wln", "wol", "xho",
            "yid", "zha",
        ] {
            assert!(!locale_defaults_to_12_hour(lang), "{lang}");
        }
        // The 12-hour-canonical aliases map too (completeness, with
        // discriminating script/region cases below): bare forms keep
        // the canonical 12-hour outcome, not the US fallback's region.
        for lang in [
            "ara", "ell", "eng", "gre", "hin", "kor", "msa", "may", "tgl", "urd",
        ] {
            assert!(locale_defaults_to_12_hour(lang), "{lang}");
        }
        assert!(locale_defaults_to_12_hour("ara_001")); // ar_001 override, not bare 001 (H)
        assert!(!locale_defaults_to_12_hour("eng_Shaw")); // en_Shaw -> GB
        assert!(!locale_defaults_to_12_hour("kur_Latn")); // ku_Latn -> TR
        assert!(locale_defaults_to_12_hour("kur_Arab")); // ku_Arab -> IQ
        assert!(!locale_defaults_to_12_hour("tgk_Cyrl")); // tg_Cyrl -> TJ
        assert!(locale_defaults_to_12_hour("tgk_Arab")); // tg_Arab -> PK
        assert!(!locale_defaults_to_12_hour("pli_Latn")); // pi_Latn -> GB
        assert!(locale_defaults_to_12_hour("pli_Deva")); // pi_Deva -> IN
                                                         // An explicit region still wins over the alias's likely region.
        assert!(locale_defaults_to_12_hour("rus_US"));
        // Canonical codes stay identity (no arm hijacks them).
        assert!(!locale_defaults_to_12_hour("fr"));
        assert!(!locale_defaults_to_12_hour("da"));
        assert!(locale_defaults_to_12_hour("zh_Hant"));
    }

    #[test]
    fn posix_suffix_private_use_and_extlang_locales() {
        // POSIX codeset suffix after a `-u-` extension: the `hc` value
        // must be read as `h23`, not `h23.UTF` (case-insensitive suffix).
        assert_eq!(
            unicode_extension_value("en-US-u-hc-h23.UTF-8", "hc").as_deref(),
            Some("h23")
        );
        assert_eq!(
            unicode_extension_value("en-US-u-hc-h23.utf8", "hc").as_deref(),
            Some("h23")
        );
        assert_eq!(
            unicode_extension_value("en-US-u-hc-h12.UTF8", "hc").as_deref(),
            Some("h12")
        );
        assert!(!locale_defaults_to_12_hour("en-US-u-hc-h23.UTF-8"));
        assert!(locale_defaults_to_12_hour("en-US-u-hc-h12.UTF-8"));
        assert!(!locale_defaults_to_12_hour("en-US-u-rg-gbzzzz.UTF-8"));
        // Leading private-use singleton: `x` is not a language, so the
        // following subtag must not be read as the region (unknown
        // language -> US fallback, 12-hour).
        assert!(locale_defaults_to_12_hour("x-DE"));
        assert!(locale_defaults_to_12_hour("x-GB"));
        assert!(locale_defaults_to_12_hour("x-Hans-CN"));
        assert!(locale_defaults_to_12_hour("x-DE-u-hc-h23"));
        // An explicit `@rg=` override still wins for a private-use tag.
        assert!(!locale_defaults_to_12_hour("x-DE@rg=GBZZ"));
        // Extlang promotion: `ar-ary` is Moroccan Arabic (MA, 24-hour),
        // not the `ar` macrolanguage's EG (12-hour); `zh-yue` is Cantonese
        // (HK, 12-hour), not `zh`'s CN (24-hour). Hans script flips
        // Cantonese back to CN; an explicit region still wins.
        assert!(!locale_defaults_to_12_hour("ar-ary"));
        assert!(!locale_defaults_to_12_hour("ar_ary"));
        assert!(!locale_defaults_to_12_hour("ar-ary-Latn"));
        assert!(!locale_defaults_to_12_hour("ar-ary-MA"));
        assert!(locale_defaults_to_12_hour("zh-yue"));
        assert!(locale_defaults_to_12_hour("zh_yue"));
        assert!(locale_defaults_to_12_hour("zh-yue-Latn"));
        assert!(locale_defaults_to_12_hour("zh-yue-Hant"));
        assert!(!locale_defaults_to_12_hour("zh-yue-Hans"));
        assert!(locale_defaults_to_12_hour("zh-yue-HK"));
        // Other registered extlangs promote the same way.
        assert!(!locale_defaults_to_12_hour("zh-wuu")); // wuu -> CN
        assert!(!locale_defaults_to_12_hour("zh-cmn")); // cmn -> zh -> CN
        assert!(locale_defaults_to_12_hour("zh-hak-Hant")); // hak_Hant -> TW
        assert!(!locale_defaults_to_12_hour("ar-abh")); // abh -> TJ
                                                        // `bbz` is a registered `ar` extlang too (round-49): it promotes
                                                        // like the others, so a following region is read after it
                                                        // (`ar-bbz-DE` -> DE, 24-hour) instead of the bare `ar` -> EG
                                                        // (12-hour) result; bare `ar-bbz` has no likely-region entry
                                                        // here and keeps the US 12-hour fallback.
        assert!(locale_defaults_to_12_hour("ar-bbz"));
        assert!(!locale_defaults_to_12_hour("ar-bbz-DE"));
        assert!(!locale_defaults_to_12_hour("ms-min")); // min -> ID, not MY
        assert!(!locale_defaults_to_12_hour("ms-bjn-Latn")); // bjn -> ID
        assert!(!locale_defaults_to_12_hour("lv-ltg")); // ltg -> LV
        assert!(!locale_defaults_to_12_hour("uz-uzs")); // uzs -> AF
                                                        // Legacy/639-3 aliases of the prefix canonicalize BEFORE the
                                                        // extlang match (round-42): `ara-ary` promotes to Moroccan `ary`
                                                        // (MA, 24-hour) rather than bare `ar` (EG, 12-hour), and
                                                        // `zho-yue`/`chi-yue` to Cantonese `yue` (HK, 12-hour) rather
                                                        // than bare `zh` (CN, 24-hour) — canonicalizing the first subtag
                                                        // only afterwards missed both promotions.
        assert!(!locale_defaults_to_12_hour("ara-ary")); // ary -> MA
        assert!(!locale_defaults_to_12_hour("ara_ary"));
        assert!(locale_defaults_to_12_hour("zho-yue")); // yue -> HK
        assert!(locale_defaults_to_12_hour("chi-yue"));
        assert!(!locale_defaults_to_12_hour("msa-min")); // min -> ID, not MY
                                                         // Grandfathered zh-* tags promote like extlangs.
        assert!(locale_defaults_to_12_hour("zh-hakka-Hant")); // hak_Hant -> TW
        assert!(!locale_defaults_to_12_hour("zh-guoyu")); // cmn -> zh -> CN
        assert!(!locale_defaults_to_12_hour("zh-xiang")); // hsn -> CN
        assert!(locale_defaults_to_12_hour("zh-min-nan-Hant")); // nan_Hant -> TW
                                                                // Grandfathered `cel-gael` promotes to `gd` (round-51): bare
                                                                // `cel` has no likely-region entry and would fall through to the
                                                                // US 12-hour fallback, while `gd` maximizes to GB (24-hour) —
                                                                // and a following region is read after the promotion.
        assert!(!locale_defaults_to_12_hour("cel-gael")); // gd -> GB, 24-hour
        assert!(!locale_defaults_to_12_hour("cel_gael")); // gd -> GB, 24-hour
        assert!(!locale_defaults_to_12_hour("cel-gael-IE")); // gd_IE -> IE, 24-hour
                                                             // Aliases of the grandfathered first subtag canonicalize BEFORE
                                                             // the grandfathered match (round-43, reusing `first_prefix`):
                                                             // `zho-guoyu`/`chi-guoyu` are the `zh-guoyu` tag, `zho-hakka`
                                                             // the `zh-hakka` tag, and so on.
        assert!(!locale_defaults_to_12_hour("zho-guoyu")); // cmn -> zh -> CN
        assert!(!locale_defaults_to_12_hour("chi-guoyu"));
        assert!(locale_defaults_to_12_hour("zho-hakka-Hant")); // hak_Hant -> TW
        assert!(locale_defaults_to_12_hour("chi-hakka-Hant"));
        assert!(!locale_defaults_to_12_hour("zho-xiang")); // hsn -> CN
        assert!(locale_defaults_to_12_hour("zho-min-nan-Hant")); // nan_Hant -> TW
                                                                 // A non-extlang 3-letter second subtag is not promoted.
        assert!(locale_defaults_to_12_hour("ar-zzz")); // ar -> EG (12-hour)
        assert!(!locale_defaults_to_12_hour("zh-zzz")); // zh -> CN (24-hour)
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
