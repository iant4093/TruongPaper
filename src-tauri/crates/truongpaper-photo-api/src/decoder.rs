//! EXIF orientation-aware dimension inspector and `<= 8192px` `wgpu` texture decoder.
//!
//! `imagesize` reads raw SOF dimensions and ignores EXIF `Orientation` 5-8, so a portrait shot
//! stored as a landscape sensor buffer would be misclassified. These helpers apply the tag, and
//! clamp decoded textures to `min(device limit, 8192)` so `wgpu::Device::create_texture` never
//! panics on stitched panoramas or high-resolution bodies.

use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageReader, RgbaImage};
use std::fs::File;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use crate::error::{PhotoApiError, PhotoApiResult};

/// Hard ceiling for any decoded texture edge.
pub const MAX_TEXTURE_DIMENSION: u32 = 8192;
/// Floor for the clamp, so a bogus device limit cannot shrink photos to thumbnails.
pub const MIN_TEXTURE_DIMENSION: u32 = 2048;
/// Largest decoder edge accepted before any pixel allocation (crafted headers declaring
/// gigapixel dimensions are rejected instead of forcing a multi-gigabyte allocation).
pub const MAX_DECODE_DIMENSION: u32 = 16384;
/// Largest total decoded byte size accepted before allocation.
pub const MAX_DECODE_BYTES: u64 = 512 * 1024 * 1024;
/// Largest WebP `EXIF` chunk accepted before a decoder is created. The `image` crate's
/// WebP wrapper reads the whole EXIF chunk into memory when `orientation()` is asked for
/// (sized by the chunk's untrusted u32 length, under image-webp's default
/// `usize::MAX` memory limit, which the `image` wrapper does not expose a setter for), so
/// the RIFF chunk table is pre-scanned and an oversized EXIF chunk is rejected up front.
pub const MAX_WEBP_EXIF_BYTES: u64 = 8 * 1024 * 1024;

/// Result of the WebP prescan: the EXIF-over-limit verdict plus the
/// retained-allocation features (animated canvas, lossless/ALPH presence)
/// the decode limit check needs.
#[derive(Debug, Default, Clone, Copy)]
struct WebpPrescan {
    /// An `EXIF` chunk exceeds [`MAX_WEBP_EXIF_BYTES`], or the scan budget
    /// ran out before the walk finished (fail closed: chunks beyond the
    /// budget are assumed present, mirroring image-webp's registration of
    /// ANMF/EXIF subchunks the decoder would reach).
    over_exif_limit: bool,
    is_webp: bool,
    animated: bool,
    canvas: Option<(u32, u32)>,
    has_vp8l: bool,
    alph_lossless: bool,
}

/// Whether the seekable input is a WebP whose `EXIF` RIFF chunk exceeds
/// [`MAX_WEBP_EXIF_BYTES`]. Only chunk headers are read (8 bytes per chunk, seeking over
/// payloads); the reader position is restored before returning.
fn webp_exif_chunk_over_limit<R: BufRead + Seek>(reader: &mut R) -> bool {
    webp_prescan(reader).over_exif_limit
}

