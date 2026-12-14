//! `truongpaper-platform`: OS desktop wallpaper window host (Windows `Progman`/`WorkerW` including
//! Windows 11 24H2 `WS_EX_NOREDIRECTIONBITMAP` + macOS `NSWindow` at `kCGDesktopWindowLevel`),
//! passive cursor hit-testing, `wpe://` custom protocol handler (with HTTP `206 Partial Content`),
//! and fullscreen/maximized/battery policy monitor.

pub mod accent;
pub mod application;
pub mod clock;
pub mod cursor;
pub mod display_identity;
pub mod geometry;
pub mod policy;
pub mod wpe_protocol;

#[cfg(target_os = "windows")]
#[path = "windows_desktop.rs"]
pub mod win_desktop;

#[cfg(target_os = "macos")]
#[path = "macos_desktop.rs"]
pub mod mac_desktop;

#[cfg(target_os = "macos")]
#[path = "macos_video.rs"]
pub mod mac_video;

#[cfg(target_os = "windows")]
#[path = "windows_video.rs"]
pub mod win_video;

#[cfg(target_os = "windows")]
#[path = "windows_accent.rs"]
pub mod win_accent;

pub use application::{
    application_launch_args, application_wallpapers_supported,
    is_wallpaper_type_supported_on_this_os,
};
pub use display_identity::{display_identities_with_status, stable_id_for_gdi_name};
pub use geometry::ScreenRect;
pub use policy::{
    apply_system_policy, decide_occlusion_by_coverage, decide_occlusion_snapshot,
    decide_occlusion_win32, decide_occlusion_win32_with_foreground_zoomed,
    decide_occlusion_win32_zoomed, is_on_battery_or_low_power, BatteryPolicy,
    MonitorPlaybackPolicy, OcclusionPrefs, PolicyDecision, PolicyMonitor, SnapshotWindow,
    SystemPowerState, WindowSnapshot, POLICY_POLL_INTERVAL,
};
pub use wpe_protocol::{guess_mime_type, handle_wpe_protocol_request, WpeAssetSource};

/// `wpe://localhost/__video_host__.html?file=<encoded_project_file>` (served by the VFS built-in layer).
pub const VIDEO_WALLPAPER_HOST_HTML: &str = include_str!("video-wallpaper-host.html");
/// Inject via `wry::WebViewBuilder::with_initialization_script` for `Web` wallpapers.
pub const WEB_WALLPAPER_PRELOAD_JS: &str = include_str!("web-wallpaper-preload.js");

/// WebView2 `AdditionalBrowserArguments` that keep Web/Video wallpapers playing behind the
/// desktop icons without a user gesture (spec section 6.3). Site isolation stays on: the pages
/// are untrusted Workshop content.
/// `--disable-features` repeats wry's own defaults (custom arguments replace them, and Chromium
/// honors only the last `--disable-features`).
pub const WEBVIEW2_WALLPAPER_BROWSER_ARGS: &str = "--autoplay-policy=no-user-gesture-required \
--disable-background-timer-throttling \
--disable-backgrounding-occluded-windows \
--disable-background-media-suspend \
--disable-renderer-backgrounding \
--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,WebContentsOcclusion";

/// `WKAudiovisualMediaTypeNone`: value for `WKWebViewConfiguration.mediaTypesRequiringUserActionForPlayback`
/// (spec section 6.3). Also set `preferences.javaScriptCanOpenWindowsAutomatically = false`.
pub const WK_AUDIOVISUAL_MEDIA_TYPE_NONE: usize = 0;

/// Parses a decimal offset, saturating at `usize::MAX` on overflow instead of
/// failing: a range end/suffix larger than any file simply clamps to the file
/// length (206), and a start that large is unsatisfiable (416) — neither should
/// fall through to the malformed/416 path merely because the number overflowed.
fn parse_usize_saturating(s: &str) -> Option<usize> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(s.bytes().fold(0usize, |acc, b| {
        acc.saturating_mul(10).saturating_add((b - b'0') as usize)
    }))
}

