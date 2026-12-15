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
use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use truongpaper_we_formats::scene_schema::{
    resolve_bound_bool, resolve_bound_value, resolve_json_binding, SceneObject, UserPropertyMap,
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

/// Largest accepted WAV `block_align` (fmt gate in
/// `wav_any_fmt_zero_rate`). The field is a `u16`, so symphonia's
/// packetizer can allocate up to 1152 × block_align (~75 MiB at the
/// u16 max) per packet; every format symphonia's riff reader supports
/// (PCM/float frames ≤ 32ch × 8 B, ADPCM blocks) sits far below this.
const MAX_WAV_BLOCK_ALIGN: u16 = 16_384;
/// Symphonia riff `MAX_FRAMES_PER_PACKET`: the packetizer reads at most
/// this many frames' worth of blocks into one packet buffer
/// (`1152 × block_align` bytes for non-block formats).
const RIFF_MAX_FRAMES_PER_PACKET: u64 = 1152;

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
fn le16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

/// Length of the ID3v2 tag at `pos` (10-byte header + synchsafe size),
/// or 0 when no complete tag header sits there. The footer-present
/// flag does NOT extend the consumed length: symphonia's metadata
/// reader ends the stream at the tag body end (its `has_footer` is
/// unused), so chained scans resume at the body end and the footer
/// bytes themselves are scanned as a potential next tag/format
/// start. Symphonia's probe treats ID3v2 as chained METADATA: scanning
/// byte-by-byte it finds the FIRST marker within its 1 MiB search
/// window — junk included — and when that is an ID3v2 metadata reader
/// it consumes the tag and RESTARTS the search (fresh 1 MiB window)
/// right after it, possibly chaining further tags (verified in
/// symphonia-core's `Probe::format` loop). Recognition must mirror that
/// instead of only stripping a tag at offset 0: a format sitting after
/// junk + a >1 MiB tag is still probe-visible, and falling through to
/// the `encoded * 8` fallback would admit it past the pre-decode gate.
fn id3v2_len_at(bytes: &[u8], pos: usize) -> usize {
    let Some(hdr) = bytes.get(pos..pos + 10) else {
        return 0;
    };
    if &hdr[0..3] != b"ID3" {
        return 0;
    }
    let size = ((hdr[6] as usize & 0x7F) << 21)
        + ((hdr[7] as usize & 0x7F) << 14)
        + ((hdr[8] as usize & 0x7F) << 7)
        + (hdr[9] as usize & 0x7F);
    let len = 10 + size;
    len.min(bytes.len() - pos)
}

/// Symphonia's probe search window (`PROBE_SEARCH_LIMIT` in
/// symphonia-core): each `Probe::next` scan covers at most this many
/// bytes from the position where the scan started (the stream start,
/// or the end of a just-consumed metadata tag).
const PROBE_SEARCH_LIMIT: usize = 1024 * 1024;

/// Container kinds the symphonia probe can locate by signature search.
/// Only formats whose readers are actually REGISTERED belong here: the
/// enabled symphonia features (`flac`, `mp3`, `ogg`, `vorbis`, `wav`,
/// `pcm` in this crate's Cargo.toml) register FLAC, MP3 (MPA), OGG and
/// WAV readers — there is NO AIFF reader (`aiff` feature off) and NO
/// ISO-MP4 reader (`isomp4` feature off) in the default probe
/// (`register_enabled_formats`, cfg-gated per feature). An AIFF/MP4
/// header therefore short-circuits NOTHING at decode time: the probe
/// scans straight through it and selects the first registered marker
/// it finds (an MP3/FLAC/OGG/WAV stream embedded in the container), so
/// recognition must do the same and bound the EMBEDDED stream by its
/// own format instead of the container's declared durations.
#[derive(Clone, Copy, PartialEq)]
enum ProbeKind {
    Flac,
    Ogg,
    Wav,
    Mp3,
}

/// Whether `pos` starts a bare 2-byte MPEG sync — symphonia's MPA probe
/// marker set (`0xFF` followed by `111vvlc` with version != reserved
/// (01) and layer != reserved (00): FF FA/FB, FF FC/FD, FF FE/FF,
/// FF F2..F7, FF E2..E7). The probe selects its reader at the first such
/// sync WITHOUT validating the rest of the frame header; the MPA
/// demuxer's resync then scans on to the first parseable frame. A
/// candidate gate that additionally required a fully valid header here
/// let a planted `fLaC`/`OggS`/`RIFF` marker sitting between an invalid
/// sync and the first valid frame win recognition (and its small bound)
/// while the probe actually decoded the MP3 stream behind it.
fn mp3_sync_candidate(bytes: &[u8], pos: usize) -> bool {
    bytes.get(pos) == Some(&0xFF)
        && bytes.get(pos + 1).is_some_and(|b| {
            (b & 0xE0) == 0xE0 && ((b >> 3) & 0x03) != 0x01 && ((b >> 1) & 0x03) != 0x00
        })
}

/// Earliest probe-visible container signature starting within symphonia's
/// 1 MiB probe search window (`PROBE_SEARCH_LIMIT` in symphonia-core:
/// the probe scans byte-by-byte for a registered marker and instantiates
/// that format reader at the marker, so a 256 KiB-1 MiB junk prefix before
/// `fLaC`/`OggS`/an MPEG sync still decodes). MP3 candidates are bare
/// 2-byte syncs (see [`mp3_sync_candidate`]), mirroring the probe's
/// markers exactly; the bound walk then gates on fully valid frame
/// headers. RIFF counts only with its WAVE subtype at +8.
/// `search_limit` bounds the window (callers pass the full probe limit,
/// or an ID3 tag's offset when deciding whether a format marker
/// precedes the tag).
fn probe_window_marker(slice: &[u8], search_limit: usize) -> Option<(usize, ProbeKind)> {
    let limit = slice.len().min(search_limit).min(PROBE_SEARCH_LIMIT);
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
    // No FORM/AIFF consideration: symphonia registers no AIFF reader
    // under the enabled features (see `ProbeKind`), so the probe would
    // scan past an AIFF header to the first registered marker instead.
    if let Some(o) = (0..limit).find(|&o| mp3_sync_candidate(slice, o)) {
        consider(Some((o, ProbeKind::Mp3)));
    }
    best
}

/// First ID3v2 signature starting within `search_limit` bytes of the
/// slice start whose 10-byte tag header is fully present.
fn find_id3v2_in_window(slice: &[u8], search_limit: usize) -> Option<usize> {
    let limit = search_limit.min(slice.len());
    if limit < 3 {
        return None;
    }
    // Match on the FULL slice (signature start must be < limit, but its
    // bytes may run past the window edge): truncating the slice to the
    // limit first missed a tag starting at limit-2/limit-1 (only 1-2
    // signature bytes inside the window), so symphonia's 2-byte-prefix
    // search stripped it and reset its window while our stripper did
    // not — a zero-rate header after such a tag bypassed the guard.
    let end = limit.saturating_add(2).min(slice.len());
    slice[..end]
        .windows(3)
        .position(|w| w == b"ID3")
        .filter(|&pos| pos < limit && pos + 10 <= slice.len())
}

/// Absolute position just past the WAV chunk at `pos` (8-byte header +
/// `chunk_len` declared bytes + every pad byte symphonia's RIFF reader
/// physically consumes), mirroring `ChunksReader` byte-for-byte:
///
/// - ordinary chunks: one alignment pad when the declared length is odd
///   (consumed by the outer reader's next `next()` align step);
/// - non-INFO `LIST`: the inner `ChunksReader::finish` pad (inner length
///   `chunk_len - 4`, odd exactly when `chunk_len` is odd) PLUS the outer
///   alignment pad — two pads after an odd LIST;
/// - `LIST`/`INFO`: the inner reader's walk is simulated: each inner
///   `next()` first consumes an align pad when its consumed count is
///   odd, then a header + `sub_len` data bytes (a sub-length exceeding
///   the remaining inner length errors in symphonia, so `None` — the
///   walk stops). After the inner loop ends, `finish()` skips any
///   remaining inner bytes and consumes its pad when the inner length
///   is odd, and the outer reader consumes its own alignment pad when
///   `chunk_len` is odd. When the inner chunks EXACTLY fill an odd
///   inner length, the final inner `next()` align pad is consumed too:
///   three pad bytes after the LIST payload, not two — the old
///   flat two-pad advance landed one byte early and missed the chunk
///   symphonia parses next.
///
/// Returns `None` on arithmetic overflow or a truncated inner header
/// (symphonia errors there; callers end their walks).
fn wav_next_chunk_pos(bytes: &[u8], pos: usize, chunk_len: usize, is_list: bool) -> Option<usize> {
    let payload_end = pos.checked_add(8)?.checked_add(chunk_len)?;
    if !is_list || chunk_len < 4 {
        let pads = if is_list {
            // Malformed short LIST: keep the walk's previous advance
            // (finish pad + outer pad, both `chunk_len & 1`).
            2 * (chunk_len & 1)
        } else {
            chunk_len & 1
        };
        return payload_end.checked_add(pads);
    }
    if bytes.get(pos + 8..pos + 12) != Some(b"INFO") {
        // `ListChunk::skip`: `finish()` over `chunk_len - 4` bytes
        // (skips the rest of the payload, then one pad when odd),
        // then the outer reader's alignment pad.
        let finish_pad = (chunk_len - 4) & 1;
        let outer_pad = chunk_len & 1;
        return payload_end
            .checked_add(finish_pad)
            .and_then(|p| p.checked_add(outer_pad));
    }
    // INFO list: simulate the inner ChunksReader's physical reads.
    let inner_len = (chunk_len - 4) as u64;
    let mut cur = pos.checked_add(12)?;
    let mut consumed: u64 = 0;
    loop {
        if consumed & 1 == 1 {
            // Inner `next()` alignment pad (read even when it lands
            // past the inner length — the count check below ends the
            // loop after consuming it).
            cur = cur.checked_add(1)?;
            consumed += 1;
        }
        if consumed + 8 > inner_len {
            break;
        }
        let sub_len = u64::from(le32_at(bytes, cur.checked_add(4)?)?);
        consumed += 8;
        if sub_len > inner_len - consumed {
            // symphonia: "chunk length exceeds parent (list) chunk
            // length" — construction fails, no outer chunk follows.
            return None;
        }
        consumed += sub_len;
        cur = cur.checked_add(8)?.checked_add(sub_len as usize)?;
    }
    if consumed < inner_len {
        cur = cur.checked_add((inner_len - consumed) as usize)?;
    }
    if inner_len & 1 == 1 {
        cur = cur.checked_add(1)?; // inner `finish()` pad
    }
    if chunk_len & 1 == 1 {
        cur = cur.checked_add(1)?; // outer reader alignment pad
    }
    Some(cur)
}

/// Whether ANY `fmt ` chunk before the `data` chunk declares a zero
/// sample rate. Symphonia's WAV reader applies EVERY fmt chunk before
/// data (later ones overwrite its params), and a zero anywhere in that
/// run feeds its TimeBase construction a zero denominator — checking
/// only the first fmt (the old behaviour) missed a second rate-0 fmt.
///
/// Two further fail-closed fmt shapes (both return `true` here, i.e.
/// "refuse before probing", exactly like a zero rate):
/// - ADPCM (tag 0x0002/0x0011) and WAVE_FORMAT_EXTENSIBLE (0xFFFE)
///   chunks whose DECLARED length differs from what symphonia actually
///   consumes (ADPCM: 18 + cbSize; extensible: 40). Symphonia's chunk
///   loop never skips the unread remainder of a fmt chunk, so a
///   declared-longer remainder is parsed as the next chunk header —
///   walking by declared length (the old behaviour) skipped a second
///   fmt symphonia would apply. Any mismatch is a desync: refuse.
/// - Extensible fmt with bits-per-coded-sample == 0: symphonia's
///   extensible PCM-subtype match hits `unreachable!()` on 0 during
///   probe construction, before any graceful error path.
/// - ANY fmt tag whose symphonia consumption differs from the declared
///   length (audited against symphonia-format-riff's per-tag readers):
///   PCM/IEEE consume exactly 16, 18 or 40 bytes; ADPCM consumes
///   18 + cbSize; extensible consumes 40; A-law/µ-law require a
///   declared 18 but then skip `extra_size` MORE bytes (so extra > 0
///   consumes past the chunk — a rate-0 fmt hiding at that offset would
///   be parsed by symphonia and missed by a declared-length walk);
///   unsupported tags (MP3 etc.) consume only the 16-byte core before
///   erroring. Mismatch fails closed here.
fn wav_any_fmt_zero_rate(bytes: &[u8]) -> bool {
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let chunk_len = le32(&bytes[pos + 4..pos + 8]) as usize;
        let id = &bytes[pos..pos + 4];
        if id == b"data" {
            break;
        }
        if id == b"fmt " {
            // Symphonia rejects fmt chunks shorter than the 16-byte core.
            if chunk_len < 16 {
                return true;
            }
            if let Some(rate) = bytes.get(pos + 12..pos + 16) {
                if le32(rate) == 0 {
                    return true;
                }
            }
            // Block-align sanity gate (fmt-data offset 12): symphonia's
            // packetizer allocates up to 1152 × block_align per packet
            // (see `wav_decoded_bound`, which charges that packet buffer
            // in the decoded bound); an align past the sane bound is
            // refused pre-probe outright instead of relying on the
            // charge alone. (The u16 field caps at 65535, so a 64 KiB
            // gate would never fire; 16 KiB is far above every format
            // symphonia's riff reader supports.)
            if let Some(align) = bytes.get(pos + 8 + 12..pos + 8 + 14) {
                if le16(align) > MAX_WAV_BLOCK_ALIGN {
                    return true;
                }
            }
            // Format tag at fmt-data offset 0 (chunk data starts pos+8).
            if let Some(tag_bytes) = bytes.get(pos + 8..pos + 10) {
                match le16(tag_bytes) {
                    // PCM / IEEE float: symphonia consumes the declared
                    // length only for 16 (core), 18 (core + cbSize) or
                    // 40 (core + 24 extension bytes); anything else is
                    // malformed in its reader — fail closed.
                    0x0001 | 0x0003 => {
                        if !matches!(chunk_len, 16 | 18 | 40) {
                            return true;
                        }
                    }
                    // MS/IMA ADPCM: symphonia consumes the 16-byte
                    // WAVEFORMATEX core + cbSize field (2) + cbSize
                    // extra bytes. Declared != consumed desyncs its
                    // chunk walk.
                    0x0002 | 0x0011 => {
                        let extra = bytes
                            .get(pos + 8 + 16..pos + 8 + 18)
                            .map(le16)
                            .map(usize::from);
                        match extra {
                            Some(extra) if chunk_len == 18 + extra => {}
                            _ => return true,
                        }
                        // Block-align floor per channel (MS ADPCM blocks
                        // hold a 7-byte-per-channel header, IMA a 4-byte
                        // one): symphonia's ADPCM decoders index block
                        // headers by channel from `block_align`, so an
                        // undersized block for the declared channel
                        // count is malformed — fail closed pre-probe.
                        let channels = bytes.get(pos + 8 + 2..pos + 8 + 4).map(le16);
                        let block_align = bytes.get(pos + 8 + 12..pos + 8 + 14).map(le16);
                        let bits_per_sample = bytes.get(pos + 8 + 14..pos + 8 + 16).map(le16);
                        let min_block_align = match (le16(tag_bytes), channels) {
                            (0x0002, Some(ch)) => Some(u32::from(ch) * 7),
                            (0x0011, Some(ch)) => Some(u32::from(ch) * 4),
                            _ => None,
                        };
                        match (min_block_align, block_align) {
                            (Some(min), Some(align)) if u32::from(align) >= min => {}
                            _ => return true,
                        }
                        // Symphonia computes frames-per-block in u16
                        // arithmetic: `((block_align - k*ch) * 8) /
                        // (bits * ch) + {2,1}`. Every intermediate must
                        // fit u16 (and the divisor must be non-zero):
                        // a wrapping product/divisor or a zero divisor
                        // panics or yields a bogus block size — fail
                        // closed pre-probe. (The subtraction itself is
                        // already floored by the `>= min` check above.)
                        let u16_fit = match (channels, block_align, bits_per_sample) {
                            (Some(ch), Some(align), Some(bits)) if ch > 0 && bits > 0 => {
                                let header = match le16(tag_bytes) {
                                    0x0002 => 7 * u32::from(ch),
                                    _ => 4 * u32::from(ch),
                                };
                                let data_bytes = u32::from(align) - header;
                                let scaled = data_bytes * 8;
                                let divisor = u32::from(bits) * u32::from(ch);
                                let quotient = scaled / divisor;
                                let bump = if le16(tag_bytes) == 0x0002 { 2 } else { 1 };
                                scaled <= u32::from(u16::MAX)
                                    && divisor <= u32::from(u16::MAX)
                                    && quotient + bump <= u32::from(u16::MAX)
                            }
                            _ => false,
                        };
                        if !u16_fit {
                            return true;
                        }
                    }
                    // WAVE_FORMAT_EXTENSIBLE: symphonia consumes
                    // exactly 40 bytes (core + cbSize/valid-bits/
                    // channel-mask/GUID = 24); bits-per-coded-sample
                    // (fmt-data offset 14) of 0 reaches its
                    // `unreachable!()` on the PCM subtype path.
                    0xFFFE => {
                        if let Some(bits) = bytes.get(pos + 8 + 14..pos + 8 + 16) {
                            if le16(bits) == 0 {
                                return true;
                            }
                        }
                        if chunk_len != 40 {
                            return true;
                        }
                        // Channel count vs channel-mask popcount:
                        // symphonia's `fix_channel_mask` ADJUSTS most
                        // mismatches instead of rejecting them (mask 0
                        // gains low channel bits; excess ones are
                        // stripped from the top), so only the shapes
                        // whose adjustment shifts overflow are refused
                        // pre-probe. Deriving from its code: with
                        // `channel_diff = n_channels - popcount > 0` it
                        // computes `((1 << channel_diff) - 1) << shift`
                        // where `shift = 32 - (!mask).leading_ones()` —
                        // the first shift panics (debug) when
                        // `channel_diff >= 32`, and the second when
                        // `shift >= 32`, i.e. when `!mask` has no leading
                        // ones, i.e. the mask's top bit is set. Every
                        // other mismatch is shift-safe: `popcount >=
                        // n_channels` only clears top bits one by one
                        // (shifts <= 31) — the all-ones mask included:
                        // its complement is 0, so `31 - leading_ones`
                        // is 31 and the stripping loop ends at the low
                        // `n_channels` bits (symphonia's own test pins
                        // `fix_channel_mask(0xFFFF_FFFF, 8) == 0xFF`) —
                        // mask 0 with a small channel count shifts by
                        // 0, and a too-few mask without the top bit
                        // shifts by (highest set bit + 1).
                        let channels = bytes.get(pos + 8 + 2..pos + 8 + 4).map(le16);
                        let mask = bytes.get(pos + 8 + 20..pos + 8 + 24).map(le32);
                        if let (Some(ch), Some(mask)) = (channels, mask) {
                            let channel_diff = i32::from(ch) - mask.count_ones() as i32;
                            if channel_diff > 0 && (channel_diff >= 32 || mask & 0x8000_0000 != 0) {
                                return true;
                            }
                            // The all-ones mask with fewer channels is
                            // shift-safe in the too-many branch (see the
                            // derivation above): symphonia strips it to
                            // the low `n_channels` bits, so it is accepted
                            // here like every other too-many mismatch.
                        }
                    }
                    // A-law / µ-law: symphonia requires declared length
                    // exactly 18, reads the extra_size field, then skips
                    // `extra_size` further bytes — consuming PAST the
                    // declared chunk whenever extra_size > 0.
                    0x0006 | 0x0007 => {
                        if chunk_len != 18 {
                            return true;
                        }
                        let extra = bytes.get(pos + 8 + 16..pos + 8 + 18).map(le16);
                        match extra {
                            Some(0) => {}
                            _ => return true,
                        }
                    }
                    // Any other tag (MP3 0x0055 and friends): symphonia
                    // consumes only the 16-byte core, then errors
                    // unsupported. Declared != 16 is a desync shape —
                    // fail closed rather than walk past a hidden fmt.
                    _ => {
                        if chunk_len != 16 {
                            return true;
                        }
                    }
                }
            }
        }
        // Advance exactly as symphonia's ChunksReader consumes bytes
        // (see `wav_next_chunk_pos`: LIST inner-walk pads included).
        match wav_next_chunk_pos(bytes, pos, chunk_len, id == b"LIST") {
            Some(next) => pos = next,
            None => return false,
        }
    }
    false
}

/// Offset of the first non-ID3 byte the way the probe chains metadata
/// readers: find the first tag signature within the window; if a format
/// marker starts BEFORE it, the format wins (probe order) and stripping
/// stops; otherwise consume the tag and restart the window after it
/// (chained tags included). Returns `bytes.len()` when tags/junk consume
/// the whole buffer.
fn id3_stripped_start(bytes: &[u8]) -> usize {
    let mut start = 0usize;
    loop {
        if start >= bytes.len() {
            return start;
        }
        let slice = &bytes[start..];
        let Some(id3_pos) = find_id3v2_in_window(slice, PROBE_SEARCH_LIMIT) else {
            return start;
        };
        if probe_window_marker(slice, id3_pos).is_some() {
            return start;
        }
        let tag_len = id3v2_len_at(slice, id3_pos);
        if tag_len == 0 {
            return start;
        }
        start += id3_pos + tag_len;
    }
}

/// Whether the stream the probe would select declares a zero sample
/// rate (any pre-data WAV fmt rate 0, any FLAC/OggFLAC STREAMINFO rate
/// 0 anywhere in the metadata blocks, or an Ogg Vorbis identification
/// rate 0). Checked BEFORE probing in [`decode_sound_capped`]:
/// symphonia itself panics constructing a zero-denominator `TimeBase`
/// from a rate-0 header, so a post-probe check would never run.
fn declared_zero_sample_rate(bytes: &[u8]) -> bool {
    let start = id3_stripped_start(bytes);
    if start >= bytes.len() {
        return false;
    }
    let slice = &bytes[start..];
    let wav_zero = |sub: &[u8]| {
        sub.starts_with(b"RIFF") && sub.get(8..12) == Some(b"WAVE") && wav_any_fmt_zero_rate(sub)
    };
    // ANY STREAMINFO block anywhere in the metadata declares the rate
    // symphonia builds its TimeBase from — a rate-0 STREAMINFO after a
    // first non-STREAMINFO block, or explicit-rate frames, does not
    // save it (see `flac_streaminfo_rates`).
    let flac_zero = |sub: &[u8]| flac_any_streaminfo_zero_rate(sub);
    if wav_zero(slice) || flac_zero(slice) {
        return true;
    }
    if slice.starts_with(b"OggS") && ogg_declared_zero_rate(slice) {
        return true;
    }
    match probe_window_marker(slice, PROBE_SEARCH_LIMIT) {
        Some((offset, ProbeKind::Wav)) => wav_zero(&slice[offset..]),
        Some((offset, ProbeKind::Flac)) => flac_zero(&slice[offset..]),
        Some((offset, ProbeKind::Ogg)) => ogg_declared_zero_rate(&slice[offset..]),
        _ => false,
    }
}

/// Upper bound on the decoded frames size (in bytes) for an encoded sound,
/// estimated BEFORE any decode from the container header/bytes, so a
/// <=32 MiB low-bitrate file cannot expand to multi-GB frames inside a
/// decode before the per-sound cap is consulted. WAV/MP3/FLAC bounds are
/// exact frame counts; OGG resolves duration from the container.
/// Recognition mirrors symphonia's probe: ID3v2 metadata tags are
/// stripped wherever they are the earliest probe-visible marker within
/// the window (junk prefix included), each strip resetting the 1 MiB
/// search window from the post-tag offset; then the container signature
/// must sit at offset 0 or within the probe's search window (junk-prefix
/// bytes are charged as input bytes on top of the bound computed from
/// the signature offset). Only formats with registered symphonia
/// readers are recognized (FLAC/MP3/OGG/WAV — no AIFF, no ISO-MP4; see
/// [`ProbeKind`]): a crafted AIFF/MP4 header with a tiny declared bound
/// and a probe-visible stream embedded inside it is bounded by THAT
/// stream via the window search, exactly as the probe would decode it.
/// Unrecognized containers fall back to `encoded * 8` (the expansion
/// ceiling of uncompressed PCM at 1 byte/sample — recognized compressed
/// containers above never reach the fallback, and no probe-visible
/// signature in the window means the decoder's probe fails before
/// expanding anything).
fn decoded_size_bound(bytes: &[u8]) -> u64 {
    let fallback = (bytes.len() as u64).saturating_mul(DECODED_FRAME_BYTES);
    let start = id3_stripped_start(bytes);
    if start >= bytes.len() {
        return fallback;
    }
    let slice = &bytes[start..];
    let prefix = start as u64;
    if slice.starts_with(b"RIFF") && slice.get(8..12) == Some(b"WAVE") {
        // Zero declared sample rate: the decode must never be attempted
        // (kira would advance at rate 0 forever) — fail the pre-bound.
        if wav_any_fmt_zero_rate(slice) {
            return u64::MAX;
        }
        if let Some(bound) = wav_decoded_bound(slice) {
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
        if ogg_declared_zero_rate(slice) {
            return u64::MAX;
        }
        return ogg_decoded_bound(slice)
            .map(|b| b.saturating_add(prefix))
            .unwrap_or(u64::MAX);
    }
    // Probe-window search: earliest signature within 1 MiB (mirrors the
    // symphonia probe, which would find and decode from that offset).
    // This is also where AIFF/MP4 containers land: with no registered
    // reader for the container itself, the probe (and therefore this
    // bound) selects the first embedded registered-format stream.
    if let Some((offset, kind)) = probe_window_marker(slice, PROBE_SEARCH_LIMIT) {
        let sub = &slice[offset..];
        let charge = prefix.saturating_add(offset as u64);
        return match kind {
            ProbeKind::Flac => flac_decoded_bound(sub)
                .map(|b| b.saturating_add(charge))
                .unwrap_or(u64::MAX),
            ProbeKind::Ogg => {
                if ogg_declared_zero_rate(sub) {
                    u64::MAX
                } else {
                    ogg_decoded_bound(sub)
                        .map(|b| b.saturating_add(charge))
                        .unwrap_or(u64::MAX)
                }
            }
            // Sync-only probe recognition (see `mp3_sync_candidate`):
            // bound by the frame walk from the sync, which resyncs to
            // the first gate-valid frame within the 1 MiB window and
            // counts every frame after it. No gate-valid frame in the
            // window means the demuxer's resync finds nothing to decode
            // there — the encoded*8 fallback bounds that case instead
            // of failing closed, and any sync present still wins over a
            // planted header that would otherwise be recognised first.
            ProbeKind::Mp3 => mp3_decoded_bound(sub)
                .map(|b| b.saturating_add(charge))
                .unwrap_or_else(|| {
                    // No gate-valid header anywhere to EOF: the
                    // demuxer's resync still walks the whole tail
                    // byte-by-byte trying candidates (its scan is
                    // not confined to the probe window), so charge
                    // that resync CPU proportionally to the tail
                    // actually scanned (one frame-byte charge per
                    // offset, mirroring the per-candidate charging
                    // in `mp3_decoded_bound`) on top of the
                    // encoded*8 fallback.
                    let window = sub.len() as u64;
                    fallback.saturating_add(window.saturating_mul(DECODED_FRAME_BYTES))
                }),
            ProbeKind::Wav => {
                if wav_any_fmt_zero_rate(sub) {
                    u64::MAX
                } else {
                    wav_decoded_bound(sub)
                        .map(|b| b.saturating_add(charge))
                        .unwrap_or_else(|| {
                            // Planted RIFF marker + junk over a real MP3
                            // stream: the WAV bound fails, and the
                            // encoded*8 fallback would UNDERCHARGE the
                            // MP3 expansion (up to ~70x). Bound by the
                            // MP3 frame walk (1 MiB sync scan) instead,
                            // taking the larger of the two charges.
                            match mp3_decoded_bound(slice) {
                                Some(b) => fallback.max(b.saturating_add(prefix)),
                                None => fallback,
                            }
                        })
                }
            }
        };
    }
    if let Some(bound) = mp3_decoded_bound(slice) {
        return bound.saturating_add(prefix);
    }
    fallback
}

fn wav_decoded_bound(bytes: &[u8]) -> Option<u64> {
    let mut block_align: u64 = 0;
    // Spec-derived frame size (channels * bits-per-sample/8 from the
    // fmt chunk): symphonia's packetizer groups bytes by `block_align`,
    // but its PCM decoder emits one frame per `channels * coded-width`
    // bytes of packet payload, so the EMITTED frame count is governed
    // by the spec frame size — a lying `block_align` (larger than the
    // spec frame) undercounted the decoded bound by that ratio.
    let mut spec_frame_size: u64 = 0;
    let mut audio_format: u16 = 0;
    let mut channels: u64 = 0;
    let mut bits_per_sample: u64 = 0;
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
                if data.len() >= 16 && chunk_len >= 16 {
                    audio_format = le16(&data[0..2]);
                    channels = u64::from(le16(&data[2..4]));
                    bits_per_sample = u64::from(le16(&data[14..16]));
                    // A-law/µ-law (tags 6/7): symphonia ignores the
                    // declared bits-per-sample and always codes one
                    // byte per sample, so the spec frame is exactly
                    // 1 byte/channel regardless of the bits field
                    // (even a lying 16-bit declaration, which would
                    // otherwise halve the frame count / bound).
                    // WAVE_FORMAT_EXTENSIBLE (0xFFFE) with an A-law/µ-law
                    // SubFormat GUID (the GUID's first field, at fmt-data
                    // offset 24, is the KSDATAFORMAT subtype Data1:
                    // symphonia's riff reader matches A-law = 6 and
                    // µ-law = 4 — NOT the bare WAVE_FORMAT tags 6/7,
                    // whose µ-law value 7 matches no GUID subtype there)
                    // decodes the same way in symphonia — 1 byte/channel
                    // — so the subtype must be consulted here too, not
                    // just the outer tag. (The remaining GUID tail bytes
                    // are not re-validated: honouring a claimed 4/6
                    // subtype only ever RAISES the frame count, the safe
                    // direction for a bound.)
                    let extensible_alaw_mulaw = audio_format == 0xFFFE
                        && chunk_len >= 40
                        && matches!(data.get(24..28).map(le32), Some(6 | 4));
                    let alaw_mulaw =
                        matches!(audio_format, 0x0006 | 0x0007) || extensible_alaw_mulaw;
                    if channels > 0 && (bits_per_sample > 0 || alaw_mulaw) {
                        // Coded sample width in whole bytes (a multiple
                        // of 8 for every PCM/float format symphonia
                        // accepts; ceil keeps sub-byte ADPCM honest
                        // below via its block formula instead).
                        let coded_bytes = if alaw_mulaw {
                            1
                        } else {
                            bits_per_sample.div_ceil(8)
                        };
                        spec_frame_size = channels.saturating_mul(coded_bytes);
                    }
                }
            }
            b"data" => {
                if block_align == 0 && spec_frame_size == 0 {
                    return None;
                }
                let avail = (chunk_len.min(data.len())) as u64;
                // ADPCM (MS tag 2 / IMA tag 17): packets are whole
                // `block_align` blocks, each emitting symphonia's
                // frames-per-block frames (block header bytes are not
                // samples). PCM/float/etc.: emitted frames are the
                // data bytes divided by the spec frame size.
                let frames = if matches!(audio_format, 0x0002 | 0x0011)
                    && block_align > 0
                    && channels > 0
                    && bits_per_sample > 0
                {
                    let header = if audio_format == 0x0011 {
                        4 * channels
                    } else {
                        7 * channels
                    };
                    let per_block = if audio_format == 0x0011 {
                        (block_align.saturating_sub(header)) * 8 / (bits_per_sample * channels) + 1
                    } else {
                        (block_align.saturating_sub(header)) * 8 / (bits_per_sample * channels) + 2
                    };
                    (avail / block_align).saturating_mul(per_block)
                } else if spec_frame_size > 0 {
                    avail / spec_frame_size
                } else {
                    avail / block_align
                };
                // Charge symphonia's packet buffer alongside the decoded
                // frames: its riff packetizer reads up to
                // `RIFF_MAX_FRAMES_PER_PACKET` blocks per packet
                // (`1152 × block_align` bytes, uncharged until now — at
                // the u16 max that is ~75 MiB of transient allocation
                // beside the decoded output). The charge is based on the
                // DECLARED chunk length, not the bytes actually present:
                // symphonia's packetizer allocates `blocks × block_align`
                // from the declared `data` length even when the file is
                // truncated past EOF, so capping at `avail` undercharged
                // exactly the crafted case. Capped by the declared length
                // (and the per-packet max above) so a sane declaration
                // never overcharges.
                let packet_charge = if block_align > 0 {
                    RIFF_MAX_FRAMES_PER_PACKET
                        .saturating_mul(block_align)
                        .min(chunk_len as u64)
                } else {
                    0
                };
                return Some(
                    frames
                        .saturating_mul(DECODED_FRAME_BYTES)
                        .saturating_add(packet_charge),
                );
            }
            _ => {}
        }
        // Advance exactly as symphonia consumes bytes (LIST inner-walk
        // pads included; see `wav_next_chunk_pos`) so the data chunk
        // is found where symphonia looks for it.
        match wav_next_chunk_pos(bytes, pos, chunk_len, &bytes[pos..pos + 4] == b"LIST") {
            Some(next) => pos = next,
            None => return None,
        }
    }
    None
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