fn webp_prescan<R: BufRead + Seek>(reader: &mut R) -> WebpPrescan {
    let mut out = WebpPrescan::default();
    let Ok(start) = reader.stream_position() else {
        return out;
    };
    let restore = |reader: &mut R| {
        let _ = reader.seek(SeekFrom::Start(start));
    };
    // Iteration budget for the chunk walks below: each iteration reads one
    // 8-byte chunk header, so the number of headers that can exist in the
    // remaining stream is `remaining/8`; cap that further at an absolute
    // 1<<20 iterations so a header-stuffed (or seek-stuffed) stream cannot
    // turn the prescan into unbounded seek/read work. Past the budget the
    // prescan FAILS CLOSED (flagged over-limit): image-webp registers
    // ANMF/EXIF subchunks the decoder reaches beyond anything this scan
    // covered, so an unscanned suffix is assumed to carry an oversized
    // EXIF rather than letting `orientation()` materialize it.
    let mut iter_budget: usize = match reader.seek(SeekFrom::End(0)) {
        Ok(end) => {
            let _ = reader.seek(SeekFrom::Start(start));
            (end.saturating_sub(start) / 8)
                .saturating_add(1)
                .min(1 << 20) as usize
        }
        Err(_) => {
            let _ = reader.seek(SeekFrom::Start(start));
            1 << 20
        }
    };
    // All offsets below are RELATIVE to the saved start position: the reader may be
    // positioned mid-stream (embedded image), and absolute offsets would scan the
    // wrong bytes (and restore to the wrong place only by luck).
    let mut header = [0u8; 12];
    if reader.read_exact(&mut header).is_err() {
        restore(reader);
        return out;
    }
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WEBP" {
        restore(reader);
        return out;
    }
    out.is_webp = true;
    let mut riff_end = u64::from(u32::from_le_bytes([
        header[4], header[5], header[6], header[7],
    ]))
    .saturating_add(8);
    let read_chunk_at = |reader: &mut R, rel: u64| -> Option<([u8; 4], u64)> {
        reader
            .seek(SeekFrom::Start(start.saturating_add(rel)))
            .ok()?;
        let mut chunk = [0u8; 8];
        reader.read_exact(&mut chunk).ok()?;
        Some((
            [chunk[0], chunk[1], chunk[2], chunk[3]],
            u64::from(u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]])),
        ))
    };
    let read_byte_at = |reader: &mut R, rel: u64| -> Option<u8> {
        reader
            .seek(SeekFrom::Start(start.saturating_add(rel)))
            .ok()?;
        let mut b = [0u8; 1];
        reader.read_exact(&mut b).ok()?;
        Some(b[0])
    };
    let mut seen_top_alph = false;
    let mut offset = 12u64;
    // Mirror image-webp's header bound: its scan loop runs `while position <
    // max_position` and reads a full 8-byte header there, so a header
    // STARTING at `riff_end-7..riff_end-1` is reachable by the decoder even
    // though it extends past the nominal end. Requiring `offset+8 <= end`
    // here missed exactly those trailing headers.
    while offset < riff_end {
        if iter_budget == 0 {
            // Budget exhausted mid-walk: fail closed (see the budget note).
            out.over_exif_limit = true;
            restore(reader);
            return out;
        }
        iter_budget -= 1;
        let Some((fourcc, size)) = read_chunk_at(reader, offset) else {
            break;
        };
        // Mirror the decoder's bound: image-webp's VP8X branch scans up to
        // `riff_size - 12` bytes past the VP8X payload, i.e. `riff_end` extended by
        // the VP8X chunk's rounded size. A chunk planted in that extension is
        // reachable by the decoder, so the prescan must reach it too.
        if offset == 12 && &fourcc == b"VP8X" {
            riff_end =
                riff_end.saturating_add(u64::from((size as u32).saturating_add((size as u32) & 1)));
            // Retained-allocation features from the VP8X payload: animation
            // flag (byte 0, bit 1) and canvas (24-bit LE w-1/h-1 at +4/+7).
            if let Some(flags) = read_byte_at(reader, offset + 8) {
                out.animated = flags & 0x02 != 0;
            }
            let canvas = read_byte_at(reader, offset + 12)
                .zip(read_byte_at(reader, offset + 13))
                .zip(read_byte_at(reader, offset + 14))
                .zip(read_byte_at(reader, offset + 15))
                .zip(read_byte_at(reader, offset + 16))
                .zip(read_byte_at(reader, offset + 17));
            if let Some((((((w0, w1), w2), h0), h1), h2)) = canvas {
                out.canvas = Some((
                    (u32::from(w0) | (u32::from(w1) << 8) | (u32::from(w2) << 16)) + 1,
                    (u32::from(h0) | (u32::from(h1) << 8) | (u32::from(h2) << 16)) + 1,
                ));
            }
        }
        if &fourcc == b"VP8L" {
            out.has_vp8l = true;
        }
        if &fourcc == b"ALPH" && !seen_top_alph {
            seen_top_alph = true;
            if size >= 1 && read_byte_at(reader, offset + 8).is_some_and(|b| b & 0b11 == 1) {
                out.alph_lossless = true;
            }
        }
        if &fourcc == b"EXIF" && size > MAX_WEBP_EXIF_BYTES {
            out.over_exif_limit = true;
            restore(reader);
            return out;
        }
        // Descend ANMF frames: image-webp registers the first frame's subchunks as
        // top-level chunks, so an oversized EXIF subchunk inside an ANMF payload
        // (after its 16-byte frame header) is reachable by `orientation()` exactly
        // like a top-level EXIF. Scan subchunk headers within this ANMF's bounds.
        if &fourcc == b"ANMF" && size > 16 {
            // Claimed (UNCLIPPED) ANMF end: image-webp registers the first
            // frame's first two subchunks using the claimed frame range, so
            // a subchunk header inside the claimed end but past `riff_end`
            // is still reachable. Gate mirroring its loop: the first
            // subchunk is read unconditionally, the second only while the
            // advanced position still fits a header inside the claimed end;
            // beyond the first two, keep the stricter riff-clipped scan.
            let claimed_end = offset.saturating_add(8 + size);
            let clipped_end = claimed_end.min(riff_end);
            let mut sub = offset.saturating_add(8 + 16);
            let mut seen = 0usize;
            // image-webp registers the first frame's first TWO subchunks by
            // reading headers SEQUENTIALLY (no seek between them): the
            // second header is read at the first subchunk's PAYLOAD start,
            // even though it is registered under the assumed offset after
            // the first subchunk's claimed payload. Mirror that here: the
            // second read happens at that sequential payload-start position
            // while `sub` keeps advancing by the assumed offsets.
            let mut first_payload_start: Option<u64> = None;
            loop {
                if iter_budget == 0 {
                    // Budget exhausted inside ANMF subchunks: fail closed
                    // (an oversized EXIF subchunk may sit beyond the scan).
                    out.over_exif_limit = true;
                    restore(reader);
                    return out;
                }
                iter_budget -= 1;
                let readable = if seen == 0 {
                    true
                } else if seen == 1 {
                    sub.saturating_add(8) <= claimed_end
                } else {
                    sub.saturating_add(8) <= clipped_end
                };
                if !readable {
                    break;
                }
                let read_at = if seen == 1 {
                    first_payload_start.unwrap_or(sub)
                } else {
                    sub
                };
                let Some((sub_fourcc, sub_size)) = read_chunk_at(reader, read_at) else {
                    break;
                };
                if seen == 0 {
                    first_payload_start = Some(sub.saturating_add(8));
                }
                if &sub_fourcc == b"VP8L" {
                    out.has_vp8l = true;
                }
                if &sub_fourcc == b"ALPH"
                    && !out.alph_lossless
                    && sub_size >= 1
                    && read_byte_at(reader, read_at + 8).is_some_and(|b| b & 0b11 == 1)
                {
                    out.alph_lossless = true;
                }
                if &sub_fourcc == b"EXIF" && sub_size > MAX_WEBP_EXIF_BYTES {
                    out.over_exif_limit = true;
                    restore(reader);
                    return out;
                }
                sub = sub.saturating_add(
                    8 + u64::from((sub_size as u32).saturating_add((sub_size as u32) & 1)),
                );
                seen += 1;
            }
        }
        offset =
            offset.saturating_add(8 + u64::from((size as u32).saturating_add((size as u32) & 1)));
    }
    restore(reader);
    out
}

