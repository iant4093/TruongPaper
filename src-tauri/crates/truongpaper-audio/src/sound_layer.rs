//! `scene.json` sound layer playback via `kira` 0.9 (spec section 7.3).
//!
//! Sound files are resolved through the Wallpaper Engine VFS (`WallpaperVfs`), decoded with a
//! manually capped symphonia packet loop (mirroring kira's `from_cursor` conversion, but
//! charging/aborting each decoded packet against the decoded-size budget BEFORE its frames
//! are appended) and played on an `AudioManager`. Planning (mode parsing, file
//! selection, VFS reads, volume math) is pure and separate from playback so it can be tested
//! without an audio device; the player is generic over the kira backend for the same reason.

use kira::manager::backend::{Backend, DefaultBackend};
use kira::manager::{AudioManager, AudioManagerSettings};
use kira::sound::static_sound::{StaticSoundData, StaticSoundHandle};
use kira::tween::Tween;
use kira::Frame;
use rand::seq::SliceRandom;
use rand::Rng;
use std::collections::HashMap;
use std::io::Cursor;
use truongpaper_we_formats::scene_schema::{
    resolve_bound_bool, resolve_bound_value, SceneObject, UserPropertyMap,
};
use truongpaper_we_formats::vfs::WallpaperVfs;

/// `scene.json` sound object `playbackmode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundPlaybackMode {
    /// Loop the first sound forever (Wallpaper Engine default).
    Loop,
    /// Play one randomly chosen sound from the list.
    Random,
    /// Play the first sound once.
    Single,
}

impl SoundPlaybackMode {
    /// Parses `playbackmode` case-insensitively. Missing or unknown values fall back to `Loop`.
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("random") => Self::Random,
            Some("single") => Self::Single,
            _ => Self::Loop,
        }
    }

    pub fn is_loop(self) -> bool {
        self == Self::Loop
    }
}

/// Final amplitude for a layer: `layer * master`, clamped to `[0, 1]` (NaN becomes silence).
pub fn effective_volume(layer_volume: f32, master_volume: f32) -> f64 {
    let v = layer_volume * master_volume;
    if v.is_nan() {
        0.0
    } else {
        v.clamp(0.0, 1.0) as f64
    }
}

/// Picks the sound file to play: a random entry for `Random`, otherwise the first entry.
pub fn select_sound_path<'a, R: Rng + ?Sized>(
    paths: &'a [String],
    mode: SoundPlaybackMode,
    rng: &mut R,
) -> Option<&'a str> {
    match mode {
        SoundPlaybackMode::Random => paths.choose(rng).map(String::as_str),
        SoundPlaybackMode::Loop | SoundPlaybackMode::Single => paths.first().map(String::as_str),
    }
}

/// Caps bounding plan-time sound reads and decode-time retained size,
/// so a crafted scene (the same large file repeated across layers, or
/// hundreds of candidates) cannot OOM/hang the host: at most
/// [`MAX_SOUND_CANDIDATES_PER_LAYER`] distinct candidates per layer,
/// each encoded file at most [`MAX_SOUND_FILE_BYTES`], a layer's
/// distinct candidates totalling at most [`MAX_SOUND_LAYER_BYTES`]
/// encoded bytes, one plan call caching at most
/// [`MAX_SOUND_PLAN_BYTES`] distinct encoded bytes (identical paths
/// share one read/`Arc`), and one decoded sound retained at most
/// [`MAX_DECODED_SOUND_BYTES`] bytes of frames.
pub const MAX_SOUND_CANDIDATES_PER_LAYER: usize = 16;
pub const MAX_SOUND_FILE_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_SOUND_LAYER_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_SOUND_PLAN_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_DECODED_SOUND_BYTES: u64 = 256 * 1024 * 1024;
/// Aggregate decoded-frames budget for one player: every DISTINCT decoded
/// sound retained in the player's decode cache (shared across layers that
/// reference the same encoded file, like the encoded cache in
/// `plan_scene_sounds`) counts once. Without it, N layers sharing one
/// encoded file each decoded an independent copy with no aggregate bound.
pub const MAX_DECODED_PLAN_BYTES: u64 = 512 * 1024 * 1024;

/// Bytes one decoded sample frame occupies in kira (`Frame` = stereo
/// `f32` x2, regardless of the container's channel count).
const DECODED_FRAME_BYTES: u64 = 8;

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}
fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
fn le16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

/// Length of a leading ID3v2 tag (10-byte header + synchsafe size +
/// optional 10-byte footer), or 0 when the stream does not start with
/// one. Symphonia's probe treats ID3v2 as chained METADATA: it strips the
/// tag and then searches for the audio format after it, so an ID3-prefixed
/// FLAC/OGG starts decoding fine — recognition must strip the tag the
/// same way instead of falling through to the `encoded * 8` fallback (or,
/// for MP3, the `u64::MAX` stall verdict) at offset 0.
fn id3v2_tag_len(bytes: &[u8]) -> usize {
    if !bytes.starts_with(b"ID3") || bytes.len() < 10 {
        return 0;
    }
    let size = ((bytes[6] as usize & 0x7F) << 21)
        + ((bytes[7] as usize & 0x7F) << 14)
        + ((bytes[8] as usize & 0x7F) << 7)
        + (bytes[9] as usize & 0x7F);
    let mut end = 10 + size;
    if bytes[5] & 0x10 != 0 {
        end += 10; // footer present flag
    }
    end.min(bytes.len())
}

/// Container kinds the symphonia probe can locate by signature search.
#[derive(Clone, Copy, PartialEq)]
enum ProbeKind {
    Flac,
    Ogg,
    Wav,
    Aiff,
    Mp3,
}

/// Earliest probe-visible container signature starting within symphonia's
/// 1 MiB probe search window (`PROBE_SEARCH_LIMIT` in symphonia-core:
/// the probe scans byte-by-byte for a registered marker and instantiates
/// that format reader at the marker, so a 256 KiB-1 MiB junk prefix before
/// `fLaC`/`OggS`/an MPEG sync still decodes). MP3 candidates must be valid
/// Layer III frame headers (a superset of the probe's 2-byte sync markers
/// that also passes bitrate/sample-rate validation). RIFF/FORM count only
/// with their WAVE/AIFF subtype at +8.
fn probe_window_marker(slice: &[u8]) -> Option<(usize, ProbeKind)> {
    const PROBE_SEARCH_LIMIT: usize = 1024 * 1024;
    let limit = slice.len().min(PROBE_SEARCH_LIMIT);
    let find = |needle: &[u8]| -> Option<usize> {
        let end = limit.saturating_add(needle.len() - 1).min(slice.len());
        slice[..end]
            .windows(needle.len())
            .position(|w| w == needle)
            .filter(|&pos| pos < limit)
    };
    let mut best: Option<(usize, ProbeKind)> = None;
    let mut consider = |cand: Option<(usize, ProbeKind)>| {
        if let Some(c) = cand {
            if best.is_none_or(|(off, _)| c.0 < off) {
                best = Some(c);
            }
        }
    };
    consider(find(b"fLaC").map(|o| (o, ProbeKind::Flac)));
    consider(find(b"OggS").map(|o| (o, ProbeKind::Ogg)));
    if let Some(o) = find(b"RIFF") {
        if slice.get(o + 8..o + 12) == Some(b"WAVE") {
            consider(Some((o, ProbeKind::Wav)));
        }
    }
    if let Some(o) = find(b"FORM") {
        if slice.get(o + 8..o + 12) == Some(b"AIFF") {
            consider(Some((o, ProbeKind::Aiff)));
        }
    }
    if let Some(o) = (0..limit).find(|&o| mp3_frame_header(slice, o).is_some()) {
        consider(Some((o, ProbeKind::Mp3)));
    }
    best
}

/// Upper bound on the decoded frames size (in bytes) for an encoded sound,
/// estimated BEFORE any decode from the container header/bytes, so a
/// <=32 MiB low-bitrate file cannot expand to multi-GB frames inside a
/// decode before the per-sound cap is consulted. WAV/MP3/FLAC bounds are
/// exact frame counts; OGG/MP4 resolve duration from the container; AIFF
/// reads its COMM/SSND counts. Recognition mirrors symphonia's probe: a
/// leading ID3v2 tag is stripped first, then the container signature must
/// sit at offset 0 or within the probe's 1 MiB search window (junk-prefix
/// bytes are charged as input bytes on top of the bound computed from the
/// signature offset). Unrecognized containers fall back to `encoded * 8`
/// (the expansion ceiling of uncompressed PCM at 1 byte/sample —
/// recognized compressed containers above never reach the fallback, and
/// no probe-visible signature in the window means the decoder's probe
/// fails before expanding anything).
fn decoded_size_bound(bytes: &[u8]) -> u64 {
    let start = id3v2_tag_len(bytes);
    let slice = &bytes[start..];
    let prefix = start as u64;
    let fallback = (bytes.len() as u64).saturating_mul(DECODED_FRAME_BYTES);
    if slice.starts_with(b"RIFF") && slice.get(8..12) == Some(b"WAVE") {
        if let Some(bound) = wav_decoded_bound(slice) {
            return bound.saturating_add(prefix);
        }
    } else if slice.starts_with(b"FORM") && slice.get(8..12) == Some(b"AIFF") {
        if let Some(bound) = aiff_decoded_bound(slice) {
            return bound.saturating_add(prefix);
        }
    } else if slice.starts_with(b"fLaC") {
        // Recognized compressed container: unparseable/unknown-length
        // headers fail closed instead of reaching the PCM fallback (a
        // crafted endless stream would otherwise be bounded by *8 while
        // expanding far past it).
        return flac_decoded_bound(slice)
            .map(|b| b.saturating_add(prefix))
            .unwrap_or(u64::MAX);
    } else if slice.starts_with(b"OggS") {
        return ogg_decoded_bound(slice)
            .map(|b| b.saturating_add(prefix))
            .unwrap_or(u64::MAX);
    } else if slice.len() >= 8 && &slice[4..8] == b"ftyp" {
        return mp4_decoded_bound(slice)
            .map(|b| b.saturating_add(prefix))
            .unwrap_or(u64::MAX);
    }
    // Probe-window search: earliest signature within 1 MiB (mirrors the
    // symphonia probe, which would find and decode from that offset).
    if let Some((offset, kind)) = probe_window_marker(slice) {
        let sub = &slice[offset..];
        let charge = prefix.saturating_add(offset as u64);
        return match kind {
            ProbeKind::Flac => flac_decoded_bound(sub)
                .map(|b| b.saturating_add(charge))
                .unwrap_or(u64::MAX),
            ProbeKind::Ogg => ogg_decoded_bound(sub)
                .map(|b| b.saturating_add(charge))
                .unwrap_or(u64::MAX),
            ProbeKind::Mp3 => mp3_decoded_bound(sub)
                .map(|b| b.saturating_add(charge))
                .unwrap_or(u64::MAX),
            ProbeKind::Wav => wav_decoded_bound(sub)
                .map(|b| b.saturating_add(charge))
                .unwrap_or(fallback),
            ProbeKind::Aiff => aiff_decoded_bound(sub)
                .map(|b| b.saturating_add(charge))
                .unwrap_or(fallback),
        };
    }
    if let Some(bound) = mp3_decoded_bound(slice) {
        return bound.saturating_add(prefix);
    }
    fallback
}

fn wav_decoded_bound(bytes: &[u8]) -> Option<u64> {
    let mut block_align: u64 = 0;
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let chunk_len = le32(&bytes[pos + 4..pos + 8]) as usize;
        let data = &bytes[pos + 8..];
        match &bytes[pos..pos + 4] {
            b"fmt " => {
                if data.len() >= 14 {
                    let raw = le16(&data[12..14]);
                    if raw > 0 {
                        block_align = u64::from(raw);
                    }
                }
            }
            b"data" => {
                if block_align == 0 {
                    return None;
                }
                let avail = (chunk_len.min(data.len())) as u64;
                let frames = avail / block_align;
                return Some(frames.saturating_mul(DECODED_FRAME_BYTES));
            }
            _ => {}
        }
        match pos.checked_add(8).and_then(|p| p.checked_add(chunk_len)) {
            Some(next) => pos = next + (chunk_len & 1),
            None => return None,
        }
    }
    None
}

fn aiff_decoded_bound(bytes: &[u8]) -> Option<u64> {
    let mut pos = 12usize;
    let mut frames: u64 = 0;
    let mut channels: u64 = 0;
    let mut sample_bytes: u64 = 0;
    while pos + 8 <= bytes.len() {
        let chunk_len = be32(&bytes[pos + 4..pos + 8]) as usize;
        let data = &bytes[pos + 8..];
        match &bytes[pos..pos + 4] {
            b"COMM" if data.len() >= 10 => {
                // AIFF COMM layout: numChannels i16 BE @0, numSampleFrames
                // u32 BE @2, sampleSize i16 BE @6, sampleRate @8 (10 bytes,
                // unused here). Non-positive channels/bits are malformed.
                let chans = i16::from_be_bytes([data[0], data[1]]);
                channels = if chans > 0 { chans as u64 } else { 0 };
                frames = u64::from(be32(&data[2..6]));
                let bits = i16::from_be_bytes([data[6], data[7]]);
                sample_bytes = if bits > 0 {
                    (bits as u64).div_ceil(8)
                } else {
                    0
                };
            }
            b"SSND" if data.len() >= 8 => {
                let ssnd_frames = if channels > 0 && sample_bytes > 0 {
                    (data.len().saturating_sub(8) as u64) / (channels.saturating_mul(sample_bytes))
                } else {
                    0
                };
                frames = frames.max(ssnd_frames);
            }
            _ => {}
        }
        match pos.checked_add(8).and_then(|p| p.checked_add(chunk_len)) {
            Some(next) => pos = next + (chunk_len & 1),
            None => break,
        }
    }
    (frames > 0).then(|| frames.saturating_mul(DECODED_FRAME_BYTES))
}

