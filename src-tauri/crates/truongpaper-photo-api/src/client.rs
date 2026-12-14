//! Photo API v1 HTTP client behind an injectable transport.
//!
//! [`PhotoTransport`] is the only place that touches the network. Production code uses
//! `reqwest::Client`; tests use [`FnTransport`] so no real request is ever made.

use crate::error::{PhotoApiError, PhotoApiResult};
use crate::{
    ApiPhotoResponse, PhotoListPage, API_PHOTOS_URL, API_RANDOM_URL, MAX_PHOTO_LIST_PAGES,
    PUBLIC_CATALOG_URL,
};
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use truongpaper_core::{parse_album_slug, CatalogPage, PublicCatalogAlbum};
use url::Url;

/// Safety cap on catalog pagination (100 albums per page).
pub const MAX_CATALOG_PAGES: usize = 50;
/// Largest response body buffered by `fetch` (JSON pages are a few hundred KB; this only
/// guards against a huge/trickling body exhausting memory before any parsing).
pub const MAX_JSON_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Largest in-memory image download (`download_image`); streamed downloads use their own cap.
pub const MAX_IMAGE_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;

/// Status code and body of a completed HTTP exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    /// Parsed `Retry-After` header (delta-seconds form), when present.
    pub retry_after: Option<Duration>,
}

impl HttpResponse {
    /// JSON response helper.
    pub fn json(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.as_bytes().to_vec(),
            retry_after: None,
        }
    }
}

/// Result of [`PhotoTransport::download`]. On a non-2xx status nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOutcome {
    pub status: u16,
    pub retry_after: Option<Duration>,
    pub bytes_written: u64,
}

/// Parses a `Retry-After` header: delta-seconds (`"120"`) or IMF-fixdate
/// (`"Wed, 21 Oct 2026 07:28:00 GMT"`, computed against the current time).
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    // Optional whitespace is HTTP OWS only (SP / HTAB): a Unicode-space trim
    // would accept spellings no HTTP layer produces. Delta-seconds is ASCII
    // digits only (leading zeros allowed; a leading `+` or internal spaces
    // reject): `u64::from_str` alone accepts a leading `+`.
    let value = value.trim_matches(|c| c == ' ' || c == '\t');
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // Saturate at `u64::MAX` instead of rejecting an overflowing digit
        // string as `None`: a huge delta-seconds value is still a deliberate
        // server throttle, and the limiter caps the effective cooldown.
        let secs = value.bytes().fold(0u64, |acc, b| {
            acc.saturating_mul(10).saturating_add(u64::from(b - b'0'))
        });
        return Some(Duration::from_secs(secs));
    }
    let epoch_secs = parse_http_date_epoch_secs(value)?;
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    Some(Duration::from_secs((epoch_secs - now_secs).max(0) as u64))
}

/// Parses an IMF-fixdate into Unix epoch seconds (days-from-civil algorithm).
fn parse_http_date_epoch_secs(value: &str) -> Option<i64> {
    // "Wed, 21 Oct 2026 07:28:00 GMT" — strict IMF-fixdate: exact 29-byte
    // layout, a valid weekday NAME token (its agreement with the calendar
    // date is not checked, per IMF-fixdate recipient rules), 2-digit day,
    // 4-digit year, and 2-digit time fields, all signless ASCII digits with
    // single-space separators. Token-splitting parses (`"1"`, `"+01"`,
    // `"10000"`, one-digit hours) must not slip through.
    let b = value.as_bytes();
    if !value.is_ascii() || b.len() != 29 {
        return None;
    }
    if !matches!(
        &b[0..3],
        b"Mon" | b"Tue" | b"Wed" | b"Thu" | b"Fri" | b"Sat" | b"Sun"
    ) {
        return None;
    }
    if &b[3..5] != b", " || b[7] != b' ' || b[11] != b' ' || b[16] != b' ' || b[25] != b' ' {
        return None;
    }
    if &b[26..29] != b"GMT" || b[19] != b':' || b[22] != b':' {
        return None;
    }
    let two_digits = |at: usize| -> Option<i64> {
        let hi = b.get(at)?;
        let lo = b.get(at + 1)?;
        if hi.is_ascii_digit() && lo.is_ascii_digit() {
            Some(i64::from(hi - b'0') * 10 + i64::from(lo - b'0'))
        } else {
            None
        }
    };
    let day: i64 = two_digits(5)?;
    let month_name = &value[8..11];
    let month: i64 = match month_name {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    // Year: exactly four ASCII digits (signless, exact width enforced by
    // the 29-byte layout plus the digit check).
    if !b[12..16].iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let year: i64 = value[12..16].parse().ok()?;
    let hour: i64 = two_digits(17)?;
    let minute: i64 = two_digits(20)?;
    let second: i64 = two_digits(23)?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }
    // The day must exist in the given month (leap-aware) and the year must be a plausible
    // 4-digit HTTP year; otherwise days-from-civil would silently roll into other months
    // or overflow on absurd inputs.
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if day < 1 || day > days_in_month {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm), epoch 1970-01-01. Checked arithmetic:
    // an out-of-range intermediate yields None instead of panicking/wrapping.
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y.checked_sub(era.checked_mul(400)?)?;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe
        .checked_mul(365)?
        .checked_add(yoe / 4)?
        .checked_sub(yoe / 100)?
        .checked_add(doy)?;
    let days = era
        .checked_mul(146097)?
        .checked_add(doe)?
        .checked_sub(719468)?;
    days.checked_mul(86400)?
        .checked_add(hour.checked_mul(3600)?)?
        .checked_add(minute.checked_mul(60)?)?
        .checked_add(second)
}

/// Host suffix every `imageUrl` must belong to.
const IMAGE_HOST_DOMAIN: &str = "iantruongphotography.com";

/// `imageUrl` must be HTTPS on `iantruongphotography.com` or one of its subdomains (the API
/// serves images from `photos-api.iantruongphotography.com`).
pub fn is_allowed_image_url(url: &str) -> bool {
    let Ok(u) = Url::parse(url) else {
        return false;
    };
    // No credentials and no explicit non-default port (the API is served on 443 only).
    if u.scheme() != "https"
        || !u.username().is_empty()
        || u.password().is_some()
        || u.port().is_some()
    {
        return false;
    }
    u.host_str().is_some_and(|h| {
        // Normalize case and a trailing FQDN dot (`photos-api.…com.`) before comparing.
        let h = h.to_ascii_lowercase();
        let h = h.strip_suffix('.').unwrap_or(&h);
        h == IMAGE_HOST_DOMAIN || h.ends_with(&format!(".{IMAGE_HOST_DOMAIN}"))
    })
}

/// Minimal HTTP GET abstraction. Implementations must return non-2xx responses as `Ok` and
/// reserve `Err` for transport failures.
pub trait PhotoTransport: Send + Sync {
    fn fetch(
        &self,
        url: &str,
        query: &[(&str, &str)],
    ) -> impl Future<Output = PhotoApiResult<HttpResponse>> + Send;

    /// Like [`Self::fetch`] with a caller-chosen body cap (the default `fetch` cap brands
    /// every body over it `Rejected` before status classification, which made the larger
    /// in-memory image cap unreachable). Implementations should classify the status
    /// first: an oversized non-2xx body keeps its status/`Retry-After`.
    fn fetch_with_cap(
        &self,
        url: &str,
        query: &[(&str, &str)],
        max_bytes: usize,
    ) -> impl Future<Output = PhotoApiResult<HttpResponse>> + Send {
        async move {
            let resp = self.fetch(url, query).await?;
            if (200..=299).contains(&resp.status) && resp.body.len() > max_bytes {
                return Err(PhotoApiError::Rejected(format!(
                    "response larger than {max_bytes} bytes"
                )));
            }
            Ok(resp)
        }
    }

    /// Downloads `url` into `dest`, refusing bodies larger than `max_bytes`. The default
    /// buffers through [`Self::fetch`]; `reqwest::Client` streams to disk with a running cap.
    /// On error no file is left at `dest`.
    fn download(
        &self,
        url: &str,
        dest: &Path,
        max_bytes: u64,
    ) -> impl Future<Output = PhotoApiResult<DownloadOutcome>> + Send {
        async move {
            // Route through the parameterized fetch so `max_bytes` is the transport cap,
            // not the smaller JSON-body cap of plain `fetch`.
            let cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
            let resp = self.fetch_with_cap(url, &[], cap).await?;
            let outcome = DownloadOutcome {
                status: resp.status,
                retry_after: resp.retry_after,
                bytes_written: 0,
            };
            if !(200..=299).contains(&resp.status) {
                return Ok(outcome);
            }
            if resp.body.len() as u64 > max_bytes {
                return Err(PhotoApiError::Rejected(format!(
                    "image larger than {max_bytes} bytes"
                )));
            }
            if let Err(err) = tokio::fs::write(dest, &resp.body).await {
                // On error no file is left at `dest` (e.g. ENOSPC mid-write).
                let _ = tokio::fs::remove_file(dest).await;
                return Err(err.into());
            }
            Ok(DownloadOutcome {
                bytes_written: resp.body.len() as u64,
                ..outcome
            })
        }
    }
}

fn transport_err(e: reqwest::Error) -> PhotoApiError {
    PhotoApiError::Transport(e.to_string())
}

