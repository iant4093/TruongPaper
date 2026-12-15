//! Video runtime.
//!
//! Standalone `"type": "video"` wallpapers are played by the OS webview through
//! `wpe://localhost/__video_host__.html` (see [`crate::web_runtime::video_host_url`]); WKWebView
//! decodes with VideoToolbox and WebView2 with D3D11VA. This module holds the device-free
//! playback rules shared with that page (speed clamp, mute/volume), a drift-free loop clock, the
//! embedded `.tex` MP4 (`free_image_format == 35`) cache extraction, and the CPU-frame upload path
//! into a `wgpu::Texture` used by scene layers whose texture is an embedded MP4.

use std::borrow::Cow;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use truongpaper_we_formats::ParsedTex;

/// Slowest playback rate exposed to the user.
pub const MIN_PLAYBACK_SPEED: f32 = 0.1;
/// Fastest playback rate exposed to the user.
pub const MAX_PLAYBACK_SPEED: f32 = 2.0;
/// Volumes at or below this are treated as muted (same rule as `video-wallpaper-host.html`).
pub const MUTE_VOLUME_THRESHOLD: f32 = 0.001;

/// Clamps a playback rate to `0.1..=2.0`. NaN and infinities fall back to `1.0`.
pub fn clamp_playback_speed(speed: f32) -> f32 {
    if speed.is_finite() {
        speed.clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED)
    } else {
        1.0
    }
}

/// Clamps a volume to `0..=1`. NaN becomes `0.0` (silent).
pub fn clamp_volume(volume: f32) -> f32 {
    if volume.is_nan() {
        0.0
    } else {
        volume.clamp(0.0, 1.0)
    }
}

/// Per-monitor playback settings for video sources (from `UniversalAdjustments`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoPlaybackSettings {
    pub speed: f32,
    pub volume: f32,
    pub muted: bool,
}

impl Default for VideoPlaybackSettings {
    fn default() -> Self {
        Self {
            speed: 1.0,
            volume: 1.0,
            muted: false,
        }
    }
}

impl VideoPlaybackSettings {
    /// Returns a copy with speed and volume clamped to their valid ranges.
    pub fn clamped(self) -> Self {
        Self {
            speed: clamp_playback_speed(self.speed),
            volume: clamp_volume(self.volume),
            muted: self.muted,
        }
    }

    /// `true` when the player should be muted: explicitly muted or volume `<= 0.001`.
    pub fn is_effectively_muted(&self) -> bool {
        // `volume.is_nan()` also counts as muted.
        self.muted || self.volume.is_nan() || self.volume <= MUTE_VOLUME_THRESHOLD
    }

    /// Volume to hand to the decoder: `0.0` when muted, otherwise the clamped volume.
    pub fn effective_volume(&self) -> f32 {
        if self.is_effectively_muted() {
            0.0
        } else {
            clamp_volume(self.volume)
        }
    }
}

/// Gapless loop clock for a video of known duration. Positions are kept in `f64` and wrapped with
/// a modulo so long sessions do not accumulate drift.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoLoopClock {
    pub duration_secs: f64,
    pub position_secs: f64,
    pub paused: bool,
}

impl VideoLoopClock {
    pub fn new(duration_secs: f64) -> Self {
        Self {
            duration_secs,
            position_secs: 0.0,
            paused: false,
        }
    }

    fn has_valid_duration(&self) -> bool {
        self.duration_secs.is_finite() && self.duration_secs > 0.0
    }

