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
    ensure!(
        expected.is_none_or(|size| size <= MAX_ARCHIVE_BYTES),
        "This wallpaper exceeds the 2 GiB guest download limit."
    );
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
        }
        received += chunk.len() as u64;
        ensure!(
            received <= MAX_ARCHIVE_BYTES,
            "This wallpaper exceeds the 2 GiB guest download limit."
        );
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
                match tokio::task::spawn_blocking(move || validate_archive(&validate_path)).await {
                    Ok(Ok(())) => {
                        downloaded = true;
                        break;
                    }
                    Ok(Err(err)) => {
                        last_error = format!("corrupt archive: {err}");
                        tracing::warn!(
                            "GGNetwork server {} returned a corrupt archive: {err}; trying the next server",
                            url.host_str().unwrap_or_default()
                        );
                    }
                    Err(join_err) => {
                        last_error = format!("archive validation failed: {join_err}");
                        tracing::warn!(
                            "GGNetwork server {} archive validation did not finish: {join_err}; trying the next server",
                            url.host_str().unwrap_or_default()
                        );
                    }
                }
            }
            Err(err) => {
                last_error = err.to_string();
                if last_error.contains("2 GiB") {
                    return Err(err);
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
    tokio::task::spawn_blocking(move || {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("Download cancelled.");
        }
        let extracted = staging.path().join("unpacked");
        unpack_archive(&archive_path, &extracted, &cancelled)?;
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("Download cancelled.");
        }
        let project = find_project(&extracted)?;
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
/// is found (or it carries the ZIP64 0xFFFF sentinel, where the count lives in the
/// ZIP64 record and the post-parse check in [`unpack_archive`] still applies).
fn zip_entry_count_eocd(archive_path: &Path) -> Option<u32> {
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
        if &tail[i..i + 4] == b"PK\x05\x06" {
            let total = u16::from_le_bytes([tail[i + 10], tail[i + 11]]) as u32;
            return (total != 0xFFFF).then_some(total);
        }
    }
    None
}

/// Mirror-acceptance validation: entry-count pre-scan, full central-directory
/// parse, extracted-size bound from CD metadata, and CRC verification of a
/// spread sample of entries (reading to EOF makes the zip reader check each
/// entry's CRC). A corrupt/truncated archive is rejected here so the caller
/// tries the next mirror.
fn validate_archive(archive_path: &Path) -> Result<()> {
    if let Some(count) = zip_entry_count_eocd(archive_path) {
        ensure!(
            (count as usize) <= MAX_ENTRIES,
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
    let total_size: u64 = (0..archive.len())
        .filter_map(|i| archive.by_index_raw(i).ok().map(|e| e.size()))
        .fold(0u64, |acc, s| acc.saturating_add(s));
    ensure!(
        total_size <= MAX_EXTRACTED_BYTES,
        "The wallpaper archive exceeds the 4 GiB extraction limit."
    );
    // CRC-sample: first, last, middle, and an even spread (<= 16 entries).
    let len = archive.len();
    let mut sample: Vec<usize> = Vec::new();
    for step in 0..16usize {
        let idx = step * len / 16;
        if !sample.contains(&idx) {
            sample.push(idx);
        }
    }
    if !sample.contains(&(len - 1)) {
        sample.push(len - 1);
    }
    let mut buf = [0u8; 64 * 1024];
    for idx in sample {
        let mut entry = archive
            .by_index(idx)
            .context("The wallpaper archive is corrupt.")?;
        loop {
            let read = entry
                .read(&mut buf)
                .context("The wallpaper archive is corrupt.")?;
            if read == 0 {
                break;
            }
        }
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
            (count as usize) <= MAX_ENTRIES,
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
}