/// Parsed FLAC frame header fields the subframe walker needs.
struct FlacFrameHeaderInfo {
    samples: u64,
    channels_enc: u32,
    bits_enc: u32,
    /// Header length in bytes, sync through the CRC-8 byte.
    header_len: usize,
    /// Resolved channel count (side assignments count as 2).
    channels: u32,
    /// Resolved bits per sample (`None` = STREAMINFO decides).
    bits_per_sample: Option<u64>,
    /// Resolved sample rate (`None` = STREAMINFO decides).
    sample_rate: Option<u64>,
    /// Coded sequence number (frame number, or sample number for
    /// variable-blocksize streams).
    sequence: u64,
    /// Variable-blocksize strategy (sequence is a sample number).
    variable_blocksize: bool,
}

/// Samples in the FLAC frame whose header starts at `pos`, mirroring
/// symphonia's `read_frame_header` field-by-field (sync, reserved bit,
/// block-size/sample-rate/channel/bits encodings, coded sequence
/// number bounds, coded block-size/sample-rate side bytes, CRC-8).
/// Returns `None` for anything that is not a plausible frame header.
fn flac_frame_header_samples(bytes: &[u8], pos: usize) -> Option<u64> {
    flac_frame_header_info(bytes, pos).map(|info| info.samples)
}

/// Full version of [`flac_frame_header_samples`]: same validation,
/// additionally returning the channel-assignment and bits-per-sample
/// encodings plus the header length (streaminfo fallback bits are
/// resolved by the caller).
fn flac_frame_header_info(bytes: &[u8], pos: usize) -> Option<FlacFrameHeaderInfo> {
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
    Some(FlacFrameHeaderInfo {
        samples: block_samples,
        channels_enc: u32::from(channels_enc),
        bits_enc: u32::from(bits_enc),
        header_len: cursor + 1 - pos,
        channels: match channels_enc {
            0x0..=0x7 => u32::from(channels_enc) + 1,
            // LeftSide / RightSide / MidSide all code two channels;
            // encodings above 0xA were rejected before this point.
            _ => 2,
        },
        bits_per_sample: match bits_enc {
            0x1 => Some(8),
            0x2 => Some(12),
            0x4 => Some(16),
            0x5 => Some(20),
            0x6 => Some(24),
            _ => None,
        },
        sample_rate: (sample_rate_enc != 0).then_some(sample_rate),
        sequence,
        variable_blocksize,
    })
}

/// MSB-first bit reader over one FLAC packet (the frame format is
/// MSB-first, unlike Vorbis). Mirrors symphonia's `ReadBitsLtr`
/// consumption for the widths the subframe walker uses; reads past
/// the packet return `None`.
struct MsbBitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl MsbBitReader<'_> {
    fn read_bits(&mut self, n: u32) -> Option<u32> {
        let n = n as usize;
        if n > 32 || self.bit_pos.checked_add(n)? > self.data.len().saturating_mul(8) {
            return None;
        }
        let mut value = 0u32;
        for i in 0..n {
            let at = self.bit_pos + i;
            let bit = (self.data[at / 8] >> (7 - (at % 8))) & 1;
            value = (value << 1) | u32::from(bit);
        }
        self.bit_pos += n;
        Some(value)
    }

    fn read_unary_zeros(&mut self) -> Option<u32> {
        let mut count = 0u32;
        loop {
            match self.read_bits(1)? {
                1 => return Some(count),
                _ => count = count.checked_add(1)?,
            }
        }
    }

    fn skip_bits(&mut self, n: u64) -> Option<()> {
        let n = usize::try_from(n).ok()?;
        let end = self.bit_pos.checked_add(n)?;
        if end > self.data.len().saturating_mul(8) {
            return None;
        }
        self.bit_pos = end;
        Some(())
    }

    fn byte_align(&mut self) {
        self.bit_pos = self.bit_pos.saturating_add(7) / 8 * 8;
    }
}

/// Outcome of walking one FLAC subframe: `Invalid` marks every shape
/// symphonia rejects gracefully before reaching a panic site
/// (reserved types, truncated reads, unsupported LPC shifts, ...),
/// which stops the walk; `Dangerous` marks shapes that panic inside
/// symphonia's decoder (predictor order above the block size,
/// wasted-bits underflow of the sample width).
enum FlacSubframeWalk {
    Invalid,
    Dangerous,
}

/// Skips one Rice/Rice2 residual partition set exactly as symphonia's
/// `decode_residual` consumes it (without computing samples).
/// `None` = a graceful-error shape (or EOF): stop the walk.
fn flac_skip_residual(
    br: &mut MsbBitReader<'_>,
    prelude_samples: u32,
    block_samples: u64,
) -> Option<()> {
    let method = br.read_bits(2)?;
    let param_width: u32 = match method {
        0x0 => 4,
        0x1 => 5,
        _ => return None,
    };
    let order = br.read_bits(4)? as usize;
    let n_partitions = 1usize << order;
    let block = block_samples as usize;
    let n_partition_samples = block >> order;
    // Mirrors symphonia's two graceful guards before it slices
    // `buf[prelude..n_partition_samples]`.
    if (prelude_samples as usize) > n_partition_samples {
        return None;
    }
    if n_partitions * n_partition_samples != block {
        return None;
    }
    for partition in 0..n_partitions {
        let count = if partition == 0 {
            n_partition_samples - prelude_samples as usize
        } else {
            n_partition_samples
        };
        let param = br.read_bits(param_width)?;
        if param < (1u32 << param_width) - 1 {
            for _ in 0..count {
                br.read_unary_zeros()?;
                br.skip_bits(u64::from(param))?;
            }
        } else {
            let residual_bits = br.read_bits(5)?;
            br.skip_bits((count as u64).saturating_mul(u64::from(residual_bits)))?;
        }
    }
    Some(())
}

/// Mirrors symphonia's `read_subframe` bit consumption for one
/// subframe, checking the two panic sites it lacks guards for:
/// fixed/LPC warmup slices `buf[..order]` / `buf[0..order]` (panics
/// when the predictor order exceeds the frame's block size) and
/// `frame_bps - dropped_bps` (underflows when the wasted-bits count
/// exceeds this subframe's sample width).
fn flac_walk_one_subframe(
    br: &mut MsbBitReader<'_>,
    subframe_bps: u32,
    block_samples: u64,
) -> Result<(), FlacSubframeWalk> {
    let invalid = || FlacSubframeWalk::Invalid;
    // Subframe padding bit must be 0 (graceful error otherwise).
    if br.read_bits(1).ok_or_else(invalid)? != 0 {
        return Err(FlacSubframeWalk::Invalid);
    }
    let type_enc = br.read_bits(6).ok_or_else(invalid)?;
    let dropped: u64 = if br.read_bits(1).ok_or_else(invalid)? == 1 {
        u64::from(br.read_unary_zeros().ok_or_else(invalid)?) + 1
    } else {
        0
    };
    if dropped > u64::from(subframe_bps) {
        return Err(FlacSubframeWalk::Dangerous);
    }
    let bps = subframe_bps - dropped as u32;
    let samples = block_samples;
    match type_enc {
        0x00 => {
            // Constant: one sample.
            br.skip_bits(u64::from(bps)).ok_or_else(invalid)?;
        }
        0x01 => {
            // Verbatim: every sample at full width.
            br.skip_bits(samples.saturating_mul(u64::from(bps)))
                .ok_or_else(invalid)?;
        }
        0x08..=0x0f => {
            let order = u64::from(type_enc & 0x07);
            if order > block_samples {
                return Err(FlacSubframeWalk::Dangerous);
            }
            if order > 4 {
                return Err(FlacSubframeWalk::Invalid);
            }
            br.skip_bits(order.saturating_mul(u64::from(bps)))
                .ok_or_else(invalid)?;
            flac_skip_residual(br, order as u32, block_samples).ok_or_else(invalid)?;
        }
        0x20..=0x3f => {
            let order = u64::from((type_enc & 0x1f) + 1);
            if order > block_samples {
                return Err(FlacSubframeWalk::Dangerous);
            }
            br.skip_bits(order.saturating_mul(u64::from(bps)))
                .ok_or_else(invalid)?;
            let qlp_precision = br.read_bits(4).ok_or_else(invalid)? + 1;
            if qlp_precision > 15 {
                return Err(FlacSubframeWalk::Invalid);
            }
            let shift_bits = br.read_bits(5).ok_or_else(invalid)?;
            let shift = if shift_bits & 0x10 != 0 {
                shift_bits as i32 - 32
            } else {
                shift_bits as i32
            };
            if shift < 0 {
                return Err(FlacSubframeWalk::Invalid);
            }
            br.skip_bits(order.saturating_mul(u64::from(qlp_precision)))
                .ok_or_else(invalid)?;
            flac_skip_residual(br, order as u32, block_samples).ok_or_else(invalid)?;
        }
        _ => return Err(FlacSubframeWalk::Invalid),
    }
    Ok(())
}

/// `(channels, block_len_max)` bounds from a FLAC STREAMINFO block
/// (the demuxer's `extra_data`): `block_len_max` is the BE u16 at
/// bytes 2..4; the channel count is STREAMINFO bits 41..44 of the
/// 64-bit word at bytes 10..18 (sample-rate/channels/bps/total),
/// stored minus one.
fn flac_streaminfo_bounds(extra: &[u8]) -> (Option<u32>, Option<u32>) {
    let block_len_max = extra
        .get(2..4)
        .map(|b| u32::from(u16::from_be_bytes([b[0], b[1]])));
    let channels = extra.get(10..18).map(|b| {
        let word = u64::from_be_bytes(b.try_into().expect("8-byte slice"));
        (((word >> 41) & 0x7) + 1) as u32
    });
    (channels, block_len_max)
}

/// Bounded FLAC frame/subframe walk over one demuxer packet: finds
/// each CRC-valid frame header in the packet, resolves the effective
/// bits-per-sample (frame header wins, STREAMINFO otherwise), and
/// walks every subframe's header + data bits exactly as symphonia's
/// decoder consumes them. Reports dangerous when symphonia would
/// panic decoding the packet: a side channel at 33 bits (STREAMINFO
/// bps 32 + a stereo decorrelation assignment makes symphonia read
/// 33-bit samples), a fixed/LPC predictor order above the block
/// size, or a wasted-bits count above the subframe width. Shapes
/// symphonia rejects gracefully stop the walk (the decode errors
/// before any later subframe exists), and the walk is bounded by
/// the packet's own bits (every step consumes input). Used in the
/// packet loop BEFORE `decoder.decode`, since symphonia panics
/// inside decode on these shapes.
fn flac_packet_dangerous(
    packet: &[u8],
    streaminfo_bps: Option<u32>,
    streaminfo_channels: Option<u32>,
    streaminfo_block_len_max: Option<u32>,
) -> bool {
    let mut search_from = 0usize;
    loop {
        // Next plausible (CRC-valid) frame header at/after search_from.
        let mut found: Option<(usize, FlacFrameHeaderInfo)> = None;
        let mut pos = search_from;
        while pos + 1 < packet.len() {
            if packet[pos] == 0xFF && packet[pos + 1] & 0xFC == 0xF8 {
                if let Some(info) = flac_frame_header_info(packet, pos) {
                    found = Some((pos, info));
                    break;
                }
            }
            pos += 1;
        }
        let Some((pos, info)) = found else {
            return false;
        };
        // STREAMINFO bounds: symphonia sizes its decode buffer from
        // STREAMINFO (`block_len_max` frames × `channels` channels) and
        // then indexes it with the FRAME header's channel count and
        // block size — a frame declaring more channels than the stream
        // (or a block longer than `block_len_max`) panics on the
        // out-of-range channel/frame access. Legacy OggFLAC frames are
        // not re-validated against their STREAMINFO by the mapper, so
        // reject here before decode.
        let frame_channels = match info.channels_enc {
            0..=7 => info.channels_enc + 1,
            0x8 | 0x9 | 0xA => 2,
            _ => return false,
        };
        if let Some(max_channels) = streaminfo_channels {
            if frame_channels > max_channels {
                return true;
            }
        }
        if let Some(max_block) = streaminfo_block_len_max {
            if info.samples > u64::from(max_block) {
                return true;
            }
        }
        let frame_bps = match info.bits_enc {
            0 => streaminfo_bps,
            1 => Some(8),
            2 => Some(12),
            4 => Some(16),
            5 => Some(20),
            6 => Some(24),
            _ => return false,
        };
        // Unknown bps: symphonia errors before reading subframes.
        let Some(frame_bps) = frame_bps else {
            return false;
        };
        let subframe_bps: Vec<u32> = match info.channels_enc {
            0..=7 => vec![frame_bps; info.channels_enc as usize + 1],
            // LeftSide / MidSide: side (second) channel gets +1 bit.
            0x8 | 0xA => vec![frame_bps, frame_bps.saturating_add(1)],
            // RightSide: side (first) channel gets +1 bit.
            0x9 => vec![frame_bps.saturating_add(1), frame_bps],
            _ => return false,
        };
        if subframe_bps.iter().any(|&bps| bps > 32) {
            return true;
        }
        let mut br = MsbBitReader {
            data: packet,
            bit_pos: (pos + info.header_len).saturating_mul(8),
        };
        let mut graceful_stop = false;
        for &bps in &subframe_bps {
            match flac_walk_one_subframe(&mut br, bps, info.samples) {
                Ok(()) => {}
                Err(FlacSubframeWalk::Dangerous) => return true,
                Err(FlacSubframeWalk::Invalid) => {
                    graceful_stop = true;
                    break;
                }
            }
        }
        if graceful_stop {
            return false;
        }
        // Frame footer: byte-align, then the 2-byte CRC-16. The next
        // frame (if the packet concatenates frames) starts after it.
        br.byte_align();
        let next = br.bit_pos / 8 + 2;
        if next <= pos || next >= packet.len() {
            return false;
        }
        search_from = next;
    }
}

fn le32_at(bytes: &[u8], pos: usize) -> Option<u32> {
    bytes
        .get(pos..pos + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn be32_at(bytes: &[u8], pos: usize) -> Option<u32> {
    bytes
        .get(pos..pos + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// Whether a `METADATA_BLOCK_PICTURE=<base64>` comment's decoded
/// FLAC picture block declares mime/description/data lengths beyond
/// the decoded block: symphonia base64-decodes the value and runs
/// `read_picture_block` over it, whose `vec![0; len]` allocations
/// take inner u32 lengths untrusted — a tiny decoded block can
/// declare multi-GiB lengths. The decode is bounded by the comment
/// length itself (already checked against the remaining file by the
/// caller), mirroring symphonia's RFC4648 decoder (trailing `=`
/// padding trimmed, invalid symbols reject the whole comment).
fn metadata_block_picture_comment_dangerous(comment: &[u8]) -> bool {
    let Some(eq) = comment.iter().position(|&b| b == b'=') else {
        return false;
    };
    // Symphonia compares the key with Unicode `to_lowercase()` (its
    // vorbis comment reader lowercases the key string), so a key
    // spelled with e.g. U+212A KELVIN SIGN (lowercases to `k`) matches
    // `METADATA_BLOCK_PICTURE` there but not under ASCII-insensitive
    // comparison. Match with full Unicode lowercase mapping.
    let key: String = String::from_utf8_lossy(&comment[..eq])
        .chars()
        .flat_map(char::to_lowercase)
        .collect();
    if key != "metadata_block_picture" {
        return false;
    }
    let mut encoded = &comment[eq + 1..];
    while encoded.last() == Some(&b'=') {
        encoded = &encoded[..encoded.len() - 1];
    }
    const BAD_SYM: u8 = 0xFF;
    const fn sym_value(b: u8) -> u8 {
        match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => BAD_SYM,
        }
    }
    let mut decoded: Vec<u8> = Vec::with_capacity(encoded.len() * 3 / 4);
    let mut chunks = encoded.chunks_exact(4);
    for enc in &mut chunks {
        let (v0, v1, v2, v3) = (
            sym_value(enc[0]),
            sym_value(enc[1]),
            sym_value(enc[2]),
            sym_value(enc[3]),
        );
        if [v0, v1, v2, v3].contains(&BAD_SYM) {
            return false;
        }
        decoded.push(((v0 & 0x3F) << 2) | (v1 >> 4));
        decoded.push(((v1 & 0x0F) << 4) | (v2 >> 2));
        decoded.push(((v2 & 0x03) << 6) | v3);
    }
    let rem = chunks.remainder();
    if rem.len() >= 2 {
        let (v0, v1) = (sym_value(rem[0]), sym_value(rem[1]));
        if v0 == BAD_SYM || v1 == BAD_SYM {
            return false;
        }
        decoded.push(((v0 & 0x3F) << 2) | (v1 >> 4));
        if rem.len() >= 3 {
            let v2 = sym_value(rem[2]);
            if v2 == BAD_SYM {
                return false;
            }
            decoded.push(((v1 & 0x0F) << 4) | (v2 >> 2));
        }
    } else if rem.len() == 1 {
        return false;
    }
    flac_picture_lengths_dangerous(&decoded, decoded.len())
}

/// Whether a Vorbis comment body (starting at the vendor-length
/// field) declares a length beyond the file's remaining bytes:
/// symphonia reads each comment as `vec![0; comment_length]` from
/// the untrusted u32 BEFORE any bounds check, so a multi-GiB
/// declaration aborts the process on allocation at probe time.
/// `file_remaining` is the bytes remaining in the whole file at
/// `data[0]` (slack for chained streams/packet offsets: a length
/// within the remaining file allocates boundedly and then fails
/// gracefully on the scoped read). Truncated bodies stop the walk.
fn vorbis_comment_lengths_dangerous(data: &[u8], file_remaining: usize) -> bool {
    let Some(vendor_len) = le32_at(data, 0) else {
        return false;
    };
    if (vendor_len as usize) > file_remaining.saturating_sub(4) {
        return true;
    }
    let Some(mut pos) = 4usize.checked_add(vendor_len as usize) else {
        return false;
    };
    let Some(n_comments) = le32_at(data, pos) else {
        return false;
    };
    pos += 4;
    for _ in 0..n_comments {
        let Some(comment_len) = le32_at(data, pos) else {
            return false;
        };
        if (comment_len as usize) > file_remaining.saturating_sub(pos + 4) {
            return true;
        }
        let Some(next) = pos
            .checked_add(4)
            .and_then(|p| p.checked_add(comment_len as usize))
        else {
            return false;
        };
        // A present `METADATA_BLOCK_PICTURE` comment is base64-decoded
        // and picture-parsed by symphonia: validate its inner lengths.
        if let Some(comment) = data.get(pos + 4..next) {
            if metadata_block_picture_comment_dangerous(comment) {
                return true;
            }
        }
        pos = next;
        if pos > data.len() {
            return false;
        }
    }
    false
}

/// Whether a FLAC PICTURE block body declares a length (mime type,
/// description, or image data — the first two are read as
/// `vec![0; len]` by symphonia) beyond the file's remaining bytes.
/// Same remaining-file model as [`vorbis_comment_lengths_dangerous`].
fn flac_picture_lengths_dangerous(data: &[u8], file_remaining: usize) -> bool {
    // type(4 BE) is length-free.
    let mut pos = 4usize;
    for _ in 0..2 {
        // mime length, then description length (both BE u32).
        let Some(len) = be32_at(data, pos) else {
            return false;
        };
        if (len as usize) > file_remaining.saturating_sub(pos + 4) {
            return true;
        }
        let Some(next) = pos.checked_add(4).and_then(|p| p.checked_add(len as usize)) else {
            return false;
        };
        pos = next;
        if pos > data.len() {
            return false;
        }
    }
    // width/height/bpp/colours: 16 bytes, no lengths.
    pos += 16;
    let Some(data_len) = be32_at(data, pos) else {
        return false;
    };
    (data_len as usize) > file_remaining.saturating_sub(pos + 4)
}

/// Walks FLAC metadata block headers in `data` (starting at the
/// first block header) checking VORBIS_COMMENT (type 4) and
/// PICTURE (type 6) inner lengths against the bytes remaining in
/// the file at `data[0]`. Block-level lengths are 24-bit (bounded);
/// the inner u32 lengths are the allocation hazard. The walk is
/// bounded by `data` (each block advances at least the 4-byte
/// header) and stops gracefully on truncation.
fn flac_metadata_blocks_dangerous(data: &[u8], file_remaining: usize) -> bool {
    let mut pos = 0usize;
    loop {
        let Some(header) = data.get(pos..pos + 4) else {
            return false;
        };
        let last = header[0] & 0x80 != 0;
        let block_type = header[0] & 0x7F;
        let block_len =
            ((header[1] as usize) << 16) | ((header[2] as usize) << 8) | header[3] as usize;
        let data_start = pos + 4;
        let remaining_at_block = file_remaining.saturating_sub(data_start);
        let block_data_end = data_start.saturating_add(block_len).min(data.len());
        let block_data = data.get(data_start..block_data_end).unwrap_or(&[]);
        let dangerous = match block_type {
            4 => vorbis_comment_lengths_dangerous(block_data, remaining_at_block),
            6 => flac_picture_lengths_dangerous(block_data, remaining_at_block),
            // SEEKTABLE (type 3): 18-byte seek points (sample number
            // u64 BE first). Decreasing sample numbers make symphonia's
            // seek-point searches degrade (its lookup scans assume
            // sorted points; a decreasing table turns seeks quadratic
            // and can ping-pong the probe) — reject a decreasing table
            // pre-probe. Equal neighbours are tolerated (non-decreasing
            // is the FLAC requirement for seek points by sample).
            3 => {
                let mut prev: Option<u64> = None;
                let mut decreasing = false;
                for point in block_data.chunks_exact(18) {
                    let sample = u64::from_be_bytes([
                        point[0], point[1], point[2], point[3], point[4], point[5], point[6],
                        point[7],
                    ]);
                    if prev.is_some_and(|p| sample < p) {
                        decreasing = true;
                        break;
                    }
                    prev = Some(sample);
                }
                decreasing
            }
            _ => false,
        };
        if dangerous {
            return true;
        }
        pos = data_start.saturating_add(block_len);
        if last || pos > data.len() {
            return false;
        }
    }
}

/// Native FLAC metadata-length gate (`slice` starts at `fLaC`).
fn flac_metadata_lengths_dangerous(slice: &[u8]) -> bool {
    if slice.len() < 8 {
        return false;
    }
    flac_metadata_blocks_dangerous(&slice[4..], slice.len() - 4)
}

/// Ogg CRC-32 table (polynomial 0x04c11db7, MSB-first, init 0, no
/// reflection or final XOR — the page checksum): generated here so
/// the page walks below can mirror symphonia's PageReader, which
/// rejects CRC-bad pages and retries synchronization after them.
const OGG_CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u32) << 24;
        let mut j = 0;
        while j < 8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn ogg_page_crc(bytes: &[u8], pos: usize, body_end: usize) -> u32 {
    let mut crc = 0u32;
    // Header with the CRC field (bytes 22..26) zeroed, then segment
    // table and body contiguously from 26.
    for (idx, &b) in bytes[pos..body_end].iter().enumerate() {
        let b = if (22..26).contains(&idx) { 0 } else { b };
        crc = OGG_CRC_TABLE[(((crc >> 24) ^ u32::from(b)) & 0xFF) as usize] ^ (crc << 8);
    }
    crc
}

/// One valid Ogg page located by [`ogg_next_valid_page`].
struct OggPage {
    pos: usize,
    flags: u8,
    continued: bool,
    /// Stream serial number (header bytes 14..18, LE): packets are
    /// reassembled per serial, mirroring symphonia's per-stream
    /// PageReader state — interleaved pages of another serial must
    /// never be spliced into this serial's packet.
    serial: u32,
    seg_start: usize,
    body_start: usize,
}

/// Most distinct stream serials one Ogg walk tracks in its per-serial
/// maps (partials/idents/flags): a real sound is one stream (chained
/// streams reuse serials), so thousands of distinct serials is a
/// crafted multiplex meant to grow those maps without bound. Past the
/// cap the walk fails closed (dangerous).
const MAX_OGG_SERIALS: usize = 4096;
/// Most spans kept in the CRC cache: past it, spans simply are not
/// memoized (recomputed under the same byte budget on a revisit)
/// instead of growing the cache without bound.
const MAX_OGG_CRC_CACHE_ENTRIES: usize = 4096;

/// Total CRC work budget for one Ogg page walk, plus a negative cache
/// of already-CRC'd page spans. Without a budget, a crafted file with
/// invalid `OggS` headers every ~282 bytes forces a fresh ~65 KiB CRC
/// per candidate (resume at `cand + 1`), an ~8e9-step walk on a small
/// file. The budget caps total CRC'd bytes per walk at a small multiple
/// of the input size (legitimate walks CRC each page once); past it the
/// walk stops. Spans already CRC'd (success or failure) are cached so
/// overlapping/resumed candidates never pay twice for the same span.
struct OggScanBudget {
    remaining: u64,
    crc_cache: std::collections::HashMap<(usize, usize), bool>,
    /// Set when a CRC could not be paid for within `remaining`: the walk
    /// stops (`None`) indistinguishably from EOF at the return site, so
    /// callers MUST consult this flag and fail closed (dangerous) instead
    /// of treating the partial walk as a clean end-of-stream.
    exhausted: bool,
}

impl OggScanBudget {
    fn new(total_len: usize) -> Self {
        Self {
            remaining: (total_len as u64).saturating_mul(4).saturating_add(1 << 20),
            crc_cache: std::collections::HashMap::new(),
            exhausted: false,
        }
    }
}

/// [`ogg_next_valid_page_budgeted`] with a fresh per-call budget (the
/// multi-page walks use the budgeted form directly so the cap applies
/// to the whole walk, not per page).
#[allow(dead_code)]
fn ogg_next_valid_page(bytes: &[u8], pos: &mut usize) -> Option<OggPage> {
    let mut budget = OggScanBudget::new(bytes.len());
    ogg_next_valid_page_budgeted(bytes, pos, &mut budget)
}

/// Finds the next valid Ogg page at or after `*pos`, mirroring
/// symphonia's PageReader (`sync_page` + CRC retry): scan forward
/// for the `OggS` capture pattern past junk bytes between pages
/// (the scan advances monotonically, so skipped junk is bounded by
/// the input), validate version/flag bits and the segment/body
/// bounds, and verify the page CRC — a bad capture or CRC-bad page
/// is skipped by resuming the sync search just past its capture
/// start. On return `*pos` is just past the page body. Total CRC
/// work across the walk is bounded by `budget` (see [`OggScanBudget`]);
/// exhausting it stops the walk (`None` with `budget.exhausted` set —
/// callers must fail closed, not treat it as EOF).
fn ogg_next_valid_page_budgeted(
    bytes: &[u8],
    pos: &mut usize,
    budget: &mut OggScanBudget,
) -> Option<OggPage> {
    loop {
        if *pos + 4 > bytes.len() {
            return None;
        }
        let rel = bytes[*pos..].windows(4).position(|w| w == b"OggS")?;
        let cand = *pos + rel;
        *pos = cand;
        if cand + 27 > bytes.len() {
            return None;
        }
        let version = bytes[cand + 4];
        let flags = bytes[cand + 5];
        if version != 0 || flags & 0xF8 != 0 {
            *pos = cand + 1;
            continue;
        }
        let seg_count = bytes[cand + 26] as usize;
        let seg_start = cand + 27;
        let body_start = seg_start + seg_count;
        if body_start > bytes.len() {
            *pos = cand + 1;
            continue;
        }
        let page_len: usize = bytes[seg_start..body_start]
            .iter()
            .map(|&n| n as usize)
            .sum();
        let Some(body_end) = body_start.checked_add(page_len) else {
            *pos = cand + 1;
            continue;
        };
        if body_end > bytes.len() {
            *pos = cand + 1;
            continue;
        }
        // Ogg page CRCs are stored LITTLE-endian (the whole Ogg header
        // is LE, like the serial below): reading them big-endian made
        // every real page fail CRC, silently disabling all pre-probe
        // Ogg gates built on this walk.
        let stored = u32::from_le_bytes([
            bytes[cand + 22],
            bytes[cand + 23],
            bytes[cand + 24],
            bytes[cand + 25],
        ]);
        let crc_ok = match budget.crc_cache.get(&(cand, body_end)) {
            Some(&ok) => ok,
            None => {
                let cost = (body_end - cand) as u64;
                if cost > budget.remaining {
                    // CRC work budget exhausted: stop the walk instead
                    // of letting overlapping failed candidates multiply
                    // the work without bound. Flag it: exhaustion is NOT
                    // end-of-stream — callers fail closed on it.
                    budget.exhausted = true;
                    return None;
                }
                budget.remaining -= cost;
                let ok = ogg_page_crc(bytes, cand, body_end) == stored;
                if budget.crc_cache.len() < MAX_OGG_CRC_CACHE_ENTRIES {
                    budget.crc_cache.insert((cand, body_end), ok);
                }
                ok
            }
        };
        if !crc_ok {
            // CRC-bad page: symphonia seeks back to just after the
            // capture pattern and resynchronizes; approximate by
            // resuming the search just past this capture start.
            *pos = cand + 1;
            continue;
        }
        *pos = body_end;
        return Some(OggPage {
            pos: cand,
            flags,
            continued: flags & 0x01 != 0,
            serial: u32::from_le_bytes([
                bytes[cand + 14],
                bytes[cand + 15],
                bytes[cand + 16],
                bytes[cand + 17],
            ]),
            seg_start,
            body_start,
        });
    }
}

/// Whether one reassembled Ogg packet carries a dangerous metadata
/// length (Vorbis/Opus comment packet, or a native-mapped FLAC
/// metadata packet). `file_remaining` bounds declarations by the
/// bytes remaining in the file from the packet's page.
/// `ogg_flac_stream` gates the bare metadata-block interpretation:
/// it applies only once the stream was identified as OggFLAC (its
/// first packet was a `fLaC` native-mapping or legacy `\x7FFLAC`
/// identification packet), so a Vorbis audio packet whose first
/// byte happens to read as block type 4/6 is never misread.
fn ogg_packet_metadata_dangerous(
    packet: &[u8],
    file_remaining: usize,
    ogg_flac_stream: bool,
) -> bool {
    if packet.starts_with(b"\x03vorbis") {
        vorbis_comment_lengths_dangerous(&packet[7..], file_remaining.saturating_sub(7))
    } else if packet.starts_with(b"OpusTags") {
        // OpusTags carries a Vorbis comment body after the 8-byte
        // signature; symphonia's opus mapper reads it through the same
        // `vec![0; len]` comment readers as a Vorbis comment packet.
        vorbis_comment_lengths_dangerous(&packet[8..], file_remaining.saturating_sub(8))
    } else if packet.starts_with(b"fLaC") {
        flac_metadata_blocks_dangerous(&packet[4..], file_remaining.saturating_sub(4))
    } else if packet.starts_with(b"\x7FFLAC") {
        // Legacy OggFLAC identification packet: the first metadata
        // block header sits at offset 13 (see
        // `ogg_packet_declares_zero_rate`); walk any type-4/6 blocks
        // framed in the same packet.
        packet.get(13..).is_some_and(|rest| {
            flac_metadata_blocks_dangerous(rest, file_remaining.saturating_sub(13))
        })
    } else if ogg_flac_stream && packet.len() >= 4 && matches!(packet[0] & 0x7F, 4 | 6) {
        // Bare OggFLAC metadata-block packet (native `fLaC` mapping and
        // legacy mapping alike): the packet itself is one native FLAC
        // metadata block — header byte (last-block flag | type 4
        // VorbisComment / type 6 Picture) + 24-bit block length + body.
        // Symphonia's FLAC mapper reads comment/picture bodies with
        // `vec![0; len]` from the inner u32 lengths, parsing the body
        // UNSCOPED by the declared block length from the packet buffer
        // — so an overstated block_len does not make the packet safe:
        // validate the inner lengths from the packet body itself.
        // Reached only in an identified OggFLAC stream (see
        // `ogg_flac_stream`).
        let remaining = file_remaining.saturating_sub(4);
        if packet[0] & 0x7F == 4 {
            vorbis_comment_lengths_dangerous(&packet[4..], remaining)
        } else {
            flac_picture_lengths_dangerous(&packet[4..], remaining)
        }
    } else {
        false
    }
}

/// Ogg metadata-length gate: walks pages sequentially (chained
/// streams included), reassembles packets, and checks each packet
/// with [`ogg_packet_metadata_dangerous`]. Bounded by the input
/// (pages advance strictly; reassembly copies each file byte once).
fn ogg_metadata_lengths_dangerous(slice: &[u8]) -> bool {
    let mut pos = 0usize;
    let mut scan_budget = OggScanBudget::new(slice.len());
    // Per-serial reassembly state (mirroring symphonia's per-stream
    // demuxer): multiplexed streams interleave pages, and only pages
    // of the packet's own serial may chain into it.
    let mut partials: std::collections::HashMap<u32, Vec<u8>> = std::collections::HashMap::new();
    let mut starts: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    // OggFLAC identification state (per serial): the first completed
    // packet of a serial decides it, and a BOS page re-arms that
    // decision for a chained stream. The recorded verdict is REPLACED
    // by the chained stream's first packet either way: a `fLaC` /
    // `\x7FFLAC` identification packet sets it, and a successful
    // non-FLAC first packet (a completed, non-empty packet that is not
    // an identification packet) CLEARS it — the new stream is a
    // different codec (symphonia re-probes format per stream on BOS),
    // so its audio packets must not be judged with the previous
    // stream's bare-FLAC-metadata rules. A bare metadata block
    // smuggled after a spurious BOS as the first packet is still
    // judged under the OLD verdict (the detect below runs after that
    // packet's own check), and symphonia's per-stream re-probe rejects
    // the unrecognized first packet before any such stream decodes.
    let mut flac_by_serial: std::collections::HashMap<u32, bool> = std::collections::HashMap::new();
    let mut first_by_serial: std::collections::HashMap<u32, bool> =
        std::collections::HashMap::new();
    // Serials whose first packet after a BOS page has not completed
    // yet (the BOS re-arm above): consumed by that first completion.
    let mut bos_first_pending: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut serials_seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
    while let Some(page) = ogg_next_valid_page_budgeted(slice, &mut pos, &mut scan_budget) {
        let serial = page.serial;
        if !serials_seen.contains(&serial) {
            if serials_seen.len() >= MAX_OGG_SERIALS {
                return true;
            }
            serials_seen.insert(serial);
        }
        if page.flags & 0x02 != 0 {
            // BOS: a new (chained) stream starts here. Re-arm the
            // first-packet detect for this serial; the recorded
            // OggFLAC verdict is replaced by that first packet's
            // detect (set on identification, cleared on a successful
            // non-FLAC detection — see the packet-completion arm).
            bos_first_pending.insert(serial);
            partials.remove(&serial);
            starts.remove(&serial);
        }
        if !page.continued {
            partials.insert(serial, Vec::new());
            starts.insert(serial, page.pos);
        }
        let mut packet = partials.remove(&serial).unwrap_or_default();
        let mut packet_start = starts.get(&serial).copied().unwrap_or(page.pos);
        let mut p = page.body_start;
        for &seg in &slice[page.seg_start..page.body_start] {
            let seg = seg as usize;
            packet.extend_from_slice(&slice[p..p + seg]);
            p += seg;
            if seg < 255 {
                let remaining = slice.len().saturating_sub(packet_start);
                let ogg_flac_stream = flac_by_serial.get(&serial).copied().unwrap_or(false);
                if ogg_packet_metadata_dangerous(&packet, remaining, ogg_flac_stream) {
                    return true;
                }
                // First-packet detect: the serial's first-ever packet,
                // or the first packet after a BOS page, decides the
                // verdict for the (new) stream. Identification sets it;
                // a successful non-FLAC detection after BOS — a
                // completed non-empty first packet that is not an
                // identification packet — clears any verdict recorded
                // for the previous chained stream on this serial.
                let awaiting_bos_first = bos_first_pending.remove(&serial);
                let first_packet = first_by_serial.entry(serial).or_insert(true);
                let first_ever = *first_packet;
                *first_packet = false;
                if (awaiting_bos_first || first_ever)
                    && (packet.starts_with(b"fLaC") || packet.starts_with(b"\x7FFLAC"))
                {
                    flac_by_serial.insert(serial, true);
                } else if awaiting_bos_first && !packet.is_empty() {
                    flac_by_serial.remove(&serial);
                }
                packet.clear();
                packet_start = page.pos;
            }
        }
        starts.insert(serial, packet_start);
        partials.insert(serial, packet);
    }
    // Budget exhaustion is not a clean end-of-stream: unscanned pages
    // may carry dangerous metadata — fail closed.
    scan_budget.exhausted
}

/// Whether a WAV (RIFF/WAVE) stream's LIST/INFO inner chunks declare
/// a length beyond the file's remaining bytes: symphonia's WAV reader
/// parses a LIST/INFO list during construction and allocates
/// `vec![0; len]` for EVERY inner chunk value before reading it, so a
/// multi-GiB inner length aborts the process on allocation at probe
/// time. The walk mirrors `wav_any_fmt_zero_rate`'s outer-chunk
/// advance (including the LIST finish-pad) and `ChunksReader`'s inner
/// walk (2-byte alignment, parent-bounded header reads); a truncated
/// header stops the walk gracefully.
fn wav_list_info_lengths_dangerous(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
        return false;
    }
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let Some(chunk_len_u32) = le32_at(bytes, pos + 4) else {
            return false;
        };
        let chunk_len = chunk_len_u32 as usize;
        let id = &bytes[pos..pos + 4];
        if id == b"data" {
            break;
        }
        if id == b"LIST" && chunk_len >= 4 {
            if bytes.get(pos + 8..pos + 12) == Some(b"INFO") {
                let inner_start = pos + 12;
                let parent_len = u64::from(chunk_len_u32 - 4);
                let mut consumed: u64 = 0;
                loop {
                    if consumed & 1 == 1 {
                        consumed += 1;
                    }
                    if consumed + 8 > parent_len {
                        break;
                    }
                    let inner_pos = inner_start.saturating_add(consumed as usize);
                    let Some(inner_len) = le32_at(bytes, inner_pos + 4) else {
                        break;
                    };
                    consumed += 8;
                    let data_pos = inner_start.saturating_add(consumed as usize);
                    if u64::from(inner_len) > bytes.len().saturating_sub(data_pos) as u64 {
                        return true;
                    }
                    consumed += u64::from(inner_len);
                }
            }
        }
        // Advance exactly as symphonia consumes bytes (LIST inner-walk
        // pads included; see `wav_next_chunk_pos`).
        match wav_next_chunk_pos(bytes, pos, chunk_len, id == b"LIST") {
            Some(next) => pos = next,
            None => return false,
        }
    }
    false
}