    /// Advances by `dt_secs * clamp_playback_speed(speed)` and returns how many times playback
    /// wrapped back to the start. Paused clocks, non-positive or non-finite `dt`, and clocks with
    /// a duration `<= 0` do not move (position is pinned to `0` for an invalid duration).
    pub fn advance(&mut self, dt_secs: f64, speed: f32) -> u32 {
        if !self.has_valid_duration() {
            self.position_secs = 0.0;
            return 0;
        }
        if self.paused || !dt_secs.is_finite() || dt_secs <= 0.0 {
            // Sanitise even on the early return: a poisoned (non-finite or
            // negative) preset position must not survive paused/invalid-dt
            // calls forever just because the clock never advances past here.
            // A finite position at/past the duration wraps into range too,
            // so a preset `position >= duration` cannot sit unplayed past
            // the loop boundary on every paused call.
            if !self.position_secs.is_finite() || self.position_secs < 0.0 {
                self.position_secs = 0.0;
            } else if self.position_secs >= self.duration_secs {
                let wrapped = self.position_secs.rem_euclid(self.duration_secs);
                self.position_secs = if wrapped.is_finite() { wrapped } else { 0.0 };
            }
            return 0;
        }
        // Guarded arithmetic: a non-finite/subnormal preset position, a huge
        // `dt` product overflowing to infinity, or a subnormal duration
        // dividing to infinity all used to leave `position` as NaN
        // (inf - inf*duration), poisoning the clock. The base is sanitised,
        // an overflowing advance restarts at 0 with saturated wraps, and
        // the final position is re-checked finite with NaN collapsing to 0.
        let base = if self.position_secs.is_finite() {
            self.position_secs.max(0.0)
        } else {
            0.0
        };
        // Normalise a preset position at/past the duration *before*
        // advancing: the preset excess is discarded silently (like the
        // paused branch above), so the wrap count below only counts wraps
        // this advance actually causes.
        let base = if base >= self.duration_secs {
            let wrapped = base.rem_euclid(self.duration_secs);
            if wrapped.is_finite() {
                wrapped
            } else {
                0.0
            }
        } else {
            base
        };
        let advanced = base + dt_secs * f64::from(clamp_playback_speed(speed));
        if !advanced.is_finite() {
            self.position_secs = 0.0;
            return u32::MAX;
        }
        let wraps = (advanced / self.duration_secs).floor();
        if !wraps.is_finite() {
            // Finite advance over a (subnormal) duration whose wrap count
            // overflowed f64: the remainder is still well-defined.
            let position = advanced.rem_euclid(self.duration_secs);
            self.position_secs = if position.is_finite() { position } else { 0.0 };
            return u32::MAX;
        }
        let mut position = advanced - wraps * self.duration_secs;
        // Guard against `advanced` landing a hair below a multiple of the duration.
        if position >= self.duration_secs || position < 0.0 {
            position = position.rem_euclid(self.duration_secs);
        }
        self.position_secs = if position.is_finite() { position } else { 0.0 };
        if wraps >= f64::from(u32::MAX) {
            u32::MAX
        } else {
            wraps as u32
        }
    }

    /// Frame number at the current position for a video running at `fps`. Returns `0` for an
    /// invalid frame rate or duration.
    pub fn frame_index(&self, fps: f64) -> u64 {
        if !self.has_valid_duration() || !fps.is_finite() || fps <= 0.0 {
            return 0;
        }
        let pos = if self.position_secs.is_finite() {
            self.position_secs.max(0.0)
        } else {
            0.0
        };
        // Wrap a preset position at/past the duration into the loop, so
        // the frame index stays within the video instead of reporting a
        // frame beyond its end.
        let pos = if pos >= self.duration_secs {
            let wrapped = pos.rem_euclid(self.duration_secs);
            if wrapped.is_finite() {
                wrapped
            } else {
                0.0
            }
        } else {
            pos
        };
        (pos * fps).floor() as u64
    }

    /// Seeks back to the start (used when a new wallpaper replaces the current one).
    pub fn reset(&mut self) {
        self.position_secs = 0.0;
    }
}

// ---------------------------------------------------------------------------------------------
// Embedded `.tex` MP4 (`free_image_format == 35`)
// ---------------------------------------------------------------------------------------------

/// `true` when `bytes` start with an ISO-BMFF `ftyp` box (`bytes[4..8] == b"ftyp"`).
pub fn is_mp4_container(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[4..8] == b"ftyp"
}

