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
    for id in todo {
        let (client, gate) = (client.clone(), gate.clone());
        set.spawn(async move {
            let _permit = gate.acquire_owned().await;
            let value = probe(&client, &id).await;
            (id, value)
        });
    }
    while let Some(Ok((id, value))) = set.join_next().await {
        availability_cache()
            .lock()
            .insert(id.clone(), (Instant::now(), value));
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
        Ok(Err(err)) => bail!("GGNetwork server {host}: {err}"),
        Err(_) => bail!("GGNetwork server {host} did not answer in time"),
    };
    let expected = response.content_length();
    if expected.is_some_and(|size| size > MAX_ARCHIVE_BYTES) {
        return Err(archive_too_large());
    }
    let mut file = tokio::fs::File::create(archive_path).await?;
    let mut received = 0u64;
    let mut last_report = 0.0;
    // First bytes buffered to validate the ZIP magic before this mirror is accepted:
    // an empty or non-ZIP 200 (error page) must fall through to the next mirror instead
    // of failing later at unpack with healthy mirrors untried.
    let mut magic_prefix: Vec<u8> = Vec::with_capacity(4);
    while let Some(chunk) = tokio::time::timeout(CDN_IDLE_TIMEOUT, response.chunk())
        .await
        .map_err(|_| anyhow::anyhow!("The GGNetwork download stopped responding."))?
        .map_err(|_| anyhow::anyhow!("The GGNetwork download was interrupted."))?
    {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("Download cancelled.");
        }
        if magic_prefix.len() < 4 {
            let take = (4 - magic_prefix.len()).min(chunk.len());
            magic_prefix.extend_from_slice(&chunk[..take]);
            // Reject a non-ZIP first response (error page) as soon as the magic
            // is complete, instead of downloading the whole body first: this
            // mirror is never going to become acceptable.
            if magic_prefix.len() == 4 {
                ensure!(
                    magic_prefix == b"PK\x03\x04",
                    "GGNetwork server {host} did not return a ZIP archive."
                );
            }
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
        received >= 4 && magic_prefix == b"PK\x03\x04",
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
                // Content-Length + PK magic are not acceptance: parse the central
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
                    let _ = fs::remove_dir_all(&extracted);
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
                last_error = err.to_string();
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
                    "GGNetwork server {}: {err}; trying the next server",
                    url.host_str().unwrap_or_default()
                );
            }
        }
    }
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

fn safe_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|component| {
            let Component::Normal(name) = component else {
                return false;
            };
            let Some(name) = name.to_str() else {
                return false;
            };
            if name.ends_with(['.', ' '])
                || name.chars().any(|c| {
                    c.is_control() || matches!(c, '\\' | ':' | '*' | '?' | '<' | '>' | '|' | '"')
                })
            {
                return false;
            }
            let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
            !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !(stem.len() == 4
                    && (stem.starts_with("COM") || stem.starts_with("LPT"))
                    && stem.as_bytes()[3].is_ascii_digit())
        })
}

