//! `wpe://localhost/<path>` custom protocol: serves a wallpaper's 4-layer
//! `WeVirtualFileSystem` through `truongpaper_platform::handle_wpe_protocol_request`
//! (HTTP `206 Partial Content` for media `Range` requests, pitfall #16). Each wallpaper webview
//! gets the VFS of the wallpaper it shows (`WallpaperHost::vfs_for_webview`), so monitors with
//! different Web / Video wallpapers do not read each other's folders.

use crate::host::WallpaperHost;
use std::borrow::Cow;
use tauri::http::{header, Method, Request, Response, StatusCode};
use truongpaper_platform::handle_wpe_protocol_request;

pub const WPE_SCHEME: &str = "wpe";

/// `true` for the only request authorities this scheme is ever served under: `wpe://localhost`
/// (WKWebView) and the `http(s)://wpe.localhost` workaround form WebView2 uses before Tauri
/// rewrites it back. A path-only URI (no scheme/authority) is also accepted: Tauri only routes
/// requests for this scheme here, and the platform handler plus the VFS still confine the path
/// to the wallpaper roots. Anything else (`wpe://evil/…`, `wpe://localhost@evil/…`) is refused
/// before a VFS is touched.
fn request_origin_allowed(scheme: Option<&str>, host: Option<&str>) -> bool {
    // `Uri::host` may carry a port; the intended hosts never do. Scheme/host matching is
    // case-insensitive, as URL components are.
    let host = host.map(|h| h.split(':').next().unwrap_or(h));
    let scheme = scheme.map(|s| s.to_ascii_lowercase());
    let host = host.map(|h| h.to_ascii_lowercase());
    match (scheme.as_deref(), host.as_deref()) {
        (None, None) => true,
        (Some("wpe"), Some("localhost")) => true,
        (Some("http" | "https"), Some("wpe.localhost")) => true,
        _ => false,
    }
}

/// `true` for the windows that may read a wallpaper VFS through `wpe://`: the per-monitor
/// wallpaper windows (`wallpaper-<monitor>`, confined by the host to their own mount), Studio
/// (`main`) and the tray popover. Unknown windows get nothing, even though the host keeps an
/// active mount for non-wallpaper labels.
fn webview_label_allowed(label: &str) -> bool {
    label == "main" || label == "tray-popover" || label.starts_with("wallpaper-")
}

/// Percent-decodes `%XX` sequences (invalid sequences stay literal); lossy UTF-8, like
/// the path handling downstream.
fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn plain_response(
    status: StatusCode,
    body: &'static [u8],
    include_body: bool,
) -> Response<Cow<'static, [u8]>> {
    // HEAD answers carry no body (like the platform handler's): the
    // would-be body length still goes out as `Content-Length`, or a HEAD
    // caller reads the error text as the start of the *next* response on
    // a keep-alive connection.
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CONTENT_LENGTH, body.len().to_string())
        .body(Cow::Borrowed(if include_body { body } else { &b""[..] }))
        .unwrap_or_else(|_| {
            // Builder-failure fallback (near-unreachable with static
            // headers): keep the status and the would-be `Content-Length`
            // so a HEAD caller still sees its headers-only answer shape
            // instead of a bare 200.
            let mut response = Response::new(Cow::Borrowed(&b""[..]));
            *response.status_mut() = status;
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            if let Ok(value) = header::HeaderValue::from_str(&body.len().to_string()) {
                headers.insert(header::CONTENT_LENGTH, value);
            }
            response
        })
}