/// Prefixes `_` when `name`'s stem before the first dot is a reserved DOS
/// device (`CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `COM1`–`COM9`,
/// `LPT1`–`LPT9`, any case, with leading DOS junk trimmed like the VFS
/// stem check): a cache file named `con.txt-<hash>.mp4` routes to the CON
/// device on Windows regardless of the trailing extension, so the
/// `create_new`/rename in extraction would fail and the layer be skipped.
/// The underscore keeps the name readable and hash-disambiguated.
fn prefix_dos_device_stem(name: &str) -> String {
    // Fold super/subscript digits and fullwidth ASCII to ASCII FIRST
    // (mirroring the VFS DOS-stem folds: `COM¹`, `ＣＯＭ１` name the
    // device to those layers), then split the stem at the first dot —
    // splitting before folding let a fullwidth `．` hide the extension
    // (`ＣＯＭ１．txt` folded to `COM1.TXT`, never matching `COM1`).
    // Delegate to the canonical VFS DOS fold (`fold_dos_char`): the full
    // dot-like set (U+2024/U+2025/U+2026/U+FE19/U+FE52/U+3002/U+FF61/…),
    // the colon skeletons (U+FE30/…), super/subscript digits, fullwidth
    // ASCII, dotted/dotless I, Kelvin sign, and Unicode spaces — a
    // hand-rolled subset here let `COM1․txt` (U+2024) or `COM1﹒txt`
    // slip past the stem split and name the device downstream.
    let folded: String = name
        .chars()
        .map(truongpaper_we_formats::fold_dos_char)
        .collect();
    let stem_src = folded.trim_start_matches(|c: char| matches!(c, ' ' | '\t' | '.' | ','));
    let stem = stem_src.split('.').next().unwrap_or(stem_src);
    let stem_upper = stem
        .trim_matches(|c: char| matches!(c, ' ' | '\t' | '.' | ','))
        .to_ascii_uppercase();
    if matches!(
        stem_upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        format!("_{name}")
    } else {
        name.to_string()
    }
}