/// Total-entry count from the ZIP End-of-Central-Directory record, read from the
/// file tail WITHOUT parsing the whole central directory: `ZipArchive::new` walks
/// every CD entry before the caller can check [`MAX_ENTRIES`], so an archive
/// declaring millions of entries would burn that work first. `None` when no EOCD
/// is found (or a ZIP64 sentinel carries no usable ZIP64 record, where the
/// post-parse check in [`unpack_archive`] still applies).
///
/// A candidate signature is only accepted as THE EOCD when its comment-length
/// field exactly accounts for the remaining tail bytes (`22 + comment_len`):
/// a signature planted inside the archive comment (or anywhere in the tail)
/// fails that arithmetic and the scan keeps looking backwards for the real
/// record. The ZIP64 0xFFFF sentinel is resolved through the ZIP64 EOCD
/// locator (the 20 bytes immediately before the EOCD) to the ZIP64 record,
/// whose 8-byte total-entries field is the count.
fn zip_entry_count_eocd(archive_path: &Path) -> Option<u64> {
    let mut file = File::open(archive_path).ok()?;
    let len = file.metadata().ok()?.len();
    if len < 22 {
        return None;
    }
    let tail_len = len.min(22 + 65_535) as usize;
    file.seek(SeekFrom::Start(len - tail_len as u64)).ok()?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail).ok()?;
    // Scan backwards for the EOCD signature; the total-entries field is at +10.
    for i in (0..=tail.len() - 22).rev() {
        if &tail[i..i + 4] != b"PK\x05\x06" {
            continue;
        }
        let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
        if tail.len() - i != 22 + comment_len {
            // Signature inside the comment (or a truncated tail): not the EOCD.
            continue;
        }
        let total = u16::from_le_bytes([tail[i + 10], tail[i + 11]]);
        if total != 0xFFFF {
            return Some(u64::from(total));
        }
        // ZIP64 sentinel: the locator sits in the 20 bytes right before this EOCD.
        if i < 20 || &tail[i - 20..i - 16] != b"PK\x06\x07" {
            return None;
        }
        let zip64_offset = u64::from_le_bytes(tail[i - 12..i - 4].try_into().ok()?);
        if zip64_offset.checked_add(56).is_none_or(|end| end > len) {
            return None;
        }
        let mut record = [0u8; 56];
        file.seek(SeekFrom::Start(zip64_offset)).ok()?;
        file.read_exact(&mut record).ok()?;
        if &record[..4] != b"PK\x06\x06" {
            return None;
        }
        // ZIP64 EOCD record: version fields (4) + disks (8) precede the 8-byte
        // per-disk and total entry counts at +24/+32.
        return Some(u64::from_le_bytes(record[32..40].try_into().ok()?));
    }
    None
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
    if let Some(count) = zip_entry_count_eocd(archive_path) {
        ensure!(
            count <= MAX_ENTRIES as u64,
            "The wallpaper archive contains too many files."
        );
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
        }
        ensure!(
            bytes_read == declared_size,
            "The wallpaper archive is corrupt."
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
    if let Some(count) = zip_entry_count_eocd(archive_path) {
        ensure!(
            count <= MAX_ENTRIES as u64,
            "The wallpaper archive contains too many files."
        );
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
    let kind = data["type"].as_str().unwrap_or("").to_ascii_lowercase();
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
    fn eocd_scan_skips_a_signature_planted_in_the_comment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spoof.zip");
        // Planted EOCD inside the comment: bogus count 9999, comment_len 0, but
        // padding follows it, so its length arithmetic cannot match the tail.
        let mut fake = b"PK\x05\x06".to_vec();
        fake.extend([0u8; 6]);
        fake.extend(9999u16.to_le_bytes()); // +10 total entries (bogus)
        fake.extend([0u8; 8]);
        fake.extend(0u16.to_le_bytes()); // +20 comment length
        let mut comment = fake;
        comment.extend_from_slice(b"padpad!");
        // Real EOCD: total 2 entries, comment covering the planted signature.
        let mut real = b"PK\x05\x06".to_vec();
        real.extend([0u8; 4]);
        real.extend(2u16.to_le_bytes());
        real.extend(2u16.to_le_bytes());
        real.extend([0u8; 8]);
        real.extend((comment.len() as u16).to_le_bytes());
        let mut bytes = b"PK\x03\x04payload".to_vec();
        bytes.extend_from_slice(&real);
        bytes.extend_from_slice(&comment);
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(zip_entry_count_eocd(&path), Some(2));
    }

    #[test]
    fn eocd_scan_resolves_the_zip64_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zip64.zip");
        let prefix = b"PK\x03\x04payload";
        let record_offset = prefix.len() as u64;
        // ZIP64 EOCD record (56 bytes): total entries 99999 at +32.
        let mut record = vec![0u8; 56];
        record[..4].copy_from_slice(b"PK\x06\x06");
        record[4..12].copy_from_slice(&44u64.to_le_bytes());
        record[24..32].copy_from_slice(&99999u64.to_le_bytes());
        record[32..40].copy_from_slice(&99999u64.to_le_bytes());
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
        let mut bytes = prefix.to_vec();
        bytes.extend_from_slice(&record);
        bytes.extend_from_slice(&locator);
        bytes.extend_from_slice(&eocd);
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(zip_entry_count_eocd(&path), Some(99999));
        // And the pre-parse cap rejects it without opening the archive.
        assert!(validate_archive(&path, &std::sync::atomic::AtomicBool::new(false)).is_err());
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
}