/// Decoder limits applied BEFORE `into_decoder()` constructs the format decoder.
/// The limits matter at construction time: the PNG decoder decompresses its `iCCP`
/// chunk while reading the header (bounded by the `max_alloc` handed to it), so the
/// reader must carry the caps before `into_decoder()`/`decode()` runs — setting them
/// afterwards (the old flow) let the default 512 MiB budget bound a decompression
/// bomb that the inspect path never needed.
fn decoder_limits(max_alloc: u64) -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits.max_alloc = Some(max_alloc);
    limits
}

/// Allocation budget for the dimensions/orientation inspect path: header parsing
/// only, so an oversized ancillary chunk (PNG `iCCP`, WebP EXIF is prescanned
/// separately) fails fast instead of decompressing up to the full decode budget.
const INSPECT_MAX_ALLOC_BYTES: u64 = 8 * 1024 * 1024;
/// Largest encoded input accepted on the inspect path at all. The JPEG decoder
/// (`image` crate) `read_to_end`s the whole stream inside `into_decoder()` —
/// before any dimension limits could be checked — so an unbounded file would
/// allocate unboundedly just to report its dimensions. The inspect path
/// therefore rejects inputs over this size from the stream LENGTH (seek, no
/// read) and caps the JPEG read with `take()` as well; dimensions of
/// over-limit JPEGs are judged from the bounded SOF prescan instead.
pub const MAX_INSPECT_BYTES: u64 = 64 * 1024 * 1024;