/// `<wallpaper_dir>/.cache/<sanitized name>-<path hash>.mp4` for a `.tex` virtual path
/// such as `materials/videos/clip.tex` (-> `materials_videos_clip-<hash>.mp4`).
///
/// The `.tex` extension is stripped, `/` and `\` become `_`, and `.`/empty segments are dropped.
/// Returns `None` for an empty name or when any segment is `..`.
pub fn embedded_mp4_cache_path(wallpaper_dir: &Path, tex_virtual_path: &str) -> Option<PathBuf> {
    let mut segments = Vec::new();
    // Fail closed on fullwidth forms: `／`/`＼` fold to separators and
    // `．` to a dot in downstream layers, so `／..／x` or a `．．`
    // segment must be treated exactly like `/../x` / `..` here — the
    // ASCII-only split/check let them ride into the cache filename and
    // escape `.cache/` after that folding.
    for seg in tex_virtual_path.split(['/', '\\', '\u{FF0F}', '\u{FF3C}']) {
        let seg = seg.trim();
        let folded: String = seg
            .chars()
            .map(|c| match c {
                '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
                c => c,
            })
            .collect();
        match folded.as_str() {
            "" | "." => continue,
            ".." => return None,
            _ => segments.push(seg),
        }
    }
    let mut name = segments.join("_");
    // Char-boundary safe suffix check: `name[name.len() - 4..]` panics when byte
    // len-4 falls inside a multibyte char at the end of the name.
    if name.len() >= 4
        && name
            .get(name.len() - 4..)
            .is_some_and(|s| s.eq_ignore_ascii_case(".tex"))
    {
        name.truncate(name.len() - 4);
    }
    // Keep the file name portable (Windows reserves these characters).
    // Fullwidth forms (U+FF01..=U+FF5E) fold to their ASCII counterparts
    // first — as elsewhere in this module — so `：`/`＊`/`？`/`＂`/`＜`/`＞`/`｜`
    // become the reserved ASCII characters they would fold to downstream
    // and are replaced here instead of producing an ADS-invalid cache name.
    let name: String = name
        .chars()
        .map(|c| match c {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            c => c,
        })
        .map(|c| match c {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    if name.is_empty() || name.chars().all(|c| c == '.' || c == '_') {
        return None;
    }
    // The joined name alone is many-to-one (`a/b.tex`, `a_b.tex` and `a/b_c` all sanitize
    // alike), so two different videos would share one cache file and thrash it. Suffix a
    // stable FNV-1a hash of the full virtual path to disambiguate.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in tex_virtual_path.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let name = if name.len() > 120 {
        let mut cut = 120;
        while !name.is_char_boundary(cut) {
            cut -= 1;
        }
        name[..cut].to_string()
    } else {
        name
    };
    // DOS-device guard on the final cache filename's stem (after
    // truncation, so the guard sees exactly what is written).
    let name = prefix_dos_device_stem(&name);
    Some(
        wallpaper_dir
            .join(".cache")
            .join(format!("{name}-{hash:016x}.mp4")),
    )
}

/// Writes the MP4 container embedded in an `FIF_MP4` `.tex` to
/// `<wallpaper_dir>/.cache/<name>.mp4` and returns its path.
///
/// Returns `Ok(None)` when the texture is not an MP4 or its first mipmap is not an `ftyp`
/// container. Reuse requires matching contents; Workshop updates can preserve the file length.
/// Writes go through a `.mp4.part` temp file followed by a rename so a crash never leaves a
/// truncated cache file behind.
pub fn extract_embedded_tex_mp4(
    tex: &ParsedTex,
    wallpaper_dir: &Path,
    tex_virtual_path: &str,
) -> io::Result<Option<PathBuf>> {
    if !tex.is_mp4() {
        return Ok(None);
    }
    let Some(bytes) = tex
        .images
        .first()
        .and_then(|mips| mips.first())
        .map(|mip| mip.raw_bytes.as_slice())
    else {
        return Ok(None);
    };
    if !is_mp4_container(bytes) {
        return Ok(None);
    }
    let path = embedded_mp4_cache_path(wallpaper_dir, tex_virtual_path).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid embedded video texture path: {tex_virtual_path}"),
        )
    })?;

    // The cache lives inside the (untrusted) wallpaper directory: a shipped `.cache`
    // symlink, a symlinked cache file, or a pre-planted `.mp4.part` symlink must not
    // redirect the extraction write outside it. Refuse symlinks at every step and
    // create the temp file with O_EXCL (`create_new`) so it is never followed.
    refuse_symlink(&path, "cache file")?;
    if let Some(parent) = path.parent() {
        match fs::symlink_metadata(parent) {
            Ok(_) => refuse_symlink(parent, "cache directory")?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(parent)?;
                refuse_symlink(parent, "cache directory")?;
            }
            Err(e) => return Err(e),
        }
    }

    // Sweep stale unique temps left by crashed extractors (`<stem>.mp4.part-*` older
    // than an hour) so they do not accumulate in the wallpaper's cache dir forever.
    if let Some(parent) = path.parent() {
        sweep_stale_part_files(parent);
    }

    if cached_video_matches(&path, bytes) {
        return Ok(Some(path));
    }

    // Unique temp per writer (pid + a process-wide counter + a time mix): two
    // concurrent extractors of the same texture must not share one `.part` file
    // (one's rename/cleanup would clobber the other's in-flight write).
    use std::sync::atomic::{AtomicU64, Ordering};
    static PART_COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique_part = |path: &Path| -> PathBuf {
        let n = PART_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64 ^ ((d.as_secs()) << 32))
            .unwrap_or(0);
        // Same DOS-device guard as the cache filename itself, in case a
        // caller ever hands this extractor a path built elsewhere.
        let stem = prefix_dos_device_stem(
            &path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        path.with_file_name(format!(
            "{stem}.mp4.part-{}-{n}-{:x}",
            std::process::id(),
            mix ^ (n.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        ))
    };
    let attempt = |part: &Path| -> io::Result<()> {
        refuse_symlink(part, "cache temp file")?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(part)?;
        // Identity (dev/ino on Unix) of the temp we created through the O_EXCL handle:
        // rechecked immediately before the rename so a temp swapped by an attacker
        // between create and rename is detected rather than renamed into place.
        let created_id = file.metadata().ok().and_then(|m| file_identity(&m));
        let result = file.write_all(bytes).and_then(|_| file.flush());
        drop(file);
        result?;
        // Revalidate the anchored paths at rename time: a symlinked cache dir or
        // cache file swapped in after the first checks must not redirect the
        // rename outside the cache (check-then-use window).
        if let Some(parent) = path.parent() {
            refuse_symlink(parent, "cache directory")?;
        }
        refuse_symlink(&path, "cache file")?;
        refuse_symlink(part, "cache temp file")?;
        let now_meta = fs::symlink_metadata(part)?;
        if !now_meta.is_file() || now_meta.len() != bytes.len() as u64 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "cache temp file changed during extraction: {}",
                    part.display()
                ),
            ));
        }
        if let (Some(created), Some(current)) = (created_id, file_identity(&now_meta)) {
            if created != current {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "cache temp file swapped during extraction: {}",
                        part.display()
                    ),
                ));
            }
        }
        fs::rename(part, &path)
    };
    let part = unique_part(&path);
    if attempt(&part).is_err() {
        let _ = fs::remove_file(&part);
        // One retry with a fresh unique name covers a freak collision/invalidation.
        let part2 = unique_part(&path);
        if let Err(err) = attempt(&part2) {
            let _ = fs::remove_file(&part2);
            return Err(err);
        }
    }
    tracing::debug!(path = %path.display(), bytes = bytes.len(), "extracted embedded tex mp4");
    Ok(Some(path))
}

