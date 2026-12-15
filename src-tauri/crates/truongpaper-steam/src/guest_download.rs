//! GGNetwork's public Workshop delivery flow. The provider receives the public
//! item URL, and its download page selects a GGNetwork CDN using an opaque key.
use crate::WALLPAPER_ENGINE_APP_ID;
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant},
};
use tokio::io::AsyncWriteExt;
use url::Url;
use zip::ZipArchive;

const LOOKUP: &str = "https://api.ggntw.com/steam.request";
/// GGNetwork's file servers, as listed by its own download page, tried in order. One that is
/// down or slow to answer (hk-cdn timed out in November 2026) is skipped for the next.
const CDNS: &[&str] = &[
    "https://cdn.ggntw.com/",
    "https://hk-cdn.ggntw.com/",
    "https://cdn.ggntw.ru/",
];
/// How long a file server gets to start answering before the next one is tried.
const CDN_ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
/// The archive download may take as long as the connection needs; it only fails when no data
/// arrives for [`CDN_IDLE_TIMEOUT`]. (reqwest's request timeout covers the whole body, so it
/// is set far out instead of replacing the client's short default.)
const CDN_BODY_TIMEOUT: Duration = Duration::from_secs(12 * 60 * 60);
const CDN_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ARCHIVE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 12_000;
const MAX_PROJECT_BYTES: u64 = 1024 * 1024;

/// Typed size-cap failure: a mirror whose archive exceeds [`MAX_ARCHIVE_BYTES`]
/// is mirror-local (another server may serve a different/smaller payload), so
/// the caller distinguishes it by TYPE (`downcast_ref`) instead of matching on
/// the human-readable message text, which wording changes would silently break.
#[derive(Debug)]
struct ArchiveTooLarge;

impl std::fmt::Display for ArchiveTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This wallpaper exceeds the 2 GiB guest download limit.")
    }
}

impl std::error::Error for ArchiveTooLarge {}

fn archive_too_large() -> anyhow::Error {
    anyhow::Error::new(ArchiveTooLarge)
}

#[derive(Deserialize)]
struct ProviderReply {
    result: u32,
    id: Option<String>,
    game: Option<String>,
    status: Option<String>,
    url: Option<String>,
}

/// The download on every file server, in [`CDNS`] order.
fn cdn_urls(reply: ProviderReply, id: &str) -> Result<Vec<Url>> {
    let key = download_key(reply, id)?;
    CDNS.iter()
        .map(|base| Ok(Url::parse(base)?.join(&key)?))
        .collect()
}

#[cfg(test)]
fn cdn_url(reply: ProviderReply, id: &str) -> Result<Url> {
    Ok(cdn_urls(reply, id)?.remove(0))
}

fn download_key(reply: ProviderReply, id: &str) -> Result<String> {
    if reply.result == 10 {
        bail!("GGNetwork requires its own account for this wallpaper. Try Steam for this item.");
    }
    ensure!(
        reply.result == 1 && reply.status.as_deref() == Some("1"),
        "GGNetwork does not have a guest download ready for this wallpaper."
    );
    // Compare canonical ids on both sides: the provider echoes the id it received,
    // and callers may hand us a leading-zero spelling of the same item.
    let canonical = crate::workshop_id::normalize_workshop_id(id);
    ensure!(
        canonical.is_some()
            && reply
                .id
                .as_deref()
                .and_then(crate::workshop_id::normalize_workshop_id)
                == canonical
            && reply.game.as_deref() == Some(WALLPAPER_ENGINE_APP_ID.to_string().as_str()),
        "GGNetwork returned a different Workshop item."
    );
    let page = reply
        .url
        .and_then(|value| Url::parse(&value).ok())
        .context("GGNetwork did not provide a valid download link.")?;
    ensure!(
        page.scheme() == "https"
            && page.host_str() == Some("ggntw.com")
            && page.port().is_none()
            && page.username().is_empty()
            && page.password().is_none()
            && page.query().is_none()
            && page.fragment().is_none(),
        "GGNetwork returned an unexpected download address."
    );
    let key = page
        .path()
        .strip_prefix("/download/")
        .context("GGNetwork returned an unexpected download page.")?;
    ensure!(
        (16..=512).contains(&key.len())
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
        "GGNetwork returned an invalid download key."
    );
    Ok(key.to_string())
}

fn guest_client(timeout: Duration) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("TruongPaper/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(timeout)
        .build()?)
}

/// Whether GGNetwork can serve an item to guests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GuestAvailability {
    Available,
    Unavailable,
    Unknown,
}

/// Most ids accepted by one availability check.
pub const MAX_AVAILABILITY_IDS: usize = 30;
const AVAILABILITY_TTL: Duration = Duration::from_secs(10 * 60);
const UNKNOWN_TTL: Duration = Duration::from_secs(60);
const PROBE_CONCURRENCY: usize = 4;

type AvailabilityCache = HashMap<String, (Instant, GuestAvailability)>;

/// Evicts every TTL-expired entry (swept on insert so expired
/// verdicts for ids nobody asks about again cannot accumulate for
/// the life of the process).
fn evict_expired_availability(cache: &mut AvailabilityCache) {
    cache.retain(|_, (at, value)| {
        let ttl = if *value == GuestAvailability::Unknown {
            UNKNOWN_TTL
        } else {
            AVAILABILITY_TTL
        };
        at.elapsed() < ttl
    });
}

fn availability_cache() -> &'static parking_lot::Mutex<AvailabilityCache> {
    static CACHE: OnceLock<parking_lot::Mutex<AvailabilityCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn classify(reply: ProviderReply, id: &str) -> GuestAvailability {
    if reply.result == 10 {
        return GuestAvailability::Unavailable;
    }
    if reply.result == 1 && reply.status.as_deref() == Some("1") {
        // The provider says the item is ready: a malformed/mismatched reply is *unknown*
        // (short cache), not a definitive "unavailable" (long cache).
        if download_key(reply, id).is_ok() {
            GuestAvailability::Available
        } else {
            GuestAvailability::Unknown
        }
    } else if reply.result == 1 {
        GuestAvailability::Unavailable
    } else {
        GuestAvailability::Unknown
    }
}

/// One shared guest-download id rule: the Workshop id normalizer itself (6-12
/// significant digits, leading zeros stripped, all-zero rejected), not a
/// pre-normalization length/digit approximation that would admit `00000000001`.
fn valid_guest_id(id: &str) -> bool {
    crate::workshop_id::normalize_workshop_id(id).is_some()
}

/// One cheap lookup request (no download), 8 s timeout, 64 KiB body cap.
async fn probe(client: &reqwest::Client, id: &str) -> GuestAvailability {
    // Canonicalize once at entry: probe URL, provider comparison, and cache keys all
    // use the canonical spelling (never the caller's raw, possibly zero-padded, id).
    let canonical = match crate::workshop_id::normalize_workshop_id(id) {
        Some(c) => c,
        None => return GuestAvailability::Unknown,
    };
    let id = canonical.as_str();
    let workshop_url = format!("https://steamcommunity.com/sharedfiles/filedetails/?id={id}");
    let Ok(mut resp) = client
        .post(LOOKUP)
        .header(reqwest::header::ORIGIN, "https://ggntw.com")
        .json(&serde_json::json!({ "url": workshop_url }))
        .send()
        .await
    else {
        return GuestAvailability::Unknown;
    };
    if !resp.status().is_success() {
        return GuestAvailability::Unknown;
    }
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        if body.len() + chunk.len() > 64 * 1024 {
            return GuestAvailability::Unknown;
        }
        body.extend_from_slice(&chunk);
    }
    match serde_json::from_slice::<ProviderReply>(&body) {
        Ok(reply) => classify(reply, id),
        Err(_) => GuestAvailability::Unknown,
    }
}

/// Checks up to [`MAX_AVAILABILITY_IDS`] distinct Workshop ids. Results are cached for ten
/// minutes (one minute for `Unknown`) and at most four lookups run at once. Invalid ids are
/// reported as `Unknown`.
pub async fn guest_availability(ids: &[String]) -> Result<HashMap<String, GuestAvailability>> {
    ensure!(
        ids.len() <= MAX_AVAILABILITY_IDS,
        "Check at most {MAX_AVAILABILITY_IDS} wallpapers at a time."
    );
    // Keys in the result map are the caller's own id spellings, but dedupe, cache
    // keys, and probe URLs all use the canonical id (one entry per distinct item,
    // however many zero-padded spellings were passed in).
    let mut out = HashMap::new();
    let mut todo: Vec<String> = Vec::new();
    let mut originals_by_canonical: HashMap<String, Vec<String>> = HashMap::new();
    {
        let cache = availability_cache().lock();
        for id in ids {
            let Some(canonical) = crate::workshop_id::normalize_workshop_id(id) else {
                out.insert(id.clone(), GuestAvailability::Unknown);
                continue;
            };
            let originals = originals_by_canonical.entry(canonical.clone()).or_default();
            if originals.contains(id) {
                continue;
            }
            originals.push(id.clone());
            if todo.contains(&canonical) || out.contains_key(id) {
                continue;
            }
            if let Some((at, value)) = cache.get(&canonical) {
                let ttl = if *value == GuestAvailability::Unknown {
                    UNKNOWN_TTL
                } else {
                    AVAILABILITY_TTL
                };
                if at.elapsed() < ttl {
                    out.insert(id.clone(), *value);
                    continue;
                }
            }
            todo.push(canonical);
        }
    }
    if todo.is_empty() {
        return Ok(out);
    }
    let client = guest_client(Duration::from_secs(8))?;
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(PROBE_CONCURRENCY));
    let mut set = tokio::task::JoinSet::new();
    // Task id -> canonical id, so a panicked/cancelled probe can be
    // attributed to its id (`JoinError::id`) and reported `Unknown`
    // for every caller spelling of it instead of silently vanishing
    // from the result map.
    let mut canonical_by_task: HashMap<tokio::task::Id, String> = HashMap::new();
    for id in todo {
        let (client, gate) = (client.clone(), gate.clone());
        let task_canonical = id.clone();
        let handle = set.spawn(async move {
            let _permit = gate.acquire_owned().await;
            let value = probe(&client, &id).await;
            (id, value)
        });
        canonical_by_task.insert(handle.id(), task_canonical);
    }
    // A panicked probe task (`JoinError`) must not end the loop: the old
    // `while let Some(Ok(..))` pattern stopped collecting entirely (and
    // dropping the JoinSet aborted the rest), losing every remaining
    // result. Log, record the failed id as `Unknown` (every spelling,
    // cached like any other verdict), and keep collecting the rest.
    while let Some(joined) = set.join_next().await {
        let (id, value) = match joined {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!("guest availability probe task failed: {err}");
                let Some(failed_id) = canonical_by_task.get(&err.id()).cloned() else {
                    continue;
                };
                let value = GuestAvailability::Unknown;
                {
                    let mut cache = availability_cache().lock();
                    evict_expired_availability(&mut cache);
                    cache.insert(failed_id.clone(), (Instant::now(), value));
                }
                if let Some(originals) = originals_by_canonical.get(&failed_id) {
                    for original in originals {
                        out.insert(original.clone(), value);
                    }
                } else {
                    out.insert(failed_id, value);
                }
                continue;
            }
        };
        {
            let mut cache = availability_cache().lock();
            evict_expired_availability(&mut cache);
            cache.insert(id.clone(), (Instant::now(), value));
        }
        if let Some(originals) = originals_by_canonical.get(&id) {
            for original in originals {
                out.insert(original.clone(), value);
            }
        } else {
            out.insert(id, value);
        }
    }
    Ok(out)
}

/// Redacts the opaque download key from CDN error text before it reaches
/// logs or the user-facing `last_error`: reqwest's error rendering embeds
/// the full request URL (`https://cdn.ggntw.com/<key>`), and the key is a
/// credential-equivalent token for this download. Replaces the full URL,
/// its query string, and the bare key path segment wherever they appear.
fn redact_cdn_error(text: &str, url: &Url) -> String {
    let mut out = text.to_string();
    out = out.replace(url.as_str(), "<redacted>");
    if let Some(query) = url.query() {
        if !query.is_empty() {
            out = out.replace(query, "<redacted>");
        }
    }
    if let Some(key) = url.path().strip_prefix('/') {
        if !key.is_empty() {
            out = out.replace(key, "<redacted>");
        }
    }
    out
}

/// One full CDN attempt: headers within [`CDN_ANSWER_TIMEOUT`], then the body streamed to
/// `archive_path` (truncated first) with idle timeout and cancellation checks.
async fn download_from_cdn<F: Fn(f32) + Sync>(
    client: &reqwest::Client,
    url: &Url,
    archive_path: &Path,
    cancelled: &std::sync::atomic::AtomicBool,
    on_progress: &F,
) -> Result<()> {
    let host = url.host_str().unwrap_or_default();
    let request = client.get(url.clone()).timeout(CDN_BODY_TIMEOUT).send();
    let mut response = match tokio::time::timeout(CDN_ANSWER_TIMEOUT, request).await {
        Ok(Ok(resp)) if resp.status().is_success() => resp,
        Ok(Ok(resp)) => bail!("GGNetwork server {host} answered {}", resp.status()),
        Ok(Err(err)) => bail!(
            "GGNetwork server {host}: {}",
            redact_cdn_error(&err.to_string(), url)
        ),
        Err(_) => bail!("GGNetwork server {host} did not answer in time"),
    };
    let expected = response.content_length();
    if expected.is_some_and(|size| size > MAX_ARCHIVE_BYTES) {
        return Err(archive_too_large());
    }
    let mut file = tokio::fs::File::create(archive_path).await?;
    let mut received = 0u64;
    let mut last_report = 0.0;
    // No PK-at-0 magic gate here: prepended archives (junk/SFX prefix before
    // the first local header) are valid ZIPs zip 9.5 opens via its
    // EOCD-derived archive offset. The local-header magic is instead
    // verified at that derived offset in `validate_archive`; a non-ZIP 200
    // (error page) is rejected there and still falls through to the next
    // mirror. The size cap + idle timeout bound a bogus body's cost.
    while let Some(chunk) = tokio::time::timeout(CDN_IDLE_TIMEOUT, response.chunk())
        .await
        .map_err(|_| anyhow::anyhow!("The GGNetwork download stopped responding."))?
        .map_err(|_| anyhow::anyhow!("The GGNetwork download was interrupted."))?
    {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("Download cancelled.");
        }
        received += chunk.len() as u64;
        if received > MAX_ARCHIVE_BYTES {
            return Err(archive_too_large());
        }
        file.write_all(&chunk).await?;
        if let Some(total) = expected.filter(|size| *size > 0) {
            let progress = 95.0 * (received as f64 / total as f64) as f32;
            if progress >= last_report + 1.0 {
                on_progress(progress.min(95.0));
                last_report = progress;
            }
        }
    }
    file.flush().await?;
    drop(file);
    ensure!(
        expected.is_none_or(|total| total == received),
        "The GGNetwork download was incomplete."
    );
    ensure!(
        received >= 4,
        "GGNetwork server {host} did not return a ZIP archive."
    );
    Ok(())
}