/// Maximum redirects followed by the reqwest transport (mirrors the app
/// client's custom policy cap).
pub const MAX_PHOTO_REDIRECTS: usize = 5;

/// The hardened client the reqwest transport sends through: built once
/// with `Policy::none()` so [`send_validated_get`] can follow redirects
/// manually and validate EVERY hop before requesting it. reqwest
/// policies are builder-level (there is no per-request override), so a
/// caller-supplied client's own following cannot be intercepted —
/// checking only the final `resp.url()` would let an intermediate hop
/// leave the domain (and come back) unnoticed. Timeouts/user-agent
/// mirror the app client; `None` only if the one-time build fails, in
/// which case the caller's client is used as-is (final-URL check only).
fn hardened_photo_client() -> Option<reqwest::Client> {
    static CLIENT: std::sync::OnceLock<Option<reqwest::Client>> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(concat!("TruongPaper/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .ok()
        })
        .clone()
}

/// Pure redirect decision for one response: `Ok(Some(next))` follows
/// `next`, `Ok(None)` returns the response as-is (not a redirect
/// status, or a redirect status with no `Location` to follow), and
/// `Err` rejects the hop (too many redirects, an invalid `Location`,
/// or a next URL the validator refuses). Kept free of IO so the
/// per-hop/max rules are unit-testable without a server; `location`
/// is the raw `Location` header value (`Err(())` when it was not
/// valid header text).
fn decide_redirect(
    current: &Url,
    status: u16,
    location: Option<Result<&str, ()>>,
    redirects: usize,
    validate: fn(&str) -> bool,
) -> PhotoApiResult<Option<Url>> {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    let Some(location) = location else {
        return Ok(None);
    };
    if redirects >= MAX_PHOTO_REDIRECTS {
        return Err(PhotoApiError::Rejected("too many redirects".into()));
    }
    let location =
        location.map_err(|_| PhotoApiError::Rejected("invalid redirect location".into()))?;
    let next = current
        .join(location)
        .map_err(|_| PhotoApiError::Rejected("invalid redirect location".into()))?;
    if !validate(next.as_str()) {
        return Err(PhotoApiError::Rejected(
            "redirected to a non-photo-API host".into(),
        ));
    }
    Ok(Some(next))
}

/// Sends one GET, following redirects MANUALLY (at most
/// [`MAX_PHOTO_REDIRECTS`]) so EVERY hop URL is validated against the
/// photo-API domain BEFORE it is requested. The initial URL is
/// re-validated here as well as by callers; `query` applies to the
/// first request only (a redirect's `Location` carries its own query).
async fn send_validated_get(
    client: &reqwest::Client,
    url: &str,
    query: &[(&str, &str)],
) -> PhotoApiResult<reqwest::Response> {
    send_validated_get_validated(client, url, query, is_allowed_image_url).await
}

/// [`send_validated_get`] with an injectable URL validator (tests
/// point it at a local `TcpListener` server; production always uses
/// [`is_allowed_image_url`]).
async fn send_validated_get_validated(
    client: &reqwest::Client,
    url: &str,
    query: &[(&str, &str)],
    validate: fn(&str) -> bool,
) -> PhotoApiResult<reqwest::Response> {
    if !validate(url) {
        return Err(PhotoApiError::Rejected(
            "request to a non-photo-API host".into(),
        ));
    }
    let effective = hardened_photo_client().unwrap_or_else(|| client.clone());
    let mut current =
        Url::parse(url).map_err(|_| PhotoApiError::Rejected("invalid request URL".into()))?;
    let mut redirects = 0usize;
    loop {
        let mut req = effective.get(current.clone());
        if redirects == 0 && !query.is_empty() {
            req = req.query(query);
        }
        let resp = req.send().await.map_err(transport_err)?;
        if !validate(resp.url().as_str()) {
            return Err(PhotoApiError::Rejected(
                "redirected to a non-photo-API host".into(),
            ));
        }
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .map(|h| h.to_str().map_err(|_| ()));
        let next = decide_redirect(
            &current,
            resp.status().as_u16(),
            location,
            redirects,
            validate,
        )?;
        match next {
            Some(next) => {
                redirects += 1;
                current = next;
            }
            None => return Ok(resp),
        }
    }
}

fn retry_after_header(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after)
}

impl PhotoTransport for reqwest::Client {
    async fn fetch(&self, url: &str, query: &[(&str, &str)]) -> PhotoApiResult<HttpResponse> {
        self.fetch_with_cap(url, query, MAX_JSON_BODY_BYTES).await
    }