/// (device, inode) identity of a freshly created temp file (Unix; `None` elsewhere,
/// where the length + symlink rechecks still apply).
fn file_identity(meta: &fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// Whether `name` is an actual extraction temp file, by the exact
/// generated shape `<stem>.mp4.part-<pid>-<counter>-<hex>` anchored at
/// the end of the name (see `unique_part`). A substring test also
/// matched legitimate final cache files whose stem merely contains
/// `.mp4.part-` (`<name>-<hash>.mp4`): after an hour the sweep deleted
/// the live cache entry, and the next extract re-did the whole job.
fn is_part_temp_name(name: &str) -> bool {
    let Some(idx) = name.rfind(".mp4.part-") else {
        return false;
    };
    let suffix = &name[idx + ".mp4.part-".len()..];
    let mut parts = suffix.split('-');
    let (Some(pid), Some(counter), Some(mix), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(pid)
        && digits(counter)
        && !mix.is_empty()
        && mix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Removes `.mp4.part-*` temps older than an hour from the cache dir. Symlinks are
/// never followed (the link itself is left alone too).
fn sweep_stale_part_files(dir: &Path) {
    const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(3600);
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_part_temp_name(name) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let stale = meta
            .modified()
            .is_ok_and(|m| m.elapsed().is_ok_and(|age| age > MAX_AGE));
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn refuse_symlink(path: &Path, what: &str) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to follow symlink {what}: {}", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Opens the cache file fd-first, without following a symlink and without
/// ever blocking on a FIFO/device swapped in after the metadata checks
/// (the `O_NOFOLLOW | O_NONBLOCK` pattern used elsewhere in the crate/app;
/// raw flag values per platform, as we-formats does for `O_NONBLOCK`).
/// Non-Unix targets keep the stat-then-open shape — Windows has no FIFO
/// blocking hazard — with the same handle re-verification in the caller.
fn open_cached_video_file(path: &Path) -> io::Result<fs::File> {
    #[cfg(all(
        unix,
        any(
            target_os = "linux",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        )
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Linux: O_NOFOLLOW 0o400000, O_NONBLOCK 0o4000. (0o200000 is
        // O_DIRECTORY — the old value silently dropped the no-follow
        // guarantee while still opening regular files fine.)
        // macOS/BSD: O_NOFOLLOW 0x0100, O_NONBLOCK 0x4.
        let flags: i32 = if cfg!(target_os = "linux") {
            0o400000 | 0o4000
        } else {
            0x0100 | 0x4
        };
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)
    }
    #[cfg(not(all(
        unix,
        any(
            target_os = "linux",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        )
    )))]
    {
        fs::File::open(path)
    }
}