/// Strips the `bytes=` range unit case-insensitively (`Bytes=`, `BYTES=`, ...),
/// after any leading whitespace. HTTP range units are case-insensitive tokens,
/// and a header value may carry leading OWS a lenient sender left in place.
fn strip_bytes_unit(header: &str) -> Option<&str> {
    let header = header.trim_start();
    header
        .get(..6)
        .filter(|unit| unit.eq_ignore_ascii_case("bytes="))
        .map(|_| &header[6..])
}

/// Parses an HTTP `Range: bytes=start-end` header into inclusive `(start, end)` byte offsets.
/// Leading whitespace before the unit and any letter casing of `bytes` are accepted.
pub fn parse_http_byte_range(range_header: &str, total_len: usize) -> Option<(usize, usize)> {
    let spec = strip_bytes_unit(range_header)?.trim();
    let range_part = spec.split(',').next()?.trim();
    let (start_str, end_str) = range_part.split_once('-')?;
    // Trim around the '-' separator too (`bytes=2 - 3`), matching the
    // well-formed check in wpe_protocol — otherwise a spaced range is
    // misclassified as malformed (200) instead of parsed (206).
    let (start_str, end_str) = (start_str.trim(), end_str.trim());

    if start_str.is_empty() {
        let suffix_len = parse_usize_saturating(end_str)?;
        if suffix_len == 0 || total_len == 0 {
            return None;
        }
        let start = total_len.saturating_sub(suffix_len);
        Some((start, total_len - 1))
    } else {
        let start = parse_usize_saturating(start_str)?;
        if start >= total_len {
            return None;
        }
        let end = if end_str.is_empty() {
            total_len - 1
        } else {
            parse_usize_saturating(end_str)?.min(total_len - 1)
        };
        if start <= end {
            Some((start, end))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_206_byte_ranges() {
        assert_eq!(parse_http_byte_range("bytes=0-1023", 4096), Some((0, 1023)));
        assert_eq!(
            parse_http_byte_range("bytes=1024-", 4096),
            Some((1024, 4095))
        );
        assert_eq!(
            parse_http_byte_range("bytes=-500", 4096),
            Some((3596, 4095))
        );
    }

    #[test]
    fn byte_range_edge_cases() {
        // End clamped to the last byte; single-byte ranges.
        assert_eq!(parse_http_byte_range("bytes=0-99999", 10), Some((0, 9)));
        assert_eq!(parse_http_byte_range("bytes=9-9", 10), Some((9, 9)));
        assert_eq!(parse_http_byte_range("bytes=0-0", 1), Some((0, 0)));
        // Suffix longer than the body returns the whole body.
        assert_eq!(parse_http_byte_range("bytes=-500", 10), Some((0, 9)));
        // End/suffix beyond usize::MAX saturate and clamp to the last byte (206),
        // instead of failing to parse and being misclassified as 416.
        let huge = "9999999999999999999999999999999999999999";
        assert_eq!(
            parse_http_byte_range(&format!("bytes=0-{huge}"), 10),
            Some((0, 9))
        );
        assert_eq!(
            parse_http_byte_range(&format!("bytes=-{huge}"), 10),
            Some((0, 9))
        );
        // A start beyond the body (even overflowing) stays unsatisfiable.
        assert_eq!(parse_http_byte_range(&format!("bytes={huge}-"), 10), None);
        // Only the first range of a multi-range request is honored.
        assert_eq!(parse_http_byte_range("bytes=0-1, 4-5", 10), Some((0, 1)));
        assert_eq!(parse_http_byte_range("bytes= 2-3", 10), Some((2, 3)));
        // Leading whitespace before the unit and unit casing are tolerated.
        assert_eq!(parse_http_byte_range("  bytes=2-3", 10), Some((2, 3)));
        assert_eq!(parse_http_byte_range("\tBytes=2-3", 10), Some((2, 3)));
        assert_eq!(parse_http_byte_range("BYTES=2-3", 10), Some((2, 3)));
        assert_eq!(parse_http_byte_range(" Bytes= -3", 10), Some((7, 9)));
        // Whitespace around the '-' separator parses the same as without.
        assert_eq!(parse_http_byte_range("bytes=2 - 3", 10), Some((2, 3)));
        assert_eq!(parse_http_byte_range("bytes=2- 3", 10), Some((2, 3)));
        assert_eq!(parse_http_byte_range("bytes= -3", 10), Some((7, 9)));
        assert_eq!(parse_http_byte_range("bytes=2 -", 10), Some((2, 9)));
        // Unsatisfiable / invalid.
        assert_eq!(parse_http_byte_range("bytes=10-", 10), None);
        assert_eq!(parse_http_byte_range("bytes=5-2", 10), None);
        assert_eq!(parse_http_byte_range("bytes=-0", 10), None);
        assert_eq!(parse_http_byte_range("bytes=0-", 0), None);
        assert_eq!(parse_http_byte_range("bytes=-5", 0), None);
        assert_eq!(parse_http_byte_range("bytes=abc-", 10), None);
        assert_eq!(parse_http_byte_range("bytes=-", 10), None);
        assert_eq!(parse_http_byte_range("items=0-1", 10), None);
        assert_eq!(parse_http_byte_range("bytes=5", 10), None);
    }

    #[test]
    fn webview2_args_keep_site_isolation_on() {
        assert!(!WEBVIEW2_WALLPAPER_BROWSER_ARGS.contains("site-per-process"));
        assert!(!WEBVIEW2_WALLPAPER_BROWSER_ARGS.contains("IsolateOrigins"));
        assert!(!WEBVIEW2_WALLPAPER_BROWSER_ARGS.contains("--disable-web-security"));
        assert!(
            WEBVIEW2_WALLPAPER_BROWSER_ARGS.contains("--autoplay-policy=no-user-gesture-required")
        );
        let disabled = WEBVIEW2_WALLPAPER_BROWSER_ARGS
            .split("--disable-features=")
            .nth(1)
            .unwrap();
        assert_eq!(
            disabled,
            "msWebOOUI,msPdfOOUI,msSmartScreenProtection,WebContentsOcclusion"
        );
        assert_eq!(
            WEBVIEW2_WALLPAPER_BROWSER_ARGS
                .matches("--disable-features=")
                .count(),
            1
        );
    }

    #[test]
    fn embedded_assets_match_spec_entry_points() {
        assert!(VIDEO_WALLPAPER_HOST_HTML.contains("__truongpaper_apply_video_adjustments"));
        assert!(VIDEO_WALLPAPER_HOST_HTML.contains("__truongpaper_set_paused"));
        assert!(VIDEO_WALLPAPER_HOST_HTML.contains("id=\"fg-video\""));
        assert!(VIDEO_WALLPAPER_HOST_HTML.contains("id=\"video-error\""));
        assert!(VIDEO_WALLPAPER_HOST_HTML.contains("addEventListener('error'"));
        // The video URL is resolved against the page URL so it works on both WKWebView
        // (`wpe://localhost/`) and WebView2 (`http://wpe.localhost/`).
        assert!(!VIDEO_WALLPAPER_HOST_HTML.contains("'wpe://localhost/'"));
        assert!(VIDEO_WALLPAPER_HOST_HTML.contains("window.location.href).href"));
        assert!(WEB_WALLPAPER_PRELOAD_JS.contains("wallpaperRegisterAudioListener"));
        assert!(WEB_WALLPAPER_PRELOAD_JS.contains("__truongpaper_dispatch_audio"));
        assert!(WEB_WALLPAPER_PRELOAD_JS.contains("__truongpaper_dispatch_properties"));
        assert!(WEB_WALLPAPER_PRELOAD_JS.contains("wallpaperRequestRandomFileForProperty"));
    }
}

/// Native resident-memory readings for the current app process.
pub mod memory;