    async fn fetch_with_cap(
        &self,
        url: &str,
        query: &[(&str, &str)],
        max_bytes: usize,
    ) -> PhotoApiResult<HttpResponse> {
        // Both the requested URL and the final URL after redirects must stay on the photo
        // API domain: the endpoints live there, so a redirect elsewhere is never trusted.
        if !is_allowed_image_url(url) {
            return Err(PhotoApiError::Rejected(
                "request to a non-photo-API host".into(),
            ));
        }
        // Every redirect hop is validated on-domain before it is
        // followed (see `send_validated_get`); the final-URL check
        // below stays as a belt-and-braces assertion.
        let mut resp = send_validated_get(self, url, query).await?;
        if !is_allowed_image_url(resp.url().as_str()) {
            return Err(PhotoApiError::Rejected(
                "redirected to a non-photo-API host".into(),
            ));
        }
        let status = resp.status().as_u16();
        let retry_after = retry_after_header(resp.headers());
        let success = (200..=299).contains(&status);
        if success
            && resp
                .content_length()
                .is_some_and(|len| len as usize > max_bytes)
        {
            return Err(PhotoApiError::Rejected(format!(
                "response larger than {max_bytes} bytes"
            )));
        }
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = match resp.chunk().await {
            Ok(chunk) => chunk,
            Err(e) => {
                if success {
                    return Err(transport_err(e));
                }
                // Non-2xx: the status (and Retry-After) are already known, so a mid-body
                // read failure must not discard them as a generic transport error. Return
                // the partial body collected so far for classification (a 404 route-error
                // JSON usually arrives complete in the first chunk).
                return Ok(HttpResponse {
                    status,
                    body,
                    retry_after,
                });
            }
        } {
            if body.len() + chunk.len() > max_bytes {
                if success {
                    return Err(PhotoApiError::Rejected(format!(
                        "response larger than {max_bytes} bytes"
                    )));
                }
                // Non-2xx: classification (and Retry-After) outranks the body, which the
                // caller does not need beyond the small route-error JSON. Keep the
                // collected prefix (instead of emptying the body) so a 404 can still be
                // told apart as route-not-found vs no-photos.
                return Ok(HttpResponse {
                    status,
                    body,
                    retry_after,
                });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(HttpResponse {
            status,
            body,
            retry_after,
        })
    }

    async fn download(
        &self,
        url: &str,
        dest: &Path,
        max_bytes: u64,
    ) -> PhotoApiResult<DownloadOutcome> {
        use tokio::io::AsyncWriteExt;

        if !is_allowed_image_url(url) {
            return Err(PhotoApiError::Rejected(
                "download from a non-photo-API host".into(),
            ));
        }
        let mut resp = send_validated_get(self, url, &[]).await?;
        if !is_allowed_image_url(resp.url().as_str()) {
            return Err(PhotoApiError::Rejected(
                "redirected to a non-photo-API host".into(),
            ));
        }
        let status = resp.status().as_u16();
        let retry_after = retry_after_header(resp.headers());
        let mut outcome = DownloadOutcome {
            status,
            retry_after,
            bytes_written: 0,
        };
        if !resp.status().is_success() {
            return Ok(outcome);
        }
        if resp.content_length().is_some_and(|len| len > max_bytes) {
            return Err(PhotoApiError::Rejected(format!(
                "image larger than {max_bytes} bytes"
            )));
        }
        let mut file = tokio::fs::File::create(dest).await?;
        let streamed: PhotoApiResult<u64> = async {
            let mut written = 0_u64;
            while let Some(chunk) = resp.chunk().await.map_err(transport_err)? {
                written += chunk.len() as u64;
                if written > max_bytes {
                    return Err(PhotoApiError::Rejected(format!(
                        "image larger than {max_bytes} bytes"
                    )));
                }
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            Ok(written)
        }
        .await;
        drop(file);
        match streamed {
            Ok(written) => {
                outcome.bytes_written = written;
                Ok(outcome)
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(dest).await;
                Err(e)
            }
        }
    }
}

impl<T: PhotoTransport + ?Sized> PhotoTransport for &T {
    fn fetch(
        &self,
        url: &str,
        query: &[(&str, &str)],
    ) -> impl Future<Output = PhotoApiResult<HttpResponse>> + Send {
        (**self).fetch(url, query)
    }

    fn fetch_with_cap(
        &self,
        url: &str,
        query: &[(&str, &str)],
        max_bytes: usize,
    ) -> impl Future<Output = PhotoApiResult<HttpResponse>> + Send {
        (**self).fetch_with_cap(url, query, max_bytes)
    }

    fn download(
        &self,
        url: &str,
        dest: &Path,
        max_bytes: u64,
    ) -> impl Future<Output = PhotoApiResult<DownloadOutcome>> + Send {
        (**self).download(url, dest, max_bytes)
    }
}

/// Transport backed by a closure. Intended for tests and offline tooling.
pub struct FnTransport<F>(pub F);

impl<F> PhotoTransport for FnTransport<F>
where
    F: Fn(&str, &[(&str, &str)]) -> PhotoApiResult<HttpResponse> + Send + Sync,
{
    async fn fetch(&self, url: &str, query: &[(&str, &str)]) -> PhotoApiResult<HttpResponse> {
        (self.0)(url, query)
    }
}

/// Query for `GET /v1/photos/random`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RandomPhotoQuery {
    /// Album slug (or album URL, normalized here). `None` = whole portfolio.
    pub album: Option<String>,
    /// `featured=true` when set.
    pub featured: bool,
    /// JPEG width tier (`width=2560|3840|5120`); `None` = the API's default (3840).
    pub width: Option<u32>,
}

impl RandomPhotoQuery {
    /// Builds the query string pairs: `album=<slug>`, `featured=true`, then `width=<px>`.
    pub fn to_pairs(&self) -> PhotoApiResult<Vec<(&'static str, String)>> {
        let mut pairs = Vec::new();
        if let Some(album) = &self.album {
            let slug = parse_album_slug(album).ok_or_else(|| {
                PhotoApiError::InvalidFilter(format!("invalid album slug: {album}"))
            })?;
            pairs.push(("album", slug));
        }
        if self.featured {
            pairs.push(("featured", "true".to_string()));
        }
        if let Some(width) = self.width {
            if !crate::PHOTO_WIDTH_TIERS.contains(&width) {
                return Err(PhotoApiError::InvalidParameters);
            }
            pairs.push(("width", width.to_string()));
        }
        Ok(pairs)
    }
}

/// Maps an HTTP status to the documented API error classes. Transient gateway/server
/// statuses (500/502/504) are retryable throttles, not hard failures: a proxy in front of a
/// down origin must back off instead of aborting the sync.
pub fn check_status(status: u16, retry_after: Option<Duration>) -> PhotoApiResult<()> {
    match status {
        200..=299 => Ok(()),
        403 | 429 | 500 | 502 | 503 | 504 => Err(PhotoApiError::RateLimited {
            status,
            retry_after,
        }),
        400 => Err(PhotoApiError::InvalidParameters),
        404 => Err(PhotoApiError::NoPhotos),
        other => Err(PhotoApiError::UnexpectedStatus(other)),
    }
}

fn is_route_not_found(body: &[u8]) -> bool {
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) {
        return v.get("error").and_then(|e| e.as_str()) == Some("not_found");
    }
    // Oversized/truncated error bodies (the transport keeps only a prefix): the route
    // error field near the start still classifies the 404, so scan the lossy prefix
    // for a TOP-LEVEL `"error"` KEY whose decoded string value is exactly
    // `not_found`, instead of misreading it as no-photos. The scan is depth-aware
    // (object/array nesting, string state) so a nested `{"detail":{"error":…}}` or an
    // `"error"` mentioned inside another string value never classifies, and it runs
    // to the closing quote of the value (bounded only by the body end) rather than a
    // fixed window that could cut a long value in half. JSON escapes (`\uXXXX`
    // included) are decoded in keys and values before comparison.
    let text = String::from_utf8_lossy(body);
    route_not_found_in_truncated(&text)
}

/// Parses one JSON string token starting at `start` (which must index a `"`),
/// returning the decoded contents and the index just past the closing quote.
/// `None` on an unterminated/invalid token (truncation).
fn parse_json_string_token(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let hex4 = |at: usize| -> Option<u32> {
        let digits = text.get(at..at.checked_add(4)?)?;
        if digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            u32::from_str_radix(digits, 16).ok()
        } else {
            None
        }
    };
    let mut out = String::new();
    let mut i = start + 1;
    // Char-indexed scan: every slice goes through `get(..)` and advances by
    // the escaped char's full UTF-8 length. The old byte indexing pushed
    // `other as char` for the byte after `\` (a multibyte char's first byte
    // became a Latin-1 char and the index landed mid-char, panicking on the
    // next `text[i..]` slice) and silently dropped the backslash of an
    // invalid escape, which could forge a target match out of invalid JSON.
    while i < text.len() {
        let ch = text.get(i..)?.chars().next()?;
        match ch {
            '"' => return Some((out, i + 1)),
            '\\' => {
                let esc_at = i + 1;
                let esc = text.get(esc_at..)?.chars().next()?;
                i = esc_at + esc.len_utf8();
                match esc {
                    'u' => {
                        // Invalid `\u` (non-hex digits, a closing quote
                        // inside the would-be digits, or EOF-truncated):
                        // decode leniently to U+FFFD and KEEP SCANNING this
                        // string — aborting the token would abort the whole
                        // scanner, hiding a later top-level `error` key
                        // behind one malformed earlier string. The FFFD can
                        // never forge a target match, and the following
                        // chars are consumed literally (a quote there still
                        // closes the string; EOF still ends unterminated).
                        let Some(code) = hex4(i) else {
                            out.push('\u{FFFD}');
                            continue;
                        };
                        i += 4;
                        if (0xD800..0xDC00).contains(&code) {
                            // High surrogate: combine with a following `\uDC00-\uDFFF`
                            // low surrogate when present; a lone surrogate never
                            // equals our ASCII targets, so decode it as U+FFFD.
                            let paired = if text.get(i..).is_some_and(|s| s.starts_with("\\u")) {
                                hex4(i + 2).filter(|low| (0xDC00..0xE000).contains(low))
                            } else {
                                None
                            };
                            match paired {
                                Some(low) => {
                                    let c = 0x10000 + (((code - 0xD800) << 10) | (low - 0xDC00));
                                    out.push(char::from_u32(c).unwrap_or('\u{FFFD}'));
                                    i += 6;
                                }
                                None => out.push('\u{FFFD}'),
                            }
                        } else {
                            out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        }
                    }
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    '"' | '\\' | '/' => out.push(esc),
                    // Unknown escape: invalid JSON — keep it literal
                    // (backslash + char) so it can never decode INTO a target
                    // string, and advance by the char's full length (above)
                    // so multibyte chars cannot desync the index.
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            }
            _ => {
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

/// Decoded prefix of a JSON string token that may be unterminated: decodes
/// exactly like [`parse_json_string_token`] until the closing quote, the end
/// of input, or a malformed escape (which decodes to U+FFFD, as a lone
/// surrogate does). Used only to tell whether a truncated duplicate `error`
/// value can still become a given target: once the decoded prefix is no
/// longer a prefix of the target, the value can never equal it.
fn parse_json_string_prefix(text: &str, start: usize, target: &str) -> String {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return String::new();
    }
    let hex4 = |at: usize| -> Option<u32> {
        let digits = text.get(at..at.checked_add(4)?)?;
        if digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            u32::from_str_radix(digits, 16).ok()
        } else {
            None
        }
    };
    let mut out = String::new();
    let mut i = start + 1;
    while i < text.len() {
        let Some(ch) = text.get(i..).and_then(|s| s.chars().next()) else {
            break;
        };
        match ch {
            '"' => break,
            '\\' => {
                let esc_at = i + 1;
                let Some(esc) = text.get(esc_at..).and_then(|s| s.chars().next()) else {
                    // Lone backslash at EOF: the escape itself is truncated,
                    // but it could still COMPLETE as `\uXXXX` (or a
                    // surrogate-pair escape) producing the next target
                    // char — when the decoded prefix is a proper prefix of
                    // the target, leave it matching instead of diverging.
                    // Only when no completion can reach the target (prefix
                    // already diverged, or the target is fully matched and
                    // any escape char would overshoot it) does the prefix
                    // DIVERGE like any malformed escape.
                    let completable = target
                        .strip_prefix(out.as_str())
                        .is_some_and(|suffix| !suffix.is_empty());
                    if !completable {
                        out.push('\u{FFFD}');
                    }
                    break;
                };
                i = esc_at + esc.len_utf8();
                match esc {
                    'u' => {
                        let Some(code) = hex4(i) else {
                            // EOF-truncated `\uXXXX`: if every remaining
                            // byte is a hex digit and the code range still
                            // open could complete to the next target char,
                            // the prefix can still become the target — do
                            // NOT append U+FFFD (that would falsely diverge
                            // and clear the recorded classification). Only
                            // a prefix that can no longer complete to the
                            // target diverges.
                            let rest = text.get(i.min(text.len())..).unwrap_or("");
                            let completable = rest.len() < 4
                                && rest.bytes().all(|b| b.is_ascii_hexdigit())
                                && target
                                    .strip_prefix(out.as_str())
                                    .and_then(|suffix| suffix.chars().next())
                                    .is_some_and(|needed| {
                                        let partial: u32 = if rest.is_empty() {
                                            0
                                        } else {
                                            u32::from_str_radix(rest, 16).unwrap_or(0)
                                        };
                                        let shift = 4 * (4 - rest.len() as u32);
                                        let lo = partial << shift;
                                        let hi = lo | ((1u32 << shift) - 1);
                                        (lo..=hi).contains(&(needed as u32))
                                    });
                            if !completable {
                                out.push('\u{FFFD}');
                            }
                            break;
                        };
                        i += 4;
                        if (0xD800..0xDC00).contains(&code) {
                            let paired = if text.get(i..).is_some_and(|s| s.starts_with("\\u")) {
                                hex4(i + 2).filter(|low| (0xDC00..0xE000).contains(low))
                            } else {
                                None
                            };
                            match paired {
                                Some(low) => {
                                    let c = 0x10000 + (((code - 0xD800) << 10) | (low - 0xDC00));
                                    out.push(char::from_u32(c).unwrap_or('\u{FFFD}'));
                                    i += 6;
                                }
                                None => out.push('\u{FFFD}'),
                            }
                        } else {
                            out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        }
                    }
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    '"' | '\\' | '/' => out.push(esc),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            }
            _ => {
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

/// JSON whitespace is exactly space/tab/LF/CR (RFC 8259 §2) — NOT the wider
/// `is_ascii_whitespace` set (which also accepts FF), so a form feed between
/// tokens is garbage, not a separator, in the fallback scan below.
fn is_json_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// Fallback scan for bodies serde_json could not parse (truncated/oversized):
/// depth-aware search for a top-level `"error": "not_found"` pair, exact value.
fn route_not_found_in_truncated(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut stack: Vec<u8> = Vec::new();
    // Next string token is a key of the ROOT object (just after its `{` or a
    // top-level `,`).
    let mut expect_root_key = false;
    // Duplicate top-level `error` keys: serde_json's map keeps the LAST, so
    // the scan must not stop at the first — record each top-level error
    // string value and let the last one win (a first `not_found` shadowed by
    // a later other value is NOT a route-not-found, and vice versa).
    let mut last_error_not_found = false;
    // Root discipline: only a `{` (or `[`) as the FIRST non-whitespace
    // token is the root value — leading garbage means the body is not a
    // well-formed-ish JSON value at all (serde failed it for a reason
    // beyond truncation), so a later object must never be classified as
    // the root. A root close must match the root's own opener.
    let mut seen_root_opener = false;
    let mut garbage_before_root = false;
    let mut i = 0usize;
    while i < text.len() {
        if stack.is_empty()
            && !seen_root_opener
            && !is_json_whitespace(bytes[i])
            && bytes[i] != b'{'
            && bytes[i] != b'['
        {
            garbage_before_root = true;
        }
        match bytes[i] {
            b'"' => {
                let Some((decoded, next)) = parse_json_string_token(text, i) else {
                    // Unterminated later string: truncated input — the
                    // recorded last-wins value stands, never a discard.
                    return last_error_not_found;
                };
                if expect_root_key && stack == [b'{'] && decoded == "error" {
                    let mut j = next;
                    while j < text.len() && is_json_whitespace(bytes[j]) {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b':') {
                        j += 1;
                        while j < text.len() && is_json_whitespace(bytes[j]) {
                            j += 1;
                        }
                        if bytes.get(j) == Some(&b'"') {
                            if let Some((value, value_end)) = parse_json_string_token(text, j) {
                                last_error_not_found = value == "not_found";
                                expect_root_key = false;
                                i = value_end;
                                continue;
                            }
                            // Unterminated duplicate error value: the token
                            // runs to the end of the truncated input. Once
                            // its decoded prefix can no longer become exactly
                            // "not_found", THIS value is the last one and it
                            // is not "not_found" — override the recorded
                            // earlier value even though the string never
                            // terminates. A prefix that could still complete
                            // to "not_found" leaves the recorded value.
                            let prefix = parse_json_string_prefix(text, j, "not_found");
                            if !"not_found".starts_with(&prefix) {
                                last_error_not_found = false;
                            }
                            return last_error_not_found;
                        } else if bytes.get(j).is_some() {
                            // Non-string error value: last-wins also means a
                            // later non-string `error` shadows an earlier
                            // `not_found` string. A truncated duplicate
                            // ending right after the colon has NO value yet
                            // (`bytes.get(j)` is `None`): it must not clear
                            // the recorded value.
                            last_error_not_found = false;
                            expect_root_key = false;
                            i = j;
                            continue;
                        } else {
                            return last_error_not_found;
                        }
                    }
                }
                expect_root_key = false;
                i = next;
            }
            b'{' => {
                if stack.is_empty() && !seen_root_opener {
                    if garbage_before_root {
                        return false;
                    }
                    seen_root_opener = true;
                }
                stack.push(b'{');
                expect_root_key = stack.len() == 1;
                i += 1;
            }
            b'[' => {
                if stack.is_empty() && !seen_root_opener {
                    if garbage_before_root {
                        return false;
                    }
                    seen_root_opener = true;
                }
                stack.push(b'[');
                expect_root_key = false;
                i += 1;
            }
            b'}' | b']' => {
                // First MATCHED root close ends the scan: trailing garbage
                // after the root value is ignored (serde fails the whole
                // body too, and this fallback keeps the FIRST
                // classification) instead of letting a planted second
                // object override it. A mismatched closer (`]` for a `{`
                // root, or any closer at depth 0 before the root) pops
                // nothing and ends nothing.
                let want = if bytes[i] == b'}' { b'{' } else { b'[' };
                if stack.last() == Some(&want) {
                    let was_root = stack.len() == 1;
                    stack.pop();
                    if was_root {
                        return last_error_not_found;
                    }
                }
                expect_root_key = false;
                i += 1;
            }
            b',' => {
                expect_root_key = stack == [b'{'];
                i += 1;
            }
            b':' => {
                expect_root_key = false;
                i += 1;
            }
            _ => {
                // Garbage token bytes (identifiers/numbers outside a
                // string): anything but whitespace between the root `{`/
                // `,` and the next string means that string is NOT a root
                // key position, so a planted `"error"` after garbage must
                // not be read as the root's error key.
                if !is_json_whitespace(bytes[i]) {
                    expect_root_key = false;
                }
                i += 1;
            }
        }
    }
    last_error_not_found
}

/// Client for the Ian Truong Photography public API.
#[derive(Debug, Clone)]
pub struct PhotoApiClient<T> {
    transport: T,
    random_url: String,
    catalog_url: String,
    list_url: String,
    /// Per-(endpoint, width tier) latches set once that endpoint answered `400` to a
    /// `width=` request whose width-less retry succeeded (deployments before the JPEG
    /// tiers only accept `width` together with `preview`): later requests to the SAME
    /// endpoint at the SAME tier leave `width` out instead of failing. Scoped and
    /// decaying (not a lifetime latch): another endpoint/tier still probes `width`,
    /// latches expire after [`WIDTH_LATCH_TTL`], and any successful width request to
    /// an endpoint clears that endpoint's latches.
    width_unsupported: Arc<Mutex<HashMap<(String, u32), Instant>>>,
}

/// How long a per-endpoint width latch is honoured before the tier is probed again.
const WIDTH_LATCH_TTL: Duration = Duration::from_secs(600);

impl<T: PhotoTransport> PhotoApiClient<T> {
    /// Client pointed at the production endpoints.
    pub fn new(transport: T) -> Self {
        Self::with_all_endpoints(
            transport,
            API_RANDOM_URL,
            PUBLIC_CATALOG_URL,
            API_PHOTOS_URL,
        )
    }

    /// Client with custom random/catalog endpoints (staging, tests).
    pub fn with_endpoints(
        transport: T,
        random_url: impl Into<String>,
        catalog_url: impl Into<String>,
    ) -> Self {
        Self::with_all_endpoints(transport, random_url, catalog_url, API_PHOTOS_URL)
    }

    /// Client with custom random, catalog, and list endpoints.
    pub fn with_all_endpoints(
        transport: T,
        random_url: impl Into<String>,
        catalog_url: impl Into<String>,
        list_url: impl Into<String>,
    ) -> Self {
        Self {
            transport,
            random_url: random_url.into(),
            catalog_url: catalog_url.into(),
            list_url: list_url.into(),
            width_unsupported: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Whether any (endpoint, tier) width latch is currently live.
    pub fn width_unsupported(&self) -> bool {
        let mut map = self
            .width_unsupported
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|_, at| at.elapsed() < WIDTH_LATCH_TTL);
        !map.is_empty()
    }

    fn width_latched(&self, url: &str, width: u32) -> bool {
        let mut map = self
            .width_unsupported
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|_, at| at.elapsed() < WIDTH_LATCH_TTL);
        map.contains_key(&(url.to_string(), width))
    }

    fn latch_width(&self, url: &str, width: u32) {
        let mut map = self
            .width_unsupported
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.insert((url.to_string(), width), Instant::now());
    }

    fn clear_width_latches(&self, url: &str) {
        let mut map = self
            .width_unsupported
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|(endpoint, _), _| endpoint != url);
    }

    /// GET with `pairs`; when a request with `width` is answered `400`, remembers that and asks
    /// again without it (older deployments serve their default image then).
    async fn fetch_query(
        &self,
        url: &str,
        pairs: &[(&'static str, String)],
    ) -> PhotoApiResult<HttpResponse> {
        let width_value = pairs
            .iter()
            .find(|(k, _)| *k == "width")
            .map(|(_, v)| v.parse::<u32>().unwrap_or(0));
        let send = |with_width: bool| {
            let borrowed: Vec<(&str, &str)> = pairs
                .iter()
                .filter(|(k, _)| with_width || *k != "width")
                .map(|(k, v)| (*k, v.as_str()))
                .collect();
            async move { self.transport.fetch(url, &borrowed).await }
        };
        let Some(width) = width_value else {
            return send(false).await;
        };
        if self.width_latched(url, width) {
            return send(false).await;
        }
        let resp = send(true).await?;
        if resp.status != 400 {
            // Only an origin-validated success (2xx) proves the width
            // parameter was accepted at this endpoint: reset any latches
            // for the endpoint so later tiers probe fresh. Pre-origin
            // errors (429/502/503, …) never reached the endpoint's width
            // handling and must not clear a proven latch.
            if (200..=299).contains(&resp.status) {
                self.clear_width_latches(url);
            }
            return Ok(resp);
        }
        tracing::info!("photo API does not accept a width tier yet; asking without it");
        // Only a successful width-less retry proves the width parameter is unsupported; a 400
        // from an invalid cursor/slug must stay an error instead of poisoning width for good.
        // The latch is scoped to this (endpoint, tier) and decays after
        // [`WIDTH_LATCH_TTL`]; a 400 body does not distinguish an unsupported-width
        // variant from a generic invalid-parameters one, so the retry success is the
        // evidence, scoped per endpoint-probe rather than for the client's lifetime.
        let retry = send(false).await?;
        if (200..=299).contains(&retry.status) {
            self.latch_width(url, width);
        }
        Ok(retry)
    }

    /// `GET /v1/photos/random` with optional `album` / `featured` parameters.
    pub async fn fetch_random(&self, query: &RandomPhotoQuery) -> PhotoApiResult<ApiPhotoResponse> {
        let pairs = query.to_pairs()?;
        let resp = self.fetch_query(&self.random_url, &pairs).await?;
        if resp.status == 404 && is_route_not_found(&resp.body) {
            return Err(PhotoApiError::EndpointNotFound);
        }
        check_status(resp.status, resp.retry_after)?;
        let item: ApiPhotoResponse = serde_json::from_slice(&resp.body)?;
        if !crate::queue::is_safe_photo_id(&item.id) || !is_allowed_image_url(&item.image_url) {
            return Err(PhotoApiError::Rejected(
                "photo API returned an unsafe photo id or image URL".into(),
            ));
        }
        Ok(item)
    }

    /// One page of `GET /v1/photos` with optional `album`, `featured`, `width` and `cursor`
    /// parameters.
    pub async fn fetch_photo_list_page(
        &self,
        query: &RandomPhotoQuery,
        cursor: Option<&str>,
    ) -> PhotoApiResult<PhotoListPage> {
        let mut pairs = query.to_pairs()?;
        if let Some(c) = cursor {
            pairs.push(("cursor", c.to_string()));
        }
        let resp = self.fetch_query(&self.list_url, &pairs).await?;
        if resp.status == 404 && is_route_not_found(&resp.body) {
            return Err(PhotoApiError::EndpointNotFound);
        }
        check_status(resp.status, resp.retry_after)?;
        let mut page: PhotoListPage = serde_json::from_slice(&resp.body)?;
        // Returned URLs are validated here, at the client boundary, not only in queue paths.
        page.items.retain(|item| {
            crate::queue::is_safe_photo_id(&item.id) && is_allowed_image_url(&item.image_url)
        });
        Ok(page)
    }

    /// Follows `nextCursor` on `GET /v1/photos` until exhausted (at most [`MAX_PHOTO_LIST_PAGES`]).
    pub async fn fetch_photo_list(
        &self,
        query: &RandomPhotoQuery,
    ) -> PhotoApiResult<Vec<ApiPhotoResponse>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: std::collections::HashSet<String> = std::collections::HashSet::new();
        for _ in 0..MAX_PHOTO_LIST_PAGES {
            let page = self.fetch_photo_list_page(query, cursor.as_deref()).await?;
            all.extend(page.items);
            match page.next_cursor {
                Some(next) if !next.is_empty() => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(PhotoApiError::Rejected(
                            "photo list pagination did not progress".into(),
                        ));
                    }
                    cursor = Some(next);
                }
                _ => return Ok(all),
            }
        }
        Err(PhotoApiError::Rejected(
            "photo list pagination truncated".into(),
        ))
    }

    /// Downloads `imageUrl` bytes into memory. Counts against the same rate limit as
    /// `fetch_random`. Prefer [`Self::download_image_to`] for real photos.
    pub async fn download_image(&self, image_url: &str) -> PhotoApiResult<Vec<u8>> {
        if !is_allowed_image_url(image_url) {
            return Err(PhotoApiError::Rejected(
                "download from a non-photo-API host".into(),
            ));
        }
        let resp = self
            .transport
            .fetch_with_cap(image_url, &[], MAX_IMAGE_DOWNLOAD_BYTES)
            .await?;
        match resp.status {
            200..=299 => {
                if resp.body.is_empty() {
                    return Err(PhotoApiError::Rejected("empty image".into()));
                }
                if resp.body.len() > MAX_IMAGE_DOWNLOAD_BYTES {
                    return Err(PhotoApiError::Rejected(format!(
                        "image larger than {MAX_IMAGE_DOWNLOAD_BYTES} bytes"
                    )));
                }
                Ok(resp.body)
            }
            429 | 500 | 502 | 503 | 504 => Err(PhotoApiError::RateLimited {
                status: resp.status,
                retry_after: resp.retry_after,
            }),
            other => Err(PhotoApiError::UnexpectedStatus(other)),
        }
    }

    /// Streams `imageUrl` into `dest` (a temp path the caller renames), enforcing `max_bytes`
    /// while reading. HTTP 403 on an image is a rejection of that photo
    /// (`UnexpectedStatus(403)`), not a global throttle; 429 and transient 5xx throttle.
    pub async fn download_image_to(
        &self,
        image_url: &str,
        dest: &Path,
        max_bytes: u64,
    ) -> PhotoApiResult<u64> {
        if !is_allowed_image_url(image_url) {
            return Err(PhotoApiError::Rejected(
                "download from a non-photo-API host".into(),
            ));
        }
        let out = self.transport.download(image_url, dest, max_bytes).await?;
        match out.status {
            200..=299 => {
                if out.bytes_written == 0 {
                    let _ = tokio::fs::remove_file(dest).await;
                    return Err(PhotoApiError::Rejected("empty image".into()));
                }
                Ok(out.bytes_written)
            }
            // Same transient statuses as `check_status` (500/502/504 included): a proxy
            // shedding load must back off, not reject the photo. 403 stays a per-photo
            // rejection (stale signed link), handled by the caller.
            429 | 500 | 502 | 503 | 504 => Err(PhotoApiError::RateLimited {
                status: out.status,
                retry_after: out.retry_after,
            }),
            other => Err(PhotoApiError::UnexpectedStatus(other)),
        }
    }

    /// One page of `GET /api/public/albums`.
    pub async fn fetch_catalog_page(&self, cursor: Option<&str>) -> PhotoApiResult<CatalogPage> {
        let mut url = Url::parse(&self.catalog_url)
            .map_err(|e| PhotoApiError::Transport(format!("bad catalog url: {e}")))?;
        if let Some(c) = cursor {
            url.query_pairs_mut().append_pair("cursor", c);
        }
        let resp = self.transport.fetch(url.as_str(), &[]).await?;
        if resp.status == 404 && is_route_not_found(&resp.body) {
            return Err(PhotoApiError::EndpointNotFound);
        }
        check_status(resp.status, resp.retry_after)?;
        let mut page: CatalogPage = serde_json::from_slice(&resp.body)?;
        for item in &mut page.items {
            if !item.cover_thumbnail_url.is_empty()
                && !is_allowed_image_url(&item.cover_thumbnail_url)
            {
                item.cover_thumbnail_url = String::new();
            }
            if !item.cover_image_url.is_empty() && !is_allowed_image_url(&item.cover_image_url) {
                item.cover_image_url = String::new();
            }
        }
        Ok(page)
    }

    /// Follows `nextCursor` until exhausted (at most [`MAX_CATALOG_PAGES`] pages).
    pub async fn fetch_full_catalog(&self) -> PhotoApiResult<Vec<PublicCatalogAlbum>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: std::collections::HashSet<String> = std::collections::HashSet::new();
        for _ in 0..MAX_CATALOG_PAGES {
            let page = self.fetch_catalog_page(cursor.as_deref()).await?;
            all.extend(page.items);
            match page.next_cursor {
                Some(next) if !next.is_empty() => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(PhotoApiError::Rejected(
                            "catalog pagination did not progress".into(),
                        ));
                    }
                    cursor = Some(next);
                }
                _ => return Ok(all),
            }
        }
        Err(PhotoApiError::Rejected(
            "catalog pagination truncated".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::sync::Arc;

    const SAMPLE: &str = r#"{"albumSlug":"bald-mountain-11-1",
        "albumUrl":"https://iantruongphotography.com/album/bald-mountain-11-1",
        "bytes":17616840,"fallbackUsed":false,"featured":true,"height":4505,
        "id":"e95f46a6b4d6b9b772df7c79",
        "imageUrl":"https://photos-api.iantruongphotography.com/v1/images/c7/YWxi",
        "width":6757}"#;
    const SAMPLE_ID: &str = "e95f46a6b4d6b9b772df7c79";

    type Calls = Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>;

    fn recording<F>(calls: Calls, f: F) -> impl PhotoTransport
    where
        F: Fn(&str) -> HttpResponse + Send + Sync + 'static,
    {
        FnTransport(move |url: &str, q: &[(&str, &str)]| {
            calls.lock().push((
                url.to_string(),
                q.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ));
            Ok(f(url))
        })
    }

    #[tokio::test]
    async fn random_sends_expected_query_matrix() {
        let cases: Vec<(RandomPhotoQuery, Vec<(&str, &str)>)> = vec![
            (RandomPhotoQuery::default(), vec![]),
            (
                RandomPhotoQuery {
                    album: None,
                    featured: true,
                    width: None,
                },
                vec![("featured", "true")],
            ),
            (
                RandomPhotoQuery {
                    album: Some("bald-mountain-11-1".into()),
                    featured: false,
                    width: None,
                },
                vec![("album", "bald-mountain-11-1")],
            ),
            (
                RandomPhotoQuery {
                    album: Some(
                        "https://iantruongphotography.com/album/Bald-Mountain-11-1/".into(),
                    ),
                    featured: true,
                    width: None,
                },
                vec![("album", "bald-mountain-11-1"), ("featured", "true")],
            ),
            (
                RandomPhotoQuery {
                    album: None,
                    featured: true,
                    width: Some(2560),
                },
                vec![("featured", "true"), ("width", "2560")],
            ),
        ];
        for (query, expected) in cases {
            let calls: Calls = Default::default();
            let client = PhotoApiClient::new(recording(calls.clone(), |_| {
                HttpResponse::json(200, SAMPLE)
            }));
            let photo = client.fetch_random(&query).await.unwrap();
            assert_eq!(photo.id, "e95f46a6b4d6b9b772df7c79");
            assert_eq!(photo.width, Some(6757));
            assert!(photo.featured && !photo.fallback_used);
            let calls = calls.lock();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, API_RANDOM_URL);
            let got: Vec<(&str, &str)> = calls[0]
                .1
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            assert_eq!(got, expected);
        }
    }

    #[tokio::test]
    async fn random_rejects_invalid_album_before_any_request() {
        let calls: Calls = Default::default();
        let client = PhotoApiClient::new(recording(calls.clone(), |_| {
            HttpResponse::json(200, SAMPLE)
        }));
        let q = RandomPhotoQuery {
            album: Some("bad slug!".into()),
            ..Default::default()
        };
        assert!(matches!(
            client.fetch_random(&q).await,
            Err(PhotoApiError::InvalidFilter(_))
        ));
        assert!(calls.lock().is_empty());
    }

    #[tokio::test]
    async fn random_maps_error_statuses() {
        for (status, body, check) in [
            (400, r#"{"error":"invalid_parameters"}"#, 0),
            (404, r#"{"error":"no_photos"}"#, 1),
            (403, "", 2),
            (429, "", 2),
            (503, "", 2),
            (500, "", 2),
        ] {
            let client = PhotoApiClient::new(FnTransport(move |_: &str, _: &[(&str, &str)]| {
                Ok(HttpResponse::json(status, body))
            }));
            let err = client
                .fetch_random(&RandomPhotoQuery::default())
                .await
                .unwrap_err();
            match check {
                0 => assert!(matches!(err, PhotoApiError::InvalidParameters)),
                1 => assert!(matches!(err, PhotoApiError::NoPhotos)),
                2 => assert!(
                    matches!(err, PhotoApiError::RateLimited { status: s, .. } if s == status)
                ),
                _ => assert!(matches!(err, PhotoApiError::UnexpectedStatus(500))),
            }
        }
    }

    #[tokio::test]
    async fn random_reports_bad_json_and_transport_errors() {
        let client = PhotoApiClient::new(FnTransport(|_: &str, _: &[(&str, &str)]| {
            Ok(HttpResponse::json(200, "{nope"))
        }));
        assert!(matches!(
            client.fetch_random(&RandomPhotoQuery::default()).await,
            Err(PhotoApiError::Json(_))
        ));
        let client = PhotoApiClient::new(FnTransport(|_: &str, _: &[(&str, &str)]| {
            Err(PhotoApiError::Transport("offline".into()))
        }));
        assert!(matches!(
            client.fetch_random(&RandomPhotoQuery::default()).await,
            Err(PhotoApiError::Transport(_))
        ));
    }

    #[tokio::test]
    async fn download_image_returns_bytes_and_maps_throttle() {
        let client = PhotoApiClient::new(FnTransport(|url: &str, _: &[(&str, &str)]| {
            Ok(match url {
                "https://photos-api.iantruongphotography.com/img/ok" => HttpResponse {
                    status: 200,
                    body: vec![1, 2, 3],
                    retry_after: None,
                },
                "https://photos-api.iantruongphotography.com/img/throttled" => HttpResponse {
                    status: 503,
                    body: vec![],
                    retry_after: Some(Duration::from_secs(7)),
                },
                "https://photos-api.iantruongphotography.com/img/forbidden" => {
                    HttpResponse::json(403, "")
                }
                _ => HttpResponse::json(404, ""),
            })
        }));
        assert_eq!(
            client
                .download_image("https://photos-api.iantruongphotography.com/img/ok")
                .await
                .unwrap(),
            vec![1, 2, 3]
        );
        assert!(matches!(
            client.download_image("https://photos-api.iantruongphotography.com/img/throttled").await,
            Err(PhotoApiError::RateLimited { status: 503, retry_after: Some(d) }) if d == Duration::from_secs(7)
        ));
        assert!(matches!(
            client
                .download_image("https://photos-api.iantruongphotography.com/img/forbidden")
                .await,
            Err(PhotoApiError::UnexpectedStatus(403))
        ));
        assert!(matches!(
            client
                .download_image("https://photos-api.iantruongphotography.com/img/missing")
                .await,
            Err(PhotoApiError::UnexpectedStatus(404))
        ));
    }

    #[tokio::test]
    async fn catalog_follows_cursor_pages() {
        let page1 = r#"{"items":[{"albumId":"1","type":"photo","title":"A","imageCount":8,
            "coverImageUrl":"https://c/1.jpg","coverThumbnailUrl":"https://c/1t.jpg","slug":"a-1"}],
            "nextCursor":"abc 123"}"#;
        let page2 = r#"{"items":[{"albumId":"2","type":"photo","title":"B","imageCount":1,
            "coverImageUrl":"https://c/2.jpg","coverThumbnailUrl":"https://c/2t.jpg","slug":"b-2"}],
            "nextCursor":null}"#;
        let calls: Calls = Default::default();
        let client = PhotoApiClient::new(recording(calls.clone(), move |url| {
            if url.contains("cursor=") {
                HttpResponse::json(200, page2)
            } else {
                HttpResponse::json(200, page1)
            }
        }));
        let all = client.fetch_full_catalog().await.unwrap();
        assert_eq!(
            all.iter().map(|a| a.slug.as_str()).collect::<Vec<_>>(),
            ["a-1", "b-2"]
        );
        assert_eq!(all[0].image_count, 8);
        let calls = calls.lock();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, PUBLIC_CATALOG_URL);
        assert_eq!(
            calls[1].0,
            "https://iantruongphotography.com/api/public/albums?type=photo&limit=100&cursor=abc+123"
        );
    }

    #[tokio::test]
    async fn catalog_error_status_is_reported() {
        let client = PhotoApiClient::new(FnTransport(|_: &str, _: &[(&str, &str)]| {
            Ok(HttpResponse::json(503, ""))
        }));
        assert!(matches!(
            client.fetch_full_catalog().await,
            Err(PhotoApiError::RateLimited { status: 503, .. })
        ));
    }

    #[test]
    fn borrowed_transport_is_a_transport() {
        fn takes<T: PhotoTransport>(_: &T) {}
        let t = FnTransport(|_: &str, _: &[(&str, &str)]| Ok(HttpResponse::json(200, "{}")));
        takes(&&t);
        takes(&reqwest::Client::new());
    }

    #[test]
    fn image_urls_are_https_on_the_photography_domain_only() {
        for ok in [
            "https://photos-api.iantruongphotography.com/v1/images/c7/YWxi",
            "https://iantruongphotography.com/x.jpg",
            "https://PHOTOS-API.iantruongphotography.com/x",
        ] {
            assert!(is_allowed_image_url(ok), "{ok}");
        }
        for bad in [
            "http://photos-api.iantruongphotography.com/x",
            "https://evil.com/x",
            "https://iantruongphotography.com.evil.com/x",
            "https://eviliantruongphotography.com/x",
            "https://user:pw@photos-api.iantruongphotography.com/x",
            "https://127.0.0.1/x",
            "file:///etc/passwd",
            "not a url",
        ] {
            assert!(!is_allowed_image_url(bad), "{bad}");
        }
    }

    #[test]
    fn retry_after_parses_delta_and_http_date() {
        assert_eq!(parse_retry_after(" 120 "), Some(Duration::from_secs(120)));
        // HTTP-date form: epoch math is exact, and a past date clamps to zero wait.
        assert_eq!(
            parse_http_date_epoch_secs("Thu, 01 Jan 1970 00:00:00 GMT"),
            Some(0)
        );
        assert_eq!(
            parse_http_date_epoch_secs("Wed, 21 Oct 2026 07:28:00 GMT"),
            Some(1792567680)
        );
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2026 07:28:00 GMT"),
            Some(Duration::from_secs(0)),
            "a past date means retry now, not no Retry-After at all"
        );
        assert_eq!(parse_retry_after("-5"), None);
        assert_eq!(parse_retry_after("garbage"), None);
        // Strict delta-seconds: ASCII digits only (leading zeros and OWS
        // SP/HTAB trim are fine; `+`, internal spaces, Unicode spaces not).
        assert_eq!(parse_retry_after("+120"), None);
        assert_eq!(parse_retry_after("00120"), Some(Duration::from_secs(120)));
        assert_eq!(parse_retry_after("\t120\t"), Some(Duration::from_secs(120)));
        assert_eq!(parse_retry_after("12 0"), None);
        assert_eq!(parse_retry_after("\u{00A0}120"), None);
        // Overflowing digit strings saturate at u64::MAX (the limiter caps
        // the effective cooldown), never drop to None.
        assert_eq!(
            parse_retry_after("99999999999999999999999999999"),
            Some(Duration::from_secs(u64::MAX))
        );
        assert_eq!(
            parse_retry_after("18446744073709551615"),
            Some(Duration::from_secs(u64::MAX))
        );
        // Strict IMF-fixdate widths and weekday name.
        assert_eq!(parse_retry_after("Xyz, 21 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after("Wed, 1 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after("Wed, +1 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after("Wed, 21 Oct 26 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after("Wed, 21 Oct 2026 7:28:00 GMT"), None);
        assert_eq!(parse_retry_after("Wed,  21 Oct 2026 07:28:00 GMT"), None);
    }

    #[tokio::test]
    async fn download_image_to_enforces_cap_and_maps_statuses() {
        let dir = std::env::temp_dir().join(format!("tp-client-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.part");
        let client = PhotoApiClient::new(FnTransport(|url: &str, _: &[(&str, &str)]| {
            Ok(match url {
                "https://photos-api.iantruongphotography.com/img/ok" => HttpResponse {
                    status: 200,
                    body: vec![9; 10],
                    retry_after: None,
                },
                "https://photos-api.iantruongphotography.com/img/empty" => {
                    HttpResponse::json(200, "")
                }
                "https://photos-api.iantruongphotography.com/img/forbidden" => {
                    HttpResponse::json(403, "")
                }
                _ => HttpResponse {
                    status: 429,
                    body: vec![],
                    retry_after: Some(Duration::from_secs(30)),
                },
            })
        }));
        assert_eq!(
            client
                .download_image_to(
                    "https://photos-api.iantruongphotography.com/img/ok",
                    &dest,
                    10
                )
                .await
                .unwrap(),
            10
        );
        assert_eq!(std::fs::read(&dest).unwrap().len(), 10);
        std::fs::remove_file(&dest).unwrap();
        assert!(matches!(
            client
                .download_image_to(
                    "https://photos-api.iantruongphotography.com/img/ok",
                    &dest,
                    9
                )
                .await,
            Err(PhotoApiError::Rejected(_))
        ));
        assert!(!dest.exists());
        assert!(matches!(
            client
                .download_image_to(
                    "https://photos-api.iantruongphotography.com/img/empty",
                    &dest,
                    9
                )
                .await,
            Err(PhotoApiError::Rejected(_))
        ));
        assert!(matches!(
            client
                .download_image_to(
                    "https://photos-api.iantruongphotography.com/img/forbidden",
                    &dest,
                    9
                )
                .await,
            Err(PhotoApiError::UnexpectedStatus(403))
        ));
        assert!(matches!(
            client.download_image_to("https://photos-api.iantruongphotography.com/img/x", &dest, 9).await,
            Err(PhotoApiError::RateLimited { status: 429, retry_after: Some(d) }) if d == Duration::from_secs(30)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn photo_list_follows_cursors_and_distinguishes_missing_route() {
        let p0 = format!(r#"{{"items":[{SAMPLE}],"fallbackUsed":false,"nextCursor":"1"}}"#);
        let p1 = format!(r#"{{"items":[{SAMPLE}],"fallbackUsed":false,"nextCursor":null}}"#);
        let calls: Calls = Default::default();
        let c = calls.clone();
        let client = PhotoApiClient::new(FnTransport(move |url: &str, q: &[(&str, &str)]| {
            c.lock().push((
                url.to_string(),
                q.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ));
            let has_cursor = q.iter().any(|(k, _)| *k == "cursor");
            Ok(HttpResponse::json(200, if has_cursor { &p1 } else { &p0 }))
        }));
        let q = RandomPhotoQuery {
            featured: true,
            ..Default::default()
        };
        let items = client.fetch_photo_list(&q).await.unwrap();
        assert_eq!(items.len(), 2);
        {
            let calls = calls.lock();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].0, API_PHOTOS_URL);
            assert_eq!(calls[0].1, vec![("featured".into(), "true".into())]);
            assert_eq!(
                calls[1].1,
                vec![
                    ("featured".into(), "true".into()),
                    ("cursor".into(), "1".into())
                ]
            );
        }

        let old_server = PhotoApiClient::new(FnTransport(|_: &str, _: &[(&str, &str)]| {
            Ok(HttpResponse::json(404, r#"{"error":"not_found"}"#))
        }));
        assert!(matches!(
            old_server.fetch_photo_list(&q).await,
            Err(PhotoApiError::EndpointNotFound)
        ));

        let empty_pool = PhotoApiClient::new(FnTransport(|_: &str, _: &[(&str, &str)]| {
            Ok(HttpResponse::json(404, r#"{"error":"no_photos"}"#))
        }));
        assert!(matches!(
            empty_pool.fetch_photo_list(&q).await,
            Err(PhotoApiError::NoPhotos)
        ));
    }
    #[tokio::test]
    async fn width_rejected_by_an_older_api_falls_back_to_no_width_once() {
        let p0 = format!(r#"{{"items":[{SAMPLE}],"fallbackUsed":false,"nextCursor":"1"}}"#);
        let p1 = format!(r#"{{"items":[{SAMPLE}],"fallbackUsed":false,"nextCursor":null}}"#);
        let calls: Calls = Default::default();
        let c = calls.clone();
        // Older deployment: `width` without `preview` is a 400.
        let client = PhotoApiClient::new(FnTransport(move |url: &str, q: &[(&str, &str)]| {
            c.lock().push((
                url.to_string(),
                q.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ));
            if q.iter().any(|(k, _)| *k == "width") {
                return Ok(HttpResponse::json(400, r#"{"error":"invalid_parameters"}"#));
            }
            let has_cursor = q.iter().any(|(k, _)| *k == "cursor");
            Ok(if url == API_RANDOM_URL {
                HttpResponse::json(200, SAMPLE)
            } else {
                HttpResponse::json(200, if has_cursor { &p1 } else { &p0 })
            })
        }));
        let q = RandomPhotoQuery {
            width: Some(3840),
            ..Default::default()
        };
        assert_eq!(client.fetch_photo_list(&q).await.unwrap().len(), 2);
        assert!(client.width_unsupported());
        assert_eq!(client.fetch_random(&q).await.unwrap().id, SAMPLE_ID);
        let calls = calls.lock();
        let widths: Vec<bool> = calls
            .iter()
            .map(|(_, q)| q.iter().any(|(k, _)| k == "width"))
            .collect();
        // One rejected request at the list endpoint, then the rest of the pages without
        // width. The latch is scoped per (endpoint, tier): the random endpoint probes
        // width once itself (rejected, then retried without it).
        assert_eq!(widths, [true, false, false, true, false]);
        assert_eq!(calls[2].1, vec![("cursor".to_string(), "1".to_string())]);
    }

    #[tokio::test]
    async fn width_is_sent_to_a_current_api_and_a_real_400_still_fails() {
        let calls: Calls = Default::default();
        let client = PhotoApiClient::new(recording(calls.clone(), |_| {
            HttpResponse::json(200, SAMPLE)
        }));
        let q = RandomPhotoQuery {
            width: Some(5120),
            ..Default::default()
        };
        client.fetch_random(&q).await.unwrap();
        client.fetch_random(&q).await.unwrap();
        assert!(!client.width_unsupported());
        assert!(calls
            .lock()
            .iter()
            .all(|(_, q)| q == &vec![("width".to_string(), "5120".to_string())]));

        // A request rejected with and without width is still invalid.
        let client = PhotoApiClient::new(FnTransport(|_: &str, _: &[(&str, &str)]| {
            Ok(HttpResponse::json(400, r#"{"error":"invalid_parameters"}"#))
        }));
        assert!(matches!(
            client.fetch_random(&q).await,
            Err(PhotoApiError::InvalidParameters)
        ));
    }

    #[test]
    fn route_not_found_scan_handles_truncation_decoys_and_multibyte() {
        // Truncated (invalid JSON) prefix: the real key still classifies.
        assert!(is_route_not_found(br#"{"error" : "not_found", "detail":"#));
        // An earlier quoted "error" inside another string value must not shadow the
        // real key that follows it.
        assert!(is_route_not_found(
            br#"{"message":"\"error\" mentioned","error":"not_found""#
        ));
        // An escaped-only mention is not a key.
        assert!(!is_route_not_found(
            br#"{"message":"\"error\": \"not_found\" here"}"#
        ));
        // A different error value does not classify, even with later prose.
        assert!(!is_route_not_found(
            b"{\"error\":\"no_photos\",\"detail\":\"not_found\"}"
        ));
        // Multi-byte chars anywhere in the body must not panic the scanner, and a
        // value that merely CONTAINS `not_found` is not an exact match.
        let mut body = Vec::new();
        body.extend_from_slice(b"{\"error\":\"");
        body.extend_from_slice("\u{00e9}\u{20ac}".repeat(40).as_bytes());
        body.extend_from_slice(b"not_found\"");
        assert!(!is_route_not_found(&body));
        // A nested error key is not the top-level route error.
        assert!(!is_route_not_found(br#"{"detail":{"error":"not_found"}"#));
        // JSON escapes are decoded before comparison (key and value).
        assert!(is_route_not_found(br#"{"err\u006fr":"not\u005ffound""#));
        // The scan reaches the value's closing quote however far past the key it
        // sits (no fixed 256-byte window cut).
        let mut body = Vec::new();
        body.extend_from_slice(b"{\"error\":");
        body.extend(std::iter::repeat(b' ').take(300));
        body.extend_from_slice(b"\"not_found\"");
        assert!(is_route_not_found(&body));
        // EOF-truncated `\u` in a duplicate error value: `\u006` can still
        // complete to 'd' (`\u0064`), so the recorded `not_found` stands.
        assert!(is_route_not_found(
            br#"{"error":"not_found","error":"not_foun\u006"#
        ));
        // …but `\u007x` can never be the needed 'n' (0x6E): the prefix has
        // diverged, so the truncated duplicate clears the recorded value.
        assert!(!is_route_not_found(
            br#"{"error":"not_found","error":"not_fou\u007"#
        ));
        // Trailing garbage after the first root object is ignored: the
        // first classification wins, a planted second object cannot flip it.
        assert!(is_route_not_found(
            br#"{"error":"not_found"} {"error":"other"}"#
        ));
        assert!(!is_route_not_found(
            br#"{"error":"other"} {"error":"not_found"}"#
        ));
        // An invalid `\u` escape in an earlier string must not abort the
        // scanner: the string is skipped leniently and a later top-level
        // error key still classifies.
        assert!(is_route_not_found(
            br#"{"detail":"bad \u00zz escape","error":"not_found""#
        ));
        // A lone backslash at EOF in a duplicate error value diverges the
        // prefix (a pending escape cannot complete to the target), so the
        // recorded earlier `not_found` is cleared.
        assert!(!is_route_not_found(
            br#"{"error":"not_found","error":"not_found\"#
        ));
        // …but a lone backslash whose decoded prefix is a PROPER prefix of
        // the target can still complete via `\uXXXX` (`\u0064` = 'd'), so
        // the recorded earlier `not_found` stands.
        assert!(is_route_not_found(
            br#"{"error":"not_found","error":"not_foun\"#
        ));
        // Garbage token bytes before a string clear root-key position: a
        // planted `"error"` after garbage is not the root's error key.
        assert!(!is_route_not_found(br#"{garbage "error":"not_found"}"#));
        assert!(!is_route_not_found(
            br#"{"x":1,garbage "error":"not_found"}"#
        ));
        // Leading garbage: a later object is never the root.
        assert!(!is_route_not_found(br#"garbage {"error":"not_found"}"#));
        // Leading whitespace before the root object is fine.
        assert!(is_route_not_found(br#"  {"error":"not_found"}"#));
    }

    // --- Slice-97 redirect legs: pure decision rules + a local
    // TcpListener HTTP server exercising the real request loop. ---

    #[test]
    fn redirect_decision_rules() {
        let current = Url::parse("https://photos-api.iantruongphotography.com/v1/photos").unwrap();
        let validate = is_allowed_image_url;
        // Non-redirect statuses never follow, even with a Location.
        for status in [200u16, 204, 400, 404, 500] {
            assert_eq!(
                decide_redirect(&current, status, Some(Ok("/next")), 0, validate)
                    .unwrap()
                    .is_none(),
                true,
                "status {status} must not follow"
            );
        }
        // Redirect status without Location: response returned as-is.
        assert!(decide_redirect(&current, 302, None, 0, validate)
            .unwrap()
            .is_none());
        // Relative and absolute same-host Locations join/follow.
        let next = decide_redirect(&current, 302, Some(Ok("/v1/images/x?y=1")), 0, validate)
            .unwrap()
            .expect("relative hop follows");
        assert_eq!(
            next.as_str(),
            "https://photos-api.iantruongphotography.com/v1/images/x?y=1"
        );
        let next = decide_redirect(
            &current,
            307,
            Some(Ok("https://iantruongphotography.com/album/a")),
            MAX_PHOTO_REDIRECTS - 1,
            validate,
        )
        .unwrap()
        .expect("last allowed hop follows");
        assert_eq!(next.host_str(), Some("iantruongphotography.com"));
        // At the cap the next redirect errors instead of following.
        let err = decide_redirect(
            &current,
            302,
            Some(Ok("/next")),
            MAX_PHOTO_REDIRECTS,
            validate,
        )
        .expect_err("hop beyond the cap is rejected");
        assert!(err.to_string().contains("too many redirects"), "{err}");
        // Off-domain and lookalike hosts are rejected before following.
        for loc in [
            "https://evil.example.com/x",
            "https://iantruongphotography.com.evil.example/x",
            "http://photos-api.iantruongphotography.com/x",
            "//evil.example.com/x",
        ] {
            let err = decide_redirect(&current, 302, Some(Ok(loc)), 0, validate)
                .expect_err("off-domain hop is rejected");
            assert!(
                err.to_string().contains("non-photo-API host"),
                "{loc}: {err}"
            );
        }
        // Invalid header text and unparseable joins are rejected.
        for loc in [Some(Err(())), Some(Ok("http://[invalid"))] {
            let err = decide_redirect(&current, 302, loc, 0, validate)
                .expect_err("invalid location is rejected");
            assert!(
                err.to_string().contains("invalid redirect location"),
                "{err}"
            );
        }
    }

    /// One-shot HTTP server on a local port: answers `expected`
    /// requests from `respond(path) -> (status, Option<Location>, body)`
    /// and records every request target (path + query) it saw.
    fn serve_local(
        expected: usize,
        respond: impl Fn(&str, u16) -> (u16, Option<String>, String) + Send + 'static,
    ) -> (u16, Arc<Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_thread = seen.clone();
        std::thread::spawn(move || {
            for _ in 0..expected {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 8192];
                let mut req = Vec::new();
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            req.extend_from_slice(&buf[..n]);
                            if req.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let text = String::from_utf8_lossy(&req);
                let target = text
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                seen_thread.lock().push(target.clone());
                let (status, location, body) = respond(&target, port);
                let mut resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                if let Some(loc) = location {
                    resp.push_str(&format!("Location: {loc}\r\n"));
                }
                resp.push_str("\r\n");
                resp.push_str(&body);
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (port, seen)
    }

    fn local_validator(url: &str) -> bool {
        url.starts_with("http://127.0.0.1:")
    }

    #[tokio::test]
    async fn validated_get_follows_hops_validating_each_and_queries_first_only() {
        let (port, seen) = serve_local(3, {
            move |path: &str, port: u16| {
                let bare = path.split('?').next().unwrap_or(path);
                match bare {
                    "/start" => (302, Some("/hop1".into()), String::new()),
                    "/hop1" => (
                        302,
                        Some(format!("http://127.0.0.1:{port}/final")),
                        String::new(),
                    ),
                    _ => (200, None, "ok".into()),
                }
            }
        });
        let client = reqwest::Client::new();
        let resp = send_validated_get_validated(
            &client,
            &format!("http://127.0.0.1:{port}/start"),
            &[("a", "1"), ("b", "2")],
            local_validator,
        )
        .await
        .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(resp.text().await.unwrap(), "ok");
        let seen = seen.lock();
        assert_eq!(seen.len(), 3, "every hop requested exactly once: {seen:?}");
        assert!(
            seen[0].contains("a=1") && seen[0].contains("b=2"),
            "query rides the first request: {}",
            seen[0]
        );
        assert!(
            !seen[1].contains("a=1"),
            "query not resent on hop 1: {}",
            seen[1]
        );
        assert!(
            !seen[2].contains("a=1"),
            "query not resent on hop 2: {}",
            seen[2]
        );
    }

    #[tokio::test]
    async fn validated_get_stops_at_max_redirects() {
        let (port, seen) = serve_local(MAX_PHOTO_REDIRECTS + 1, |_path: &str, _port: u16| {
            (302, Some("/loop".into()), String::new())
        });
        let client = reqwest::Client::new();
        let err = send_validated_get_validated(
            &client,
            &format!("http://127.0.0.1:{port}/loop"),
            &[],
            local_validator,
        )
        .await
        .expect_err("redirect loop must be rejected at the cap");
        assert!(err.to_string().contains("too many redirects"), "{err}");
        assert_eq!(
            seen.lock().len(),
            MAX_PHOTO_REDIRECTS + 1,
            "initial request plus the cap-many follows, then refusal"
        );
    }

    #[tokio::test]
    async fn validated_get_never_requests_off_domain_hop() {
        let (port, seen) = serve_local(1, |_path: &str, _port: u16| {
            (
                302,
                Some("http://evil.example.com/steal".into()),
                String::new(),
            )
        });
        let client = reqwest::Client::new();
        let err = send_validated_get_validated(
            &client,
            &format!("http://127.0.0.1:{port}/start"),
            &[],
            local_validator,
        )
        .await
        .expect_err("off-domain hop must be rejected");
        assert!(err.to_string().contains("non-photo-API host"), "{err}");
        assert_eq!(seen.lock().len(), 1, "off-domain hop was never requested");
    }
}