/// Bounded JPEG SOF prescan: walks marker segments (seeking over payloads,
/// never reading them) until a Start-Of-Frame segment yields the declared
/// dimensions. `Some((w, h))` means "JPEG SOF dims found"; `None` means
/// "not a JPEG, or no SOF before SOS/EOI/EOF" (the normal decoder path then
/// decides). The reader position is restored to `start` either way.
/// Segment count is bounded so a marker-stuffed header cannot spin the scan.
fn jpeg_prescan_dimensions<R: BufRead + Seek>(reader: &mut R, start: u64) -> Option<(u32, u32)> {
    let restore = |reader: &mut R| {
        let _ = reader.seek(SeekFrom::Start(start));
    };
    let mut soi = [0u8; 2];
    if reader.read_exact(&mut soi).is_err() || &soi != b"\xFF\xD8" {
        restore(reader);
        return None;
    }
    // SOF0..SOF15 except DHT (0xC4), JPG (0xC8) and DAC (0xCC).
    const SOF_MARKERS: [u8; 13] = [
        0xC0, 0xC1, 0xC2, 0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF,
    ];
    for _ in 0..256 {
        // Marker: skip any 0xFF padding, then read the marker byte. The
        // padding run is BOUNDED: an all-0xFF stream must not spin here
        // (the outer 256-segment bound alone never advances past the
        // inner loop). Past the bound the prescan gives up (`None`) and
        // the regular decoder path decides.
        let marker: u8;
        let mut padding = 0usize;
        loop {
            let mut b = [0u8; 1];
            if reader.read_exact(&mut b).is_err() {
                restore(reader);
                return None;
            }
            if b[0] == 0xFF {
                padding += 1;
                if padding > 1024 {
                    restore(reader);
                    return None;
                }
                continue;
            }
            marker = b[0];
            break;
        }
        match marker {
            0xD8 => continue,               // repeated SOI (padding tolerance)
            0xD9 => break,                  // EOI before any SOF
            0xDA => break,                  // SOS: a valid SOF always precedes it
            0x01 | 0xD0..=0xD7 => continue, // standalone, no length payload
            _ => {}
        }
        let mut len_bytes = [0u8; 2];
        if reader.read_exact(&mut len_bytes).is_err() {
            restore(reader);
            return None;
        }
        let seg_len = u64::from(u16::from_be_bytes(len_bytes));
        if seg_len < 2 {
            restore(reader);
            return None;
        }
        if SOF_MARKERS.contains(&marker) {
            // SOF payload: precision(1) height(2 BE) width(2 BE) ...
            if seg_len < 7 {
                restore(reader);
                return None;
            }
            let mut sof = [0u8; 5];
            if reader.read_exact(&mut sof).is_err() {
                restore(reader);
                return None;
            }
            let height = u32::from(u16::from_be_bytes([sof[1], sof[2]]));
            let width = u32::from(u16::from_be_bytes([sof[3], sof[4]]));
            restore(reader);
            return Some((width, height));
        }
        // Skip this segment's payload by seek (bounded header read: entropy
        // data is never touched because SOF precedes SOS in a valid stream).
        if reader.seek(SeekFrom::Current(seg_len as i64 - 2)).is_err() {
            restore(reader);
            return None;
        }
    }
    restore(reader);
    None
}

/// Rejects a decoder whose header declares absurd dimensions/total_bytes, before
/// `from_decoder` allocates the full pixel buffer from those untrusted numbers.
/// For WebP the bound is retained-aware: `total_bytes` covers only the output
/// buffer, but animated decode also retains a full-canvas buffer plus the
/// current frame buffer, VP8L retains predictor/color subimages (~1/2 B/px),
/// and a lossless ALPH holds a 4B/px temporary plus the 1B/px plane — all
/// sized from the VP8X canvas when the prescan found one. The estimated
/// retained peak must fit the same budget, at 4 bytes per canvas pixel when
/// lossless/animated features are detectable.
fn check_decoder_limits<D: ImageDecoder>(decoder: &D, prescan: &WebpPrescan) -> PhotoApiResult<()> {
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(PhotoApiError::Rejected(format!(
            "image dimensions {width}x{height} are invalid (zero dimension)"
        )));
    }
    if width > MAX_DECODE_DIMENSION || height > MAX_DECODE_DIMENSION {
        return Err(PhotoApiError::Rejected(format!(
            "image dimensions {width}x{height} exceed the {MAX_DECODE_DIMENSION}px decode limit"
        )));
    }
    let mut retained_peak = decoder.total_bytes();
    if prescan.is_webp {
        let (cw, ch) = prescan.canvas.unwrap_or((width, height));
        let canvas_px = u64::from(cw).saturating_mul(u64::from(ch));
        let canvas_bytes = canvas_px.saturating_mul(4);
        retained_peak = retained_peak.max(canvas_bytes);
        if prescan.animated {
            // Canvas buffer + current frame buffer (frame <= canvas).
            retained_peak = retained_peak.saturating_add(canvas_bytes);
        }
        if prescan.has_vp8l {
            retained_peak = retained_peak.saturating_add(canvas_px / 2);
        }
        if prescan.alph_lossless {
            retained_peak = retained_peak.saturating_add(canvas_px.saturating_mul(5));
        }
    }
    if retained_peak > MAX_DECODE_BYTES {
        return Err(PhotoApiError::Rejected(format!(
            "image decodes to {retained_peak} retained bytes, over the {MAX_DECODE_BYTES}-byte limit"
        )));
    }
    Ok(())
}

fn swaps_axes(orientation: Orientation) -> bool {
    matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    )
}

/// [`inspect_display_dimensions_from_reader`] body once the size/SOF prescans
/// have passed: build the decoder under the inspect allocation budget.
fn inspect_with_decoder<R: BufRead + Seek>(reader: R, prescan: &WebpPrescan) -> Option<(u32, u32)> {
    let mut reader = ImageReader::new(reader).with_guessed_format().ok()?;
    reader.limits(decoder_limits(INSPECT_MAX_ALLOC_BYTES));
    let mut decoder = reader.into_decoder().ok()?;
    // Limits BEFORE orientation(): asking a WebP decoder for its orientation materializes
    // the EXIF chunk, so an oversized header must be rejected without ever reaching it.
    check_decoder_limits(&decoder, prescan).ok()?;
    let (raw_w, raw_h) = decoder.dimensions();
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    if swaps_axes(orientation) {
        Some((raw_h, raw_w))
    } else {
        Some((raw_w, raw_h))
    }
}