/// CRC-8 (poly 0x07, init 0) over a FLAC frame header, as symphonia's
/// `Crc8Ccitt` computes it.
fn flac_crc8(bytes: &[u8]) -> u8 {
    let mut crc: u8 = 0;
    for &b in bytes {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Decodes symphonia's extended-UTF8 coded frame sequence number at
/// `pos`: returns `(value, bytes_consumed)`.
fn flac_utf8_coded(bytes: &[u8], pos: usize) -> Option<(u64, usize)> {
    let first = *bytes.get(pos)?;
    let (mask, extra): (u8, usize) = match first {
        0x00..=0x7F => return Some((u64::from(first), 1)),
        0xC0..=0xDF => (0x1F, 1),
        0xE0..=0xEF => (0x0F, 2),
        0xF0..=0xF7 => (0x07, 3),
        0xF8..=0xFB => (0x03, 4),
        0xFC..=0xFD => (0x01, 5),
        0xFE => (0x00, 6),
        _ => return None,
    };
    let mut value = u64::from(first & mask);
    for i in 1..=extra {
        value = (value << 6) | u64::from(*bytes.get(pos + i)? & 0x3F);
    }
    Some((value, extra + 1))
}

/// Samples in the FLAC frame whose header starts at `pos`, mirroring
/// symphonia's `read_frame_header` field-by-field (sync, reserved bit,
/// block-size/sample-rate/channel/bits encodings, coded sequence
/// number bounds, coded block-size/sample-rate side bytes, CRC-8).
/// Returns `None` for anything that is not a plausible frame header.
fn flac_frame_header_samples(bytes: &[u8], pos: usize) -> Option<u64> {
    if bytes.get(pos) != Some(&0xFF) || bytes.get(pos + 1).map(|b| b & 0xFC) != Some(0xF8) {
        return None;
    }
    let desc_bytes = bytes.get(pos + 2..pos + 4)?;
    let desc = u16::from_be_bytes([desc_bytes[0], desc_bytes[1]]);
    if desc & 0x0001 == 1 {
        return None;
    }
    let block_size_enc = (desc & 0xF000) >> 12;
    let sample_rate_enc = (desc & 0x0F00) >> 8;
    let channels_enc = (desc & 0x00F0) >> 4;
    let bits_enc = (desc & 0x000E) >> 1;
    if sample_rate_enc == 0x0F || channels_enc > 0x0A || !matches!(bits_enc, 0 | 1 | 2 | 4 | 5 | 6)
    {
        return None;
    }
    let mut cursor = pos + 4;
    let (sequence, sequence_len) = flac_utf8_coded(bytes, cursor)?;
    let variable_blocksize = bytes[pos + 1] & 0x01 == 1;
    if variable_blocksize {
        if sequence > 0x000F_FFFF_FFFF {
            return None;
        }
    } else if sequence > 0x7FFF_FFFF {
        return None;
    }
    cursor += sequence_len;
    let block_samples: u64 = match block_size_enc {
        0x1 => 192,
        0x2..=0x5 => 576u64 << (block_size_enc - 2),
        0x6 => {
            let v = u64::from(*bytes.get(cursor)?) + 1;
            cursor += 1;
            v
        }
        0x7 => {
            let coded = u16::from_be_bytes([*bytes.get(cursor)?, *bytes.get(cursor + 1)?]);
            if coded == 0xFFFF {
                return None;
            }
            cursor += 2;
            u64::from(coded) + 1
        }
        0x8..=0xF => 256u64 << (block_size_enc - 8),
        _ => return None,
    };
    let sample_rate: u64 = match sample_rate_enc {
        0x0 => 0, // from STREAMINFO; no in-header rate to bound-check
        0x1 => 88_200,
        0x2 => 176_400,
        0x3 => 192_000,
        0x4 => 8_000,
        0x5 => 16_000,
        0x6 => 22_050,
        0x7 => 24_000,
        0x8 => 32_000,
        0x9 => 44_100,
        0xA => 48_000,
        0xB => 96_000,
        0xC => {
            let v = u64::from(*bytes.get(cursor)?) * 1000;
            cursor += 1;
            v
        }
        0xD => {
            let v = u64::from(u16::from_be_bytes([
                *bytes.get(cursor)?,
                *bytes.get(cursor + 1)?,
            ]));
            cursor += 2;
            v
        }
        0xE => {
            let v = u64::from(u16::from_be_bytes([
                *bytes.get(cursor)?,
                *bytes.get(cursor + 1)?,
            ])) * 10;
            cursor += 2;
            v
        }
        _ => return None,
    };
    if sample_rate_enc != 0 && !(1..=655_350).contains(&sample_rate) {
        return None;
    }
    let expected_crc = *bytes.get(cursor)?;
    if flac_crc8(&bytes[pos..cursor]) != expected_crc {
        return None;
    }
    Some(block_samples)
}

/// Sum of block sizes over every plausible FLAC frame header in the
/// stream. Scanning every offset (rather than trusting stream position)
/// means each real frame header is found; false syncs inside compressed
/// data must additionally pass the field constraints and the header
/// CRC-8, and any that slip through only OVER-count (the safe direction
/// for an upper bound).
fn flac_scanned_samples(bytes: &[u8]) -> u64 {
    let mut total = 0u64;
    for pos in 0..bytes.len().saturating_sub(1) {
        if bytes[pos] == 0xFF && bytes[pos + 1] & 0xFC == 0xF8 {
            if let Some(samples) = flac_frame_header_samples(bytes, pos) {
                total = total.saturating_add(samples);
            }
        }
    }
    total
}

/// The STREAMINFO-declared total samples, but ONLY when the first
/// metadata block is verified to BE a STREAMINFO block (type 0, length
/// 34): bytes at the total-samples offset of any other first block are
/// attacker-controlled filler, not a declaration. `0` (unknown) yields
/// `None`.
fn flac_verified_total(bytes: &[u8]) -> Option<u64> {
    let header = bytes.get(4..8)?;
    if header[0] & 0x7F != 0 {
        return None; // first block is not STREAMINFO (type 0)
    }
    let block_len = u32::from_be_bytes([0, header[1], header[2], header[3]]);
    if block_len != 34 {
        return None;
    }
    // Total samples is a 36-bit field at streaminfo bytes 13..18.
    let data = bytes.get(8..8 + 34)?;
    let total: u64 = (u64::from(data[13] & 0x0F) << 32)
        | u64::from(u32::from_be_bytes([data[14], data[15], data[16], data[17]]));
    (total > 0).then_some(total)
}

/// Offset where FLAC frame data begins: walks the metadata blocks
/// (4-byte header + length bytes each from offset 4) to the block with
/// the last-block flag set. `bytes.len()` when the metadata region runs
/// to (or past) EOF — i.e. there is no frame region.
fn flac_frames_start(bytes: &[u8]) -> usize {
    let mut pos = 4usize;
    loop {
        let Some(header) = bytes.get(pos..pos + 4) else {
            return bytes.len();
        };
        let last = header[0] & 0x80 != 0;
        let block_len = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        pos = pos.saturating_add(4).saturating_add(block_len);
        if last || pos >= bytes.len() {
            return pos.min(bytes.len());
        }
    }
}

fn flac_decoded_bound(bytes: &[u8]) -> Option<u64> {
    // Symphonia IGNORES the declared total while decoding (it appends
    // every frame's samples), so a patched-tiny total must never be the
    // bound. The bound is the max of the verified STREAMINFO total
    // (when the first block provably is STREAMINFO) and the samples
    // counted from the actual frame headers in the stream. With
    // neither (unknown total and no parseable frames) there is no
    // trustworthy bound: fail closed. The verified total alone is
    // trusted only when the file has NO frame region at all (a
    // header-only/truncated stream decodes to no samples); frame bytes
    // present but no parseable frame header fails closed rather than
    // falling back to the declaration.
    let scanned = flac_scanned_samples(bytes);
    let samples = match (flac_verified_total(bytes), scanned > 0) {
        (Some(total), true) => total.max(scanned),
        (Some(total), false) => {
            if flac_frames_start(bytes) < bytes.len() {
                return None;
            }
            total
        }
        (None, true) => scanned,
        (None, false) => return None,
    };
    Some(samples.saturating_mul(DECODED_FRAME_BYTES))
}

fn ogg_decoded_bound(bytes: &[u8]) -> Option<u64> {
    // Granule positions are forgeable (a decoder appends packet samples
    // regardless of granule/trim values), and a page-scan cap must never
    // turn a partial granule into a trusted bound. The bound therefore
    // ALSO charges the compressed size at a conservative decoded-ratio
    // cap (100 decoded bytes per encoded byte): an encoded stream whose
    // ratio charge alone busts the budget is rejected no matter what
    // its granules claim, and payload after any scanned prefix is
    // covered by the same charge. Forged HUGE granules still reject via
    // the granule term. The scan itself is uncapped (a <=32 MiB sound
    // holds at most ~1.2M minimum-size pages, each visited once).
    const DECODED_RATIO_CAP: u64 = 100;
    let ratio_bound = (bytes.len() as u64).saturating_mul(DECODED_RATIO_CAP);
    let mut pos = 0usize;
    let mut sample_rate: u64 = 0;
    let mut max_granule: u64 = 0;
    while pos + 27 <= bytes.len() {
        if &bytes[pos..pos + 4] != b"OggS" {
            break;
        }
        let granule = i64::from_le_bytes(bytes[pos + 6..pos + 14].try_into().ok()?);
        if granule > 0 {
            max_granule = max_granule.max(granule as u64);
        }
        let seg_count = bytes[pos + 26] as usize;
        let body_start = pos + 27 + seg_count;
        if body_start > bytes.len() {
            break;
        }
        if sample_rate == 0 {
            let body = &bytes[body_start..];
            if body.starts_with(b"\x01vorbis") && body.len() >= 16 {
                sample_rate = u64::from(le32(&body[12..16]));
            } else if body.starts_with(b"OpusHead") && body.len() >= 16 {
                let sr = u64::from(le32(&body[12..16]));
                sample_rate = if sr == 0 { 48_000 } else { sr };
            }
        }
        let page_len: usize = bytes[body_start - seg_count..body_start]
            .iter()
            .map(|&n| n as usize)
            .sum();
        match body_start.checked_add(page_len) {
            Some(next) if next > pos => pos = next,
            _ => break,
        }
    }
    // Last-page granule (+1s slack for the final partial page) at the
    // stream's sample rate -- Opus granules are already at 48 kHz. The
    // granule term is a floor the ratio charge can only raise: forged
    // low granules cannot shrink the bound below the compressed-size
    // charge, and a scan that stopped early (malformed page, trailing
    // partial page) never yields a trusted partial granule bound.
    let granule_bound = if sample_rate == 0 || max_granule == 0 {
        0
    } else {
        max_granule
            .saturating_add(sample_rate)
            .saturating_mul(DECODED_FRAME_BYTES)
    };
    Some(ratio_bound.max(granule_bound))
}

fn mp4_decoded_bound(bytes: &[u8]) -> Option<u64> {
    fn find_mvhd(bytes: &[u8], start: usize, end: usize, depth: usize) -> Option<(u64, u64)> {
        if depth > 4 {
            return None;
        }
        let mut pos = start;
        while pos.saturating_add(8) <= end && pos.saturating_add(8) <= bytes.len() {
            let mut size = be32(&bytes[pos..pos + 4]) as usize;
            let ty = &bytes[pos + 4..pos + 8];
            let header = if size == 1 {
                if pos.checked_add(16).is_none_or(|h| h > bytes.len()) {
                    return None;
                }
                size = usize::try_from(u64::from_be_bytes(
                    bytes[pos + 8..pos + 16].try_into().ok()?,
                ))
                .unwrap_or(usize::MAX);
                16usize
            } else {
                8usize
            };
            if size == 0 {
                size = bytes.len() - pos;
            }
            // Malformed size (smaller than the box header): skip this box
            // by its header and keep searching — never slice a body whose
            // start lies past its clamped end.
            if size < header {
                match pos.checked_add(header) {
                    Some(next) if next < end.min(bytes.len()) => {
                        pos = next;
                        continue;
                    }
                    _ => return None,
                }
            }
            // Checked/clamped box end: saturating add for huge declared
            // sizes, then clamp to the parent/file bounds; if even the
            // header does not fit inside the clamped end, skip the box.
            let body_end = pos.saturating_add(size).min(end).min(bytes.len());
            if body_end < pos + header {
                return None;
            }
            let body = &bytes[pos + header..body_end];
            match ty {
                b"mvhd" => {
                    let version = body.first().copied()?;
                    let (timescale, duration) = if version == 1 && body.len() >= 32 {
                        (
                            u64::from(be32(&body[20..24])),
                            u64::from_be_bytes(body[24..32].try_into().ok()?),
                        )
                    } else if body.len() >= 20 {
                        (
                            u64::from(be32(&body[12..16])),
                            u64::from(be32(&body[16..20])),
                        )
                    } else {
                        return None;
                    };
                    if timescale > 0 && duration > 0 {
                        return Some((duration, timescale));
                    }
                }
                b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"udta" => {
                    if let Some(found) = find_mvhd(bytes, pos + header, body_end, depth + 1) {
                        return Some(found);
                    }
                }
                _ => {}
            }
            if size <= header {
                break;
            }
            pos = pos.saturating_add(size);
        }
        None
    }
    let (duration, timescale) = find_mvhd(bytes, 0, bytes.len(), 0)?;
    // Duration in seconds times the maximum sample rate any AAC/MP4 audio
    // realistically declares (96 kHz), times the decoded frame size.
    let frames = duration.saturating_mul(96_000).checked_div(timescale)?;
    Some(frames.saturating_mul(DECODED_FRAME_BYTES))
}

/// Parses one MPEG Layer III frame header at `pos`: returns
/// `(frame_len_bytes, samples_per_frame)` or `None` when invalid.
fn mp3_frame_header(bytes: &[u8], pos: usize) -> Option<(usize, u64)> {
    let h = bytes.get(pos..pos + 4)?;
    if h[0] != 0xFF || (h[1] & 0xE0) != 0xE0 {
        return None;
    }
    let version = (h[1] >> 3) & 0x03; // 3=MPEG1, 2=MPEG2, 0=MPEG2.5, 1=reserved
    if version == 1 {
        return None;
    }
    let layer = (h[1] >> 1) & 0x03; // 3=Layer I, 2=Layer II, 1=Layer III
    if layer != 1 {
        return None;
    }
    let bitrate_idx = (h[2] >> 4) as usize;
    let sr_idx = ((h[2] >> 2) & 0x03) as usize;
    if bitrate_idx == 0 || bitrate_idx == 15 || sr_idx == 3 {
        return None;
    }
    let padding = ((h[2] >> 1) & 0x01) as usize;
    let (bitrate_kbps, sample_rate, samples) = if version == 3 {
        (
            [
                0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
            ][bitrate_idx],
            [44100, 48000, 32000, 0][sr_idx],
            1152,
        )
    } else {
        (
            [
                0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
            ][bitrate_idx],
            if version == 2 {
                [22050, 24000, 16000, 0][sr_idx]
            } else {
                [11025, 12000, 8000, 0][sr_idx]
            },
            576,
        )
    };
    if bitrate_kbps == 0 || sample_rate == 0 {
        return None;
    }
    let coef = if version == 3 { 144 } else { 72 };
    let frame_len = (coef * bitrate_kbps * 1000) / sample_rate + padding;
    (frame_len >= 4).then_some((frame_len, samples))
}

/// MP3 bound by walking frame headers (slice-only, no allocation): exact
/// total samples over every frame header found. The walk RESYNCS like the
/// symphonia demuxer: junk between frames (embedded tags, padding, a
/// false sync) is scanned past byte-by-byte for the next valid header
/// instead of stalling — a stall used to refuse at `u64::MAX` and discard
/// legitimate layers whose sync the strict walk lost, while counting only
/// ever OVER-counts a false sync (the safe direction, backed by the
/// capped streaming decode). The walk refuses at `u64::MAX` as soon as the
/// counted samples bust the per-sound cap (crafted VBR with a
/// high-bitrate first frame followed by a long low-bitrate tail).
fn mp3_decoded_bound(bytes: &[u8]) -> Option<u64> {
    // Skip an ID3v2 tag, then scan a bounded prefix for the first sync.
    let mut start = 0usize;
    if bytes.starts_with(b"ID3") && bytes.len() >= 10 {
        let size = ((bytes[6] as usize & 0x7F) << 21)
            + ((bytes[7] as usize & 0x7F) << 14)
            + ((bytes[8] as usize & 0x7F) << 7)
            + (bytes[9] as usize & 0x7F);
        start = 10 + size;
    }
    let scan_end = (start + 256 * 1024).min(bytes.len());
    let mut pos = start;
    while pos + 4 <= scan_end {
        if mp3_frame_header(bytes, pos).is_some() {
            break;
        }
        pos += 1;
    }
    if pos + 4 > scan_end {
        return None;
    }
    let mut samples: u64 = 0;
    while pos + 4 <= bytes.len() {
        match mp3_frame_header(bytes, pos) {
            Some((frame_len, frame_samples)) => {
                samples = samples.saturating_add(frame_samples);
                if samples.saturating_mul(DECODED_FRAME_BYTES) > MAX_DECODED_SOUND_BYTES {
                    return Some(u64::MAX);
                }
                match pos.checked_add(frame_len) {
                    Some(next) if next > pos => pos = next,
                    _ => break,
                }
            }
            // Resync: byte-scan to the next valid frame header (like the
            // demuxer), so junk/tags between frames do not stall the walk.
            None => pos += 1,
        }
    }
    Some(samples.saturating_mul(DECODED_FRAME_BYTES))
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Cache key for one distinct encoded sound's decoded form.
type DecodedKey = (String, u64, u64);

/// A resolved, ready-to-decode sound layer. Candidate bytes are shared `Arc`s so
/// advancing a layer (or cloning a plan) never deep-copies the audio data on the
/// caller's thread.
#[derive(Debug, Clone)]
pub struct SoundLayerPlan {
    pub object_name: String,
    /// Stable scene-object id (`SceneObject::id`) when the scene carries
    /// one: the layer's identity across replans, independent of its
    /// same-name slot. `None` for plans built without one (legacy
    /// constructor), where the object name is the identity.
    pub object_id: Option<i32>,
    /// VFS path of the initially selected file (first readable candidate in play order).
    pub path: String,
    /// Encoded bytes of the initially selected file.
    pub bytes: std::sync::Arc<[u8]>,
    /// Every readable candidate file (`(path, bytes)`) in initial play order. `Loop`
    /// advances through them in order (wrapping), `Random` re-picks, `Single` plays the
    /// first once.
    pub candidates: Vec<(String, std::sync::Arc<[u8]>)>,
    pub mode: SoundPlaybackMode,
    /// Effective amplitude in `[0, 1]` at plan time (layer × master).
    pub volume: f64,
    /// Raw per-layer volume (before the master multiplier), for live master changes.
    pub layer_volume: f32,
    /// Master volume the plan was made with.
    pub master_volume: f32,
    /// Random delay range between sounds (`mintime`/`maxtime` seconds, sanitized).
    pub min_delay_s: f32,
    pub max_delay_s: f32,
}

impl SoundLayerPlan {
    /// Compatibility constructor from owned byte vectors (converts them to the shared
    /// candidate representation without copying).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        object_name: String,
        path: String,
        bytes: Vec<u8>,
        candidates: Vec<(String, Vec<u8>)>,
        mode: SoundPlaybackMode,
        volume: f64,
        layer_volume: f32,
        master_volume: f32,
        min_delay_s: f32,
        max_delay_s: f32,
    ) -> Self {
        Self {
            object_name,
            object_id: None,
            path,
            bytes: std::sync::Arc::from(bytes),
            candidates: candidates
                .into_iter()
                .map(|(p, b)| (p, std::sync::Arc::from(b)))
                .collect(),
            mode,
            volume,
            layer_volume,
            master_volume,
            min_delay_s,
            max_delay_s,
        }
    }
}

/// Resolves every visible sound object in `objects` to a [`SoundLayerPlan`].
///
/// `visible` and `volume` are resolved against `user_props`. Objects without sounds, hidden
/// objects and files missing from every VFS layer are skipped.
pub fn plan_scene_sounds<R: Rng + ?Sized>(
    vfs: &WallpaperVfs,
    objects: &[SceneObject],
    user_props: &UserPropertyMap,
    master_volume: f32,
    rng: &mut R,
) -> Vec<SoundLayerPlan> {
    let mut plans = Vec::new();
    // One read cache for the whole call: identical paths across layers
    // (or repeated within a layer) share a single `Arc`, and the
    // distinct cached bytes are budgeted by [`MAX_SOUND_PLAN_BYTES`].
    let mut sound_cache: HashMap<String, std::sync::Arc<[u8]>> = HashMap::new();
    let mut sound_cache_bytes: u64 = 0;
    for obj in objects {
        let Some(sound_paths) = &obj.sound else {
            continue;
        };
        if !resolve_bound_bool(&obj.visible, user_props) {
            continue;
        }
        let mode = SoundPlaybackMode::parse(obj.playbackmode.as_deref());
        // Read every readable candidate (skipping missing/undecodable-by-read files with a
        // warning): one bad file must not silence the whole layer when alternatives exist.
        // Bounded by the `MAX_SOUND_*` caps above: the encoded size is
        // gated on the asset's declared size BEFORE any byte is read,
        // identical paths are deduped (within the layer) and shared
        // (across layers, via `sound_cache`).
        let mut ordered: Vec<&String> = sound_paths.iter().collect();
        if mode == SoundPlaybackMode::Random {
            ordered.shuffle(rng);
        }
        let mut candidates: Vec<(String, std::sync::Arc<[u8]>)> = Vec::new();
        let mut layer_bytes: u64 = 0;
        // Attempts, not just ACCEPTED candidates, count toward the cap:
        // every distinct path is inspected at most once per layer (missing
        // and over-cap paths are deduped too, not just readable ones), and
        // the loop breaks once the attempt budget is spent — a crafted
        // scene repeating one missing path thousands of times previously
        // reopened+warned per entry, unbounded, on every replan.
        let mut attempted: std::collections::HashSet<String> = std::collections::HashSet::new();
        for rel in ordered {
            if !attempted.insert(rel.clone()) {
                continue;
            }
            if attempted.len() > MAX_SOUND_CANDIDATES_PER_LAYER {
                tracing::warn!(
                    "Sound layer '{}': candidate cap ({MAX_SOUND_CANDIDATES_PER_LAYER}) reached; skipping {rel}",
                    obj.name
                );
                break;
            }
            let bytes_arc: std::sync::Arc<[u8]> = match sound_cache.get(rel) {
                Some(cached) => cached.clone(),
                None => match vfs.open_asset(rel) {
                    Ok(asset) => {
                        let size = asset.size() as u64;
                        if size > MAX_SOUND_FILE_BYTES {
                            tracing::warn!(
                                "Sound layer '{}': {rel} is {size} bytes, over the {MAX_SOUND_FILE_BYTES}-byte per-file cap; skipping",
                                obj.name
                            );
                            continue;
                        }
                        if sound_cache_bytes.saturating_add(size) > MAX_SOUND_PLAN_BYTES {
                            tracing::warn!(
                                "Sound layer '{}': plan sound budget ({MAX_SOUND_PLAN_BYTES} bytes) reached; skipping {rel}",
                                obj.name
                            );
                            continue;
                        }
                        match asset.read(0..size as usize) {
                            Ok(b) => {
                                let arc: std::sync::Arc<[u8]> = std::sync::Arc::from(b);
                                sound_cache_bytes = sound_cache_bytes.saturating_add(size);
                                sound_cache.insert(rel.clone(), arc.clone());
                                arc
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "Sound layer '{}': cannot read {rel}: {e}",
                                    obj.name
                                );
                                continue;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Sound layer '{}': cannot read {rel}: {e}", obj.name);
                        continue;
                    }
                },
            };
            if layer_bytes.saturating_add(bytes_arc.len() as u64) > MAX_SOUND_LAYER_BYTES {
                tracing::warn!(
                    "Sound layer '{}': layer sound budget ({MAX_SOUND_LAYER_BYTES} bytes) reached; skipping {rel}",
                    obj.name
                );
                continue;
            }
            layer_bytes = layer_bytes.saturating_add(bytes_arc.len() as u64);
            candidates.push((rel.clone(), bytes_arc));
        }
        let Some((path, bytes)) = candidates.first().cloned() else {
            continue;
        };
        let layer_vol = obj
            .volume
            .as_ref()
            .map(|v| resolve_bound_value(v, user_props))
            .unwrap_or(1.0);
        let sanitize_delay =
            |v: Option<f32>| v.filter(|d| d.is_finite() && *d >= 0.0).unwrap_or(0.0);
        let min_delay_s = sanitize_delay(obj.mintime);
        let max_delay_s = sanitize_delay(obj.maxtime).max(min_delay_s);
        plans.push(SoundLayerPlan {
            object_name: obj.name.clone(),
            object_id: obj.id,
            path,
            bytes,
            candidates,
            mode,
            volume: effective_volume(layer_vol, master_volume),
            layer_volume: layer_vol,
            master_volume,
            min_delay_s,
            max_delay_s,
        });
    }
    plans
}

/// A `Single` layer that finished playing naturally (its tick/pause prune
/// removed it): its stable layer identity ([`finished_identity_key`]) +
/// candidate list. A later replan of the SAME layer (same identity and
/// candidates) must not replay it (see `play_plans`); a changed identity
/// (or a fresh start of that layer) supersedes only that layer's record.
/// The identity is deliberately NOT the same-name slot: when an earlier
/// same-name layer leaves the plan, later layers shift slots, and a
/// slot-keyed record would suppress (and stop) a different, still-live
/// layer forever.
struct FinishedSingle {
    key: String,
    candidates: Vec<(String, std::sync::Arc<[u8]>)>,
}

/// Stable identity of a sound layer across replans: the scene object's
/// stable `id` when it carries one, else its name. Two distinct layers
/// sharing a name (and no id) remain indistinguishable — content (the
/// candidate list, compared alongside the key) is then all that
/// separates them, exactly as before this keying existed.
fn finished_identity_key(plan: &SoundLayerPlan) -> String {
    match plan.object_id {
        Some(id) => format!("id:{id}"),
        None => format!("name:{}", plan.object_name),
    }
}

/// One playing layer: its handle plus everything needed to advance to the next file.
struct ActiveLayer {
    handle: StaticSoundHandle,
    plan: SoundLayerPlan,
    /// Index into `plan.candidates` of the file currently playing.
    index: usize,
    /// Same-name occurrence index this layer occupies (its slot among the
    /// same-name plans of the last `play_plans` call), used only to match
    /// LIVE layers to replans. Finished-Single suppression is keyed by
    /// the stable layer identity instead (see [`FinishedSingle`]).
    occurrence: usize,
    /// When the next file should start (set once the current handle stops).
    next_at: Option<std::time::Instant>,
}

/// Plays a scene's sound layers. Defaults to the cpal output backend; any kira [`Backend`]
/// (e.g. `MockBackend`) can be supplied through [`SceneSoundPlayer::from_manager`].
pub struct SceneSoundPlayer<B: Backend = DefaultBackend> {
    manager: AudioManager<B>,
    layers: Vec<ActiveLayer>,
    /// Naturally finished `Single` layers (see [`FinishedSingle`]).
    finished_singles: Vec<FinishedSingle>,
    /// Shared decoded sounds: distinct encoded files decode ONCE and the
    /// resulting `StaticSoundData` (whose frames are an `Arc`) is reused by
    /// every layer/advance referencing the same encoded bytes — the decoded
    /// counterpart of the encoded cache in `plan_scene_sounds`. Bounded in
    /// aggregate by [`MAX_DECODED_PLAN_BYTES`].
    decoded_cache: HashMap<DecodedKey, (StaticSoundData, u64)>,
    /// Encoded-arc pointer -> (weak encoded arc, cache key), so repeat
    /// plays from the same plan arcs skip the content hash. The weak arc
    /// is the ABA guard: a freed `Arc` whose address is recycled by a
    /// different sound must never hit the previous file's entry — the
    /// weak upgrade + `Arc::ptr_eq` validation (plus path/length match)
    /// proves the requested arc IS the mapped allocation, and stale
    /// entries are evicted on sight (and pruned when the map grows).
    decoded_by_ptr: HashMap<usize, (std::sync::Weak<[u8]>, DecodedKey)>,
    decoded_cache_bytes: u64,
    master_volume: f32,
    paused: bool,
    /// When the current pause began (inter-delay `next_at` deadlines shift by the
    /// paused duration on resume, so delays freeze instead of elapsing while paused).
    paused_since: Option<std::time::Instant>,
}

/// Appends one decoded packet's samples to `out` as kira stereo frames,
/// mirroring kira's `load_frames_from_buffer` conversion (mono duplicated,
/// stereo paired, anything else unsupported).
fn append_decoded_frames<S>(
    buffer: &symphonia::core::audio::AudioBuffer<S>,
    out: &mut Vec<Frame>,
) -> Result<(), String>
where
    S: symphonia::core::sample::Sample,
    f32: symphonia::core::conv::FromSample<S>,
{
    use symphonia::core::{audio::Signal, conv::IntoSample};
    match buffer.spec().channels.count() {
        1 => {
            out.extend(
                buffer
                    .chan(0)
                    .iter()
                    .map(|sample| Frame::from_mono((*sample).into_sample())),
            );
            Ok(())
        }
        2 => {
            out.extend(
                buffer
                    .chan(0)
                    .iter()
                    .zip(buffer.chan(1).iter())
                    .map(|(left, right)| Frame::new((*left).into_sample(), (*right).into_sample())),
            );
            Ok(())
        }
        _ => Err("unsupported channel configuration".to_string()),
    }
}

/// Decodes `bytes` with a symphonia packet loop that charges every decoded
/// packet's frames against `max_decoded_bytes` BEFORE converting/appending
/// them, aborting (and dropping all frames) the moment the budget would be
/// exceeded. This mirrors kira's `StaticSoundData::from_cursor` (same
/// probe/codec selection and frame conversion) except the retained frames
/// Vec is bounded packet-by-packet, so a forged-granule OGG (or any stream
/// whose pre-decode bound undershot) cannot expand multi-GB before the
/// per-sound cap is consulted — memory stays within the budget plus one
/// decoded packet's buffer regardless of the encoded expansion ratio.
fn decode_sound_capped(
    bytes: &std::sync::Arc<[u8]>,
    max_decoded_bytes: u64,
) -> Result<StaticSoundData, String> {
    use symphonia::core::{
        audio::AudioBufferRef, errors::Error as SymphoniaError, io::MediaSourceStream,
    };
    let probe = symphonia::default::get_probe();
    let codecs = symphonia::default::get_codecs();
    let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes.clone())), Default::default());
    let mut format_reader = probe
        .format(
            &Default::default(),
            mss,
            &Default::default(),
            &Default::default(),
        )
        .map_err(|e| e.to_string())?
        .format;
    let (track_id, sample_rate, mut decoder) = {
        let track = format_reader
            .default_track()
            .ok_or_else(|| "no default track".to_string())?;
        let sample_rate = track
            .codec_params
            .sample_rate
            .ok_or_else(|| "unknown sample rate".to_string())?;
        let decoder = codecs
            .make(&track.codec_params, &Default::default())
            .map_err(|e| e.to_string())?;
        (track.id, sample_rate, decoder)
    };
    let mut frames: Vec<Frame> = Vec::new();
    let mut decoded_bytes: u64 = 0;
    loop {
        match format_reader.next_packet() {
            Ok(packet) => {
                if packet.track_id() != track_id {
                    continue;
                }
                let buffer = decoder.decode(&packet).map_err(|e| e.to_string())?;
                let packet_bytes = (buffer.frames() as u64).saturating_mul(DECODED_FRAME_BYTES);
                if decoded_bytes.saturating_add(packet_bytes) > max_decoded_bytes {
                    return Err(format!(
                        "decoded frames would exceed the {max_decoded_bytes}-byte budget"
                    ));
                }
                decoded_bytes = decoded_bytes.saturating_add(packet_bytes);
                match &buffer {
                    AudioBufferRef::U8(b) => append_decoded_frames(b, &mut frames)?,
                    AudioBufferRef::U16(b) => append_decoded_frames(b, &mut frames)?,
                    AudioBufferRef::U24(b) => append_decoded_frames(b, &mut frames)?,
                    AudioBufferRef::U32(b) => append_decoded_frames(b, &mut frames)?,
                    AudioBufferRef::S8(b) => append_decoded_frames(b, &mut frames)?,
                    AudioBufferRef::S16(b) => append_decoded_frames(b, &mut frames)?,
                    AudioBufferRef::S24(b) => append_decoded_frames(b, &mut frames)?,
                    AudioBufferRef::S32(b) => append_decoded_frames(b, &mut frames)?,
                    AudioBufferRef::F32(b) => append_decoded_frames(b, &mut frames)?,
                    AudioBufferRef::F64(b) => append_decoded_frames(b, &mut frames)?,
                }
            }
            Err(SymphoniaError::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(StaticSoundData {
        sample_rate,
        frames: frames.into(),
        settings: Default::default(),
        slice: None,
    })
}

impl SceneSoundPlayer<DefaultBackend> {
    /// Opens the default audio output device.
    pub fn new() -> anyhow::Result<Self> {
        let manager = AudioManager::<DefaultBackend>::new(AudioManagerSettings::default())?;
        Ok(Self::from_manager(manager))
    }
}

impl<B: Backend> SceneSoundPlayer<B> {
    pub fn from_manager(manager: AudioManager<B>) -> Self {
        Self {
            manager,
            layers: Vec::new(),
            finished_singles: Vec::new(),
            decoded_cache: HashMap::new(),
            decoded_by_ptr: HashMap::new(),
            decoded_cache_bytes: 0,
            master_volume: 1.0,
            paused: false,
            paused_since: None,
        }
    }

    /// Starts all sound layers using their scene default values (no user-property overrides).
    pub fn start_scene_sounds(
        &mut self,
        vfs: &WallpaperVfs,
        objects: &[SceneObject],
        master_volume: f32,
    ) -> usize {
        self.start_scene_sounds_with(
            vfs,
            objects,
            &UserPropertyMap::new(),
            master_volume,
            &mut rand::thread_rng(),
        )
    }

    /// Starts all sound layers with user-property overrides and an explicit RNG.
    /// Returns the number of sounds that started.
    pub fn start_scene_sounds_with<R: Rng + ?Sized>(
        &mut self,
        vfs: &WallpaperVfs,
        objects: &[SceneObject],
        user_props: &UserPropertyMap,
        master_volume: f32,
        rng: &mut R,
    ) -> usize {
        let plans = plan_scene_sounds(vfs, objects, user_props, master_volume, rng);
        self.play_plans(plans)
    }

    /// Plays `plans` diff-only against whatever is already playing, matched by
    /// object name: among same-name layers the match is by occurrence index
    /// (stable ordering), preferring a layer already on the plan's first
    /// candidate, and a layer keeps playing whenever its current candidate
    /// appears anywhere in the new candidate list (same path and bytes) — a
    /// volume-only change just updates the gain (and the stored plan, which
    /// `set_paused(false)`/advance read) without restarting it. A layer with a
    /// changed sound is retuned (the new candidate starts, then the old handle
    /// stops), layers absent from `plans` are stopped, and new layers start —
    /// except a naturally finished `Single` layer, which is not replayed on a
    /// later replan with the same stable layer identity (scene-object id,
    /// else name) and candidates: suppression is by that identity
    /// regardless of any same-name live match, it is tracked in
    /// `finished_singles` when tick/pause prunes it, and only a changed
    /// identity (or a fresh start of that layer) clears that layer's
    /// record. Keying by identity rather than same-name slot keeps a
    /// shifted later layer (an earlier same-name layer left the plan)
    /// from matching a stale record and being silenced forever.
    /// Returns the number of active layers afterwards.
    pub fn play_plans(&mut self, plans: Vec<SoundLayerPlan>) -> usize {
        if let Some(first) = plans.first() {
            self.master_volume = first.master_volume;
        }
        let mut old_layers: Vec<Option<ActiveLayer>> = std::mem::take(&mut self.layers)
            .into_iter()
            .map(Some)
            .collect();
        let plan_keys: Vec<String> = plans.iter().map(|p| finished_identity_key(p)).collect();
        // Same-name occurrence lists on both sides: old index lists (in
        // `old_layers` order) let a plan claim the old layer at its own
        // same-name occurrence index instead of the first unconsumed name.
        let mut old_occurrences: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, slot) in old_layers.iter().enumerate() {
            if let Some(layer) = slot {
                old_occurrences
                    .entry(layer.plan.object_name.clone())
                    .or_default()
                    .push(idx);
            }
        }
        let mut plan_occurrences: HashMap<String, usize> = HashMap::new();
        let mut result: Vec<ActiveLayer> = Vec::new();
        for plan in plans {
            let occurrence = {
                let n = plan_occurrences
                    .entry(plan.object_name.clone())
                    .or_insert(0);
                let v = *n;
                *n += 1;
                v
            };
            // Finished-Single suppression by stable layer identity: a
            // finished record for THIS layer (identity + candidates)
            // suppresses this plan regardless of any same-name live
            // match below — a live layer belonging to another layer
            // must not be consumed to replay this finished one, and a
            // shifted slot must not suppress a different live layer.
            // A layer that has since been planned/started in a non-Single
            // mode supersedes its finished-Single record (cleared here):
            // suppression applies only while the layer has been Single
            // continuously — otherwise Single→Loop→Single would keep the
            // stale record and silence the live Loop layer forever.
            if plan.mode != SoundPlaybackMode::Single {
                let key = finished_identity_key(&plan);
                self.finished_singles.retain(|f| f.key != key);
            }
            if plan.mode == SoundPlaybackMode::Single
                && self.finished_singles.iter().any(|f| {
                    f.key == finished_identity_key(&plan) && f.candidates == plan.candidates
                })
            {
                continue;
            }
            // Match by stable scene-object id FIRST: when both sides carry
            // ids, only an equal id may claim the live layer (occurrence
            // and name fallbacks below run only when ids are absent on the
            // plan). Without this, the occurrence fallback claims a
            // departed same-name layer's slot for a shifted survivor,
            // restarting it at the wrong position/sound.
            let ids_compatible = |layer: &ActiveLayer| match (plan.object_id, layer.plan.object_id)
            {
                (Some(a), Some(b)) => a == b,
                _ => true,
            };
            let mut match_idx = if plan.object_id.is_some() {
                old_layers.iter().position(|l| {
                    l.as_ref().is_some_and(|layer| {
                        layer.plan.object_id.is_some() && layer.plan.object_id == plan.object_id
                    })
                })
            } else {
                None
            };
            // Candidate-aware match next (an old layer already on this
            // plan's first candidate keeps its position even when same-name
            // layers swapped order), then the same-occurrence old layer,
            // then the first unconsumed same-name layer. When the plan
            // carries an id, only id-compatible layers may be claimed by
            // these fallbacks and the occurrence/first fallbacks are
            // skipped entirely (ids absent only).
            if match_idx.is_none() {
                match_idx = old_layers.iter().position(|l| {
                    l.as_ref().is_some_and(|layer| {
                        layer.plan.object_name == plan.object_name
                            && ids_compatible(layer)
                            && plan.candidates.first().is_some_and(|(fp, fb)| {
                                layer
                                    .plan
                                    .candidates
                                    .get(layer.index)
                                    .is_some_and(|(cp, cb)| cp == fp && cb == fb)
                            })
                    })
                });
            }
            if match_idx.is_none() && plan.object_id.is_none() {
                let occ_candidate = old_occurrences
                    .get(&plan.object_name)
                    .and_then(|idxs| idxs.get(occurrence).copied())
                    .filter(|&idx| old_layers[idx].is_some());
                if let Some(idx) = occ_candidate {
                    match_idx = Some(idx);
                }
            }
            if match_idx.is_none() && plan.object_id.is_none() {
                match_idx = old_layers.iter().position(|l| {
                    l.as_ref()
                        .is_some_and(|layer| layer.plan.object_name == plan.object_name)
                });
            }
            match match_idx {
                Some(idx) => {
                    let mut old = old_layers[idx].take().expect("matched layer present");
                    // Keep playing iff the candidate this layer is currently
                    // on appears ANYWHERE in the new plan's candidate list
                    // (path + bytes; re-planning re-reads files into fresh
                    // Arcs, so pointer equality alone would restart every
                    // layer every time) — not only when it is the plan's
                    // first candidate: a Loop/Random layer advanced through
                    // its list must survive an identical replan instead of
                    // restarting from candidate 0. A layer in its inter-delay
                    // gap (Stopped with a pending `next_at`) has no live
                    // candidate either way; tick then advances from the new
                    // index. Indices follow the new list's first match.
                    let keep_index = old.plan.candidates.get(old.index).and_then(|(cp, cb)| {
                        plan.candidates.iter().position(|(p, b)| p == cp && b == cb)
                    });
                    match keep_index {
                        Some(new_index) => {
                            old.index = new_index;
                            old.occurrence = occurrence;
                            old.plan = plan;
                            if !self.paused
                                && old.handle.state() != kira::sound::PlaybackState::Stopped
                            {
                                let volume =
                                    effective_volume(old.plan.layer_volume, old.plan.master_volume);
                                old.handle.set_volume(volume, Tween::default());
                            }
                            result.push(old);
                        }
                        None => {
                            // Retune: start the new sound first, then stop the
                            // old handle only once its replacement is playing
                            // (a decode failure keeps no stale sound either way:
                            // the old handle is stopped below).
                            let mut played = None;
                            for index in 0..plan.candidates.len() {
                                if let Some(handle) = self.play_candidate(&plan, index) {
                                    played = Some((handle, index));
                                    break;
                                }
                            }
                            old.handle.stop(Tween::default());
                            match played {
                                Some((handle, index)) => {
                                    // A fresh start in ANY mode supersedes
                                    // this layer's finished-Single record:
                                    // the layer is playing again, so a later
                                    // Single replan must not be suppressed by
                                    // the stale record (and a Single→Loop→
                                    // Single switch must not lose the Loop).
                                    let key = finished_identity_key(&plan);
                                    self.finished_singles.retain(|f| f.key != key);
                                    old.handle = handle;
                                    old.index = index;
                                    old.occurrence = occurrence;
                                    old.plan = plan;
                                    old.next_at = None;
                                    result.push(old);
                                }
                                None => tracing::warn!(
                                    "Sound layer '{}': no candidate could be played",
                                    plan.object_name
                                ),
                            }
                        }
                    }
                }
                None => {
                    let mut played = None;
                    for index in 0..plan.candidates.len() {
                        if let Some(handle) = self.play_candidate(&plan, index) {
                            played = Some((handle, index));
                            break;
                        }
                    }
                    match played {
                        Some((handle, index)) => {
                            // Fresh start in any mode supersedes this
                            // layer's finished-Single record (see the
                            // retune branch above).
                            let key = finished_identity_key(&plan);
                            self.finished_singles.retain(|f| f.key != key);
                            result.push(ActiveLayer {
                                handle,
                                plan,
                                index,
                                occurrence,
                                next_at: None,
                            })
                        }
                        None => tracing::warn!(
                            "Sound layer '{}': no candidate could be played",
                            plan.object_name
                        ),
                    }
                }
            }
        }
        // Finished records whose layer identity is absent from this plan
        // set lapse: a layer that disappears and later reappears is a
        // fresh request. (Keyed by identity, not slot: record for layer
        // B survives a replan containing only B even though B shifted
        // into slot 0, and record for a departed layer A lapses there.)
        self.finished_singles.retain(|f| plan_keys.contains(&f.key));
        for mut slot in old_layers.into_iter().flatten() {
            slot.handle.stop(Tween::default());
        }
        let count = result.len();
        self.layers = result;
        count
    }

    /// Records a naturally finished `Single` layer so later replans with
    /// the same stable identity do not replay it (see [`Self::play_plans`]).
    fn record_finished_single(&mut self, plan: &SoundLayerPlan) {
        debug_assert_eq!(plan.mode, SoundPlaybackMode::Single);
        self.finished_singles.push(FinishedSingle {
            key: finished_identity_key(plan),
            candidates: plan.candidates.clone(),
        });
    }

    fn play_candidate(&mut self, plan: &SoundLayerPlan, index: usize) -> Option<StaticSoundHandle> {
        let (path, bytes) = plan.candidates.get(index)?;
        // Per-plan master volume (the volume the plan was made with), not the first
        // plan's: a batch of plans made at different master levels must each play at
        // their own level until a live `set_master_volume` overrides every layer.
        self.play_candidate_bytes(
            &plan.object_name,
            path,
            bytes,
            plan.layer_volume,
            plan.master_volume,
        )
    }

    /// Records the pointer fast-path mapping for a just-resolved decode,
    /// pruning dead (upgradeless) entries once the map grows large so
    /// freed-arc entries cannot accumulate across replans.
    fn remember_decoded_ptr(
        &mut self,
        ptr_key: usize,
        bytes: &std::sync::Arc<[u8]>,
        key: DecodedKey,
    ) {
        if self.decoded_by_ptr.len() >= 1024 {
            self.decoded_by_ptr
                .retain(|_, (weak, _)| weak.upgrade().is_some());
        }
        self.decoded_by_ptr
            .insert(ptr_key, (std::sync::Arc::downgrade(bytes), key));
    }

    /// Decodes (or reuses) the shared decoded form of one encoded file:
    /// first the pre-decode size bound ([`decoded_size_bound`]) rejects
    /// over-cap expansions BEFORE any decode allocation, then a capped
    /// streaming decode ([`decode_sound_capped`]) charges each packet
    /// before appending it, then the cache
    /// returns the one shared `StaticSoundData` per distinct encoded file
    /// (keyed by content, with an arc-pointer fast path), charging the
    /// player's aggregate decoded budget once per distinct sound. The
    /// post-decode size is re-checked against the per-sound cap so an
    /// estimate that undershot still cannot be retained.
    fn decoded_sound(
        &mut self,
        object_name: &str,
        path: &str,
        bytes: &std::sync::Arc<[u8]>,
    ) -> Option<StaticSoundData> {
        let ptr_key = bytes.as_ptr() as usize;
        if let Some((weak, key)) = self.decoded_by_ptr.get(&ptr_key).cloned() {
            // Validate the mapping against the LIVE arc: weak upgrade +
            // pointer identity prove this is the same allocation the
            // entry was recorded for (a recycled address from a freed
            // arc fails here), and the key's path/length must match the
            // request. Anything else is a stale ABA entry: evict it and
            // fall through to the content-keyed lookup below.
            let same_arc = weak
                .upgrade()
                .is_some_and(|upgraded| std::sync::Arc::ptr_eq(&upgraded, bytes));
            if same_arc && key.0 == path && key.1 == bytes.len() as u64 {
                if let Some((data, _)) = self.decoded_cache.get(&key) {
                    return Some(data.clone());
                }
            }
            self.decoded_by_ptr.remove(&ptr_key);
        }
        let bound = decoded_size_bound(bytes);
        if bound > MAX_DECODED_SOUND_BYTES {
            tracing::warn!(
                "Sound layer '{object_name}': {path} would decode to over {MAX_DECODED_SOUND_BYTES} bytes (pre-decode estimate {bound}); skipping"
            );
            return None;
        }
        let key: DecodedKey = (path.to_string(), bytes.len() as u64, fnv1a64(bytes));
        if let Some((data, _)) = self.decoded_cache.get(&key) {
            let data = data.clone();
            self.remember_decoded_ptr(ptr_key, bytes, key);
            return Some(data);
        }
        // Capped streaming decode (not kira's unbounded `from_cursor`):
        // each packet's frames are charged against the per-sound budget
        // before being appended, so an undershot pre-decode bound still
        // cannot retain multi-GB frames.
        let sound_data = match decode_sound_capped(bytes, MAX_DECODED_SOUND_BYTES) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("Sound layer '{object_name}': cannot decode {path}: {e}");
                return None;
            }
        };
        // Charge the decoded size: the retained frames are the real
        // memory cost (a highly-compressed stream can expand far past
        // its encoded size), so a decode past the cap is dropped
        // instead of retained and played.
        let decoded_bytes = std::mem::size_of_val(&*sound_data.frames) as u64;
        if decoded_bytes > MAX_DECODED_SOUND_BYTES {
            tracing::warn!(
                "Sound layer '{object_name}': {path} decodes to {decoded_bytes} bytes, over the {MAX_DECODED_SOUND_BYTES}-byte decoded cap; skipping"
            );
            return None;
        }
        if self.decoded_cache_bytes.saturating_add(decoded_bytes) > MAX_DECODED_PLAN_BYTES {
            tracing::warn!(
                "Sound layer '{object_name}': {path} would exceed the aggregate decoded budget ({MAX_DECODED_PLAN_BYTES} bytes); skipping"
            );
            return None;
        }
        self.decoded_cache_bytes = self.decoded_cache_bytes.saturating_add(decoded_bytes);
        self.decoded_cache
            .insert(key.clone(), (sound_data.clone(), decoded_bytes));
        self.remember_decoded_ptr(ptr_key, bytes, key);
        Some(sound_data)
    }

    fn play_candidate_bytes(
        &mut self,
        object_name: &str,
        path: &str,
        bytes: &std::sync::Arc<[u8]>,
        layer_volume: f32,
        master_volume: f32,
    ) -> Option<StaticSoundHandle> {
        let sound_data = self.decoded_sound(object_name, path, bytes)?;
        // No loop_region: advancement (Loop/Random) is driven by `tick` so every file in
        // the list actually plays, with the mintime/maxtime delay in between.
        let target_volume = effective_volume(layer_volume, master_volume);
        // Paused start: begin at zero gain so no samples escape before the pause lands
        // (the previous play-then-pause ordering produced an audible blip).
        let initial_volume = if self.paused { 0.0 } else { target_volume };
        let sound_data = sound_data.volume(initial_volume);
        match self.manager.play(sound_data) {
            Ok(mut handle) => {
                if self.paused {
                    // Hold FULLY silent while paused: the sound started at zero gain
                    // above; pausing at zero and NOT fading the gain up to target
                    // (the previous cook did pause-fade + rising volume tween, either
                    // of which can let samples through) guarantees nothing escapes.
                    // `set_paused(false)` applies the target gain on resume.
                    handle.pause(Tween::default());
                }
                Some(handle)
            }
            Err(e) => {
                tracing::warn!("Sound layer '{object_name}': play failed: {e}");
                None
            }
        }
    }

    fn sample_delay(plan: &SoundLayerPlan) -> std::time::Duration {
        use rand::Rng;
        // Clamp to a sane range first: scene-supplied mintime/maxtime can be huge
        // finite f32s (1e30) on which `Duration::from_secs_f32` panics, and NaN would
        // poison the range. Inter-sound delays beyond a day are never meaningful.
        const MAX_DELAY_S: f32 = 86_400.0;
        let sanitize = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, MAX_DELAY_S)
            } else {
                0.0
            }
        };
        let (min, max) = (
            sanitize(plan.min_delay_s),
            sanitize(plan.max_delay_s).max(sanitize(plan.min_delay_s)),
        );
        let secs = if max > min {
            rand::thread_rng().gen_range(min..=max)
        } else {
            min
        };
        std::time::Duration::from_secs_f32(secs.clamp(0.0, MAX_DELAY_S))
    }

    /// Advances finished layers: `Loop` walks the candidate list in order (wrapping),
    /// `Random` re-picks, `Single` ends. Callers invoke this once per frame/tick; the
    /// sampled `mintime`/`maxtime` delay applies between sounds.
    pub fn tick(&mut self) {
        // Frozen while paused: inter-delay deadlines must not elapse (and finished
        // sounds must not advance) behind the pause. `set_paused(false)` shifts
        // `next_at` by the paused duration.
        if self.paused {
            return;
        }
        let now = std::time::Instant::now();
        let mut i = 0;
        while i < self.layers.len() {
            let finished = self.layers[i].handle.state() == kira::sound::PlaybackState::Stopped;
            if !finished {
                i += 1;
                continue;
            }
            let mode = self.layers[i].plan.mode;
            if mode == SoundPlaybackMode::Single {
                // Natural finish: remember the identity so a replan with
                // the same candidates does not replay this Single.
                let finished_plan = self.layers[i].plan.clone();
                self.record_finished_single(&finished_plan);
                self.layers.remove(i);
                continue;
            }
            if self.layers[i].next_at.is_none() {
                let delay = Self::sample_delay(&self.layers[i].plan);
                self.layers[i].next_at = Some(now + delay);
            }
            if self.layers[i].next_at.is_some_and(|due| now < due) {
                i += 1;
                continue;
            }
            // Advance: Loop -> next in order; Random -> a fresh pick. Only the small
            // per-candidate fields are cloned (path string + Arc bytes), never the
            // whole plan with its audio data.
            let (mode, current) = {
                let layer = &self.layers[i];
                (layer.plan.mode, layer.index)
            };
            let count = self.layers[i].plan.candidates.len();
            if count == 0 {
                self.layers.remove(i);
                continue;
            }
            let start = match mode {
                SoundPlaybackMode::Loop => (current + 1) % count,
                SoundPlaybackMode::Random => {
                    use rand::seq::SliceRandom;
                    let mut indices: Vec<usize> = (0..count).collect();
                    indices.shuffle(&mut rand::thread_rng());
                    indices.first().copied().unwrap_or(0)
                }
                SoundPlaybackMode::Single => unreachable!("handled above"),
            };
            let mut advanced = None;
            for step in 0..count {
                let index = (start + step) % count;
                let (object_name, path, bytes, layer_volume, master_volume) = {
                    let plan = &self.layers[i].plan;
                    let cand = &plan.candidates[index];
                    (
                        plan.object_name.clone(),
                        cand.0.clone(),
                        cand.1.clone(),
                        plan.layer_volume,
                        plan.master_volume,
                    )
                };
                if let Some(handle) = self.play_candidate_bytes(
                    &object_name,
                    &path,
                    &bytes,
                    layer_volume,
                    master_volume,
                ) {
                    advanced = Some((handle, index));
                    break;
                }
            }
            match advanced {
                Some((handle, index)) => {
                    self.layers[i].handle = handle;
                    self.layers[i].index = index;
                    self.layers[i].next_at = None;
                    i += 1;
                }
                None => {
                    self.layers.remove(i);
                }
            }
        }
    }

    /// Live master volume changes without restarting any sound (positions keep playing).
    pub fn set_master_volume(&mut self, master_volume: f32) {
        self.master_volume = master_volume;
        for layer in &mut self.layers {
            // Update the stored plan too: `tick` advances finished Loop/Random
            // layers using the plan's master volume, so a live change that only
            // touched the playing handle would silently revert at the next advance.
            // The plan's derived `volume` snapshot is refreshed with it, so the
            // stored plan never keeps reporting the pre-change effective volume.
            layer.plan.master_volume = master_volume;
            layer.plan.volume = effective_volume(layer.plan.layer_volume, master_volume);
            if !self.paused {
                let volume = effective_volume(layer.plan.layer_volume, master_volume);
                layer.handle.set_volume(volume, Tween::default());
            }
            // While paused the gain stays at zero (see play_candidate_bytes);
            // resume applies the plan's now-current volume.
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        // Prune naturally finished Single layers first so pause/resume never touches
        // dead sounds. Loop/Random layers in their inter-delay gap are also Stopped,
        // but they are NOT finished: dropping them here would silently end a loop
        // that should resume, so they are kept (tick advances them when due).
        // The prune is a natural finish too: record each pruned Single so a
        // later replan does not replay it (tick would have recorded it).
        let finished_singles: Vec<SoundLayerPlan> = self
            .layers
            .iter()
            .filter(|l| {
                l.plan.mode == SoundPlaybackMode::Single
                    && l.handle.state() == kira::sound::PlaybackState::Stopped
            })
            .map(|l| l.plan.clone())
            .collect();
        for plan in &finished_singles {
            self.record_finished_single(plan);
        }
        self.layers.retain(|l| {
            l.plan.mode != SoundPlaybackMode::Single
                || l.handle.state() != kira::sound::PlaybackState::Stopped
        });
        if paused && !self.paused {
            self.paused_since = Some(std::time::Instant::now());
        }
        if !paused {
            if let Some(since) = self.paused_since.take() {
                // Freeze inter-delay accounting across the pause: shift every pending
                // `next_at` by how long we were paused, so a delay cannot elapse
                // (and fire immediately on resume) while paused.
                let shift = since.elapsed();
                for layer in &mut self.layers {
                    if let Some(due) = layer.next_at {
                        layer.next_at = Some(due + shift);
                    }
                }
            }
        }
        self.paused = paused;
        for layer in &mut self.layers {
            if paused {
                layer.handle.pause(Tween::default());
            } else {
                layer.handle.resume(Tween::default());
                // Apply the target gain only now that the sound is unpaused (sounds
                // that started while paused were held at zero gain).
                let volume = effective_volume(layer.plan.layer_volume, layer.plan.master_volume);
                layer.handle.set_volume(volume, Tween::default());
            }
        }
    }

    /// Silences every active sound WITHOUT discarding playback state: the
    /// layers (with their candidate indices) and the finished-Single
    /// records are all kept, unlike [`Self::stop_all`]. Used when the
    /// owning host/window is lost but the same player may resume later:
    /// every handle is paused (and the player marked paused, starting the
    /// pause clock `set_paused(false)` uses to shift inter-delay
    /// deadlines), so nothing sounds while suspended and a later resume
    /// continues in place. No finished Single is pruned or recorded here.
    pub fn suspend_all_preserving(&mut self) {
        if !self.paused {
            self.paused_since = Some(std::time::Instant::now());
            self.paused = true;
        }
        for layer in &mut self.layers {
            layer.handle.pause(Tween::default());
        }
    }

    /// Stops and releases every active sound.
    pub fn stop_all(&mut self) {
        for layer in &mut self.layers {
            layer.handle.stop(Tween::default());
        }
        self.layers.clear();
        // An explicit stop-all is a fresh start boundary: finished-Single
        // records lapse so the next plans play from the top again, and the
        // shared decoded cache (with its aggregate budget) resets with it.
        self.finished_singles.clear();
        self.decoded_cache.clear();
        self.decoded_by_ptr.clear();
        self.decoded_cache_bytes = 0;
    }

    pub fn active_sound_count(&self) -> usize {
        self.layers
            .iter()
            .filter(|l| l.handle.state() != kira::sound::PlaybackState::Stopped)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kira::manager::backend::mock::MockBackend;
    use kira::sound::PlaybackState;
    use rand::rngs::StdRng;
    use rand::SeedableRng;
    use std::fs;
    use std::path::PathBuf;
    use truongpaper_we_formats::scene_schema::{parse_scene_json, parse_user_properties};
    use truongpaper_we_formats::vfs::WeVirtualFileSystem;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "truongpaper-sound-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Minimal 16-bit mono PCM WAV.
    fn wav_bytes(frames: usize) -> Vec<u8> {
        let sample_rate = 8_000u32;
        let data_len = (frames * 2) as u32;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend((36 + data_len).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend(16u32.to_le_bytes());
        b.extend(1u16.to_le_bytes()); // PCM
        b.extend(1u16.to_le_bytes()); // mono
        b.extend(sample_rate.to_le_bytes());
        b.extend((sample_rate * 2).to_le_bytes());
        b.extend(2u16.to_le_bytes());
        b.extend(16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend(data_len.to_le_bytes());
        for i in 0..frames {
            b.extend(((i as i16 % 64) * 256).to_le_bytes());
        }
        b
    }

    const SCENE: &str = r#"{
        "general": {},
        "objects": [
            { "name": "Ambience", "sound": ["sounds/a.wav"], "volume": { "user": "vol", "value": 0.5 } },
            { "name": "Rain", "sound": ["sounds/r1.wav", "sounds/r2.wav", "sounds/r3.wav"], "playbackmode": "random" },
            { "name": "Bell", "sound": ["sounds/missing.wav"], "playbackmode": "single" },
            { "name": "Hidden", "sound": ["sounds/a.wav"], "visible": { "user": "show_hidden", "value": false } },
            { "name": "Image", "image": "models/bg.json" },
            { "name": "Empty", "sound": [] }
        ]
    }"#;

    fn mount_sounds(tmp: &TempDir) -> WallpaperVfs {
        let sounds = tmp.0.join("wall").join("sounds");
        fs::create_dir_all(&sounds).unwrap();
        for name in ["a.wav", "r1.wav", "r2.wav", "r3.wav"] {
            fs::write(sounds.join(name), wav_bytes(64)).unwrap();
        }
        WeVirtualFileSystem::mount(tmp.0.join("wall"), tmp.0.join("core"))
    }

    #[test]
    fn playback_mode_parsing() {
        assert_eq!(SoundPlaybackMode::parse(None), SoundPlaybackMode::Loop);
        assert_eq!(
            SoundPlaybackMode::parse(Some("loop")),
            SoundPlaybackMode::Loop
        );
        assert_eq!(
            SoundPlaybackMode::parse(Some("random")),
            SoundPlaybackMode::Random
        );
        assert_eq!(
            SoundPlaybackMode::parse(Some(" Single ")),
            SoundPlaybackMode::Single
        );
        assert_eq!(
            SoundPlaybackMode::parse(Some("bogus")),
            SoundPlaybackMode::Loop
        );
        assert!(SoundPlaybackMode::Loop.is_loop());
        assert!(!SoundPlaybackMode::Random.is_loop());
        assert!(!SoundPlaybackMode::Single.is_loop());
    }

    #[test]
    fn volume_is_clamped() {
        assert_eq!(effective_volume(0.5, 0.5), 0.25);
        assert_eq!(effective_volume(2.0, 1.0), 1.0);
        assert_eq!(effective_volume(-1.0, 1.0), 0.0);
        assert_eq!(effective_volume(f32::NAN, 1.0), 0.0);
        assert_eq!(effective_volume(1.0, 0.0), 0.0);
    }

    #[test]
    fn random_selection_is_seeded_and_covers_all_entries() {
        let paths: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let pick = |seed| {
            let mut rng = StdRng::seed_from_u64(seed);
            (0..20)
                .map(|_| select_sound_path(&paths, SoundPlaybackMode::Random, &mut rng).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(pick(7), pick(7), "same seed must give the same sequence");
        let mut seen: Vec<&str> = pick(7);
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen, vec!["a", "b", "c"]);

        let mut rng = StdRng::seed_from_u64(1);
        for mode in [SoundPlaybackMode::Loop, SoundPlaybackMode::Single] {
            assert_eq!(select_sound_path(&paths, mode, &mut rng), Some("a"));
        }
        assert_eq!(
            select_sound_path(&[], SoundPlaybackMode::Random, &mut rng),
            None
        );
    }

    #[test]
    fn plans_resolve_files_through_vfs() {
        let tmp = TempDir::new("plan");
        let vfs = mount_sounds(&tmp);
        let scene = parse_scene_json(SCENE).unwrap();
        let mut rng = StdRng::seed_from_u64(42);

        let plans = plan_scene_sounds(&vfs, &scene.objects, &UserPropertyMap::new(), 0.8, &mut rng);
        let names: Vec<&str> = plans.iter().map(|p| p.object_name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Ambience", "Rain"],
            "missing/hidden/empty layers are skipped"
        );

        let ambience = &plans[0];
        assert_eq!(ambience.path, "sounds/a.wav");
        assert_eq!(ambience.mode, SoundPlaybackMode::Loop);
        assert!(&*ambience.bytes == wav_bytes(64).as_slice());
        assert!((ambience.volume - 0.4).abs() < 1e-6);

        let rain = &plans[1];
        assert_eq!(rain.mode, SoundPlaybackMode::Random);
        assert!(["sounds/r1.wav", "sounds/r2.wav", "sounds/r3.wav"].contains(&rain.path.as_str()));
        assert_eq!(rain.volume, 0.8f32 as f64);

        let props = parse_user_properties(r#"{ "vol": 2.0, "show_hidden": true }"#).unwrap();
        let plans = plan_scene_sounds(&vfs, &scene.objects, &props, 1.0, &mut rng);
        let names: Vec<&str> = plans.iter().map(|p| p.object_name.as_str()).collect();
        assert_eq!(names, vec!["Ambience", "Rain", "Hidden"]);
        assert_eq!(plans[0].volume, 1.0, "user override is clamped");
    }

    #[test]
    fn plans_reject_path_traversal() {
        let tmp = TempDir::new("traversal");
        let vfs = mount_sounds(&tmp);
        fs::write(tmp.0.join("secret.wav"), wav_bytes(8)).unwrap();
        let scene = parse_scene_json(
            r#"{ "general": {}, "objects": [ { "name": "x", "sound": ["../secret.wav"] } ] }"#,
        )
        .unwrap();
        let mut rng = StdRng::seed_from_u64(0);
        assert!(
            plan_scene_sounds(&vfs, &scene.objects, &UserPropertyMap::new(), 1.0, &mut rng)
                .is_empty()
        );
    }

    #[test]
    fn mock_backend_plays_pauses_and_stops() {
        let tmp = TempDir::new("mock");
        let vfs = mount_sounds(&tmp);
        let scene = parse_scene_json(SCENE).unwrap();
        let manager = AudioManager::<MockBackend>::new(AudioManagerSettings::default()).unwrap();
        let mut player = SceneSoundPlayer::from_manager(manager);
        let mut rng = StdRng::seed_from_u64(3);

        let started = player.start_scene_sounds_with(
            &vfs,
            &scene.objects,
            &UserPropertyMap::new(),
            1.0,
            &mut rng,
        );
        assert_eq!(started, 2);
        assert_eq!(player.active_sound_count(), 2);
        assert!(player
            .layers
            .iter()
            .all(|l| l.handle.state() == PlaybackState::Playing));
        // Live volume changes apply without restarting the sounds.
        player.set_master_volume(0.5);
        assert_eq!(player.active_sound_count(), 2);
        // …and update the stored plans (derived volume included), so neither
        // readback nor the next Loop/Random advance reverts to the old level.
        assert!(player.layers.iter().all(|l| {
            l.plan.master_volume == 0.5
                && (l.plan.volume - effective_volume(l.plan.layer_volume, 0.5)).abs() < 1e-9
        }));

        player.set_paused(true);
        player.set_paused(false);

        let bad = SoundLayerPlan::new(
            "bad".into(),
            "x.wav".into(),
            b"not audio".to_vec(),
            vec![("x.wav".into(), b"not audio".to_vec())],
            SoundPlaybackMode::Single,
            1.0,
            1.0,
            1.0,
            0.0,
            0.0,
        );
        assert_eq!(player.play_plans(vec![bad]), 0);

        player.stop_all();
        assert_eq!(player.active_sound_count(), 0);
    }

    #[test]
    fn play_plans_diff_keeps_unchanged_and_retunes_changed_layers() {
        let tmp = TempDir::new("diff");
        let vfs = mount_sounds(&tmp);
        let scene = parse_scene_json(SCENE).unwrap();
        let manager = AudioManager::<MockBackend>::new(AudioManagerSettings::default()).unwrap();
        let mut player = SceneSoundPlayer::from_manager(manager);
        let mut rng = StdRng::seed_from_u64(5);
        let plans = plan_scene_sounds(&vfs, &scene.objects, &UserPropertyMap::new(), 1.0, &mut rng);
        assert_eq!(player.play_plans(plans.clone()), 2);
        // Identical re-plan (fresh byte Arcs from a new VFS pass, same content):
        // both layers keep playing without a restart; a volume-only change
        // lands on the stored plan of the kept layer.
        let mut replans =
            plan_scene_sounds(&vfs, &scene.objects, &UserPropertyMap::new(), 1.0, &mut rng);
        replans[0].layer_volume = 0.25;
        replans[0].volume = effective_volume(0.25, 1.0);
        assert_eq!(player.play_plans(replans), 2);
        assert_eq!(player.active_sound_count(), 2);
        assert_eq!(player.layers[0].plan.layer_volume, 0.25);
        // Dropping a layer stops it; the remaining (unchanged) layer keeps going.
        let kept = plans.into_iter().take(1).collect::<Vec<_>>();
        assert_eq!(player.play_plans(kept), 1);
        assert_eq!(player.layers.len(), 1);
        assert_eq!(player.active_sound_count(), 1);
        player.stop_all();
    }

    #[test]
    fn play_plans_keep_anywhere_occurrence_and_finished_single() {
        let make_plan =
            |name: &str, cands: &[(&str, usize)], mode: SoundPlaybackMode| -> SoundLayerPlan {
                let candidates: Vec<(String, Vec<u8>)> = cands
                    .iter()
                    .map(|(p, f)| (p.to_string(), wav_bytes(*f)))
                    .collect();
                let (path, bytes) = candidates.first().cloned().unwrap();
                SoundLayerPlan::new(
                    name.into(),
                    path,
                    bytes,
                    candidates,
                    mode,
                    1.0,
                    1.0,
                    1.0,
                    0.0,
                    0.0,
                )
            };
        let manager = AudioManager::<MockBackend>::new(AudioManagerSettings::default()).unwrap();
        let mut player = SceneSoundPlayer::from_manager(manager);

        // Keep-anywhere: a Loop layer advanced to candidate 2 survives an
        // identical replan (position/index kept), instead of restarting
        // from candidate 0.
        let loop_cands = [("a.wav", 32usize), ("b.wav", 48), ("c.wav", 64)];
        assert_eq!(
            player.play_plans(vec![make_plan(
                "Loop",
                &loop_cands,
                SoundPlaybackMode::Loop
            )]),
            1
        );
        player.layers[0].index = 2;
        assert_eq!(
            player.play_plans(vec![make_plan(
                "Loop",
                &loop_cands,
                SoundPlaybackMode::Loop
            )]),
            1
        );
        assert_eq!(
            player.layers[0].index, 2,
            "advanced layer must be kept anywhere"
        );

        // Occurrence/candidate-aware match: same-name layers whose plans
        // swapped order keep their sounds (the a-layer's index stays 1).
        player.stop_all();
        let a_cands = [("a1.wav", 32usize), ("a2.wav", 48)];
        let b_cands = [("b1.wav", 64usize), ("b2.wav", 80)];
        assert_eq!(
            player.play_plans(vec![
                make_plan("Dup", &a_cands, SoundPlaybackMode::Loop),
                make_plan("Dup", &b_cands, SoundPlaybackMode::Loop),
            ]),
            2
        );
        player.layers[0].index = 1; // A-layer sits on a2; B-layer on b1.
        assert_eq!(
            player.play_plans(vec![
                make_plan("Dup", &b_cands, SoundPlaybackMode::Loop),
                make_plan("Dup", &a_cands, SoundPlaybackMode::Loop),
            ]),
            2
        );
        assert_eq!(player.layers[0].plan.candidates[0].0, "b1.wav");
        assert_eq!(player.layers[1].index, 1, "swapped A-layer must keep a2");

        // Finished Single: recorded on natural finish (tick/set_paused
        // prune) and not replayed by an identical replan; a changed
        // identity plays, and stop_all clears the record.
        player.stop_all();
        let single = [("s.wav", 64usize)];
        assert_eq!(
            player.play_plans(vec![make_plan("Bell", &single, SoundPlaybackMode::Single)]),
            1
        );
        // Simulate the natural-finish prune tick/set_paused perform (the
        // mock backend does not transition a stopped handle to `Stopped`
        // without an external process pump): record + remove.
        let finished_plan = player.layers[0].plan.clone();
        player.record_finished_single(&finished_plan);
        player.layers.remove(0);
        assert!(player.layers.is_empty());
        assert_eq!(
            player.play_plans(vec![make_plan("Bell", &single, SoundPlaybackMode::Single)]),
            0,
            "finished Single must not replay on an identical replan"
        );
        let changed = [("s2.wav", 48usize)];
        assert_eq!(
            player.play_plans(vec![make_plan("Bell", &changed, SoundPlaybackMode::Single)]),
            1,
            "changed plan identity plays again"
        );
        // A second recorded finish (the tick path records the same way)
        // also suppresses the next identical replan.
        let finished_plan = player.layers[0].plan.clone();
        player.record_finished_single(&finished_plan);
        player.layers.remove(0);
        assert!(player.layers.is_empty());
        assert_eq!(
            player.play_plans(vec![make_plan("Bell", &changed, SoundPlaybackMode::Single)]),
            0
        );
        player.stop_all();
        assert_eq!(
            player.play_plans(vec![make_plan("Bell", &changed, SoundPlaybackMode::Single)]),
            1,
            "stop_all clears finished records"
        );
        // suspend_all_preserving silences without discarding layers,
        // candidate indices, or finished records (owner-loss path).
        player.suspend_all_preserving();
        assert_eq!(player.layers.len(), 1, "suspend keeps the layer");
        assert!(player.paused, "suspend marks the player paused");
        player.set_paused(false);
        let finished_plan = player.layers[0].plan.clone();
        player.record_finished_single(&finished_plan);
        player.layers.remove(0);
        player.suspend_all_preserving();
        assert_eq!(
            player.finished_singles.len(),
            1,
            "suspend keeps finished records"
        );
        assert_eq!(
            player.play_plans(vec![make_plan("Bell", &changed, SoundPlaybackMode::Single)]),
            0,
            "finished record survives suspend and still suppresses its occurrence"
        );
        player.stop_all();
    }

    #[test]
    fn finished_single_suppression_is_by_layer_identity_not_slot() {
        let make_plan = |name: &str, id: i32, mode: SoundPlaybackMode| -> SoundLayerPlan {
            let candidates: Vec<(String, Vec<u8>)> = vec![("s.wav".to_string(), wav_bytes(64))];
            let (path, bytes) = candidates.first().cloned().unwrap();
            let mut plan = SoundLayerPlan::new(
                name.into(),
                path,
                bytes,
                candidates,
                mode,
                1.0,
                1.0,
                1.0,
                0.0,
                0.0,
            );
            plan.object_id = Some(id);
            plan
        };
        let manager = AudioManager::<MockBackend>::new(AudioManagerSettings::default()).unwrap();
        let mut player = SceneSoundPlayer::from_manager(manager);
        // Two same-name Single layers with identical candidates, told
        // apart only by their stable scene-object ids.
        assert_eq!(
            player.play_plans(vec![
                make_plan("Dup", 1, SoundPlaybackMode::Single),
                make_plan("Dup", 2, SoundPlaybackMode::Single),
            ]),
            2
        );
        // Layer 1 finishes naturally and leaves the plan.
        let finished_plan = player.layers[0].plan.clone();
        assert_eq!(finished_plan.object_id, Some(1));
        player.record_finished_single(&finished_plan);
        player.layers.remove(0);
        // A replan with only layer 2: it shifts into slot 0 with the
        // same candidates, but it is a DIFFERENT layer — the stale
        // slot-keyed record must not suppress (and stop) it forever.
        assert_eq!(
            player.play_plans(vec![make_plan("Dup", 2, SoundPlaybackMode::Single)]),
            1,
            "shifted layer must not match the earlier layer's finished record"
        );
        assert_eq!(player.active_sound_count(), 1);
        assert_eq!(player.layers[0].plan.object_id, Some(2));
        // The finished layer itself, replanned with its identity and
        // candidates unchanged while still in the plan set, IS
        // suppressed.
        player.stop_all();
        assert_eq!(
            player.play_plans(vec![make_plan("Dup", 1, SoundPlaybackMode::Single)]),
            1
        );
        let finished_plan = player.layers[0].plan.clone();
        player.record_finished_single(&finished_plan);
        player.layers.remove(0);
        assert_eq!(
            player.play_plans(vec![make_plan("Dup", 1, SoundPlaybackMode::Single)]),
            0,
            "same-identity replan of the finished layer stays suppressed"
        );
        player.stop_all();
    }

    #[test]
    fn plan_caps_candidates_and_dedups_repeated_paths() {
        let tmp = TempDir::new("caps");
        let sounds = tmp.0.join("wall").join("sounds");
        fs::create_dir_all(&sounds).unwrap();
        for i in 0..20 {
            fs::write(sounds.join(format!("c{i}.wav")), wav_bytes(16)).unwrap();
        }
        // Over-cap encoded file: sparse, so the test stays cheap — the
        // size gate must reject it from its metadata without reading.
        let big = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .open(sounds.join("big.wav"))
            .unwrap();
        big.set_len(MAX_SOUND_FILE_BYTES + 1).unwrap();

        let mut list: Vec<String> = vec!["sounds/c0.wav".to_string(); 5];
        for i in 1..20 {
            list.push(format!("sounds/c{i}.wav"));
        }
        let list_json = list
            .iter()
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join(",");
        let scene_json = format!(
            r#"{{ "general": {{}}, "objects": [
                {{ "name": "Many", "sound": [{list_json}] }},
                {{ "name": "Big", "sound": ["sounds/big.wav", "sounds/c0.wav"] }}
            ] }}"#
        );
        let vfs = WeVirtualFileSystem::mount(tmp.0.join("wall"), tmp.0.join("core"));
        let scene = parse_scene_json(&scene_json).unwrap();
        let mut rng = StdRng::seed_from_u64(0);
        let plans = plan_scene_sounds(&vfs, &scene.objects, &UserPropertyMap::new(), 1.0, &mut rng);
        assert_eq!(plans.len(), 2);
        // Candidate count capped, repeats of c0 deduped in-layer.
        assert_eq!(plans[0].candidates.len(), MAX_SOUND_CANDIDATES_PER_LAYER);
        assert_eq!(plans[0].candidates[0].0, "sounds/c0.wav");
        let mut paths: Vec<&str> = plans[0]
            .candidates
            .iter()
            .map(|(p, _)| p.as_str())
            .collect();
        let unique: std::collections::HashSet<&str> = paths.drain(..).collect();
        assert_eq!(unique.len(), MAX_SOUND_CANDIDATES_PER_LAYER);
        // The over-cap file is skipped without a read; the cached c0
        // read is shared across layers (one read, one Arc).
        assert_eq!(plans[1].candidates.len(), 1);
        assert_eq!(plans[1].candidates[0].0, "sounds/c0.wav");
        assert!(std::sync::Arc::ptr_eq(
            &plans[0].candidates[0].1,
            &plans[1].candidates[0].1
        ));
    }

    #[test]
    fn decoded_bound_estimates_wav_mp3_and_flac_before_decode() {
        // WAV: exact frames (8000) * 8 B/frame.
        assert_eq!(decoded_size_bound(&wav_bytes(8000)), 8000 * 8);
        // MP3: MPEG1 Layer III 128 kbps @48 kHz frames are 384 B / 1152
        // samples; 100 frames -> 115200 samples * 8.
        let mut mp3 = Vec::new();
        for _ in 0..100 {
            let mut frame = vec![0u8; 384];
            frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x94, 0x00]); // MPEG1 L3 128k @48k: 384 B frames
            mp3.extend_from_slice(&frame);
        }
        assert_eq!(decoded_size_bound(&mp3), 100 * 1152 * 8);
        // Garbage after valid frames: the walk resyncs (demuxer-like) and
        // counts only real frames — symphonia ends the stream at the
        // garbage, so the counted frames are the whole decode. (The old
        // stall-to-MAX verdict discarded legitimate layers over trailing
        // junk/tags.)
        let mut stalled = mp3.clone();
        stalled.extend_from_slice(&vec![0x01u8; 8192]);
        assert_eq!(decoded_size_bound(&stalled), 100 * 1152 * 8);
        // Junk BETWEEN frames likewise resyncs to the frames after it.
        let mut with_gap = mp3.clone();
        with_gap.extend_from_slice(&vec![0x01u8; 4096]);
        with_gap.extend_from_slice(&mp3);
        assert_eq!(decoded_size_bound(&with_gap), 200 * 1152 * 8);
        // Enough frames to bust the per-sound cap refuse during the walk.
        let mut huge = Vec::new();
        for _ in 0..30_000 {
            let mut frame = vec![0u8; 384];
            frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x94, 0x00]); // MPEG1 L3 128k @48k: 384 B frames
            huge.extend_from_slice(&frame);
        }
        assert_eq!(decoded_size_bound(&huge), u64::MAX);
        // FLAC STREAMINFO total samples (36-bit) * 8.
        let mut flac = b"fLaC".to_vec();
        flac.extend_from_slice(&[0, 0, 0, 34]); // last-block, STREAMINFO, len 34
        let mut streaminfo = vec![0u8; 34];
        streaminfo[14..18].copy_from_slice(&1_000_000u32.to_be_bytes());
        flac.extend_from_slice(&streaminfo);
        assert_eq!(decoded_size_bound(&flac), 1_000_000 * 8);
        // FLAC with unknown total samples (0) fails closed.
        let mut flac0 = b"fLaC".to_vec();
        flac0.extend_from_slice(&[0, 0, 0, 34]);
        flac0.extend_from_slice(&vec![0u8; 34]);
        assert_eq!(decoded_size_bound(&flac0), u64::MAX);
        // MP4: mvhd timescale 1000, duration 60000 (=60 s) at the 96 kHz
        // ceiling -> 60 * 96000 * 8.
        let mut mp4 = Vec::new();
        mp4.extend_from_slice(&24u32.to_be_bytes());
        mp4.extend_from_slice(b"ftyp");
        mp4.extend_from_slice(&[0u8; 16]);
        let mut mvhd = vec![0u8; 20];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&60_000u32.to_be_bytes());
        let mut moov_body = Vec::new();
        moov_body.extend_from_slice(&((mvhd.len() + 8) as u32).to_be_bytes());
        moov_body.extend_from_slice(b"mvhd");
        moov_body.extend_from_slice(&mvhd);
        mp4.extend_from_slice(&((moov_body.len() + 8) as u32).to_be_bytes());
        mp4.extend_from_slice(b"moov");
        mp4.extend_from_slice(&moov_body);
        assert_eq!(decoded_size_bound(&mp4), 60 * 96_000 * 8);
    }

    #[test]
    fn flac_bound_uses_frame_headers_not_patched_streaminfo_total() {
        fn crc8(bytes: &[u8]) -> u8 {
            let mut crc: u8 = 0;
            for &b in bytes {
                crc ^= b;
                for _ in 0..8 {
                    crc = if crc & 0x80 != 0 {
                        (crc << 1) ^ 0x07
                    } else {
                        crc << 1
                    };
                }
            }
            crc
        }
        fn frame(sequence: u8) -> Vec<u8> {
            // sync FF F8, blocksize enc 0xC (4096 samples), sr enc 9
            // (44100), channels enc 0, bps enc 4, coded sequence number.
            let mut f = vec![0xFF, 0xF8, 0xC9, 0x08, sequence];
            let crc = crc8(&f);
            f.push(crc);
            f.extend_from_slice(&[0xAA; 8]);
            f
        }
        fn flac_with(first_block_type: u8, total: u32, frames: usize) -> Vec<u8> {
            let mut flac = b"fLaC".to_vec();
            flac.extend_from_slice(&[0x80 | first_block_type, 0, 0, 34]);
            let mut streaminfo = vec![0u8; 34];
            streaminfo[14..18].copy_from_slice(&total.to_be_bytes());
            flac.extend_from_slice(&streaminfo);
            for i in 0..frames {
                flac.extend(frame(i as u8));
            }
            flac
        }
        // Patched-tiny total (10) in a verified STREAMINFO: the frame
        // headers (3 x 4096 samples) govern the bound, not the total.
        assert_eq!(decoded_size_bound(&flac_with(0, 10, 3)), 3 * 4096 * 8);
        // Honest unknown total (0): counted from the frame headers.
        assert_eq!(decoded_size_bound(&flac_with(0, 0, 3)), 3 * 4096 * 8);
        // First block is NOT STREAMINFO (type 1): the crafted "total"
        // bytes are ignored entirely; frames still govern.
        assert_eq!(decoded_size_bound(&flac_with(1, 10, 3)), 3 * 4096 * 8);
        // A larger verified total still dominates (declared > scanned).
        assert_eq!(
            decoded_size_bound(&flac_with(0, 1_000_000, 3)),
            1_000_000 * 8
        );
        // Header-only with unknown total and no frames: fail closed.
        assert_eq!(decoded_size_bound(&flac_with(0, 0, 0)), u64::MAX);
        assert_eq!(decoded_size_bound(&flac_with(1, 0, 0)), u64::MAX);
        // Header-only with a verified total: no frame region exists, so
        // the declaration is the bound (the stream decodes to nothing).
        assert_eq!(decoded_size_bound(&flac_with(0, 10, 0)), 10 * 8);
        // Frame-region bytes present but no parseable frame header: the
        // tiny declared total must NOT be trusted as the bound.
        let mut junk = flac_with(0, 10, 0);
        junk.extend_from_slice(b"junkjunkjunk");
        assert_eq!(decoded_size_bound(&junk), u64::MAX);
    }

    #[test]
    fn aiff_bound_uses_comm_field_offsets() {
        // COMM: channels i16 BE @0 = 2, frames u32 BE @2 = 1000,
        // bits i16 BE @6 = 16, rate @8 (ignored). Bound = 1000 frames * 8.
        let mut aiff = b"FORM".to_vec();
        aiff.extend_from_slice(&0u32.to_be_bytes());
        aiff.extend_from_slice(b"AIFF");
        aiff.extend_from_slice(b"COMM");
        aiff.extend_from_slice(&18u32.to_be_bytes());
        aiff.extend_from_slice(&2i16.to_be_bytes());
        aiff.extend_from_slice(&1000u32.to_be_bytes());
        aiff.extend_from_slice(&16i16.to_be_bytes());
        aiff.extend_from_slice(&[0u8; 10]);
        // SSND with 500 frames of stereo 16-bit data (under the COMM count).
        aiff.extend_from_slice(b"SSND");
        aiff.extend_from_slice(&2008u32.to_be_bytes());
        aiff.extend_from_slice(&[0u8; 8]);
        aiff.extend_from_slice(&[0u8; 2000]);
        assert_eq!(decoded_size_bound(&aiff), 1000 * 8);
    }

    #[test]
    fn ogg_bound_charges_compressed_ratio_over_forged_granules() {
        fn ogg_page(granule: i64, total_len: usize) -> Vec<u8> {
            let mut body = b"\x01vorbis".to_vec();
            body.extend_from_slice(&[0u8; 5]);
            body.extend_from_slice(&44_100u32.to_le_bytes()); // sample rate @12
            body.extend_from_slice(&[0u8; 14]);
            let mut page = Vec::new();
            page.extend_from_slice(b"OggS");
            page.push(0); // version
            page.push(0); // header type
            page.extend_from_slice(&granule.to_le_bytes());
            page.extend_from_slice(&[0u8; 12]); // serial, sequence, CRC
            page.push(1); // one segment
            page.push(body.len() as u8);
            page.extend_from_slice(&body);
            page.resize(total_len, 0);
            page
        }
        // Honest granule governs a small stream: (44100 + 44100) * 8.
        let small = ogg_page(44_100, 58);
        assert_eq!(decoded_size_bound(&small), 88_200 * 8);
        // Forged granule of 1 with 100_000 encoded bytes: the ratio
        // charge (100x) governs — granules cannot shrink the bound.
        let forged = ogg_page(1, 100_000);
        assert_eq!(decoded_size_bound(&forged), 100_000 * 100);
        // Encoded size whose ratio charge busts the decoded cap rejects.
        let huge = ogg_page(1, 3_000_000);
        assert!(decoded_size_bound(&huge) > MAX_DECODED_SOUND_BYTES);
    }

    #[test]
    fn junk_prefix_and_id3_are_recognised_like_the_probe() {
        // ID3v2 helper: header + synchsafe size + payload of `payload` bytes.
        fn id3_prefix(payload: usize) -> Vec<u8> {
            let mut b = b"ID3".to_vec();
            b.extend_from_slice(&[3, 0, 0]);
            b.push(((payload >> 21) & 0x7F) as u8);
            b.push(((payload >> 14) & 0x7F) as u8);
            b.push(((payload >> 7) & 0x7F) as u8);
            b.push((payload & 0x7F) as u8);
            b.extend(vec![0u8; payload]);
            b
        }
        // FLAC with a verified STREAMINFO total of 1_000_000.
        let mut flac = b"fLaC".to_vec();
        flac.extend_from_slice(&[0, 0, 0, 34]);
        let mut streaminfo = vec![0u8; 34];
        streaminfo[14..18].copy_from_slice(&1_000_000u32.to_be_bytes());
        flac.extend_from_slice(&streaminfo);
        let flac_bound = 1_000_000 * 8;
        // 512 KiB junk prefix: symphonia's probe finds fLaC within its
        // 1 MiB search window, so the FLAC bound (not encoded*8) applies,
        // with the junk charged as input bytes.
        let mut junky = vec![0u8; 512 * 1024];
        junky.extend_from_slice(&flac);
        assert_eq!(
            decoded_size_bound(&junky),
            flac_bound + 512 * 1024,
            "junk-prefixed FLAC bound from the signature offset"
        );
        // ID3-prefixed FLAC: tag stripped, recognition retries at offset.
        let id3 = id3_prefix(100);
        let mut tagged = id3.clone();
        tagged.extend_from_slice(&flac);
        assert_eq!(
            decoded_size_bound(&tagged),
            flac_bound + id3.len() as u64,
            "ID3-prefixed FLAC bound with tag charged"
        );
        // Junk-prefixed MP3 (sync after 300 KiB of zeros): probe-window
        // recognition counts the frames from the sync offset.
        let mut mp3_frame = vec![0u8; 384];
        mp3_frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x94, 0x00]);
        let mut junk_mp3 = vec![0u8; 300 * 1024];
        for _ in 0..10 {
            junk_mp3.extend_from_slice(&mp3_frame);
        }
        assert_eq!(decoded_size_bound(&junk_mp3), 10 * 1152 * 8 + 300 * 1024);
    }

    #[test]
    fn capped_decode_aborts_over_budget_and_decodes_within_it() {
        let bytes: std::sync::Arc<[u8]> = std::sync::Arc::from(wav_bytes(8000));
        // 8000 frames * 8 B = 64000 > budget: aborts during the packet loop
        // instead of retaining past the cap.
        assert!(decode_sound_capped(&bytes, 1000 * 8).is_err());
        let ok = decode_sound_capped(&bytes, MAX_DECODED_SOUND_BYTES).unwrap();
        assert_eq!(ok.sample_rate, 8000);
        assert_eq!(ok.frames.len(), 8000);
    }

    #[test]
    fn mp4_bound_survives_malformed_mvhd_box_sizes() {
        fn mp4_with_moov_children(children: &[u8]) -> Vec<u8> {
            let mut mp4 = Vec::new();
            mp4.extend_from_slice(&24u32.to_be_bytes());
            mp4.extend_from_slice(b"ftyp");
            mp4.extend_from_slice(&[0u8; 16]);
            mp4.extend_from_slice(&((children.len() + 8) as u32).to_be_bytes());
            mp4.extend_from_slice(b"moov");
            mp4.extend_from_slice(children);
            mp4
        }
        // Declared size smaller than the box header (4 < 8): the old
        // slice `bytes[pos+8..pos+4]` panicked. Now: skip + fail closed.
        let mut bad = Vec::new();
        bad.extend_from_slice(&4u32.to_be_bytes());
        bad.extend_from_slice(b"mvhd");
        bad.extend_from_slice(&[0u8; 20]);
        assert_eq!(decoded_size_bound(&mp4_with_moov_children(&bad)), u64::MAX);
        // Largesize smaller than the 16-byte extended header.
        let mut bad64 = Vec::new();
        bad64.extend_from_slice(&1u32.to_be_bytes());
        bad64.extend_from_slice(b"mvhd");
        bad64.extend_from_slice(&8u64.to_be_bytes());
        bad64.extend_from_slice(&[0u8; 20]);
        assert_eq!(
            decoded_size_bound(&mp4_with_moov_children(&bad64)),
            u64::MAX
        );
        // Huge largesize: clamped by saturating arithmetic (no overflow
        // panic in debug), and the valid mvhd body still yields its bound.
        let mut huge = Vec::new();
        huge.extend_from_slice(&1u32.to_be_bytes());
        huge.extend_from_slice(b"mvhd");
        huge.extend_from_slice(&u64::MAX.to_be_bytes());
        let mut mvhd = vec![0u8; 20];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&60_000u32.to_be_bytes());
        huge.extend_from_slice(&mvhd);
        assert_eq!(
            decoded_size_bound(&mp4_with_moov_children(&huge)),
            60 * 96_000 * 8
        );
    }

    #[test]
    fn decoded_ptr_fast_path_validates_arc_identity() {
        let mut player = mock_player();
        let a_bytes: std::sync::Arc<[u8]> = std::sync::Arc::from(wav_bytes(32));
        let a = player.decoded_sound("L", "a.wav", &a_bytes).unwrap();
        assert_eq!(std::mem::size_of_val(&*a.frames), 32 * 8);
        // Simulate an ABA collision: B's address now maps (via a planted
        // stale entry holding A's weak arc + A's key) to A's decode. The
        // ptr_eq validation must reject it and decode B itself.
        let b_bytes: std::sync::Arc<[u8]> = std::sync::Arc::from(wav_bytes(64));
        let a_key: DecodedKey = ("a.wav".to_string(), a_bytes.len() as u64, fnv1a64(&a_bytes));
        player.decoded_by_ptr.insert(
            b_bytes.as_ptr() as usize,
            (std::sync::Arc::downgrade(&a_bytes), a_key),
        );
        let b = player.decoded_sound("L", "b.wav", &b_bytes).unwrap();
        assert_eq!(
            std::mem::size_of_val(&*b.frames),
            64 * 8,
            "a recycled-address entry must never return the previous file's sound"
        );
        // The genuine fast path still hits for the mapped arc itself.
        let a2 = player.decoded_sound("L", "a.wav", &a_bytes).unwrap();
        assert_eq!(std::mem::size_of_val(&*a2.frames), 32 * 8);
    }

    #[test]
    fn plan_attempt_cap_counts_missing_paths_and_dedups_repeats() {
        let tmp = TempDir::new("attempts");
        let sounds = tmp.0.join("wall").join("sounds");
        fs::create_dir_all(&sounds).unwrap();
        fs::write(sounds.join("ok.wav"), wav_bytes(16)).unwrap();
        let vfs = WeVirtualFileSystem::mount(tmp.0.join("wall"), tmp.0.join("core"));
        let mut rng = StdRng::seed_from_u64(0);
        let scene_for = |paths: &[String]| {
            let list = paths
                .iter()
                .map(|p| format!("\"{p}\""))
                .collect::<Vec<_>>()
                .join(",");
            parse_scene_json(&format!(
                r#"{{ "general": {{}}, "objects": [
                    {{ "name": "L", "sound": [{list}] }}
                ] }}"#
            ))
            .unwrap()
        };
        // 16 distinct MISSING attempts exhaust the budget: the valid 17th
        // candidate is never inspected.
        let mut paths: Vec<String> = (0..16).map(|i| format!("sounds/m{i}.wav")).collect();
        paths.push("sounds/ok.wav".to_string());
        let scene = scene_for(&paths);
        assert!(
            plan_scene_sounds(&vfs, &scene.objects, &UserPropertyMap::new(), 1.0, &mut rng)
                .is_empty(),
            "attempt cap must stop before the 17th candidate"
        );
        // The same missing path repeated 100 times is ONE attempt: the
        // valid candidate after it is still reached.
        let mut paths = vec!["sounds/m0.wav".to_string(); 100];
        paths.push("sounds/ok.wav".to_string());
        let scene = scene_for(&paths);
        let plans = plan_scene_sounds(&vfs, &scene.objects, &UserPropertyMap::new(), 1.0, &mut rng);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].path, "sounds/ok.wav");
    }

    fn mock_player() -> SceneSoundPlayer<MockBackend> {
        let manager = AudioManager::<MockBackend>::new(AudioManagerSettings::default()).unwrap();
        SceneSoundPlayer::from_manager(manager)
    }

    fn id_plan(
        name: &str,
        id: i32,
        mode: SoundPlaybackMode,
        candidates: Vec<(String, Vec<u8>)>,
    ) -> SoundLayerPlan {
        let (path, bytes) = candidates.first().cloned().unwrap();
        let mut plan = SoundLayerPlan::new(
            name.into(),
            path,
            bytes,
            candidates,
            mode,
            1.0,
            1.0,
            1.0,
            0.0,
            0.0,
        );
        plan.object_id = Some(id);
        plan
    }

    #[test]
    fn live_match_prefers_object_id_over_occurrence() {
        let mut player = mock_player();
        let a = ("a.wav".to_string(), wav_bytes(32));
        let a2 = ("a2.wav".to_string(), wav_bytes(48));
        let b = ("b.wav".to_string(), wav_bytes(64));
        assert_eq!(
            player.play_plans(vec![
                id_plan("Dup", 1, SoundPlaybackMode::Loop, vec![a.clone()]),
                id_plan(
                    "Dup",
                    2,
                    SoundPlaybackMode::Loop,
                    vec![a2.clone(), b.clone()]
                ),
            ]),
            2
        );
        // Layer 2 has advanced to its second candidate.
        player.layers[1].index = 1;
        // Layer 1 departs; layer 2 shifts into slot 0. The occurrence
        // fallback would claim layer 1 (candidate a.wav not in the new
        // list -> retune to index 0); id-first matching keeps layer 2 on
        // its current candidate (index 1) without a restart.
        assert_eq!(
            player.play_plans(vec![id_plan(
                "Dup",
                2,
                SoundPlaybackMode::Loop,
                vec![a2, b]
            )]),
            1
        );
        assert_eq!(player.layers[0].plan.object_id, Some(2));
        assert_eq!(player.layers[0].index, 1);
        assert_eq!(
            player.layers[0].handle.state(),
            kira::sound::PlaybackState::Playing
        );
    }

    #[test]
    fn finished_single_record_clears_when_layer_replans_as_loop() {
        let mut player = mock_player();
        let cand = vec![("s.wav".to_string(), wav_bytes(64))];
        assert_eq!(
            player.play_plans(vec![id_plan(
                "L",
                7,
                SoundPlaybackMode::Single,
                cand.clone()
            )]),
            1
        );
        let finished = player.layers[0].plan.clone();
        player.record_finished_single(&finished);
        player.layers.remove(0);
        // Same identity replans as Loop: plays (suppression is Single-only)
        // and supersedes the finished record.
        assert_eq!(
            player.play_plans(vec![id_plan("L", 7, SoundPlaybackMode::Loop, cand.clone())]),
            1
        );
        // Back to Single while the Loop layer is live: NOT suppressed —
        // the stale record was cleared when the layer started as Loop.
        assert_eq!(
            player.play_plans(vec![id_plan("L", 7, SoundPlaybackMode::Single, cand)]),
            1
        );
        assert_eq!(player.layers[0].plan.mode, SoundPlaybackMode::Single);
        assert_eq!(
            player.layers[0].handle.state(),
            kira::sound::PlaybackState::Playing
        );
    }

    #[test]
    fn decoded_cache_shares_one_decode_and_enforces_aggregate_budget() {
        let mut player = mock_player();
        let shared: std::sync::Arc<[u8]> = std::sync::Arc::from(wav_bytes(64));
        let mk = |name: &str| {
            let mut p = SoundLayerPlan::new(
                name.into(),
                "s.wav".into(),
                shared.to_vec(),
                vec![("s.wav".into(), shared.to_vec())],
                SoundPlaybackMode::Loop,
                1.0,
                1.0,
                1.0,
                0.0,
                0.0,
            );
            // Share the very same encoded Arc across both plans.
            p.bytes = shared.clone();
            p.candidates = vec![("s.wav".into(), shared.clone())];
            p
        };
        assert_eq!(player.play_plans(vec![mk("One"), mk("Two")]), 2);
        assert_eq!(
            player.decoded_cache.len(),
            1,
            "one distinct encoded file decodes once and is shared"
        );
        // Aggregate budget exhausted: a fresh distinct sound is refused
        // even though it is far under the per-sound cap.
        player.decoded_cache_bytes = MAX_DECODED_PLAN_BYTES;
        let fresh = SoundLayerPlan::new(
            "Three".into(),
            "t.wav".into(),
            wav_bytes(32),
            vec![("t.wav".into(), wav_bytes(32))],
            SoundPlaybackMode::Loop,
            1.0,
            1.0,
            1.0,
            0.0,
            0.0,
        );
        assert_eq!(player.play_plans(vec![mk("One"), fresh]), 1);
    }
}