/// Compare in bounded chunks rather than allocating a second copy of a large MP4.
fn cached_video_matches(path: &Path, bytes: &[u8]) -> bool {
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return false;
    }
    // Metadata (regular file, exact length) before opening: opening a FIFO or
    // device path first could block or read unboundedly. The open itself is
    // fd-first no-follow/non-blocking (`open_cached_video_file`), so a path
    // swapped after this stat cannot redirect the read or wedge the open;
    // the handle metadata re-check below is the authoritative verdict.
    if !fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() == bytes.len() as u64) {
        return false;
    }
    let Ok(mut file) = open_cached_video_file(path) else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() == bytes.len() as u64)
    {
        return false;
    }
    let mut buffer = [0u8; 64 * 1024];
    for chunk in bytes.chunks(buffer.len()) {
        if file.read_exact(&mut buffer[..chunk.len()]).is_err() || buffer[..chunk.len()] != *chunk {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------------------------
// Decoded frames -> wgpu texture
// ---------------------------------------------------------------------------------------------

/// Pixel layout of a decoded CPU frame (4 bytes per pixel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoPixelFormat {
    /// `kCVPixelFormatType_32BGRA` (AVFoundation) / `MFVideoFormat_ARGB32` (Media Foundation).
    Bgra8,
    Rgba8,
}

impl VideoPixelFormat {
    pub fn wgpu_format(self) -> wgpu::TextureFormat {
        match self {
            VideoPixelFormat::Bgra8 => wgpu::TextureFormat::Bgra8UnormSrgb,
            VideoPixelFormat::Rgba8 => wgpu::TextureFormat::Rgba8UnormSrgb,
        }
    }
}

/// One decoded video frame. `stride` is the source row pitch in bytes (`>= width * 4`; decoders
/// usually pad rows to 16/64 bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: VideoPixelFormat,
    pub data: Vec<u8>,
}

impl VideoFrame {
    /// Bytes per tightly packed row (`width * 4`).
    pub fn row_bytes(&self) -> usize {
        self.width as usize * 4
    }

    /// `true` when the dimensions are non-zero and `data` holds every row at `stride`.
    pub fn is_valid(&self) -> bool {
        let row = self.row_bytes();
        if self.width == 0 || self.height == 0 || self.stride < row {
            return false;
        }
        let needed = self
            .stride
            .checked_mul(self.height as usize - 1)
            .and_then(|n| n.checked_add(row));
        matches!(needed, Some(n) if self.data.len() >= n)
    }
}

/// Returns the frame's pixels with row padding removed (`width * 4 * height` bytes). Borrows when
/// the rows are already tightly packed. Invalid frames (see [`VideoFrame::is_valid`]) yield an
/// empty slice.
pub fn tightly_packed_rows(frame: &VideoFrame) -> Cow<'_, [u8]> {
    if !frame.is_valid() {
        return Cow::Borrowed(&[]);
    }
    let row = frame.row_bytes();
    let height = frame.height as usize;
    if frame.stride == row {
        return Cow::Borrowed(&frame.data[..row * height]);
    }
    let mut packed = Vec::with_capacity(row * height);
    for y in 0..height {
        let start = y * frame.stride;
        packed.extend_from_slice(&frame.data[start..start + row]);
    }
    Cow::Owned(packed)
}

/// Checked tightly-packed row bytes (`width * 4`, 4 bytes per pixel)
/// for [`wgpu::ImageDataLayout::bytes_per_row`]: `None` when the
/// product overflows `u32` instead of wrapping.
fn video_bytes_per_row(width: u32) -> Option<u32> {
    width.checked_mul(4)
}