/// Reads the image header + EXIF Orientation (1..8) from any seekable reader without decoding
/// pixels. Swaps `(width, height)` when the orientation is 5, 6, 7 or 8.
///
/// Bounded BEFORE `into_decoder()`: the stream length is taken by seek (no
/// read) and over-[`MAX_INSPECT_BYTES`] inputs are rejected outright, and a
/// JPEG's SOF dimensions are prescanned (bounded header walk) so over-limit
/// dimensions are rejected without the JPEG decoder's construction-time
/// `read_to_end` ever allocating the whole stream. The JPEG read itself is
/// additionally capped with `take(MAX_INSPECT_BYTES)`.
pub fn inspect_display_dimensions_from_reader<R: BufRead + Seek>(
    mut reader: R,
) -> Option<(u32, u32)> {
    let start = reader.stream_position().unwrap_or(0);
    let stream_len = reader.seek(SeekFrom::End(0)).ok().map(|end| {
        let _ = reader.seek(SeekFrom::Start(start));
        end.saturating_sub(start)
    });
    // Size enforcement BEFORE any prescan scan (WebP chunk walk or JPEG SOF
    // walk): an over-limit stream is rejected from its seek-derived length
    // without walking a single chunk/marker segment.
    if stream_len.is_some_and(|len| len > MAX_INSPECT_BYTES) {
        return None;
    }
    let prescan = webp_prescan(&mut reader);
    if prescan.over_exif_limit {
        return None;
    }
    let jpeg_dims = jpeg_prescan_dimensions(&mut reader, start);
    if let Some((w, h)) = jpeg_dims {
        let over = w == 0
            || h == 0
            || w > MAX_DECODE_DIMENSION
            || h > MAX_DECODE_DIMENSION
            || u64::from(w).saturating_mul(u64::from(h)).saturating_mul(4) > MAX_DECODE_BYTES;
        if over {
            return None;
        }
    }
    // Always cap the reader handed to the decoder: even when the SOF prescan
    // found nothing (or the stream length was unknown to the seek check
    // above), the decoder construction must never read past the inspect cap.
    inspect_with_decoder(reader.take(MAX_INSPECT_BYTES), &prescan)
}

/// [`inspect_display_dimensions_from_reader`] for a file on disk.
pub fn inspect_display_dimensions(path: &Path) -> Option<(u32, u32)> {
    let file = File::open(path).ok()?;
    inspect_display_dimensions_from_reader(BufReader::new(file))
}

/// [`inspect_display_dimensions_from_reader`] for in-memory bytes.
pub fn inspect_display_dimensions_from_bytes(bytes: &[u8]) -> Option<(u32, u32)> {
    inspect_display_dimensions_from_reader(Cursor::new(bytes))
}

/// Decoded, orientation-corrected RGBA pixels ready for GPU upload.
pub struct DecodedGpuPhoto {
    pub rgba: RgbaImage,
    pub width: u32,
    pub height: u32,
}

/// Effective edge limit for a device: a real device limit is respected (only capped at
/// 8192); the 2048 floor applies only when the device limit is unknown (0), in which case
/// clamping to a bogus tiny limit would shrink photos to thumbnails.
pub fn effective_max_dimension(device_max_texture_dim_2d: u32) -> u32 {
    if device_max_texture_dim_2d == 0 {
        MIN_TEXTURE_DIMENSION
    } else {
        device_max_texture_dim_2d.min(MAX_TEXTURE_DIMENSION)
    }
}

fn decode_oriented<R: BufRead + Seek>(mut reader: R) -> PhotoApiResult<DynamicImage> {
    let prescan = webp_prescan(&mut reader);
    if prescan.over_exif_limit {
        return Err(PhotoApiError::Rejected(format!(
            "WebP EXIF chunk exceeds the {MAX_WEBP_EXIF_BYTES}-byte limit"
        )));
    }
    // Bounded reader into `into_decoder()`: the JPEG decoder reads the
    // whole stream to memory at construction, so the encoded input is
    // capped at the decode budget before any format decoder sees it.
    let mut reader = ImageReader::new(reader.take(MAX_DECODE_BYTES))
        .with_guessed_format()
        .map_err(PhotoApiError::Io)?;
    reader.limits(decoder_limits(MAX_DECODE_BYTES));
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| PhotoApiError::Decode(e.to_string()))?;
    check_decoder_limits(&decoder, &prescan)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut dyn_img =
        DynamicImage::from_decoder(decoder).map_err(|e| PhotoApiError::Decode(e.to_string()))?;
    dyn_img.apply_orientation(orientation);
    Ok(dyn_img)
}