/// Downloads into private staging and installs only a complete wallpaper project.
pub async fn download_guest_workshop(
    id: &str,
    destination: &Path,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    on_progress: impl Fn(f32) + Sync,
) -> Result<()> {
    ensure!(valid_guest_id(id), "Invalid Workshop ID");
    // Canonicalize once at entry: the lookup URL and the provider-id comparison
    // below both use this spelling, never the caller's raw (zero-padded) id.
    let canonical = crate::workshop_id::normalize_workshop_id(id)
        .ok_or_else(|| anyhow::anyhow!("Invalid Workshop ID"))?;
    let id = canonical.as_str();
    let client = guest_client(Duration::from_secs(30))?;
    let workshop_url = format!("https://steamcommunity.com/sharedfiles/filedetails/?id={id}");
    let mut lookup = client
        .post(LOOKUP)
        .header(reqwest::header::ORIGIN, "https://ggntw.com")
        .json(&serde_json::json!({ "url": workshop_url }))
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Could not reach GGNetwork."))?;
    ensure!(
        lookup.status().is_success(),
        "GGNetwork could not check this wallpaper."
    );
    let mut json = Vec::new();
    while let Some(chunk) = lookup
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("GGNetwork's response was interrupted."))?
    {
        ensure!(
            !cancelled.load(std::sync::atomic::Ordering::Relaxed),
            "Download cancelled."
        );
        ensure!(
            json.len() + chunk.len() <= 64 * 1024,
            "GGNetwork returned an oversized response."
        );
        json.extend_from_slice(&chunk);
    }
    let reply =
        serde_json::from_slice(&json).context("GGNetwork returned an unreadable response.")?;
    let urls = cdn_urls(reply, id)?;

    let root = destination
        .parent()
        .context("Missing Workshop library folder")?;
    tokio::fs::create_dir_all(root).await?;
    let staging = tempfile::Builder::new()
        .prefix(".guest-")
        .tempdir_in(root)?;
    let archive_path = staging.path().join("wallpaper.zip");
    // Each CDN attempt is fully restartable: successful headers alone do not commit to that
    // server — an idle/interrupted/incomplete body falls through to the next server with the
    // archive truncated and progress state reset.
    let mut downloaded = false;
    let mut project_found: Option<PathBuf> = None;
    let mut last_error = String::new();
    for url in &urls {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("Download cancelled.");
        }
        match download_from_cdn(&client, url, &archive_path, &cancelled, &on_progress).await {
            Ok(()) => {
                // Content-Length is not acceptance: parse the central
                // directory and CRC-sample entries first, so a truncated/corrupt
                // archive falls through to the next mirror instead of failing at
                // unpack with healthy mirrors untried.
                let validate_path = archive_path.clone();
                let validate_cancelled = std::sync::Arc::clone(&cancelled);
                match tokio::task::spawn_blocking(move || {
                    validate_archive(&validate_path, &validate_cancelled)
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        last_error = format!("corrupt archive: {err}");
                        tracing::warn!(
                            "GGNetwork server {} returned a corrupt archive: {err}; trying the next server",
                            url.host_str().unwrap_or_default()
                        );
                        continue;
                    }
                    Err(join_err) => {
                        last_error = format!("archive validation failed: {join_err}");
                        tracing::warn!(
                            "GGNetwork server {} archive validation did not finish: {join_err}; trying the next server",
                            url.host_str().unwrap_or_default()
                        );
                        continue;
                    }
                }
                // Unsampled corruption can still surface only at unpack: run the
                // unpack + project check INSIDE the mirror loop so that failure
                // also falls through to the next mirror (with a clean extraction
                // dir) instead of aborting with healthy mirrors untried.
                let unpack_path = archive_path.clone();
                let extracted = staging.path().join("unpacked");
                let unpack_cancelled = std::sync::Arc::clone(&cancelled);
                let unpacked = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
                    if unpack_cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                        bail!("Download cancelled.");
                    }
                    clear_extracted_dir(&extracted)?;
                    unpack_archive(&unpack_path, &extracted, &unpack_cancelled)?;
                    find_project(&extracted)
                })
                .await;
                match unpacked {
                    Ok(Ok(project)) => {
                        project_found = Some(project);
                        downloaded = true;
                        break;
                    }
                    Ok(Err(err)) => {
                        last_error = format!("corrupt archive: {err}");
                        tracing::warn!(
                            "GGNetwork server {} archive failed to unpack: {err}; trying the next server",
                            url.host_str().unwrap_or_default()
                        );
                    }
                    Err(join_err) => {
                        last_error = format!("archive unpack failed: {join_err}");
                        tracing::warn!(
                            "GGNetwork server {} archive unpack did not finish: {join_err}; trying the next server",
                            url.host_str().unwrap_or_default()
                        );
                    }
                }
            }
            Err(err) => {
                // Strip the download key from the surfaced error too
                // (the `download_from_cdn` bail already redacts its
                // reqwest error; this covers any other error shape and
                // keeps `last_error` key-free in every case).
                last_error = redact_cdn_error(&err.to_string(), url);
                // Typed size-cap failure: mirror-local oversize is NOT fatal here —
                // another mirror may serve a smaller payload. (It only surfaces as
                // the final error when every mirror was oversize.)
                if err.downcast_ref::<ArchiveTooLarge>().is_some() {
                    tracing::warn!(
                        "GGNetwork server {}: archive too large; trying the next server",
                        url.host_str().unwrap_or_default()
                    );
                    continue;
                }
                tracing::warn!(
                    "GGNetwork server {}: {}; trying the next server",
                    url.host_str().unwrap_or_default(),
                    redact_cdn_error(&err.to_string(), url)
                );
            }
        }
    }
    // A cancel that lands during the LAST mirror (download, validate or
    // unpack) never reaches the loop-top check above: its failure is
    // recorded as that mirror's `last_error` (corrupt/unpack/cancelled
    // text) and the loop simply ends. Surface the cancellation as such —
    // not as "no server could deliver" — with the same wording every
    // other cancel checkpoint in this fn bails with.
    ensure!(
        !cancelled.load(std::sync::atomic::Ordering::Relaxed),
        "Download cancelled."
    );
    ensure!(
        downloaded,
        "None of GGNetwork's file servers could deliver this wallpaper. Try again later or use Steam. ({last_error})"
    );
    on_progress(95.0);

    let destination = destination.to_owned();
    let project = project_found.expect("downloaded implies a validated project path");
    tokio::task::spawn_blocking(move || {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("Download cancelled.");
        }
        install_project(staging, &project, &destination)
    })
    .await?
}

/// Port of the zip crate's `is_windows_reserved_device_name` (its
/// `path.rs`): mirrors Win32 device-name interception exactly — the
/// stem is the component up to the first `.`/`:` with trailing spaces
/// and dots trimmed (Win32 strips them, so `CON .txt`/`COM1 .dat`/
/// `con...txt` are devices), matched case-insensitively against
/// CON/PRN/AUX/NUL/CONIN$/CONOUT$/CLOCK$/CONFIG$ and COM/LPT with a
/// single digit 1-9 or superscript ¹²³⁴⁵⁶⁷⁸⁹ suffix.
fn is_windows_reserved_device_name(name: &str) -> bool {
    // Full DOS fold FIRST (shared `fold_dos_char`, mirroring
    // local_import's reserved-stem check): fullwidth letters/digits
    // (`ＣＯＭ１`), circled/subscript digits (`COM①`, `COM₁`),
    // mathematical alphanumerics, and dot/colon/space skeletons all
    // fold to their ASCII forms before the stem split/match, so no
    // spelling of a device name slips past on a layer that folds.
    let folded: String = name
        .chars()
        .map(truongpaper_we_formats::fold_dos_char)
        .collect();
    let name = folded.as_str();
    let Some(stem) = name.split(['.', ':']).next() else {
        return false;
    };
    if stem.len() < 3 {
        return false;
    }
    let stem = stem.trim_end_matches([' ', '.']);
    if stem.len() < 3 || stem.len() > 7 {
        return false;
    }
    let stem = stem.to_ascii_uppercase();

    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$" | "CONFIG$"
    ) {
        return true;
    }

    if stem.len() >= 4 && stem.is_char_boundary(3) {
        let (prefix, rest) = stem.split_at(3);
        if matches!(prefix, "COM" | "LPT") {
            let mut chars = rest.chars();
            if let Some(c) = chars.next() {
                if chars.next().is_none() && matches!(c, '1'..='9' | '¹' | '²' | '³' | '⁴'..='⁹')
                {
                    return true;
                }
            }
        }
    }

    false
}

fn safe_relative(path: &Path) -> bool {
    // A leading `./` (CurDir components, e.g. a project.json preview or
    // file of `./images/preview.jpg`) is dropped: it cannot escape the
    // root, and rejecting it failed every mirror for valid wallpapers.
    // The remainder must be non-empty and all-Normal (containment
    // unchanged: no Parent/Root/Prefix anywhere).
    let mut normals = 0usize;
    !path.as_os_str().is_empty()
        && path.components().all(|component| {
            if matches!(component, Component::CurDir) {
                return true;
            }
            normals += 1;
            let Component::Normal(name) = component else {
                return false;
            };
            let Some(name) = name.to_str() else {
                return false;
            };
            // Judge the DOS-folded spelling (full `fold_dos_char`):
            // trailing-junk (folded dot/space skeletons), illegal
            // characters (fullwidth `：`/`＼`/`？` fold to ASCII
            // `:`/`\`/`?`), folded separators (fullwidth solidus folds
            // to `/`, a separator to every folding layer), and the
            // reserved-device check below all see the same folded
            // name local_import/VFS judge — the extraction itself
            // still uses the original, unfolded path.
            let folded: String = name
                .chars()
                .map(truongpaper_we_formats::fold_dos_char)
                .collect();
            // Raw control characters stay rejected even though the
            // fold maps the whitespace ones (tab/VT/FF/NEL/…) to ' '.
            if name.chars().any(|c| c.is_control()) {
                return false;
            }
            if folded.ends_with(['.', ' '])
                || folded.chars().any(|c| {
                    c.is_control()
                        || matches!(c, '/' | '\\' | ':' | '*' | '?' | '<' | '>' | '|' | '"')
                })
            {
                return false;
            }
            !is_windows_reserved_device_name(&folded)
        })
        && normals > 0
}

/// Total-entry count and archive offset from the ZIP End-of-Central-Directory
/// record, read from the file tail before `ZipArchive::new` walks the whole
/// central directory: the caller can then check [`MAX_ENTRIES`] against this
/// count first, and verify the local-header magic at the EOCD-derived
/// archive offset (prepended archives do not start at byte 0). Returns
/// `(count, archive_offset)` for the candidate zip 9.5 would select; `None`
/// when no EOCD is found (or a ZIP64 sentinel carries no usable ZIP64 record,
/// where the post-parse check in [`unpack_archive`] still applies).
///
/// Candidates are scanned backwards in a single pass and validated the way the
/// zip crate (9.5) validates them: relaxed comment-end check,
/// disk-number/count consistency, then its stage-A selection (plain: abutting
/// or first CDFH; ZIP64: optimistic/first record passing the locator/record
/// agreement + CD-fit checks) — a signature planted inside the archive comment
/// must pass all of that to shadow the real record. Plain candidates
/// additionally pass a CD count-walk (the declared number of CDFH records
/// fitting within the EOCD position; zip accepts a non-abutting walk end).
/// ZIP64 candidates return their declared total stage-A style, with NO walk:
/// callers reject an over-[`MAX_ENTRIES`] total before `ZipArchive::new`
/// walks anything. Repeated CDFH scans/walks across candidates are memoised
/// (like zip's `MagicPositionCache`), the candidate count is bounded, and
/// `cancelled` is polled per candidate. The ZIP64 sentinels are resolved
/// through the ZIP64 EOCD locator (the 20 bytes immediately before the EOCD)
/// to the ZIP64 record, whose 8-byte total-entries field is the count.
/// Reads `n` bytes at `offset`, or `None` on any short read.
fn read_span(file: &mut File, offset: u64, n: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; n];
    file.seek(SeekFrom::Start(offset)).ok()?;
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// A handle for [`read_span_at`] clones: on Windows a SEPARATE file
/// object opened (by final path) with `FILE_FLAG_OVERLAPPED`, because
/// `try_clone`/`DuplicateHandle` of a plain `File` shares the kernel
/// file object — and a plain handle was not opened overlapped, so an
/// `OVERLAPPED` offset handed to `ReadFile` on it is ignored (the
/// read would use and move the shared cursor, corrupting the scan).
/// On other platforms a plain clone suffices (`read_at` there is
/// position-independent on Unix; the fallback branch seeks+reads its
/// own clone).
#[cfg(windows)]
fn read_span_clone(file: &File) -> Option<File> {
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
    extern "system" {
        fn GetFinalPathNameByHandleW(
            h_file: *mut c_void,
            lpsz_file_path: *mut u16,
            cch_file_path: u32,
            dw_flags: u32,
        ) -> u32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
    }
    const INVALID_HANDLE_VALUE: isize = -1;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const FILE_FLAG_RANDOM_ACCESS: u32 = 0x0800_0000;
    let handle = file.as_raw_handle();
    let mut buf = vec![0u16; 512];
    let path_len = loop {
        // SAFETY: `handle` is the caller's live file handle; the
        // buffer is writable for `buf.len()` u16s.
        let len =
            unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0) };
        if len == 0 {
            return None;
        }
        if (len as usize) < buf.len() {
            break len as usize;
        }
        if len as usize > 32_760 {
            return None;
        }
        buf.resize(len as usize + 1, 0);
    };
    buf.truncate(path_len);
    buf.push(0);
    // SAFETY: `buf` is a NUL-terminated wide path naming the same
    // file; the returned handle owns a fresh (overlapped) file
    // object for it, wrapped below for the call's lifetime.
    let raw = unsafe {
        CreateFileW(
            buf.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | FILE_FLAG_RANDOM_ACCESS,
            std::ptr::null_mut(),
        )
    };
    if raw.is_null() || raw as isize == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: `raw` is a valid handle just created above, owned here.
    Some(unsafe { File::from_raw_handle(raw) })
}

#[cfg(not(windows))]
fn read_span_clone(file: &File) -> Option<File> {
    file.try_clone().ok()
}

/// One position-independent read on Windows via overlapped I/O: a fresh
/// auto-reset event plus an `OVERLAPPED` carrying the EXPLICIT byte
/// offset are created per call and handed to `ReadFile` on an
/// overlapped-opened handle (see [`read_span_clone`]: the separate
/// `FILE_FLAG_OVERLAPPED` clone `read_span_at` callers pass in), so
/// the read starts at `offset` without ever moving the (shared) file
/// position of the scanning handle — only the per-call overlapped
/// offset makes the read position-independent on a handle opened
/// overlapped (passing `OVERLAPPED` to a synchronous handle ignores
/// the offset). `ERROR_IO_PENDING` is completed through
/// `GetOverlappedResult`. Returns the number of bytes read (0 at
/// EOF); `None` on any failure.
#[cfg(windows)]
fn seek_read_at_overlapped(file: &File, buf: &mut [u8], offset: u64) -> Option<usize> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle as _;
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut c_void,
    }
    extern "system" {
        fn CreateEventW(
            lp_event_attributes: *const c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        fn ReadFile(
            h_file: *mut c_void,
            lp_buffer: *mut c_void,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn GetOverlappedResult(
            h_file: *mut c_void,
            lp_overlapped: *mut Overlapped,
            lp_number_of_bytes_transferred: *mut u32,
            b_wait: i32,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }
    const INVALID_HANDLE_VALUE: isize = -1;
    const ERROR_IO_PENDING: i32 = 997;
    if buf.len() > u32::MAX as usize {
        return None;
    }
    // The caller passes an overlapped-opened clone (see
    // `read_span_clone`); use its handle directly — this call is
    // synchronous (pending I/O is waited out below) and the offset is
    // explicit, so no clone is needed here.
    let handle = file.as_raw_handle();
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    if event.is_null() || event as isize == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut overlapped = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: offset as u32,
        offset_high: (offset >> 32) as u32,
        h_event: event,
    };
    let mut bytes_read: u32 = 0;
    // SAFETY: the caller's overlapped handle stays alive until this
    // call returns; `ReadFile` writes at most `buf.len()` bytes into
    // `buf` and reports the count through `bytes_read`.
    let ok = unsafe {
        ReadFile(
            handle,
            buf.as_mut_ptr() as *mut c_void,
            buf.len() as u32,
            &mut bytes_read,
            &mut overlapped,
        )
    };
    let result = if ok != 0 {
        Some(bytes_read as usize)
    } else if std::io::Error::last_os_error().raw_os_error() == Some(ERROR_IO_PENDING) {
        // SAFETY: `overlapped` still describes the pending transfer on
        // `event`; waiting completion reports the transferred count.
        let waited = unsafe { GetOverlappedResult(handle, &mut overlapped, &mut bytes_read, 1) };
        if waited != 0 {
            Some(bytes_read as usize)
        } else {
            None
        }
    } else {
        None
    };
    // SAFETY: `event` was created above and is closed exactly once here.
    unsafe {
        CloseHandle(event);
    }
    result
}

/// Offset reads (`pread`) that never move the shared file position:
/// candidate ZIP64 record reads run INSIDE a sig scan over the same file,
/// and a cloned handle shares the file offset on Unix/Windows, so a
/// seek+read on the clone would corrupt the scan's sequential position.
/// Callers pass a [`read_span_clone`] handle (on Windows a separate
/// `FILE_FLAG_OVERLAPPED` file object; a plain clone's overlapped
/// offset would be ignored). `None` on any short read.
fn read_span_at(file: &File, offset: u64, n: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; n];
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt as _;
        let mut filled = 0usize;
        while filled < n {
            let read = file
                .read_at(&mut buf[filled..], offset + filled as u64)
                .ok()?;
            if read == 0 {
                return None;
            }
            filled += read;
        }
    }
    #[cfg(windows)]
    {
        // Position-independent overlapped reads (see
        // `seek_read_at_overlapped`): a shared-cursor seek+read — on the
        // original handle or a clone, which shares the kernel cursor —
        // would corrupt the enclosing sig scan's sequential position.
        let mut filled = 0usize;
        while filled < n {
            let read = seek_read_at_overlapped(file, &mut buf[filled..], offset + filled as u64)?;
            if read == 0 {
                return None;
            }
            filled += read;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let mut clone = file.try_clone().ok()?;
        clone.seek(SeekFrom::Start(offset)).ok()?;
        clone.read_exact(&mut buf).ok()?;
    }
    Some(buf)
}