/// Syncsafe (7 bits per byte) u32 at `pos`, as symphonia's
/// `read_syncsafe_leq32` masks it.
fn syncsafe32_at(bytes: &[u8], pos: usize) -> Option<u64> {
    let b = bytes.get(pos..pos + 4)?;
    Some(
        ((b[0] as u64 & 0x7F) << 21)
            | ((b[1] as u64 & 0x7F) << 14)
            | ((b[2] as u64 & 0x7F) << 7)
            | (b[3] as u64 & 0x7F),
    )
}

/// Whether one ID3v2.3/v2.4 tag at `tag_start` declares a frame body
/// size beyond the remaining file bytes: symphonia's ID3v2 reader
/// allocates `read_boxed_slice_exact(size)` for a parsed frame before
/// any bounds check, so a ~4 GiB frame size aborts the process on
/// allocation during the probe's metadata scan. The walk mirrors the
/// reader: extended-header consumption (by version), frame-ID
/// validation (padding stops the walk), unused-flag-bits rejection
/// (errors before allocation), plain u32 sizes for v2.3 and syncsafe
/// sizes for v2.4, and whole-body unsynchronisation decoding for
/// v2.3- (< 4) header-flagged tags.
fn id3v2_tag_frames_dangerous(bytes: &[u8], tag_start: usize) -> bool {
    let Some(header) = bytes.get(tag_start..tag_start + 10) else {
        return false;
    };
    if &header[0..3] != b"ID3" {
        return false;
    }
    let major = header[3];
    // Only v2.3/v2.4 size frames with a u32/syncsafe allocation hazard;
    // v2.2 sizes are 24-bit (<= 16 MiB) and other versions error in the
    // reader's header parse before any frame allocation.
    if !(3..=4).contains(&major) {
        return false;
    }
    let flags = header[5];
    let Some(tag_size) = syncsafe32_at(header, 6) else {
        return false;
    };
    let tag_body_start = tag_start + 10;
    let tag_end = tag_body_start
        .saturating_add(tag_size as usize)
        .min(bytes.len());
    let Some(raw_body) = bytes.get(tag_body_start..tag_end) else {
        return false;
    };
    let unsync = flags & 0x80 != 0 && major < 4;
    let mut decoded: Vec<u8> = Vec::new();
    if unsync {
        // Decode unsynchronisation exactly as symphonia's stream does:
        // copy each byte, dropping a 0x00 that follows a 0xFF.
        let mut i = 0usize;
        while i < raw_body.len() {
            let b = raw_body[i];
            decoded.push(b);
            i += 1;
            if b == 0xFF && raw_body.get(i) == Some(&0) {
                i += 1;
            }
        }
    }
    let body: &[u8] = if unsync { &decoded } else { raw_body };
    let mut pos = 0usize;
    if flags & 0x40 != 0 {
        // Extended header, consumed as symphonia's readers consume it.
        if major == 3 {
            let Some(size_bytes) = body.get(pos..pos + 4) else {
                return false;
            };
            let ext_size =
                u32::from_be_bytes([size_bytes[0], size_bytes[1], size_bytes[2], size_bytes[3]]);
            if !(ext_size == 6 || ext_size == 10) {
                return false;
            }
            let Some(ext_flags) = body.get(pos + 4..pos + 6) else {
                return false;
            };
            // Mirror symphonia's `read_id3v2p3_extended_header` exactly:
            // it always consumes size(4) + flags(2) + padding(4) = 10
            // bytes total (regardless of the declared ext_size value,
            // after validating it is 6 or 10), plus a 4-byte CRC only
            // when size == 10 and the CRC flag is set. The old
            // `4 + ext_size` walk started 4 bytes late for size-10
            // headers, missing the first frame entirely.
            let mut consumed = 10usize;
            if ext_size == 10 && u16::from_be_bytes([ext_flags[0], ext_flags[1]]) & 0x8000 != 0 {
                consumed += 4;
            }
            pos += consumed;
        } else {
            // v2.4: syncsafe size (value ignored by the reader), flag
            // count byte (must be 1), flags byte, then the optional
            // fields the reader consumes (update: length byte only;
            // CRC: length byte + 4 syncsafe bytes; restrictions:
            // length byte + 1 byte), each length-validated.
            if syncsafe32_at(body, pos).is_none() {
                return false;
            }
            pos += 4;
            let Some(count) = body.get(pos).copied() else {
                return false;
            };
            if count != 1 {
                return false;
            }
            pos += 1;
            let Some(ext_flags) = body.get(pos).copied() else {
                return false;
            };
            pos += 1;
            if ext_flags & 0x40 != 0 {
                if body.get(pos).copied() != Some(1) {
                    return false;
                }
                pos += 1;
            }
            if ext_flags & 0x20 != 0 {
                if body.get(pos).copied() != Some(5) {
                    return false;
                }
                pos += 5;
            }
            if ext_flags & 0x10 != 0 {
                if body.get(pos).copied() != Some(1) {
                    return false;
                }
                // Restrictions byte (the byte after the length byte): a
                // set 0x40 bit (tag-size restriction) reaches symphonia's
                // `unreachable!()` in its v2.4 extended-header reader —
                // reject the tag as dangerous before the reader can hit it.
                let Some(restrictions) = body.get(pos + 1).copied() else {
                    return false;
                };
                if restrictions & 0x40 != 0 {
                    return true;
                }
                pos += 2;
            }
        }
        if pos > body.len() {
            return false;
        }
    }
    while pos + 10 <= body.len() {
        let frame = &body[pos..pos + 10];
        let id = &frame[0..4];
        // Invalid frame ID = padding: symphonia stops the walk.
        if !id
            .iter()
            .all(|&b| b.is_ascii_digit() || (b'A'..=b'Z').contains(&b))
        {
            break;
        }
        let size: u64 = if major == 3 {
            u64::from(u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]))
        } else {
            match syncsafe32_at(frame, 4) {
                Some(s) => s,
                None => break,
            }
        };
        let frame_flags = u16::from_be_bytes([frame[8], frame[9]]);
        let unused_mask: u16 = if major == 3 { 0x1f1f } else { 0x8fb0 };
        if frame_flags & unused_mask != 0 {
            break;
        }
        let body_start = pos + 10;
        let remaining: u64 = if unsync {
            (body.len() - body_start) as u64
        } else {
            bytes.len().saturating_sub(tag_body_start + body_start) as u64
        };
        if size > remaining {
            return true;
        }
        match body_start.checked_add(size as usize) {
            Some(next) if next > pos => pos = next,
            _ => break,
        }
    }
    false
}

/// Whether any ID3v2 tag the probe would consume (chained-tag walk
/// mirroring `id3_stripped_start`: a format marker before the tag
/// wins and no ID3 reader runs) declares a dangerous frame size.
fn id3v2_frames_dangerous(bytes: &[u8]) -> bool {
    let mut start = 0usize;
    loop {
        if start >= bytes.len() {
            return false;
        }
        let slice = &bytes[start..];
        let Some(id3_pos) = find_id3v2_in_window(slice, PROBE_SEARCH_LIMIT) else {
            return false;
        };
        if probe_window_marker(slice, id3_pos).is_some() {
            return false;
        }
        let tag_len = id3v2_len_at(slice, id3_pos);
        if tag_len == 0 {
            return false;
        }
        if id3v2_tag_frames_dangerous(bytes, start + id3_pos) {
            return true;
        }
        start += id3_pos + tag_len;
    }
}

/// Pre-probe metadata-length gate for the FLAC/Vorbis metadata
/// readers symphonia runs while probing (FLAC PICTURE/VORBIS_COMMENT
/// blocks, Vorbis/Opus comment packets), which allocate
/// `vec![0; len]` from untrusted u32 lengths before any bounds
/// check. Recognition mirrors the probe (ID3-stripped start, then
/// the container at offset 0 or within the search window).
fn metadata_lengths_dangerous(bytes: &[u8]) -> bool {
    if id3v2_frames_dangerous(bytes) {
        return true;
    }
    let start = id3_stripped_start(bytes);
    if start >= bytes.len() {
        return false;
    }
    let slice = &bytes[start..];
    if slice.starts_with(b"OggS") {
        return ogg_metadata_lengths_dangerous(slice);
    }
    if slice.starts_with(b"fLaC") {
        return flac_metadata_lengths_dangerous(slice);
    }
    if slice.starts_with(b"RIFF") && slice.get(8..12) == Some(b"WAVE") {
        return wav_list_info_lengths_dangerous(slice);
    }
    match probe_window_marker(slice, PROBE_SEARCH_LIMIT) {
        Some((offset, ProbeKind::Flac)) => flac_metadata_lengths_dangerous(&slice[offset..]),
        Some((offset, ProbeKind::Ogg)) => ogg_metadata_lengths_dangerous(&slice[offset..]),
        Some((offset, ProbeKind::Wav)) => wav_list_info_lengths_dangerous(&slice[offset..]),
        _ => false,
    }
}

/// Sum of block sizes over every plausible FLAC frame header in the
/// stream. Scanning every offset (rather than trusting stream position)
/// means each real frame header is found; false syncs inside compressed
/// data must additionally pass the field constraints and the header
/// CRC-8, and any that slip through only OVER-count (the safe direction
/// for an upper bound).
fn flac_scanned_samples(bytes: &[u8]) -> (u64, bool) {
    let mut total = 0u64;
    let mut has_explicit_rate = false;
    for pos in 0..bytes.len().saturating_sub(1) {
        if bytes[pos] == 0xFF && bytes[pos + 1] & 0xFC == 0xF8 {
            if let Some(samples) = flac_frame_header_samples(bytes, pos) {
                total = total.saturating_add(samples);
                // Sample-rate encoding 0 means "use STREAMINFO"; any
                // other encoding declares the rate in the frame itself.
                let desc = u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]);
                if (desc & 0x0F00) >> 8 != 0 {
                    has_explicit_rate = true;
                }
            }
        }
    }
    (total, has_explicit_rate)
}

/// Sample rates of every STREAMINFO (type 0) metadata block at/after
/// `pos` (just past the `fLaC` marker), in order: the 20-bit field at
/// streaminfo bytes 10..13 of each block whose declared length covers
/// the field and whose bytes are present. The walk stops at the
/// last-block flag or when a block header runs past the buffer.
/// Symphonia builds its track TimeBase from the STREAMINFO rate
/// wherever that block sits in the metadata (not only as the first
/// block), and explicit-rate frame headers do not override it — so
/// zero-rate detection must consider every STREAMINFO block, not just
/// a verified first one.
fn flac_streaminfo_rates(bytes: &[u8], mut pos: usize) -> Vec<u64> {
    let mut rates = Vec::new();
    loop {
        let Some(header) = bytes.get(pos..pos + 4) else {
            break;
        };
        let last = header[0] & 0x80 != 0;
        let block_type = header[0] & 0x7F;
        let block_len = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        let data_start = pos + 4;
        if block_type == 0 && block_len >= 13 {
            if let Some(data) = bytes.get(data_start..data_start + 13) {
                rates.push(
                    (u64::from(data[10]) << 12)
                        | (u64::from(data[11]) << 4)
                        | u64::from(data[12] >> 4),
                );
            }
        }
        pos = data_start.saturating_add(block_len);
        if last {
            break;
        }
    }
    rates
}

/// Whether any STREAMINFO block in a native FLAC stream (`fLaC` +
/// metadata blocks) declares a zero sample rate.
fn flac_any_streaminfo_zero_rate(bytes: &[u8]) -> bool {
    bytes.starts_with(b"fLaC")
        && flac_streaminfo_rates(bytes, 4)
            .iter()
            .any(|&rate| rate == 0)
}

/// Whether one reassembled Ogg packet declares a zero rate: a Vorbis
/// identification header (rate field at packet bytes 12..16) with rate
/// 0, or an OggFLAC packet (`fLaC` native mapping, or the legacy
/// 0x7F + `FLAC` mapping) whose metadata blocks include a rate-0
/// STREAMINFO.
fn ogg_packet_declares_zero_rate(packet: &[u8]) -> bool {
    if packet.len() >= 16 && packet.starts_with(b"\x01vorbis") {
        return le32(&packet[12..16]) == 0;
    }
    if packet.starts_with(b"fLaC") {
        return flac_streaminfo_rates(packet, 4)
            .iter()
            .any(|&rate| rate == 0);
    }
    if packet.starts_with(b"\x7FFLAC") {
        // Legacy identification packet layout: 0x7F + "FLAC" (5) +
        // major/minor version (2) + header-packet count (2) + native
        // "fLaC" signature (4) — the first metadata block header sits
        // at offset 13, not 5 (starting at 5 misreads the version and
        // count bytes as a block header and misses a rate-0 STREAMINFO).
        return flac_streaminfo_rates(packet, 13)
            .iter()
            .any(|&rate| rate == 0);
    }
    false
}

/// Whether an Ogg stream declares a zero sample rate in its opening
/// packets (see [`ogg_packet_declares_zero_rate`]). Pages are walked
/// sequentially and packets reassembled across page boundaries
/// (continuation flag), with reassembly capped at 1 MiB per packet: a
/// packet past the cap is abandoned unexamined (identification and
/// FLAC-metadata packets are far below it; symphonia reads the rate
/// from those first packets, so what it would panic on is what this
/// scan sees). Pages are located with the PageReader sync/CRC-retry
/// walk ([`ogg_next_valid_page`]): junk between pages and CRC-bad
/// pages are skipped, then the scan continues.
fn ogg_declared_zero_rate(bytes: &[u8]) -> bool {
    const MAX_PACKET_BYTES: usize = 1024 * 1024;
    let mut pos = 0usize;
    let mut scan_budget = OggScanBudget::new(bytes.len());
    // Per-serial partial packets (see `ogg_metadata_lengths_dangerous`).
    let mut partials: std::collections::HashMap<u32, Vec<u8>> = std::collections::HashMap::new();
    let mut abandon_by_serial: std::collections::HashMap<u32, bool> =
        std::collections::HashMap::new();
    let mut serials_seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
    while let Some(page) = ogg_next_valid_page_budgeted(bytes, &mut pos, &mut scan_budget) {
        let serial = page.serial;
        if !serials_seen.contains(&serial) {
            if serials_seen.len() >= MAX_OGG_SERIALS {
                return true;
            }
            serials_seen.insert(serial);
        }
        if !page.continued {
            partials.insert(serial, Vec::new());
            abandon_by_serial.insert(serial, false);
        }
        let mut packet = partials.remove(&serial).unwrap_or_default();
        let mut abandon_packet = abandon_by_serial.get(&serial).copied().unwrap_or(false);
        let mut p = page.body_start;
        for &seg in &bytes[page.seg_start..page.body_start] {
            let seg = seg as usize;
            if !abandon_packet {
                if packet.len() + seg > MAX_PACKET_BYTES {
                    abandon_packet = true;
                    packet.clear();
                } else {
                    packet.extend_from_slice(&bytes[p..p + seg]);
                }
            }
            p += seg;
            if seg < 255 {
                if !abandon_packet && ogg_packet_declares_zero_rate(&packet) {
                    return true;
                }
                packet.clear();
                abandon_packet = false;
            }
        }
        abandon_by_serial.insert(serial, abandon_packet);
        partials.insert(serial, packet);
    }
    // Budget exhaustion is not a clean end-of-stream: unscanned pages
    // may declare a zero rate — fail closed (reported as dangerous).
    scan_budget.exhausted
}

/// LSB-first bit reader over one reassembled Vorbis packet (Vorbis
/// packs integers LSB-first). Reads past the packet return `None`.
struct LsbBitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl LsbBitReader<'_> {
    fn read_bits(&mut self, n: u32) -> Option<u32> {
        let n = n as usize;
        if n > 32 || self.pos.checked_add(n)? > self.data.len().saturating_mul(8) {
            return None;
        }
        let mut value = 0u32;
        for i in 0..n {
            let at = self.pos + i;
            let bit = (self.data[at / 8] >> (at % 8)) & 1;
            value |= u32::from(bit) << i;
        }
        self.pos += n;
        Some(value)
    }

    fn skip_bits(&mut self, n: u64) -> Option<()> {
        let n = usize::try_from(n).ok()?;
        let end = self.pos.checked_add(n)?;
        if end > self.data.len().saturating_mul(8) {
            return None;
        }
        self.pos = end;
        Some(())
    }
}

/// Vorbis `ilog`: position of the highest set bit + 1 (0 for 0).
fn vorbis_ilog(x: u32) -> u32 {
    32 - x.leading_zeros()
}

/// Symphonia's lookup-1 multiplicand count, with its two asserts
/// evaluated in `u32` arithmetic mirroring symphonia's own types:
/// symphonia computes `value.pow(dims)` in `u32`, whose `pow` wraps
/// modulo 2^32 in release builds — so for `dims >= 32` the upper power
/// (`(value + 1)^dims`, at least `2^dims`) wraps to a small value (for
/// entries = 1, `value = 1` and `2^dims` wraps to 0) and their
/// `hi > entries` assert panics in `codecs.make()` / the Ogg mapper's
/// setup skip. Mirroring with a wider (`u128`) pow passed that gate
/// (`Some(1)` for entries = 1 at dims 32..=127) while symphonia panicked.
/// `None` therefore means dangerous: dims ≥ 32 rejected outright, and any
/// power that does not fit `u32` (`checked_pow`) likewise. Dimensions 0
/// (1/0 = inf in their float root) lands in the checked-add overflow
/// below, also `None`.
fn vorbis_lookup1_values_checked(entries: u32, dimensions: u16) -> Option<u32> {
    let value = (entries as f32)
        .powf(1.0f32 / f32::from(dimensions))
        .floor() as u32;
    let dims = u32::from(dimensions);
    if dims >= 32 {
        return None;
    }
    let lo = value.checked_pow(dims)?;
    let hi = value.checked_add(1)?.checked_pow(dims)?;
    (lo <= entries && hi > entries).then_some(value)
}

/// Checked simulation of symphonia's `synthesize_codewords` canonical
/// codeword-length walk (vorbis `codebook.rs`): the `next_codeword[33]`
/// table update for every assigned length, in order. Only the PANIC
/// paths are flagged dangerous — a length ≥ 33 indexing the fixed
/// `[u32; 33]` table, and the `i == 0` case where symphonia reads
/// `next_codeword[i - 1]` (reachable by a 32-bit length arriving after
/// the tree has saturated, e.g. `[1, 1, 32]`, which escapes the
/// overspecified check `len < 32` guards). Overspecified lengths are
/// a graceful `Err` in symphonia (simulation stops there, not
/// dangerous — later lengths are never synthesized), as is an
/// underspecified tree at the end. All arithmetic is checked/wrapping
/// exactly where symphonia's release-build `u32` ops wrap, so the
/// simulation itself can never panic.
struct VorbisCodewordSim {
    next_codeword: [u32; 33],
    /// Symphonia returned its graceful overspecified `Err`: no later
    /// length is ever synthesized.
    stopped: bool,
    /// A panic path was reached (symphonia would panic, not error).
    panicked: bool,
}

impl Default for VorbisCodewordSim {
    fn default() -> Self {
        Self {
            next_codeword: [0; 33],
            stopped: false,
            panicked: false,
        }
    }
}

impl VorbisCodewordSim {
    fn push(&mut self, len: u32) {
        if self.stopped || self.panicked || len == 0 {
            return;
        }
        if len > 32 {
            self.panicked = true;
            return;
        }
        let codeword_len = len as usize;
        let codeword = self.next_codeword[codeword_len];
        if len < 32 && (codeword >> len) > 0 {
            // Overspecified: symphonia errors gracefully here.
            self.stopped = true;
            return;
        }
        for i in (0..=codeword_len).rev() {
            if self.next_codeword[i] & 1 == 1 {
                if i == 0 {
                    // `next_codeword[i - 1]` underflows in symphonia.
                    self.panicked = true;
                    return;
                }
                self.next_codeword[i] = self.next_codeword[i - 1] << 1;
                break;
            }
            match self.next_codeword[i].checked_add(1) {
                Some(next) => self.next_codeword[i] = next,
                None => {
                    self.panicked = true;
                    return;
                }
            }
        }
        let branch = self.next_codeword[codeword_len];
        for (rel, next) in self.next_codeword[codeword_len..]
            .iter_mut()
            .enumerate()
            .skip(1)
        {
            let shift = rel as u32;
            if *next == codeword.wrapping_shl(shift) {
                *next = branch.wrapping_shl(shift);
            } else {
                break;
            }
        }
    }
}

/// Whether ANY reassembled Ogg packet starting with the Vorbis setup
/// signature (`\x05vorbis`) declares dangerous codebooks, walking
/// pages sequentially (continuation packets reassembled) through the
/// whole stream — including chained streams after the first, whose
/// pages follow the first stream's EOS page. Checking only the first
/// setup packet missed a dangerous second setup packet (or one in a
/// chained stream) that symphonia would build during probing/decode.
/// Bounded by the input length and a cap on setup packets examined.
fn ogg_any_setup_packet_dangerous(bytes: &[u8], max_alloc: u64) -> bool {
    const MAX_SETUP_PACKETS: usize = 64;
    let mut pos = 0usize;
    let mut scan_budget = OggScanBudget::new(bytes.len());
    // Per-serial partial packets (see `ogg_metadata_lengths_dangerous`).
    let mut partials: std::collections::HashMap<u32, Vec<u8>> = std::collections::HashMap::new();
    // Per-serial symphonia-valid ident `(n_channels, bs0_exp, bs1_exp)`
    // from the `\x01vorbis` packet preceding each setup packet (see below).
    let mut ident_by_serial: std::collections::HashMap<u32, Option<(u32, u32, u32)>> =
        std::collections::HashMap::new();
    // Serials whose FIRST `\x01vorbis` packet has been seen: symphonia
    // consumes exactly one ident per stream, so only that first packet
    // decides the recorded ident — later ident packets on the same
    // serial are ignored even when the first was invalid (the ident
    // then stays `None` for the serial).
    let mut seen_ident_by_serial: std::collections::HashSet<u32> = std::collections::HashSet::new();
    // Serials whose previous stream ended with EOS, and serials whose
    // in-flight packet STARTED on a BOS page: a chained stream reusing
    // a serial resets the ident verdict/seen latch (see the BOS arm
    // below), so its setup packet is judged against ITS ident, not the
    // previous stream's. Mirrors `ogg_metadata_lengths_dangerous`,
    // which resets its per-serial identification state at BOS pages.
    let mut eos_by_serial: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut packet_on_bos_by_serial: std::collections::HashMap<u32, bool> =
        std::collections::HashMap::new();
    // Serials whose FIRST ident packet on the current BOS page has
    // been consumed: symphonia consumes exactly one ident (its
    // `first_packet`) per stream, so a second type-1 packet later on
    // the SAME BOS page must not re-arm the BOS reset and overwrite
    // the first ident's verdict. Cleared when a new BOS page for the
    // serial arrives (a chained stream re-arms exactly once, for its
    // own first ident).
    let mut bos_ident_consumed_by_serial: std::collections::HashSet<u32> =
        std::collections::HashSet::new();
    let mut setup_packets = 0usize;
    let mut serials_seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
    while let Some(page) = ogg_next_valid_page_budgeted(bytes, &mut pos, &mut scan_budget) {
        let serial = page.serial;
        if !serials_seen.contains(&serial) {
            if serials_seen.len() >= MAX_OGG_SERIALS {
                return true;
            }
            serials_seen.insert(serial);
        }
        let page_is_bos = page.flags & 0x02 != 0;
        if page_is_bos {
            // BOS: a new (chained) stream starts here. Drop any partial
            // packet (mirroring the metadata walker); when the previous
            // stream on this serial actually ended (EOS seen), reset
            // the ident verdict and seen latch too, before any packet
            // of the new stream is judged.
            partials.remove(&serial);
            // A new BOS page re-arms the first-ident latch for this
            // serial (chained stream), wherever the previous stream's
            // ident consumption stands.
            bos_ident_consumed_by_serial.remove(&serial);
            if eos_by_serial.remove(&serial) {
                ident_by_serial.remove(&serial);
                seen_ident_by_serial.remove(&serial);
            }
        }
        if page.flags & 0x04 != 0 {
            eos_by_serial.insert(serial);
        }
        if !page.continued {
            partials.insert(serial, Vec::new());
        }
        let mut packet = partials.remove(&serial).unwrap_or_default();
        let mut p = page.body_start;
        for &seg in &bytes[page.seg_start..page.body_start] {
            let seg = seg as usize;
            if packet.is_empty() && page_is_bos && !bos_ident_consumed_by_serial.contains(&serial) {
                packet_on_bos_by_serial.insert(serial, true);
            }
            packet.extend_from_slice(&bytes[p..p + seg]);
            p += seg;
            if seg < 255 {
                // Track the ident header (`\x01vorbis`) per serial: the
                // setup tail walk needs its channel count (mapping
                // couplings/multiplex widths) and long-block exponent
                // (floor1 rangebits bound). Only a symphonia-valid
                // ident (1..=32 channels, blocksize exps 6..=13,
                // bs0 <= bs1) is recorded — bs0_exp bounds floor1
                // rangebits when a short-block mode exists (the modes
                // walk in the setup tail knows); anything else leaves the
                // setup checks that need it skipped (symphonia rejects
                // such an ident gracefully before ever reading setup).
                // Successful-detect gate for the BOS reset below: only
                // a symphonia-VALID ident (same validity the recording
                // arm applies) may replace the previous stream's
                // tracker. A BOS ident that fails detection (truncated
                // or invalid channels/blocksize exponents) retains the
                // first mapper's verdict and seen latch, so its setup
                // packet is still judged against the retained ident
                // instead of an erased/`None` one.
                let bos_ident_valid = packet.len() >= 29
                    && (1..=32).contains(&u32::from(packet[11]))
                    && (6..=13).contains(&(packet[28] & 0x0F))
                    && (6..=13).contains(&((packet[28] >> 4) & 0x0F))
                    && (packet[28] & 0x0F) <= ((packet[28] >> 4) & 0x0F);
                if packet.starts_with(b"\x01vorbis")
                    && bos_ident_valid
                    && packet_on_bos_by_serial
                        .get(&serial)
                        .copied()
                        .unwrap_or(false)
                {
                    // This ident STARTED on a BOS page: it opens a new
                    // (chained) stream on this serial, so the previous
                    // stream's ident verdict and seen latch are reset
                    // before recording it — its setup packet must be
                    // judged against THIS ident. It also consumes this
                    // BOS page's single first-ident slot: a second
                    // ident packet later on the same page neither
                    // re-arms this reset nor overwrites the verdict
                    // (symphonia's per-stream `first_packet`).
                    ident_by_serial.remove(&serial);
                    seen_ident_by_serial.remove(&serial);
                    bos_ident_consumed_by_serial.insert(serial);
                }
                if packet.starts_with(b"\x01vorbis") && seen_ident_by_serial.insert(serial) {
                    // First ident packet for this serial only (see
                    // `seen_ident_by_serial`): a later `\x01vorbis`
                    // packet never overwrites this verdict, valid or not.
                    if packet.len() >= 29 {
                        let channels = u32::from(packet[11]);
                        let bs0_exp = u32::from(packet[28] & 0x0F);
                        let bs1_exp = u32::from((packet[28] >> 4) & 0x0F);
                        if (1..=32).contains(&channels)
                            && (6..=13).contains(&bs0_exp)
                            && (6..=13).contains(&bs1_exp)
                            && bs0_exp <= bs1_exp
                        {
                            ident_by_serial.insert(serial, Some((channels, bs0_exp, bs1_exp)));
                        } else {
                            ident_by_serial.insert(serial, None);
                        }
                    } else {
                        ident_by_serial.insert(serial, None);
                    }
                }
                if packet.starts_with(b"\x05vorbis") {
                    setup_packets += 1;
                    let ident = ident_by_serial.get(&serial).copied().flatten();
                    if setup_packets > MAX_SETUP_PACKETS
                        || vorbis_setup_packet_codebooks_dangerous(&packet, max_alloc, ident)
                    {
                        return true;
                    }
                }
                packet_on_bos_by_serial.remove(&serial);
                packet.clear();
            }
        }
        partials.insert(serial, packet);
    }
    // Budget exhaustion is not a clean end-of-stream: unscanned pages
    // may carry a dangerous setup packet — fail closed.
    scan_budget.exhausted
}