fn decode_from_reader<R: BufRead + Seek>(
    reader: R,
    device_max_texture_dim_2d: u32,
) -> PhotoApiResult<DecodedGpuPhoto> {
    let max_dim = effective_max_dimension(device_max_texture_dim_2d);
    let mut dyn_img = decode_oriented(reader)?;
    let (w, h) = (dyn_img.width(), dyn_img.height());
    if w > max_dim || h > max_dim {
        dyn_img = dyn_img.resize(max_dim, max_dim, image::imageops::FilterType::Lanczos3);
    }

    let rgba = dyn_img.into_rgba8();
    let (width, height) = (rgba.width(), rgba.height());
    Ok(DecodedGpuPhoto {
        rgba,
        width,
        height,
    })
}

/// Decodes `path`, shrinks it to `target((width, height))` (sizes as shown, after EXIF
/// orientation; never above `device_max_texture_dim_2d`) and only then rotates it and converts
/// it to RGBA. The full-size picture exists once, as decoded, instead of in three copies.
pub fn decode_photo_for_wgpu_fitted(
    path: &Path,
    device_max_texture_dim_2d: u32,
    target: impl FnOnce((u32, u32)) -> (u32, u32),
) -> PhotoApiResult<DecodedGpuPhoto> {
    let mut buf_reader = BufReader::new(File::open(path)?);
    let prescan = webp_prescan(&mut buf_reader);
    if prescan.over_exif_limit {
        return Err(PhotoApiError::Rejected(format!(
            "WebP EXIF chunk exceeds the {MAX_WEBP_EXIF_BYTES}-byte limit"
        )));
    }
    let mut reader = ImageReader::new(buf_reader.take(MAX_DECODE_BYTES))
        .with_guessed_format()
        .map_err(PhotoApiError::Io)?;
    reader.limits(decoder_limits(MAX_DECODE_BYTES));
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| PhotoApiError::Decode(e.to_string()))?;
    check_decoder_limits(&decoder, &prescan)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img =
        DynamicImage::from_decoder(decoder).map_err(|e| PhotoApiError::Decode(e.to_string()))?;
    let swap = swaps_axes(orientation);
    let (w, h) = (img.width(), img.height());
    let shown = if swap { (h, w) } else { (w, h) };
    let (mut tw, mut th) = target(shown);
    // Clamp each axis independently into [1, shown]: a target above the photo on one axis
    // and below it on the other must still respect the device cap on the uncapped axis,
    // and a zero target edge never reaches resize_exact.
    tw = tw.max(1).min(shown.0.max(1));
    th = th.max(1).min(shown.1.max(1));
    let max_dim = effective_max_dimension(device_max_texture_dim_2d) as f64;
    let longest = tw.max(th) as f64;
    if longest > max_dim {
        tw = ((tw as f64 * max_dim / longest).round() as u32).max(1);
        th = ((th as f64 * max_dim / longest).round() as u32).max(1);
    }
    if (tw, th) != shown {
        let (rw, rh) = if swap { (th, tw) } else { (tw, th) };
        img = img.resize_exact(rw, rh, image::imageops::FilterType::Triangle);
    }
    img.apply_orientation(orientation);
    let rgba = img.into_rgba8();
    let (width, height) = (rgba.width(), rgba.height());
    Ok(DecodedGpuPhoto {
        rgba,
        width,
        height,
    })
}

/// Encodes a display-oriented JPEG for the app UI, capped at 800 pixels on either edge.
pub fn encode_photo_preview(path: &Path) -> PhotoApiResult<Vec<u8>> {
    let mut buf_reader = BufReader::new(File::open(path)?);
    let prescan = webp_prescan(&mut buf_reader);
    if prescan.over_exif_limit {
        return Err(PhotoApiError::Rejected(format!(
            "WebP EXIF chunk exceeds the {MAX_WEBP_EXIF_BYTES}-byte limit"
        )));
    }
    let mut reader = ImageReader::new(buf_reader.take(MAX_DECODE_BYTES))
        .with_guessed_format()
        .map_err(PhotoApiError::Io)?;
    reader.limits(decoder_limits(MAX_DECODE_BYTES));
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| PhotoApiError::Decode(e.to_string()))?;
    check_decoder_limits(&decoder, &prescan)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image =
        DynamicImage::from_decoder(decoder).map_err(|e| PhotoApiError::Decode(e.to_string()))?;
    // Shrunk first, rotated after: the 800 px box is square, so the order does not change the
    // result, only how much memory the rotation needs.
    if image.width().max(image.height()) > 800 {
        image = image.thumbnail(800, 800);
    }
    image.apply_orientation(orientation);
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 85)
        .encode_image(&image.into_rgb8())
        .map_err(|err| PhotoApiError::Encode(err.to_string()))?;
    Ok(bytes)
}

/// Decodes a baseline or progressive JPEG (or any enabled format) from disk, applies EXIF
/// Orientation (1..8) and downscales with Lanczos3 when either edge exceeds
/// `device_max_texture_dim_2d.min(8192)`.
pub fn decode_photo_for_wgpu(
    path: &Path,
    device_max_texture_dim_2d: u32,
) -> PhotoApiResult<DecodedGpuPhoto> {
    let file = File::open(path)?;
    decode_from_reader(BufReader::new(file), device_max_texture_dim_2d)
}