/// Chunked forward scan of `[start, end)` for `sig`, invoking `on_hit` for each
/// absolute offset in ascending order until it returns `false` (early stop) or the
/// range is exhausted. The range bounds the work (it is always inside the file, so
/// a hostile candidate can make the scan read at most the archive itself, streamed
/// in 64 KiB chunks — never a fixed 16 MiB window that misses a far-off record).
/// Used to locate the first CDFH / every ZIP64 record candidate the way the zip
/// crate's finder does.
fn scan_sigs_in_range(
    file: &mut File,
    start: u64,
    end: u64,
    sig: &[u8; 4],
    cancelled: &std::sync::atomic::AtomicBool,
    on_hit: &mut dyn FnMut(u64) -> bool,
) -> bool {
    if end.saturating_sub(start) < 4 {
        return false;
    }
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut found_any = false;
    // `carry_start` is the absolute offset of `carry[0]` (the last ≤3 bytes of the
    // previous buffer, kept so a signature split across chunk boundaries is found).
    let mut carry_start = start;
    let mut carry: Vec<u8> = Vec::new();
    let mut remaining = end - start;
    let mut chunk = [0u8; 64 * 1024];
    while remaining > 0 {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return found_any;
        }
        let want = remaining.min(chunk.len() as u64) as usize;
        let Ok(n) = file.read(&mut chunk[..want]) else {
            break;
        };
        if n == 0 {
            break;
        }
        let mut buf = std::mem::take(&mut carry);
        buf.extend_from_slice(&chunk[..n]);
        for pos in buf
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == sig)
            .map(|(p, _)| p)
        {
            found_any = true;
            if !on_hit(carry_start + pos as u64) {
                return found_any;
            }
        }
        let keep = 3.min(buf.len());
        carry_start += (buf.len() - keep) as u64;
        carry = buf[buf.len() - keep..].to_vec();
        remaining -= n as u64;
    }
    found_any
}