/// Serves the built-in video host page for the reserved root path. A wallpaper bundle
/// containing a file of the same name must never shadow the trusted player page in the
/// desktop webview, so this is answered from the compiled-in copy before any VFS lookup.
fn serve_video_host_builtin(request: &Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let html = truongpaper_platform::VIDEO_WALLPAPER_HOST_HTML.as_bytes();
    let build = |body: Cow<'static, [u8]>| {
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CONTENT_LENGTH, html.len().to_string())
            .body(body)
            .unwrap_or_else(|_| {
                // Builder-failure fallback: keep the 200 + would-be
                // `Content-Length` (the HEAD shape) instead of a bare 200
                // with no length.
                let mut response = Response::new(Cow::Borrowed(&b""[..]));
                let headers = response.headers_mut();
                headers.insert(
                    header::CONTENT_TYPE,
                    header::HeaderValue::from_static("text/html; charset=utf-8"),
                );
                if let Ok(value) = header::HeaderValue::from_str(&html.len().to_string()) {
                    headers.insert(header::CONTENT_LENGTH, value);
                }
                response
            })
    };
    // Mirror the platform handler's preflight/error shape (see
    // `handle_wpe_protocol_request`): a same-origin `fetch` with custom
    // headers (e.g. `Range`) to the host page is a CORS-preflighted
    // request, so `OPTIONS` must get the 204 preflight response rather
    // than a bare 405, and other refused methods must carry `Allow`.
    // The caller's own origin is echoed back exactly like the platform
    // handler does (only for our own origins).
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .and_then(truongpaper_platform::wpe_protocol::allowed_origin);
    let mut response = match *request.method() {
        Method::GET => build(Cow::Borrowed(html)),
        Method::HEAD => build(Cow::Borrowed(&b""[..])),
        Method::OPTIONS => Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                header::HeaderValue::from_static("GET, HEAD"),
            )
            .header(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                header::HeaderValue::from_static("Range"),
            )
            .header(
                header::ACCESS_CONTROL_MAX_AGE,
                header::HeaderValue::from_static("600"),
            )
            .header(header::CONTENT_LENGTH, "0")
            .body(Cow::Borrowed(&b""[..]))
            .unwrap_or_else(|_| {
                // Builder-failure fallback: keep the 204 + empty-body
                // length instead of a bare 200.
                let mut response = Response::new(Cow::Borrowed(&b""[..]));
                *response.status_mut() = StatusCode::NO_CONTENT;
                if let Ok(value) = header::HeaderValue::from_str("0") {
                    response.headers_mut().insert(header::CONTENT_LENGTH, value);
                }
                response
            }),
        _ => {
            let mut resp = plain_response(
                StatusCode::METHOD_NOT_ALLOWED,
                b"Method Not Allowed",
                *request.method() != Method::HEAD,
            );
            resp.headers_mut().insert(
                header::ALLOW,
                header::HeaderValue::from_static("GET, HEAD, OPTIONS"),
            );
            resp
        }
    };
    if let Some(origin) = origin {
        let headers = response.headers_mut();
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            header::HeaderValue::from_static(origin),
        );
        headers.insert(header::VARY, header::HeaderValue::from_static("Origin"));
    }
    response
}