/// [`decode_photo_for_wgpu`] for in-memory bytes.
pub fn decode_photo_bytes_for_wgpu(
    bytes: &[u8],
    device_max_texture_dim_2d: u32,
) -> PhotoApiResult<DecodedGpuPhoto> {
    decode_from_reader(Cursor::new(bytes), device_max_texture_dim_2d)
}

#[cfg(test)]
pub(crate) mod test_util {
    use image::codecs::jpeg::JpegEncoder;
    use image::{ExtendedColorType, ImageEncoder, RgbImage};

    /// Encodes a flat-colour JPEG of the given raw sensor dimensions.
    pub fn make_jpeg(width: u32, height: u32) -> Vec<u8> {
        let img = RgbImage::from_pixel(width, height, image::Rgb([200, 120, 40]));
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 80)
            .write_image(img.as_raw(), width, height, ExtendedColorType::Rgb8)
            .expect("encode jpeg");
        out
    }

    /// Splices a big-endian EXIF APP1 segment carrying `Orientation = orientation` right after SOI.
    pub fn with_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8], "not a JPEG");
        let mut payload = Vec::new();
        payload.extend_from_slice(b"Exif\0\0");
        payload.extend_from_slice(&[b'M', b'M', 0, 42, 0, 0, 0, 8]); // TIFF header, IFD0 at 8
        payload.extend_from_slice(&[0, 1]); // one entry
        payload.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1]); // tag 0x0112, SHORT, count 1
        payload.extend_from_slice(&orientation.to_be_bytes());
        payload.extend_from_slice(&[0, 0]); // value padding
        payload.extend_from_slice(&[0, 0, 0, 0]); // no next IFD
        let len = (payload.len() + 2) as u16;
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE1];
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&payload);
        out.extend_from_slice(&jpeg[2..]);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::test_util::*;
    use super::*;

    #[test]
    fn fitted_decode_shrinks_in_display_orientation() {
        let dir = std::env::temp_dir().join(format!("tp-fitted-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 400x200 stored, orientation 6: shown as 200x400.
        let path = dir.join("rotated.jpg");
        std::fs::write(&path, with_exif_orientation(&make_jpeg(400, 200), 6)).unwrap();
        let mut seen = None;
        let photo = decode_photo_for_wgpu_fitted(&path, 8192, |shown| {
            seen = Some(shown);
            (shown.0 / 2, shown.1 / 2)
        })
        .unwrap();
        assert_eq!(seen, Some((200, 400)));
        assert_eq!((photo.width, photo.height), (100, 200));
        assert_eq!(photo.rgba.len(), 100 * 200 * 4);
        // A target larger than the photo never upscales.
        let same = decode_photo_for_wgpu_fitted(&path, 8192, |_| (1000, 2000)).unwrap();
        assert_eq!((same.width, same.height), (200, 400));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plain_jpeg_reports_raw_dimensions() {
        let jpeg = make_jpeg(64, 48);
        assert_eq!(inspect_display_dimensions_from_bytes(&jpeg), Some((64, 48)));
    }

    #[test]
    fn exif_orientations_1_to_8_swap_axes_only_for_5_to_8() {
        let base = make_jpeg(64, 48);
        for orientation in 1..=8u16 {
            let jpeg = with_exif_orientation(&base, orientation);
            let expected = if orientation >= 5 { (48, 64) } else { (64, 48) };
            assert_eq!(
                inspect_display_dimensions_from_bytes(&jpeg),
                Some(expected),
                "EXIF orientation {orientation}"
            );
        }
    }

    #[test]
    fn garbage_bytes_yield_none() {
        assert_eq!(inspect_display_dimensions_from_bytes(b"not an image"), None);
        assert_eq!(inspect_display_dimensions_from_bytes(&[]), None);
        assert!(inspect_display_dimensions(Path::new("/definitely/not/here.jpg")).is_none());
    }

    #[test]
    fn inspect_reads_from_disk() {
        let jpeg = with_exif_orientation(&make_jpeg(40, 20), 6);
        let path =
            std::env::temp_dir().join(format!("truongpaper-decoder-{}.jpg", std::process::id()));
        std::fs::write(&path, &jpeg).unwrap();
        assert_eq!(inspect_display_dimensions(&path), Some((20, 40)));
        let decoded = decode_photo_for_wgpu(&path, 8192).unwrap();
        assert_eq!((decoded.width, decoded.height), (20, 40));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn decode_applies_orientation_to_pixels() {
        let jpeg = with_exif_orientation(&make_jpeg(64, 48), 6);
        let decoded = decode_photo_bytes_for_wgpu(&jpeg, 8192).unwrap();
        assert_eq!((decoded.width, decoded.height), (48, 64));
        assert_eq!(decoded.rgba.dimensions(), (48, 64));
        let upright = decode_photo_bytes_for_wgpu(&make_jpeg(64, 48), 8192).unwrap();
        assert_eq!((upright.width, upright.height), (64, 48));
    }

    #[test]
    fn decode_downscales_to_device_limit_keeping_aspect_ratio() {
        // device limit 2048 is the floor, so build an image larger than that.
        let jpeg = with_exif_orientation(&make_jpeg(4096, 1024), 8);
        let decoded = decode_photo_bytes_for_wgpu(&jpeg, 2048).unwrap();
        // Rotated to 1024x4096, then clamped so the long edge is 2048.
        assert_eq!((decoded.width, decoded.height), (512, 2048));
    }

    #[test]
    fn small_images_are_not_resized() {
        let decoded = decode_photo_bytes_for_wgpu(&make_jpeg(100, 50), 8192).unwrap();
        assert_eq!((decoded.width, decoded.height), (100, 50));
    }

    #[test]
    fn effective_max_dimension_clamps_between_2048_and_8192() {
        assert_eq!(effective_max_dimension(16384), 8192);
        assert_eq!(effective_max_dimension(8192), 8192);
        assert_eq!(effective_max_dimension(4096), 4096);
        // A genuine small device limit is respected, not floored to 2048.
        assert_eq!(effective_max_dimension(512), 512);
        assert_eq!(effective_max_dimension(0), 2048);
    }

    #[test]
    fn webp_exif_prescan_caps_chunk_and_restores_position() {
        fn webp_with_exif(exif_size: u32) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(b"RIFF");
            v.extend_from_slice(&((20 + exif_size) as u32).to_le_bytes());
            v.extend_from_slice(b"WEBP");
            v.extend_from_slice(b"EXIF");
            v.extend_from_slice(&exif_size.to_le_bytes());
            v
        }
        // Oversized chunk header (no payload needed: the length alone convicts it).
        let mut cursor = Cursor::new(webp_with_exif(9 * 1024 * 1024));
        assert!(webp_exif_chunk_over_limit(&mut cursor));
        assert_eq!(cursor.position(), 0);
        // Within the cap: not flagged, position restored.
        let mut cursor = Cursor::new(webp_with_exif(1024));
        assert!(!webp_exif_chunk_over_limit(&mut cursor));
        assert_eq!(cursor.position(), 0);
        // Non-WebP input is never flagged.
        let jpeg = make_jpeg(8, 8);
        let mut cursor = Cursor::new(jpeg);
        assert!(!webp_exif_chunk_over_limit(&mut cursor));
        assert_eq!(cursor.position(), 0);
        // The inspect path rejects the oversized-EXIF WebP without decoding.
        assert_eq!(
            inspect_display_dimensions_from_bytes(&webp_with_exif(9 * 1024 * 1024)),
            None
        );
    }

    #[test]
    fn webp_prescan_fails_closed_on_budget_exhaustion_and_reads_canvas() {
        // More zero-size chunks than the 1<<20 iteration budget: the walk
        // cannot reach the end, so it must fail closed (over-limit) instead
        // of reporting "no oversized EXIF found".
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&u32::MAX.to_le_bytes());
        v.extend_from_slice(b"WEBP");
        for _ in 0..(1 << 20) + 16 {
            v.extend_from_slice(b"JUNK");
            v.extend_from_slice(&0u32.to_le_bytes());
        }
        let mut cursor = Cursor::new(v);
        assert!(webp_exif_chunk_over_limit(&mut cursor));
        assert_eq!(cursor.position(), 0);
        // VP8X canvas + animation flag are reported for the retained bound.
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&28u32.to_le_bytes());
        v.extend_from_slice(b"WEBP");
        v.extend_from_slice(b"VP8X");
        v.extend_from_slice(&10u32.to_le_bytes());
        v.push(0x02); // animation flag
        v.extend_from_slice(&[0, 0, 0]);
        v.extend_from_slice(&99u32.to_le_bytes()[0..3]); // canvas w-1 = 99
        v.extend_from_slice(&49u32.to_le_bytes()[0..3]); // canvas h-1 = 49
        let mut cursor = Cursor::new(v);
        let prescan = webp_prescan(&mut cursor);
        assert!(prescan.is_webp && !prescan.over_exif_limit);
        assert!(prescan.animated);
        assert_eq!(prescan.canvas, Some((100, 50)));
        assert_eq!(cursor.position(), 0);
    }

    #[test]
    fn decode_garbage_is_an_error_not_a_panic() {
        assert!(matches!(
            decode_photo_bytes_for_wgpu(b"garbage", 8192),
            Err(PhotoApiError::Decode(_)) | Err(PhotoApiError::Io(_))
        ));
        assert!(decode_photo_for_wgpu(Path::new("/definitely/not/here.jpg"), 8192).is_err());
    }
}