/// First `sig` hit in `[start, end)`, if any (early-stop scan).
fn find_first_sig_in_range(
    file: &mut File,
    start: u64,
    end: u64,
    sig: &[u8; 4],
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<u64> {
    let mut found = None;
    scan_sigs_in_range(file, start, end, sig, cancelled, &mut |pos| {
        found = Some(pos);
        false
    });
    found
}

/// Extra-field subfield parse mirroring the zip crate's walk
/// (`ExtraFields::parse` over the central extra field): subfields are
/// `id(2) len(2) data(len)`; a subfield whose declared data overruns the
/// extra field, a KNOWN field id truncated before its length, or a ZIP64
/// field too short for its sentinel sizes/offsets rejects the record.
/// A single trailing padding byte (or a trailing unknown id with no
/// length) is tolerated exactly as zip tolerates it. `header` is the
/// 46-byte CDFH the extra field belongs to.
fn cd_extra_fields_valid(extra: &[u8], header: &[u8; 46]) -> bool {
    // Field ids zip 9.5 treats as known (UsedExtraField).
    const KNOWN_IDS: [u16; 8] = [
        0x0001, 0x000a, 0x5455, 0x6375, 0x7075, 0x9901, 0xa11e, 0xd935,
    ];
    let u32_at = |at: usize| {
        u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    let mut i = 0usize;
    while i < extra.len() {
        let remaining = extra.len() - i;
        if remaining < 4 {
            // Trailing remainder too short for a subfield header: a single
            // padding byte is tolerated (as zip tolerates it), and a
            // trailing UNKNOWN id with a truncated length is tolerated too,
            // but a KNOWN id truncated before its length rejects — zip's
            // parse returns an error for a known field header here rather
            // than padding. (Reads nothing at/after `i + remaining`.)
            if remaining == 1 {
                break;
            }
            let id = u16::from_le_bytes([extra[i], extra[i + 1]]);
            return !KNOWN_IDS.contains(&id);
        }
        let id = u16::from_le_bytes([extra[i], extra[i + 1]]);
        let data_len = u16::from_le_bytes([extra[i + 2], extra[i + 3]]) as usize;
        // ZIP64 sentinel need (8 bytes per sentinel field: compressed size
        // @20, uncompressed @24, local offset @42), used both for the
        // in-bounds length check below and the overrun tolerance.
        let zip64_need = if id == 0x0001 {
            let mut need = 0usize;
            if u32_at(20) == u32::MAX {
                need += 8;
            }
            if u32_at(24) == u32::MAX {
                need += 8;
            }
            if u32_at(42) == u32::MAX {
                need += 8;
            }
            need
        } else {
            0
        };
        let next = match i
            .checked_add(4)
            .and_then(|start| start.checked_add(data_len))
        {
            Some(next) if next <= extra.len() => next,
            _ => {
                // Overrun tolerance, mirroring zip: its ZIP64 parse reads
                // only the sentinel fields and skips the declared leftover
                // with a bounded copy that tolerates EOF, so a ZIP64 field
                // whose declared length runs past the extra buffer is
                // ACCEPTED when the sentinel bytes themselves are present
                // in the buffer. Every other field's content is read
                // exactly by zip (`read_exact`), so an overrun rejects.
                if id == 0x0001 && data_len >= zip64_need && i + 4 + zip64_need <= extra.len() {
                    return true;
                }
                return false;
            }
        };
        match id {
            0x5455 => {
                // Extended Timestamp (zip `try_from_reader`, central):
                // an empty field is rejected outright.
                if data_len == 0 {
                    return false;
                }
            }
            0x7075 | 0x6375 => {
                // Unicode Path / Comment: version byte + CRC-32 minimum.
                if data_len < 5 {
                    return false;
                }
            }
            0xa11e | 0xd935 => {
                // Data-stream / Android alignment: the 2-byte alignment
                // multiple must be present.
                if data_len < 2 {
                    return false;
                }
            }
            _ => {}
        }
        if id == 0x0001 && data_len < zip64_need {
            // ZIP64 extended information truncated before its sentinel fields.
            return false;
        }
        i = next;
    }
    true
}

/// ZIP64 local-header offset value from a CDFH extra field: sentinel
/// fields are stored in APPNOTE order (uncompressed size, compressed
/// size, local header offset, disk start), 8 bytes each, only for header
/// fields holding the `0xFFFFFFFF` sentinel. Returns the offset-field
/// value, or `None` when the ZIP64 subfield is absent/truncated.
fn zip64_local_offset(header: &[u8; 46], extra: &[u8]) -> Option<u64> {
    let u32_at = |at: usize| {
        u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    if u32_at(42) != u32::MAX {
        return None;
    }
    let mut preceding = 0usize;
    if u32_at(24) == u32::MAX {
        preceding += 8;
    }
    if u32_at(20) == u32::MAX {
        preceding += 8;
    }
    let mut i = 0usize;
    // LAST header_start field wins (the zip crate applies each ZIP64 extra
    // block in order, overwriting the previous value): a duplicate ZIP64
    // subfield later in the extra field overrides an earlier one. A later
    // subfield too short for the offset field contributes nothing (the
    // zip parser reads it as absent) and does not clear the earlier value.
    let mut last: Option<u64> = None;
    while i + 4 <= extra.len() {
        let id = u16::from_le_bytes([extra[i], extra[i + 1]]);
        let data_len = u16::from_le_bytes([extra[i + 2], extra[i + 3]]) as usize;
        let data_start = i + 4;
        if id == 0x0001 {
            if let Some(at) = data_start.checked_add(preceding) {
                if let Some(bytes) = at
                    .checked_add(8)
                    .and_then(|end| extra.get(at..end))
                    .filter(|b| b.len() == 8)
                {
                    last = Some(u64::from_le_bytes(bytes.try_into().ok()?));
                }
            }
        }
        i = data_start.checked_add(data_len)?;
    }
    last
}

/// The entry's local header offset — ZIP64-resolved when the header field
/// is the sentinel. `extra` may be empty when the record carries no extra
/// field.
fn zip64_local_base(header: &[u8; 46], extra: &[u8]) -> u64 {
    let local32 = u32::from_le_bytes([header[42], header[43], header[44], header[45]]);
    if local32 == u32::MAX {
        zip64_local_offset(header, extra).unwrap_or(u64::from(local32))
    } else {
        u64::from(local32)
    }
}

/// Bounded CD count-walk: `total` CDFH records starting at `cd_start` must
/// fit within `limit_end` (each record is at least the 46-byte fixed header;
/// name/extra/comment lengths come from the header). Returns the end
/// position (= `cd_start` for `total == 0`) on success — callers accept a
/// walk ending at or before the limit (zip 9.5 accepts non-abutting central
/// directories whose walked end is `<=` the EOCD/record position), not only
/// an exact-abutting one. This mirrors the record walk `ZipArchive` performs,
/// without decoding entry data.
fn cd_walk_end(
    file: &mut File,
    cd_start: u64,
    limit_end: u64,
    total: u64,
    archive_offset: u64,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<u64> {
    if total == 0 {
        return (cd_start <= limit_end).then_some(cd_start);
    }
    if limit_end < cd_start || file.seek(SeekFrom::Start(cd_start)).is_err() {
        return None;
    }
    let mut pos = cd_start;
    let mut header = [0u8; 46];
    // Retained entries for the post-walk pair check, keyed by raw file
    // name exactly like zip's `IndexMap` (last duplicate wins): the
    // local+archive addition is only checked for retained entries.
    let mut retained: HashMap<Vec<u8>, u64> = HashMap::new();
    for _ in 0..total {
        // Cancellation is polled per record: a hostile CD of very many
        // small records must not keep the walk (and the download) running
        // after the user cancelled.
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        if limit_end - pos < 46 || file.read_exact(&mut header).is_err() {
            return None;
        }
        if &header[0..4] != b"PK\x01\x02" {
            return None;
        }
        let field = |at: usize| u64::from(u16::from_le_bytes([header[at], header[at + 1]]));
        let (name_len, extra_len, comment_len) = (field(28), field(30), field(32));
        let record_len = 46 + name_len + extra_len + comment_len;
        if record_len > limit_end - pos {
            return None;
        }
        // Read the name (retained-entry key below), then parse the extra
        // field like zip's walk (`ExtraFields::parse`): a malformed
        // subfield structure rejects the record instead of being skipped
        // by length alone.
        let mut name_buf = vec![0u8; name_len as usize];
        if file.read_exact(&mut name_buf).is_err() {
            return None;
        }
        let mut extra_buf: Vec<u8> = Vec::new();
        if extra_len > 0 {
            let mut extra = vec![0u8; extra_len as usize];
            if file.read_exact(&mut extra).is_err() || !cd_extra_fields_valid(&extra, &header) {
                return None;
            }
            extra_buf = extra;
        }
        // Pair-1 offset check (zip's `read_one_central_header`): local
        // (ZIP64-resolved) + central-record position must not overflow,
        // for EVERY walked record. The local+archive pair is checked
        // after the walk over retained entries only (below).
        let local_base = zip64_local_base(&header, &extra_buf);
        if local_base.checked_add(pos).is_none() {
            return None;
        }
        retained.insert(name_buf, local_base);
        pos += record_len;
        if pos < limit_end && file.seek(SeekFrom::Start(pos)).is_err() {
            return None;
        }
    }
    // Pair-2 offset check (zip's post-walk retained-entry pass): local +
    // archive offset must not overflow for RETAINED entries only (last
    // entry per raw name wins the IndexMap slot, like zip).
    if retained
        .values()
        .any(|local| local.checked_add(archive_offset).is_none())
    {
        return None;
    }
    Some(pos)
}

/// Offset-read variant of [`cd_walk_end`] for walks running INSIDE a
/// signature scan over the same file: every header/extra read goes through
/// `pread` (`read_span_at`), which never moves the shared file offset the
/// scan depends on. (A `try_clone`d handle shares the offset with the scan
/// handle on Unix/Windows, so the sequential walk's seeks corrupted the
/// scan position.) Same bounds and acceptance as [`cd_walk_end`].
fn cd_walk_end_at(
    file: &File,
    cd_start: u64,
    limit_end: u64,
    total: u64,
    archive_offset: u64,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<u64> {
    if total == 0 {
        return (cd_start <= limit_end).then_some(cd_start);
    }
    if limit_end < cd_start {
        return None;
    }
    let mut pos = cd_start;
    // Retained entries (last per raw name) for the post-walk pair-2 check,
    // mirroring `cd_walk_end`.
    let mut retained: HashMap<Vec<u8>, u64> = HashMap::new();
    for _ in 0..total {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        if limit_end - pos < 46 {
            return None;
        }
        let header_buf = read_span_at(file, pos, 46)?;
        let header: &[u8; 46] = header_buf.as_slice().try_into().ok()?;
        if &header[0..4] != b"PK\x01\x02" {
            return None;
        }
        let field = |at: usize| u64::from(u16::from_le_bytes([header[at], header[at + 1]]));
        let (name_len, extra_len, comment_len) = (field(28), field(30), field(32));
        let record_len = 46 + name_len + extra_len + comment_len;
        if record_len > limit_end - pos {
            return None;
        }
        let name_buf = read_span_at(file, pos + 46, name_len as usize)?;
        let mut extra_buf: Vec<u8> = Vec::new();
        if extra_len > 0 {
            let extra = read_span_at(file, pos + 46 + name_len, extra_len as usize)?;
            if !cd_extra_fields_valid(&extra, header) {
                return None;
            }
            extra_buf = extra;
        }
        // Pair-1 (local + central pos) for every walked record; pair-2
        // (local + archive offset) is post-walk over retained entries.
        let local_base = zip64_local_base(header, &extra_buf);
        if local_base.checked_add(pos).is_none() {
            return None;
        }
        retained.insert(name_buf, local_base);
        pos += record_len;
    }
    if retained
        .values()
        .any(|local| local.checked_add(archive_offset).is_none())
    {
        return None;
    }
    Some(pos)
}

fn zip_entry_count_eocd(
    archive_path: &Path,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<(u64, u64)> {
    let mut file = File::open(archive_path).ok()?;
    let len = file.metadata().ok()?.len();
    if len < 22 {
        return None;
    }
    // Tail window like the zip crate's EOCD search (22-byte fixed record + max
    // comment + slack): 65,572 bytes so a record at the very start of the window
    // with a maximal comment is still seen.
    let tail_len = len.min(65_572) as usize;
    let tail_start = len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start)).ok()?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail).ok()?;
    // Validate ONE candidate EOCD at tail index `i` the way the zip crate's
    // `find_central_directory_end` would, PLUS a full bounded CD walk (count
    // CDFHs to the declared total, ending exactly at the CD end / record pos):
    // a candidate whose declared directory does not actually walk to its end is
    // not accepted, however plausible its fixed fields look. Returns the entry
    // count for a viable candidate; `None` = keep scanning backwards.
    // Memoisation across candidates (zip 9.5's MagicPositionCache pattern):
    // a planted-signature tail can present very many EOCD candidates that all
    // resolve to the same first-CDFH scan / CD walk; without caching each
    // validation rescans the whole range (quadratic).
    // Cross-candidate caches (shared by every EOCD candidate below): the
    // first-CDFH cache is keyed by `cd_off` ALONE (the varying `eocd_abs`
    // is a search bound, recorded with the result and rechecked on use —
    // keying on it rescanned the same range per planted candidate), and
    // the ZIP64 walk cache must live here too, not per-candidate.
    let mut first_cdfh_cache: HashMap<u64, (u64, Option<u64>)> = HashMap::new();
    // Plain-path walk/scan work budget, global across every EOCD candidate
    // like the ZIP64 scan budget below: first-CDFH scans and plain CD walks
    // charge their bytes here (once, at cache insertion) so planted
    // signatures cannot multiply the prescan work candidate after candidate.
    const MAX_PLAIN_WORK_BYTES: u64 = 64 * 1024 * 1024;
    let mut plain_work: u64 = 0;
    // Walk caches keyed by (start, bound, total, archive_offset): the walk
    // result depends on the archive offset (per-entry offset-addition
    // checks), so a key without it could replay a verdict computed for a
    // different offset.
    let mut walk_cache: HashMap<(u64, u64, u64, u64), Option<u64>> = HashMap::new();
    let mut zip64_walk_cache: HashMap<(u64, u64, u64), Option<u64>> = HashMap::new();
    // Plain-path CDFH density verdicts keyed by (cd_off, eocd_abs): zip's
    // `first_in_range` collects EVERY CDFH signature in `[cd_off, eocd)`
    // into a `Vec<u64>` before answering, so a dense-signature archive
    // (declared CD offset near the file start, `PK\x01\x02` filler
    // throughout) would force a multi-gigabyte, uncancellable position
    // list inside `ZipArchive::new` even though this prescan stops at
    // the first signature. The prescan therefore counts signatures in
    // the non-abutting range itself first (bounded + cancellable) and
    // fails closed when the count exceeds the entry budget.
    let mut cdfh_density_cache: HashMap<(u64, u64), bool> = HashMap::new();
    // ZIP64 record-scan work budget, GLOBAL across every EOCD candidate
    // (planted signatures must not reset it per candidate and re-scan
    // the same range unboundedly in aggregate).
    let mut zip64_scan_work: u64 = 0;
    let validate_candidate = |file: &mut File,
                              i: usize,
                              first_cdfh_cache: &mut HashMap<u64, (u64, Option<u64>)>,
                              walk_cache: &mut HashMap<(u64, u64, u64, u64), Option<u64>>,
                              zip64_walk_cache: &mut HashMap<(u64, u64, u64), Option<u64>>,
                              zip64_scan_work: &mut u64,
                              plain_work: &mut u64,
                              cdfh_density_cache: &mut HashMap<(u64, u64), bool>|
     -> Option<(u64, u64)> {
        let eocd_abs = tail_start + i as u64;
        let comment_len = u64::from(u16::from_le_bytes([tail[i + 20], tail[i + 21]]));
        // Relaxed comment check exactly like the zip crate (garbage may follow
        // the comment): the comment must merely terminate within the file. The
        // single backwards scan means a signature planted inside the real
        // comment is tried FIRST and must pass every other check below.
        let comment_end = eocd_abs.checked_add(22)?.checked_add(comment_len)?;
        if comment_end > len {
            return None;
        }
        let disk_number = u16::from_le_bytes([tail[i + 4], tail[i + 5]]);
        let disk_with_cd = u16::from_le_bytes([tail[i + 6], tail[i + 7]]);
        let on_disk = u64::from(u16::from_le_bytes([tail[i + 8], tail[i + 9]]));
        let total = u16::from_le_bytes([tail[i + 10], tail[i + 11]]);
        let cd_size32 = u32::from_le_bytes(tail[i + 12..i + 16].try_into().ok()?);
        let cd_off32 = u32::from_le_bytes(tail[i + 16..i + 20].try_into().ok()?);
        let may_be_zip64 = total == 0xFFFF || cd_size32 == u32::MAX || cd_off32 == u32::MAX;
        if may_be_zip64 && eocd_abs >= 20 {
            let locator_abs = eocd_abs - 20;
            let loc = read_span(file, locator_abs, 20).filter(|loc| &loc[0..4] == b"PK\x06\x07");
            if let Some(loc) = loc {
                // A present locator commits to the ZIP64 path (the zip crate rejects
                // the candidate outright when the ZIP64 record is inconsistent).
                let loc_disk_cd = u32::from_le_bytes(loc[4..8].try_into().ok()?);
                let loc_offset = u64::from_le_bytes(loc[8..16].try_into().ok()?);
                let loc_disks = u32::from_le_bytes(loc[16..20].try_into().ok()?);
                if loc_disks > 1 || loc_offset >= locator_abs {
                    return None;
                }
                // Stage-A selection, mirroring zip 9.5: try the optimistic
                // guess (the locator's declared offset, which is also the
                // first signature position in range) and then EVERY other
                // ZIP64 record candidate in `[loc_offset, locator_abs)` in
                // order, streaming (no collected-position list; the scan
                // work is budgeted below). The FIRST candidate passing the
                // zip checks (record size abutting the locator, single-disk
                // + locator/record disk agreement, on-disk == total,
                // CD-fit) is stage-A selected. An over-cap declared total
                // is returned IMMEDIATELY (before any CD walk): zip's
                // `read_central_header` preallocates capacity for the
                // declared count before walking, so surfacing the over-cap
                // verdict only after a successful walk would let a
                // walk-failing over-cap candidate fall back to an earlier
                // EOCD and still force `ZipArchive::new` to preallocate /
                // re-walk it first. Under-cap totals still require a
                // bounded CD count-walk from the declared CD start
                // (walked to EOF, like zip's own walk) before selection;
                // a walk failure on a selected under-cap record stops the
                // scan — zip's fallback there is the next EOCD candidate
                // (the outer loop), not a later record.
                // Walks are memoised per (cd_start, record pos, total): a
                // planted-signature range can present several candidates
                // resolving to the same walk. Candidate reads use offset
                // reads (`pread`, via `read_span_at`) on a cloned handle: a
                // seek+read would share the file offset with the scan and
                // corrupt its sequential position.
                // On Windows this is a separate FILE_FLAG_OVERLAPPED
                // handle (see `read_span_clone`), not a plain clone:
                // offset reads on a synchronous clone would move the
                // shared cursor the scan below depends on.
                let Some(cand_file) = read_span_clone(file) else {
                    return None;
                };
                let mut selected: Option<(u64, u64)> = None;
                // Set when the stage-A-selected record carries a nonzero
                // locator-agreeing `disk_with_cd` (see the scan closure):
                // `Some(abuts)` stops the record scan.
                let mut stage_a_disk_failed: Option<bool> = None;
                // Work/bytes budget for the record scan (NOT a bare hit
                // count): junk signatures cost only their 56-byte probe
                // read, so the scan continues well past any fixed hit cap
                // toward a potentially huge real record; candidates that
                // reach the zip parse additionally charge the
                // `record_size - 44` extensible-sector allocation zip
                // would make, and walks charge their estimated bytes.
                // Past the budget the scan stops (fail closed below).
                const MAX_ZIP64_SCAN_WORK_BYTES: u64 = 64 * 1024 * 1024;
                let scan_work = zip64_scan_work;
                // Budget entry reserve: reserve the locator range bytes
                // (`locator_abs - loc_offset`) against the global ZIP64
                // scan budget BEFORE scanning starts, and fail closed with
                // the over-cap sentinel when the reserve does not fit — a
                // zero-hit scan still reads the whole range, so charging
                // only on hits (or after the fact) would spend unbounded
                // sequential work before accounting for it. The per-hit
                // charges below then cover only the 56-byte probe reads
                // and the sector/walk estimates, never the range again.
                let range_bytes = locator_abs.saturating_sub(loc_offset);
                if scan_work.saturating_add(range_bytes) > MAX_ZIP64_SCAN_WORK_BYTES {
                    return Some((u64::MAX, 0));
                }
                *scan_work = scan_work.saturating_add(range_bytes);
                let mut walk_failed = false;
                // Set only by the budget-exhaustion returns in the scan
                // callback below (probe/sector/walk charges): those paths
                // fail closed with the sentinel after the scan, unlike a
                // genuine walk failure, which falls back to the next EOCD.
                let mut budget_exhausted = false;
                scan_sigs_in_range(
                    file,
                    loc_offset,
                    locator_abs,
                    b"PK\x06\x06",
                    cancelled,
                    &mut |pos| {
                        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                            return false;
                        }
                        // Sequential range bytes were reserved at entry;
                        // charge only this hit's 56-byte probe read here.
                        *scan_work = scan_work.saturating_add(56);
                        if *scan_work > MAX_ZIP64_SCAN_WORK_BYTES {
                            budget_exhausted = true;
                            walk_failed = true;
                            return false;
                        }
                        let Some(rec) = read_span_at(&cand_file, pos, 56) else {
                            return true;
                        };
                        if &rec[0..4] != b"PK\x06\x06" {
                            return true;
                        }
                        let record_size =
                            u64::from_le_bytes(rec[4..12].try_into().unwrap_or_default());
                        // zip 9.5 rejects only record_size < 40 (`MIN_SIZE - magic`);
                        // 40..44 reach its fixed-block parse like here.
                        if record_size < 40 {
                            return true;
                        }
                        // Charge zip's per-candidate allocation for ANY
                        // fitting record (`record_size + 12 <= locator
                        // distance`) BEFORE the abut equality: zip's parse
                        // allocates the extensible-data sector
                        // (`record_size - 44`) right after its fit guard and
                        // only then rejects non-abutting records on length
                        // consistency — junk signatures whose claimed size
                        // extends past the locator cost only the probe read,
                        // but every fitting record pays its sector here.
                        if record_size
                            .checked_add(12)
                            .is_none_or(|end| end > locator_abs - pos)
                        {
                            return true;
                        }
                        *scan_work = scan_work.saturating_add(record_size.saturating_sub(44));
                        if *scan_work > MAX_ZIP64_SCAN_WORK_BYTES {
                            budget_exhausted = true;
                            walk_failed = true;
                            return false;
                        }
                        if record_size.checked_add(12) != Some(locator_abs - pos) {
                            return true;
                        }
                        // Disk requirements (mirror the zip crate): record
                        // disk_number must be 0; record disk_with_cd must
                        // EQUAL disk_number (0) like zip's walk check
                        // (`disk_number != disk_with_central_directory`
                        // rejects) AND agree with the locator; on-disk
                        // count == total.
                        if u32::from_le_bytes(rec[16..20].try_into().unwrap_or_default()) != 0 {
                            return true;
                        }
                        // NOTE: no `disk_with_cd == 0` check here — zip's
                        // stage-A selection only requires the record to AGREE
                        // with the locator (handled just below); a nonzero
                        // locator-agreeing value is selected at stage-A and
                        // fails the LATER disk check (`disk_number !=
                        // disk_with_central_directory`) in `ZipArchive`, whose
                        // next-EOCD fallback is modeled after the CD-fit
                        // check below.
                        let rec_disk_with_cd =
                            u32::from_le_bytes(rec[20..24].try_into().unwrap_or_default());
                        if rec_disk_with_cd != loc_disk_cd {
                            return true;
                        }
                        let num_on_disk =
                            u64::from_le_bytes(rec[24..32].try_into().unwrap_or_default());
                        let num_total =
                            u64::from_le_bytes(rec[32..40].try_into().unwrap_or_default());
                        let cd_off = u64::from_le_bytes(rec[48..56].try_into().unwrap_or_default());
                        if num_on_disk != num_total {
                            return true;
                        }
                        // CD-fit (the zip crate's check, with checked
                        // arithmetic like zip's per-entry offset math): the
                        // declared files cannot end after the ZIP64 record
                        // that follows the central directory; an overflowing
                        // fit computation rejects THIS record, not the scan.
                        let cd_fit_end = num_total
                            .checked_mul(46)
                            .and_then(|span| cd_off.checked_add(span));
                        match cd_fit_end {
                            Some(end) if pos >= end => {}
                            _ => return true,
                        }
                        let Some(archive_off) = pos.checked_sub(loc_offset) else {
                            return true;
                        };
                        // Stage-A disk failure (see the locator-agreement
                        // note above): this record is the one zip selects,
                        // and `ZipArchive`'s later disk check rejects it
                        // (`disk_number` 0 != nonzero `disk_with_cd`). Model
                        // zip's fallback outcome here: stop the record scan;
                        // if the CD abuts this record (`cd_off + archive_off
                        // + cd_size == pos`) zip returns the error at once
                        // (fail closed below), otherwise it falls back to
                        // the next EOCD candidate (the outer loop).
                        if rec_disk_with_cd != 0 {
                            let cd_size =
                                u64::from_le_bytes(rec[40..48].try_into().unwrap_or_default());
                            let abuts = cd_off
                                .checked_add(archive_off)
                                .and_then(|s| s.checked_add(cd_size))
                                == Some(pos);
                            stage_a_disk_failed = Some(abuts);
                            return false;
                        }
                        // Over-cap declared total, surfaced BEFORE the
                        // walk (see the stage-A note above): zip
                        // preallocates `min(total, cd_size / 46)` entry
                        // capacity before its walk fails, so a known
                        // over-cap candidate must never fall back to an
                        // earlier EOCD and reach `ZipArchive::new`.
                        if num_total > MAX_ENTRIES as u64 {
                            selected = Some((num_total, archive_off));
                            return false;
                        }
                        // Bounded CD walk validation (memoised), mirroring
                        // zip's walk bounds: records are walked to EOF
                        // (`len`), not merely to this record's position,
                        // via OFFSET reads (`cd_walk_end_at`/`pread`) so
                        // the scan's shared file offset is never disturbed
                        // (a cloned handle shares that offset — its seeks
                        // corrupted the scan). On ANY walk failure the
                        // record scan STOPS: zip's stage-A selected this
                        // record and its walk failure fails the archive,
                        // so the fallback here is the next EOCD candidate
                        // (the outer loop), never a later record zip
                        // would not have picked.
                        // ZIP64-offset overflow rejects THIS record only
                        // (zip's per-entry checked offset math fails the
                        // candidate, never the whole scan).
                        let Some(cd_start_abs) = cd_off.checked_add(archive_off) else {
                            return true;
                        };
                        // Charge the walk's estimated bytes to the scan
                        // work budget before spending it (memoised walks
                        // are charged once, at insertion below): per
                        // record the budgeted worst case is the 46-byte
                        // fixed header plus a maximal 65535-byte extra
                        // field, capped at the bytes actually remaining
                        // in the file from the CD start (the walk bound).
                        // The cache key is (start, total, archive_offset):
                        // the record position does not affect the walk, but
                        // the archive offset feeds the per-entry
                        // offset-addition checks inside it.
                        let walk_work = num_total
                            .saturating_mul(46 + 65_535 + 65_535)
                            .min(len.saturating_sub(cd_start_abs));
                        let walk_key = (cd_start_abs, num_total, archive_off);
                        if !zip64_walk_cache.contains_key(&walk_key) {
                            *scan_work = scan_work.saturating_add(walk_work);
                            if *scan_work > MAX_ZIP64_SCAN_WORK_BYTES {
                                budget_exhausted = true;
                                walk_failed = true;
                                return false;
                            }
                        }
                        if !zip64_walk_cache.contains_key(&walk_key) {
                            let walked = cd_walk_end_at(
                                &cand_file,
                                cd_start_abs,
                                len,
                                num_total,
                                archive_off,
                                cancelled,
                            );
                            zip64_walk_cache.insert(walk_key, walked);
                        }
                        if zip64_walk_cache.get(&walk_key).copied().flatten().is_none() {
                            walk_failed = true;
                            return false;
                        }
                        // Under-cap (over-cap returned above, before the
                        // walk): RETURN the selected total (don't skip to
                        // a later record) — skipping would let a later,
                        // planted record shadow the record zip selects.
                        selected = Some((num_total, archive_off));
                        false
                    },
                );
                // Sequential range bytes were reserved at entry (no
                // trailing charge here). Budget exhaustion in the probe,
                // sector, or walk charges fails closed with the sentinel
                // instead of falling back to the next EOCD candidate,
                // whose separate plain-path budget could still validate.
                if budget_exhausted && selected.is_none() {
                    return Some((u64::MAX, 0));
                }
                if let Some(abuts) = stage_a_disk_failed {
                    // The stage-A-selected record fails zip's later disk
                    // check: an abutting CD fails the archive outright
                    // (over-cap sentinel); otherwise this EOCD candidate is
                    // rejected and the outer scan falls back to the next
                    // EOCD, exactly like `ZipArchive`'s retry loop.
                    return if abuts { Some((u64::MAX, 0)) } else { None };
                }
                if let Some(found) = selected {
                    return Some(found);
                }
                // No stage-A record selected (or the selected record's
                // walk failed): this EOCD candidate is rejected and the
                // outer backwards scan tries the next EOCD, mirroring
                // zip's fallback. (Budget exhaustion returned the
                // sentinel above and never reaches here.)
                let _ = walk_failed;
                return None;
            }
            // No locator signature: fall through to the plain-EOCD checks (the zip
            // crate's zip32 branch; the sentinel offset then fails the bounds).
        }
        // Plain EOCD path (mirror the zip crate's multi-disk consistency check):
        if disk_number != 0 || disk_with_cd != 0 || on_disk != u64::from(total) {
            return None;
        }
        let cd_off = u64::from(cd_off32);
        let cd_size = u64::from(cd_size32);
        if total == 0 {
            // Empty archive: the (empty) CD ends at the EOCD, so the declared
            // offset cannot pass it and the declared size must be zero.
            // Archive offset as in zip 9.5: `eocd_offset - cd_offset`.
            if cd_off > eocd_abs || cd_size != 0 {
                return None;
            }
            return Some((0, eocd_abs - cd_off));
        }
        if cd_off >= eocd_abs {
            return None;
        }
        // Archive-offset derivation like the zip crate: prefer the abutting CD
        // start (`eocd - cd_size`) when it carries the first CDFH signature,
        // otherwise fall back to the first CDFH at/after the declared offset
        // (archive offset = that position minus the declared offset). The full
        // range is scanned in chunks, not a bounded window.
        let abutting = eocd_abs
            .checked_sub(cd_size)
            .filter(|start| *start >= cd_off)
            .filter(|start| read_span(file, *start, 4).is_some_and(|sig| &sig == b"PK\x01\x02"));
        let cd_start = match abutting {
            Some(start) => start,
            None => {
                // Memoised first-CDFH scan (see `first_cdfh_cache` above):
                // keyed by `cd_off` alone, the entry recording the search
                // end it was scanned to. Reuse rules: a cached hit before
                // this candidate's `eocd_abs` is the first CDFH for it
                // too; a scan that already covered `[cd_off, eocd_abs)`
                // proves there is none before it. Otherwise rescan to
                // this candidate's (larger) end and replace the entry.
                let cached = first_cdfh_cache.get(&cd_off).copied();
                let found = match cached {
                    Some((_, f)) if f.is_some_and(|p| p < eocd_abs) => f,
                    Some((searched_end, _)) if searched_end >= eocd_abs => None,
                    _ => {
                        // Charge the first-CDFH scan INCREMENTALLY to the
                        // global plain-work budget as it advances, by the
                        // actual scan stop position — not by the full
                        // range estimate up front (a first CDFH near
                        // `cd_off` costs only the bytes up to it, however
                        // far away the EOCD is): cap this scan at the
                        // remaining budget, and fail closed with the
                        // sentinel when the cap is hit without a hit.
                        let remaining = MAX_PLAIN_WORK_BYTES.saturating_sub(*plain_work);
                        let scan_end = eocd_abs.min(cd_off.saturating_add(remaining));
                        let f = find_first_sig_in_range(
                            file,
                            cd_off,
                            scan_end,
                            b"PK\x01\x02",
                            cancelled,
                        );
                        if f.is_none() && scan_end < eocd_abs {
                            return Some((u64::MAX, 0));
                        }
                        // Charge the sequential scan bytes actually read
                        // (to the hit, or to `scan_end` when there is none)
                        // to the global budget, once, here at cache
                        // insertion; cache hits below are free.
                        let scanned = f
                            .map(|pos| pos.saturating_add(4).saturating_sub(cd_off))
                            .unwrap_or_else(|| scan_end.saturating_sub(cd_off));
                        *plain_work = plain_work.saturating_add(scanned);
                        first_cdfh_cache.insert(cd_off, (eocd_abs, f));
                        f
                    }
                };
                let found = found?;
                // CDFH density pre-validation (non-abutting candidates
                // only — zip's abutting probe reads a single signature
                // and never scans): without it, `ZipArchive::new`'s
                // `first_in_range` would collect EVERY CDFH signature in
                // `[cd_off, eocd_abs)` into one uncancellable `Vec<u64>`
                // (dense `PK\x01\x02` filler over a ≤2 GiB range ⇒ a
                // multi-gigabyte allocation in `spawn_blocking`). Count
                // the signatures here instead: cancellable, early
                // stopping past the entry budget, and charged to the
                // global plain-work budget at cache insertion (cached
                // verdicts are free). Past the budget the candidate
                // fails closed with the sentinel so neither caller
                // reaches `ZipArchive::new`.
                let density_key = (cd_off, eocd_abs);
                let exceeded_density = match cdfh_density_cache.get(&density_key).copied() {
                    Some(v) => v,
                    None => {
                        let remaining = MAX_PLAIN_WORK_BYTES.saturating_sub(*plain_work);
                        let scan_end = eocd_abs.min(cd_off.saturating_add(remaining));
                        let mut count = 0u64;
                        let mut last_hit = cd_off;
                        scan_sigs_in_range(
                            file,
                            cd_off,
                            scan_end,
                            b"PK\x01\x02",
                            cancelled,
                            &mut |pos| {
                                count += 1;
                                last_hit = pos;
                                count <= MAX_ENTRIES as u64
                            },
                        );
                        let exceeded = count > MAX_ENTRIES as u64;
                        if !exceeded && cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                            return None;
                        }
                        if !exceeded && scan_end < eocd_abs {
                            // The budget cap stopped the count before the
                            // range zip would scan: density is unproven,
                            // so fail closed like the first-CDFH cap.
                            return Some((u64::MAX, 0));
                        }
                        // Charge the scan bytes actually read (to the
                        // last hit when the count tripped early, else
                        // the whole range) once, here at insertion.
                        let scanned = if exceeded {
                            last_hit.saturating_add(4).saturating_sub(cd_off)
                        } else {
                            scan_end.saturating_sub(cd_off)
                        };
                        *plain_work = plain_work.saturating_add(scanned);
                        cdfh_density_cache.insert(density_key, exceeded);
                        exceeded
                    }
                };
                if exceeded_density {
                    return Some((u64::MAX, 0));
                }
                found
            }
        };
        // CD count-walk: `total` CDFH records from `cd_start`, bounded by
        // EOF (zip walks the declared headers to EOF; the EOCD position
        // is not the walk bound). Acceptance mirrors zip: ANY successful
        // walk to EOF is enough — the walked end may pass the EOCD record
        // position, and the declared `cd_size` need NOT abut the walked
        // end exactly (non-abutting/prepended archives, and ZIP64-style
        // `cd_size` overrun past the record, are tolerated by zip), and
        // every record's extra field must parse (see `cd_walk_end`): a
        // walk failure rejects the candidate (zip's walk would fail it
        // too) instead of accepting the count. Results are memoised.
        let archive_off = cd_start - cd_off;
        let walk_key = (cd_start, len, u64::from(total), archive_off);
        if !walk_cache.contains_key(&walk_key) {
            // Charge the plain walk's estimated read bytes BEFORE spending
            // them (per record: the 46-byte header plus a maximal
            // 65535-byte extra field, capped at the bytes remaining from
            // the CD start — the walk bound), once at cache insertion.
            // Past the global budget the candidate fails closed instead
            // of walking.
            let walk_work = u64::from(total)
                .saturating_mul(46 + 65_535 + 65_535)
                .min(len.saturating_sub(cd_start));
            *plain_work = plain_work.saturating_add(walk_work);
            if *plain_work > MAX_PLAIN_WORK_BYTES {
                return Some((u64::MAX, 0));
            }
            let walked = cd_walk_end(
                file,
                cd_start,
                len,
                u64::from(total),
                archive_off,
                cancelled,
            );
            walk_cache.insert(walk_key, walked);
        }
        let _walked_end = walk_cache.get(&walk_key).copied().flatten()?;
        Some((on_disk, archive_off))
    };
    // Single backwards scan, exactly like the zip crate: the first candidate
    // (from the end) that passes the relaxed comment check AND every other
    // validation wins. A signature planted inside the real comment is therefore
    // tried first and must fully validate (including the CD walk) to shadow the
    // real record — the old exact-then-relaxed two-pass scan instead returned
    // the real record's count for archives where the zip crate would have
    // accepted the planted candidate (or vice versa).
    let mut saw_candidate = false;
    // Bound FULL validations only: candidates failing the relaxed
    // comment-end check are cheap skips (constant work, no scan/walk) and
    // do not count toward the bound — what must stay bounded is the number
    // of candidates that reach the expensive CD walk validation. A tail
    // stuffed with planted signatures must not turn the pre-scan into
    // unbounded walk work (each validation is memoised, but the count of
    // full validations is capped too — past the bound the scan fails
    // closed like an unvalidatable candidate, below).
    const MAX_EOCD_VALIDATIONS: usize = 256;
    let mut validations = 0usize;
    let mut bound_exceeded = false;
    for i in (0..=tail.len() - 22).rev() {
        if &tail[i..i + 4] != b"PK\x05\x06" {
            continue;
        }
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let eocd_abs = tail_start + i as u64;
        let comment_len = u64::from(u16::from_le_bytes([tail[i + 20], tail[i + 21]]));
        let comment_ok = eocd_abs
            .checked_add(22)
            .and_then(|s| s.checked_add(comment_len))
            .is_some_and(|end| end <= len);
        if !comment_ok {
            // Cheap skip (validate_candidate would return None here too):
            // uncounted, and it never reaches a scan/walk.
            continue;
        }
        saw_candidate = true;
        validations += 1;
        if validations > MAX_EOCD_VALIDATIONS {
            bound_exceeded = true;
            break;
        }
        if let Some(found) = validate_candidate(
            &mut file,
            i,
            &mut first_cdfh_cache,
            &mut walk_cache,
            &mut zip64_walk_cache,
            &mut zip64_scan_work,
            &mut plain_work,
            &mut cdfh_density_cache,
        ) {
            return Some(found);
        }
    }
    // An EOCD-shaped record exists but no candidate validates the way the zip
    // crate would accept one: fail closed with an over-cap count (and a zero
    // archive offset) so neither caller reaches `ZipArchive::new` (which
    // would walk the CD first).
    // Past the validation bound the scan also fails closed with the
    // sentinel, even if no counted candidate had a terminating comment:
    // returning `None` there would let the caller proceed to an unbounded
    // `ZipArchive::new` walk over a tail stuffed with >256 signatures.
    if saw_candidate || bound_exceeded {
        Some((u64::MAX, 0))
    } else {
        None
    }
}

/// Mirror-acceptance validation: entry-count pre-scan, full central-directory
/// parse, per-entry path safety (the same enclosed-name / safe-relative /
/// symlink checks unpack applies, so a hostile archive is rejected HERE and
/// falls through to the next mirror), extracted-size bound from CD metadata,
/// and CRC verification (reading to EOF makes the zip reader check each
/// entry's CRC; bytes read are asserted against the declared size). Small
/// archives are CRC-checked in full; larger ones get a spread sample of up to
/// 128 entries (any unsampled corruption then surfaces at unpack, which the
/// caller also treats as mirror-local). `cancelled` is polled throughout.
/// A corrupt/truncated archive is rejected here so the caller tries the next mirror.
fn validate_archive(archive_path: &Path, cancelled: &std::sync::atomic::AtomicBool) -> Result<()> {
    if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        bail!("Download cancelled.");
    }
    if let Some((count, archive_offset)) = zip_entry_count_eocd(archive_path, cancelled) {
        ensure!(
            count <= MAX_ENTRIES as u64,
            "The wallpaper archive contains too many files."
        );
        // Local-header magic check (an empty archive has no local header
        // and is rejected by the `is_empty` check below). Relative-offset
        // prepended archives put the first local header at the
        // EOCD-derived archive offset; ABSOLUTE-offset prepended archives
        // derive archive_offset 0 while their local headers sit at the
        // CD-declared absolute offsets — zip accepts those (it shifts by
        // the derived offset 0), so the magic is then verified at a
        // central-directory entry's declared local offset (+ derived
        // offset) instead of requiring PK at the derived offset itself.
        if count > 0 {
            let mut file = File::open(archive_path)?;
            // Separate overlapped handle on Windows (see
            // `read_span_clone`) so offset reads never move `file`'s
            // sequential scan position.
            let magic_file = read_span_clone(&file)
                .ok_or_else(|| std::io::Error::other("could not clone archive handle"))?;
            let has_magic =
                |at: u64| read_span_at(&magic_file, at, 4).is_some_and(|sig| sig == b"PK\x03\x04");
            let mut magic_ok = has_magic(archive_offset) || has_magic(0);
            if !magic_ok {
                // Bounded fallback: CDFH signature positions are examined
                // ON THE FLY (no collected-position list) and the count
                // examined is capped — past the cap the scan stops and
                // fails closed (magic stays not-ok), instead of an
                // unbounded Vec over a signature-stuffed archive. A hit
                // stops the scan immediately.
                const MAX_CDFH_POSITIONS: usize = 1 << 20;
                // GLOBAL budget for ZIP64-sentinel extra-field preads
                // across every fake/real CDFH hit: one sentinel hit can
                // otherwise burn ~16k field-header preads (a 64 KiB
                // extra field walked 4 bytes at a time), and with up
                // to 2^20 hits that is unbounded CPU before any magic
                // verdict. Past the budget the fallback stops and
                // fails closed (magic stays not-ok).
                const MAX_SENTINEL_PREADS: usize = 8192;
                let len = file.metadata().map(|m| m.len()).unwrap_or(0);
                let mut examined = 0usize;
                let mut sentinel_preads = 0usize;
                let mut sentinel_budget_exceeded = false;
                let mut found_magic = false;
                scan_sigs_in_range(&mut file, 0, len, b"PK\x01\x02", cancelled, &mut |pos| {
                    examined += 1;
                    if examined > MAX_CDFH_POSITIONS {
                        return false;
                    }
                    // Local-header offset from the CDFH: the 32-bit field
                    // at +42, or — when it carries the ZIP64 sentinel
                    // (0xFFFFFFFF) — the ZIP64 extra field (0x0001), whose
                    // local-offset value follows the original/compressed
                    // size values whenever those fields carry sentinels in
                    // the fixed header. A prepended ZIP64 archive whose
                    // offsets are sentinels would otherwise fail the magic
                    // check at every mirror offset. The extra-field walk is
                    // bounded (4-byte field headers, sizes clamped to the
                    // declared extra length).
                    let cdfh_local_offset =
                        read_span_at(&magic_file, pos, 46).and_then(|hdr| -> Option<u64> {
                            let local32 = u32::from_le_bytes([hdr[42], hdr[43], hdr[44], hdr[45]]);
                            if local32 != u32::MAX {
                                return Some(u64::from(local32));
                            }
                            // Sentinel hit: charge the header read that
                            // found it against the global pread budget.
                            sentinel_preads += 1;
                            if sentinel_preads > MAX_SENTINEL_PREADS {
                                sentinel_budget_exceeded = true;
                                return None;
                            }
                            let size_sentinel =
                                |at: usize| hdr[at..at + 4] == [0xFF, 0xFF, 0xFF, 0xFF];
                            let mut skip = 0u64;
                            if size_sentinel(20) {
                                skip += 8; // original size (ZIP64)
                            }
                            if size_sentinel(24) {
                                skip += 8; // compressed size (ZIP64)
                            }
                            let name_len = u64::from(u16::from_le_bytes([hdr[28], hdr[29]]));
                            let extra_len = u64::from(u16::from_le_bytes([hdr[30], hdr[31]]));
                            // CDFH layout is name -> extra -> comment: the
                            // extra fields start right after the name (the
                            // comment trails them). Adding comment_len here
                            // (the old code) misread every extra field of a
                            // commented entry.
                            let mut cursor = pos.checked_add(46)?.checked_add(name_len)?;
                            let mut remaining = extra_len;
                            // LAST ZIP64 header_start wins, mirroring the
                            // zip crate (and `zip64_local_offset`): apply
                            // every 0x0001 block in order instead of
                            // returning the first one's offset.
                            let mut last_offset: Option<u64> = None;
                            while remaining >= 4 {
                                if sentinel_preads >= MAX_SENTINEL_PREADS {
                                    sentinel_budget_exceeded = true;
                                    return None;
                                }
                                sentinel_preads += 1;
                                let field = read_span_at(&magic_file, cursor, 4)?;
                                let field_id = u16::from_le_bytes([field[0], field[1]]);
                                let field_size =
                                    u64::from(u16::from_le_bytes([field[2], field[3]]));
                                cursor = cursor.checked_add(4)?;
                                remaining -= 4;
                                if field_size > remaining {
                                    // Overrun tolerance, like the prescan's
                                    // `cd_extra_fields_valid`: a ZIP64 field
                                    // whose DECLARED length runs past the
                                    // extra field is still accepted when the
                                    // sentinel bytes themselves (the offset
                                    // at `skip`, 8 bytes) are present within
                                    // the declared extra buffer. Breaking
                                    // here first falsely failed prepended
                                    // sentinel archives the zip crate (and
                                    // the prescan) accept.
                                    if field_id == 0x0001
                                        && field_size >= skip + 8
                                        && remaining >= skip + 8
                                    {
                                        if let Some(at) = cursor.checked_add(skip) {
                                            if sentinel_preads >= MAX_SENTINEL_PREADS {
                                                sentinel_budget_exceeded = true;
                                                return None;
                                            }
                                            sentinel_preads += 1;
                                            if let Some(raw) = read_span_at(&magic_file, at, 8) {
                                                last_offset = Some(u64::from_le_bytes([
                                                    raw[0], raw[1], raw[2], raw[3], raw[4], raw[5],
                                                    raw[6], raw[7],
                                                ]));
                                            }
                                        }
                                    }
                                    break;
                                }
                                if field_id == 0x0001 && field_size >= skip + 8 {
                                    if let Some(at) = cursor.checked_add(skip) {
                                        if sentinel_preads >= MAX_SENTINEL_PREADS {
                                            sentinel_budget_exceeded = true;
                                            return None;
                                        }
                                        sentinel_preads += 1;
                                        if let Some(raw) = read_span_at(&magic_file, at, 8) {
                                            last_offset = Some(u64::from_le_bytes([
                                                raw[0], raw[1], raw[2], raw[3], raw[4], raw[5],
                                                raw[6], raw[7],
                                            ]));
                                        }
                                    }
                                }
                                cursor = cursor.checked_add(field_size)?;
                                remaining -= field_size;
                            }
                            last_offset
                        });
                    if sentinel_budget_exceeded {
                        // Sentinel pread budget exhausted: stop the
                        // fallback scan and fail closed (magic not-ok).
                        return false;
                    }
                    if cdfh_local_offset
                        .and_then(|local| local.checked_add(archive_offset))
                        .is_some_and(has_magic)
                    {
                        found_magic = true;
                        false
                    } else {
                        true
                    }
                });
                magic_ok = found_magic;
            }
            ensure!(magic_ok, "GGNetwork did not return a ZIP archive.");
        }
    }
    if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        bail!("Download cancelled.");
    }
    let mut archive = ZipArchive::new(File::open(archive_path)?)
        .context("GGNetwork did not return a readable ZIP wallpaper.")?;
    ensure!(!archive.is_empty(), "The wallpaper archive is empty.");
    ensure!(
        archive.len() <= MAX_ENTRIES,
        "The wallpaper archive contains too many files."
    );
    // One raw pass: path safety per entry (failures PROPAGATE as a corrupt
    // archive — silently dropping unreadable entries would understate the
    // extracted size) plus the size total.
    let mut total_size: u64 = 0;
    for i in 0..archive.len() {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("Download cancelled.");
        }
        let entry = archive
            .by_index_raw(i)
            .context("The wallpaper archive is corrupt.")?;
        let relative = entry
            .enclosed_name()
            .context("The wallpaper archive contains an unsafe path.")?;
        ensure!(
            safe_relative(&relative) && !entry.is_symlink(),
            "The wallpaper archive contains an unsafe path."
        );
        total_size = total_size.saturating_add(entry.size());
    }
    ensure!(
        total_size <= MAX_EXTRACTED_BYTES,
        "The wallpaper archive exceeds the 4 GiB extraction limit."
    );
    // CRC scope: full check when the archive is small (<= 64 MiB uncompressed
    // or <= 32 entries); otherwise an even spread of up to 128 entries + last.
    let len = archive.len();
    let sample: Vec<usize> = if total_size <= 64 * 1024 * 1024 || len <= 32 {
        (0..len).collect()
    } else {
        let mut v: Vec<usize> = Vec::new();
        for step in 0..128usize {
            let idx = (step * len / 128).min(len - 1);
            if !v.contains(&idx) {
                v.push(idx);
            }
        }
        if !v.contains(&(len - 1)) {
            v.push(len - 1);
        }
        v
    };
    let mut buf = [0u8; 64 * 1024];
    for idx in sample {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("Download cancelled.");
        }
        let mut entry = archive
            .by_index(idx)
            .context("The wallpaper archive is corrupt.")?;
        let declared_size = entry.size();
        let mut bytes_read: u64 = 0;
        loop {
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                bail!("Download cancelled.");
            }
            let read = entry
                .read(&mut buf)
                .context("The wallpaper archive is corrupt.")?;
            if read == 0 {
                break;
            }
            bytes_read += read as u64;
            // Fail closed the moment the decompressed bytes pass the
            // entry's declared size instead of reading to EOF first: a
            // lying size field (e.g. a small declared size on a large
            // decompression bomb, or a `0xFFFFFFFF` ZIP64 sentinel the
            // entry data does not match) must not turn the CRC sample
            // into an unbounded decompression read. The overshoot past
            // the declared size is at most one buffer; the total-work
            // bound was already enforced on the declared sizes above.
            ensure!(
                bytes_read <= declared_size,
                "The wallpaper archive is corrupt."
            );
        }
        ensure!(
            bytes_read == declared_size,
            "The wallpaper archive is corrupt."
        );
    }
    Ok(())
}