/// Whether a Vorbis setup header's codebooks would make symphonia
/// panic or allocate unboundedly inside `codecs.make()` (and in the
/// Ogg mapper's own setup skip during probing):
/// - dimensions == 0 for ANY lookup type: lookup-1's float root +
///   `pow` asserts panic, and lookup-0/2 zero-dimension books hit
///   `chunks_exact_mut(0)` / zero-step panics in the residue decoders;
/// - entries == 0 for ANY lookup type: an empty codebook breaks
///   symphonia's setup/build paths (value roots, builder vecs, LUT);
/// - lookup type 1 whose float root fails those asserts in checked
///   arithmetic;
/// - total codebook allocations (the f32 VQ lookup tables at
///   entries*dimensions*4 bytes, plus per-entry codeword/value vecs,
///   the transient multiplicands and builder inputs) over `max_alloc`
///   (the decoded-sound budget) — e.g. 16.7M entries x 31 dimensions
///   is ~2 GiB of f32 before any packet is decoded;
/// - codeword lengths whose canonical `synthesize_codewords` walk
///   reaches a panic path (a 32-bit length after the tree saturates
///   drives the `i == 0` `next_codeword[i - 1]` underflow; lengths
///   ≥ 33 index the fixed table out of bounds) — simulated checked
///   over every assigned length in both packings;
/// - a residue setup whose classbook or used VQ book index is out of
///   range (symphonia indexes the classbook unchecked on decode).
///
/// The setup parse is bounded by the reassembled packet's own bits:
/// codeword-length walks consume at least one bit per step (sparse)
/// or per ordered-length round (capped), and a packet that runs out
/// of bits is simply not dangerous (symphonia errors gracefully on
/// the truncation before reaching the allocation/assert).
fn vorbis_setup_codebooks_dangerous(bytes: &[u8], max_alloc: u64) -> bool {
    let start = id3_stripped_start(bytes);
    if start >= bytes.len() {
        return false;
    }
    let slice = &bytes[start..];
    let ogg = if slice.starts_with(b"OggS") {
        slice
    } else {
        match probe_window_marker(slice, PROBE_SEARCH_LIMIT) {
            Some((offset, ProbeKind::Ogg)) => &slice[offset..],
            _ => return false,
        }
    };
    ogg_any_setup_packet_dangerous(ogg, max_alloc)
}