/// Platform video decoder producing CPU frames (macOS: `truongpaper_platform::mac_video`,
/// Windows: `truongpaper_platform::win_video`).
pub trait VideoFrameSource {
    /// Newest frame decoded since the last call, if any.
    fn latest_frame(&mut self) -> Option<VideoFrame>;
    fn apply_settings(&mut self, settings: VideoPlaybackSettings);
    fn set_paused(&mut self, paused: bool);
    /// Hands an uploaded frame back so the source can reuse its pixel buffer.
    fn recycle_frame(&mut self, _frame: VideoFrame) {}
}

/// GPU texture fed by a [`VideoFrameSource`]. Recreated whenever the frame size or format
/// changes.
pub struct VideoTexture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    format: VideoPixelFormat,
}

impl VideoTexture {
    pub fn new(device: &wgpu::Device, width: u32, height: u32, format: VideoPixelFormat) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("truongpaper-video-texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: format.wgpu_format(),
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            texture,
            view,
            width,
            height,
            format,
        }
    }

    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    pub fn view(&self) -> &wgpu::TextureView {
        &self.view
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn format(&self) -> VideoPixelFormat {
        self.format
    }

    /// Uploads `frame`. Returns `true` when the texture was recreated (bind groups that reference
    /// [`Self::view`] must be rebuilt). Invalid frames are ignored.
    pub fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &VideoFrame,
    ) -> bool {
        if !frame.is_valid() {
            return false;
        }
        // Checked `bytes_per_row`: `width * 4` in u32 panics (debug) /
        // wraps (release) for width > u32::MAX/4 — such a frame can
        // pass `is_valid` on 64-bit (its row math is `usize`) only
        // with a multi-GiB payload, and must fail soft, not wrap into
        // a bogus layout or recreate a texture for it.
        let Some(bytes_per_row) = video_bytes_per_row(frame.width) else {
            return false;
        };
        let recreated = if (frame.width, frame.height) != (self.width, self.height)
            || frame.format != self.format
        {
            *self = Self::new(device, frame.width, frame.height, frame.format);
            true
        } else {
            false
        };
        let pixels = tightly_packed_rows(frame);
        queue.write_texture(
            wgpu::ImageCopyTexture {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &pixels,
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(frame.height),
            },
            wgpu::Extent3d {
                width: frame.width,
                height: frame.height,
                depth_or_array_layers: 1,
            },
        );
        recreated
    }

    /// Pulls the newest frame from `source` and uploads it. Returns `true` when the texture was
    /// recreated.
    pub fn update_from_source(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        source: &mut dyn VideoFrameSource,
    ) -> bool {
        match source.latest_frame() {
            Some(frame) => {
                let uploaded = self.upload(device, queue, &frame);
                source.recycle_frame(frame);
                uploaded
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_part_temp_name, video_bytes_per_row};

    #[test]
    fn round56_video_bytes_per_row_checked() {
        assert_eq!(video_bytes_per_row(0), Some(0));
        assert_eq!(video_bytes_per_row(1920), Some(7680));
        assert_eq!(video_bytes_per_row(u32::MAX / 4), Some(u32::MAX - 3));
        assert_eq!(video_bytes_per_row(u32::MAX / 4 + 1), None);
        assert_eq!(video_bytes_per_row(u32::MAX), None);
    }

    #[test]
    fn round19_part_temp_matching_is_exact() {
        // The generated temp shape: `<stem>.mp4.part-<pid>-<n>-<hex>`.
        assert!(is_part_temp_name("clip-0123abcd.mp4.part-4242-7-deadbeef"));
        assert!(is_part_temp_name("a.mp4.part-b.mp4.part-1-2-0"));
        // Legitimate final cache files merely containing the substring
        // (always ending `.mp4`) are not temps.
        assert!(!is_part_temp_name("clip.mp4.part-foo-0123456789abcdef.mp4"));
        assert!(!is_part_temp_name("clip.mp4.part-"));
        assert!(!is_part_temp_name("clip.mp4.part-1-2"));
        assert!(!is_part_temp_name("clip.mp4.part-1-2-xyz"));
        assert!(!is_part_temp_name("clip.mp4.part-a-b-c"));
        assert!(!is_part_temp_name("clip.mp4"));
    }
}