/// Clears a previous attempt's extraction directory before unpacking the
/// next mirror's archive. `remove_dir_all` can fail part-way (locked or
/// read-only leftovers); ignoring that error left the directory in place
/// and `unpack_archive`'s `create_dir` then failed `AlreadyExists`,
/// misclassified as a corrupt archive. Retry by removing the contents
/// then the directory itself, and fail explicitly if it still remains.
fn clear_extracted_dir(extracted: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(extracted) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "Failed to inspect previous extraction directory {}",
                    extracted.display()
                )
            })
        }
    };
    if !metadata.is_dir() {
        fs::remove_file(extracted).with_context(|| {
            format!(
                "Failed to remove previous extraction path {}",
                extracted.display()
            )
        })?;
    } else if let Err(first_err) = fs::remove_dir_all(extracted) {
        // Contents-then-directory retry.
        if let Ok(entries) = fs::read_dir(extracted) {
            for entry in entries.flatten() {
                let path = entry.path();
                let _ = fs::remove_dir_all(&path).or_else(|_| fs::remove_file(&path));
            }
        }
        let _ = fs::remove_dir(extracted);
        if fs::symlink_metadata(extracted).is_ok() {
            bail!(
                "Failed to clear previous extraction directory {}: {first_err}",
                extracted.display()
            );
        }
        return Ok(());
    }
    if fs::symlink_metadata(extracted).is_ok() {
        bail!(
            "Previous extraction directory {} still exists after cleanup",
            extracted.display()
        );
    }
    Ok(())
}