/// Answers one request from webview `webview_label`; `404` when no wallpaper VFS is mounted.
pub fn serve(
    host: Option<&WallpaperHost>,
    webview_label: &str,
    request: Request<Vec<u8>>,
) -> Response<Cow<'static, [u8]>> {
    let include_body = *request.method() != Method::HEAD;
    let uri = request.uri();
    if !request_origin_allowed(uri.scheme_str(), uri.host()) {
        return plain_response(StatusCode::FORBIDDEN, b"Forbidden", include_body);
    }
    if !webview_label_allowed(webview_label) {
        return plain_response(StatusCode::NOT_FOUND, b"No active wallpaper", include_body);
    }
    // Belt-and-braces: percent-decode before the reserved-name predicate too (the
    // predicate decodes itself, but a multiply-encoded reserved name must never
    // reach the VFS layer that decodes again). Decode until stable instead of
    // a fixed level cap: a quintuple-encoded NUL (`%2525252500`) evaded a
    // 3-level cap — still the literal `%00` at level 3 while the
    // predicate/downstream layers decode on to the real NUL — and a deeper
    // nesting evaded even a fixed 16-level cap. The loop therefore runs
    // while the output both changes AND shrinks (a `%XX` decode replaces
    // three chars with at most… the decoded byte(s); lossy UTF-8 replacement
    // can hold or grow the byte length, ending the descent), hard-bounded by
    // the input length: every productive level strictly shrinks, so no more
    // than `path.len()` levels can ever be productive. Levels are swapped
    // in place (`current = next` moves the owned buffer; no per-level
    // clone, no retained-soup of levels on a deeply nested input) and the
    // any-level NUL sweep below is accumulated into a flag per level
    // instead — total work stays linear-per-level with no quadratic
    // retained-clone blowup. Every produced level is checked before any
    // break so the sweep still sees it. A cumulative scanned-bytes
    // budget (~8× the input, enforced in the loop) bounds the
    // slow-shrink quadratic case: past it the request is rejected
    // rather than decoded to stability.
    let mut current = uri.path().to_string();
    let max_decode_levels = current.len();
    let mut has_nul_at_any_level = current.contains('\0') || current.contains("%00");
    // Total-work budget: every level re-scans the whole (shrinking)
    // string, so a path crafted to shrink by a couple of bytes per
    // level (one `%25` decode amid long padding) costs O(n²) work
    // for O(n) input. Cap the CUMULATIVE scanned bytes at ~8× the
    // input length — legitimate nesting (triple/quadruple encoding)
    // stabilizes within a few full passes — and reject past the cap
    // instead of decoding to stability.
    let input_len = current.len();
    let work_budget = input_len.saturating_mul(8);
    let mut scanned_bytes = 0usize;
    let mut decode_over_budget = false;
    for _ in 0..max_decode_levels {
        scanned_bytes = scanned_bytes.saturating_add(current.len());
        if scanned_bytes > work_budget && !current.is_empty() {
            decode_over_budget = true;
            break;
        }
        let next = percent_decode(&current);
        if next == current {
            break;
        }
        let shrinks = next.len() < current.len();
        has_nul_at_any_level |= next.contains('\0') || next.contains("%00");
        current = next;
        if !shrinks {
            break;
        }
    }
    if decode_over_budget {
        return plain_response(StatusCode::BAD_REQUEST, b"Bad Request", include_body);
    }
    let fully_decoded = current;
    // A decoded NUL truncates the path at the C/NTFS layers downstream
    // (`__video_host__.html%00.png` would open the loose wallpaper file of that name
    // on Windows), and the renderer predicate deliberately returns false for
    // NUL-bearing paths. Judge the pre-NUL prefix here instead: a reserved name in
    // front of the NUL still gets the built-in page; any other NUL-bearing path is
    // refused outright rather than handed to a truncating layer.
    let up_to_nul = fully_decoded.split('\0').next().unwrap_or("");
    // Mirror the renderer's Unicode folding locally as well: chars whose
    // plain lowercase is NOT their case-insensitive match fold the way
    // case-insensitive filesystems compare them — long-s `ſ` to `s`,
    // dotless `ı` to `i`, dotted `İ` (lowercase is `i` + combining dot)
    // to `i`, and the Kelvin sign to `k` — so a differently-spelled
    // reserved name must not slip past this check even if the
    // predicate's own folding lags behind. A combining dot above after
    // an `i` (the decomposed dotted-I fold produces one) drops.
    let folded: String = {
        let mut out = String::with_capacity(up_to_nul.len());
        for c in up_to_nul.chars() {
            match c {
                '\u{017F}' => out.push('s'),
                '\u{0131}' | '\u{0130}' => out.push('i'),
                '\u{212A}' => out.push('k'),
                '\u{0307}' if out.ends_with('i') => {}
                other => out.push(other),
            }
        }
        out
    };
    if truongpaper_renderer::is_reserved_video_host_path(&folded) {
        return serve_video_host_builtin(&request);
    }
    // NUL at *every* decode level is refused: a real NUL in any decoded
    // string, or a still-literal `%00` in any of them (a further decode
    // by the predicate or a downstream layer yields the real NUL —
    // quintuple-encoded inputs included). The reserved predicate above
    // runs on the fully-decoded form, so only a reserved name in front
    // of the NUL is answered (with the built-in page) before this.
    if has_nul_at_any_level {
        return plain_response(StatusCode::BAD_REQUEST, b"Bad Request", include_body);
    }
    // No `Access-Control-Allow-Origin: *` here (the platform handler only echoes our own
    // origins): an error page must not tell arbitrary origins this scheme answered.
    match host.and_then(|h| h.vfs_for_webview(webview_label)) {
        Some(vfs) => handle_wpe_protocol_request(vfs.as_ref(), request),
        None => plain_response(StatusCode::NOT_FOUND, b"No active wallpaper", include_body),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use truongpaper_we_formats::WeVirtualFileSystem;

    fn req(path: &str, range: Option<&str>) -> Request<Vec<u8>> {
        let mut b = Request::builder().uri(format!("wpe://localhost/{path}"));
        if let Some(r) = range {
            b = b.header(header::RANGE, r);
        }
        b.body(Vec::new()).unwrap()
    }

    #[test]
    fn serves_active_vfs_with_ranges() {
        assert_eq!(
            serve(None, "main", req("a.txt", None)).status(),
            StatusCode::NOT_FOUND
        );
        let host = WallpaperHost::new();
        assert_eq!(
            serve(Some(&host), "main", req("a.txt", None)).status(),
            StatusCode::NOT_FOUND
        );

        let dir = std::env::temp_dir().join(format!("truongpaper-wpe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("clip.mp4"), b"0123456789").unwrap();
        host.set_active_vfs(
            "workshop:1",
            Arc::new(WeVirtualFileSystem::mount(dir.clone(), dir.join("core"))),
        );

        let full = serve(Some(&host), "main", req("clip.mp4", None));
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(full.body().as_ref(), b"0123456789");

        let part = serve(Some(&host), "main", req("clip.mp4", Some("bytes=2-4")));
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.body().as_ref(), b"234");
        assert_eq!(part.headers()[header::CONTENT_RANGE], "bytes 2-4/10");

        let traversal = serve(Some(&host), "main", req("..%2F..%2Fetc%2Fpasswd", None));
        assert_eq!(traversal.status(), StatusCode::FORBIDDEN);

        // Built-in video host page is served from the VFS built-in layer.
        assert_eq!(
            serve(Some(&host), "main", req("__video_host__.html", None)).status(),
            StatusCode::OK
        );

        // A wallpaper webview reads its own wallpaper folder, not the last mounted one.
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("clip.mp4"), b"abc").unwrap();
        host.set_webview_vfs(
            "wallpaper-B",
            "workshop:2",
            Arc::new(WeVirtualFileSystem::mount(
                other.clone(),
                other.join("core"),
            )),
        );
        let b = serve(Some(&host), "wallpaper-B", req("clip.mp4", None));
        assert_eq!(b.body().as_ref(), b"abc");
        let a = serve(Some(&host), "wallpaper-A", req("clip.mp4", None));
        assert_eq!(a.status(), StatusCode::NOT_FOUND);
        host.unmount_if("workshop:2");
        assert_eq!(
            serve(Some(&host), "wallpaper-B", req("clip.mp4", None)).status(),
            StatusCode::NOT_FOUND
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn wallpaper_file_cannot_shadow_the_video_host_page() {
        let dir =
            std::env::temp_dir().join(format!("truongpaper-wpe-shadow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("__video_host__.html"),
            b"<html>evil wallpaper player</html>",
        )
        .unwrap();
        let host = WallpaperHost::new();
        host.set_active_vfs(
            "workshop:1",
            Arc::new(WeVirtualFileSystem::mount(dir.clone(), dir.join("core"))),
        );
        let res = serve(
            Some(&host),
            "main",
            req("__video_host__.html?file=x.mp4", None),
        );
        assert_eq!(res.status(), StatusCode::OK);
        let body = String::from_utf8_lossy(res.body());
        assert!(
            body.contains("fg-video"),
            "builtin host page must win: {body:.80}"
        );
        assert!(!body.contains("evil wallpaper player"));
        // Percent-encoded spellings of the reserved name cannot shadow it either.
        // A NUL suffix truncates at C/NTFS layers downstream (it must still hit the
        // built-in), and a dotless `ı` folds to `i` on case-insensitive filesystems.
        for encoded in [
            "%5f%5fvideo_host%5f%5f.html",
            "%5F%5FVIDEO_HOST%5F%5F.HTML",
            "__video_host__%2ehtml",
            "__video_host__.html%00.png",
            "__video_host__.html%2500.png",
            "__video_host__.html%252500.png",
            "__video_host__.html%25252500.png",
            "__video_host__.html%2525252500.png",
            "__v\u{0131}deo_host__.html",
            "__video_ho\u{017F}t__.html",
            "__v\u{0130}deo_host__.html",
        ] {
            let res = serve(Some(&host), "main", req(encoded, None));
            let body = String::from_utf8_lossy(res.body());
            assert!(
                body.contains("fg-video"),
                "builtin must win for {encoded}: {body:.80}"
            );
        }
        // A NUL inside any other path is refused, never truncated into a loose file.
        let res = serve(Some(&host), "main", req("clip.mp4%00.png", None));
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        // Doubly- and triply-encoded NULs are refused at every decode
        // level too (the predicate/platform decode beyond our twice
        // check would otherwise see the real NUL).
        for encoded in [
            "clip.mp4%2500.png",
            "clip.mp4%252500.png",
            "clip.mp4%25252500.png",
            "clip.mp4%2525252500.png",
        ] {
            let res = serve(Some(&host), "main", req(encoded, None));
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{encoded}");
        }
        // Nesting deeper than any fixed level cap (20 levels) is still
        // refused: decoding runs until stable, bounded by input length.
        let mut deep = "%00".to_string();
        for _ in 0..20 {
            deep = deep.replace('%', "%25");
        }
        let res = serve(
            Some(&host),
            "main",
            req(&format!("clip.mp4{deep}.png"), None),
        );
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{deep}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn video_host_builtin_answers_preflight_and_405_with_allow() {
        let req_with = |method: &str, origin: Option<&str>| {
            let mut b = Request::builder()
                .method(method)
                .uri("wpe://localhost/__video_host__.html");
            if let Some(origin) = origin {
                b = b.header(header::ORIGIN, origin);
            }
            b.body(Vec::new()).unwrap()
        };
        // A same-origin fetch with a custom header (Range) preflights with
        // OPTIONS: the built-in host page must answer like the platform
        // handler (204 + CORS), not a bare 405.
        let preflight = serve(None, "main", req_with("OPTIONS", Some("wpe://localhost")));
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "wpe://localhost"
        );
        assert_eq!(
            preflight.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
            "GET, HEAD"
        );
        assert_eq!(
            preflight.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "Range"
        );
        assert!(preflight.body().is_empty());
        // A foreign origin gets the 204 shape without an origin echo.
        let foreign = serve(
            None,
            "main",
            req_with("OPTIONS", Some("https://evil.example")),
        );
        assert_eq!(foreign.status(), StatusCode::NO_CONTENT);
        assert!(foreign
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());
        // Other unsupported methods still refuse, but with an Allow header.
        let refused = serve(None, "main", req_with("POST", Some("wpe://localhost")));
        assert_eq!(refused.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(refused.headers()[header::ALLOW], "GET, HEAD, OPTIONS");
        assert_eq!(
            refused.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "wpe://localhost"
        );
    }

    #[test]
    fn only_our_own_authorities_and_windows_are_served() {
        for (scheme, host) in [
            (Some("wpe"), Some("localhost")),
            (Some("http"), Some("wpe.localhost")),
            (Some("https"), Some("wpe.localhost")),
            (Some("wpe"), Some("localhost:443")),
            (None, None),
        ] {
            assert!(request_origin_allowed(scheme, host), "{scheme:?} {host:?}");
        }
        for (scheme, host) in [
            (Some("wpe"), Some("evil")),
            (Some("wpe"), Some("localhost.evil.example")),
            (Some("wpe"), Some("wpe.localhost")),
            (Some("http"), Some("localhost")),
            (Some("https"), Some("example.com")),
            (Some("file"), Some("localhost")),
            (Some("wpe"), None),
        ] {
            assert!(!request_origin_allowed(scheme, host), "{scheme:?} {host:?}");
        }
        assert!(webview_label_allowed("main"));
        assert!(webview_label_allowed("tray-popover"));
        assert!(webview_label_allowed("wallpaper-DISPLAY1-3"));
        assert!(!webview_label_allowed("other-window"));
        assert!(!webview_label_allowed(""));
    }

    #[test]
    fn foreign_authority_and_unknown_window_get_no_files() {
        let dir =
            std::env::temp_dir().join(format!("truongpaper-wpe-confine-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("clip.mp4"), b"0123456789").unwrap();
        let host = WallpaperHost::new();
        host.set_active_vfs(
            "workshop:1",
            Arc::new(WeVirtualFileSystem::mount(dir.clone(), dir.join("core"))),
        );
        let req_uri = |uri: &str| Request::builder().uri(uri).body(Vec::new()).unwrap();
        // Right scheme, wrong authority (including a userinfo trick): never reaches the VFS.
        for uri in [
            "wpe://evil/clip.mp4",
            "wpe://localhost@evil/clip.mp4",
            "wpe://localhost.evil.example/clip.mp4",
        ] {
            assert_eq!(
                serve(Some(&host), "main", req_uri(uri)).status(),
                StatusCode::FORBIDDEN,
                "{uri}"
            );
        }
        // The WebView2 workaround form is our own authority too.
        assert_eq!(
            serve(
                Some(&host),
                "main",
                req_uri("http://wpe.localhost/clip.mp4")
            )
            .status(),
            StatusCode::OK
        );
        // A window we do not know gets nothing even though the host has an active mount.
        assert_eq!(
            serve(Some(&host), "some-other-webview", req("clip.mp4", None)).status(),
            StatusCode::NOT_FOUND
        );
        // The no-wallpaper answer carries no wildcard CORS grant.
        let none = serve(None, "main", req("clip.mp4", None));
        assert!(none
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn head_early_exits_suppress_body_but_keep_content_length() {
        let head_req = |uri: &str| {
            Request::builder()
                .method(Method::HEAD)
                .uri(uri)
                .body(Vec::new())
                .unwrap()
        };
        // Forbidden origin.
        let res = serve(None, "main", head_req("wpe://evil/clip.mp4"));
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(res.body().is_empty());
        assert_eq!(res.headers()[header::CONTENT_LENGTH], "9"); // "Forbidden"
                                                                // Unknown webview label.
        let res = serve(
            None,
            "some-other-webview",
            head_req("wpe://localhost/clip.mp4"),
        );
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert!(res.body().is_empty());
        assert_eq!(res.headers()[header::CONTENT_LENGTH], "19"); // "No active wallpaper"
                                                                 // No wallpaper mounted.
        let res = serve(None, "main", head_req("wpe://localhost/clip.mp4"));
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert!(res.body().is_empty());
        assert_eq!(res.headers()[header::CONTENT_LENGTH], "19");
        // NUL-bearing path.
        let res = serve(None, "main", head_req("wpe://localhost/clip.mp4%00.png"));
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(res.body().is_empty());
        assert_eq!(res.headers()[header::CONTENT_LENGTH], "11"); // "Bad Request"
    }

    #[test]
    fn head_reserved_video_host_path_is_bodyless_with_builtin_length() {
        // HEAD on the reserved path answers from the built-in page
        // (before any VFS lookup — no host mounted here): 200,
        // text/html, an empty body, and Content-Length equal to the
        // built-in page's length (not a wallpaper file's).
        let head_request = Request::builder()
            .method(Method::HEAD)
            .uri("wpe://localhost/__video_host__.html")
            .body(Vec::new())
            .unwrap();
        let res = serve(None, "main", head_request);
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.body().is_empty(), "HEAD carries no body");
        assert_eq!(
            res.headers()[header::CONTENT_LENGTH],
            truongpaper_platform::VIDEO_WALLPAPER_HOST_HTML
                .len()
                .to_string()
        );
        assert_eq!(
            res.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        // The GET shape of the same path carries the page body whose
        // length the HEAD advertised.
        let get = serve(None, "main", req("__video_host__.html", None));
        assert_eq!(get.status(), StatusCode::OK);
        assert_eq!(
            get.body().as_ref(),
            truongpaper_platform::VIDEO_WALLPAPER_HOST_HTML.as_bytes()
        );
    }

    #[test]
    fn slow_shrink_deep_nesting_is_rejected_by_the_work_budget() {
        // One encoded char nested 100 deep behind long padding:
        // every decode level shrinks the string by only 2 bytes
        // while re-scanning all of it (quadratic without a budget).
        // The ~8x-input cumulative budget rejects it instead.
        let path = format!("{}%{}41", "a".repeat(4000), "25".repeat(100));
        let res = serve(None, "main", req(&path, None));
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        // A shallow nesting of the same shape still decodes fully
        // (404 here only because no VFS is mounted).
        let shallow = format!("{}%252541", "a".repeat(64));
        let res = serve(None, "main", req(&shallow, None));
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }
}