/// Whether ONE Vorbis setup packet's codebooks are dangerous (see
/// [`vorbis_setup_codebooks_dangerous`]): checks every codebook's
/// lookup-1 root and the summed allocation estimate.
fn vorbis_setup_packet_codebooks_dangerous(
    packet: &[u8],
    max_alloc: u64,
    ident: Option<(u32, u32, u32)>,
) -> bool {
    let mut br = LsbBitReader {
        data: &packet[7..],
        pos: 0,
    };
    let Some(count) = br.read_bits(8).map(|v| v + 1) else {
        return false;
    };
    let mut estimated: u64 = 0;
    // Total assigned (nonzero-length) codeword entries walked across
    // EVERY codebook in this packet. The ordered packing can assign
    // up to ~2^24 entries from a single round's count word, and the
    // checked `synthesize_codewords` simulation pays a table walk
    // per assigned entry — without a packet-wide budget, a few KB
    // of crafted setup header (256 codebooks × 16M claimed entries)
    // would force billions of simulation steps in validation
    // before symphonia's own allocation charges even apply. Real
    // setup packets assign far fewer entries in total.
    const MAX_ASSIGNED_CODEWORD_ENTRIES: u64 = 1 << 20;
    let mut assigned_total: u64 = 0;
    // Entries per codebook, retained for the floor1 multiplier gate
    // in the tail walk (a subbook's max scalar is its entries - 1).
    let mut codebook_entries: Vec<u32> = Vec::new();
    for _ in 0..count {
        let Some(sync) = br.read_bits(24) else {
            return false;
        };
        if sync != 0x564342 {
            return false;
        }
        let (Some(dimensions), Some(entries), Some(ordered)) =
            (br.read_bits(16), br.read_bits(24), br.read_bits(1))
        else {
            return false;
        };
        let dimensions = dimensions as u16;
        // A codebook with zero entries is dangerous for EVERY lookup
        // type: symphonia's setup/build paths assume at least one entry
        // (lookup-1 value roots, builder vecs and the Huffman LUT all
        // break down or panic on an empty book), so reject it here
        // before any lookup-specific handling.
        if entries == 0 {
            return true;
        }
        codebook_entries.push(entries);
        // Walk the codeword-length list exactly as the spec packs it,
        // simulating symphonia's `synthesize_codewords` over every
        // assigned length (checked; see `VorbisCodewordSim`): dense
        // lengths are read value-by-value instead of skipped so the
        // simulation sees them. The panic verdict is applied only
        // after the FULL list has been read — symphonia synthesizes
        // only then, so a truncated list errors gracefully first.
        let mut codeword_sim = VorbisCodewordSim::default();
        // Present (nonzero-length) codewords and the maximum assigned
        // length, for the Huffman LUT charge below: symphonia's LUT
        // is built in 8-bit blocks along codeword paths, so its size
        // follows the block/prefix structure, not just `entries`.
        let mut present_count: u64 = 0;
        let mut max_code_len: u32 = 0;
        if ordered == 0 {
            let Some(sparse) = br.read_bits(1) else {
                return false;
            };
            if sparse == 1 {
                for _ in 0..entries {
                    let Some(present) = br.read_bits(1) else {
                        return false;
                    };
                    if present == 1 {
                        let Some(code_len) = br.read_bits(5) else {
                            return false;
                        };
                        assigned_total += 1;
                        if assigned_total > MAX_ASSIGNED_CODEWORD_ENTRIES {
                            return true;
                        }
                        codeword_sim.push(code_len + 1);
                        present_count += 1;
                        max_code_len = max_code_len.max(code_len + 1);
                    } else {
                        codeword_sim.push(0);
                    }
                }
            } else {
                for _ in 0..entries {
                    let Some(code_len) = br.read_bits(5) else {
                        return false;
                    };
                    assigned_total += 1;
                    if assigned_total > MAX_ASSIGNED_CODEWORD_ENTRIES {
                        return true;
                    }
                    codeword_sim.push(code_len + 1);
                    present_count += 1;
                    max_code_len = max_code_len.max(code_len + 1);
                }
            }
        } else {
            // Length-ordered: first length, then per-length entry counts
            // until `entries` is covered. Track the CURRENT length:
            // symphonia starts at first+1 and increments it every round,
            // assigning that length to the round's entries — an assigned
            // length >= 33 indexes its fixed `[u32; 33]` codeword table
            // out of bounds (panic), so reject it as dangerous here.
            // (Rounds assigning zero entries assign no length and cannot
            // panic in symphonia; only an actual assignment is checked.)
            let Some(mut cur_len) = br.read_bits(5).map(|v| v + 1) else {
                return false;
            };
            let mut cur_entry = 0u32;
            let mut rounds = 0usize;
            loop {
                rounds += 1;
                if rounds > (1 << 20) {
                    return true;
                }
                let num_bits = if entries > cur_entry {
                    vorbis_ilog(entries - cur_entry)
                } else {
                    0
                };
                let Some(num) = br.read_bits(num_bits) else {
                    return false;
                };
                if num > 0 && cur_len >= 33 {
                    return true;
                }
                // Charge the whole round before simulating any of
                // it: one round can claim up to ~16M assignments.
                assigned_total = assigned_total.saturating_add(u64::from(num));
                if assigned_total > MAX_ASSIGNED_CODEWORD_ENTRIES {
                    return true;
                }
                for _ in 0..num {
                    codeword_sim.push(cur_len);
                    present_count += 1;
                    max_code_len = max_code_len.max(cur_len);
                }
                cur_len = cur_len.saturating_add(1);
                cur_entry += num;
                if cur_entry > entries {
                    return false;
                }
                if cur_entry == entries {
                    break;
                }
            }
        }
        // The full length list was read: a simulated panic path
        // (`i == 0` underflow / table-overflow) is dangerous now.
        if codeword_sim.panicked {
            return true;
        }
        // All-zero lengths: every entry was packed with length 0, so
        // no codeword is present at all (sparse flag set, every
        // present bit clear). A codebook with entries but zero
        // present codewords has no valid Huffman tree for symphonia
        // to build — reject it as dangerous rather than charging it
        // a zero-size LUT below.
        if present_count == 0 && entries > 0 {
            return true;
        }
        // Every codebook retains per-entry vecs (codeword lengths +
        // builder values, ~5 B/entry) AND the Huffman decoding LUT
        // symphonia builds for it (`Codebook<Entry32x32>` table entries
        // at 8 B). The LUT is built for lookup-0 codebooks too (they
        // have no VQ table to inflate the estimate), so charge it for
        // every codebook here plus the VQ table below when present.
        //
        // LUT size model (vendored symphonia `CodebookBuilder` with
        // `bits_per_read(8)`): the table is built in blocks of at most
        // 8 bits along each codeword path — a block for the root and
        // one per distinct 8/16/24-bit prefix of the present
        // codewords — each block contributing `2^width` entries
        // (width 8 for internal blocks, the remaining 1..=8 bits for
        // the final level), plus one root jump entry. Distinct
        // prefixes at a level are at most
        // `min(present_count, 256^level)`, giving a sound upper bound
        // that follows the block structure instead of a flat
        // per-entry rate (a few entries at length 32 still expand
        // several 256-entry blocks; a flat 2^max_len table would
        // wildly overcharge the blocked layout symphonia uses).
        let lut_bytes = if max_code_len == 0 {
            0
        } else {
            let levels = max_code_len.div_ceil(8);
            let mut lut_entries: u64 = 1; // root jump entry
            for level in 0..levels {
                let prefix_cap: u64 = 1u64 << (8 * level.min(7));
                let blocks = present_count.min(prefix_cap).max(1);
                let width = if level + 1 < levels {
                    8
                } else {
                    max_code_len - 8 * (levels - 1)
                };
                lut_entries = lut_entries.saturating_add(blocks.saturating_mul(1u64 << width));
            }
            lut_entries.saturating_mul(8)
        };
        // Retained per-entry vecs (~5 B/entry) PLUS the transient
        // builder vecs that coexist with them while symphonia builds
        // the codebook (codewords + values, two Vec<u32> = 8 B/entry)
        // — charged for EVERY codebook, lookup 0 included: the
        // builder runs before the lookup type is consulted, so its
        // peak is not lookup-1/2-only.
        estimated = estimated
            .saturating_add(u64::from(entries).saturating_mul(5))
            .saturating_add(u64::from(entries).saturating_mul(8))
            .saturating_add(lut_bytes);
        if estimated > max_alloc {
            return true;
        }
        let Some(lookup_type) = br.read_bits(4) else {
            return false;
        };
        match lookup_type & 0xF {
            0 => {
                // Dimensions 0 is rejected for EVERY lookup type:
                // a zero-dimension codebook divides/chunks by its
                // dimension in symphonia's residue decoders
                // (`chunks_exact_mut(0)`, zero-step iterators).
                if dimensions == 0 {
                    return true;
                }
            }
            1 | 2 => {
                if dimensions == 0 {
                    return true;
                }
                if br.read_bits(32).is_none() || br.read_bits(32).is_none() {
                    return false;
                }
                let Some(value_bits) = br.read_bits(4).map(|v| v + 1) else {
                    return false;
                };
                if br.read_bits(1).is_none() {
                    return false;
                }
                let lookup_values: u64 = if lookup_type == 1 {
                    // Dimensions 0 with entries reaches symphonia's
                    // asserting float root; any root whose asserts
                    // fail in checked arithmetic is equally fatal.
                    match vorbis_lookup1_values_checked(entries, dimensions) {
                        Some(v) => u64::from(v),
                        None => return true,
                    }
                } else {
                    u64::from(entries) * u64::from(dimensions)
                };
                // The f32 VQ lookup table (`entries * dimensions`
                // floats) is allocated wholesale once the
                // multiplicands are read.
                estimated = estimated.saturating_add(
                    u64::from(entries)
                        .saturating_mul(u64::from(dimensions))
                        .saturating_mul(4),
                );
                // Transient multiplicands Vec<u16> (2 B per lookup
                // value; for lookup type 2 that is
                // 2*entries*dimensions) coexists with the VQ table
                // while it is unpacked: charge it on top of the
                // retained estimate plus the builder-vec transient
                // charged for every codebook above.
                estimated = estimated.saturating_add(lookup_values.saturating_mul(2));
                if estimated > max_alloc {
                    return true;
                }
                if br
                    .skip_bits(lookup_values.saturating_mul(u64::from(value_bits)))
                    .is_none()
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    // Codebooks parsed within budget: continue into the time-domain
    // transforms, floors and residues to bounds-check the residue
    // codebook indices symphonia indexes unchecked at decode time.
    vorbis_setup_tail_dangerous(&mut br, count, ident, &codebook_entries)
}

/// Parses the setup sections after the codebooks (time-domain
/// transforms, floors, residues) mirroring symphonia's setup walk
/// bit-for-bit, and reports whether any RESIDUE codebook index is
/// out of range: the residue `classbook` (indexed as
/// `codebooks[classbook]` on the first audio packet) and every used
/// VQ `books[]` entry. Symphonia bounds-checks VQ books at setup but
/// never the classbook, so a classbook >= the codebook count is an
/// out-of-bounds panic on first decode. Truncated packets and shapes
/// symphonia rejects gracefully at setup (invalid floor/residue
/// types) simply stop the walk (not dangerous): symphonia errors
/// before any indexing in those cases.
fn vorbis_setup_tail_dangerous(
    br: &mut LsbBitReader<'_>,
    codebook_count: u32,
    ident: Option<(u32, u32, u32)>,
    codebook_entries: &[u32],
) -> bool {
    // Time-domain transforms: 6-bit count + 1, 16 bits each.
    let Some(count) = br.read_bits(6).map(|v| v + 1) else {
        return false;
    };
    for _ in 0..count {
        if br.skip_bits(16).is_none() {
            return false;
        }
    }
    // Floors: 6-bit count + 1, then per-type fields.
    let Some(count) = br.read_bits(6).map(|v| v + 1) else {
        return false;
    };
    let floor_count = count;
    // Largest floor1 `rangebits` seen (the implicit x endpoint is
    // `1 << rangebits`): checked against the SMALLEST block size any
    // mode can select once the modes walk below has run — a short-block
    // mode synthesizes floor1 into the `(1 << bs0_exp) >> 1` buffer, so
    // `rangebits >= bs0_exp` panics `render_line` there even when it
    // fits the long-block buffer (`rangebits < bs1_exp`).
    let mut max_floor1_rangebits: Option<u32> = None;
    for _ in 0..count {
        let Some(floor_type) = br.read_bits(16) else {
            return false;
        };
        match floor_type {
            0 => {
                // order(8) rate(16) bark_map_size(16) amplitude_bits(6)
                // amplitude_offset(8), number_of_books(4)+1, books(8 ea).
                if br.skip_bits(8 + 16 + 16 + 6 + 8).is_none() {
                    return false;
                }
                let Some(n_books) = br.read_bits(4).map(|v| v + 1) else {
                    return false;
                };
                for _ in 0..n_books {
                    let Some(book) = br.read_bits(8) else {
                        return false;
                    };
                    if book >= codebook_count {
                        return true;
                    }
                }
                // With 16 books the audio-packet floor0 index is read in
                // ilog(16) = 5 bits, so a crafted packet can carry an
                // index of 16..31 past the 16-entry book list symphonia
                // indexes unchecked (`floor0_book_list[floor_book_idx]`)
                // — an out-of-bounds panic. Reject that setup here.
                if n_books >= 16 {
                    return true;
                }
            }
            1 => {
                let Some(partitions) = br.read_bits(5) else {
                    return false;
                };
                let mut class_dims = [0u32; 16];
                let mut partition_classes = [0u32; 32];
                // Largest scalar any USED floor1 subbook can produce
                // (its entry count - 1: `read_scalar` returns the
                // decoded entry index). Checked against the floor1
                // multiplier below.
                let mut max_subbook_scalar: u32 = 0;
                if partitions > 0 {
                    let mut max_class = 0u32;
                    for slot in partition_classes.iter_mut().take(partitions as usize) {
                        let Some(class) = br.read_bits(4) else {
                            return false;
                        };
                        *slot = class;
                        max_class = max_class.max(class);
                    }
                    for class_dims_slot in class_dims.iter_mut().take(max_class as usize + 1) {
                        let Some(dims) = br.read_bits(3).map(|v| v + 1) else {
                            return false;
                        };
                        *class_dims_slot = dims;
                        let Some(subclass_bits) = br.read_bits(2) else {
                            return false;
                        };
                        if subclass_bits != 0 && br.read_bits(8).is_none() {
                            return false; // masterbook
                        }
                        for _ in 0..(1u32 << subclass_bits) {
                            let Some(book) = br.read_bits(8) else {
                                return false;
                            };
                            // Stored 0 = unused slot; stored k > 0
                            // uses codebook k-1 (symphonia). An
                            // out-of-range index is rejected by
                            // symphonia's setup parse gracefully, so
                            // it never reaches decode: exclude it.
                            if book > 0 {
                                if let Some(&entries) = codebook_entries.get((book - 1) as usize) {
                                    max_subbook_scalar =
                                        max_subbook_scalar.max(entries.saturating_sub(1));
                                }
                            }
                        }
                    }
                }
                // multiplier(2), then rangebits(4) x-values follow.
                let Some(multiplier) = br.read_bits(2).map(|v| v + 1) else {
                    return false;
                };
                // Floor1 synthesis indexes its 256-entry inverse-dB
                // table with `floor_final_y * multiplier` (vendored
                // symphonia `render_line`): a subbook scalar at or
                // above the fold room escapes the nominal
                // [0, range) band by up to the scalar itself, so
                // `max_scalar * multiplier >= 256` can index past
                // the table (or below 0) and panic. Reject such
                // setups here (the masterbook only selects the
                // subclass via a mask, so its range does not count).
                //
                // The first two Y values are NOT subbook scalars and
                // are not folded: symphonia reads them raw in
                // `ilog(range - 1)` bits (`range` per multiplier:
                // 256/128/86/64 for multiplier 1..=4), so the largest
                // encodable first-two Y is `2^ilog(range-1) - 1`
                // (255/127/127/63) — for multiplier 3 that reaches
                // 127 * 3 = 381, past the 256-entry table. Gate it
                // here too, so a floor1 with no used subbooks at all
                // (max_subbook_scalar == 0) cannot smuggle it past.
                let first_y_range = match multiplier {
                    1 => 256,
                    2 => 128,
                    3 => 86,
                    _ => 64,
                };
                let max_first_y = (1u32 << vorbis_ilog(first_y_range - 1)).saturating_sub(1);
                if max_subbook_scalar.saturating_mul(multiplier) >= 256
                    || max_first_y.saturating_mul(multiplier) >= 256
                {
                    return true;
                }
                let Some(rangebits) = br.read_bits(4) else {
                    return false;
                };
                // Rangebits vs the long-block floor buffer: symphonia
                // allocates each channel's floor buffer at
                // `(1 << bs1_exp) >> 1` entries and its floor1 synthesis
                // indexes it by x-list values, so the endpoint
                // `1 << rangebits` must fit that buffer — i.e.
                // `rangebits < bs1_exp` — or synthesis panics indexing
                // past the buffer. (Ident-validated bs1_exp only; with
                // no valid ident symphonia rejects the stream before
                // setup, so there is nothing to bound against.) The
                // tighter short-block bound (`rangebits < bs0_exp` when
                // any mode uses short blocks) is applied after the
                // modes walk, which is the first point short-block usage
                // is known — see `max_floor1_rangebits`.
                max_floor1_rangebits = Some(max_floor1_rangebits.unwrap_or(0).max(rangebits));
                if let Some((_, _, bs1_exp)) = ident {
                    if rangebits >= bs1_exp {
                        return true;
                    }
                }
                // Read the x values and reject duplicates INCLUDING the
                // implicit endpoints 0 and 1<<rangebits: symphonia's own
                // uniqueness set starts empty (endpoints unchecked), and
                // a duplicated endpoint makes its line renderer divide
                // by a zero x-delta (adjacent equal-x segments) — a
                // panic. The Vorbis x list is unique by construction.
                let mut seen_x: Vec<u32> = vec![0, 1u32 << rangebits];
                for &class in &partition_classes[..partitions as usize] {
                    for _ in 0..class_dims[class as usize] {
                        let Some(x) = br.read_bits(rangebits) else {
                            return false;
                        };
                        if seen_x.contains(&x) {
                            return true;
                        }
                        seen_x.push(x);
                    }
                }
            }
            _ => return false,
        }
    }
    // Residues: 6-bit count + 1.
    let Some(count) = br.read_bits(6).map(|v| v + 1) else {
        return false;
    };
    let residue_count = count;
    // Residue types by index, for the type-2/submap channel-set
    // cross-check in the mappings walk below.
    let mut residue_types: Vec<u32> = Vec::new();
    for _ in 0..count {
        let Some(residue_type) = br.read_bits(16) else {
            return false;
        };
        residue_types.push(residue_type);
        if residue_type > 2 {
            return false;
        }
        // begin(24) end(24) partition_size(24), classifications(6)+1,
        // classbook(8).
        if br.skip_bits(24 + 24 + 24).is_none() {
            return false;
        }
        let Some(classifications) = br.read_bits(6).map(|v| v + 1) else {
            return false;
        };
        let Some(classbook) = br.read_bits(8) else {
            return false;
        };
        if classbook >= codebook_count {
            return true;
        }
        // Per-classification used-book masks: low(3), flag(1) +
        // high(5) when set.
        let mut masks = [0u32; 64];
        for slot in masks.iter_mut().take(classifications as usize) {
            let Some(low) = br.read_bits(3) else {
                return false;
            };
            let Some(flag) = br.read_bits(1) else {
                return false;
            };
            let high = if flag == 1 {
                let Some(high) = br.read_bits(5) else {
                    return false;
                };
                high
            } else {
                0
            };
            *slot = (high << 3) | low;
        }
        // One 8-bit VQ book index per used (classification, pass).
        for &mask in &masks[..classifications as usize] {
            for pass in 0..8 {
                if mask & (1 << pass) != 0 {
                    let Some(book) = br.read_bits(8) else {
                        return false;
                    };
                    if book == 0 || book >= codebook_count {
                        return true;
                    }
                }
            }
        }
    }
    // Mappings + modes (mirroring symphonia's setup walk bit-for-bit):
    // these need the ident channel count (coupling/multiplex bit
    // widths are channel-derived), so without a valid ident the walk
    // stops here exactly as before. Index bounds symphonia enforces
    // at setup are re-checked fail-closed: submap multiplex values,
    // per-submap floor/residue indices, coupling channel pairs, and
    // mode mapping numbers must all be in range — a setup violating
    // them never reaches decode in symphonia either, and rejecting it
    // pre-probe keeps every downstream index provably in bounds.
    // Shapes symphonia rejects gracefully for non-index reasons
    // (mapping type, reserved bits, window/transform types) simply
    // stop the walk, like every other graceful shape above.
    let Some((audio_channels, _bs0_exp, _bs1_exp)) = ident else {
        return false;
    };
    if audio_channels == 0 {
        return false;
    }
    let Some(mapping_count) = br.read_bits(6).map(|v| v + 1) else {
        return false;
    };
    for _ in 0..mapping_count {
        let Some(mapping_type) = br.read_bits(16) else {
            return false;
        };
        if mapping_type != 0 {
            return false;
        }
        let Some(submaps_flag) = br.read_bits(1) else {
            return false;
        };
        let num_submaps = if submaps_flag == 1 {
            let Some(s) = br.read_bits(4) else {
                return false;
            };
            s + 1
        } else {
            1
        };
        let Some(couplings_flag) = br.read_bits(1) else {
            return false;
        };
        if couplings_flag == 1 {
            let Some(steps) = br.read_bits(8).map(|v| v + 1) else {
                return false;
            };
            let max_ch = audio_channels - 1;
            let coupling_bits = vorbis_ilog(max_ch);
            for _ in 0..steps {
                let Some(magnitude_ch) = br.read_bits(coupling_bits) else {
                    return false;
                };
                let Some(angle_ch) = br.read_bits(coupling_bits) else {
                    return false;
                };
                if magnitude_ch == angle_ch || magnitude_ch > max_ch || angle_ch > max_ch {
                    return true;
                }
            }
        }
        let Some(reserved) = br.read_bits(2) else {
            return false;
        };
        if reserved != 0 {
            return false;
        }
        let mut mux_by_channel = vec![0u32; audio_channels as usize];
        if num_submaps > 1 {
            for mux_slot in mux_by_channel.iter_mut() {
                let Some(mux) = br.read_bits(4) else {
                    return false;
                };
                if mux >= num_submaps {
                    return true;
                }
                *mux_slot = mux;
            }
        }
        let mut submap_residues: Vec<u32> = Vec::new();
        for _ in 0..num_submaps {
            if br.skip_bits(8).is_none() {
                return false;
            }
            let Some(floor) = br.read_bits(8) else {
                return false;
            };
            if floor >= floor_count {
                return true;
            }
            let Some(residue) = br.read_bits(8) else {
                return false;
            };
            if residue >= residue_count {
                return true;
            }
            submap_residues.push(residue);
        }
        // Residue-type-2 vs submap channel-set cross-check: symphonia
        // deinterleaves a type-2 residue's single interleaved buffer
        // back into channels with a special two-channel fast path —
        // for a set {a, b} it splits the channel slice at `a` and then
        // at `b` and takes element 0 of each piece, which lands on the
        // WRONG channel unless a == 0, and panics (split/index out of
        // bounds) when a + b >= n_channels. Any other set size takes
        // the generic branch, which indexes channels directly and is
        // safe for every set. So a type-2 submap with exactly two
        // channels {a, b} where a > 0 or a + b >= n_channels is refused
        // here; sets of any other size (including 0/1) are fine, and
        // {0, b} deinterleaves correctly for every b < n.
        for (submap_idx, &residue_idx) in submap_residues.iter().enumerate() {
            if residue_types.get(residue_idx as usize).copied() == Some(2) {
                let set: Vec<u32> = mux_by_channel
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| **m == submap_idx as u32)
                    .map(|(ch, _)| ch as u32)
                    .collect();
                if set.len() == 2 && (set[0] > 0 || set[0] + set[1] >= audio_channels) {
                    return true;
                }
            }
        }
    }
    // Modes: 6-bit count + 1; per mode blockflag(1), window(16),
    // transform(16), mapping(8).
    let Some(mode_count) = br.read_bits(6).map(|v| v + 1) else {
        return false;
    };
    let mut any_short_block_mode = false;
    for _ in 0..mode_count {
        let Some(blockflag) = br.read_bits(1) else {
            return false;
        };
        if blockflag == 0 {
            any_short_block_mode = true;
        }
        let Some(window_type) = br.read_bits(16) else {
            return false;
        };
        let Some(transform_type) = br.read_bits(16) else {
            return false;
        };
        let Some(mapping) = br.read_bits(8) else {
            return false;
        };
        if window_type != 0 || transform_type != 0 {
            return false;
        }
        if mapping >= mapping_count {
            return true;
        }
    }
    // Short-block floor1 bound, now that mode blockflags are known: the
    // endpoint `1 << rangebits` must fit the SMALLEST used block's floor
    // buffer — `(1 << bs0_exp) >> 1` when any mode selects short blocks —
    // i.e. `rangebits < bs0_exp`, or floor1 synthesis in the short
    // buffer indexes past its end (`render_line` panic). With only
    // long-block modes the bs1 bound applied in the floors walk is the
    // only bound. (Graceful-stop returns above never reach here, matching
    // symphonia rejecting such setups before any packet decodes.)
    if any_short_block_mode {
        if let Some((_, bs0_exp, _)) = ident {
            if max_floor1_rangebits.is_some_and(|rangebits| rangebits >= bs0_exp) {
                return true;
            }
        }
    }
    false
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

/// STREAMINFO fields symphonia's `strict_frame_header_check` compares
/// frame headers against (parsed like `StreamInfo::read`).
struct FlacStreamInfoStrict {
    sample_rate: u64,
    channels: u32,
    bits_per_sample: u64,
    block_len_min: u64,
    block_len_max: u64,
}

/// The first STREAMINFO block's strict-check fields, or `None` when
/// there is none usable — the demuxer errors on a missing/invalid
/// STREAMINFO before any packet exists, so the clamp check below has
/// no fragment boundary to reason about then.
fn flac_streaminfo_strict_params(slice: &[u8]) -> Option<FlacStreamInfoStrict> {
    let mut pos = 4usize;
    loop {
        let header = slice.get(pos..pos + 4)?;
        let is_last = header[0] & 0x80 != 0;
        let block_type = header[0] & 0x7F;
        let block_len = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        let data = slice.get(pos + 4..pos + 4 + block_len)?;
        if block_type == 0 {
            if block_len != 34 {
                return None;
            }
            let block_len_min = u64::from(u16::from_be_bytes([data[0], data[1]]));
            let block_len_max = u64::from(u16::from_be_bytes([data[2], data[3]]));
            if block_len_min < 16 || block_len_max < 16 || block_len_max < block_len_min {
                return None;
            }
            let frame_min = u32::from_be_bytes([0, data[4], data[5], data[6]]);
            let frame_max = u32::from_be_bytes([0, data[7], data[8], data[9]]);
            if frame_min > 0 && frame_max > 0 && frame_max < frame_min {
                return None;
            }
            // Sample rate (20 bits), channels-1 (3), bits-per-sample-1
            // (5) packed at bytes 10..18, mirroring `StreamInfo::read`.
            let word = u64::from_be_bytes(data[10..18].try_into().ok()?);
            let sample_rate = (word >> 44) & 0xF_FFFF;
            if !(1..=655_350).contains(&sample_rate) {
                return None;
            }
            let bits_per_sample = ((word >> 36) & 0x1F) + 1;
            if !(4..=32).contains(&bits_per_sample) {
                return None;
            }
            return Some(FlacStreamInfoStrict {
                sample_rate,
                channels: (((word >> 41) & 0x7) + 1) as u32,
                bits_per_sample,
                block_len_min,
                block_len_max,
            });
        }
        if is_last {
            return None;
        }
        pos = pos.saturating_add(4).saturating_add(block_len);
    }
}

/// Whether `info` could pass symphonia's `strict_frame_header_check`
/// against `si` (the fragment-boundary test `try_read_fragment`
/// applies): explicit header rate/bits must equal STREAMINFO's,
/// channel count must match, block samples must fit the declared
/// maximum, and the blocking strategy must match the stream's
/// fixed/variable shape. Monotonicity against the last built packet
/// is not reproduced (the previous packet's sequence is not known
/// here), so a header that would fail only there still counts as a
/// possible boundary — the safe direction for the gate below.
fn flac_header_strict_matches(info: &FlacFrameHeaderInfo, si: &FlacStreamInfoStrict) -> bool {
    info.sample_rate.is_none_or(|rate| rate == si.sample_rate)
        && info
            .bits_per_sample
            .is_none_or(|bps| bps == si.bits_per_sample)
        && info.channels == si.channels
        && info.samples <= si.block_len_max
        && info.variable_blocksize != (si.block_len_min == si.block_len_max)
}

/// Native-FLAC fragment pre-validation for the slice starting at
/// `fLaC`: symphonia's FLAC demuxer (`PacketBuilder::try_build`)
/// calls `Fragment::parse_header().unwrap()` on packet-start
/// fragments — a fragment SHORTER than its own frame header (the
/// next sync boundary landed inside the header bytes, or EOF cut
/// the header off) panics there, and the CRC-16 footer match that
/// gates the call is attacker-controlled bytes, so any such
/// truncated/overlapping fragment shape must be refused BEFORE
/// the probe/demuxer ever runs. Scans the frame region (after the
/// metadata blocks) for CRC-valid frame headers: the first
/// fragment must start with a parseable header at the region
/// start, no header may start inside another header's bytes
/// (overlap), every header must fit in the remaining stream
/// (truncation), and no strict-valid boundary may follow a fragment
/// shorter than 16 bytes unless every seek-back-clamped landing
/// inside that boundary's header still parses as a header within
/// the fragment that would start there (see the clamp check at the
/// end of the scan). Valid streams (frame headers at frame starts,
/// headers >=6 bytes, next frame after the whole frame) pass;
/// false syncs in compressed data that pass the header CRC-8 only
/// over-count toward a rejection that needs a second CRC-valid
/// sync inside ~15 bytes — the same exposure `flac_scanned_samples`
/// already accepts for its bound.
fn flac_fragments_dangerous_in_slice(slice: &[u8]) -> bool {
    if !slice.starts_with(b"fLaC") {
        return false;
    }
    let start = flac_frames_start(slice);
    if start >= slice.len() {
        return false;
    }
    let mut prev: Option<(usize, usize)> = None;
    let mut seen_any = false;
    let mut headers: Vec<usize> = Vec::new();
    for pos in start..slice.len().saturating_sub(1) {
        if slice[pos] != 0xFF || slice[pos + 1] & 0xFC != 0xF8 {
            continue;
        }
        let Some(info) = flac_frame_header_info(slice, pos) else {
            continue;
        };
        headers.push(pos);
        if !seen_any {
            seen_any = true;
            // The first fragment starts at the region start whether
            // or not a header parses there; a packet built from it
            // calls `parse_header` on those bytes (`unwrap`).
            if pos != start {
                return true;
            }
        }
        if let Some((prev_pos, prev_len)) = prev {
            if pos < prev_pos + prev_len {
                // Overlapping fragments: this header starts inside
                // the previous header, so the previous fragment is
                // shorter than its own header when the next sync
                // boundary truncates it.
                return true;
            }
        }
        if pos + info.header_len > slice.len() {
            return true;
        }
        prev = Some((pos, info.header_len));
    }
    // No parseable header anywhere in a non-empty frame region:
    // the first fragment's zero/invalid header is what
    // `parse_header().unwrap()` would meet.
    if !seen_any {
        return true;
    }
    // Seek-back clamp: `try_read_fragment` ends each fragment by
    // `seek_buffered_rev(end - size)` back to the next strict-valid
    // header, but that seek clamps to the bytes the reader still
    // holds buffered (`SeekBuffered` clamps the backward delta to
    // `read_buffer_len`, at least 32 KiB of a fully-wrapped 64 KiB
    // ring; the initial read is at most the 32768-byte average clamp
    // + 16). With a maximal average the overshoot past the intended
    // boundary is at most 15 bytes, so a fragment whose length is
    // under 16 can leave the NEXT fragment starting mid-header (or
    // in the following payload) instead of at the boundary header —
    // and `parse_header().unwrap()` then panics when that fragment's
    // attacker-controlled CRC-16 footer matches. Such a clamped
    // start is safe only if a parseable header actually sits there
    // AND fits inside the fragment that would start there (which
    // ends at the following boundary); anything else is dangerous.
    // Boundaries are the headers passing the strict check against
    // STREAMINFO (the test the demuxer applies when it picks them).
    if let Some(si) = flac_streaminfo_strict_params(slice) {
        let boundaries: Vec<usize> = headers
            .iter()
            .copied()
            .filter(|&pos| {
                flac_frame_header_info(slice, pos)
                    .is_some_and(|info| flac_header_strict_matches(&info, &si))
            })
            .collect();
        for pair in boundaries.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let gap = b - a;
            if gap >= 16 {
                continue;
            }
            // The fragment that would start at the clamped landing
            // ends at the next boundary after `b` (or at EOF).
            let frag_end = boundaries
                .iter()
                .copied()
                .find(|&p| p > b)
                .unwrap_or(slice.len());
            for k in 1..=(16 - gap) {
                let landing = b + k;
                let parses = landing < frag_end
                    && flac_frame_header_info(slice, landing)
                        .is_some_and(|info| landing + info.header_len <= frag_end);
                if !parses {
                    return true;
                }
            }
        }
    }
    false
}

/// Whole-file dispatch mirroring `metadata_lengths_dangerous`'s
/// FLAC recognition (ID3-stripped start, then the `fLaC` marker at
/// offset 0 or within the probe search window).
fn flac_fragments_dangerous(bytes: &[u8]) -> bool {
    let start = id3_stripped_start(bytes);
    if start >= bytes.len() {
        return false;
    }
    let slice = &bytes[start..];
    if slice.starts_with(b"fLaC") {
        return flac_fragments_dangerous_in_slice(slice);
    }
    match probe_window_marker(slice, PROBE_SEARCH_LIMIT) {
        Some((offset, ProbeKind::Flac)) => flac_fragments_dangerous_in_slice(&slice[offset..]),
        _ => false,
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
    let (scanned, _has_explicit_rate) = flac_scanned_samples(bytes);
    // Zero effective rate fails the pre-bound: symphonia derives its
    // TimeBase from a STREAMINFO rate wherever that block sits, and a
    // rate-0 STREAMINFO would panic it even when frame headers carry
    // explicit rates of their own — so ANY rate-0 STREAMINFO block
    // fails closed here (`decode_sound_capped` rejects it too, but the
    // pre-bound must not admit it in the first place).
    if flac_streaminfo_rates(bytes, 4)
        .iter()
        .any(|&rate| rate == 0)
    {
        return None;
    }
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
    // Per-serial stream state: sample rate, granule maximum, packet
    // count and ident blocksize floor are properties of ONE logical
    // stream. Chained streams (a BOS page, possibly reusing a
    // serial) each carry their own ident header, so the first
    // stream's rate/blocksize must never govern later streams'
    // packets — a chained second stream declaring long blocks was
    // floored at the first stream's short-block rate. On BOS the
    // serial's finished state folds into the totals and resets.
    #[derive(Default)]
    struct SerialBound {
        sample_rate: u64,
        max_granule: u64,
        // Packet-count floor inputs: every terminated packet decodes
        // to at least the format's minimum block output regardless
        // of its granule claims (see the floor charge below).
        packet_count: u64,
        is_opus: bool,
        // Vorbis ident blocksize exponents (byte 28: low nibble bs0,
        // high nibble bs1): the per-packet output floor is charged
        // at the LONG block (see the ident parse). 0 = not seen.
        vorbis_packet_block_frames: u64,
    }
    impl SerialBound {
        fn granule_bound(&self) -> u64 {
            if self.sample_rate == 0 || self.max_granule == 0 {
                0
            } else {
                self.max_granule
                    .saturating_add(self.sample_rate)
                    .saturating_mul(DECODED_FRAME_BYTES)
            }
        }
        fn packet_floor(&self) -> u64 {
            let min_block_frames: u64 = if self.is_opus {
                120
            } else if self.vorbis_packet_block_frames > 0 {
                self.vorbis_packet_block_frames
            } else {
                32
            };
            self.packet_count
                .saturating_mul(min_block_frames)
                .saturating_mul(DECODED_FRAME_BYTES)
        }
    }
    let mut serials: std::collections::HashMap<u32, SerialBound> = std::collections::HashMap::new();
    let mut granule_total: u64 = 0;
    let mut packet_floor_total: u64 = 0;
    // OggFLAC (`fLaC` native mapping or the legacy 0x7F+"FLAC" mapping):
    // frame headers inside the packets declare their block samples
    // exactly like a native FLAC stream, including constant-subframe
    // frames whose tiny payloads still emit the declared samples.
    let mut is_flac = false;
    let mut scan_budget = OggScanBudget::new(bytes.len());
    while let Some(page) = ogg_next_valid_page_budgeted(bytes, &mut pos, &mut scan_budget) {
        let serial = page.serial;
        if !serials.contains_key(&serial) {
            if serials.len() >= MAX_OGG_SERIALS {
                return None;
            }
            serials.insert(serial, SerialBound::default());
        }
        let state = serials
            .get_mut(&serial)
            .expect("serial bound state just inserted");
        if page.flags & 0x02 != 0 {
            // BOS: a chained stream starts on this serial — fold the
            // finished stream's charges into the totals and reset
            // its ident/granule/packet state for the new stream.
            granule_total = granule_total.saturating_add(state.granule_bound());
            packet_floor_total = packet_floor_total.saturating_add(state.packet_floor());
            *state = SerialBound::default();
        }
        let granule = i64::from_le_bytes(
            bytes[page.pos + 6..page.pos + 14]
                .try_into()
                .expect("page header is 27 bytes"),
        );
        if granule > 0 {
            state.max_granule = state.max_granule.max(granule as u64);
        }
        let body_start = page.body_start;
        // Packet terminators (segment < 255) on this page.
        state.packet_count = state.packet_count.saturating_add(
            bytes[page.seg_start..body_start]
                .iter()
                .filter(|&&seg| seg < 255)
                .count() as u64,
        );
        if bytes[body_start..].starts_with(b"fLaC") || bytes[body_start..].starts_with(b"\x7FFLAC")
        {
            is_flac = true;
        }
        if state.sample_rate == 0 {
            let body = &bytes[body_start..];
            if body.starts_with(b"\x01vorbis") && body.len() >= 16 {
                state.sample_rate = u64::from(le32(&body[12..16]));
                if body.len() >= 29 {
                    // Blocksize byte: exps 6..=13 are the valid ident
                    // range. The per-packet floor charges the LONG
                    // block (`1 << max_exp` samples, half that many
                    // output frames with 50% window overlap), NOT the
                    // smallest block: a crafted stream may declare a
                    // tiny short block (bs0) while every packet is a
                    // long block (bs1), each emitting `(1 << bs1_exp)
                    // >> 1` frames from a handful of payload bytes —
                    // charging `min` undercounted those packets by up
                    // to 128x. Short packets in a mixed stream are
                    // over-counted, which is the safe direction for an
                    // upper bound. Outside the valid range the
                    // historical 32-frame floor below stands.
                    let bs0_exp = u32::from(body[28] & 0x0F);
                    let bs1_exp = u32::from(body[28] >> 4);
                    let max_exp = bs0_exp.max(bs1_exp);
                    if (6..=13).contains(&bs0_exp) && (6..=13).contains(&bs1_exp) {
                        state.vorbis_packet_block_frames = 1u64 << (max_exp - 1);
                    }
                }
            } else if body.starts_with(b"OpusHead") && body.len() >= 16 {
                let sr = u64::from(le32(&body[12..16]));
                state.sample_rate = if sr == 0 { 48_000 } else { sr };
                state.is_opus = true;
            }
        }
    }
    // Fold the still-open per-serial states into the totals (the
    // BOS-folded finished streams are already in there). Granule
    // term per stream: last-page granule (+1s slack for the final
    // partial page) at THAT stream's sample rate -- Opus granules
    // are already at 48 kHz. The granule term is a floor the ratio
    // charge can only raise: forged low granules cannot shrink the
    // bound below the compressed-size charge, and a scan that
    // stopped early (malformed page, trailing partial page) never
    // yields a trusted partial granule bound. Chained streams sum:
    // every stream in the file decodes fully.
    for state in serials.values() {
        granule_total = granule_total.saturating_add(state.granule_bound());
        packet_floor_total = packet_floor_total.saturating_add(state.packet_floor());
    }
    let granule_bound = granule_total;
    // Packet-count floor (per stream, at that stream's ident long
    // block — see `SerialBound::packet_floor`): the 100x ratio
    // charge is not conservative for crafted silent blocks (many
    // tiny packets, forged low granules). Header packets
    // (ident/comment/setup) are counted too; there are only a
    // handful per stream.
    let packet_floor = packet_floor_total;
    // OggFLAC frame scan (mirrors the native FLAC bound): sum the
    // block samples declared by every plausible FLAC frame header in
    // the stream. A constant-subframe frame declares its full block
    // size in its header while carrying a handful of payload bytes,
    // so neither the ratio charge nor the 32-frame packet floor can
    // bound it — the declared samples can. False syncs inside packet
    // data only over-count (the safe direction), as in the native scan.
    let flac_bound: u64 = if is_flac {
        flac_scanned_samples(bytes)
            .0
            .saturating_mul(DECODED_FRAME_BYTES)
    } else {
        0
    };
    // Budget exhaustion is not a clean end-of-stream: a partial granule
    // scan is not a trusted bound — fail closed (`None` → cap at caller).
    if scan_budget.exhausted {
        return None;
    }
    Some(
        ratio_bound
            .max(granule_bound)
            .max(packet_floor)
            .max(flac_bound),
    )
}

/// Parses one MPEG Layer I/II/III frame header at `pos`: returns
/// `(frame_len_bytes, samples_per_frame)` or `None` when invalid.
/// Symphonia's MPA demuxer accepts all three layers, so the bound
/// and the probe-window MP3 search must recognize Layer I/II frame
/// headers too — recognizing only Layer III sent Layer I/II streams
/// to the `encoded * 8` fallback, which admits them past the
/// pre-decode gate to decode (allocating up to the cap) before the
/// per-packet charge rejects. Frame-length formulas per layer:
/// Layer I: `(12*bitrate/samplerate + padding) * 4` bytes (4-byte
/// slots), Layer II/III: `coef*bitrate/samplerate + padding` with
/// coef 144 for Layer II (ALL versions) and Layer III MPEG1, 72 for
/// Layer III MPEG2/2.5. Samples per frame: Layer I 384 always;
/// Layer II 1152 always (all versions); Layer III 1152 (MPEG1) or
/// 576 (MPEG2/2.5).
fn mp3_frame_header(bytes: &[u8], pos: usize) -> Option<(usize, u64)> {
    let h = bytes.get(pos..pos + 4)?;
    if h[0] != 0xFF || (h[1] & 0xE0) != 0xE0 {
        return None;
    }
    let version = (h[1] >> 3) & 0x03; // 3=MPEG1, 2=MPEG2, 0=MPEG2.5, 1=reserved
    if version == 1 {
        return None;
    }
    let layer = (h[1] >> 1) & 0x03; // 3=Layer I, 2=Layer II, 1=Layer III, 0=reserved
    if layer == 0 {
        return None;
    }
    let bitrate_idx = (h[2] >> 4) as usize;
    let sr_idx = ((h[2] >> 2) & 0x03) as usize;
    if bitrate_idx == 0 || bitrate_idx == 15 || sr_idx == 3 {
        return None;
    }
    let padding = ((h[2] >> 1) & 0x01) as usize;
    let bitrate_table: [usize; 16] = match (version == 3, layer) {
        (true, 3) => [
            0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448, 0,
        ],
        (true, 2) => [
            0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 0,
        ],
        (true, _) => [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
        ],
        (false, 3) => [
            0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256, 0,
        ],
        _ => [
            0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
        ],
    };
    let bitrate_kbps = bitrate_table[bitrate_idx];
    let sample_rate = if version == 3 {
        [44100, 48000, 32000, 0][sr_idx]
    } else if version == 2 {
        [22050, 24000, 16000, 0][sr_idx]
    } else {
        [11025, 12000, 8000, 0][sr_idx]
    };
    // Layer II bitrate/mode combinations (mirroring symphonia's
    // `parse_frame_header` rejection): mono may not use 224/256/320/384
    // kbps, and non-mono may not use 32/48/56/80 kbps. Accepting such a
    // header here made the bound walk JUMP `frame_len` bytes past real
    // frame boundaries (symphonia rejects the header and rescans
    // byte-by-byte instead), skipping frames the decoder would emit
    // after resyncing. Returning `None` puts this walk in the same
    // byte-scan resync mode.
    if layer == 2 {
        let mode = (h[3] >> 6) & 0x03; // 0 stereo, 1 joint, 2 dual, 3 mono
        if mode == 3 {
            if matches!(bitrate_kbps, 224 | 256 | 320 | 384) {
                return None;
            }
        } else if matches!(bitrate_kbps, 32 | 48 | 56 | 80) {
            return None;
        }
    }
    let samples: u64 = match layer {
        3 => 384,
        // Layer II is 1152 samples in every MPEG version (only Layer
        // III drops to 576 in MPEG2/2.5); counting 576 for MPEG2/2.5
        // Layer II halved the decoded bound for such streams.
        2 => 1152,
        _ => {
            if version == 3 {
                1152
            } else {
                576
            }
        }
    };
    if bitrate_kbps == 0 || sample_rate == 0 {
        return None;
    }
    let frame_len = if layer == 3 {
        // Layer I: 4-byte slots, padding adds a whole slot.
        ((12 * bitrate_kbps * 1000) / sample_rate + padding) * 4
    } else {
        // Layer II factor is 144 in all versions (1152 samples/frame);
        // 72 applies only to Layer III MPEG2/2.5 (576 samples).
        let coef = if layer == 2 || version == 3 { 144 } else { 72 };
        (coef * bitrate_kbps * 1000) / sample_rate + padding
    };
    (frame_len >= 4).then_some((frame_len, samples))
}

/// MP3 bound by charging frame-header candidates (slice-only, no
/// allocation): every gate-valid candidate at every byte offset from the
/// first sync onward contributes its frame's samples. Charging per
/// candidate (instead of jumping `frame_len` past each accepted frame)
/// is what covers symphonia's resync re-reads: its strict probe rejects
/// a candidate whose following header is not similar and rescans from
/// the candidate's second byte, and the demuxer/decoder likewise resync
/// byte-by-byte past rejected frames — every candidate any of those
/// advances can visit (including ones nested inside a rejected
/// candidate's body, which a jump-walk never sees) is a subset of all
/// candidates charged here, and each visit re-reads a body and may
/// decode a frame's worth of samples. Counting only ever OVER-counts a
/// false sync (the safe direction, backed by the capped streaming
/// decode). The walk refuses at `u64::MAX` as soon as the counted
/// samples bust the per-sound cap (crafted VBR with a high-bitrate
/// first frame followed by a long low-bitrate tail).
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
    // The first gate-valid header may sit anywhere to EOF (within
    // the file bound), not only within the 1 MiB probe search
    // window: the probe may select the MPA reader at a bare sync
    // inside the window, and the demuxer's resync then scans past
    // the window to the first parseable frame — frames after a
    // >1 MiB junk stretch decode for real, so bounding only the
    // window's candidates undercharged the tail they expand into.
    let scan_end = bytes.len();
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
    // Charge per candidate advance: every offset is a potential resync
    // landing spot, so every gate-valid header from the first sync
    // onward is charged its frame's samples (see the doc comment).
    let mut samples: u64 = 0;
    while pos + 4 <= bytes.len() {
        if let Some((_frame_len, frame_samples)) = mp3_frame_header(bytes, pos) {
            samples = samples.saturating_add(frame_samples);
            if samples.saturating_mul(DECODED_FRAME_BYTES) > MAX_DECODED_SOUND_BYTES {
                return Some(u64::MAX);
            }
        }
        pos += 1;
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
        // The schema's typed `playbackmode` is the authored default
        // (bound forms stripped by `unbound`); resolve the preserved
        // RAW authored form against user properties when present so
        // a bound mode (`{"user":"mode","value":"loop"}`) plays the
        // LIVE mode, falling back to the authored default.
        let mode = match &obj.playbackmode_raw {
            Some(raw) => {
                let resolved = resolve_json_binding(raw, user_props);
                SoundPlaybackMode::parse(resolved.as_str().or(obj.playbackmode.as_deref()))
            }
            None => SoundPlaybackMode::parse(obj.playbackmode.as_deref()),
        };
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
/// Finished-Single records keyed by stable layer identity: each key
/// holds the candidate lists of records for that identity (usually
/// one). A HashMap keeps `play_plans` supersede/suppress checks O(1)
/// per plan instead of rescanning every record per plan.
type FinishedSingles = HashMap<String, Vec<Vec<(String, std::sync::Arc<[u8]>)>>>;

/// One node of the decoded-cache LRU list (head = least recently
/// used). The list is intrusive (arena indices + a key->node index
/// map) so touching an entry is O(1) instead of a Vec retain/remove
/// rescan per hit.
struct DecodedLruNode {
    key: DecodedKey,
    prev: Option<usize>,
    next: Option<usize>,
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
    /// the stable layer identity instead (see `FinishedSingles`).
    occurrence: usize,
    /// When the next file should start (set once the current handle stops).
    next_at: Option<std::time::Instant>,
}

/// Plays a scene's sound layers. Defaults to the cpal output backend; any kira [`Backend`]
/// (e.g. `MockBackend`) can be supplied through [`SceneSoundPlayer::from_manager`].
pub struct SceneSoundPlayer<B: Backend = DefaultBackend> {
    manager: AudioManager<B>,
    layers: Vec<ActiveLayer>,
    /// Naturally finished `Single` layers (see `FinishedSingles`).
    finished_singles: FinishedSingles,
    /// Shared decoded sounds: distinct encoded files decode ONCE and the
    /// resulting `StaticSoundData` (whose frames are an `Arc`) is reused by
    /// every layer/advance referencing the same encoded bytes — the decoded
    /// counterpart of the encoded cache in `plan_scene_sounds`. Bounded in
    /// aggregate by [`MAX_DECODED_PLAN_BYTES`].
    decoded_cache: HashMap<DecodedKey, (StaticSoundData, u64)>,
    /// Cache keys in least-recently-used order (head = LRU): touched
    /// on every hit/insert so eviction can drop the least-recent
    /// UNREFERENCED entries when a new decode would exceed the
    /// aggregate plan budget, instead of refusing every later sound
    /// forever (the cache previously only emptied at `stop_all`).
    /// Intrusive list + index map: touch/unlink are O(1); evicted
    /// node slots recycle through `decoded_lru_free`.
    decoded_lru_nodes: Vec<DecodedLruNode>,
    decoded_lru_index: HashMap<DecodedKey, usize>,
    decoded_lru_head: Option<usize>,
    decoded_lru_tail: Option<usize>,
    decoded_lru_free: Vec<usize>,
    /// Encoded-arc pointer -> (weak encoded arc, cache key), so repeat
    /// plays from the same plan arcs skip the content hash. The weak arc
    /// is the ABA guard: a freed `Arc` whose address is recycled by a
    /// different sound must never hit the previous file's entry — the
    /// weak upgrade + `Arc::ptr_eq` validation (plus path/length match)
    /// proves the requested arc IS the mapped allocation, and stale
    /// entries are evicted on sight (and pruned when the map grows).
    decoded_by_ptr: HashMap<usize, (std::sync::Weak<[u8]>, DecodedKey)>,
    decoded_cache_bytes: u64,
    /// Deterministic decode failures (content-keyed): a sound whose
    /// bytes always fail the same way (pre-decode bound over cap,
    /// capped decode error, decoded size over cap) is not re-decoded
    /// on every replan/advance — the failure is remembered and
    /// replayed as `None`. Aggregate-budget refusals are NOT recorded
    /// here: they depend on what else the cache currently holds, and
    /// a later eviction may make room. Cleared with the decoded cache
    /// at [`SceneSoundPlayer::stop_all`].
    decoded_failures: HashSet<DecodedKey>,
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
    // Pre-probe zero-rate guard: symphonia panics building a TimeBase
    // from a declared rate of 0, so this must run before `probe.format`.
    if declared_zero_sample_rate(bytes) {
        return Err("zero sample rate".to_string());
    }
    // Vorbis codebook pre-validation: symphonia's setup parse (in the
    // Ogg mapper during probing and again in `codecs.make()`) asserts
    // on lookup-1 roots and wholesale-allocates f32 VQ tables sized
    // by untrusted entries*dimensions — both must be refused before
    // the probe ever reaches them.
    if vorbis_setup_codebooks_dangerous(bytes, max_decoded_bytes) {
        return Err("vorbis codebook setup exceeds allocation budget".to_string());
    }
    // Metadata-length gate: symphonia's FLAC picture/comment and
    // Vorbis-comment readers allocate `vec![0; len]` from untrusted
    // u32 lengths while probing — refuse declarations beyond the
    // file's remaining bytes before the probe reaches them.
    if metadata_lengths_dangerous(bytes) {
        return Err("metadata length exceeds remaining stream".to_string());
    }
    // FLAC fragment pre-validation: symphonia's demuxer unwraps
    // `parse_header` on packet-start fragments inside
    // `next_packet` (below) — a truncated/overlapping fragment
    // would panic there before any per-packet gate can see it, so
    // the frame-region scan must run before the probe ever runs.
    if flac_fragments_dangerous(bytes) {
        return Err("flac frame fragment truncated or overlapping".to_string());
    }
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
    let (
        mut track_id,
        mut sample_rate,
        mut decoder,
        mut is_flac,
        mut flac_streaminfo_bps,
        mut flac_streaminfo_channels,
        mut flac_streaminfo_block_len_max,
    ) = {
        let track = format_reader
            .default_track()
            .ok_or_else(|| "no default track".to_string())?;
        let is_flac = track.codec_params.codec == symphonia::core::codecs::CODEC_TYPE_FLAC;
        let flac_streaminfo_bps = track.codec_params.bits_per_sample;
        // STREAMINFO channel/block-length bounds for the frame-header
        // pre-validation (see `flac_packet_dangerous`): from the
        // STREAMINFO extra_data the FLAC decoder itself sizes its
        // buffer from, falling back to the demuxer's track parameters.
        let (sinfo_channels, sinfo_block_max) = track
            .codec_params
            .extra_data
            .as_deref()
            .map(flac_streaminfo_bounds)
            .unwrap_or((None, None));
        let flac_streaminfo_channels =
            sinfo_channels.or_else(|| track.codec_params.channels.map(|c| c.count() as u32));
        let flac_streaminfo_block_len_max = sinfo_block_max.or_else(|| {
            track
                .codec_params
                .max_frames_per_packet
                .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
        });
        let sample_rate = track
            .codec_params
            .sample_rate
            .ok_or_else(|| "unknown sample rate".to_string())?;
        // A declared rate of 0 (WAV fmt rate 0, FLAC STREAMINFO rate 0
        // with rate-encoding 0 frames) must fail the sound outright:
        // kira's resampler at rate 0 never advances past the first
        // frame, so the layer would sit on one frame forever (initial
        // volume applied, pause/mute gains never reaching new frames)
        // until stop/unload.
        if sample_rate == 0 {
            return Err("zero sample rate".to_string());
        }
        let decoder = codecs
            .make(&track.codec_params, &Default::default())
            .map_err(|e| e.to_string())?;
        (
            track.id,
            sample_rate,
            decoder,
            is_flac,
            flac_streaminfo_bps,
            flac_streaminfo_channels,
            flac_streaminfo_block_len_max,
        )
    };
    let mut frames: Vec<Frame> = Vec::new();
    let mut decoded_bytes: u64 = 0;
    let mut consecutive_resets = 0usize;
    loop {
        match format_reader.next_packet() {
            Ok(packet) => {
                consecutive_resets = 0;
                if packet.track_id() != track_id {
                    continue;
                }
                // FLAC subframe pre-validation: symphonia panics
                // inside decode on predictor orders above the block
                // size and on 33-bit side channels, so walk the
                // packet's frame/subframe headers (bounded) first.
                if is_flac
                    && flac_packet_dangerous(
                        packet.buf(),
                        flac_streaminfo_bps,
                        flac_streaminfo_channels,
                        flac_streaminfo_block_len_max,
                    )
                {
                    return Err("flac frame subframe header exceeds decoder bounds".to_string());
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
            Err(SymphoniaError::ResetRequired) => {
                // Chained stream: the demuxer hit a new logical
                // stream (e.g. concatenated Vorbis). Re-examine the
                // track list, rebuild the decoder for the new default
                // track, and CONTINUE — audio decoded from the
                // previous stream stays in `frames` instead of being
                // discarded. The output rate stays the first stream's
                // (one StaticSoundData has one rate) unless nothing
                // was decoded yet, in which case the new rate adopts.
                consecutive_resets += 1;
                if consecutive_resets > 32 {
                    break;
                }
                let Some(track) = format_reader.default_track() else {
                    break;
                };
                if frames.is_empty() {
                    if let Some(rate) = track.codec_params.sample_rate {
                        if rate == 0 {
                            return Err("zero sample rate".to_string());
                        }
                        sample_rate = rate;
                    }
                }
                decoder = codecs
                    .make(&track.codec_params, &Default::default())
                    .map_err(|e| e.to_string())?;
                track_id = track.id;
                is_flac = track.codec_params.codec == symphonia::core::codecs::CODEC_TYPE_FLAC;
                flac_streaminfo_bps = track.codec_params.bits_per_sample;
                let (sinfo_channels, sinfo_block_max) = track
                    .codec_params
                    .extra_data
                    .as_deref()
                    .map(flac_streaminfo_bounds)
                    .unwrap_or((None, None));
                flac_streaminfo_channels = sinfo_channels
                    .or_else(|| track.codec_params.channels.map(|c| c.count() as u32));
                flac_streaminfo_block_len_max = sinfo_block_max.or_else(|| {
                    track
                        .codec_params
                        .max_frames_per_packet
                        .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
                });
                continue;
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
            finished_singles: HashMap::new(),
            decoded_cache: HashMap::new(),
            decoded_lru_nodes: Vec::new(),
            decoded_lru_index: HashMap::new(),
            decoded_lru_head: None,
            decoded_lru_tail: None,
            decoded_lru_free: Vec::new(),
            decoded_by_ptr: HashMap::new(),
            decoded_cache_bytes: 0,
            decoded_failures: HashSet::new(),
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
        let plan_keys: std::collections::HashSet<String> =
            plans.iter().map(|p| finished_identity_key(p)).collect();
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
                self.finished_singles.remove(&key);
            }
            if plan.mode == SoundPlaybackMode::Single
                && self
                    .finished_singles
                    .get(&finished_identity_key(&plan))
                    .is_some_and(|lists| lists.iter().any(|c| *c == plan.candidates))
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
                    // A finished Stopped Single retained here (tick has
                    // not pruned it yet) must not be kept anywhere in a
                    // CHANGED candidate list: keeping the stopped layer
                    // and swapping in the new plan would let the next
                    // tick record it finished (under the NEW candidates)
                    // and remove it without ever playing the new list.
                    // Keep-anywhere applies to a finished Single only
                    // for an IDENTICAL candidate list (the natural-finish
                    // suppression case) — identity is the list itself,
                    // not the index the layer finished on: a Single that
                    // finished on a non-first candidate (earlier
                    // candidates failed to decode) is still the same
                    // finished layer under an identical replan and must
                    // not be replayed from candidate 0. Anything else
                    // replaces the layer to play the new list from its
                    // first candidate.
                    let keep_index = keep_index.filter(|_| {
                        let finished_stopped_single = plan.mode == SoundPlaybackMode::Single
                            && old.handle.state() == kira::sound::PlaybackState::Stopped;
                        !(finished_stopped_single && plan.candidates != old.plan.candidates)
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
                                    self.finished_singles.remove(&key);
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
                            self.finished_singles.remove(&key);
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
        self.finished_singles
            .retain(|key, _| plan_keys.contains(key));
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
        self.finished_singles
            .entry(finished_identity_key(plan))
            .or_default()
            .push(plan.candidates.clone());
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

    /// Records one deterministic decode failure (see
    /// `decoded_failures`). Bounded like the pointer map: past the
    /// cap the set is cleared wholesale — a forgotten failure only
    /// costs one re-decode, while an unbounded set would retain a
    /// key per distinct bad file forever.
    fn remember_decoded_failure(&mut self, key: DecodedKey) {
        if self.decoded_failures.len() >= 1024 {
            self.decoded_failures.clear();
        }
        self.decoded_failures.insert(key);
    }

    fn lru_unlink(&mut self, idx: usize) {
        let prev = self.decoded_lru_nodes[idx].prev;
        let next = self.decoded_lru_nodes[idx].next;
        match prev {
            Some(p) => self.decoded_lru_nodes[p].next = next,
            None => self.decoded_lru_head = next,
        }
        match next {
            Some(n) => self.decoded_lru_nodes[n].prev = prev,
            None => self.decoded_lru_tail = prev,
        }
        self.decoded_lru_nodes[idx].prev = None;
        self.decoded_lru_nodes[idx].next = None;
    }

    fn lru_link_tail(&mut self, idx: usize) {
        let tail = self.decoded_lru_tail;
        self.decoded_lru_nodes[idx].prev = tail;
        self.decoded_lru_nodes[idx].next = None;
        match tail {
            Some(t) => self.decoded_lru_nodes[t].next = Some(idx),
            None => self.decoded_lru_head = Some(idx),
        }
        self.decoded_lru_tail = Some(idx);
    }

    /// Marks a cache entry most-recently-used (LRU order maintenance):
    /// O(1) via the key->node index map (unlink + relink at the tail).
    fn touch_decoded_cache(&mut self, key: &DecodedKey) {
        if let Some(idx) = self.decoded_lru_index.get(key).copied() {
            self.lru_unlink(idx);
            self.lru_link_tail(idx);
            return;
        }
        let idx = match self.decoded_lru_free.pop() {
            Some(free) => free,
            None => {
                self.decoded_lru_nodes.push(DecodedLruNode {
                    key: key.clone(),
                    prev: None,
                    next: None,
                });
                self.decoded_lru_nodes.len() - 1
            }
        };
        if self.decoded_lru_nodes[idx].key != *key {
            self.decoded_lru_nodes[idx].key = key.clone();
        }
        self.decoded_lru_index.insert(key.clone(), idx);
        self.lru_link_tail(idx);
    }

    /// Unlinks and returns the least-recently-used UNREFERENCED cache
    /// key (walking from the LRU head), if any remains.
    fn lru_take_victim(&mut self) -> Option<DecodedKey> {
        let mut cur = self.decoded_lru_head;
        while let Some(idx) = cur {
            let key = self.decoded_lru_nodes[idx].key.clone();
            let next = self.decoded_lru_nodes[idx].next;
            let unreferenced = self
                .decoded_cache
                .get(&key)
                .is_some_and(|(data, _)| std::sync::Arc::strong_count(&data.frames) == 1);
            if unreferenced {
                self.lru_unlink(idx);
                self.decoded_lru_index.remove(&key);
                self.decoded_lru_free.push(idx);
                return Some(key);
            }
            cur = next;
        }
        None
    }

    /// Evicts least-recently-used UNREFERENCED cache entries until an
    /// incoming decode of `incoming` bytes fits the aggregate plan
    /// budget (or nothing evictable remains). An entry is unreferenced
    /// when the cache holds the only other reference to its frames
    /// (`Arc::strong_count == 1`): entries a playing layer still holds
    /// via its backend handle are kept, so eviction never pulls the
    /// decoded form out from under a live sound — it only reclaims
    /// sounds nothing is playing any more.
    fn evict_decoded_cache_for(&mut self, incoming: u64) {
        while self.decoded_cache_bytes.saturating_add(incoming) > MAX_DECODED_PLAN_BYTES {
            let Some(victim) = self.lru_take_victim() else {
                break;
            };
            if let Some((_, bytes)) = self.decoded_cache.remove(&victim) {
                self.decoded_cache_bytes = self.decoded_cache_bytes.saturating_sub(bytes);
            }
            self.decoded_by_ptr.retain(|_, (_, k)| k != &victim);
        }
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
    /// Deterministic failures (bound/decode/over-cap) are negative-
    /// cached by content key so replans do not re-decode (and
    /// re-warn) the same broken file forever; aggregate-budget
    /// refusals are not (see `decoded_failures`).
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
                    let data = data.clone();
                    self.touch_decoded_cache(&key);
                    return Some(data);
                }
                if self.decoded_failures.contains(&key) {
                    // Deterministic failure remembered for this exact
                    // arc: replay it without re-decoding (or re-warning).
                    return None;
                }
            }
            self.decoded_by_ptr.remove(&ptr_key);
        }
        let key: DecodedKey = (path.to_string(), bytes.len() as u64, fnv1a64(bytes));
        if self.decoded_failures.contains(&key) {
            self.remember_decoded_ptr(ptr_key, bytes, key);
            return None;
        }
        let bound = decoded_size_bound(bytes);
        if bound > MAX_DECODED_SOUND_BYTES {
            tracing::warn!(
                "Sound layer '{object_name}': {path} would decode to over {MAX_DECODED_SOUND_BYTES} bytes (pre-decode estimate {bound}); skipping"
            );
            self.remember_decoded_failure(key.clone());
            self.remember_decoded_ptr(ptr_key, bytes, key);
            return None;
        }
        if let Some((data, _)) = self.decoded_cache.get(&key) {
            let data = data.clone();
            self.touch_decoded_cache(&key);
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
                self.remember_decoded_failure(key.clone());
                self.remember_decoded_ptr(ptr_key, bytes, key);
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
            self.remember_decoded_failure(key.clone());
            self.remember_decoded_ptr(ptr_key, bytes, key);
            return None;
        }
        // Reclaim least-recent unreferenced entries first: cumulative
        // decodes over the plan budget must not permanently refuse new
        // sounds while idle cache entries hold the budget.
        self.evict_decoded_cache_for(decoded_bytes);
        if self.decoded_cache_bytes.saturating_add(decoded_bytes) > MAX_DECODED_PLAN_BYTES {
            // NOT a deterministic failure: admission depends on what
            // the cache currently holds (referenced entries cannot be
            // evicted), so a later attempt after eviction may succeed.
            // Deliberately not negative-cached.
            tracing::warn!(
                "Sound layer '{object_name}': {path} would exceed the aggregate decoded budget ({MAX_DECODED_PLAN_BYTES} bytes); skipping"
            );
            return None;
        }
        self.decoded_failures.remove(&key);
        self.decoded_cache_bytes = self.decoded_cache_bytes.saturating_add(decoded_bytes);
        self.decoded_cache
            .insert(key.clone(), (sound_data.clone(), decoded_bytes));
        self.touch_decoded_cache(&key);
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
        self.decoded_lru_nodes.clear();
        self.decoded_lru_index.clear();
        self.decoded_lru_head = None;
        self.decoded_lru_tail = None;
        self.decoded_lru_free.clear();
        self.decoded_by_ptr.clear();
        self.decoded_cache_bytes = 0;
        self.decoded_failures.clear();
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
    fn wav_bound_uses_spec_frame_size_not_lying_block_align() {
        // Stereo 16-bit PCM: spec frame = 2ch * 2B = 4B. A lying
        // block_align of 1024 must not shrink the bound to
        // frames=avail/1024 — symphonia's decoder emits avail/4 frames.
        fn wav_with_block_align(block_align: u16, data_len: usize) -> Vec<u8> {
            let mut b = Vec::new();
            b.extend_from_slice(b"RIFF");
            b.extend((36 + data_len as u32).to_le_bytes());
            b.extend_from_slice(b"WAVEfmt ");
            b.extend(16u32.to_le_bytes());
            b.extend(1u16.to_le_bytes()); // PCM
            b.extend(2u16.to_le_bytes()); // stereo
            b.extend(8000u32.to_le_bytes());
            b.extend(32000u32.to_le_bytes());
            b.extend(block_align.to_le_bytes());
            b.extend(16u16.to_le_bytes());
            b.extend_from_slice(b"data");
            b.extend((data_len as u32).to_le_bytes());
            b.extend(vec![0u8; data_len]);
            b
        }
        // 4000 data bytes: 1000 spec frames * 8 (whatever block_align
        // lies about the frame size), plus the packet-buffer charge
        // min(1152 × block_align, data) — the packet buffer grows with
        // the declared align even though the frame count does not.
        assert_eq!(
            decoded_size_bound(&wav_with_block_align(1024, 4000)),
            1000 * 8 + 4000,
            "oversized block_align must not undercount emitted frames"
        );
        assert_eq!(
            decoded_size_bound(&wav_with_block_align(1, 4000)),
            1000 * 8 + 1152,
            "undersized block_align must not overcount emitted frames"
        );
        assert_eq!(
            decoded_size_bound(&wav_with_block_align(4, 4000)),
            1000 * 8 + 4000
        );
    }

    #[test]
    fn wav_packet_charge_uses_declared_chunk_len_past_eof() {
        // Declared data length (100_000) far past the bytes present
        // (4_000): frames still come from the bytes present (1000 spec
        // frames), but symphonia allocates its packet buffer from the
        // DECLARED length, so the charge is min(1152 × align, declared)
        // — not min(..., avail) which undercharged the truncation.
        fn wav_truncated(block_align: u16, declared: u32, actual: usize) -> Vec<u8> {
            let mut b = Vec::new();
            b.extend_from_slice(b"RIFF");
            b.extend((36 + declared).to_le_bytes());
            b.extend_from_slice(b"WAVEfmt ");
            b.extend(16u32.to_le_bytes());
            b.extend(1u16.to_le_bytes()); // PCM
            b.extend(2u16.to_le_bytes()); // stereo
            b.extend(8000u32.to_le_bytes());
            b.extend(32000u32.to_le_bytes());
            b.extend(block_align.to_le_bytes());
            b.extend(16u16.to_le_bytes());
            b.extend_from_slice(b"data");
            b.extend(declared.to_le_bytes());
            b.extend(vec![0u8; actual]);
            b
        }
        assert_eq!(
            decoded_size_bound(&wav_truncated(4, 100_000, 4000)),
            1000 * 8 + 1152 * 4,
            "packet charge must come from the declared chunk length past EOF"
        );
        // A declaration smaller than the bytes present still caps the charge.
        assert_eq!(
            decoded_size_bound(&wav_truncated(4, 2000, 4000)),
            500 * 8 + 2000
        );
    }

    #[test]
    fn vorbis_lookup1_mirrors_symphonia_u32_pow() {
        // Entries = 1: value = 1, hi = 2^dims. Dims 31 fits u32; dims
        // 32..=127 wraps symphonia's u32 pow to 0 and panics its assert,
        // so the gate must reject every dims >= 32 (the old u128 mirror
        // wrongly passed with Some(1)).
        assert_eq!(vorbis_lookup1_values_checked(1, 31), Some(1));
        assert_eq!(vorbis_lookup1_values_checked(1, 32), None);
        assert_eq!(vorbis_lookup1_values_checked(1, 127), None);
        // A hi power overflowing u32 is rejected even at small dims:
        // sqrt(u32::MAX) -> 65535, 65536^2 = 2^32 does not fit.
        assert_eq!(vorbis_lookup1_values_checked(u32::MAX, 2), None);
        // Ordinary benign codebooks still pass.
        assert_eq!(vorbis_lookup1_values_checked(4, 2), Some(2));
        assert_eq!(vorbis_lookup1_values_checked(1, 0), None);
    }

    #[test]
    fn decoded_bound_estimates_wav_mp3_and_flac_before_decode() {
        // WAV: exact frames (8000) * 8 B/frame + the packet buffer
        // (1152 × block_align 2 = 2304, capped by the data present).
        assert_eq!(decoded_size_bound(&wav_bytes(8000)), 8000 * 8 + 2304);
        // A-law with a lying 16-bit declaration: symphonia codes
        // 1 byte/sample, so 8000 data bytes at 2 channels are 4000
        // frames (not 2000 at the declared 2 bytes/sample).
        for tag in [0x0006u16, 0x0007] {
            let mut alaw = Vec::new();
            alaw.extend_from_slice(b"RIFF");
            alaw.extend((36 + 18 + 2 + 8000u32).to_le_bytes());
            alaw.extend_from_slice(b"WAVEfmt ");
            alaw.extend(18u32.to_le_bytes());
            alaw.extend(tag.to_le_bytes());
            alaw.extend(2u16.to_le_bytes()); // channels
            alaw.extend(8000u32.to_le_bytes());
            alaw.extend(16000u32.to_le_bytes());
            alaw.extend(2u16.to_le_bytes()); // block align
            alaw.extend(16u16.to_le_bytes()); // bits (ignored for A/µ-law)
            alaw.extend(0u16.to_le_bytes()); // extra size
            alaw.extend_from_slice(b"data");
            alaw.extend(8000u32.to_le_bytes());
            alaw.extend_from_slice(&vec![0u8; 8000]);
            assert_eq!(
                wav_decoded_bound(&alaw),
                // 4000 frames * 8 + packet buffer min(1152 × align 2, 8000).
                Some(4000 * DECODED_FRAME_BYTES + 2304),
                "tag {tag:#x} must use 1 byte/sample"
            );
        }
        // WAVE_FORMAT_EXTENSIBLE with an A-law/µ-law SubFormat GUID:
        // the OUTER tag is 0xFFFE, but symphonia decodes the GUID
        // subtype (6 = A-law, 4 = µ-law) at 1 byte/sample like the
        // bare tags, so 8000 data bytes at 2 channels are 4000 frames
        // — not 2000 at the declared 16 bits/sample. The same file
        // with a PCM GUID (1) keeps the declared 2 bytes/sample.
        // Subtype Data1 values mirror symphonia's KSDATAFORMAT GUIDs:
        // A-law = 6, µ-law = 4 (both 1 byte/sample); 7 is the bare
        // WAVE_FORMAT_MULAW tag and matches NO extensible GUID subtype
        // there, so it keeps the declared 16-bit frame size (2000).
        for (subtype, expected_frames) in [(6u32, 4000u64), (4, 4000), (7, 2000), (1, 2000)] {
            let mut ext = Vec::new();
            ext.extend_from_slice(b"RIFF");
            ext.extend((4 + 8 + 40 + 8 + 8000u32).to_le_bytes());
            ext.extend_from_slice(b"WAVEfmt ");
            ext.extend(40u32.to_le_bytes());
            ext.extend(0xFFFEu16.to_le_bytes()); // extensible
            ext.extend(2u16.to_le_bytes()); // channels
            ext.extend(8000u32.to_le_bytes());
            ext.extend(16000u32.to_le_bytes());
            ext.extend(4u16.to_le_bytes()); // block align (not governing)
            ext.extend(16u16.to_le_bytes()); // bits (ignored for A/µ-law subtype)
            ext.extend(22u16.to_le_bytes()); // cbSize
            ext.extend(16u16.to_le_bytes()); // valid bits
            ext.extend(3u32.to_le_bytes()); // channel mask (2ch)
                                            // SubFormat GUID: Data1 = subtype tag, then the fixed
                                            // KSDATAFORMAT tail.
            ext.extend(subtype.to_le_bytes());
            ext.extend_from_slice(&[0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71]);
            ext.extend_from_slice(b"data");
            ext.extend(8000u32.to_le_bytes());
            ext.extend_from_slice(&vec![0u8; 8000]);
            assert_eq!(
                wav_decoded_bound(&ext),
                // Frames * 8 + packet buffer min(1152 × align 4, 8000) = 4608.
                Some(expected_frames * DECODED_FRAME_BYTES + 4608),
                "extensible subtype {subtype} spec frame"
            );
        }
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
        // 20-bit sample rate 44100 at streaminfo bytes 10..13.
        streaminfo[10] = 0x0A;
        streaminfo[11] = 0xC4;
        streaminfo[12] = 0x40;
        streaminfo[14..18].copy_from_slice(&1_000_000u32.to_be_bytes());
        flac.extend_from_slice(&streaminfo);
        assert_eq!(decoded_size_bound(&flac), 1_000_000 * 8);
        // FLAC with unknown total samples (0) fails closed.
        let mut flac0 = b"fLaC".to_vec();
        flac0.extend_from_slice(&[0, 0, 0, 34]);
        flac0.extend_from_slice(&vec![0u8; 34]);
        assert_eq!(decoded_size_bound(&flac0), u64::MAX);
        // MP4: symphonia registers NO ISO-MP4 reader under the enabled
        // features, so an ftyp/moov header short-circuits nothing: with
        // no probe-visible stream embedded, the bound is the PCM
        // fallback for the whole buffer (the probe fails before
        // expanding anything).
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
        assert_eq!(decoded_size_bound(&mp4), mp4.len() as u64 * 8);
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
            // Declared sample rate 44100 (20-bit field at bytes 10..13),
            // matching the frames' explicit rate encoding.
            streaminfo[10] = 0x0A;
            streaminfo[11] = 0xC4;
            streaminfo[12] = 0x40;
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
    fn flac_fragment_gate_rejects_truncated_and_overlapping_fragments() {
        fn crc8(bytes: &[u8]) -> u8 {
            flac_crc8(bytes)
        }
        fn frame(sequence: u8) -> Vec<u8> {
            let mut f = vec![0xFF, 0xF8, 0xC9, 0x08, sequence];
            let crc = crc8(&f);
            f.push(crc);
            f.extend_from_slice(&[0xAA; 8]);
            f
        }
        fn native(region: &[u8]) -> Vec<u8> {
            let mut flac = b"fLaC".to_vec();
            flac.extend_from_slice(&[0x80, 0, 0, 34]);
            flac.extend_from_slice(&vec![0u8; 34]);
            flac.extend_from_slice(region);
            flac
        }
        // Well-formed consecutive frames pass, as does a header-only
        // stream (empty frame region) and non-FLAC input.
        let mut ok = frame(0);
        ok.extend(frame(1));
        assert!(!flac_fragments_dangerous(&native(&ok)));
        assert!(!flac_fragments_dangerous(&native(&[])));
        assert!(!flac_fragments_dangerous(b"RIFF....WAVEjunk"));
        // Truncated fragment at EOF: the region starts mid-header.
        assert!(flac_fragments_dangerous(&native(&[0xFF, 0xF8, 0xC9])));
        // Junk before the first frame header: the first fragment's
        // header does not parse at the region start.
        let mut junk_first = vec![0x00u8];
        junk_first.extend(frame(0));
        assert!(flac_fragments_dangerous(&native(&junk_first)));
        // Overlapping fragments: a second CRC-valid header starting
        // INSIDE the first header's bytes — at its CRC-8 byte, which
        // the search below chooses to be the sync byte 0xFF (the
        // next appended byte 0xF8 is the second sync byte). The
        // first fragment is then shorter than its own header when
        // the next sync boundary truncates it — symphonia's
        // `parse_header().unwrap()` panic shape.
        let mut overlap: Option<Vec<u8>> = None;
        'search: for sr_enc in 1u16..=11 {
            for seq in 0u16..=127 {
                for d in 0u16..=255 {
                    let mut h1 = vec![0xFFu8, 0xF8, (0xC0 | sr_enc) as u8, d as u8, seq as u8];
                    let crc = crc8(&h1);
                    if crc != 0xFF {
                        continue;
                    }
                    h1.push(crc);
                    if flac_frame_header_info(&h1, 0).is_none() {
                        continue;
                    }
                    // h2 starts at offset 5 (h1's CRC byte, 0xFF);
                    // its remaining bytes follow it in the region.
                    let mut h2 = vec![0xFFu8, 0xF8, 0xC9, 0x08, 0x01];
                    let crc2 = crc8(&h2);
                    h2.push(crc2);
                    if flac_frame_header_info(&h2, 0).is_none() {
                        continue;
                    }
                    let mut region = h1.clone();
                    region.extend_from_slice(&h2[1..]);
                    region.extend_from_slice(&[0xAA; 8]);
                    overlap = Some(region);
                    break 'search;
                }
            }
        }
        let overlap = overlap.expect("a header whose CRC-8 byte is 0xFF exists");
        assert!(flac_fragments_dangerous(&native(&overlap)));
    }

    #[test]
    fn flac_fragment_gate_rejects_seek_back_clamped_tiny_fragments() {
        // Seek-back clamp: symphonia's `try_read_fragment` rewinds to
        // the next strict-valid header with a buffered seek that
        // clamps to the retained ring window. After a fragment
        // shorter than 16 bytes the clamped landing can sit inside
        // the boundary header (or just past it), and the fragment
        // starting there meets `parse_header().unwrap()` with bytes
        // that are not a header — dangerous unless a parseable
        // header fits at the actual (clamped) start. Frames here are
        // strict-valid against a real STREAMINFO (4096-sample fixed
        // blocks, 44100 Hz, mono, 16 bps — matching the frame
        // headers below), so they are genuine demuxer boundaries.
        fn frame_padded(sequence: u8, total_len: usize) -> Vec<u8> {
            let mut f = vec![0xFF, 0xF8, 0xC9, 0x08, sequence];
            let crc = flac_crc8(&f);
            f.push(crc);
            f.resize(total_len, 0xAA);
            f
        }
        fn native_valid(region: &[u8]) -> Vec<u8> {
            let mut flac = b"fLaC".to_vec();
            flac.extend_from_slice(&[0x80, 0, 0, 34]);
            let mut streaminfo = vec![0u8; 34];
            streaminfo[0..2].copy_from_slice(&4096u16.to_be_bytes());
            streaminfo[2..4].copy_from_slice(&4096u16.to_be_bytes());
            let word: u64 = (44_100u64 << 44) | (15u64 << 36);
            streaminfo[10..18].copy_from_slice(&word.to_be_bytes());
            flac.extend_from_slice(&streaminfo);
            flac.extend_from_slice(region);
            flac
        }
        // Tiny (10-byte) fragments between strict boundaries: a
        // clamped seek-back can land inside the next header — the
        // header suffix there does not parse, so this is dangerous.
        let mut tiny = frame_padded(0, 10);
        tiny.extend(frame_padded(1, 10));
        tiny.extend(frame_padded(2, 20));
        assert!(flac_fragments_dangerous(&native_valid(&tiny)));
        // Fragments of 20 bytes: the clamp overshoot (at most 15)
        // cannot reach into the boundary header — safe.
        let mut ok = frame_padded(0, 20);
        ok.extend(frame_padded(1, 20));
        ok.extend(frame_padded(2, 20));
        assert!(!flac_fragments_dangerous(&native_valid(&ok)));
        // A later tiny fragment is dangerous even after safe ones.
        let mut mixed = frame_padded(0, 20);
        mixed.extend(frame_padded(1, 10));
        mixed.extend(frame_padded(2, 20));
        assert!(flac_fragments_dangerous(&native_valid(&mixed)));
    }

    #[test]
    fn aiff_container_is_bound_by_embedded_probe_stream_not_comm() {
        // Symphonia registers NO AIFF reader under the enabled features,
        // so a FORM/AIFF header short-circuits nothing: a pure AIFF
        // (COMM declaring 1000 frames — the old bound) gets only the
        // PCM fallback, and the probe fails on it before expanding.
        let mut aiff = b"FORM".to_vec();
        aiff.extend_from_slice(&0u32.to_be_bytes());
        aiff.extend_from_slice(b"AIFF");
        aiff.extend_from_slice(b"COMM");
        aiff.extend_from_slice(&18u32.to_be_bytes());
        aiff.extend_from_slice(&2i16.to_be_bytes());
        aiff.extend_from_slice(&1000u32.to_be_bytes());
        aiff.extend_from_slice(&16i16.to_be_bytes());
        aiff.extend_from_slice(&[0u8; 10]);
        aiff.extend_from_slice(b"SSND");
        aiff.extend_from_slice(&2008u32.to_be_bytes());
        aiff.extend_from_slice(&[0u8; 8]);
        aiff.extend_from_slice(&[0u8; 2000]);
        assert_eq!(decoded_size_bound(&aiff), aiff.len() as u64 * 8);
        // A probe-visible FLAC embedded after the (tiny-declared) AIFF
        // chunks is what the probe would decode: bound by the FLAC
        // stream from its signature offset, NOT by the COMM fields.
        let mut flac = b"fLaC".to_vec();
        flac.extend_from_slice(&[0, 0, 0, 34]);
        let mut streaminfo = vec![0u8; 34];
        streaminfo[10] = 0x0A;
        streaminfo[11] = 0xC4;
        streaminfo[12] = 0x40;
        streaminfo[14..18].copy_from_slice(&1_000_000u32.to_be_bytes());
        flac.extend_from_slice(&streaminfo);
        let mut crafted = aiff.clone();
        crafted.extend_from_slice(&flac);
        assert_eq!(
            decoded_size_bound(&crafted),
            1_000_000 * 8 + aiff.len() as u64
        );
    }

    #[test]
    fn round27_metadata_gates_wav_id3_opustags_and_legacy_flac() {
        // WAV LIST/INFO: inner chunk length beyond the file's remaining
        // bytes (symphonia allocates vec![0; len] per INFO value).
        let wav = |inner_len: u32, inner_data: &[u8]| -> Vec<u8> {
            let mut v = b"RIFF".to_vec();
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(b"WAVE");
            let list_len = 4 + 8 + inner_data.len() as u32;
            v.extend_from_slice(b"LIST");
            v.extend_from_slice(&list_len.to_le_bytes());
            v.extend_from_slice(b"INFO");
            v.extend_from_slice(b"INAM");
            v.extend_from_slice(&inner_len.to_le_bytes());
            v.extend_from_slice(inner_data);
            v
        };
        assert!(metadata_lengths_dangerous(&wav(0xFFFF_FFF0, b"test")));
        assert!(!metadata_lengths_dangerous(&wav(4, b"test")));
        // ID3v2.3 plain u32 frame size and v2.4 syncsafe frame size:
        // both beyond the file's remaining bytes are dangerous; an
        // in-file frame is not.
        let id3 = |major: u8, frame_size_field: [u8; 4]| -> Vec<u8> {
            let mut body = b"TIT2".to_vec();
            body.extend_from_slice(&frame_size_field);
            body.extend_from_slice(&[0, 0]); // frame flags
            body.extend_from_slice(b"data");
            let tag_size = body.len();
            let mut v = b"ID3".to_vec();
            v.push(major);
            v.push(0);
            v.push(0);
            v.push(((tag_size >> 21) & 0x7F) as u8);
            v.push(((tag_size >> 14) & 0x7F) as u8);
            v.push(((tag_size >> 7) & 0x7F) as u8);
            v.push((tag_size & 0x7F) as u8);
            v.extend_from_slice(&body);
            v.extend_from_slice(b"\xFF\xFB\x90\x00"); // trailing mp3-ish bytes
            v
        };
        assert!(metadata_lengths_dangerous(&id3(
            3,
            0xF000_0000u32.to_be_bytes()
        )));
        assert!(!metadata_lengths_dangerous(&id3(3, 4u32.to_be_bytes())));
        assert!(metadata_lengths_dangerous(&id3(
            4,
            [0x7F, 0x7F, 0x7F, 0x7F]
        )));
        assert!(!metadata_lengths_dangerous(&id3(4, [0, 0, 0, 4])));
        // OpusTags packet: huge vendor/comment lengths are dangerous;
        // an empty comment packet is not.
        let opus_huge = {
            let mut pkt = b"OpusTags".to_vec();
            pkt.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            pkt
        };
        assert!(ogg_packet_metadata_dangerous(
            &opus_huge,
            opus_huge.len(),
            false
        ));
        let opus_empty = {
            let mut pkt = b"OpusTags".to_vec();
            pkt.extend_from_slice(&[0u8; 8]); // vendor len 0, comment count 0
            pkt
        };
        assert!(!ogg_packet_metadata_dangerous(
            &opus_empty,
            opus_empty.len(),
            false
        ));
        // Bare OggFLAC metadata-block packets (type 4 comment / type 6
        // picture): inner u32 lengths beyond the remaining file.
        let bare_comment = {
            let mut pkt = vec![0x04u8, 0, 0, 12];
            pkt.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            pkt.extend_from_slice(&[0u8; 8]);
            pkt
        };
        assert!(ogg_packet_metadata_dangerous(
            &bare_comment,
            bare_comment.len(),
            true
        ));
        // Without an identified OggFLAC stream the same bytes are a
        // plain audio packet, never a bare metadata block.
        assert!(!ogg_packet_metadata_dangerous(
            &bare_comment,
            bare_comment.len(),
            false
        ));
        let bare_picture = {
            let mut pkt = vec![0x06u8, 0, 0, 12];
            pkt.extend_from_slice(&3u32.to_be_bytes()); // picture type
            pkt.extend_from_slice(&0xFFFF_FFF0u32.to_be_bytes()); // mime length
            pkt.extend_from_slice(&[0u8; 4]);
            pkt
        };
        assert!(ogg_packet_metadata_dangerous(
            &bare_picture,
            bare_picture.len(),
            true
        ));
        // Legacy `\x7FFLAC` identification: STREAMINFO block header at
        // offset 13 — a rate-0 STREAMINFO there is detected (and a
        // following type-4 block in the same packet is length-gated).
        let legacy = |rate_hi: u8| -> Vec<u8> {
            let mut pkt = vec![0x7Fu8];
            pkt.extend_from_slice(b"FLAC");
            pkt.extend_from_slice(&[1, 0]); // major/minor
            pkt.extend_from_slice(&0u16.to_be_bytes()); // header packet count
            pkt.extend_from_slice(b"fLaC");
            pkt.extend_from_slice(&[0x00, 0, 0, 34]); // STREAMINFO block header
            let mut streaminfo = vec![0u8; 34];
            streaminfo[10] = rate_hi; // sample-rate field @10..13
            pkt.extend_from_slice(&streaminfo);
            pkt
        };
        assert!(ogg_packet_declares_zero_rate(&legacy(0)));
        assert!(!ogg_packet_declares_zero_rate(&legacy(0x0A)));
        let mut legacy_comment = legacy(0x0A);
        legacy_comment.extend_from_slice(&[0x04, 0, 0, 8]);
        legacy_comment.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        legacy_comment.extend_from_slice(&[0u8; 4]);
        assert!(ogg_packet_metadata_dangerous(
            &legacy_comment,
            legacy_comment.len(),
            false
        ));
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
            let crc = ogg_page_crc(&page, 0, page.len());
            page[22..26].copy_from_slice(&crc.to_le_bytes());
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
    fn ogg_bound_charges_ident_blocksize_packet_floor_and_flac_frames() {
        fn ogg_page_with_segments(segments: &[u8], body: &[u8], granule: i64) -> Vec<u8> {
            let mut page = Vec::new();
            page.extend_from_slice(b"OggS");
            page.push(0);
            page.push(0);
            page.extend_from_slice(&granule.to_le_bytes());
            page.extend_from_slice(&[0u8; 12]);
            page.push(segments.len() as u8);
            page.extend_from_slice(segments);
            page.extend_from_slice(body);
            let crc = ogg_page_crc(&page, 0, page.len());
            page[22..26].copy_from_slice(&crc.to_le_bytes());
            page
        }
        // Vorbis ident declaring 8192-sample minimum blocks
        // (bs0_exp = bs1_exp = 13): every packet — including the 100
        // crafted 1-byte packets behind forged granule 0 — decodes to
        // at least (1 << 13) >> 1 = 4096 frames. The old flat 32-frame
        // floor undercharged this by 128x.
        let mut ident = b"\x01vorbis".to_vec();
        ident.extend_from_slice(&[0u8; 4]); // version
        ident.push(2); // channels @11
        ident.extend_from_slice(&44_100u32.to_le_bytes()); // sample rate @12
        ident.extend_from_slice(&[0u8; 12]); // bitrates @16..28
        ident.push(0xDD); // bs0_exp = bs1_exp = 13 @28
        assert_eq!(ident.len(), 29);
        let mut segments = vec![29u8];
        segments.extend(std::iter::repeat_n(1u8, 100));
        let mut body = ident.clone();
        body.extend_from_slice(&vec![0u8; 100]);
        let page = ogg_page_with_segments(&segments, &body, 0);
        // 101 packets * 4096 frames * 8 B/frame (the stereo frame unit,
        // charged regardless of the declared channel count).
        assert_eq!(
            ogg_decoded_bound(&page),
            Some(101 * 4096 * DECODED_FRAME_BYTES)
        );
        // Same stream behind a tiny declared SHORT block (bs0_exp=6,
        // bs1_exp=13): the floor charges the LONG block per packet, so
        // a crafted long-block stream cannot hide behind `min`.
        let mut ident_short = ident.clone();
        ident_short[28] = 0xD6;
        let mut body_short = ident_short;
        body_short.extend_from_slice(&vec![0u8; 100]);
        let page_short = ogg_page_with_segments(&segments, &body_short, 0);
        assert_eq!(
            ogg_decoded_bound(&page_short),
            Some(101 * 4096 * DECODED_FRAME_BYTES),
            "packet floor charges the long block (max), not the short block (min)"
        );

        // OggFLAC: three constant-subframe-style frames whose headers
        // declare 4096 samples each (tiny payloads) must charge the
        // declared samples like a native FLAC stream, even under a
        // forged granule of 0 and a small compressed size.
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
        fn flac_frame(sequence: u8) -> Vec<u8> {
            // sync FF F8, blocksize enc 0xC (4096), sr enc 9, crc.
            let mut f = vec![0xFF, 0xF8, 0xC9, 0x08, sequence];
            let crc = crc8(&f);
            f.push(crc);
            f.extend_from_slice(&[0xAA; 4]); // tiny constant payload
            f
        }
        let mut header_packet = b"fLaC".to_vec();
        header_packet.extend_from_slice(&[0x80, 0, 0, 34]);
        header_packet.extend_from_slice(&vec![0u8; 34]);
        let mut segments = vec![header_packet.len() as u8];
        let mut body = header_packet;
        for i in 0..3u8 {
            let frame = flac_frame(i);
            segments.push(frame.len() as u8);
            body.extend_from_slice(&frame);
        }
        let page = ogg_page_with_segments(&segments, &body, 0);
        assert_eq!(
            ogg_decoded_bound(&page),
            Some(3 * 4096 * DECODED_FRAME_BYTES),
            "OggFLAC frames charge their declared block samples"
        );
    }

    #[test]
    fn ogg_bound_charges_each_chained_stream_at_its_own_ident_floor() {
        fn page(serial: u32, flags: u8, segments: &[u8], body: &[u8]) -> Vec<u8> {
            let mut p = Vec::new();
            p.extend_from_slice(b"OggS");
            p.push(0);
            p.push(flags);
            p.extend_from_slice(&0i64.to_le_bytes()); // granule 0 (forged low)
            p.extend_from_slice(&serial.to_le_bytes());
            p.extend_from_slice(&0u32.to_le_bytes()); // seq + crc placeholder
            p.extend_from_slice(&0u32.to_le_bytes());
            p.push(segments.len() as u8);
            p.extend_from_slice(segments);
            p.extend_from_slice(body);
            let crc = ogg_page_crc(&p, 0, p.len());
            p[22..26].copy_from_slice(&crc.to_le_bytes());
            p
        }
        fn ident(bs_byte: u8) -> Vec<u8> {
            let mut id = b"\x01vorbis".to_vec();
            id.extend_from_slice(&[0u8; 4]);
            id.push(2);
            id.extend_from_slice(&44_100u32.to_le_bytes());
            id.extend_from_slice(&[0u8; 12]);
            id.push(bs_byte);
            id
        }
        // Stream 1 (serial 111, BOS): short blocks (exp 6 -> 32
        // frames/packet), 2 packets. Stream 2 (serial 222, BOS):
        // long blocks (exp 13 -> 4096 frames/packet), 3 packets.
        // The packet floor must charge each stream at ITS ident:
        // a single global floor from the first stream undercharged
        // stream 2's packets 128x.
        let mut stream = page(111, 0x02, &[29, 1], &[ident(0x66), vec![0u8; 1]].concat());
        let page2 = page(
            222,
            0x02,
            &[29, 1, 1],
            &[ident(0xDD), vec![0u8; 2]].concat(),
        );
        stream.extend_from_slice(&page2);
        assert_eq!(
            ogg_decoded_bound(&stream),
            Some((2 * 32 + 3 * 4096) * DECODED_FRAME_BYTES),
            "each chained stream floored at its own ident blocksize"
        );

        // Chained stream reusing the SAME serial (BOS resets it).
        let mut stream = page(111, 0x02, &[29, 1], &[ident(0x66), vec![0u8; 1]].concat());
        let page2 = page(111, 0x02, &[29, 1], &[ident(0xDD), vec![0u8; 1]].concat());
        stream.extend_from_slice(&page2);
        assert_eq!(
            ogg_decoded_bound(&stream),
            Some((2 * 32 + 2 * 4096) * DECODED_FRAME_BYTES),
            "same-serial chained stream floored at its own ident blocksize"
        );
    }

    #[test]
    fn mp3_bound_extends_header_search_beyond_probe_window() {
        // Bare sync at 0 (probe-visible, gate-invalid header), then
        // >1 MiB of junk, then valid frames: the demuxer resync
        // scans past the probe window to EOF, so the bound must
        // find and charge those frames.
        let mut stream = vec![0xFF, 0xFB, 0x00, 0x00];
        stream.extend(vec![0u8; 1024 * 1024 + 100]);
        let mut frame = vec![0u8; 384];
        frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x94, 0x00]);
        for _ in 0..10 {
            stream.extend_from_slice(&frame);
        }
        assert_eq!(mp3_decoded_bound(&stream), Some(10 * 1152 * 8));
        assert_eq!(decoded_size_bound(&stream), 10 * 1152 * 8);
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
        streaminfo[10] = 0x0A;
        streaminfo[11] = 0xC4;
        streaminfo[12] = 0x40;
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
        // Junk + a >1 MiB ID3 tag before the FLAC: the probe strips the
        // tag (found within its window after the junk) and RESTARTS the
        // search after it, so the FLAC at >1 MiB from the stream start
        // is still recognised — the old offset-0-only strip missed it
        // and fell back to encoded*8.
        let big_id3 = id3_prefix(800 * 1024);
        let mut junk_tagged = vec![0u8; 300 * 1024];
        junk_tagged.extend_from_slice(&big_id3);
        junk_tagged.extend_from_slice(&flac);
        assert_eq!(
            decoded_size_bound(&junk_tagged),
            flac_bound + (300 * 1024 + big_id3.len()) as u64,
            "junk + oversized ID3 + FLAC bound from the post-tag offset"
        );
        // Chained ID3 tags at the start are all stripped.
        let mut chained = id3_prefix(100);
        chained.extend_from_slice(&id3_prefix(200));
        let chained_len = chained.len() as u64;
        chained.extend_from_slice(&flac);
        assert_eq!(
            decoded_size_bound(&chained),
            flac_bound + chained_len,
            "chained ID3 tags stripped, all charged"
        );
        // A format marker BEFORE an ID3 signature inside its metadata
        // wins (probe order): the FLAC branch governs — stripping the
        // late "ID3" would fall through to the encoded*8 fallback.
        let mut flac_with_late_id3 = flac.clone();
        flac_with_late_id3.extend_from_slice(b"ID3");
        flac_with_late_id3.extend_from_slice(&[0u8; 20]);
        assert_eq!(decoded_size_bound(&flac_with_late_id3), flac_bound);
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
    fn wav_adpcm_and_extensible_fmt_desync_is_rejected() {
        fn wav_with_fmt(fmt_data: &[u8]) -> Vec<u8> {
            let mut b = b"RIFF".to_vec();
            b.extend_from_slice(&((4 + 8 + fmt_data.len() + 8) as u32).to_le_bytes());
            b.extend_from_slice(b"WAVEfmt ");
            b.extend_from_slice(&(fmt_data.len() as u32).to_le_bytes());
            b.extend_from_slice(fmt_data);
            b.extend_from_slice(b"data");
            b.extend_from_slice(&0u32.to_le_bytes());
            b
        }
        fn fmt_core(tag: u16, bits: u16, total_len: usize) -> Vec<u8> {
            let mut f = vec![0u8; total_len];
            f[0..2].copy_from_slice(&tag.to_le_bytes());
            f[2..4].copy_from_slice(&1u16.to_le_bytes());
            f[4..8].copy_from_slice(&8000u32.to_le_bytes());
            f[8..12].copy_from_slice(&8000u32.to_le_bytes());
            f[12..14].copy_from_slice(&1u16.to_le_bytes());
            f[14..16].copy_from_slice(&bits.to_le_bytes());
            f
        }
        // ADPCM with declared length longer than symphonia's consumed
        // 18 + cbSize (32): the remainder would be re-parsed as a chunk.
        let mut adpcm_long = fmt_core(0x0002, 4, 52);
        adpcm_long[16..18].copy_from_slice(&32u16.to_le_bytes());
        assert!(declared_zero_sample_rate(&wav_with_fmt(&adpcm_long)));
        assert_eq!(decoded_size_bound(&wav_with_fmt(&adpcm_long)), u64::MAX);
        // ADPCM at exactly the consumed length is fine (with a
        // block_align meeting the MS ADPCM floor of 7 bytes/channel).
        let mut adpcm_ok = fmt_core(0x0002, 4, 50);
        adpcm_ok[16..18].copy_from_slice(&32u16.to_le_bytes());
        adpcm_ok[12..14].copy_from_slice(&256u16.to_le_bytes());
        assert!(!declared_zero_sample_rate(&wav_with_fmt(&adpcm_ok)));
        // Extensible with bits-per-coded-sample 0 reaches symphonia's
        // unreachable!() on the PCM subtype path: refused pre-probe.
        let ext_zero = fmt_core(0xFFFE, 0, 40);
        assert!(declared_zero_sample_rate(&wav_with_fmt(&ext_zero)));
        // Extensible at the consumed 40 bytes with nonzero bits is fine
        // (channel mask popcount matching the 1 declared channel).
        let mut ext_ok = fmt_core(0xFFFE, 16, 40);
        ext_ok[20..24].copy_from_slice(&1u32.to_le_bytes());
        assert!(!declared_zero_sample_rate(&wav_with_fmt(&ext_ok)));
        // Extensible declared longer than its consumed 40 desyncs too.
        let ext_long = fmt_core(0xFFFE, 16, 44);
        assert!(declared_zero_sample_rate(&wav_with_fmt(&ext_long)));
    }

    #[test]
    fn wav_alaw_mulaw_and_generic_fmt_desync_and_odd_list_are_rejected() {
        fn chunk(out: &mut Vec<u8>, id: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(id);
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
            if data.len() % 2 == 1 {
                out.push(0);
            }
        }
        fn fmt_data(tag: u16, bits: u16, total_len: usize, rate: u32) -> Vec<u8> {
            let mut f = vec![0u8; total_len];
            f[0..2].copy_from_slice(&tag.to_le_bytes());
            f[2..4].copy_from_slice(&1u16.to_le_bytes());
            f[4..8].copy_from_slice(&rate.to_le_bytes());
            f[8..12].copy_from_slice(&rate.to_le_bytes());
            f[12..14].copy_from_slice(&2u16.to_le_bytes());
            f[14..16].copy_from_slice(&bits.to_le_bytes());
            f
        }
        fn wav_with_chunks(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
            let mut body = b"WAVE".to_vec();
            for (id, data) in chunks {
                chunk(&mut body, id, data);
            }
            let mut b = b"RIFF".to_vec();
            b.extend_from_slice(&(body.len() as u32).to_le_bytes());
            b.extend_from_slice(&body);
            b
        }
        // A-law/µ-law with extra_size > 0: symphonia skips past the
        // declared 18-byte chunk into the following bytes — desync.
        for tag in [0x0006u16, 0x0007u16] {
            let mut alaw = fmt_data(tag, 16, 18, 8000);
            alaw[16..18].copy_from_slice(&8u16.to_le_bytes());
            let w = wav_with_chunks(&[(b"fmt ", &alaw), (b"data", &[])]);
            assert!(declared_zero_sample_rate(&w), "tag {tag:#x} extra>0");
            assert_eq!(decoded_size_bound(&w), u64::MAX);
            let ok = fmt_data(tag, 16, 18, 8000);
            let w = wav_with_chunks(&[(b"fmt ", &ok), (b"data", &[])]);
            assert!(!declared_zero_sample_rate(&w), "tag {tag:#x} extra=0");
        }
        // Generic desync: PCM declared 20 (symphonia consumes 16/18/40
        // only) and an MP3-format tag declared 18 (core-only consumption).
        let pcm20 = fmt_data(0x0001, 16, 20, 8000);
        assert!(declared_zero_sample_rate(&wav_with_chunks(&[
            (b"fmt ", &pcm20),
            (b"data", &[])
        ])));
        let mp3 = fmt_data(0x0055, 16, 18, 8000);
        assert!(declared_zero_sample_rate(&wav_with_chunks(&[
            (b"fmt ", &mp3),
            (b"data", &[])
        ])));
        // Odd LIST: symphonia consumes TWO pads (inner finish + top
        // alignment); the rate-0 fmt after both pads must be seen.
        let zero_fmt = fmt_data(0x0001, 16, 16, 0);
        let mut odd = b"RIFF".to_vec();
        odd.extend_from_slice(&0u32.to_le_bytes());
        odd.extend_from_slice(b"WAVE");
        chunk(&mut odd, b"LIST", b"INFOx"); // 5 bytes: chunk() adds ONE pad
        odd.push(0); // second pad (symphonia's inner finish pad)
        chunk(&mut odd, b"fmt ", &zero_fmt);
        chunk(&mut odd, b"data", &[]);
        let odd_size = (odd.len() - 8) as u32;
        odd[4..8].copy_from_slice(&odd_size.to_le_bytes());
        assert!(declared_zero_sample_rate(&odd), "rate-0 fmt after odd LIST");
        // Same odd LIST with a normal-rate fmt: no false positive, and
        // the decoded bound still finds the data chunk (4 B / 2 B = 2
        // frames * 8 B/frame = 16, plus the packet-buffer charge
        // min(1152 × block_align, 4 data bytes) = 4).
        let ok_fmt = fmt_data(0x0001, 16, 16, 8000);
        let mut odd_ok = b"RIFF".to_vec();
        odd_ok.extend_from_slice(&0u32.to_le_bytes());
        odd_ok.extend_from_slice(b"WAVE");
        chunk(&mut odd_ok, b"LIST", b"INFOx");
        odd_ok.push(0);
        chunk(&mut odd_ok, b"fmt ", &ok_fmt);
        chunk(&mut odd_ok, b"data", &[0, 0, 0, 0]);
        let odd_ok_size = (odd_ok.len() - 8) as u32;
        odd_ok[4..8].copy_from_slice(&odd_ok_size.to_le_bytes());
        assert!(!declared_zero_sample_rate(&odd_ok));
        assert_eq!(decoded_size_bound(&odd_ok), 20);
    }

    #[test]
    fn vorbis_setup_codebooks_are_prevalidated() {
        struct BitWriter {
            bytes: Vec<u8>,
            pos: usize,
        }
        impl BitWriter {
            fn write(&mut self, value: u32, n: u32) {
                for i in 0..n {
                    let bit = ((value >> i) & 1) as u8;
                    let idx = self.pos / 8;
                    if idx == self.bytes.len() {
                        self.bytes.push(0);
                    }
                    self.bytes[idx] |= bit << (self.pos % 8);
                    self.pos += 1;
                }
            }
        }
        fn ogg_page(payload: &[u8]) -> Vec<u8> {
            let mut p = b"OggS".to_vec();
            p.push(0);
            p.push(2);
            p.extend_from_slice(&0i64.to_le_bytes());
            p.extend_from_slice(&1234u32.to_le_bytes());
            p.extend_from_slice(&0u32.to_le_bytes());
            p.extend_from_slice(&0u32.to_le_bytes());
            let mut segs = Vec::new();
            let mut rem = payload.len();
            while rem >= 255 {
                segs.push(255u8);
                rem -= 255;
            }
            segs.push(rem as u8);
            p.push(segs.len() as u8);
            p.extend_from_slice(&segs);
            p.extend_from_slice(payload);
            let crc = ogg_page_crc(&p, 0, p.len());
            p[22..26].copy_from_slice(&crc.to_le_bytes());
            p
        }
        fn setup_packet(dimensions: u16, entries: u32) -> Vec<u8> {
            let mut bw = BitWriter {
                bytes: Vec::new(),
                pos: 0,
            };
            bw.write(0, 8); // one codebook
            bw.write(0x564342, 24);
            bw.write(u32::from(dimensions), 16);
            bw.write(entries, 24);
            bw.write(1, 1); // length-ordered
            bw.write(0, 5); // first length - 1
                            // One ordered round covering every entry.
            let num_bits = vorbis_ilog(entries);
            bw.write(entries, num_bits);
            bw.write(1, 4); // lookup type 1
            bw.write(0, 32); // min value
            bw.write(0, 32); // delta value
            bw.write(0, 4); // value_bits - 1
            bw.write(0, 1); // sequence_p
                            // Multiplicands are skipped by the validator from the
                            // computed lookup count; pad generously so benign parses
                            // complete (the dangerous cases return before the skip).
            for _ in 0..64 {
                bw.write(0, 8);
            }
            let mut pkt = b"\x05vorbis".to_vec();
            pkt.extend_from_slice(&bw.bytes);
            ogg_page(&pkt)
        }
        // Lookup-1 with dimensions 0 panics symphonia's float root.
        assert!(vorbis_setup_codebooks_dangerous(
            &setup_packet(0, 1),
            MAX_DECODED_SOUND_BYTES
        ));
        // 16.7M entries x 31 dimensions is ~2 GiB of f32 VQ table:
        // over the decoded budget before any packet decodes.
        assert!(vorbis_setup_codebooks_dangerous(
            &setup_packet(31, 16_777_215),
            MAX_DECODED_SOUND_BYTES
        ));
        // A benign small codebook (dims 2, entries 4) passes, and is
        // refused by a tiny allocation budget.
        assert!(!vorbis_setup_codebooks_dangerous(
            &setup_packet(2, 4),
            MAX_DECODED_SOUND_BYTES
        ));
        assert!(vorbis_setup_codebooks_dangerous(&setup_packet(2, 4), 16));
        // EVERY setup packet is checked: a dangerous SECOND setup
        // packet (here in a chained stream page) is caught even when
        // the first setup packet is benign.
        let mut chained = setup_packet(2, 4);
        chained.extend_from_slice(&setup_packet(0, 1));
        assert!(vorbis_setup_codebooks_dangerous(
            &chained,
            MAX_DECODED_SOUND_BYTES
        ));
        let mut two_benign = setup_packet(2, 4);
        two_benign.extend_from_slice(&setup_packet(2, 4));
        assert!(!vorbis_setup_codebooks_dangerous(
            &two_benign,
            MAX_DECODED_SOUND_BYTES
        ));
        // Non-Vorbis bytes are untouched by the validator.
        assert!(!vorbis_setup_codebooks_dangerous(
            &wav_bytes(16),
            MAX_DECODED_SOUND_BYTES
        ));
    }

    #[test]
    fn round51_codeword_assigned_budget_and_lookup0_transient_estimate() {
        struct BitWriter {
            bytes: Vec<u8>,
            pos: usize,
        }
        impl BitWriter {
            fn write(&mut self, value: u32, n: u32) {
                for i in 0..n {
                    let bit = ((value >> i) & 1) as u8;
                    let idx = self.pos / 8;
                    if idx == self.bytes.len() {
                        self.bytes.push(0);
                    }
                    self.bytes[idx] |= bit << (self.pos % 8);
                    self.pos += 1;
                }
            }
        }
        // One ordered lookup-0 codebook: dims 2, `entries` entries all
        // assigned length 1 in a single round.
        fn lookup0_packet(entries: u32) -> Vec<u8> {
            let mut bw = BitWriter {
                bytes: Vec::new(),
                pos: 0,
            };
            bw.write(0, 8); // one codebook
            bw.write(0x564342, 24);
            bw.write(2, 16); // dimensions
            bw.write(entries, 24);
            bw.write(1, 1); // length-ordered
            bw.write(0, 5); // first length - 1
            bw.write(entries, vorbis_ilog(entries));
            bw.write(0, 4); // lookup type 0
            let mut pkt = b"\x05vorbis".to_vec();
            pkt.extend_from_slice(&bw.bytes);
            pkt
        }
        // Transient builder vecs (8 B/entry) are charged for lookup-0
        // books too: 1000 entries charge 1000*(5 retained + 8
        // transient) + LUT, busting a 10_000 budget that a
        // retained-only estimate (~5_024) would pass.
        assert!(vorbis_setup_packet_codebooks_dangerous(
            &lookup0_packet(1000),
            10_000,
            None,
        ));
        assert!(!vorbis_setup_packet_codebooks_dangerous(
            &lookup0_packet(1000),
            MAX_DECODED_SOUND_BYTES,
            None,
        ));
        // Assigned-entries budget: one round claiming 2M assignments
        // is refused on the packet-wide budget even though the
        // retained+transient estimate alone (~26 MB) fits the cap.
        assert!(vorbis_setup_packet_codebooks_dangerous(
            &lookup0_packet(2_000_000),
            MAX_DECODED_SOUND_BYTES,
            None,
        ));
    }

    #[test]
    fn round51_mp3_no_valid_header_charges_resync_window() {
        // A bare sync candidate (probe-visible) with no gate-valid
        // frame header anywhere in the window: the bound is the
        // encoded*8 fallback PLUS one frame-byte charge per byte of
        // the resync window the demuxer scans (here the whole
        // 100_000-byte file, under the 1 MiB probe limit).
        let mut bytes = vec![0u8; 100_000];
        bytes[0] = 0xFF;
        bytes[1] = 0xFB;
        bytes[2] = 0x00; // bitrate index 0: not a gate-valid header
        bytes[3] = 0x00;
        assert_eq!(decoded_size_bound(&bytes), bytes.len() as u64 * 16);
    }

    #[test]
    fn round48_zero_length_codebook_and_oggflac_bos_retain_cases() {
        struct BitWriter {
            bytes: Vec<u8>,
            pos: usize,
        }
        impl BitWriter {
            fn write(&mut self, value: u32, n: u32) {
                for i in 0..n {
                    let bit = ((value >> i) & 1) as u8;
                    let idx = self.pos / 8;
                    if idx == self.bytes.len() {
                        self.bytes.push(0);
                    }
                    self.bytes[idx] |= bit << (self.pos % 8);
                    self.pos += 1;
                }
            }
        }
        fn ogg_page_flags(payload: &[u8], flags: u8) -> Vec<u8> {
            let mut p = b"OggS".to_vec();
            p.push(0);
            p.push(flags);
            p.extend_from_slice(&0i64.to_le_bytes());
            p.extend_from_slice(&1234u32.to_le_bytes());
            p.extend_from_slice(&0u32.to_le_bytes());
            p.extend_from_slice(&0u32.to_le_bytes());
            let mut segs = Vec::new();
            let mut rem = payload.len();
            while rem >= 255 {
                segs.push(255u8);
                rem -= 255;
            }
            segs.push(rem as u8);
            p.push(segs.len() as u8);
            p.extend_from_slice(&segs);
            p.extend_from_slice(payload);
            let crc = ogg_page_crc(&p, 0, p.len());
            p[22..26].copy_from_slice(&crc.to_le_bytes());
            p
        }
        // Zero-length codebook: sparse lengths with every present bit
        // clear (entries > 0, present_count == 0) is dangerous.
        {
            let mut bw = BitWriter {
                bytes: Vec::new(),
                pos: 0,
            };
            bw.write(0, 8); // one codebook
            bw.write(0x564342, 24);
            bw.write(2, 16); // dimensions
            bw.write(4, 24); // entries
            bw.write(0, 1); // unordered
            bw.write(1, 1); // sparse
            for _ in 0..4 {
                bw.write(0, 1); // present = 0 for every entry
            }
            let mut pkt = b"\x05vorbis".to_vec();
            pkt.extend_from_slice(&bw.bytes);
            assert!(
                vorbis_setup_packet_codebooks_dangerous(&pkt, MAX_DECODED_SOUND_BYTES, None),
                "all-zero codeword lengths are dangerous"
            );
            // Control: present codewords (ordered lengths [1, 1],
            // lookup 0) are not flagged by the zero-length rule.
            let mut bw = BitWriter {
                bytes: Vec::new(),
                pos: 0,
            };
            bw.write(0, 8);
            bw.write(0x564342, 24);
            bw.write(2, 16);
            bw.write(2, 24); // entries
            bw.write(1, 1); // ordered
            bw.write(0, 5); // first length 1
            bw.write(2, 2); // ilog(2) bits: 2 entries at length 1
            bw.write(0, 4); // lookup type 0
            let mut pkt = b"\x05vorbis".to_vec();
            pkt.extend_from_slice(&bw.bytes);
            assert!(
                !vorbis_setup_packet_codebooks_dangerous(&pkt, MAX_DECODED_SOUND_BYTES, None),
                "present codewords pass the zero-length rule"
            );
        }
        // OggFLAC verdict retention across a BOS whose first packet
        // is NOT an identification packet: the bare type-4 block
        // after the BOS is still judged as OggFLAC content.
        {
            // Bare OggFLAC metadata block: type 4 (VorbisComment)
            // with a vendor length past the end of the file.
            let mut bare = vec![0x84u8];
            bare.extend_from_slice(&4u32.to_le_bytes()[..3]); // block length 4
            bare.extend_from_slice(&u32::MAX.to_le_bytes()); // vendor length
            let mut stream = ogg_page_flags(b"fLaC", 2);
            stream.extend_from_slice(&ogg_page_flags(&bare, 2));
            assert!(
                ogg_metadata_lengths_dangerous(&stream),
                "bare block after failed-detect BOS retained OggFLAC verdict"
            );
            // Control: without a preceding fLaC identification the
            // same bare packet is not read as a metadata block.
            let control = ogg_page_flags(&bare, 2);
            assert!(
                !ogg_metadata_lengths_dangerous(&control),
                "bare block without OggFLAC identification is not metadata"
            );
            // Chained stream on the same serial whose first packet
            // successfully detects as non-FLAC (a Vorbis identification
            // packet): the previous stream's OggFLAC verdict is cleared,
            // so a later bare-block-shaped audio packet in the NEW
            // stream is not judged as FLAC metadata.
            let mut chained = ogg_page_flags(b"fLaC", 2);
            chained.extend_from_slice(&ogg_page_flags(b"\x01vorbis", 2));
            chained.extend_from_slice(&ogg_page_flags(&bare, 0));
            assert!(
                !ogg_metadata_lengths_dangerous(&chained),
                "successful non-FLAC detection after BOS clears the serial verdict"
            );
        }
    }

    #[test]
    fn vorbis_codeword_simulation_flags_only_panic_paths() {
        let simulated = |lens: &[u32]| {
            let mut sim = VorbisCodewordSim::default();
            for &len in lens {
                sim.push(len);
            }
            sim
        };
        // `[1, 1, 32]`: the len-1 tree saturates, the len-32 entry
        // escapes the overspecified check and symphonia underflows
        // `next_codeword[i - 1]` at `i == 0` — a panic, not an error.
        assert!(simulated(&[1, 1, 32]).panicked);
        // A length ≥ 33 indexes `[u32; 33]` out of bounds.
        assert!(simulated(&[33]).panicked);
        // Overspecified (`[1, 1, 1]`) and underspecified (`[5]`) are
        // graceful errors in symphonia — not dangerous.
        let overspecified = simulated(&[1, 1, 1, 32]);
        assert!(!overspecified.panicked && overspecified.stopped);
        assert!(!simulated(&[5]).panicked);
        // Valid complete codes pass clean.
        assert!(!simulated(&[1, 1]).panicked);
        assert!(!simulated(&[2, 2, 2, 2]).panicked);
        assert!(!simulated(&[0, 2, 2, 0, 2, 2]).panicked);
    }

    #[test]
    fn round33_vorbis_tail_seektable_adpcm_and_mp2_bounds() {
        struct BitWriter {
            bytes: Vec<u8>,
            pos: usize,
        }
        impl BitWriter {
            fn write(&mut self, value: u32, n: u32) {
                for i in 0..n {
                    // Zero-fill writes wider than 32 bits are all-zero
                    // in these builders; never shift by >= 32.
                    let bit = if i >= 32 { 0 } else { ((value >> i) & 1) as u8 };
                    let idx = self.pos / 8;
                    if idx == self.bytes.len() {
                        self.bytes.push(0);
                    }
                    self.bytes[idx] |= bit << (self.pos % 8);
                    self.pos += 1;
                }
            }
        }
        fn ogg_page(payload: &[u8]) -> Vec<u8> {
            let mut p = b"OggS".to_vec();
            p.push(0);
            p.push(2);
            p.extend_from_slice(&0i64.to_le_bytes());
            p.extend_from_slice(&1234u32.to_le_bytes());
            p.extend_from_slice(&0u32.to_le_bytes());
            p.extend_from_slice(&0u32.to_le_bytes());
            let mut segs = Vec::new();
            let mut rem = payload.len();
            while rem >= 255 {
                segs.push(255u8);
                rem -= 255;
            }
            segs.push(rem as u8);
            p.push(segs.len() as u8);
            p.extend_from_slice(&segs);
            p.extend_from_slice(payload);
            let crc = ogg_page_crc(&p, 0, p.len());
            p[22..26].copy_from_slice(&crc.to_le_bytes());
            p
        }
        fn ident_packet(channels: u8, bs1_exp: u8) -> Vec<u8> {
            let mut pkt = b"\x01vorbis".to_vec();
            pkt.extend_from_slice(&0u32.to_le_bytes()); // version
            pkt.push(channels);
            pkt.extend_from_slice(&44100u32.to_le_bytes()); // sample rate
            pkt.extend_from_slice(&[0u8; 12]); // bitrates
            pkt.push((bs1_exp << 4) | 6); // bs0_exp=6, bs1_exp
            ogg_page(&pkt)
        }
        // One lookup-0 codebook (dims 2, entries 4), then the tail.
        // `floor1` selects the floor shape; `x_values` are written at
        // `rangebits` each. Mapping indices are parameterised so each
        // out-of-range case differs from the clean case by one field.
        #[allow(clippy::too_many_arguments)]
        fn stream_with_tail(
            floor1: bool,
            rangebits: u32,
            x_values: &[u32],
            num_submaps: u32,
            mux: &[u32],
            submap_floor: u32,
            submap_residue: u32,
            couplings: &[(u32, u32)],
            mode_mapping: u32,
            blockflag: u32,
        ) -> Vec<u8> {
            stream_with_tail_params(
                floor1,
                rangebits,
                x_values,
                num_submaps,
                mux,
                submap_floor,
                submap_residue,
                couplings,
                mode_mapping,
                blockflag,
                4,
                0,
                0,
            )
        }
        #[allow(clippy::too_many_arguments)]
        fn stream_with_tail_params(
            floor1: bool,
            rangebits: u32,
            x_values: &[u32],
            num_submaps: u32,
            mux: &[u32],
            submap_floor: u32,
            submap_residue: u32,
            couplings: &[(u32, u32)],
            mode_mapping: u32,
            blockflag: u32,
            codebook_entries: u32,
            subbook_stored: u32,
            multiplier_bits: u32,
        ) -> Vec<u8> {
            let mut bw = BitWriter {
                bytes: Vec::new(),
                pos: 0,
            };
            bw.write(0, 8); // one codebook
            bw.write(0x564342, 24);
            bw.write(2, 16); // dimensions
            bw.write(codebook_entries, 24); // entries
            bw.write(0, 1); // unordered lengths
            bw.write(0, 1); // dense
            for _ in 0..codebook_entries {
                bw.write(0, 5); // codeword lengths
            }
            bw.write(0, 4); // lookup type 0
            bw.write(0, 6); // time transforms: 1
            bw.write(0, 16);
            bw.write(0, 6); // floors: 1
            if floor1 {
                bw.write(1, 16); // floor type 1
                bw.write(1, 5); // partitions
                bw.write(0, 4); // partition class 0
                bw.write(0, 3); // class dimensions - 1 (1)
                bw.write(0, 2); // subclass bits
                bw.write(subbook_stored, 8); // the single subbook slot
                bw.write(multiplier_bits, 2); // multiplier - 1
                bw.write(rangebits, 4);
                for &x in x_values {
                    bw.write(x, rangebits);
                }
            } else {
                bw.write(0, 16); // floor type 0
                bw.write(0, 8 + 16 + 16 + 6 + 8);
                bw.write(0, 4); // number_of_books - 1 (1)
                bw.write(0, 8); // book 0
            }
            bw.write(0, 6); // residues: 1
            bw.write(0, 16); // residue type 0
            bw.write(0, 24 + 24 + 24);
            bw.write(0, 6); // classifications - 1 (1)
            bw.write(0, 8); // classbook 0
            bw.write(0, 3); // mask low
            bw.write(0, 1); // mask flag: no high bits
            bw.write(0, 6); // mappings: 1
            bw.write(0, 16); // mapping type 0
            bw.write(u32::from(num_submaps > 1), 1);
            if num_submaps > 1 {
                bw.write(num_submaps - 1, 4);
            }
            bw.write(u32::from(!couplings.is_empty()), 1);
            if !couplings.is_empty() {
                bw.write((couplings.len() - 1) as u32, 8);
                // 2 channels: coupling fields are ilog(1) = 1 bit.
                for &(mag, ang) in couplings {
                    bw.write(mag, 1);
                    bw.write(ang, 1);
                }
            }
            bw.write(0, 2); // reserved
            for &m in mux {
                bw.write(m, 4);
            }
            for _ in 0..num_submaps {
                bw.write(0, 8); // unused
                bw.write(submap_floor, 8);
                bw.write(submap_residue, 8);
            }
            bw.write(0, 6); // modes: 1
            bw.write(blockflag, 1); // blockflag (0 = short, 1 = long)
            bw.write(0, 16); // window type
            bw.write(0, 16); // transform type
            bw.write(mode_mapping, 8);
            bw.write(1, 1); // framing bit
            let mut pkt = b"\x05vorbis".to_vec();
            pkt.extend_from_slice(&bw.bytes);
            let mut stream = ident_packet(2, 8);
            stream.extend_from_slice(&ogg_page(&pkt));
            stream
        }
        let clean = stream_with_tail(false, 0, &[], 1, &[], 0, 0, &[], 0, 0);
        assert!(
            !vorbis_setup_codebooks_dangerous(&clean, MAX_DECODED_SOUND_BYTES),
            "clean ident+setup must pass"
        );
        // Floor1: duplicate endpoint x (1<<rangebits) and duplicate 0
        // are dangerous; a clean unique x passes; rangebits reaching
        // the long-block exponent overflows the floor buffer. The
        // ident here is bs0_exp=6, bs1_exp=8: with a SHORT-block mode
        // the bs0 bound applies (rangebits >= 6 overflows the short
        // floor buffer), with only a long-block mode it does not.
        for (rangebits, xs, blockflag, dangerous, label) in [
            (4u32, &[16u32][..], 0u32, true, "duplicate endpoint"),
            (4, &[0][..], 0, true, "duplicate zero endpoint"),
            (4, &[5][..], 0, false, "clean floor1"),
            (5, &[5][..], 0, false, "rangebits < bs0_exp short mode"),
            (6, &[5][..], 0, true, "rangebits >= bs0_exp short mode"),
            (6, &[5][..], 1, false, "rangebits >= bs0_exp long-only mode"),
            (7, &[5][..], 1, false, "rangebits < bs1_exp long-only mode"),
            (8, &[5][..], 1, true, "rangebits >= bs1_exp"),
        ] {
            let stream = stream_with_tail(true, rangebits, xs, 1, &[], 0, 0, &[], 0, blockflag);
            assert_eq!(
                vorbis_setup_codebooks_dangerous(&stream, MAX_DECODED_SOUND_BYTES),
                dangerous,
                "floor1 {label}"
            );
        }
        // Floor1 multiplier vs subbook scalar range: a used subbook
        // (stored 1 = codebook 0) with `entries - 1` max scalar must
        // satisfy max_scalar * multiplier < 256 or render_line can
        // index past the 256-entry inverse-dB table. Multiplier bits
        // 3 = multiplier 4: entries 65 (max 64; 64*4 = 256) is
        // dangerous, entries 64 (63*4 = 252) is clean, and an UNUSED
        // subbook slot (stored 0) never produces a scalar at all.
        for (entries, subbook, multiplier_bits, dangerous, label) in [
            (
                65u32,
                1u32,
                3u32,
                true,
                "max scalar 64 x multiplier 4 = 256",
            ),
            (64, 1, 3, false, "max scalar 63 x multiplier 4 = 252"),
            (65, 0, 3, false, "unused subbook slot produces no scalar"),
            (300, 1, 0, true, "max scalar 299 x multiplier 1 >= 256"),
        ] {
            let stream = stream_with_tail_params(
                true,
                4,
                &[5],
                1,
                &[],
                0,
                0,
                &[],
                0,
                0,
                entries,
                subbook,
                multiplier_bits,
            );
            assert_eq!(
                vorbis_setup_codebooks_dangerous(&stream, MAX_DECODED_SOUND_BYTES),
                dangerous,
                "floor1 multiplier gate: {label}"
            );
        }
        // Chained stream on the SAME serial: the second stream's setup
        // packet must be judged against ITS ident (bs0_exp=6), not the
        // first stream's (bs0_exp=8). rangebits=6 short-mode setup is
        // dangerous under bs0=6 but clean under bs0=8; without the BOS
        // ident reset the seen-latch keeps bs0=8 and it passes.
        {
            let setup_page = |rangebits: u32, xs: &[u32]| {
                let full = stream_with_tail(true, rangebits, xs, 1, &[], 0, 0, &[], 0, 0);
                let start = full.windows(4).skip(1).position(|w| w == b"OggS").unwrap() + 1;
                full[start..].to_vec()
            };
            let ident_bs0 = |bs0: u8, bs1: u8| {
                let mut pkt = b"\x01vorbis".to_vec();
                pkt.extend_from_slice(&0u32.to_le_bytes());
                pkt.push(2);
                pkt.extend_from_slice(&44100u32.to_le_bytes());
                pkt.extend_from_slice(&[0u8; 12]);
                pkt.push((bs1 << 4) | bs0);
                ogg_page(&pkt)
            };
            // Control: bs0=8 ident + rangebits=6 setup is clean.
            let mut control = ident_bs0(8, 8);
            control.extend_from_slice(&setup_page(6, &[5]));
            assert!(
                !vorbis_setup_codebooks_dangerous(&control, MAX_DECODED_SOUND_BYTES),
                "rangebits 6 clean under bs0=8"
            );
            // Chained: bs0=8 stream (clean rangebits=5 setup), then a
            // BOS stream on the same serial with bs0=6 ident whose
            // rangebits=6 setup must be judged dangerous.
            let mut chained = ident_bs0(8, 8);
            chained.extend_from_slice(&setup_page(5, &[5]));
            chained.extend_from_slice(&ident_bs0(6, 8));
            chained.extend_from_slice(&setup_page(6, &[5]));
            assert!(
                vorbis_setup_codebooks_dangerous(&chained, MAX_DECODED_SOUND_BYTES),
                "chained setup judged against reset ident (bs0=6)"
            );
            // Round-48: a FAILED BOS ident (bs0=4 is symphonia-invalid)
            // must NOT replace the tracker: the retained first mapper
            // (bs0=6) still judges the next setup, so the rangebits=6
            // setup stays dangerous. (Erasing the tracker would leave
            // ident=None and skip the rangebits bound entirely.)
            {
                let mut failed_bos = ident_bs0(6, 8);
                failed_bos.extend_from_slice(&setup_page(5, &[5]));
                failed_bos.extend_from_slice(&ident_bs0(4, 8));
                failed_bos.extend_from_slice(&setup_page(6, &[5]));
                assert!(
                    vorbis_setup_codebooks_dangerous(&failed_bos, MAX_DECODED_SOUND_BYTES),
                    "failed BOS ident retains first mapper (bs0=6)"
                );
            }
            // Two ident packets on ONE BOS page: only the FIRST sets
            // the ident (symphonia consumes one ident per stream), so
            // the bs0=8 first ident wins and the rangebits=6 setup
            // stays clean; the second (bs0=6) ident on the same page
            // must not overwrite it.
            {
                let ident_pkt = |bs0: u8, bs1: u8| {
                    let mut pkt = b"\x01vorbis".to_vec();
                    pkt.extend_from_slice(&0u32.to_le_bytes());
                    pkt.push(2);
                    pkt.extend_from_slice(&44100u32.to_le_bytes());
                    pkt.extend_from_slice(&[0u8; 12]);
                    pkt.push((bs1 << 4) | bs0);
                    pkt
                };
                let payload = [ident_pkt(8, 8).as_slice(), ident_pkt(6, 8).as_slice()].concat();
                let mut page = b"OggS".to_vec();
                page.push(0);
                page.push(2); // BOS, both idents on this one page
                page.extend_from_slice(&0i64.to_le_bytes());
                page.extend_from_slice(&1234u32.to_le_bytes());
                page.extend_from_slice(&0u32.to_le_bytes());
                page.extend_from_slice(&0u32.to_le_bytes());
                page.push(2);
                page.push(29);
                page.push(29);
                page.extend_from_slice(&payload);
                let crc = ogg_page_crc(&page, 0, page.len());
                page[22..26].copy_from_slice(&crc.to_le_bytes());
                page.extend_from_slice(&setup_page(6, &[5]));
                assert!(
                    !vorbis_setup_codebooks_dangerous(&page, MAX_DECODED_SOUND_BYTES),
                    "second ident on the same BOS page must not overwrite the first (bs0=8)"
                );
            }
        }
        // Mapping/mode index bounds (each differs from clean by one field).
        for (stream, label) in [
            (
                stream_with_tail(false, 0, &[], 1, &[], 0, 1, &[], 0, 0),
                "submap residue >= residue count",
            ),
            (
                stream_with_tail(false, 0, &[], 1, &[], 1, 0, &[], 0, 0),
                "submap floor >= floor count",
            ),
            (
                stream_with_tail(false, 0, &[], 2, &[2, 0], 0, 0, &[], 0, 0),
                "mux >= num_submaps",
            ),
            (
                stream_with_tail(false, 0, &[], 2, &[1, 0], 0, 0, &[], 0, 0),
                "clean 2-submap mux",
            ),
            (
                stream_with_tail(false, 0, &[], 1, &[], 0, 0, &[(1, 1)], 0, 0),
                "coupling channels equal",
            ),
            (
                stream_with_tail(false, 0, &[], 1, &[], 0, 0, &[], 1, 0),
                "mode mapping >= mapping count",
            ),
        ] {
            let expected = !label.starts_with("clean");
            assert_eq!(
                vorbis_setup_codebooks_dangerous(&stream, MAX_DECODED_SOUND_BYTES),
                expected,
                "mapping case {label}"
            );
        }
        // Ordered codeword lengths: a zero round pushes the assigned
        // length to 33 for the covering round — dangerous.
        {
            let mut bw = BitWriter {
                bytes: Vec::new(),
                pos: 0,
            };
            bw.write(0, 8);
            bw.write(0x564342, 24);
            bw.write(2, 16);
            bw.write(4, 24); // entries
            bw.write(1, 1); // ordered
            bw.write(31, 5); // first length 32
            bw.write(0, vorbis_ilog(4)); // round 1: assigns nothing (len 32)
            bw.write(4, vorbis_ilog(4)); // round 2: assigns at len 33
            let mut pkt = b"\x05vorbis".to_vec();
            pkt.extend_from_slice(&bw.bytes);
            assert!(vorbis_setup_codebooks_dangerous(
                &ogg_page(&pkt),
                MAX_DECODED_SOUND_BYTES
            ));
        }
        // FLAC SEEKTABLE: decreasing sample numbers are dangerous,
        // non-decreasing (equal neighbours included) are not.
        let seek_block = |samples: &[u64]| {
            let mut data = vec![0x03u8];
            data.extend_from_slice(&((samples.len() * 18) as u32).to_be_bytes()[1..]);
            for &s in samples {
                data.extend_from_slice(&s.to_be_bytes());
                data.extend_from_slice(&[0u8; 10]);
            }
            data
        };
        assert!(flac_metadata_blocks_dangerous(
            &seek_block(&[100, 50]),
            1024
        ));
        assert!(!flac_metadata_blocks_dangerous(
            &seek_block(&[100, 100, 200]),
            1024
        ));
        // ADPCM u16-fit: a block_align whose scaled sample count
        // overflows u16, and a zero bits-per-sample divisor, are
        // refused pre-probe by the fmt gate.
        fn wav_adpcm(bits: u16, block_align: u16) -> Vec<u8> {
            let mut f = vec![0u8; 50];
            f[0..2].copy_from_slice(&0x0002u16.to_le_bytes()); // MS ADPCM
            f[2..4].copy_from_slice(&1u16.to_le_bytes()); // channels
            f[4..8].copy_from_slice(&8000u32.to_le_bytes());
            f[8..12].copy_from_slice(&8000u32.to_le_bytes());
            f[12..14].copy_from_slice(&block_align.to_le_bytes());
            f[14..16].copy_from_slice(&bits.to_le_bytes());
            f[16..18].copy_from_slice(&32u16.to_le_bytes()); // cbSize: consumed = 18 + 32
            let mut b = b"RIFF".to_vec();
            b.extend_from_slice(&((4 + 8 + f.len() + 8) as u32).to_le_bytes());
            b.extend_from_slice(b"WAVEfmt ");
            b.extend_from_slice(&(f.len() as u32).to_le_bytes());
            b.extend_from_slice(&f);
            b.extend_from_slice(b"data");
            b.extend_from_slice(&0u32.to_le_bytes());
            b
        }
        assert!(!declared_zero_sample_rate(&wav_adpcm(4, 256)));
        assert!(declared_zero_sample_rate(&wav_adpcm(4, u16::MAX)));
        assert!(declared_zero_sample_rate(&wav_adpcm(0, 256)));
        // MPEG2 Layer II: factor 144 and 1152 samples in all versions.
        // (128 kbps idx 12 @ 24000: 144*128000/24000 = 768. The 80 kbps
        // stereo combination this used to assert is one symphonia's
        // Layer II bitrate/mode table rejects — see below.)
        let mp2_mpeg2 = [0xFFu8, 0xF5, 0xC4, 0x00]; // MPEG2 L2, 128 kbps @ 24000
        assert_eq!(mp3_frame_header(&mp2_mpeg2, 0), Some((768, 1152)));
        // Layer II bitrate/mode rejections (symphonia's table): MPEG1
        // mono at 224 kbps (idx 12) and MPEG1 stereo at 32 kbps (idx 1)
        // are not frames — the walk must rescan, not jump.
        let mp2_mono_224 = [0xFFu8, 0xFD, 0xC0, 0xC0]; // MPEG1 L2, mono, 224 kbps @44100
        assert_eq!(mp3_frame_header(&mp2_mono_224, 0), None);
        let mp2_stereo_32 = [0xFFu8, 0xFD, 0x10, 0x00]; // MPEG1 L2, stereo, 32 kbps @44100
        assert_eq!(mp3_frame_header(&mp2_stereo_32, 0), None);
        // The valid neighbours stay accepted: MPEG1 mono 192 kbps
        // (idx 10) and MPEG1 stereo 64 kbps (idx 4).
        let mp2_mono_192 = [0xFFu8, 0xFD, 0xA0, 0xC0];
        assert!(mp3_frame_header(&mp2_mono_192, 0).is_some());
        let mp2_stereo_64 = [0xFFu8, 0xFD, 0x40, 0x00];
        assert!(mp3_frame_header(&mp2_stereo_64, 0).is_some());
        // MPEG1 Layer III unchanged: 144 / 1152. (128 kbps @48000: 144*128000/48000=384)
        let mp3_mpeg1 = [0xFFu8, 0xFB, 0x94, 0x00];
        assert_eq!(mp3_frame_header(&mp3_mpeg1, 0), Some((384, 1152)));
        // MPEG2 Layer III unchanged: 72 / 576. (128 kbps idx 12 @24000: 72*128000/24000=384)
        let mp3_mpeg2 = [0xFFu8, 0xF3, 0xC4, 0x00];
        assert_eq!(mp3_frame_header(&mp3_mpeg2, 0), Some((384, 576)));
    }

    #[test]
    fn mp2_invalid_bitrate_mode_header_rescans_instead_of_jumping() {
        // MPEG1 Layer II stereo 64 kbps @44100: 144*64000/44100 = 208 B.
        fn valid_frame() -> Vec<u8> {
            let mut f = vec![0u8; 208];
            f[..4].copy_from_slice(&[0xFF, 0xFD, 0x40, 0x00]);
            f
        }
        // One valid frame, then an invalid mono-224 kbps Layer II
        // header (its claimed 731 B frame would jump over the valid
        // frames behind it), then four more valid frames. Rejecting
        // the invalid header puts the walk in byte-scan resync mode:
        // all five valid frames are counted.
        let mut stream = valid_frame();
        stream.extend_from_slice(&[0xFF, 0xFD, 0xC0, 0xC0]);
        stream.extend_from_slice(&[0u8; 16]);
        for _ in 0..4 {
            stream.extend(valid_frame());
        }
        assert_eq!(mp3_decoded_bound(&stream), Some(5 * 1152 * 8));
    }

    #[test]
    fn mp3_bound_charges_candidates_nested_in_rejected_frame_bodies() {
        // A candidate whose following bytes are not a similar frame is
        // rejected by symphonia's strict probe, which rescans from its
        // second byte — candidates nested INSIDE its body are then
        // visited (and their bodies re-read). The bound charges per
        // candidate, so the nested candidate counts on top of the
        // outer frame it hides in.
        fn frame384() -> Vec<u8> {
            let mut f = vec![0u8; 384];
            f[..4].copy_from_slice(&[0xFF, 0xFB, 0x94, 0x00]); // MPEG1 L3 128k @48k
            f
        }
        let mut stream = frame384();
        // Nested candidate inside the first frame's body (a jump-walk
        // would skip its 384 bytes entirely).
        stream[100..104].copy_from_slice(&[0xFF, 0xFB, 0x94, 0x00]);
        for _ in 0..4 {
            stream.extend(frame384());
        }
        // outer (1) + nested (1) + trailing real frames (4) = 6 frames.
        assert_eq!(mp3_decoded_bound(&stream), Some(6 * 1152 * 8));
    }

    #[test]
    fn vorbis_type2_residue_submap_channel_sets_cross_checked() {
        struct BitWriter {
            bytes: Vec<u8>,
            pos: usize,
        }
        impl BitWriter {
            fn write(&mut self, value: u32, n: u32) {
                for i in 0..n {
                    // Zero writes wider than 32 bits (the 72-bit
                    // residue begin/end/partition fields) are all-zero.
                    let bit = if i >= 32 { 0 } else { ((value >> i) & 1) as u8 };
                    let idx = self.pos / 8;
                    if idx == self.bytes.len() {
                        self.bytes.push(0);
                    }
                    self.bytes[idx] |= bit << (self.pos % 8);
                    self.pos += 1;
                }
            }
        }
        fn ogg_page(payload: &[u8]) -> Vec<u8> {
            let mut p = b"OggS".to_vec();
            p.push(0);
            p.push(2);
            p.extend_from_slice(&0i64.to_le_bytes());
            p.extend_from_slice(&1234u32.to_le_bytes());
            p.extend_from_slice(&0u32.to_le_bytes());
            p.extend_from_slice(&0u32.to_le_bytes());
            let mut segs = Vec::new();
            let mut rem = payload.len();
            while rem >= 255 {
                segs.push(255u8);
                rem -= 255;
            }
            segs.push(rem as u8);
            p.push(segs.len() as u8);
            p.extend_from_slice(&segs);
            p.extend_from_slice(payload);
            let crc = ogg_page_crc(&p, 0, p.len());
            p[22..26].copy_from_slice(&crc.to_le_bytes());
            p
        }
        fn ident_packet(channels: u8) -> Vec<u8> {
            let mut pkt = b"\x01vorbis".to_vec();
            pkt.extend_from_slice(&0u32.to_le_bytes());
            pkt.push(channels);
            pkt.extend_from_slice(&44100u32.to_le_bytes());
            pkt.extend_from_slice(&[0u8; 12]);
            pkt.push((8 << 4) | 6);
            pkt
        }
        // channels + residue types + submaps (residue index per submap)
        // + mux per channel (only read when submaps > 1).
        fn stream(
            channels: u8,
            residue_types: &[u32],
            submap_residues: &[u32],
            mux: &[u32],
        ) -> Vec<u8> {
            let mut bw = BitWriter {
                bytes: Vec::new(),
                pos: 0,
            };
            bw.write(0, 8); // one codebook
            bw.write(0x564342, 24);
            bw.write(2, 16);
            bw.write(4, 24);
            bw.write(0, 1);
            bw.write(0, 1);
            for _ in 0..4 {
                bw.write(0, 5);
            }
            bw.write(0, 4); // lookup 0
            bw.write(0, 6); // time transforms: 1
            bw.write(0, 16);
            bw.write(0, 6); // floors: 1 (floor 0)
            bw.write(0, 16);
            bw.write(0, 8 + 16 + 16 + 6 + 8);
            bw.write(0, 4);
            bw.write(0, 8);
            bw.write((residue_types.len() - 1) as u32, 6);
            for &rt in residue_types {
                bw.write(rt, 16);
                bw.write(0, 24 + 24 + 24);
                bw.write(0, 6);
                bw.write(0, 8);
                bw.write(0, 3);
                bw.write(0, 1);
            }
            bw.write(0, 6); // mappings: 1
            bw.write(0, 16);
            bw.write(u32::from(submap_residues.len() > 1), 1);
            if submap_residues.len() > 1 {
                bw.write((submap_residues.len() - 1) as u32, 4);
            }
            bw.write(0, 1); // no couplings
            bw.write(0, 2); // reserved
            if submap_residues.len() > 1 {
                for &m in mux {
                    bw.write(m, 4);
                }
            }
            for &residue in submap_residues {
                bw.write(0, 8);
                bw.write(0, 8); // floor 0
                bw.write(residue, 8);
            }
            bw.write(0, 6); // modes: 1
            bw.write(0, 1);
            bw.write(0, 16);
            bw.write(0, 16);
            bw.write(0, 8);
            bw.write(1, 1);
            let mut pkt = b"\x05vorbis".to_vec();
            pkt.extend_from_slice(&bw.bytes);
            let mut clean = ogg_page(&ident_packet(channels));
            clean.extend_from_slice(&ogg_page(&pkt));
            clean
        }
        let dangerous = |s: &[u8]| vorbis_setup_codebooks_dangerous(s, MAX_DECODED_SOUND_BYTES);
        // Single submap type-2 over all channels: generic/count-2-from-0
        // paths both deinterleave correctly.
        assert!(
            !dangerous(&stream(4, &[2], &[0], &[])),
            "4ch 1-submap type2"
        );
        assert!(!dangerous(&stream(2, &[2], &[0], &[])), "2ch 0,1 type2");
        assert!(!dangerous(&stream(1, &[2], &[0], &[])), "1ch type2");
        // Type-2 submap set 0,1 (mux [1,1,0], submap1 is type2): fine.
        assert!(
            !dangerous(&stream(3, &[2, 0], &[1, 0], &[1, 1, 0])),
            "type2 set 0,1 of 3"
        );
        // Type-2 submap set 0,2 of 4: split at 0 then 2 lands exactly
        // on channels 0 and 2 — symphonia handles it.
        assert!(
            !dangerous(&stream(4, &[2, 0], &[0, 1], &[0, 1, 0, 1])),
            "type2 set 0,2 of 4"
        );
        // Type-2 submap set 1,2 of 3: a>0 mis-deinterleaves and
        // a+b>=n panics the split/index in symphonia.
        assert!(
            dangerous(&stream(3, &[2, 0], &[1, 0], &[0, 1, 1])),
            "type2 set 1,2 of 3"
        );
        // Type-2 submap set 1,3 of 4: a>0 (wrong channel) and a+b>=n.
        assert!(
            dangerous(&stream(4, &[2, 0], &[1, 0], &[0, 1, 0, 1])),
            "type2 set 1,3 of 4"
        );
        // Non-type2 residue with the same 1,2 set: per-channel reads,
        // no deinterleave — safe.
        assert!(
            !dangerous(&stream(3, &[0], &[0, 0], &[0, 1, 1])),
            "type0-only set 1,2 of 3"
        );
    }

    #[test]
    fn wav_extensible_channel_mask_popcount_must_match() {
        fn wav_extensible(channels: u16, mask: u32) -> Vec<u8> {
            let mut f = vec![0u8; 40];
            f[0..2].copy_from_slice(&0xFFFEu16.to_le_bytes());
            f[2..4].copy_from_slice(&channels.to_le_bytes());
            f[4..8].copy_from_slice(&8000u32.to_le_bytes());
            f[8..12].copy_from_slice(&32000u32.to_le_bytes());
            f[12..14].copy_from_slice(&(channels * 2).to_le_bytes());
            f[14..16].copy_from_slice(&16u16.to_le_bytes());
            f[16..18].copy_from_slice(&22u16.to_le_bytes()); // cbSize
            f[18..20].copy_from_slice(&16u16.to_le_bytes()); // valid bits
            f[20..24].copy_from_slice(&mask.to_le_bytes());
            // PCM sub-format GUID.
            f[24..40].copy_from_slice(&[
                0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38,
                0x9b, 0x71,
            ]);
            let mut b = b"RIFF".to_vec();
            b.extend_from_slice(&((4 + 8 + f.len() + 8) as u32).to_le_bytes());
            b.extend_from_slice(b"WAVEfmt ");
            b.extend_from_slice(&(f.len() as u32).to_le_bytes());
            b.extend_from_slice(&f);
            b.extend_from_slice(b"data");
            b.extend_from_slice(&0u32.to_le_bytes());
            b
        }
        // symphonia's `fix_channel_mask` adjusts these mismatches
        // shift-safely (too-few without the top bit, mask 0, too-many):
        // all pass the gate.
        assert!(
            !declared_zero_sample_rate(&wav_extensible(2, 0b01)),
            "popcount 1 < 2 without top bit: shift-safe adjustment"
        );
        assert!(
            !declared_zero_sample_rate(&wav_extensible(2, 0)),
            "mask 0: shift-safe adjustment"
        );
        assert!(
            !declared_zero_sample_rate(&wav_extensible(2, 0b111)),
            "popcount 3 > 2: excess top bits stripped"
        );
        assert!(!declared_zero_sample_rate(&wav_extensible(2, 0b11)));
        assert!(!declared_zero_sample_rate(&wav_extensible(1, 0b1)));
        // Shift-overflow shapes still fail closed: a top-bit mask with
        // too few ones (`<< 32` second shift) and a channel gap of
        // >= 32 (`1 << channel_diff` first shift).
        assert!(
            declared_zero_sample_rate(&wav_extensible(2, 0x8000_0000)),
            "top-bit mask, popcount 1 < 2 (fix_channel_mask shift-overflow shape)"
        );
        assert!(
            declared_zero_sample_rate(&wav_extensible(40, 0xFFFF_FFFF)),
            "popcount 32 != 40 (fix_channel_mask shift-overflow shape)"
        );
        assert!(
            declared_zero_sample_rate(&wav_extensible(40, 0)),
            "mask 0 with channel_diff 40 >= 32 (fix_channel_mask shift-overflow shape)"
        );
        // All-ones mask with popcount > channels: the too-many branch
        // strips top bits one by one — `!0xFFFF_FFFF` is 0, so
        // `31 - leading_ones` is 31 (no underflow) — leaving the low
        // `n_channels` bits (symphonia's own `fix_channel_mask` test
        // pins the 8-channel result to `0xFF`). Accepted pre-probe.
        assert!(
            !declared_zero_sample_rate(&wav_extensible(8, 0xFFFF_FFFF)),
            "all-ones mask, popcount 32 > 8: stripped to the low 8 bits"
        );
        assert!(
            !declared_zero_sample_rate(&wav_extensible(0, 0xFFFF_FFFF)),
            "all-ones mask, popcount 32 > 0: stripped to 0"
        );
        assert!(
            !declared_zero_sample_rate(&wav_extensible(32, 0xFFFF_FFFF)),
            "all-ones mask with 32 channels: diff 0, loop never runs"
        );
    }

    #[test]
    fn mp4_headers_are_not_a_probe_format() {
        // No ISO-MP4 reader is registered under the enabled symphonia
        // features, so mvhd box contents (well- or malformed) never
        // short-circuit the bound: with no embedded probe-visible
        // stream, every shape is just the PCM fallback, and malformed
        // box sizes cannot panic the walk (there is none).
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
        let mut bad = Vec::new();
        bad.extend_from_slice(&4u32.to_be_bytes());
        bad.extend_from_slice(b"mvhd");
        bad.extend_from_slice(&[0u8; 20]);
        let bad = mp4_with_moov_children(&bad);
        assert_eq!(decoded_size_bound(&bad), bad.len() as u64 * 8);
        let mut bad64 = Vec::new();
        bad64.extend_from_slice(&1u32.to_be_bytes());
        bad64.extend_from_slice(b"mvhd");
        bad64.extend_from_slice(&8u64.to_be_bytes());
        bad64.extend_from_slice(&[0u8; 20]);
        let bad64 = mp4_with_moov_children(&bad64);
        assert_eq!(decoded_size_bound(&bad64), bad64.len() as u64 * 8);
        // A valid mvhd timescale/duration is likewise ignored: nothing
        // in the MP4 container is probe-visible.
        let mut huge = Vec::new();
        huge.extend_from_slice(&1u32.to_be_bytes());
        huge.extend_from_slice(b"mvhd");
        huge.extend_from_slice(&u64::MAX.to_be_bytes());
        let mut mvhd = vec![0u8; 20];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&60_000u32.to_be_bytes());
        huge.extend_from_slice(&mvhd);
        let huge = mp4_with_moov_children(&huge);
        // The 0xFF bytes of the u64::MAX size field are a probe-visible
        // MP3 sync candidate at offset 40, so this shape takes the MP3
        // no-valid-header path: encoded*8 fallback plus the resync
        // window charge (28 remaining bytes × 8). The mvhd duration
        // itself is still ignored.
        assert_eq!(
            decoded_size_bound(&huge),
            huge.len() as u64 * 8 + (huge.len() as u64 - 40) * 8
        );
        // But an MP3 stream EMBEDDED in the MP4 container is exactly
        // what the probe would select: bound by its frames, charged
        // from the sync offset — not by any mvhd duration.
        let mut embedded = mp4_with_moov_children(&[]);
        let container_len = embedded.len() as u64;
        let mut frame = vec![0u8; 384];
        frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x94, 0x00]);
        for _ in 0..10 {
            embedded.extend_from_slice(&frame);
        }
        assert_eq!(decoded_size_bound(&embedded), 10 * 1152 * 8 + container_len);
    }

    #[test]
    fn zero_sample_rate_is_rejected_pre_bound_and_at_decode() {
        // WAV with a fmt sample rate of 0 (patched into the fixture at
        // the fmt rate offset 24): pre-bound fails closed, and the
        // capped decode rejects instead of building a rate-0 sound
        // kira would never advance.
        let mut wav = wav_bytes(100);
        wav[24..28].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(decoded_size_bound(&wav), u64::MAX);
        let wav_arc: std::sync::Arc<[u8]> = std::sync::Arc::from(wav);
        assert!(decode_sound_capped(&wav_arc, MAX_DECODED_SOUND_BYTES).is_err());
        // FLAC with STREAMINFO rate 0 and frame headers whose rate
        // encoding is also 0 ("use STREAMINFO"): pre-bound fails
        // closed even though the frames carry a verified total.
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
        let mut flac = b"fLaC".to_vec();
        flac.extend_from_slice(&[0x80, 0, 0, 34]);
        let mut streaminfo = vec![0u8; 34];
        // Rate stays 0; total samples 12000 at bytes 13..18.
        streaminfo[14..18].copy_from_slice(&12_000u32.to_be_bytes());
        flac.extend_from_slice(&streaminfo);
        // Frame: blocksize enc 0xC, sample-rate enc 0, channels enc 0,
        // bps enc 4 (desc 0xC008), coded sequence 0, CRC-8.
        let mut frame = vec![0xFF, 0xF8, 0xC0, 0x08, 0];
        frame.push(crc8(&frame));
        frame.extend_from_slice(&[0xAA; 8]);
        flac.extend_from_slice(&frame);
        assert_eq!(decoded_size_bound(&flac), u64::MAX);
    }

    #[test]
    fn zero_rate_in_later_headers_is_rejected() {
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
        fn explicit_frame(sequence: u8) -> Vec<u8> {
            // blocksize enc 0xC, sample-rate enc 9 (44100), CRC-8.
            let mut f = vec![0xFF, 0xF8, 0xC9, 0x08, sequence];
            f.push(crc8(&f));
            f.extend_from_slice(&[0xAA; 8]);
            f
        }
        fn streaminfo(rate: u32, total: u32) -> Vec<u8> {
            let mut si = vec![0u8; 34];
            si[10] = (rate >> 12) as u8;
            si[11] = (rate >> 4) as u8;
            si[12] = ((rate & 0xF) << 4) as u8;
            si[14..18].copy_from_slice(&total.to_be_bytes());
            si
        }
        // FLAC: STREAMINFO is the SECOND metadata block (first is a
        // PADDING block) with rate 0, frames explicit-rate: still zero.
        let mut flac = b"fLaC".to_vec();
        flac.extend_from_slice(&[0x01, 0, 0, 4]); // type 1, not last, len 4
        flac.extend_from_slice(&[0xAA; 4]);
        flac.extend_from_slice(&[0x80, 0, 0, 34]); // STREAMINFO, last
        flac.extend_from_slice(&streaminfo(0, 12_000));
        for i in 0..3 {
            flac.extend_from_slice(&explicit_frame(i));
        }
        assert_eq!(decoded_size_bound(&flac), u64::MAX);
        assert!(declared_zero_sample_rate(&flac));
        // FLAC: valid first STREAMINFO, rate-0 second STREAMINFO.
        let mut flac2 = b"fLaC".to_vec();
        flac2.extend_from_slice(&[0x00, 0, 0, 34]); // STREAMINFO, not last
        flac2.extend_from_slice(&streaminfo(44_100, 12_000));
        flac2.extend_from_slice(&[0x80, 0, 0, 34]); // STREAMINFO, last, rate 0
        flac2.extend_from_slice(&streaminfo(0, 12_000));
        for i in 0..3 {
            flac2.extend_from_slice(&explicit_frame(i));
        }
        assert_eq!(decoded_size_bound(&flac2), u64::MAX);
        assert!(declared_zero_sample_rate(&flac2));
        // WAV: a SECOND fmt chunk before data declaring rate 0 (the
        // first fmt — rate 8000 — is what the old check read).
        let mut wav = wav_bytes(100);
        let data_at = wav.windows(4).position(|w| w == b"data").unwrap();
        let mut fmt2 = b"fmt ".to_vec();
        fmt2.extend_from_slice(&16u32.to_le_bytes());
        fmt2.extend_from_slice(&1u16.to_le_bytes());
        fmt2.extend_from_slice(&1u16.to_le_bytes());
        fmt2.extend_from_slice(&0u32.to_le_bytes()); // rate 0
        fmt2.extend_from_slice(&0u32.to_le_bytes());
        fmt2.extend_from_slice(&2u16.to_le_bytes());
        fmt2.extend_from_slice(&16u16.to_le_bytes());
        wav.splice(data_at..data_at, fmt2);
        assert_eq!(decoded_size_bound(&wav), u64::MAX);
        assert!(declared_zero_sample_rate(&wav));
        // OGG: helpers to build one BOS page per packet.
        fn ogg_page(payload: &[u8]) -> Vec<u8> {
            let mut p = b"OggS".to_vec();
            p.push(0); // version
            p.push(2); // BOS
            p.extend_from_slice(&0i64.to_le_bytes()); // granule
            p.extend_from_slice(&1234u32.to_le_bytes()); // serial
            p.extend_from_slice(&0u32.to_le_bytes()); // sequence
            p.extend_from_slice(&0u32.to_le_bytes()); // crc (stamped below)
            let mut segs = Vec::new();
            let mut rem = payload.len();
            while rem >= 255 {
                segs.push(255u8);
                rem -= 255;
            }
            segs.push(rem as u8);
            p.push(segs.len() as u8);
            p.extend_from_slice(&segs);
            p.extend_from_slice(payload);
            let crc = ogg_page_crc(&p, 0, p.len());
            p[22..26].copy_from_slice(&crc.to_le_bytes());
            p
        }
        fn vorbis_id(rate: u32) -> Vec<u8> {
            let mut pkt = vec![0x01u8];
            pkt.extend_from_slice(b"vorbis");
            pkt.extend_from_slice(&0u32.to_le_bytes());
            pkt.push(1); // channels
            pkt.extend_from_slice(&rate.to_le_bytes());
            pkt.extend_from_slice(&[0u8; 12]);
            pkt.push(1); // framing bit
            pkt
        }
        let ogg_zero = ogg_page(&vorbis_id(0));
        assert_eq!(decoded_size_bound(&ogg_zero), u64::MAX);
        assert!(declared_zero_sample_rate(&ogg_zero));
        let ogg_ok = ogg_page(&vorbis_id(8000));
        assert_ne!(decoded_size_bound(&ogg_ok), u64::MAX);
        assert!(!declared_zero_sample_rate(&ogg_ok));
        // OggFLAC: fLaC packet carrying a rate-0 STREAMINFO.
        let mut flac_pkt = b"fLaC".to_vec();
        flac_pkt.extend_from_slice(&[0x80, 0, 0, 34]);
        flac_pkt.extend_from_slice(&streaminfo(0, 1000));
        let ogg_flac = ogg_page(&flac_pkt);
        assert_eq!(decoded_size_bound(&ogg_flac), u64::MAX);
        assert!(declared_zero_sample_rate(&ogg_flac));
        // ID3 signature starting at LIMIT-2 (2 of its 3 bytes inside
        // the probe window): the tag is stripped (window resets after
        // it) and the zero-rate WAV behind it is still caught.
        let mut tagged = vec![0u8; PROBE_SEARCH_LIMIT - 2];
        tagged.extend_from_slice(b"ID3");
        tagged.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0]); // v3, flags 0, size 0
        assert_eq!(
            find_id3v2_in_window(&tagged, PROBE_SEARCH_LIMIT),
            Some(PROBE_SEARCH_LIMIT - 2)
        );
        let mut wav0 = wav_bytes(100);
        wav0[24..28].copy_from_slice(&0u32.to_le_bytes());
        tagged.extend_from_slice(&wav0);
        assert!(declared_zero_sample_rate(&tagged));
        assert_eq!(decoded_size_bound(&tagged), u64::MAX);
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

    #[test]
    fn decoded_cache_evicts_unreferenced_lru_entries_when_over_plan() {
        let mut player = mock_player();
        // An idle (unreferenced) entry holding the fake-full budget:
        // a fresh decode must evict it instead of being refused.
        let old_bytes: std::sync::Arc<[u8]> = std::sync::Arc::from(wav_bytes(64));
        let old_data = decode_sound_capped(&old_bytes, MAX_DECODED_SOUND_BYTES).unwrap();
        let old_size = std::mem::size_of_val(&*old_data.frames) as u64;
        let old_key: DecodedKey = (
            "old.wav".to_string(),
            old_bytes.len() as u64,
            fnv1a64(&old_bytes),
        );
        player.decoded_cache_bytes = MAX_DECODED_PLAN_BYTES;
        player
            .decoded_cache
            .insert(old_key.clone(), (old_data, old_size));
        player.touch_decoded_cache(&old_key);
        let fresh: std::sync::Arc<[u8]> = std::sync::Arc::from(wav_bytes(32));
        let handle = player.play_candidate_bytes("Fresh", "fresh.wav", &fresh, 1.0, 1.0);
        assert!(handle.is_some(), "fresh sound admitted after LRU eviction");
        assert!(
            !player.decoded_cache.contains_key(&old_key),
            "least-recent unreferenced entry evicted"
        );
    }

    #[test]
    fn decoded_sound_negative_caches_deterministic_failures_only() {
        let mut player = mock_player();
        // Undecodable bytes: the same deterministic failure must be
        // remembered (content-keyed) instead of re-decoding on every
        // replan/advance.
        let bad: std::sync::Arc<[u8]> = std::sync::Arc::from(vec![7u8; 4096]);
        let bad_key: DecodedKey = ("bad.wav".to_string(), bad.len() as u64, fnv1a64(&bad));
        assert!(player.decoded_sound("Bad", "bad.wav", &bad).is_none());
        assert!(
            player.decoded_failures.contains(&bad_key),
            "deterministic decode failure is negative-cached"
        );
        assert!(player.decoded_sound("Bad", "bad.wav", &bad).is_none());
        assert_eq!(player.decoded_failures.len(), 1);
        // Same bytes under a recycled Arc (content key, not pointer):
        let bad2: std::sync::Arc<[u8]> = std::sync::Arc::from(vec![7u8; 4096]);
        assert!(player.decoded_sound("Bad", "bad.wav", &bad2).is_none());
        assert_eq!(player.decoded_failures.len(), 1, "same content, one entry");
        // An aggregate-budget refusal is NOT deterministic: it must
        // not be negative-cached, because a later eviction may admit
        // the same sound. Fake an exhausted budget with no evictable
        // entry (the bad key's bytes charge nothing).
        player.decoded_cache_bytes = MAX_DECODED_PLAN_BYTES;
        let fresh: std::sync::Arc<[u8]> = std::sync::Arc::from(wav_bytes(32));
        let fresh_key: DecodedKey = ("fresh.wav".to_string(), fresh.len() as u64, fnv1a64(&fresh));
        assert!(player.decoded_sound("Fresh", "fresh.wav", &fresh).is_none());
        assert!(
            !player.decoded_failures.contains(&fresh_key),
            "aggregate-budget refusal is not negative-cached"
        );
        // stop_all resets the negative cache with the decoded cache.
        player.stop_all();
        assert!(player.decoded_failures.is_empty());
    }
}