fn unpack_archive(
    archive_path: &Path,
    output: &Path,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    // Pre-scan the EOCD entry count BEFORE ZipArchive::new walks the whole
    // central directory (see zip_entry_count_eocd).
    if let Some((count, _archive_offset)) = zip_entry_count_eocd(archive_path, cancelled) {
        ensure!(
            count <= MAX_ENTRIES as u64,
            "The wallpaper archive contains too many files."
        );
    }
    if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        bail!("Download cancelled.");
    }
    let mut archive = ZipArchive::new(File::open(archive_path)?)
        .context("GGNetwork did not return a readable ZIP wallpaper.")?;
    ensure!(
        archive.len() <= MAX_ENTRIES,
        "The wallpaper archive contains too many files."
    );
    fs::create_dir(output)?;
    let mut remaining = MAX_EXTRACTED_BYTES;
    for index in 0..archive.len() {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("Download cancelled.");
        }
        let entry = archive.by_index(index)?;
        let relative = entry
            .enclosed_name()
            .context("The wallpaper archive contains an unsafe path.")?;
        ensure!(
            safe_relative(&relative) && !entry.is_symlink(),
            "The wallpaper archive contains an unsafe path."
        );
        let path = output.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&path)?;
            continue;
        }
        let size = entry.size();
        ensure!(
            size <= remaining,
            "The wallpaper archive exceeds the 4 GiB extraction limit."
        );
        fs::create_dir_all(path.parent().context("Missing archive parent")?)?;
        // Duplicate entries are last-wins: a path an earlier entry already
        // extracted is removed (without following it — a symlink there is
        // unlinked as a link, a real directory tree goes away as a tree)
        // so the `create_new` below writes the LAST entry's bytes instead
        // of failing the whole unpack on `AlreadyExists`.
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(&path)?;
            } else if fs::remove_file(&path).is_err() {
                // Windows directory symlink/reparse point: `remove_dir`
                // unlinks the reparse point itself, never its target.
                fs::remove_dir(&path)?;
            }
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        // Chunked copy with a cancellation check inside large entries (not only between
        // entries), still bounded by `remaining + 1` so an oversized entry aborts.
        let mut count = 0u64;
        let mut limited = entry.take(remaining + 1);
        let mut buf = [0u8; 64 * 1024];
        loop {
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                bail!("Download cancelled.");
            }
            let read = limited.read(&mut buf)?;
            if read == 0 {
                break;
            }
            file.write_all(&buf[..read])?;
            count += read as u64;
        }
        ensure!(
            count == size && count <= remaining,
            "The wallpaper archive contains an invalid file size."
        );
        remaining -= count;
    }
    Ok(())
}

fn find_project(unpacked: &Path) -> Result<PathBuf> {
    let mut projects = Vec::new();
    if unpacked.join("project.json").is_file() {
        projects.push(unpacked.to_owned());
    } else {
        for entry in fs::read_dir(unpacked)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() && entry.path().join("project.json").is_file() {
                projects.push(entry.path());
            }
        }
    }
    ensure!(
        projects.len() == 1,
        "The archive must contain one Wallpaper Engine project."
    );
    let project = projects.remove(0);
    let project_path = project.join("project.json");
    ensure!(
        std::fs::metadata(&project_path)?.len() <= MAX_PROJECT_BYTES,
        "The wallpaper project file is too large."
    );
    let raw = fs::read_to_string(&project_path)?;
    let data: serde_json::Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .context("The wallpaper project file is unreadable.")?;
    let kind = data["type"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    ensure!(
        matches!(kind.as_str(), "scene" | "video" | "web"),
        "Guest downloads support Scene, Video, and Web wallpapers."
    );
    for key in ["file", "preview"] {
        if let Some(relative) = data[key].as_str().filter(|value| !value.is_empty()) {
            ensure!(
                safe_relative(Path::new(relative)),
                "The wallpaper project contains an unsafe file path."
            );
        }
    }
    // Every kind (scene included) must name a main file that is actually in the archive.
    let file = data["file"]
        .as_str()
        .filter(|value| !value.is_empty())
        .context("The wallpaper project does not specify its main file.")?;
    ensure!(
        safe_relative(Path::new(file)) && project.join(file).is_file(),
        "The archive is missing the wallpaper's main file."
    );
    Ok(project)
}

fn install_project(staging: tempfile::TempDir, project: &Path, destination: &Path) -> Result<()> {
    let previous = staging.path().join("previous");
    let has_previous = match fs::symlink_metadata(destination) {
        Ok(meta) => {
            ensure!(
                meta.is_dir() && !meta.is_symlink(),
                "The wallpaper destination is not a library folder."
            );
            fs::rename(destination, &previous)?;
            true
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };
    if let Err(err) = fs::rename(project, destination) {
        if has_previous && fs::rename(&previous, destination).is_err() {
            let backup = staging.keep().join("previous");
            bail!(
                "Could not install the wallpaper. Its previous files are in {}.",
                backup.display()
            );
        }
        return Err(err).context("Could not install the wallpaper.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::{write::SimpleFileOptions, ZipWriter};

    #[test]
    fn safe_relative_accepts_leading_curdir_only() {
        // A project.json preview/file of `./images/preview.jpg` is a
        // valid in-root path (leading CurDir dropped); traversal and
        // all-CurDir paths stay rejected.
        assert!(safe_relative(Path::new("./images/preview.jpg")));
        assert!(safe_relative(Path::new("./project.json")));
        assert!(safe_relative(Path::new("images/preview.jpg")));
        assert!(!safe_relative(Path::new(".")));
        assert!(!safe_relative(Path::new("./")));
        assert!(!safe_relative(Path::new("./../secret.jpg")));
        assert!(!safe_relative(Path::new("../secret.jpg")));
        assert!(!safe_relative(Path::new("/etc/passwd")));
        assert!(!safe_relative(Path::new("")));
    }

    #[test]
    fn safe_relative_rejects_windows_reserved_device_names() {
        // Mirrors the zip crate's `is_windows_reserved_device_name`:
        // trailing spaces/dots are trimmed from the stem before matching
        // (Win32 strips them), CONIN$/CONOUT$ count, and superscript
        // digits in COM¹/LPT² forms are devices too.
        for name in [
            "CON",
            "con.txt",
            "CON .txt",
            "COM1 .dat",
            "con...txt",
            "CONIN$.txt",
            "conout$.dat",
            "COM¹.dat",
            "LPT².jpg",
            "COM⁹",
            "clock$.txt",
            "CONFIG$.txt",
            "lpt9.bin",
        ] {
            assert!(
                !safe_relative(Path::new(name)),
                "{name} is a reserved device name"
            );
            assert!(
                !safe_relative(&Path::new("dir").join(name)),
                "nested {name} is a reserved device name"
            );
        }
        for name in [
            "contact.txt",
            "com0.txt",
            "lpt0.dat",
            "cone.png",
            "aux1.txt",
            ".con",
        ] {
            assert!(
                safe_relative(Path::new(name)),
                "{name} is not a reserved device name"
            );
        }
    }

    #[test]
    fn safe_relative_folds_dos_spellings_before_judging() {
        // Full `fold_dos_char` parity with local_import/VFS: every
        // folded spelling of a device name, trailing junk, illegal
        // character, or separator is rejected, while folded-safe
        // names still pass.
        for name in [
            "ＣＯＭ１.dat", // fullwidth COM1
            "COM①",         // circled digit one
            "COM₁",         // subscript digit one
            "𝐂𝐎𝐌𝟏.dat",     // mathematical bold COM1
            "ＣＯＮ",       // fullwidth CON
            "COM1．txt",    // fullwidth dot splits the stem
            "COM1。txt",    // ideographic full stop splits the stem
            "CON\u{3000}",  // ideographic space folds to trailing ' '
            "con\u{FF0E}",  // fullwidth full stop is trailing junk
            "COM1：x",      // fullwidth colon folds to ':'
            "foo＼bar",     // fullwidth backslash folds to '\\'
            "foo／bar",     // fullwidth solidus folds to '/'
            "aux\u{00A0}",  // NBSP folds to trailing ' '
        ] {
            assert!(
                !safe_relative(Path::new(name)),
                "{name} folds to a reserved/illegal/trailing form"
            );
        }
        for name in ["ｆｏｏ.txt", "normal-file.mp4", "com0.txt"] {
            assert!(
                safe_relative(Path::new(name)),
                "{name} folds to a safe name"
            );
        }
    }

    #[test]
    fn find_project_trims_padded_type() {
        // Parity with local_sync/local_import: a padded type still
        // classifies (an untrimmed read rejected the download).
        let stage = tempfile::tempdir().unwrap();
        let project = stage.path().join("item");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("project.json"),
            r#"{"type":" Video ","file":"wallpaper.mp4"}"#,
        )
        .unwrap();
        fs::write(project.join("wallpaper.mp4"), b"bytes").unwrap();
        assert_eq!(find_project(&project).unwrap(), project);
    }

    #[test]
    fn classifies_provider_replies() {
        let reply = |result: u32, status: &str| ProviderReply {
            result,
            id: Some("123456789".into()),
            game: Some("431960".into()),
            status: Some(status.into()),
            url: Some("https://ggntw.com/download/exampleKey1234567".into()),
        };
        assert_eq!(
            classify(reply(1, "1"), "123456789"),
            GuestAvailability::Available
        );
        assert_eq!(
            classify(reply(1, "0"), "123456789"),
            GuestAvailability::Unavailable
        );
        assert_eq!(
            classify(reply(10, "1"), "123456789"),
            GuestAvailability::Unavailable
        );
        // A ready reply for a *different* item is malformed for this id: unknown, not a
        // definitive unavailable (and not cached for ten minutes).
        assert_eq!(classify(reply(1, "1"), "999"), GuestAvailability::Unknown);
    }

    #[tokio::test]
    async fn availability_rejects_too_many_ids_and_serves_cache() {
        let many: Vec<String> = (0..31).map(|n| n.to_string()).collect();
        assert!(guest_availability(&many).await.is_err());
        availability_cache().lock().insert(
            "424242".into(),
            (Instant::now(), GuestAvailability::Available),
        );
        let got = guest_availability(&["424242".into(), "bad".into()])
            .await
            .unwrap();
        assert_eq!(got["424242"], GuestAvailability::Available);
        assert_eq!(got["bad"], GuestAvailability::Unknown);
    }

    #[test]
    fn accepts_only_the_requested_wallpaper_and_a_ggnetwork_key() {
        let reply = |id: &str, url: &str| ProviderReply {
            result: 1,
            id: Some(id.to_owned()),
            game: Some("431960".to_owned()),
            status: Some("1".to_owned()),
            url: Some(url.to_owned()),
        };
        let good = "https://ggntw.com/download/exampleKey1234567";
        assert_eq!(
            cdn_url(reply("123456789", good), "123456789")
                .unwrap()
                .host_str(),
            Some("cdn.ggntw.com")
        );
        let all: Vec<String> = cdn_urls(reply("123456789", good), "123456789")
            .unwrap()
            .iter()
            .map(|u| u.host_str().unwrap().to_string())
            .collect();
        assert_eq!(all, ["cdn.ggntw.com", "hk-cdn.ggntw.com", "cdn.ggntw.ru"]);
        assert!(cdn_urls(reply("123456789", good), "123456789")
            .unwrap()
            .iter()
            .all(|u| u.path() == "/exampleKey1234567"));
        assert!(cdn_url(reply("123456780", good), "123456789").is_err());
        assert!(cdn_url(
            reply(
                "123456789",
                "https://ggntw.com.example.com/download/exampleKey1234567"
            ),
            "123456789"
        )
        .is_err());
    }

    #[test]
    fn cdn_error_text_redacts_the_download_key() {
        let url = Url::parse("https://cdn.ggntw.com/exampleKey1234567").unwrap();
        // reqwest-style rendering embeds the full URL (key included):
        // neither the full URL nor the bare key may survive redaction.
        let err = "error sending request for url (https://cdn.ggntw.com/exampleKey1234567)";
        let redacted = redact_cdn_error(err, &url);
        assert!(!redacted.contains("exampleKey1234567"), "{redacted}");
        assert!(redacted.starts_with("error sending request"), "{redacted}");
        // A bare key mention outside a URL is redacted too.
        let bare = redact_cdn_error("key exampleKey1234567 rejected", &url);
        assert!(!bare.contains("exampleKey1234567"), "{bare}");
    }

    #[test]
    fn installs_a_wrapped_project_and_rejects_a_zip_escape() {
        let stage = tempfile::tempdir().unwrap();
        let archive = stage.path().join("test.zip");
        let mut writer = ZipWriter::new(File::create(&archive).unwrap());
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        writer.start_file("wrapper/project.json", options).unwrap();
        writer
            .write_all(br#"{"type":"video","file":"wallpaper.mp4"}"#)
            .unwrap();
        writer.start_file("wrapper/wallpaper.mp4", options).unwrap();
        writer.write_all(b"test video bytes").unwrap();
        writer.finish().unwrap();
        let output = stage.path().join("unpacked");
        unpack_archive(
            &archive,
            &output,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        let project = find_project(&output).unwrap();
        let destination = tempfile::tempdir().unwrap();
        let installed = destination.path().join("123456789");
        install_project(stage, &project, &installed).unwrap();
        assert_eq!(
            fs::read(installed.join("wallpaper.mp4")).unwrap(),
            b"test video bytes"
        );

        let stage = tempfile::tempdir().unwrap();
        let archive = stage.path().join("unsafe.zip");
        let mut writer = ZipWriter::new(File::create(&archive).unwrap());
        writer
            .start_file("../outside", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"unexpected").unwrap();
        writer.finish().unwrap();
        assert!(unpack_archive(
            &archive,
            &stage.path().join("unpacked"),
            &std::sync::atomic::AtomicBool::new(false)
        )
        .is_err());
        assert!(!stage.path().join("outside").exists());
    }

    #[test]
    fn unpack_duplicate_entries_are_last_wins() {
        // The same path twice in one archive: the later entry's bytes win
        // (the earlier extraction is removed before the `create_new`), in
        // a plain file and under a subdirectory alike. `ZipWriter`
        // refuses duplicate names at write time, so the second entries
        // are written under same-length placeholder names and patched in
        // place (local + central headers alike; CRCs cover data only).
        let stage = tempfile::tempdir().unwrap();
        let archive = stage.path().join("dup.zip");
        let mut writer = ZipWriter::new(File::create(&archive).unwrap());
        let options = SimpleFileOptions::default();
        writer.start_file("aaaa.txt", options).unwrap();
        writer.write_all(b"first").unwrap();
        writer.start_file("sub/one.txt", options).unwrap();
        writer.write_all(b"first-b").unwrap();
        writer.start_file("bbbb.txt", options).unwrap();
        writer.write_all(b"second-wins").unwrap();
        writer.start_file("sub/two.txt", options).unwrap();
        writer.write_all(b"second-b").unwrap();
        writer.finish().unwrap();
        let mut bytes = fs::read(&archive).unwrap();
        let patch = |bytes: &mut Vec<u8>, from: &[u8], to: &[u8]| {
            assert_eq!(from.len(), to.len());
            let mut i = 0;
            while i + from.len() <= bytes.len() {
                if &bytes[i..i + from.len()] == from {
                    bytes[i..i + from.len()].copy_from_slice(to);
                    i += to.len();
                } else {
                    i += 1;
                }
            }
        };
        patch(&mut bytes, b"bbbb.txt", b"aaaa.txt");
        patch(&mut bytes, b"sub/two.txt", b"sub/one.txt");
        fs::write(&archive, &bytes).unwrap();
        let output = stage.path().join("unpacked");
        unpack_archive(
            &archive,
            &output,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(fs::read(output.join("aaaa.txt")).unwrap(), b"second-wins");
        assert_eq!(fs::read(output.join("sub/one.txt")).unwrap(), b"second-b");
    }

    #[test]
    fn eocd_scan_skips_a_signature_planted_in_the_comment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spoof.zip");
        // Planted EOCD inside the comment: bogus counts, comment_len 0, but padding
        // follows it, so the exact comment-end arithmetic cannot match the tail.
        let mut fake = b"PK\x05\x06".to_vec();
        fake.extend([0u8; 4]);
        fake.extend(9999u16.to_le_bytes()); // +8 entries on this disk (bogus)
        fake.extend(9999u16.to_le_bytes()); // +10 total entries (bogus)
        fake.extend([0u8; 8]);
        fake.extend(0u16.to_le_bytes()); // +20 comment length
        let mut comment = fake;
        comment.extend_from_slice(b"padpad!");
        // A real 2-entry archive whose comment covers the planted signature.
        let mut writer = ZipWriter::new(File::create(&path).unwrap());
        writer.set_raw_comment(comment.into_boxed_slice()).unwrap();
        writer
            .start_file("a.txt", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"one").unwrap();
        writer
            .start_file("b.txt", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"two").unwrap();
        writer.finish().unwrap();
        assert_eq!(
            zip_entry_count_eocd(&path, &std::sync::atomic::AtomicBool::new(false)),
            Some((2, 0))
        );
    }

    #[test]
    fn eocd_scan_and_validate_accept_a_prepended_archive() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.zip");
        let mut writer = ZipWriter::new(File::create(&plain).unwrap());
        writer
            .start_file("wrapper/project.json", SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(br#"{"type":"video","file":"wallpaper.mp4"}"#)
            .unwrap();
        writer.finish().unwrap();
        // Prepend junk (an SFX-style stub): the EOCD's declared CD offset
        // does not account for it, so the archive offset must be derived
        // from the EOCD/CD positions (here: the 8 junk bytes).
        let mut bytes = b"JUNKJUNK".to_vec();
        bytes.extend_from_slice(&fs::read(&plain).unwrap());
        let path = dir.path().join("prepended.zip");
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            zip_entry_count_eocd(&path, &std::sync::atomic::AtomicBool::new(false)),
            Some((1, 8))
        );
        assert!(validate_archive(&path, &std::sync::atomic::AtomicBool::new(false)).is_ok());
    }

    #[test]
    fn validate_resolves_zip64_sentinel_local_offset_in_prepended_archive() {
        // Absolute-offset prepended archive whose CDFH local-offset field
        // carries the ZIP64 sentinel (0xFFFFFFFF): the real offset lives in
        // the ZIP64 extra field (0x0001). The magic fallback must resolve
        // it there instead of failing every mirror at the sentinel value.
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.zip");
        let mut writer = ZipWriter::new(File::create(&plain).unwrap());
        writer
            .start_file("a.txt", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"hello").unwrap();
        writer.finish().unwrap();
        let orig = fs::read(&plain).unwrap();
        let cdfh_pos = orig
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("central directory header");
        let name_len = u16::from_le_bytes([orig[cdfh_pos + 28], orig[cdfh_pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([orig[cdfh_pos + 30], orig[cdfh_pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([orig[cdfh_pos + 32], orig[cdfh_pos + 33]]) as usize;
        let tail_start = cdfh_pos + 46 + name_len + extra_len + comment_len;
        let prepend_len = 8u64;
        let mut bytes = b"JUNKJUNK".to_vec();
        bytes.extend_from_slice(&orig[..cdfh_pos]);
        // Rebuilt CDFH: sentinel local offset + ZIP64 extra carrying the
        // absolute local-header offset (the prepended length).
        let mut hdr = orig[cdfh_pos..cdfh_pos + 46].to_vec();
        hdr[42..46].copy_from_slice(&u32::MAX.to_le_bytes());
        let new_extra_len = (extra_len + 12) as u16;
        hdr[30..32].copy_from_slice(&new_extra_len.to_le_bytes());
        bytes.extend_from_slice(&hdr);
        bytes.extend_from_slice(&orig[cdfh_pos + 46..cdfh_pos + 46 + name_len]);
        bytes.extend_from_slice(&1u16.to_le_bytes()); // extra id 0x0001
        bytes.extend_from_slice(&8u16.to_le_bytes()); // one u64 follows
        bytes.extend_from_slice(&prepend_len.to_le_bytes());
        bytes.extend_from_slice(&orig[cdfh_pos + 46 + name_len..tail_start]);
        bytes.extend_from_slice(&orig[tail_start..]);
        // EOCD: CD offset becomes absolute (+prepend), CD size grows by the
        // inserted extra field.
        let eocd_pos = bytes
            .windows(4)
            .rposition(|w| w == b"PK\x05\x06")
            .expect("end of central directory");
        let cd_size = u32::from_le_bytes([
            bytes[eocd_pos + 12],
            bytes[eocd_pos + 13],
            bytes[eocd_pos + 14],
            bytes[eocd_pos + 15],
        ]) + 12;
        bytes[eocd_pos + 12..eocd_pos + 16].copy_from_slice(&cd_size.to_le_bytes());
        let cd_offset = u32::from_le_bytes([
            bytes[eocd_pos + 16],
            bytes[eocd_pos + 17],
            bytes[eocd_pos + 18],
            bytes[eocd_pos + 19],
        ]) + prepend_len as u32;
        bytes[eocd_pos + 16..eocd_pos + 20].copy_from_slice(&cd_offset.to_le_bytes());
        let path = dir.path().join("prepended-zip64.zip");
        fs::write(&path, &bytes).unwrap();
        assert!(validate_archive(&path, &std::sync::atomic::AtomicBool::new(false)).is_ok());
    }

    #[test]
    fn validate_zip64_magic_uses_extra_after_name_and_last_zip64_block() {
        // CDFH layout is name -> extra -> COMMENT: the extra fields start
        // right after the name, so a nonzero comment length must not shift
        // the walk. And when the extra carries duplicate ZIP64 (0x0001)
        // blocks, the LAST header_start wins (zip's rule): the first block
        // here carries a bogus offset, the second the real prepend length.
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.zip");
        let mut writer = ZipWriter::new(File::create(&plain).unwrap());
        writer
            .start_file("a.txt", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"hello").unwrap();
        writer.finish().unwrap();
        let orig = fs::read(&plain).unwrap();
        let cdfh_pos = orig
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("central directory header");
        let name_len = u16::from_le_bytes([orig[cdfh_pos + 28], orig[cdfh_pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([orig[cdfh_pos + 30], orig[cdfh_pos + 31]]) as usize;
        let orig_comment_len =
            u16::from_le_bytes([orig[cdfh_pos + 32], orig[cdfh_pos + 33]]) as usize;
        assert_eq!(orig_comment_len, 0, "fixture assumes an uncommented entry");
        let tail_start = cdfh_pos + 46 + name_len + extra_len;
        let prepend_len = 8u64;
        let mut bytes = b"JUNKJUNK".to_vec();
        bytes.extend_from_slice(&orig[..cdfh_pos]);
        let mut hdr = orig[cdfh_pos..cdfh_pos + 46].to_vec();
        hdr[42..46].copy_from_slice(&u32::MAX.to_le_bytes());
        // Two ZIP64 blocks (4-byte field header + 8-byte value each,
        // 24 bytes total) precede the original extra; the entry comment
        // (4 bytes) trails the whole extra field.
        let new_extra_len = (extra_len + 24) as u16;
        hdr[30..32].copy_from_slice(&new_extra_len.to_le_bytes());
        hdr[32..34].copy_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&hdr);
        bytes.extend_from_slice(&orig[cdfh_pos + 46..cdfh_pos + 46 + name_len]);
        bytes.extend_from_slice(&1u16.to_le_bytes()); // extra id 0x0001 (bogus)
        bytes.extend_from_slice(&8u16.to_le_bytes());
        bytes.extend_from_slice(&9999u64.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes()); // extra id 0x0001 (real)
        bytes.extend_from_slice(&8u16.to_le_bytes());
        bytes.extend_from_slice(&prepend_len.to_le_bytes());
        bytes.extend_from_slice(&orig[cdfh_pos + 46 + name_len..tail_start]);
        bytes.extend_from_slice(b"CMNT");
        bytes.extend_from_slice(&orig[tail_start..]);
        let eocd_pos = bytes
            .windows(4)
            .rposition(|w| w == b"PK\x05\x06")
            .expect("end of central directory");
        let cd_size = u32::from_le_bytes([
            bytes[eocd_pos + 12],
            bytes[eocd_pos + 13],
            bytes[eocd_pos + 14],
            bytes[eocd_pos + 15],
        ]) + 28;
        bytes[eocd_pos + 12..eocd_pos + 16].copy_from_slice(&cd_size.to_le_bytes());
        let cd_offset = u32::from_le_bytes([
            bytes[eocd_pos + 16],
            bytes[eocd_pos + 17],
            bytes[eocd_pos + 18],
            bytes[eocd_pos + 19],
        ]) + prepend_len as u32;
        bytes[eocd_pos + 16..eocd_pos + 20].copy_from_slice(&cd_offset.to_le_bytes());
        let path = dir.path().join("prepended-zip64-comment.zip");
        fs::write(&path, &bytes).unwrap();
        let verdict = validate_archive(&path, &std::sync::atomic::AtomicBool::new(false));
        assert!(verdict.is_ok(), "validate_archive: {verdict:?}");
    }

    #[test]
    fn validate_zip64_magic_accepts_overlong_declared_extra_field() {
        // Same prepended sentinel archive as the ZIP64 offset test, but
        // the ZIP64 extra field DECLARES 100 bytes while only the 8
        // sentinel bytes are present inside the extra field: the
        // prescan (and zip) accept it, so the magic fallback must read
        // the offset from the present sentinel bytes instead of
        // breaking out of the walk at the overrun.
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.zip");
        let mut writer = ZipWriter::new(File::create(&plain).unwrap());
        writer
            .start_file("a.txt", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"hello").unwrap();
        writer.finish().unwrap();
        let orig = fs::read(&plain).unwrap();
        let cdfh_pos = orig
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("central directory header");
        let name_len = u16::from_le_bytes([orig[cdfh_pos + 28], orig[cdfh_pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([orig[cdfh_pos + 30], orig[cdfh_pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([orig[cdfh_pos + 32], orig[cdfh_pos + 33]]) as usize;
        let tail_start = cdfh_pos + 46 + name_len + extra_len + comment_len;
        let prepend_len = 8u64;
        let mut bytes = b"JUNKJUNK".to_vec();
        bytes.extend_from_slice(&orig[..cdfh_pos]);
        let mut hdr = orig[cdfh_pos..cdfh_pos + 46].to_vec();
        hdr[42..46].copy_from_slice(&u32::MAX.to_le_bytes());
        let new_extra_len = (extra_len + 12) as u16;
        hdr[30..32].copy_from_slice(&new_extra_len.to_le_bytes());
        bytes.extend_from_slice(&hdr);
        bytes.extend_from_slice(&orig[cdfh_pos + 46..cdfh_pos + 46 + name_len]);
        bytes.extend_from_slice(&1u16.to_le_bytes()); // extra id 0x0001
        bytes.extend_from_slice(&100u16.to_le_bytes()); // DECLARED size overruns
        bytes.extend_from_slice(&prepend_len.to_le_bytes()); // 8 present bytes
        bytes.extend_from_slice(&orig[cdfh_pos + 46 + name_len..tail_start]);
        bytes.extend_from_slice(&orig[tail_start..]);
        let eocd_pos = bytes
            .windows(4)
            .rposition(|w| w == b"PK\x05\x06")
            .expect("end of central directory");
        let cd_size = u32::from_le_bytes([
            bytes[eocd_pos + 12],
            bytes[eocd_pos + 13],
            bytes[eocd_pos + 14],
            bytes[eocd_pos + 15],
        ]) + 12;
        bytes[eocd_pos + 12..eocd_pos + 16].copy_from_slice(&cd_size.to_le_bytes());
        let cd_offset = u32::from_le_bytes([
            bytes[eocd_pos + 16],
            bytes[eocd_pos + 17],
            bytes[eocd_pos + 18],
            bytes[eocd_pos + 19],
        ]) + prepend_len as u32;
        bytes[eocd_pos + 16..eocd_pos + 20].copy_from_slice(&cd_offset.to_le_bytes());
        let path = dir.path().join("prepended-zip64-overlong.zip");
        fs::write(&path, &bytes).unwrap();
        let verdict = validate_archive(&path, &std::sync::atomic::AtomicBool::new(false));
        assert!(verdict.is_ok(), "validate_archive: {verdict:?}");
    }

    #[test]
    fn eocd_scan_resolves_the_zip64_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let build = |total: u64| {
            let path = dir.path().join(format!("zip64-{total}.zip"));
            // A real 2-entry central directory (2 * 46-byte CDFH headers with
            // zero-length names) immediately before the ZIP64 record, so the
            // candidate's CD walk ends exactly at the record.
            let mut prefix = Vec::new();
            for _ in 0..2 {
                prefix.extend_from_slice(b"PK\x01\x02");
                prefix.extend([0u8; 42]);
            }
            let record_offset = prefix.len() as u64;
            // ZIP64 EOCD record (56 bytes): counts at +24/+32, CD size/offset at
            // +40/+48 (2 entries * 46-byte CD headers = 92 bytes at offset 0 fits
            // exactly before the record at 92).
            let mut record = vec![0u8; 56];
            record[..4].copy_from_slice(b"PK\x06\x06");
            record[4..12].copy_from_slice(&44u64.to_le_bytes());
            record[24..32].copy_from_slice(&total.to_le_bytes());
            record[32..40].copy_from_slice(&total.to_le_bytes());
            record[40..48].copy_from_slice(&92u64.to_le_bytes());
            record[48..56].copy_from_slice(&0u64.to_le_bytes());
            // ZIP64 locator (20 bytes) pointing at the record.
            let mut locator = Vec::new();
            locator.extend_from_slice(b"PK\x06\x07");
            locator.extend(0u32.to_le_bytes());
            locator.extend(record_offset.to_le_bytes());
            locator.extend(1u32.to_le_bytes());
            // Plain EOCD with the 0xFFFF/0xFFFFFFFF sentinels.
            let mut eocd = b"PK\x05\x06".to_vec();
            eocd.extend([0u8; 4]);
            eocd.extend(0xFFFFu16.to_le_bytes());
            eocd.extend(0xFFFFu16.to_le_bytes());
            eocd.extend(u32::MAX.to_le_bytes());
            eocd.extend(u32::MAX.to_le_bytes());
            eocd.extend(0u16.to_le_bytes());
            let mut bytes = prefix;
            bytes.extend_from_slice(&record);
            bytes.extend_from_slice(&locator);
            bytes.extend_from_slice(&eocd);
            std::fs::write(&path, &bytes).unwrap();
            path
        };
        // A ZIP64-consistent small count validates and is returned.
        assert_eq!(
            zip_entry_count_eocd(&build(2), &std::sync::atomic::AtomicBool::new(false)),
            Some((2, 0))
        );
        // A huge ZIP64 claim whose CD cannot fit before the record is NOT a viable
        // candidate (the zip crate rejects it too): the scan fails closed with an
        // over-cap count, and the pre-parse cap rejects without opening the archive.
        let huge = build(99999);
        // The scan must fail closed with an explicit over-cap count —
        // `Some(c > MAX_ENTRIES)` — not `None`, which callers could
        // mistake for "no usable EOCD" rather than a proven over-cap claim.
        let (count, _offset) =
            zip_entry_count_eocd(&huge, &std::sync::atomic::AtomicBool::new(false))
                .expect("over-cap ZIP64 claim must resolve to Some(over-cap count)");
        assert!(
            count > MAX_ENTRIES as u64,
            "count {count} must exceed the cap"
        );
        assert!(validate_archive(&huge, &std::sync::atomic::AtomicBool::new(false)).is_err());
    }

    #[test]
    fn validate_rejects_an_entry_whose_data_exceeds_its_declared_size() {
        // The central directory declares 4 bytes but the entry data holds
        // far more (a lying/sentinel size): validation must fail closed
        // instead of trusting the declared size — and the CRC read loop
        // aborts as soon as the decompressed bytes pass the declared size
        // rather than reading to EOF first.
        let stage = tempfile::tempdir().unwrap();
        let archive = stage.path().join("oversize.zip");
        let mut writer = ZipWriter::new(File::create(&archive).unwrap());
        writer
            .start_file("wrapper/project.json", SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(br#"{"type":"video","file":"w","pad":"aaaaaaaaaaaaaaaaaaaa"}"#)
            .unwrap();
        writer.finish().unwrap();
        let mut bytes = fs::read(&archive).unwrap();
        // Patch the CDFH uncompressed-size field (+24) down to 4.
        let cd = bytes
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("central directory present");
        bytes[cd + 24..cd + 28].copy_from_slice(&4u32.to_le_bytes());
        fs::write(&archive, &bytes).unwrap();
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        assert!(validate_archive(&archive, &cancelled).is_err());
    }

    #[test]
    fn validate_rejects_unsafe_paths_and_accepts_a_good_archive() {
        let stage = tempfile::tempdir().unwrap();
        let archive = stage.path().join("unsafe.zip");
        let mut writer = ZipWriter::new(File::create(&archive).unwrap());
        writer
            .start_file("../outside", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"unexpected").unwrap();
        writer.finish().unwrap();
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        assert!(validate_archive(&archive, &cancelled).is_err());

        let good = stage.path().join("good.zip");
        let mut writer = ZipWriter::new(File::create(&good).unwrap());
        writer
            .start_file("wrapper/project.json", SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(br#"{"type":"video","file":"wallpaper.mp4"}"#)
            .unwrap();
        writer.finish().unwrap();
        assert!(validate_archive(&good, &cancelled).is_ok());
        // Cancellation is honoured even before the CRC pass gets going.
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        assert!(validate_archive(&good, &cancelled).is_err());
    }

    #[test]
    fn dense_cdfh_filler_fails_closed_before_ziparchive() {
        // Non-abutting plain EOCD (cd_size 0, so zip would fall back to
        // collecting EVERY `PK\x01\x02` in `[cd_off, eocd)`) over dense
        // signature filler: the prescan's own bounded count trips the
        // entry budget and rejects as over-cap instead of letting
        // `ZipArchive::new` build the position list.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dense.zip");
        let mut bytes = Vec::new();
        for _ in 0..(MAX_ENTRIES + 100) {
            bytes.extend_from_slice(b"PK\x01\x02");
        }
        let mut eocd = b"PK\x05\x06".to_vec();
        eocd.extend([0u8; 4]);
        eocd.extend(1u16.to_le_bytes());
        eocd.extend(1u16.to_le_bytes());
        eocd.extend(0u32.to_le_bytes()); // cd_size: deliberately non-abutting
        eocd.extend(0u32.to_le_bytes()); // cd_off at the filler start
        eocd.extend(0u16.to_le_bytes());
        bytes.extend_from_slice(&eocd);
        fs::write(&path, &bytes).unwrap();
        let err = validate_archive(&path, &std::sync::atomic::AtomicBool::new(false))
            .unwrap_err()
            .to_string();
        assert!(err.contains("too many files"), "unexpected error: {err}");
    }

    #[test]
    fn zip64_over_cap_total_surfaces_before_walk_fallback() {
        // A ZIP64 candidate declaring 13_000 entries whose CD does not
        // walk (zero filler), ahead of a small valid plain archive: the
        // old walk-first order fell back to the plain EOCD and let
        // `ZipArchive::new` preallocate for the over-cap candidate; the
        // over-cap verdict must now surface from the prescan itself.
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("small.zip");
        let mut writer = ZipWriter::new(File::create(&plain).unwrap());
        writer
            .start_file("wrapper/project.json", SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(br#"{"type":"video","file":"w.mp4"}"#)
            .unwrap();
        writer.finish().unwrap();
        let small = fs::read(&plain).unwrap();
        let total: u64 = 13_000;
        let fit_end = total * 46;
        let mut bytes = vec![0u8; fit_end as usize];
        bytes.extend_from_slice(&small);
        let record_offset = bytes.len() as u64;
        assert!(record_offset >= fit_end);
        let mut record = vec![0u8; 56];
        record[..4].copy_from_slice(b"PK\x06\x06");
        record[4..12].copy_from_slice(&44u64.to_le_bytes());
        record[24..32].copy_from_slice(&total.to_le_bytes());
        record[32..40].copy_from_slice(&total.to_le_bytes());
        record[40..48].copy_from_slice(&(total * 46).to_le_bytes());
        record[48..56].copy_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&record);
        let mut locator = Vec::new();
        locator.extend_from_slice(b"PK\x06\x07");
        locator.extend(0u32.to_le_bytes());
        locator.extend(record_offset.to_le_bytes());
        locator.extend(1u32.to_le_bytes());
        bytes.extend_from_slice(&locator);
        let mut eocd = b"PK\x05\x06".to_vec();
        eocd.extend([0u8; 4]);
        eocd.extend(0xFFFFu16.to_le_bytes());
        eocd.extend(0xFFFFu16.to_le_bytes());
        eocd.extend(u32::MAX.to_le_bytes());
        eocd.extend(u32::MAX.to_le_bytes());
        eocd.extend(0u16.to_le_bytes());
        bytes.extend_from_slice(&eocd);
        let path = dir.path().join("zip64-overcap.zip");
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            zip_entry_count_eocd(&path, &std::sync::atomic::AtomicBool::new(false)),
            Some((total, 0))
        );
        let err = validate_archive(&path, &std::sync::atomic::AtomicBool::new(false))
            .unwrap_err()
            .to_string();
        assert!(err.contains("too many files"), "unexpected error: {err}");
    }
}
