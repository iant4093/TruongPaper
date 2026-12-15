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
    /// The consumed VP8L stream carries alpha (the VP8X alpha flag on
    /// the extended path; its header `alpha_is_used` bit on the simple
    /// path): image-webp then decodes straight into the RGBA output
    /// instead of through the no-alpha temporary, so the static VP8L
    /// retained floor is lower (see `check_decoder_limits`).
    vp8l_alpha: bool,
    alph_lossless: bool,
    /// An uncompressed ALPH plane (1 B/px) was seen.
    alph_raw: bool,
    /// Largest macroblock-padded pixel count among VP8 frame headers seen
    /// (top-level or ANMF subchunk): YUV planes are allocated at the inner
    /// frame's own padded dims, which can differ from the canvas.
    vp8_padded_px: u64,
    /// Macroblock-padded width of that same consumed VP8 frame (0 when its
    /// header did not parse): sizes the per-column retained vecs (top
    /// macroblock table and border planes) in the retained-peak charge.
    vp8_padded_w: u64,
    /// Declared size of the CONSUMED VP8 stream (path-prioritized like the
    /// vendored decoder): its partitions are retained at ~2× the payload
    /// plus the per-macroblock table (see `check_decoder_limits`).
    vp8_payload_bytes: u64,
    /// The consumed inner VP8 frame's dims exceed the ANMF frame dims
    /// (animated path): the vendored decoder would reject the mismatch
    /// (or allocate planes the frame buffer cannot hold), so the limit
    /// check refuses outright instead of charging the padded dims.
    vp8_dims_mismatch: bool,
    /// Claimed VP8 partition allocations for the consumed stream
    /// (mirrors we-formats' probe): charged at max(3x payload, claimed).
    vp8_partition_claimed_bytes: u64,
    /// Largest ANMF frame pixel count seen (frame header w/h at +6/+9):
    /// the animated path retains the current frame buffer at frame dims.
    frame_px: u64,
    /// Meta-Huffman groups of the first counted VP8L / lossless-ALPH stream
    /// (`0` = none counted; `u32::MAX` = counted stream did not parse
    /// boundedly — fail closed in `check_decoder_limits`).
    meta_groups: u32,
    /// Entropy-image pixel count of that stream (`0` = no meta image).
    entropy_px: u64,
    /// Total encoded input length (bytes, relative to the reader start;
    /// `0` when the seek-derived length was unavailable). The JPEG
    /// decoder retains the whole encoded stream (`read_to_end` at
    /// construction) for the entire `from_decoder` call, so this is
    /// charged into the retained peak for JPEG inputs.
    input_bytes: u64,
    /// Whether the input starts with the JPEG SOI magic.
    is_jpeg: bool,
    /// Retained PNG ancillary bytes the vendored png decoder holds from
    /// chunks up to the final IDAT (the streaming decoder parses and
    /// retains text/`eXIf` whenever they appear, including inter-IDAT;
    /// a post-IDAT-begin `iCCP` is rejected pre-retention and charges
    /// only its raw buffer, and the first post-final-IDAT chunk is
    /// header-peeked only, charging 0), charged per type at
    /// CAPACITY/growth-peak, not length (mirroring we-formats'
    /// `embedded_retained_bound`):
    /// `iCCP` at raw-buffer growth + decompressed-profile growth peak
    /// (measured by a bounded inflate in the prescan; an inflate error
    /// charges the counted-so-far inflated bytes, which the real
    /// decoder allocated before failing), `zTXt`/`iTXt` at raw growth +
    /// retained compressed copy at its exact length, `tEXt` at raw
    /// growth + retained Latin-1 `String` growth peak (up to 2 B/byte
    /// in UTF-8), `eXIf` at raw growth + TWO copies (the retained
    /// buffer and the `orientation()` clone of it) — every counted
    /// entry also charged [`PNG_ENTRY_OVERHEAD_BYTES`].
    /// The raw-buffer growth is charged on new-maximum chunk sizes
    /// only (one reused Vec). Capped at
    /// [`MAX_DECODE_BYTES`]; `0` for non-PNG inputs. The bound is also
    /// gated PRE-construction (`png_ancillary_transient_over`), because
    /// `into_decoder()` itself performs these allocations.
    png_ancillary_bound: u64,
    /// Peak retained bytes of the png decoder's `UnfilteringBuffer`
    /// (vendored png 0.18): its `data_stream` Vec (initial capacity
    /// capped at 128 KiB, grown in 8 KiB steps until the
    /// ≥128 KiB / ≥4-row `shift_back_limit` recycle kicks in) plus the
    /// scratch row buffer, sized from the IHDR raw row length. Held
    /// alongside the RGBA output through `read_image`, so it is charged
    /// in the decode retained peak (`check_decoder_limits`). `0` for
    /// non-PNG inputs; [`MAX_DECODE_BYTES`] fail-closed when the IHDR
    /// cannot be read or names an invalid color type / bit depth.
    png_unfilter_bytes: u64,
    /// Retained i16 coefficient-block bytes a PROGRESSIVE (SOF2) JPEG holds
    /// through decode: per component `ceil(w_i/8) * ceil(h_i/8)` DCT blocks
    /// at 128 B/block (64 `i16` coefficients), with component dims scaled
    /// by the SOF2 sampling factors — ~3 B/px for 4:2:0, ~6 B/px for 4:4:4.
    /// `0` for non-progressive/non-JPEG inputs.
    jpeg_coeff_bytes: u64,
    /// Per-component zune scratch buffers retained through decode beside
    /// the coefficient blocks and the output: `raw_coeff` (one MCU row of
    /// `i16` per component), `row`/`row_up` (previous-row carry),
    /// `first_row_upsample_dest` and `upsample_dest` (the upsampling
    /// scanline buffers, allocated only for subsampled frames), all sized
    /// by each component's padded row stride × its sampling factors, plus
    /// the shared upsampler scratch space. ~2.6 MiB at 16384×16384 4:2:0
    /// — small against the output, but past the retained ceiling for
    /// near-cap frames without it. `0` for non-JPEG inputs / no SOF.
    jpeg_scratch_bytes: u64,
    /// Header metadata the JPEG decoder copies out of APP segments while
    /// `into_decoder()` constructs it (APP1 Exif/XMP/Extended-XMP payloads
    /// — Extended-XMP also reassembled into a second Vec — APP2
    /// ICC/gain-map/MPF payloads, and APP13 IPTC payloads), on top of the
    /// whole encoded input it retains. The copies live in the decoder's
    /// info struct for the entire decode, so they are charged BOTH in the
    /// PRE-construction verdict (see `jpeg_header_transient_over`) and in
    /// the decode-peak check (`check_decoder_limits`).
    jpeg_header_metadata_bytes: u64,
    /// Extra retained frame buffers for a GIF first frame: the temporary
    /// subframe buffer for a frame that does not take the decoder's
    /// direct-write path (4 B/frame-px, retained while the canvas output
    /// fills), PLUS the gif crate `PixelConverter`'s indexed staging
    /// buffer (1 B/px for a non-interlaced frame — direct-write frames
    /// stage the whole frame indexed while RGBA is alive, so a direct
    /// 16384x8192 frame peaks ~128 MiB past its 512 MiB output; one row
    /// for an interlaced frame). `0` for non-GIF inputs.
    gif_subframe_bytes: u64,
    /// XMP/ICC application-extension bytes the gif decoder accumulates
    /// during `read_info` (before the first frame) and retains in the
    /// decoder for the whole decode: each profile Vec is capped by the
    /// gif crate's 50 MB per-Vec limit on LENGTH, but the Vecs grow by
    /// doubling `extend_from_slice`, so their CAPACITY (next power of two
    /// at/above the length, up to ~64 MiB per Vec) is what is charged.
    /// `0` for non-GIF inputs.
    gif_extension_bytes: u64,
    /// Extra retained bytes for a TGA `read_image`: colour-mapped images
    /// copy the raw index buffer (`w*h*ceil(depth/8)`) into a second Vec
    /// while the output buffer is alive, and 15-bit true-colour (Rgb5x1)
    /// images do the same. `0` when the header is not a plausible TGA
    /// header that takes one of those paths (or for non-TGA inputs).
    tga_expansion_bytes: u64,
    /// Whether the header parses as a plausible TGA header the
    /// vendored decoder would accept (any supported image type, not
    /// only the expansion-copy paths): TGA has no magic bytes, so
    /// format guessing never selects it and valid TGAs need the
    /// explicit `ImageFormat::Tga` hint at decode time.
    tga_plausible: bool,
}

/// Whether the seekable input is a WebP whose `EXIF` RIFF chunk exceeds
/// [`MAX_WEBP_EXIF_BYTES`]. Only chunk headers are read (8 bytes per chunk, seeking over
/// payloads); the reader position is restored before returning.
fn webp_exif_chunk_over_limit<R: BufRead + Seek>(reader: &mut R) -> bool {
    webp_prescan(reader).over_exif_limit
}

/// Measures one `iCCP` chunk's DECOMPRESSED profile size by inflating its
/// zlib stream boundedly (counting, discarding output). The chunk payload
/// is profile-name (NUL-terminated, <= 80 bytes) + compression-method byte
/// (must be 0) + zlib stream, mirroring png 0.18's `parse_iccp_raw`.
/// Returns `None` only on a malformed chunk HEADER (name/method): the png
/// decoder swallows iCCP parse errors and retains no profile then, so the
/// caller charges only the compressed length. An INFLATE error returns the
/// bytes counted SO FAR instead: fdeflate allocates the inflated Vec as it
/// goes, so that partial count is a lower bound on an allocation the real
/// decoder already made before the error was swallowed. A profile
/// inflating past [`MAX_DECODE_BYTES`] returns that cap (fail closed).
fn iccp_profile_len<R: BufRead + Seek>(
    reader: &mut R,
    payload_abs: u64,
    chunk_len: u64,
) -> Option<u64> {
    use std::io::Read as _;
    reader.seek(SeekFrom::Start(payload_abs)).ok()?;
    // Stream the chunk through a bounded `take` instead of materializing
    // the whole compressed payload: a crafted chunk at the caller's
    // 512 MiB ceiling must not allocate (or grow) a Vec of that size in
    // the prescan before any verdict. Read the profile name byte-by-byte
    // (<= 81 bytes to the NUL), the compression-method byte, then inflate
    // the remaining compressed bytes counting discarding output.
    let mut limited = reader.by_ref().take(chunk_len);
    // Profile-name scan mirrors png 0.18's `parse_iccp_raw` loop exactly
    // (`for len in 0..=80`): an EMPTY name (NUL at len 0) and a non-NUL at
    // len 80 are `InvalidKeywordSize` there — swallowed by `parse_iccp`,
    // so the decoder retains NO profile and the caller charges only the
    // compressed buffer (`None` here). Measuring/inflating an
    // empty-named profile would charge a large profile the decoder
    // never retains and falsely reject the image over the budget.
    let mut name_len = 0u64;
    loop {
        if name_len > 80 {
            return None;
        }
        let mut b = [0u8; 1];
        limited.read_exact(&mut b).ok()?;
        if (b[0] == 0 && name_len == 0) || (b[0] != 0 && name_len == 80) {
            return None;
        }
        name_len += 1;
        if b[0] == 0 {
            break;
        }
    }
    if name_len >= chunk_len {
        return None;
    }
    let mut method = [0u8; 1];
    limited.read_exact(&mut method).ok()?;
    if method[0] != 0 {
        return None;
    }
    let compressed_len = chunk_len - name_len - 1;
    let mut decoder = flate2::read::ZlibDecoder::new(limited.take(compressed_len));
    let mut total = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        match decoder.read(&mut buf) {
            Ok(0) => return Some(total),
            Ok(n) => {
                total = total.saturating_add(n as u64);
                if total > MAX_DECODE_BYTES {
                    return Some(MAX_DECODE_BYTES);
                }
            }
            // Inflate error: the partial count plus one read-buffer
            // allowance (the 64 KiB scratch buffer the counting inflate
            // holds, mirroring we-formats' embedded ICCP measure) — the
            // real decoder's inflate Vec may already hold up to a buffer
            // more than the bytes this counting pass managed to read out
            // before the error.
            Err(_) => return Some(total.saturating_add(64 * 1024)),
        }
    }
}

/// Reflected CRC-32 table (IEEE polynomial, as PNG chunk CRCs use).
const PNG_CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Whether the chunk at `type_abs` (length `chunk_len`) carries a valid
/// PNG CRC over its type + data. The png decoder validates the CRC while
/// reading a chunk and skips the ancillary parse entirely on a mismatch,
/// so a bad-CRC first `iCCP`/`eXIf` never sets png's have-iccp/seen-exif
/// state and a following good chunk is still inflated/cloned (and must be
/// charged as a first chunk). Unreadable/truncated chunks count as
/// invalid here: the caller charges them compressed-only and does not
/// mark them seen.
fn png_chunk_crc_valid<R: BufRead + Seek>(reader: &mut R, type_abs: u64, chunk_len: u64) -> bool {
    if reader.seek(SeekFrom::Start(type_abs)).is_err() {
        return false;
    }
    let mut crc: u32 = 0xFFFF_FFFF;
    let mut update = |crc: &mut u32, bytes: &[u8]| {
        for &b in bytes {
            let idx = ((*crc ^ u32::from(b)) & 0xFF) as usize;
            *crc = PNG_CRC_TABLE[idx] ^ (*crc >> 8);
        }
    };
    let mut ty = [0u8; 4];
    if reader.read_exact(&mut ty).is_err() {
        return false;
    }
    update(&mut crc, &ty);
    let mut remaining = chunk_len;
    let mut buf = [0u8; 8192];
    while remaining > 0 {
        let want = (remaining.min(buf.len() as u64)) as usize;
        if reader.read_exact(&mut buf[..want]).is_err() {
            return false;
        }
        update(&mut crc, &buf[..want]);
        remaining -= want as u64;
    }
    let mut stored = [0u8; 4];
    if reader.read_exact(&mut stored).is_err() {
        return false;
    }
    u32::from_be_bytes(stored) == crc ^ 0xFFFF_FFFF
}

/// Capacity a doubling-grown Vec holds for `len` bytes: the next power
/// of two at/above the length (0 for empty) — the retention the png
/// decoder's chunk/profile/string buffers actually keep, not their
/// lengths.
fn png_capacity_bound(len: u64) -> u64 {
    if len == 0 {
        0
    } else {
        len.next_power_of_two()
    }
}

/// Peak bytes while a doubling-grown Vec reaches `len`: at the final
/// growth the new `next_pow2(len)` buffer coexists with the old one at
/// half that capacity, so the transient is capacity + capacity/2
/// (`reserve_exact` doubling in the png decoder's chunk reader and in
/// fdeflate's inflate output alike).
fn png_growth_peak(len: u64) -> u64 {
    let cap = png_capacity_bound(len);
    cap.saturating_add(cap / 2)
}

/// Peak allocation of png's keyword `String` (`decode_iso_8859_1`
/// collect over the Latin-1 keyword bytes), for a keyword of
/// `keyword_len` bytes with `high` bytes >= 0x80 (each expands to a
/// 2-byte UTF-8 char, so the decoded length is `keyword_len + high`).
/// The collect's size-hint reserve is the Latin-1 length — NOT the
/// expanded length — so the String starts at capacity
/// `max(keyword_len, 8)` (the Vec minimum allocation) and, when the
/// expanded length exceeds that, doubles exactly once to
/// `2 * initial`: the growth peak is the old buffer and the new one
/// coexisting (`initial + 2*initial`), where charging
/// `png_growth_peak(expanded)` (next-pow2 of the EXPANDED length)
/// undercharged sparse-high keywords (79-byte keyword, 1 high byte:
/// peaks at 237, not 192) and overcharged dense ones (79 all-high:
/// 237, not 384).
fn png_keyword_string_peak(keyword_len: u64, high: u64) -> u64 {
    if keyword_len == 0 {
        return 0;
    }
    let initial = keyword_len.max(8);
    let expanded = keyword_len.saturating_add(high);
    if expanded > initial {
        initial.saturating_mul(3)
    } else {
        initial
    }
}

/// Peak retained bytes of vendored png's `UnfilteringBuffer` for an
/// IHDR of `width`×`height` at the given bit depth / color type,
/// mirroring its construction and growth constants
/// (`decoder/unfiltering_buffer.rs`):
/// - `data_stream` starts at
///   `min(128 KiB, align256(raw_row_length * min(height, 128)))` and
///   grows by `resize(filled + 8 KiB)` per fill
///   (`GROWTH_BYTES = 8 * 1024`) until the shift-back recycle fires at
///   `max(128 KiB, align64(4 * raw_row_length))` discarded bytes — so
///   its length peaks near `shift_back_limit + one row + one growth
///   step`, and never past the whole raw frame
///   (`height * raw_row_length`); its Vec capacity is charged at the
///   usual doubling-growth peak ([`png_growth_peak`]) over that length.
/// - `scratch_buffer` holds one unfiltered row (`raw_row_length - 1`,
///   charged as a full row) when the scratch unfilter path runs.
/// `raw_row_length = 1 + ceil(width * samples * bit_depth / 8)`
/// (png's `checked_raw_row_length`, samples by color type: gray/
/// indexed 1, RGB 3, gray+alpha 2, RGBA 4). An invalid color type or
/// bit depth (or a zero dimension the decoder would reject before
/// allocating) fails closed at [`MAX_DECODE_BYTES`].
fn png_unfilter_buffer_peak(width: u32, height: u32, bit_depth: u64, color_type: u64) -> u64 {
    let samples: u64 = match color_type {
        0 | 3 => 1,
        2 => 3,
        4 => 2,
        6 => 4,
        _ => return MAX_DECODE_BYTES,
    };
    if !matches!(bit_depth, 1 | 2 | 4 | 8 | 16) || width == 0 || height == 0 {
        return MAX_DECODE_BYTES;
    }
    let raw_row = 1u64.saturating_add(
        u64::from(width)
            .saturating_mul(samples)
            .saturating_mul(bit_depth)
            .div_ceil(8),
    );
    let total_raw = raw_row.saturating_mul(u64::from(height));
    let align64 = |v: u64| v.saturating_add(63) / 64 * 64;
    let shift_back_limit = (128 * 1024).max(align64(raw_row.saturating_mul(4)));
    let peak_len = total_raw.min(
        shift_back_limit
            .saturating_add(raw_row)
            .saturating_add(8 * 1024),
    );
    png_growth_peak(peak_len).saturating_add(raw_row)
}

/// Peak element slots while a push-grown Vec of entry structs reaches
/// `count` entries: at the final doubling growth the old
/// (half-capacity) buffer coexists with the new `next_pow2(count)`
/// buffer, so the peak is `final_cap + final_cap / 2` slots — the
/// element-count twin of [`png_growth_peak`]. Charged for the png
/// iTXt Vec, whose push-reallocation transient the retained-capacity
/// charge in `finish_bound!` alone undercounts.
fn png_vec_growth_peak_elems(count: u64) -> u64 {
    let cap = png_capacity_bound(count);
    cap.saturating_add(cap / 2)
}

/// Peak bytes while the JPEG decoder's whole-input `read_to_end` buffer
/// grows to `len`: std Vec growth doubles capacity at the final reserve,
/// so the old (half-capacity) and new (full-capacity) buffers coexist —
/// the same old+new model as [`png_growth_peak`] (`next_pow2(len)` plus
/// half of it; e.g. a just-over-256 MiB input peaks at ~768 MiB, not the
/// ~257 MiB its length charges). Charged for the JPEG whole-input buffer
/// in both the pre-construction transient verdict and the retained peak.
fn jpeg_read_to_end_peak(len: u64) -> u64 {
    png_growth_peak(len)
}

/// Per-entry overhead the png `Info` structs retain beyond the payload
/// bytes (text-chunk structs with their `String` headers, Vec slots and
/// heap-string bookkeeping): a floor of 112 B per counted ancillary
/// entry — millions of minimal entries otherwise charge only their few
/// payload bytes while retaining hundreds of MiB of entry structs.
const PNG_ENTRY_OVERHEAD_BYTES: u64 = 112;

/// Structural validity of a pre-IDAT text chunk payload, mirroring
/// vendored png's `split_keyword`/`parse_text`/`parse_ztxt`/
/// `parse_itxt` + `*Chunk::decode` gates (whose format errors the
/// decoder benignly ignores for ancillary chunks, retaining no text):
/// keyword NUL with length 1..=79, zTXt method byte 0, iTXt
/// compression flag 0/1 with method 0 when compressed plus the
/// language-tag and translated-keyword NUL separators (language tag
/// ASCII). `Unknown` means the declared chunk extends past the
/// available stream before validity could be decided — the caller
/// then keeps the full fail-closed charge.
#[derive(Clone, Copy, PartialEq)]
enum PngTextValidity {
    Valid,
    Invalid,
    Unknown,
    /// An iTXt chunk that passed every `parse_itxt` slice gate (keyword
    /// NUL, flag/method bytes, language-tag and translated-keyword NULs)
    /// and reached `ITXtChunk::decode`, but was rejected by one of its
    /// later gates — after png had already allocated some of the decoded
    /// strings (the keyword String is built BEFORE the flag/method
    /// checks; the language tag and translated keyword Strings follow;
    /// the uncompressed text copy is made before its UTF-8 check). The
    /// chunk is still benignly dropped (no entry retained), but those
    /// transient string allocations are real peak bytes the caller must
    /// charge (`stage` = furthest allocation reached; the lengths are
    /// the slice lengths allocated at that stage).
    ItxtRejected {
        keyword_len: u64,
        keyword_high: u64,
        language_len: u64,
        translated_len: u64,
        text_len: u64,
        stage: ItxtRejectStage,
    },
    /// A zTXt chunk whose keyword is valid but whose compression
    /// method byte is not 0: benignly dropped like `Invalid`, but
    /// the keyword-string allocation is charged by the caller (the
    /// discrete keyword `String` peak for the already-scanned
    /// keyword, mirroring the iTXt `KeywordOnly` rejected stage).
    ZtxtInvalidMethod {
        keyword_len: u64,
        keyword_high: u64,
    },
}

/// Furthest string allocation an iTXt chunk reached inside
/// `ITXtChunk::decode` before a later gate rejected it.
#[derive(Clone, Copy, PartialEq)]
enum ItxtRejectStage {
    /// Only the keyword String was allocated (bad compression flag,
    /// bad compressed-method, or a non-ASCII language tag — the tag's
    /// own String is only built after `decode_ascii` succeeds).
    KeywordOnly,
    /// Keyword + language-tag Strings (translated keyword not UTF-8).
    KeywordAndLanguage,
    /// Keyword + language-tag + translated-keyword Strings and the
    /// uncompressed text copy (text not UTF-8).
    KeywordLanguageTranslatedText,
}

#[allow(unused_assignments)]
fn png_text_chunk_validity<R: BufRead + Seek>(
    reader: &mut R,
    payload_abs: u64,
    chunk_len: u64,
    ty: &[u8],
) -> PngTextValidity {
    #[derive(Clone, Copy)]
    enum ByteOutcome {
        Byte(u8),
        ChunkEnded,
        Truncated,
    }
    #[derive(Clone, Copy)]
    enum ScanOutcome {
        Found { ascii: bool, utf8: bool, len: u64 },
        Ended,
        Truncated,
    }
    if reader.seek(SeekFrom::Start(payload_abs)).is_err() {
        return PngTextValidity::Unknown;
    }
    let mut remaining = chunk_len;
    macro_rules! next_byte {
        () => {{
            if remaining == 0 {
                ByteOutcome::ChunkEnded
            } else {
                let mut b = [0u8; 1];
                match reader.read_exact(&mut b) {
                    Ok(()) => {
                        remaining -= 1;
                        ByteOutcome::Byte(b[0])
                    }
                    Err(_) => ByteOutcome::Truncated,
                }
            }
        }};
    }
    macro_rules! scan_to_nul {
        ($check_ascii:expr, $check_utf8:expr) => {{
            let mut ascii = true;
            // Incremental UTF-8 validation state: bytes of a multi-byte
            // sequence split across chunk boundaries are carried in
            // `utf8_pending` (at most a few bytes) and re-validated with
            // the next chunk's bytes.
            let mut utf8_pending: Vec<u8> = Vec::new();
            let mut utf8_ok = true;
            let mut outcome = ScanOutcome::Ended;
            // Bytes before the terminating NUL, across read chunks (the
            // iTXt rejected-stage charges allocate by slice length).
            let mut scanned: u64 = 0;
            loop {
                if remaining == 0 {
                    outcome = ScanOutcome::Ended;
                    break;
                }
                let want = remaining.min(8192) as usize;
                let mut buf = [0u8; 8192];
                if reader.read_exact(&mut buf[..want]).is_err() {
                    outcome = ScanOutcome::Truncated;
                    break;
                }
                remaining -= want as u64;
                let nul_pos = buf[..want].iter().position(|&b| b == 0);
                let segment_len = nul_pos.unwrap_or(want);
                scanned += segment_len as u64;
                // Accumulate across chunks: a non-ASCII byte in an
                // EARLIER chunk must not be overwritten by a clean final
                // chunk (the old per-chunk assignment classified a
                // >8 KiB language tag with an early non-ASCII byte as
                // ASCII and charged the chunk as valid text).
                if $check_ascii {
                    ascii &= buf[..segment_len].iter().all(|&b| b < 128);
                }
                if $check_utf8 && utf8_ok {
                    utf8_pending.extend_from_slice(&buf[..segment_len]);
                    match std::str::from_utf8(&utf8_pending) {
                        Ok(_) => utf8_pending.clear(),
                        Err(e) if e.error_len().is_none() => {
                            // Incomplete sequence at the end (possibly
                            // completed by the next chunk): keep only
                            // the unvalidated tail.
                            let valid_up_to = e.valid_up_to();
                            utf8_pending.drain(..valid_up_to);
                        }
                        Err(_) => utf8_ok = false,
                    }
                }
                if let Some(pos) = nul_pos {
                    // An incomplete multi-byte sequence right before the
                    // NUL is invalid UTF-8 (the NUL cannot complete it).
                    if $check_utf8 && !utf8_pending.is_empty() {
                        utf8_ok = false;
                    }
                    let extra = (want - pos - 1) as i64;
                    if extra > 0 {
                        if reader.seek(SeekFrom::Current(-extra)).is_err() {
                            outcome = ScanOutcome::Truncated;
                            break;
                        }
                        remaining += extra as u64;
                    }
                    outcome = ScanOutcome::Found {
                        ascii,
                        utf8: utf8_ok,
                        len: scanned,
                    };
                    break;
                }
            }
            outcome
        }};
    }
    // Keyword: first NUL at length 1..=79 (`split_keyword`). The
    // Latin-1 length and high-byte count ride along for the iTXt
    // rejected-stage keyword-String peak charge.
    let mut keyword_done = false;
    let mut keyword_len: u64 = 0;
    let mut keyword_high: u64 = 0;
    for i in 0..80u64 {
        match next_byte!() {
            ByteOutcome::ChunkEnded => return PngTextValidity::Invalid,
            ByteOutcome::Truncated => return PngTextValidity::Unknown,
            ByteOutcome::Byte(0) => {
                if i == 0 {
                    return PngTextValidity::Invalid;
                }
                keyword_len = i;
                keyword_done = true;
                break;
            }
            ByteOutcome::Byte(b) => {
                if i == 79 {
                    return PngTextValidity::Invalid;
                }
                if b >= 0x80 {
                    keyword_high += 1;
                }
            }
        }
    }
    if !keyword_done {
        return PngTextValidity::Invalid;
    }
    match ty {
        b"tEXt" => PngTextValidity::Valid,
        b"zTXt" => match next_byte!() {
            ByteOutcome::ChunkEnded => PngTextValidity::Invalid,
            ByteOutcome::Truncated => PngTextValidity::Unknown,
            ByteOutcome::Byte(0) => PngTextValidity::Valid,
            // Invalid compression method: the chunk is dropped, but
            // the keyword already scanned above is charged at its
            // keyword-String peak by the caller (see the variant doc).
            ByteOutcome::Byte(_) => PngTextValidity::ZtxtInvalidMethod {
                keyword_len,
                keyword_high,
            },
        },
        b"iTXt" => {
            // Slice gates first, in png's `parse_itxt` order (flag byte,
            // method byte, language-tag NUL, translated-keyword NUL —
            // values not yet checked): a chunk missing any separator
            // never reaches `ITXtChunk::decode`, so it allocates no
            // strings. Only past every slice gate do the decode gates
            // run, in `decode`'s order, each rejection carrying the
            // string allocations png already made (see
            // `PngTextValidity::ItxtRejected`).
            let flag = match next_byte!() {
                ByteOutcome::ChunkEnded => return PngTextValidity::Invalid,
                ByteOutcome::Truncated => return PngTextValidity::Unknown,
                ByteOutcome::Byte(b) => b,
            };
            let method = match next_byte!() {
                ByteOutcome::ChunkEnded => return PngTextValidity::Invalid,
                ByteOutcome::Truncated => return PngTextValidity::Unknown,
                ByteOutcome::Byte(m) => m,
            };
            let (language_ascii, language_len) = match scan_to_nul!(true, false) {
                ScanOutcome::Found { ascii, len, .. } => (ascii, len),
                ScanOutcome::Ended => return PngTextValidity::Invalid,
                ScanOutcome::Truncated => return PngTextValidity::Unknown,
            };
            // The translated keyword must be valid UTF-8 (png rejects
            // the chunk benignly otherwise), whether or not the text
            // that follows is compressed.
            let (translated_utf8, translated_len) = match scan_to_nul!(false, true) {
                ScanOutcome::Found { utf8, len, .. } => (utf8, len),
                ScanOutcome::Ended => return PngTextValidity::Invalid,
                ScanOutcome::Truncated => return PngTextValidity::Unknown,
            };
            let text_len = remaining;
            // `ITXtChunk::decode` gate order: keyword String allocated,
            // then flag, then compressed-method, then language tag —
            // all three rejections leave only the keyword String live.
            if !matches!(flag, 0 | 1) || (flag == 1 && method != 0) || !language_ascii {
                return PngTextValidity::ItxtRejected {
                    keyword_len,
                    keyword_high,
                    language_len: 0,
                    translated_len: 0,
                    text_len: 0,
                    stage: ItxtRejectStage::KeywordOnly,
                };
            }
            if !translated_utf8 {
                return PngTextValidity::ItxtRejected {
                    keyword_len,
                    keyword_high,
                    language_len,
                    translated_len: 0,
                    text_len: 0,
                    stage: ItxtRejectStage::KeywordAndLanguage,
                };
            }
            if flag == 0 {
                // Uncompressed text must be valid UTF-8 as a whole
                // (multi-byte sequences may split across the 8 KiB
                // read chunks: carry the incomplete tail).
                let mut pending: Vec<u8> = Vec::new();
                let mut utf8_ok = true;
                while remaining > 0 {
                    let want = remaining.min(8192) as usize;
                    let mut buf = [0u8; 8192];
                    if reader.read_exact(&mut buf[..want]).is_err() {
                        return PngTextValidity::Unknown;
                    }
                    remaining -= want as u64;
                    if utf8_ok {
                        pending.extend_from_slice(&buf[..want]);
                        match std::str::from_utf8(&pending) {
                            Ok(_) => pending.clear(),
                            Err(e) if e.error_len().is_none() => {
                                let valid_up_to = e.valid_up_to();
                                pending.drain(..valid_up_to);
                            }
                            Err(_) => utf8_ok = false,
                        }
                    }
                }
                if !utf8_ok || !pending.is_empty() {
                    // The text copy (`text_slice.to_vec()`) was allocated
                    // before its UTF-8 conversion failed: keyword +
                    // language + translated + text copy were all live.
                    return PngTextValidity::ItxtRejected {
                        keyword_len,
                        keyword_high,
                        language_len,
                        translated_len,
                        text_len,
                        stage: ItxtRejectStage::KeywordLanguageTranslatedText,
                    };
                }
            }
            PngTextValidity::Valid
        }
        _ => PngTextValidity::Valid,
    }
}

/// A text chunk keyword's Latin-1 length and its actual Latin-1 ->
/// UTF-8 expansion GROWTH: `(keyword_len, high_count)` where
/// `high_count` is the count of bytes >= 0x80 before the keyword's NUL
/// terminator (each such byte becomes a 2-byte UTF-8 char, so the
/// decoded keyword `String` is `keyword_len + high_count` bytes).
/// Parses the keyword directly (at most the 80 bytes a valid
/// 1..=79-byte keyword plus its NUL can occupy) instead of bounding
/// the expansion by the whole chunk. `None` when no NUL is found
/// within the chunk/first 80 bytes or the bytes cannot be read —
/// callers keep the fail-closed full bound.
fn png_text_keyword_high_count<R: BufRead + Seek>(
    reader: &mut R,
    payload_abs: u64,
    chunk_len: u64,
) -> Option<(usize, usize)> {
    if reader.seek(SeekFrom::Start(payload_abs)).is_err() {
        return None;
    }
    let mut keyword_len = 0usize;
    let mut high = 0usize;
    let limit = chunk_len.min(80);
    for _ in 0..limit {
        let mut b = [0u8; 1];
        reader.read_exact(&mut b).ok()?;
        if b[0] == 0 {
            return Some((keyword_len, high));
        }
        keyword_len += 1;
        if b[0] >= 0x80 {
            high += 1;
        }
    }
    None
}

/// Retained-size bound for the PNG decoder's ancillary handling,
/// counting every ancillary chunk up to the FINAL IDAT (the walk runs
/// to `IEND` otherwise): the streaming decoder parses ancillary
/// chunks whenever they appear during decode and retains text/`eXIf`
/// entries in `Info` for the whole decode, so inter-IDAT text/`eXIf`
/// chunks are retained exactly like pre-IDAT ones. The exceptions are
/// `iCCP` after IDAT began, which png rejects as a format error — only
/// its raw chunk buffer is read, so it charges the raw-buffer growth
/// delta alone (below) — and chunks after the final IDAT, which a
/// single-frame decode never reads beyond peeking the first such
/// chunk's header: that first post-final chunk charges 0 and ends the
/// walk (mirroring we-formats' embedded-PNG rule). Per vendored png 0.18:
/// - `iCCP` (first, pre-IDAT, good CRC): compressed chunk buffer plus
///   the decompressed profile bytes (inflated under `max_alloc` and
///   retained for the whole decode; the raw chunk buffer coexists with
///   the profile Vec while it inflates) — measured, NOT estimated as
///   compressed*1032 (which rejected every valid profile over
///   ~520 KiB compressed). A malformed profile header charges only the
///   compressed buffer; an inflate error charges the counted-so-far
///   inflated bytes. Buffers are charged at their doubling-growth PEAK
///   (capacity + half capacity), not their lengths: a 170 MiB chunk's
///   `reserve_exact` growth peaks at old+new ≈ 384 MiB while its length
///   charges only 170.
/// - `zTXt`/`iTXt`: raw chunk buffer growth plus the retained
///   COMPRESSED copy at its exact length (`to_vec` of the text slice,
///   never decompressed on the decode path; the keyword slice is part
///   of that exact copy — no phantom growth-peak/capacity charge on
///   the whole chunk) plus the keyword `String`'s doubling-growth
///   PEAK on its Latin-1 -> UTF-8 expansion, net of the keyword's
///   Latin-1 length already inside that copy (expanded length and
///   high-byte count parsed before the keyword NUL)
///   plus per-entry overhead.
/// - `tEXt`: raw chunk buffer growth plus the retained Latin-1
///   `String` growth peak on its up-to-2B/byte UTF-8 expansion plus
///   per-entry overhead.
/// - `eXIf`: raw chunk buffer growth plus TWO copies of the chunk
///   (the buffer retained in `Info` for the decode and the clone
///   the default `orientation()` makes via `exif_metadata()` when the
///   caller asks for the orientation) plus per-entry overhead.
/// The raw chunk buffer is ONE Vec the png reader reuses for every
/// chunk, so its growth transient is charged only on new-maximum chunk
/// sizes (the positive delta of the growth peak between successive
/// maxima, telescoping to the largest chunk's peak) — summing every
/// chunk's full growth peak double-counted the same reused buffer.
/// Retained per-entry copies/capacities stay summed as before. The
/// walk is iteration-bounded; running out of budget without reaching
/// `IEND` fails closed at the cap.
fn png_ancillary_retained_bound<R: BufRead + Seek>(
    reader: &mut R,
    start: u64,
    stream_len_rel: Option<u64>,
) -> u64 {
    let mut rel = 8u64; // PNG signature length
    let mut bound = 0u64;
    // png's `parse_iccp` accepts only the FIRST iCCP chunk (setting
    // `have_iccp` before parsing it); a duplicate is a benign
    // `DuplicateChunk` format error and its profile is never inflated
    // or retained (first wins). The duplicate's raw chunk buffer is
    // still read in full, so it charges only its compressed growth
    // peak — measuring/inflating it too would double-charge a large
    // profile the decoder discards and falsely reject the image.
    let mut seen_iccp = false;
    // png's `parse_exif` accepts only the FIRST eXIf chunk (a duplicate
    // is a benign DuplicateChunk error, never cloned/retained).
    let mut seen_exif = false;
    // Retained text entries per Vec kind (png's `Info` holds one Vec per
    // text-chunk kind): the entry overhead is charged once for the whole
    // Vec at its pow2 CAPACITY (`png_capacity_bound(count) *
    // PNG_ENTRY_OVERHEAD_BYTES`), not flat per entry — 524289 minimal
    // iTXt entries retain a 1048576-slot Vec (~117 MiB of entry structs),
    // roughly double the flat per-entry charge.
    let mut ztxt_entries: u64 = 0;
    let mut itxt_entries: u64 = 0;
    let mut text_entries: u64 = 0;
    // Raw chunk-buffer reuse (see the fn doc): the largest chunk length
    // whose growth peak has been charged so far, and whether any IDAT
    // has been passed (a post-IDAT `iCCP` is raw-buffered only).
    let mut max_raw_chunk_len: u64 = 0;
    // End offset (just past data + CRC) of the LAST IDAT chunk, from a
    // header-only pre-scan. Ancillary chunks before that point —
    // pre-IDAT and inter-IDAT alike — are read and retained by the
    // decoder and charged below. The first chunk at/after that point
    // is the single post-final chunk a one-frame decode peeks at
    // (header only) before stopping: it charges 0 and ends the walk.
    // Budget-exhausted prescan: running the full `1 << 20` header budget
    // without reaching IEND/EOF means the `final_idat_end` below may be
    // stale (a later real IDAT/ancillary lies beyond the prescan), so the
    // main walk would stop early and undercharge inter-IDAT ancillary
    // that a one-frame decode retains. Fail closed instead (see the
    // `prescan_exhausted` return in the main walk).
    let (final_idat_end, prescan_exhausted): (Option<u64>, bool) = {
        let mut scan_rel = 8u64;
        let mut end: Option<u64> = None;
        let mut exhausted = true;
        for _ in 0..(1 << 20) {
            if stream_len_rel.is_some_and(|len| scan_rel.saturating_add(8) > len) {
                exhausted = false;
                break;
            }
            if reader
                .seek(SeekFrom::Start(start.saturating_add(scan_rel)))
                .is_err()
            {
                exhausted = false;
                break;
            }
            let mut header = [0u8; 8];
            if reader.read_exact(&mut header).is_err() {
                exhausted = false;
                break;
            }
            let scan_len = u64::from(u32::from_be_bytes([
                header[0], header[1], header[2], header[3],
            ]));
            let ty = &header[4..8];
            if ty == b"IEND" {
                exhausted = false;
                break;
            }
            let data_end = scan_rel.saturating_add(8).saturating_add(scan_len);
            if ty == b"IDAT" {
                end = Some(data_end.saturating_add(4));
            }
            let next = data_end.saturating_add(4);
            if next <= scan_rel {
                exhausted = false;
                break;
            }
            scan_rel = next;
        }
        (end, exhausted)
    };
    let mut seen_idat = false;
    macro_rules! finish_bound {
        () => {
            bound
                .saturating_add(
                    png_capacity_bound(ztxt_entries).saturating_mul(PNG_ENTRY_OVERHEAD_BYTES),
                )
                .saturating_add(
                    png_vec_growth_peak_elems(itxt_entries)
                        .saturating_mul(PNG_ENTRY_OVERHEAD_BYTES),
                )
                .saturating_add(
                    png_capacity_bound(text_entries).saturating_mul(PNG_ENTRY_OVERHEAD_BYTES),
                )
                .min(MAX_DECODE_BYTES)
        };
    }
    // Growth transient of the ONE reused raw chunk buffer for a chunk of
    // `chunk_len`: only a new maximum length grows the buffer, and then
    // by the positive delta between successive growth peaks (the old
    // half-capacity buffer coexists with the new one at that moment).
    // Smaller chunks reuse the already-grown buffer for free.
    fn raw_growth_delta(max_so_far: &mut u64, chunk_len: u64) -> u64 {
        if chunk_len > *max_so_far {
            let delta = png_growth_peak(chunk_len).saturating_sub(png_growth_peak(*max_so_far));
            *max_so_far = chunk_len;
            delta
        } else {
            0
        }
    }
    if prescan_exhausted {
        // Fail closed at the cap (never the partial `finish_bound!`):
        // `final_idat_end` may predate the real final IDAT, so stopping
        // the walk there would undercharge retained ancillary.
        return MAX_DECODE_BYTES;
    }
    for _ in 0..(1 << 20) {
        if stream_len_rel.is_some_and(|len| rel.saturating_add(8) > len) {
            return finish_bound!();
        }
        if reader
            .seek(SeekFrom::Start(start.saturating_add(rel)))
            .is_err()
        {
            return finish_bound!();
        }
        let mut header = [0u8; 8];
        if reader.read_exact(&mut header).is_err() {
            return finish_bound!();
        }
        let chunk_len = u64::from(u32::from_be_bytes([
            header[0], header[1], header[2], header[3],
        ]));
        let ty = &header[4..8];
        // Walk every chunk to IEND (see the fn doc): stopping at the
        // first IDAT left inter-IDAT retained ancillary uncharged. The
        // one exception is the first chunk after the FINAL IDAT: a
        // one-frame decode peeks only its header, so it charges 0 and
        // the walk stops (later chunks are never reached).
        if ty == b"IEND" {
            return finish_bound!();
        }
        if seen_idat && final_idat_end.is_some_and(|end| rel >= end) {
            return finish_bound!();
        }
        let charge = |bound: &mut u64, extra: u64| -> bool {
            *bound = bound.saturating_add(extra);
            *bound >= MAX_DECODE_BYTES
        };
        match ty {
            b"IDAT" => {
                seen_idat = true;
            }
            b"iCCP" => {
                if chunk_len > MAX_DECODE_BYTES {
                    return MAX_DECODE_BYTES;
                }
                let raw_delta = raw_growth_delta(&mut max_raw_chunk_len, chunk_len);
                if seen_iccp || seen_idat {
                    // Duplicate (first wins, see `seen_iccp` above) or
                    // post-IDAT (png rejects an iCCP after IDAT; its raw
                    // chunk buffer is still read): raw-buffer growth
                    // delta only — no inflate, no retained profile.
                    seen_iccp = true;
                    if charge(&mut bound, raw_delta) {
                        return MAX_DECODE_BYTES;
                    }
                } else if !png_chunk_crc_valid(
                    reader,
                    start.saturating_add(rel).saturating_add(4),
                    chunk_len,
                ) {
                    // Bad CRC: png skips the chunk pre-parse, so it never
                    // sets have-iccp and charges compressed-only; a later
                    // good-CRC iCCP is still the first and inflates.
                    if charge(&mut bound, raw_delta) {
                        return MAX_DECODE_BYTES;
                    }
                } else {
                    seen_iccp = true;
                    let profile = iccp_profile_len(
                        reader,
                        start.saturating_add(rel).saturating_add(8),
                        chunk_len,
                    )
                    .unwrap_or(0);
                    // Raw chunk buffer growth + decompressed profile Vec
                    // (fdeflate doubling-growth peak) coexist through the
                    // inflate; lengths alone undercharge both.
                    if charge(
                        &mut bound,
                        raw_delta
                            .saturating_add(png_growth_peak(profile))
                            .saturating_add(PNG_ENTRY_OVERHEAD_BYTES),
                    ) {
                        return MAX_DECODE_BYTES;
                    }
                }
            }
            b"zTXt" | b"iTXt" => {
                // Length cap BEFORE any CRC/validity scan (which reads
                // the whole chunk): an over-cap chunk fails the bound
                // outright, exactly like the iCCP arm.
                if chunk_len > MAX_DECODE_BYTES {
                    return MAX_DECODE_BYTES;
                }
                let raw_delta = raw_growth_delta(&mut max_raw_chunk_len, chunk_len);
                // Structurally invalid text (bad keyword/NUL, zTXt
                // method, iTXt flag/method/separators) is benignly
                // rejected by png before retention: reused raw chunk
                // buffer growth delta only — except an iTXt rejected
                // inside `ITXtChunk::decode`, whose already-allocated
                // strings are charged below (`ItxtRejected`). Otherwise:
                // raw growth delta
                // + the retained compressed copy at its exact length
                // (`to_vec` of the text slice; the keyword is part of
                // that exact chunk copy) + the keyword String's UTF-8
                // expansion bound (below). The entry overhead is NOT
                // charged flat here: it is charged for the whole Vec at
                // its pow2 capacity in `finish_bound!`. No growth-peak
                // or next-pow2 capacity charge on the whole chunk: the
                // text copy is an exact-length allocation in png — a
                // whole-chunk growth or capacity term was a phantom
                // double-charge (the keyword expansion bound below is
                // a separate allocation png really retains).
                // CRC gate first (mirroring the iCCP/eXIf arms): png
                // validates the chunk CRC while reading and skips the
                // ancillary parse entirely on a mismatch, so a bad-CRC
                // text chunk retains nothing — compressed growth peak
                // only, no entry counted. A truncated chunk (validity
                // `Unknown`: the CRC cannot even be read) keeps the
                // full fail-closed retained charge below.
                let crc_valid = png_chunk_crc_valid(
                    reader,
                    start.saturating_add(rel).saturating_add(4),
                    chunk_len,
                );
                let validity = png_text_chunk_validity(
                    reader,
                    start.saturating_add(rel).saturating_add(8),
                    chunk_len,
                    ty,
                );
                let validity = if !crc_valid && validity != PngTextValidity::Unknown {
                    PngTextValidity::Invalid
                } else {
                    validity
                };
                let extra = if validity == PngTextValidity::Invalid {
                    raw_delta
                } else if let PngTextValidity::ZtxtInvalidMethod {
                    keyword_len,
                    keyword_high,
                } = validity
                {
                    // Invalid compression method: no entry is retained,
                    // but the keyword String for the already-scanned
                    // keyword is charged at its full doubling-growth
                    // peak (its Latin-1 bytes sit in the reused raw
                    // buffer, whose growth delta is charged above).
                    // A bad-CRC chunk never reaches here (downgraded to
                    // `Invalid` above), so it charges none of this.
                    raw_delta.saturating_add(png_keyword_string_peak(keyword_len, keyword_high))
                } else if let PngTextValidity::ItxtRejected {
                    keyword_len,
                    keyword_high,
                    language_len,
                    translated_len,
                    text_len,
                    stage,
                } = validity
                {
                    // iTXt rejected INSIDE `ITXtChunk::decode`: no entry
                    // is retained, but png already allocated the decoded
                    // strings up to the rejecting gate — the keyword
                    // String at its full doubling-growth PEAK (its
                    // Latin-1 bytes sit in the reused raw buffer, whose
                    // growth delta is charged above; the String is a
                    // separate allocation), plus the language-tag /
                    // translated-keyword Strings at their slice lengths
                    // and the uncompressed text copy at its length,
                    // per the stage reached. A bad-CRC chunk never
                    // reaches decode (downgraded to `Invalid` above), so
                    // it correctly charges none of this.
                    let strings = png_keyword_string_peak(keyword_len, keyword_high)
                        .saturating_add(match stage {
                            ItxtRejectStage::KeywordOnly => 0,
                            ItxtRejectStage::KeywordAndLanguage => language_len,
                            ItxtRejectStage::KeywordLanguageTranslatedText => language_len
                                .saturating_add(translated_len)
                                .saturating_add(text_len),
                        });
                    raw_delta.saturating_add(strings)
                } else {
                    if ty == b"zTXt" {
                        ztxt_entries = ztxt_entries.saturating_add(1);
                    } else {
                        itxt_entries = itxt_entries.saturating_add(1);
                    }
                    // Retained text copy (whole-chunk proxy above) PLUS
                    // the keyword `String`'s growth PEAK
                    // (`decode_iso_8859_1` collect), net of its Latin-1
                    // length: every keyword byte >= 0x80 becomes a 2-byte
                    // UTF-8 char, so the decoded keyword is
                    // `keyword_len + high_count` bytes — and that
                    // Latin-1 length is already inside the whole-chunk
                    // copy above. The collect reserves its size hint
                    // (the Latin-1 length) first and doubles once past
                    // it, so the peak is `png_keyword_string_peak`
                    // (3 * max(keyword_len, 8) with any growth past the
                    // initial capacity, else that capacity) — NOT
                    // `png_growth_peak(expanded)`: the next-pow2 model
                    // of the expanded length undercharged sparse-high
                    // keywords (79 B with 1 high byte peaks at 237 B,
                    // not 192 B) and overcharged dense ones (79 B
                    // all-high also peaks at 237 B, not 384 B). Charge
                    // `peak - keyword_len` on top of the chunk copy. A
                    // parse failure, or an `Unknown` (truncated)
                    // validity where the keyword cannot be trusted,
                    // keeps the fail-closed 2 * chunk_len bound.
                    let keyword_growth = if validity == PngTextValidity::Valid {
                        png_text_keyword_high_count(
                            reader,
                            start.saturating_add(rel).saturating_add(8),
                            chunk_len,
                        )
                        .map(|(keyword_len, high)| {
                            png_keyword_string_peak(keyword_len as u64, high as u64)
                                .saturating_sub(keyword_len as u64)
                        })
                        .unwrap_or_else(|| chunk_len.saturating_mul(2))
                    } else {
                        chunk_len.saturating_mul(2)
                    };
                    raw_delta
                        .saturating_add(chunk_len)
                        .saturating_add(keyword_growth)
                };
                if charge(&mut bound, extra) {
                    return MAX_DECODE_BYTES;
                }
            }
            b"tEXt" => {
                // Length cap before the CRC/validity scans (see the
                // zTXt/iTXt arm).
                if chunk_len > MAX_DECODE_BYTES {
                    return MAX_DECODE_BYTES;
                }
                let raw_delta = raw_growth_delta(&mut max_raw_chunk_len, chunk_len);
                // Invalid keyword/NUL: reused raw chunk buffer growth
                // delta only (see the zTXt/iTXt arm). Otherwise raw
                // growth delta + the retained Latin-1 `String` (up to
                // 2 B/byte expanded, doubling-growth peak on the
                // expanded length) + entry overhead.
                // CRC gate first (see the zTXt/iTXt arm): a bad-CRC
                // tEXt is skipped pre-parse by png and retains nothing
                // (a truncated chunk keeps the fail-closed charge).
                let crc_valid = png_chunk_crc_valid(
                    reader,
                    start.saturating_add(rel).saturating_add(4),
                    chunk_len,
                );
                let validity = png_text_chunk_validity(
                    reader,
                    start.saturating_add(rel).saturating_add(8),
                    chunk_len,
                    ty,
                );
                let validity = if !crc_valid && validity != PngTextValidity::Unknown {
                    PngTextValidity::Invalid
                } else {
                    validity
                };
                let extra = if validity == PngTextValidity::Invalid {
                    raw_delta
                } else {
                    // Entry overhead charged for the whole tEXt Vec at
                    // its pow2 capacity in `finish_bound!` (see above);
                    // the retained Latin-1 string's realloc transient is
                    // already its doubling-growth peak here.
                    text_entries = text_entries.saturating_add(1);
                    raw_delta.saturating_add(png_growth_peak(chunk_len.saturating_mul(2)))
                };
                if charge(&mut bound, extra) {
                    return MAX_DECODE_BYTES;
                }
            }
            b"eXIf" => {
                // Length cap before the CRC scan (see the zTXt/iTXt arm).
                if chunk_len > MAX_DECODE_BYTES {
                    return MAX_DECODE_BYTES;
                }
                let raw_delta = raw_growth_delta(&mut max_raw_chunk_len, chunk_len);
                // First eXIf only (wherever it appears — png retains it
                // when parsed, including after IDAT): raw chunk buffer
                // growth delta + retained copy (exact length) + the
                // `orientation()` clone of that copy (the `image`
                // crate's default `orientation()` clones the retained
                // eXIf via `exif_metadata()`; both copies must fit the
                // retained peak the callers check before asking) +
                // entry overhead. Duplicates are benignly rejected
                // pre-clone: raw growth delta only.
                let extra = if seen_exif
                    || !png_chunk_crc_valid(
                        reader,
                        start.saturating_add(rel).saturating_add(4),
                        chunk_len,
                    ) {
                    // Duplicate or bad-CRC (png skips bad-CRC chunks
                    // pre-parse, so they don't set seen-exif either):
                    // raw growth delta only.
                    raw_delta
                } else {
                    seen_exif = true;
                    raw_delta
                        .saturating_add(chunk_len.saturating_mul(2))
                        .saturating_add(PNG_ENTRY_OVERHEAD_BYTES)
                };
                if charge(&mut bound, extra) {
                    return MAX_DECODE_BYTES;
                }
            }
            _ => {
                // Uncounted ancillary (and any other) chunk. Per
                // vendored png's `start_chunk`, only chunks it marks
                // Process are buffered through the ONE reused raw
                // chunk buffer (`ReadChunkData` extends `raw_bytes`
                // only for Process; the counted arms above own the
                // unbounded Process kinds): the known fixed-size kinds
                // below, in their in-range lengths. Everything else
                // here is slice-skipped with no raw-buffer growth —
                // unknown ancillary chunks (`ChunkAction::Skip`),
                // known kinds at out-of-range lengths
                // (`ChunkAction::Reject`, e.g. a huge `gAMA` whose
                // length is not 4), and unrecognized critical chunks
                // (rejected before any data is read) — so they charge
                // 0 and must not update the running raw maximum.
                let buffered = match ty {
                    b"IHDR" => chunk_len == 13,
                    b"PLTE" => (3..=768).contains(&chunk_len),
                    b"sBIT" => (1..=4).contains(&chunk_len),
                    b"tRNS" => (1..=256).contains(&chunk_len),
                    b"pHYs" => chunk_len == 9,
                    b"gAMA" => chunk_len == 4,
                    b"acTL" => chunk_len == 8,
                    b"fcTL" => chunk_len == 26,
                    b"cHRM" => chunk_len == 32,
                    b"sRGB" => chunk_len == 1,
                    b"cICP" => chunk_len == 4,
                    b"mDCV" => chunk_len == 24,
                    b"cLLI" => chunk_len == 8,
                    b"bKGD" => (1..=6).contains(&chunk_len),
                    _ => false,
                };
                if buffered {
                    let raw_delta = raw_growth_delta(&mut max_raw_chunk_len, chunk_len);
                    if charge(&mut bound, raw_delta) {
                        return MAX_DECODE_BYTES;
                    }
                }
            }
        }
        rel = rel
            .saturating_add(8)
            .saturating_add(chunk_len)
            .saturating_add(4); // CRC
    }
    MAX_DECODE_BYTES
}

/// Extra retained bytes for a GIF first frame, as `(subframe, extension)`:
/// mirroring `GifDecoder::read_image` + the gif crate's `PixelConverter`,
/// a frame with `left == 0`, the canvas width, and
/// `top + height <= canvas height` writes directly into the canvas
/// output (no 4 B/px frame buffer), but its indexed pixels are still
/// staged whole-frame (1 B/px) in the converter while the RGBA output
/// is alive when the frame is non-interlaced — an interlaced frame
/// stages one row at a time. Any other first frame additionally gets
/// the temporary 4 B/frame-px subframe buffer. The second value charges
/// the XMP/ICC application-extension Vecs `read_info` accumulates before
/// the first frame (each capped at the gif crate's 50,000,000-byte
/// per-Vec limit) and retains through the decode. The walk is seek-only
/// over block headers/sub-block lengths and iteration bounded; budget
/// exhaustion fails closed at the decode cap.
fn gif_subframe_retained_bytes<R: BufRead + Seek>(
    reader: &mut R,
    start: u64,
    stream_len_rel: Option<u64>,
) -> (u64, u64) {
    const GIF_VEC_CAP: u64 = 50_000_000;
    const XMP_APP_ID: &[u8] = b"XMP DataXMP";
    const ICC_APP_ID: &[u8] = b"ICCRGBG1012";
    let at = |reader: &mut R, rel: u64, buf: &mut [u8]| -> bool {
        stream_len_rel.is_none_or(|len| rel.saturating_add(buf.len() as u64) <= len)
            && reader
                .seek(SeekFrom::Start(start.saturating_add(rel)))
                .is_ok()
            && reader.read_exact(buf).is_ok()
    };
    // Logical screen descriptor at rel 6: width(2) height(2) packed(1)…
    let mut lsd = [0u8; 5];
    if !at(reader, 6, &mut lsd) {
        return (0, 0);
    }
    let canvas_w = u64::from(u16::from_le_bytes([lsd[0], lsd[1]]));
    let canvas_h = u64::from(u16::from_le_bytes([lsd[2], lsd[3]]));
    let mut rel = 13u64;
    if lsd[4] & 0x80 != 0 {
        // Global color table: 3 * 2^(size+1) bytes.
        rel = rel.saturating_add(3 * (1u64 << ((lsd[4] & 0x07) + 1)));
    }
    // Retained XMP/ICC Vec sizes (peaks across repeated extensions of
    // the same kind, each capped at the gif crate's per-Vec limit).
    let mut xmp_peak = 0u64;
    let mut icc_peak = 0u64;
    // Charge the growth TRANSIENT, not just retained capacity: the
    // gif crate grows these Vecs with `try_reserve(additional)` per
    // sub-block — the first allocation is exactly the first chunk,
    // later growth doubles — so the capacity a final length `len`
    // can hold is the amortized-doubling WORST case (~2*len from a
    // non-power-of-two first chunk), not the next power of two (a
    // 6.5 MiB-length Vec can hold a ~13 MiB buffer). At that final
    // growth the old (~len) and new (~2*len) buffers coexist, so the
    // peak is 1.5x the capacity bound (~3*len worst case, e.g. len
    // 256 grown in 255-byte chunks peaks at 255 + 510 = 765) —
    // charging only the 2*len capacity undercounted the transient
    // the decoder actually allocates. The XMP terminator sub-block
    // is counted in `xmp_peak` (its `try_reserve(1)` + length-byte
    // push can itself trigger the final doubling when len ==
    // capacity). Small Vecs floor at the 8-byte minimum allocation.
    let extension_total = |xmp_peak: u64, icc_peak: u64| -> u64 {
        let capacity_bound = |len: u64| -> u64 {
            let len = len.min(GIF_VEC_CAP);
            if len == 0 {
                0
            } else {
                len.saturating_mul(2).max(8)
            }
        };
        let transient = |len: u64| -> u64 {
            let cap = capacity_bound(len);
            cap.saturating_add(cap / 2)
        };
        transient(xmp_peak).saturating_add(transient(icc_peak))
    };
    let mut budget = 1usize << 20;
    loop {
        if budget == 0 {
            // Exhaustion fails BOTH charges closed at the cap: returning
            // only the extension bytes counted so far let ~1M tiny
            // sub-blocks burn the budget before a large XMP/ICC app
            // extension, leaving `gif_extension_bytes` under the
            // inspect gate while `GifDecoder::new` then grew the Vecs
            // to their 50 MB caps. `u64::MAX` fails every gate closed.
            return (MAX_DECODE_BYTES, u64::MAX);
        }
        budget -= 1;
        let mut sep = [0u8; 1];
        if !at(reader, rel, &mut sep) {
            return (0, extension_total(xmp_peak, icc_peak));
        }
        rel = rel.saturating_add(1);
        match sep[0] {
            0x3B => return (0, extension_total(xmp_peak, icc_peak)), // trailer: no frame
            0x21 => {
                // Extension: label byte, then data sub-blocks. An
                // application extension (0xFF) whose first sub-block is
                // the 11-byte XMP/ICC identifier accumulates the
                // following sub-blocks into a retained Vec (XMP keeps a
                // length byte per sub-block); a fresh extension of the
                // same kind replaces the Vec.
                let mut label = [0u8; 1];
                if !at(reader, rel, &mut label) {
                    return (0, extension_total(xmp_peak, icc_peak));
                }
                rel = rel.saturating_add(1);
                let is_app = label[0] == 0xFF;
                #[derive(Clone, Copy, PartialEq)]
                enum AppKind {
                    Xmp,
                    Icc,
                }
                let mut app_kind: Option<AppKind> = None;
                let mut xmp_cur = 0u64;
                let mut icc_cur = 0u64;
                let mut first_sub_block = true;
                loop {
                    if budget == 0 {
                        // Budget exhaustion fails closed regardless of
                        // the bytes counted so far (see the outer loop).
                        return (MAX_DECODE_BYTES, u64::MAX);
                    }
                    budget -= 1;
                    let mut sz = [0u8; 1];
                    if !at(reader, rel, &mut sz) {
                        return (0, extension_total(xmp_peak, icc_peak));
                    }
                    rel = rel.saturating_add(1);
                    if sz[0] == 0 {
                        // Terminator sub-block: the gif crate still
                        // processes it through the XMP arm
                        // (`try_reserve(1)` + a 0 length-byte push), so
                        // it counts toward the retained length (and can
                        // trigger the final doubling — see the
                        // capacity charge above). ICC reserves 0 here.
                        if app_kind == Some(AppKind::Xmp) {
                            xmp_cur = xmp_cur.saturating_add(1).min(GIF_VEC_CAP);
                            xmp_peak = xmp_peak.max(xmp_cur);
                        }
                        break;
                    }
                    if is_app && first_sub_block {
                        first_sub_block = false;
                        if sz[0] == 11 {
                            let mut ident = [0u8; 11];
                            if at(reader, rel, &mut ident) {
                                if ident.as_slice() == XMP_APP_ID {
                                    app_kind = Some(AppKind::Xmp);
                                    xmp_cur = 0;
                                } else if ident.as_slice() == ICC_APP_ID {
                                    app_kind = Some(AppKind::Icc);
                                    icc_cur = 0;
                                }
                            }
                        }
                    } else if let Some(kind) = app_kind {
                        match kind {
                            // XMP retains data.len() as a byte plus the data.
                            AppKind::Xmp => {
                                xmp_cur = xmp_cur
                                    .saturating_add(1)
                                    .saturating_add(u64::from(sz[0]))
                                    .min(GIF_VEC_CAP);
                                xmp_peak = xmp_peak.max(xmp_cur);
                            }
                            AppKind::Icc => {
                                icc_cur = icc_cur.saturating_add(u64::from(sz[0])).min(GIF_VEC_CAP);
                                icc_peak = icc_peak.max(icc_cur);
                            }
                        }
                    }
                    rel = rel.saturating_add(u64::from(sz[0]));
                }
            }
            0x2C => {
                // Image descriptor: left(2) top(2) width(2) height(2) packed(1).
                let mut desc = [0u8; 9];
                if !at(reader, rel, &mut desc) {
                    return (0, extension_total(xmp_peak, icc_peak));
                }
                let left = u64::from(u16::from_le_bytes([desc[0], desc[1]]));
                let top = u64::from(u16::from_le_bytes([desc[2], desc[3]]));
                let w = u64::from(u16::from_le_bytes([desc[4], desc[5]]));
                let h = u64::from(u16::from_le_bytes([desc[6], desc[7]]));
                let interlaced = desc[8] & 0x40 != 0;
                let direct = left == 0 && w == canvas_w && top.saturating_add(h) <= canvas_h;
                // PixelConverter indexed staging: whole frame (1 B/px)
                // for a non-interlaced frame, one row for an interlaced
                // one. Non-direct frames ALSO allocate the image
                // crate's 4 B/px temporary subframe buffer (and, for a
                // frame larger than the canvas, the allocation the
                // decoder attempts from those dims before any bounds
                // rejection). Capped fail-closed.
                let frame_px = w.saturating_mul(h);
                let indexed = if interlaced { w } else { frame_px };
                let subframe = if direct {
                    indexed
                } else {
                    frame_px.saturating_mul(4).saturating_add(indexed)
                }
                .min(MAX_DECODE_BYTES);
                return (subframe, extension_total(xmp_peak, icc_peak));
            }
            _ => return (0, extension_total(xmp_peak, icc_peak)),
        }
    }
}

/// Extra retained bytes for a TGA decode's raw-buffer expansion copy,
/// parsing the 18-byte header the way the vendored `TgaDecoder::new`
/// validates it. The copy (`vec_try_with_capacity(num_raw_bytes)` then
/// `extend_from_slice`, while the output buffer is alive) happens only
/// for colour-mapped images (types 1/9 with a colour map present) and
/// for 15-bit true-colour (Rgb5x1) images; every other header — including
/// anything that is not a plausible/supported TGA header at all — charges
/// 0. `num_raw_bytes = width * height * ceil(pixel_depth/8)`.
/// A TGA header the vendored decoder accepts, parsed the way its
/// `TgaDecoder::new` validates it (supported image types, colour-map
/// constraints, and the exhaustive colour-type match). `None` for
/// anything else.
struct TgaHeaderInfo {
    width: u64,
    height: u64,
    pixel_depth: u64,
    map_entry_size: u64,
    map_type: u8,
    map_length: u64,
    color_mapped: bool,
    is_color: bool,
    attrib_bits: u64,
    other_bits: u64,
}

fn parse_tga_header<R: BufRead + Seek>(reader: &mut R, start: u64) -> Option<TgaHeaderInfo> {
    let mut h = [0u8; 18];
    if reader.seek(SeekFrom::Start(start)).is_err() || reader.read_exact(&mut h).is_err() {
        return None;
    }
    let map_type = h[1];
    let image_type = h[2];
    // No image-type whitelist: the vendored `TgaDecoder` maps type 0
    // (`NoImageData`) and every unknown type byte to a non-colour,
    // non-colour-mapped image, exactly like grayscale types 3/11 — so
    // those shapes are plausible TGAs for the hint whenever the
    // (attrib, other, is_color) tuple below matches a grayscale tuple.
    // Colour-mapped/colour types keep their exact set via
    // `color_mapped`/`is_color` below.
    let map_entry_size = u64::from(h[7]);
    let width = u64::from(u16::from_le_bytes([h[12], h[13]]));
    let height = u64::from(u16::from_le_bytes([h[14], h[15]]));
    let pixel_depth = u64::from(h[16]);
    let attrib_bits = u64::from(h[17] & 0x0F);
    if width == 0 || height == 0 {
        return None;
    }
    let color_mapped = matches!(image_type, 1 | 9);
    let is_color = matches!(image_type, 1 | 2 | 9 | 10);
    if color_mapped
        && (map_type != 1 || ![8, 16].contains(&pixel_depth) || pixel_depth > map_entry_size)
    {
        return None;
    }
    // Colour type the vendored decoder would select (mirrors its match).
    let total_bits = if color_mapped {
        map_entry_size
    } else {
        pixel_depth
    };
    let other_bits = total_bits.checked_sub(attrib_bits)?;
    let supported = matches!(
        (attrib_bits, other_bits, is_color),
        (0, 32, true)
            | (8, 24, true)
            | (0, 24, true)
            | (1, 15, true)
            | (0, 15, true)
            | (0, 16, true)
            | (8, 8, false)
            | (0, 8, false)
            | (8, 0, false)
    );
    if !supported {
        return None;
    }
    if map_type == 1 && ![15, 16, 24, 32].contains(&map_entry_size) {
        return None;
    }
    Some(TgaHeaderInfo {
        width,
        height,
        pixel_depth,
        map_entry_size,
        map_type,
        map_length: u64::from(u16::from_le_bytes([h[5], h[6]])),
        color_mapped,
        is_color,
        attrib_bits,
        other_bits,
    })
}

fn tga_expansion_bound<R: BufRead + Seek>(reader: &mut R, start: u64) -> u64 {
    let Some(info) = parse_tga_header(reader, start) else {
        return 0;
    };
    let rgb5x1 = info.is_color
        && matches!(
            (info.attrib_bits, info.other_bits),
            (1, 15) | (0, 15) | (0, 16)
        );
    let color_map_present = info.color_mapped && info.map_type == 1;
    if !color_map_present && !rgb5x1 {
        return 0;
    }
    // The colour map itself is read into a Vec retained in the decoder
    // for the whole decode: charge it alongside the expansion copy
    // whenever a map is present (`map_type == 1`), including on the
    // Rgb5x1 path. The vendored decoder PRE-EXPANDS 15/16-bit entries
    // to 3-byte RGB entries before retaining the map, so a <=16-bit
    // entry is retained at max(ceil(bits/8), 3) bytes (charging the
    // raw 2 bytes undercounted ~128 KiB at the maximum map length);
    // 24/32-bit entries retain their raw byte count. The retained
    // Vec's capacity is the next power of two at/above its length
    // (2^k in `png_capacity_bound` terms).
    //
    // Charge 3 * 2^k, not just the retained capacity 2^k: for
    // 15/16-bit entries the RAW map Vec (2 bytes/entry, exact
    // `try_reserve` length) coexists with the expanded Vec through
    // its growth, whose transient is capacity + half capacity
    // (1.5 * 2^k) — the construction peak is raw + transient, up to
    // (2/3 + 1.5) * 2^k < 3 * 2^k (raw is 2/3 of the 3-byte retained
    // length, which is <= 2^k). For 24/32-bit entries there is no
    // expansion and the peak is the raw length alone (<= 2^k), so
    // 3 * 2^k remains a safe envelope there too. Charging 2^k alone
    // undercounted the 15/16-bit construction peak by over half.
    // Charged only when the map is actually consumed (a colour-mapped
    // image with a map present): a non-colour-mapped Rgb5x1 header that
    // merely declares `map_type == 1` never reads/retains a map in the
    // vendored decoder, so charging it overstated the bound.
    let color_map_bytes = if color_map_present {
        let retained_entry_bytes = if info.map_entry_size <= 16 {
            info.map_entry_size.div_ceil(8).max(3)
        } else {
            info.map_entry_size.div_ceil(8)
        };
        png_capacity_bound(info.map_length.saturating_mul(retained_entry_bytes)).saturating_mul(3)
    } else {
        0
    };
    info.width
        .saturating_mul(info.height)
        .saturating_mul(info.pixel_depth.div_ceil(8))
        .saturating_add(color_map_bytes)
        .min(MAX_DECODE_BYTES)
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
    let mut stream_len_rel: Option<u64> = None;
    let mut iter_budget: usize = match reader.seek(SeekFrom::End(0)) {
        Ok(end) => {
            stream_len_rel = Some(end.saturating_sub(start));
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
    out.input_bytes = stream_len_rel.unwrap_or(0);
    // All offsets below are RELATIVE to the saved start position: the reader may be
    // positioned mid-stream (embedded image), and absolute offsets would scan the
    // wrong bytes (and restore to the wrong place only by luck).
    let mut header = [0u8; 12];
    if reader.read_exact(&mut header).is_err() {
        restore(reader);
        return out;
    }
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WEBP" {
        // Non-WebP retained-input features (see the fields on
        // `WebpPrescan`): sniffed from the same 12-byte header, with
        // seek-only bounded walks for PNG ancillary chunks and the GIF
        // first frame. The reader position is restored either way.
        if &header[..8] == b"\x89PNG\r\n\x1a\n" {
            out.png_ancillary_bound = png_ancillary_retained_bound(reader, start, stream_len_rel);
            // IHDR data follows the signature + chunk header at
            // `start + 16`: width(4 BE) height(4 BE) bit_depth(1)
            // color_type(1) — everything the UnfilteringBuffer peak
            // model needs. An unreadable IHDR fails closed (a decoder
            // that cannot construct never reaches the peak check, but
            // the inspect shortcut must not answer from a short frame).
            let mut ihdr = [0u8; 10];
            out.png_unfilter_bytes = if reader
                .seek(SeekFrom::Start(start.saturating_add(16)))
                .is_ok()
                && reader.read_exact(&mut ihdr).is_ok()
            {
                png_unfilter_buffer_peak(
                    u32::from_be_bytes(ihdr[0..4].try_into().unwrap()),
                    u32::from_be_bytes(ihdr[4..8].try_into().unwrap()),
                    u64::from(ihdr[8]),
                    u64::from(ihdr[9]),
                )
            } else {
                MAX_DECODE_BYTES
            };
        } else if &header[..6] == b"GIF87a" || &header[..6] == b"GIF89a" {
            let (gif_subframe, gif_extension) =
                gif_subframe_retained_bytes(reader, start, stream_len_rel);
            out.gif_subframe_bytes = gif_subframe;
            out.gif_extension_bytes = gif_extension;
        } else if &header[..2] == b"\xFF\xD8" {
            out.is_jpeg = true;
            let jpeg = jpeg_prescan(reader, start);
            out.jpeg_coeff_bytes = jpeg.coeff_bytes;
            out.jpeg_scratch_bytes = jpeg.scratch_bytes;
            out.jpeg_header_metadata_bytes = jpeg.header_metadata_bytes;
        } else {
            // No magic for TGA: a strict header parse decides whether the
            // vendored decoder's expansion copy applies (0 otherwise),
            // and — separately — whether the header is a plausible TGA
            // at all, so decode entry points can hand the decoder the
            // explicit format hint guessing can never produce.
            out.tga_plausible = parse_tga_header(reader, start).is_some();
            out.tga_expansion_bytes = tga_expansion_bound(reader, start);
        }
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
    let read_span_at = |reader: &mut R, rel: u64, len: usize| -> Option<Vec<u8>> {
        reader
            .seek(SeekFrom::Start(start.saturating_add(rel)))
            .ok()?;
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).ok()?;
        Some(buf)
    };
    // Partial span read: whatever bytes are actually present (up to
    // `max_len`), never zero-padding a short read into a full span and
    // never discarding a short read's bytes. Used for the VP8 partition
    // size array, where a truncated stream whose first partition is
    // complete but fewer than 21 size bytes follow must still charge
    // the allocations the vendored decoder made from the sizes present.
    let read_span_at_partial = |reader: &mut R, rel: u64, max_len: usize| -> Vec<u8> {
        if reader
            .seek(SeekFrom::Start(start.saturating_add(rel)))
            .is_err()
        {
            return Vec::new();
        }
        let mut buf = vec![0u8; max_len];
        let mut filled = 0usize;
        while filled < max_len {
            match reader.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => break,
            }
        }
        buf.truncate(filled);
        buf
    };
    // Inner VP8 dims from a frame header at payload rel `payload_rel`
    // (frame tag 3 B, `9D 01 2A` start code, then 14-bit LE dims),
    // INCLUDING zero dims — a zero-dimension VP8 header is a mismatch
    // against any real ANMF frame, not an absent header.
    let vp8_raw_dims_at = |reader: &mut R, payload_rel: u64| -> Option<(u32, u32)> {
        let hdr = read_span_at(reader, payload_rel, 10)?;
        if hdr[3..6] != [0x9d, 0x01, 0x2a] {
            return None;
        }
        let le14 = |at: usize| u32::from(u16::from_le_bytes([hdr[at], hdr[at + 1]])) & 0x3fff;
        Some((le14(6), le14(8)))
    };
    let vp8_dims_at = |reader: &mut R, payload_rel: u64| -> Option<(u32, u32)> {
        let (w, h) = vp8_raw_dims_at(reader, payload_rel)?;
        (w > 0 && h > 0).then_some((w, h))
    };
    // Animated VP8-vs-ANMF-frame mismatch: inner dims exceeding the
    // frame, or a zero inner dimension against a nonzero frame (the
    // decoder's ALPH/VP8 frame path assumes the frame buffer holds the
    // inner frame). The limit check rejects these fail-closed.
    let vp8_mismatch_at = |reader: &mut R, payload_rel: u64, frame: Option<(u32, u32)>| -> bool {
        let Some((w, h)) = vp8_raw_dims_at(reader, payload_rel) else {
            return false;
        };
        w == 0 || h == 0 || frame.is_some_and(|(fw, fh)| w > fw || h > fh)
    };
    let vp8_padded_px_at = |reader: &mut R, payload_rel: u64| -> Option<u64> {
        let (w, h) = vp8_dims_at(reader, payload_rel)?;
        Some(
            u64::from(w.div_ceil(16))
                .saturating_mul(16)
                .saturating_mul(u64::from(h.div_ceil(16)).saturating_mul(16)),
        )
    };
    // Claimed partition allocations for the VP8 stream at `payload_rel`:
    // assemble header + first-partition + size-array bytes (each bounded)
    // and run the shared we-formats probe over the synthetic buffer.
    let vp8_claimed_at = |reader: &mut R, payload_rel: u64, size: u64| -> u64 {
        if size < 3 {
            return 0;
        }
        let Some(hdr) = read_span_at(reader, payload_rel, 10) else {
            return 0;
        };
        let tag = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], 0]);
        let keyframe = tag & 1 == 0;
        let header_len = if keyframe { 10 } else { 3 };
        if keyframe && (size < 10 || hdr[3..6] != [0x9d, 0x01, 0x2a]) {
            return 0;
        }
        let first_size = (tag >> 5) as u64;
        let present_end = match stream_len_rel {
            Some(len) => payload_rel.saturating_add(size).min(len),
            None => payload_rel.saturating_add(size),
        };
        let first_start = payload_rel.saturating_add(header_len);
        let first_present = first_size.min(present_end.saturating_sub(first_start));
        let mut buf: Vec<u8> = hdr[..header_len as usize].to_vec();
        if first_present > 0 {
            match read_span_at(reader, first_start, first_present as usize) {
                Some(data) => buf.extend_from_slice(&data),
                None => return u64::try_from(first_size.div_ceil(4) * 4).unwrap_or(u64::MAX),
            }
        }
        if first_present == first_size && first_size > 0 {
            // Read the size array PARTIALLY: a truncated stream whose
            // first partition is complete but fewer than 21 size bytes
            // follow still yields the sizes that ARE present (the
            // decoder's `init_partitions` allocates the first partition
            // before failing the size read, and claims further
            // partitions from the sizes it got). The all-or-nothing
            // 21-byte read charged nothing for those allocations.
            let sizes_start = first_start + first_size;
            let sizes_present = match stream_len_rel {
                Some(len) => (len.saturating_sub(sizes_start)).min(21),
                None => 21,
            };
            if sizes_present > 0 {
                // Partial-capable read: present size bytes charge even
                // when fewer than the full 21 follow (or the stream
                // length was unavailable and the read comes up short).
                let sizes = read_span_at_partial(reader, sizes_start, sizes_present as usize);
                buf.extend_from_slice(&sizes);
            }
        }
        // Pad the synthetic buffer like the vendored partition allocation
        // (`vec![[0; 4]; size.div_ceil(4)]`, zero-filled): zero-pad to a
        // 4-byte boundary plus ONE synthetic zero byte, mirroring the bool
        // decoder's final-partial-chunk padding and its single one-past-the
        // -end byte, so the shared probe can read the last chunk exactly as
        // the vendored decoder would.
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
        buf.push(0);
        truongpaper_we_formats::binary::vp8_partition_claimed_bytes(
            &buf,
            0,
            usize::try_from(size).unwrap_or(usize::MAX),
        )
    };
    // Bounded read of a VP8L payload prefix for the shared meta-Huffman
    // count: the entropy image sits right after the transforms near the
    // stream start, so a bounded prefix decides it for every stream whose
    // dims fit the decode budget; a longer stream that does not parse in
    // the window fails closed (unknown groups) like we-formats' probe.
    const META_READ_CAP: usize = 16 * 1024 * 1024;
    let parse_meta_at = |reader: &mut R,
                         payload_rel: u64,
                         size: u64,
                         implicit: Option<(u32, u32)>|
     -> Option<(u32, u64)> {
        let len = usize::try_from(size.min(META_READ_CAP as u64)).ok()?;
        if len == 0 {
            return None;
        }
        let data = read_span_at(reader, payload_rel, len)?;
        truongpaper_we_formats::binary::vp8l_meta_group_info(&data, implicit)
    };
    // Whether a VP8L stream's header carries `alpha_is_used`: signature
    // byte, then the LSB-first 14+14+1+3 bit header — the alpha bit is
    // bit 28 overall, i.e. 0x10 of the fifth payload byte.
    let vp8l_alpha_at = |reader: &mut R, payload_rel: u64, size: u64| -> bool {
        size >= 5
            && read_span_at(reader, payload_rel, 5)
                .is_some_and(|h| h[0] == 0x2f && h[4] & 0x10 != 0)
    };
    let mut seen_top_alph = false;
    // Path-prioritized candidates (charged only on the vendored decoder's
    // consumed path after the walk — see the post-loop resolution): first
    // top-level VP8/VP8L/ALPH occurrence, VP8X alpha flag, and the FIRST
    // ANMF frame's first two subchunks under both registration models
    // (`frame_real`: headers at assumed positions, the animated
    // `read_frame` model; `frame_reg`: second header read sequentially,
    // the static chunk-map model). Tuple: (fourcc, payload_rel, size,
    // ALPH-lossless flag for ALPH entries).
    let mut first_chunk: [u8; 4] = [0; 4];
    let mut seen_first_chunk = false;
    let mut top_vp8: Option<(u64, u64)> = None;
    let mut top_vp8l: Option<(u64, u64)> = None;
    let mut top_alph: Option<(u64, u64, Option<bool>)> = None;
    let mut vp8x_alpha = false;
    let mut first_anmf_seen = false;
    let mut first_frame_dims: Option<(u32, u32)> = None;
    let mut frame_real: Vec<([u8; 4], u64, u64, Option<bool>)> = Vec::new();
    let mut frame_reg: Vec<([u8; 4], u64, u64, Option<bool>)> = Vec::new();
    // EXIF size candidates for the REGISTERED chunk (image-webp's
    // chunk map `entry().or_insert()`: first-wins). The first top-level
    // EXIF in scan order wins registration regardless of where an ANMF
    // sits in the file (the first ANMF's subchunks register only
    // post-loop, when no top-level EXIF was registered); within the
    // first ANMF's first two subchunks, the first EXIF subchunk wins.
    // Only the registered candidate's size convicts (resolved after
    // the walk): an oversized UNREGISTERED EXIF (a duplicate top-level
    // EXIF, or an ANMF EXIF shadowed by any top-level EXIF) is never
    // materialized by `orientation()` and must not fail closed.
    let mut first_top_exif_size: Option<u64> = None;
    let mut first_anmf_exif_size: Option<u64> = None;
    let mut offset = 12u64;
    // The simple (non-VP8X) path ignores the RIFF size entirely: the
    // vendored decoder reads the first chunk header at offset 12
    // unconditionally, so a `riff_size ≤ 4` header must not hide a simple
    // VP8/VP8L stream from the charges below. Admit exactly that first
    // header (the loop still stops after it unless the declared end is
    // further out).
    if riff_end <= offset {
        if let Some((fourcc, _)) = read_chunk_at(reader, offset) {
            if &fourcc == b"VP8 " || &fourcc == b"VP8L" {
                riff_end = offset + 1;
            }
        }
    }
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
        if !seen_first_chunk {
            first_chunk = fourcc;
            seen_first_chunk = true;
        }
        // Mirror the decoder's bound: image-webp's VP8X branch scans up to
        // `riff_size - 12` bytes past the VP8X payload, i.e. `riff_end` extended by
        // the VP8X chunk's rounded size. A chunk planted in that extension is
        // reachable by the decoder, so the prescan must reach it too.
        if offset == 12 && &fourcc == b"VP8X" {
            riff_end = riff_end.saturating_add(size.saturating_add(size & 1));
            // Retained-allocation features from the VP8X payload: animation
            // flag (byte 0, bit 1) and canvas (24-bit LE w-1/h-1 at +4/+7).
            if let Some(flags) = read_byte_at(reader, offset + 8) {
                out.animated = flags & 0x02 != 0;
                vp8x_alpha = flags & 0x10 != 0;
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
        // Candidate recording only: charges are resolved post-loop on the
        // consumed path (stray chunks off that path never contribute).
        if &fourcc == b"VP8 " && top_vp8.is_none() {
            top_vp8 = Some((offset + 8, size));
        }
        if &fourcc == b"VP8L" && top_vp8l.is_none() {
            top_vp8l = Some((offset + 8, size));
        }
        if &fourcc == b"ALPH" && !seen_top_alph {
            seen_top_alph = true;
            let lossless = if size >= 1 {
                read_byte_at(reader, offset + 8).map(|b| b & 0b11 == 1)
            } else {
                None
            };
            top_alph = Some((offset + 8, size, lossless));
        }
        if &fourcc == b"EXIF" && first_top_exif_size.is_none() {
            first_top_exif_size = Some(size);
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
            // Only the FIRST ANMF is on a consumed path (animated
            // `read_frame` / static chunk-map registration both take the
            // first frame); later frames' subchunks are candidates for
            // nothing (their EXIF headers are walked below but never
            // materialized, so the over-limit check ignores them).
            let is_first_anmf = !first_anmf_seen;
            first_anmf_seen = true;
            // ANMF frame dims (24-bit LE w-1/h-1 at frame-header +6/+9):
            // the animated frame buffer (and an ALPH VP8L stream's implicit
            // dims) are sized by these, not the canvas.
            let mut anmf_frame_dims: Option<(u32, u32)> = None;
            if let Some(dims) = read_span_at(reader, offset + 8 + 6, 6) {
                let le24 = |at: usize| {
                    u32::from(dims[at])
                        | (u32::from(dims[at + 1]) << 8)
                        | (u32::from(dims[at + 2]) << 16)
                };
                let frame_dims = (le24(0) + 1, le24(3) + 1);
                anmf_frame_dims = Some(frame_dims);
                if is_first_anmf {
                    first_frame_dims = Some(frame_dims);
                    out.frame_px = u64::from(frame_dims.0).saturating_mul(u64::from(frame_dims.1));
                }
            }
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
                // Stop once the REGISTERED subchunks are consumed: only
                // the first ANMF's first two subchunks can register (see
                // the candidate recording below), so later subchunks of
                // this frame and every subchunk of later ANMFs are
                // candidates for nothing. Walking them anyway burned
                // `iter_budget` on dead frames and could exhaust it —
                // failing the whole prescan closed — on files whose
                // verdict was already determined by the registered
                // subchunks.
                if !is_first_anmf || seen >= 2 {
                    break;
                }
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
                // Payload position for this subchunk as the decoder
                // consumes it: the REGISTERED range start (`sub + 8`, the
                // assumed offset after the previous subchunk's claimed
                // payload). For the second subchunk the header was read
                // sequentially at `read_at`, but its registered payload —
                // where a later chunk-map read starts, and where
                // `read_frame` seeks for the VP8 stream after ALPH — is
                // `sub + 8`; inner dims / ALPH info / VP8L meta bytes are
                // read there, never at `read_at + 8`.
                let payload_at = sub.saturating_add(8);
                // Candidate recording for the first frame's first two
                // subchunks, under both models (see the candidate block
                // above): `frame_reg` from the sequential header just
                // read (`sub_fourcc`/`sub_size` at `read_at`), payload at
                // the assumed `payload_at`; `frame_real` with the header
                // re-read at its REAL assumed position `sub` — for a
                // well-formed [ALPH, VP8] frame the sequential read lands
                // inside ALPH payload bytes, while `read_frame` seeks to
                // the real second header after the ALPH payload.
                if is_first_anmf && seen < 2 {
                    let reg_lossless = if &sub_fourcc == b"ALPH" && sub_size >= 1 {
                        read_byte_at(reader, payload_at).map(|b| b & 0b11 == 1)
                    } else {
                        None
                    };
                    frame_reg.push((sub_fourcc, payload_at, sub_size, reg_lossless));
                    let (real_fourcc, real_size) = if seen == 0 {
                        (sub_fourcc, sub_size)
                    } else {
                        read_chunk_at(reader, sub).unwrap_or((sub_fourcc, sub_size))
                    };
                    let real_lossless = if &real_fourcc == b"ALPH" && real_size >= 1 {
                        read_byte_at(reader, payload_at).map(|b| b & 0b11 == 1)
                    } else {
                        None
                    };
                    frame_real.push((real_fourcc, payload_at, real_size, real_lossless));
                }
                let _ = anmf_frame_dims;
                // Only the materialized subchunks (first ANMF, first two —
                // the ones the decoder registers/reads) can reach
                // `orientation()`; an EXIF header in a later frame or a
                // later subchunk is never materialized. Record only the
                // FIRST such EXIF subchunk (registration first-wins);
                // whether it convicts is resolved after the walk,
                // against any top-level EXIF (see
                // `first_top_exif_size`).
                if is_first_anmf
                    && seen < 2
                    && &sub_fourcc == b"EXIF"
                    && first_anmf_exif_size.is_none()
                {
                    first_anmf_exif_size = Some(sub_size);
                }
                sub = sub
                    .saturating_add(8)
                    .saturating_add(sub_size.saturating_add(sub_size & 1));
                seen += 1;
            }
        }
        offset = offset
            .saturating_add(8)
            .saturating_add(size.saturating_add(size & 1));
    }
    // Registered-EXIF resolution (see the candidate notes above): the
    // first top-level EXIF anywhere in the scan wins; only when there
    // is none does the first ANMF's first EXIF subchunk register. An
    // oversized unregistered EXIF never reaches `orientation()`.
    // VP8X gate: the chunk map (and with it any EXIF registration) is
    // built only on the extended path — a simple file whose first
    // chunk is VP8/VP8L never materializes a top-level EXIF chunk for
    // `orientation()`, so an oversized EXIF there must not convict.
    // Any other first chunk keeps the fail-closed verdict (the
    // extended scan is the only path that registers EXIF, and a
    // non-VP8X/non-image first chunk is never a decodable simple file).
    let simple_first = seen_first_chunk && (&first_chunk == b"VP8 " || &first_chunk == b"VP8L");
    let registered_size = if simple_first {
        None
    } else {
        first_top_exif_size.or(first_anmf_exif_size)
    };
    if let Some(registered_size) = registered_size {
        if registered_size > MAX_WEBP_EXIF_BYTES {
            out.over_exif_limit = true;
        }
    }
    // Path-prioritized resolution (mirroring image-webp's consumed paths):
    // only the stream the vendored decoder would actually decode charges
    // meta-Huffman groups / VP8 retention / ALPH planes — stray chunks off
    // that path (a stray top-level VP8L before an animated ANMF, an ALPH
    // before a static VP8L, …) contribute nothing, and the charge is the
    // max over the actually-consumed stream only.
    let clamped_payload = |payload: u64, size: u64| -> u64 {
        match stream_len_rel {
            Some(len) => size.min(len.saturating_sub(payload)),
            None => size,
        }
    };
    let set_vp8 = |reader: &mut R, out: &mut WebpPrescan, payload: u64, size: u64| {
        out.vp8_padded_px = vp8_padded_px_at(reader, payload).unwrap_or(0);
        out.vp8_padded_w = vp8_dims_at(reader, payload)
            .map(|(w, _)| u64::from(w.div_ceil(16).saturating_mul(16)))
            .unwrap_or(0);
        out.vp8_payload_bytes = clamped_payload(payload, size);
        out.vp8_partition_claimed_bytes = vp8_claimed_at(reader, payload, size);
    };
    let set_meta = |reader: &mut R,
                    out: &mut WebpPrescan,
                    payload: u64,
                    size: u64,
                    implicit: Option<(u32, u32)>| {
        match parse_meta_at(reader, payload, size, implicit) {
            Some((groups, entropy_px)) => {
                out.meta_groups = groups;
                out.entropy_px = entropy_px;
            }
            None => out.meta_groups = u32::MAX,
        }
    };
    if out.animated {
        // `read_frame` on the first frame only: real subchunk positions.
        match frame_real.first() {
            Some((fc, payload, size, _)) if fc == b"VP8 " => {
                set_vp8(reader, &mut out, *payload, *size);
                // Inner VP8 dims must fit the ANMF frame dims (and be
                // nonzero): a mismatch is rejected by the limit check,
                // never charged (or worse, trusted for plane allocation)
                // as-is.
                if vp8_mismatch_at(reader, *payload, first_frame_dims) {
                    out.vp8_dims_mismatch = true;
                }
            }
            Some((fc, payload, size, _)) if fc == b"VP8L" => {
                out.has_vp8l = true;
                out.vp8l_alpha = vp8l_alpha_at(reader, *payload, *size);
                set_meta(reader, &mut out, *payload, *size, None);
            }
            Some((fc, payload, size, lossless)) if fc == b"ALPH" => {
                match lossless {
                    Some(true) => out.alph_lossless = true,
                    Some(false) => out.alph_raw = true,
                    None => {}
                }
                // The next REAL subchunk is the VP8 stream (no fourcc
                // check in `read_frame`): dims + payload from its header
                // at the real assumed position.
                if let Some((_, p2, s2, _)) = frame_real.get(1) {
                    set_vp8(reader, &mut out, *p2, *s2);
                    if vp8_mismatch_at(reader, *p2, first_frame_dims) {
                        out.vp8_dims_mismatch = true;
                    }
                }
                if *lossless == Some(true) {
                    // Lossless ALPH is a VP8L stream at FRAME dims;
                    // `read_frame` refuses frame dims over 16384 first.
                    if first_frame_dims.is_some_and(|(w, h)| w > 16384 || h > 16384) {
                        out.meta_groups = u32::MAX;
                    } else {
                        set_meta(
                            reader,
                            &mut out,
                            payload.saturating_add(1),
                            size.saturating_sub(1),
                            first_frame_dims,
                        );
                    }
                }
            }
            _ => {}
        }
    } else if &first_chunk == b"VP8 " {
        if let Some((payload, size)) = top_vp8 {
            set_vp8(reader, &mut out, payload, size);
        }
    } else if &first_chunk == b"VP8L" {
        if let Some((payload, size)) = top_vp8l {
            out.has_vp8l = true;
            out.vp8l_alpha = vp8l_alpha_at(reader, payload, size);
            set_meta(reader, &mut out, payload, size, None);
        }
    } else if &first_chunk == b"VP8X" {
        // Extended static: chunk-map priority — VP8L first (top-level,
        // else the first frame's registered subchunk), else VP8 with
        // ALPH only under the VP8X alpha flag. Registered subchunks use
        // the sequential-header model; ALPH meta is at CANVAS dims here
        // (frame dims only on the animated path above).
        let reg_find = |want: &[u8; 4]| {
            frame_reg
                .iter()
                .find(|(fc, _, _, _)| fc == want)
                .map(|(_, p, s, l)| (*p, *s, *l))
        };
        if let Some((payload, size)) =
            top_vp8l.or_else(|| reg_find(b"VP8L").map(|(p, s, _)| (p, s)))
        {
            out.has_vp8l = true;
            // Extended path: alpha presence is floored by the VP8X flag
            // ONLY — the VP8L stream's own `alpha_is_used` bit is not
            // consulted here (it governs the simple path above).
            out.vp8l_alpha = vp8x_alpha;
            set_meta(reader, &mut out, payload, size, None);
        } else {
            let mut vp8_consumed = false;
            if let Some((payload, size)) =
                top_vp8.or_else(|| reg_find(b"VP8 ").map(|(p, s, _)| (p, s)))
            {
                vp8_consumed = true;
                set_vp8(reader, &mut out, payload, size);
            }
            // ALPH is only read on the VP8 branch (`read_image` errors
            // ChunkMissing without a VP8 range before touching ALPH).
            if vp8_consumed && vp8x_alpha {
                if let Some((payload, size, lossless)) = top_alph.or_else(|| reg_find(b"ALPH")) {
                    match lossless {
                        Some(true) => {
                            out.alph_lossless = true;
                            let canvas = out.canvas;
                            set_meta(
                                reader,
                                &mut out,
                                payload.saturating_add(1),
                                size.saturating_sub(1),
                                canvas,
                            );
                        }
                        Some(false) => out.alph_raw = true,
                        None => {}
                    }
                }
            }
        }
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
/// Largest encoded input handed to a decoder on the inspect path. The JPEG
/// decoder (`image` crate) `read_to_end`s the whole stream inside
/// `into_decoder()` — before any dimension limits could be checked — so an
/// unbounded file would allocate unboundedly just to report its dimensions.
/// The inspect path therefore caps the decoder read with `take()` at this
/// size and rejects over-limit NON-JPEG inputs outright from the stream
/// LENGTH (seek, no read); over-limit JPEGs are instead judged — and
/// answered, EXIF-swap included — from the bounded SOF prescan alone, which
/// streams the header by seek without ever loading the whole file.
pub const MAX_INSPECT_BYTES: u64 = 64 * 1024 * 1024;

/// Result of the bounded JPEG header prescan (see [`jpeg_prescan`]).
#[derive(Debug, Default)]
struct JpegPrescanInfo {
    dims: Option<(u32, u32)>,
    /// EXIF Orientation (1..=8) from the first parseable APP1 `Exif\0\0`
    /// segment, or 1 when none was found: lets the over-`MAX_INSPECT_BYTES`
    /// JPEG path answer swapped dims from the prescan alone (the decoder
    /// constructor is never handed the oversized stream).
    orientation: u8,
    /// SOF component count of the dims frame (0 when no SOF was
    /// recorded): the colour type's bytes-per-pixel basis for the
    /// inspect precheck (1 = grayscale L8, anything else = RGB8).
    num_components: usize,
    /// A valid Adobe APP14 segment seen AFTER the recorded SOF and
    /// before the first SOS: zune's SOF arm resets a 1-component frame
    /// to Luma, but a post-SOF APP14 then overwrites the input
    /// colorspace (CMYK/YCbCr/YCCK by transform), which the image
    /// crate maps to Rgb8 — so such a frame decodes at 3 B/px, not the
    /// 1 B/px a bare 1-component SOF implies. The >64 MiB inspect
    /// shortcut's retained model must charge 3 B/px for it.
    app14_after_sof: bool,
    coeff_bytes: u64,
    /// zune per-component scratch buffers (see `jpeg_scratch_bytes` on
    /// `WebpPrescan`): 0 when no valid SOF was recorded.
    scratch_bytes: u64,
    header_metadata_bytes: u64,
}

/// Charge model for an APP segment kind zune OVERWRITES in its info
/// struct (`exif_data`, `xmp_data`, `multi_picture_information`,
/// `iptc_data` are `Option<Vec<u8>>` assignments, not pushes): the
/// retained charge is the latest segment's copy, but the peak includes
/// the transient moment where the old Vec and the new Vec coexist during
/// assignment (`old + new`). Charging every segment cumulatively (the
/// old model) overstates retention for repeated singleton segments —
/// repeated APP1 Exif/XMP, APP2 MPF or APP13 IPTC segments inflated the
/// charge without bound and falsely rejected near-cap JPEGs. Mirrors
/// we-formats' `OverwrittenCharge`; push-accumulated kinds (ICC chunks,
/// gain-map infos) keep the cumulative charge; Extended-XMP resets to
/// its reassembled copy on each completed assembly (see `jpeg_prescan`).
#[derive(Debug, Default)]
struct OverwrittenCharge {
    latest: u64,
    peak: u64,
}

impl OverwrittenCharge {
    fn observe(&mut self, new: u64) {
        self.peak = self.peak.max(self.latest.saturating_add(new));
        self.latest = new;
    }
    fn charge(&self) -> u64 {
        self.peak.max(self.latest)
    }
}

/// Retained coefficient bytes for a progressive (SOF2) frame: per
/// component, MCU-padded DCT blocks of 128 B (64 `i16` coefficients) —
/// `ceil(w/(8*h_max)) * hs` by `ceil(h/(8*v_max)) * vs` blocks, with
/// `(h_sampling, v_sampling)` per component relative to the maxima.
/// zune-jpeg retains these blocks for the whole `decode_into` on
/// progressive scans (~3 B/px at 4:2:0, ~6 B/px at 4:4:4).
/// A zero sampling nibble is malformed: fail closed at the cap.
fn progressive_coeff_bytes(w: u32, h: u32, sampling: &[(u32, u32)]) -> u64 {
    if sampling.is_empty() {
        return 0;
    }
    let h_max = sampling.iter().map(|c| c.0).max().unwrap_or(0);
    let v_max = sampling.iter().map(|c| c.1).max().unwrap_or(0);
    if h_max == 0 || v_max == 0 {
        return MAX_DECODE_BYTES;
    }
    let mut total = 0u64;
    for &(hs, vs) in sampling {
        if hs == 0 || vs == 0 {
            return MAX_DECODE_BYTES;
        }
        // zune-jpeg allocates coefficient blocks per MCU, not per
        // component-8x8 grid: MCUs are `ceil(w / (8*h_max))` by
        // `ceil(h / (8*v_max))`, each holding `hs*vs` blocks of this
        // component. MCU padding adds up to hs-1/vs-1 extra blocks per
        // row/column over the naive per-component ceil (e.g. a 4:2:0
        // luma plane at w=24: 3 blocks naive vs 4 MCU-padded).
        let mcus_x = u64::from(w).div_ceil(8 * u64::from(h_max));
        let mcus_y = u64::from(h).div_ceil(8 * u64::from(v_max));
        let blocks = mcus_x
            .saturating_mul(u64::from(hs))
            .saturating_mul(mcus_y.saturating_mul(u64::from(vs)));
        total = total.saturating_add(blocks.saturating_mul(128));
        if total >= MAX_DECODE_BYTES {
            return MAX_DECODE_BYTES;
        }
    }
    total
}

/// Per-component zune-jpeg scratch retained through decode, mirroring
/// `Components::setup_upsample_scanline` + the per-scan `raw_coeff`
/// allocation + the shared upsampler scratch space (all `i16`):
/// - `raw_coeff`: `width_stride * vs * 8` samples — one MCU row of
///   decoded coefficients per component (allocated for every frame);
/// - `row` / `row_up`: `width_stride * vs` samples each (previous-row
///   carry for vertical upsampling boundaries);
/// - `first_row_upsample_dest`: `vs * width_stride * ratio` samples;
/// - `upsample_dest`: `width_stride * ratio * fix * 8` samples, where
///   `fix` is zune's ×2 correction for non-luma components subsampled
///   against a 2×-sampled luma;
/// the last four exist only when the frame is subsampled (`set_upsampling`
/// returns early for 1×1-everywhere frames). `width_stride` is zune's:
/// `hs * ceil(w / (8*h_max_prefix)) * 8`, where `h_max_prefix` is the
/// RUNNING maximum of `hs` up to and including this component — zune's
/// `setup_component_params` folds each component into `h_max`/`mcu_x` in
/// order and freezes that component's `width_stride` at that point, so a
/// later component raising `h_max` does not shrink earlier strides (the
/// final-`h_max` stride undercharged by ~4 MiB on such frames). `ratio`
/// stays the FINAL-maxima factor `(h_max/hs) * (v_max/vs)` (`set_upsampling`
/// runs after the fold completes). The shared scratch space is
/// `max(width_stride) * 8` samples for interleaved frames. A zero
/// sampling nibble is malformed: fail closed at the cap.
fn jpeg_scratch_bytes(w: u32, sampling: &[(u32, u32)]) -> u64 {
    if sampling.is_empty() {
        return 0;
    }
    let h_max = sampling.iter().map(|c| c.0).max().unwrap_or(0);
    let v_max = sampling.iter().map(|c| c.1).max().unwrap_or(0);
    if h_max == 0 || v_max == 0 {
        return MAX_DECODE_BYTES;
    }
    let interleaved = h_max != 1 || v_max != 1;
    // zune's annoying-bug correction trigger: luma (first component)
    // sampled 2× in either direction.
    let luma_gt_1 = sampling[0].0 == 2 || sampling[0].1 == 2;
    let mut total = 0u64;
    let mut max_stride = 0u64;
    let mut prefix_h_max = 0u64;
    for (idx, &(hs, vs)) in sampling.iter().enumerate() {
        if hs == 0 || vs == 0 {
            return MAX_DECODE_BYTES;
        }
        // Prefix max (zune `setup_component_params` fold): this component's
        // `mcu_x`/`width_stride` freeze at the maxima seen SO FAR.
        prefix_h_max = prefix_h_max.max(u64::from(hs));
        let mcus_x = u64::from(w).div_ceil(8 * prefix_h_max);
        let width_stride = u64::from(hs).saturating_mul(mcus_x).saturating_mul(8);
        max_stride = max_stride.max(width_stride);
        let (hs, vs) = (u64::from(hs), u64::from(vs));
        // raw_coeff: one MCU row of i16 coefficients.
        total = total.saturating_add(width_stride.saturating_mul(vs).saturating_mul(8 * 2));
        if interleaved {
            let h_ratio = u64::from(h_max) / hs;
            let v_ratio = u64::from(v_max) / vs;
            let ratio = h_ratio.saturating_mul(v_ratio);
            let fix = if idx > 0 && luma_gt_1 && (hs != 1 || vs != 1) {
                2
            } else {
                1
            };
            // row + row_up (previous-row carry).
            total = total.saturating_add(width_stride.saturating_mul(vs).saturating_mul(2 * 2));
            // first_row_upsample_dest.
            total = total.saturating_add(
                width_stride
                    .saturating_mul(vs)
                    .saturating_mul(ratio)
                    .saturating_mul(2),
            );
            // upsample_dest. The H-ratio worker path additionally
            // `resize(raw_coeff.len() * 2)`s this Vec per MCU row
            // (zune `worker.rs` SampleRatios::H arm): the resize target
            // `width_stride * vs * 16` samples exceeds the setup
            // allocation `width_stride * ratio * fix * 8` whenever
            // `vs > fix` (e.g. a first component at (1,2) against
            // h_max/v_max (2,2): fix 1, target 2x the allocation), so
            // the Vec grows — charge the growth peak (old allocation
            // plus the amortized-doubling new capacity
            // `max(target, 2 * allocation)`) instead of the setup
            // allocation alone.
            let dest_elems = width_stride
                .saturating_mul(ratio)
                .saturating_mul(fix)
                .saturating_mul(8);
            let dest_elems = if h_ratio == 2 && v_ratio == 1 {
                let target = width_stride.saturating_mul(vs).saturating_mul(16);
                if target > dest_elems {
                    dest_elems.saturating_add(target.max(dest_elems.saturating_mul(2)))
                } else {
                    dest_elems
                }
            } else {
                dest_elems
            };
            total = total.saturating_add(dest_elems.saturating_mul(2));
        }
        if total >= MAX_DECODE_BYTES {
            return MAX_DECODE_BYTES;
        }
    }
    if interleaved {
        // Shared upsampler scratch space (one buffer, widest stride).
        total = total.saturating_add(max_stride.saturating_mul(8 * 2));
    }
    total.min(MAX_DECODE_BYTES)
}

/// Entropy-coded scan-data skip after an SOS payload: advances to the
/// next marker byte, mirroring zune-jpeg's `advance_to_next_sos` between
/// scans — FF00-stuffed bytes are data, FF fill bytes are skipped, RSTn
/// markers are skipped, and any other FF-prefixed byte is returned as
/// the next marker (EOI included, handled by the caller). `None` on EOF
/// or when the entropy `budget` (total scan-data bytes across all scans)
/// is exhausted. Chunked reads keep this off the per-byte syscall path.
fn jpeg_entropy_next_marker<R: BufRead + Seek>(reader: &mut R, budget: &mut u64) -> Option<u8> {
    let mut chunk = [0u8; 8192];
    let mut idx = 0usize;
    let mut end = 0usize;
    let mut chunk_start = 0u64;
    let mut in_ff = false;
    loop {
        if idx >= end {
            chunk_start = reader.stream_position().unwrap_or(0);
            end = match reader.read(&mut chunk) {
                Ok(0) => return None,
                Ok(n) => n,
                Err(_) => return None,
            };
            idx = 0;
        }
        let b = chunk[idx];
        idx += 1;
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        if !in_ff {
            if b == 0xFF {
                in_ff = true;
            }
            continue;
        }
        if b == 0xFF {
            continue; // fill byte
        }
        in_ff = false;
        match b {
            0x00 | 0xD0..=0xD7 => continue, // stuffed byte / RSTn: scan data
            marker => {
                // The chunked read may have buffered past the marker:
                // rewind to just past the marker byte so the caller's
                // seek-based segment walk resumes at the right offset.
                let _ = reader.seek(SeekFrom::Start(chunk_start + idx as u64));
                return Some(marker);
            }
        }
    }
}

/// EXIF Orientation (tag 0x0112) from one APP1 `Exif\0\0` segment
/// payload, read boundedly by seek within the segment (a JPEG segment
/// is at most ~64 KiB, so every read here is header-sized): TIFF byte
/// order + magic 42 + IFD0 offset, then a scan of the IFD0 entries that
/// lie fully inside the segment. `None` on any malformation (the caller
/// keeps searching later APP1 segments / defaults to 1).
fn jpeg_exif_orientation<R: BufRead + Seek>(
    reader: &mut R,
    payload_start: u64,
    payload_len: u64,
) -> Option<u8> {
    let segment_end = payload_start.saturating_add(payload_len);
    let tiff_start = payload_start.saturating_add(6); // past `Exif\0\0`
    if tiff_start.saturating_add(8) > segment_end {
        return None;
    }
    reader.seek(SeekFrom::Start(tiff_start)).ok()?;
    let mut header = [0u8; 8];
    reader.read_exact(&mut header).ok()?;
    let little_endian = match &header[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |b: &[u8]| -> u16 {
        if little_endian {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        }
    };
    let u32_at = |b: &[u8]| -> u32 {
        if little_endian {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        }
    };
    if u16_at(&header[2..4]) != 42 {
        return None;
    }
    let ifd_pos = tiff_start.checked_add(u32_at(&header[4..8]) as u64)?;
    if ifd_pos.saturating_add(2) > segment_end {
        return None;
    }
    reader.seek(SeekFrom::Start(ifd_pos)).ok()?;
    let mut count_bytes = [0u8; 2];
    reader.read_exact(&mut count_bytes).ok()?;
    let count = u64::from(u16_at(&count_bytes));
    let entries_start = ifd_pos.saturating_add(2);
    let entries_available = segment_end.saturating_sub(entries_start) / 12;
    for i in 0..count.min(entries_available) {
        reader
            .seek(SeekFrom::Start(entries_start.saturating_add(i * 12)))
            .ok()?;
        let mut entry = [0u8; 12];
        reader.read_exact(&mut entry).ok()?;
        if u16_at(&entry[0..2]) != 0x0112 {
            continue;
        }
        // Only SHORT (format 3) count-1 entries are an orientation
        // (mirroring `Orientation::from_exif_chunk_inner` in the image
        // crate, which zune's retained EXIF chunk feeds): the value
        // sits in the first two value bytes. Any other format/count
        // is not an orientation entry — keep scanning later entries.
        if u16_at(&entry[2..4]) == 3 && u32_at(&entry[4..8]) == 1 {
            let value = u32::from(u16_at(&entry[8..10]));
            return if (1..=8).contains(&value) {
                Some(value as u8)
            } else {
                None
            };
        }
    }
    None
}

/// Bounded JPEG header prescan: walks marker segments until EOI,
/// across scans (entropy data between SOS payloads is skipped to the
/// next marker so inter-scan APP segments are counted too),
/// collecting (a) the first SOF0/SOF1/SOF2's dimensions (zune-jpeg treats
/// other SOF markers as unsupported and never records a frame from them),
/// (b) retained coefficient-block bounds from the SOF sampling factors —
/// always for progressive SOF2 frames, and for baseline/extended frames
/// whose FIRST scan (SOS) carries fewer components than the frame: zune
/// retains full-frame coefficient vectors on a partial first scan — and
/// (c) the APP1/APP2/APP13 payload bytes zune-jpeg copies during header
/// decode (Exif/XMP/Extended-XMP in APP1 — Extended-XMP segments are
/// reassembled in the header loop and the pending Vec resets to the
/// single reassembled copy on completion — ICC/gain-map/MPF in APP2,
/// and IPTC after the `Photoshop 3.0` prefix in APP13). Exif/XMP/MPF/IPTC
/// are overwritten singletons in zune, charged per kind as latest copy +
/// old/new transient peak (`OverwrittenCharge`), never cumulatively;
/// ICC/gain-map push-accumulate and stay cumulative.
/// The marker search mirrors zune-jpeg's header loop byte-for-byte:
/// non-FF junk bytes between segments are skipped (non-strict mode), a
/// run of FF fill bytes after an FF is skipped, an FF00-stuffed byte
/// drops the following byte as junk, and TEM/RST/SOI and every other
/// unhandled marker are length-skipped exactly like zune's UNKNOWN arm
/// (RST markers carry a length there, they are NOT standalone). The scan
/// budget bounds junk/fill bytes; exhausting it (or the per-run
/// segment byte budget)
/// without SOS/EOI fails the metadata charge closed at the cap. Payloads
/// are seeked over except for the short checked prefixes. The reader
/// position is restored to `start` either way.
fn jpeg_prescan<R: BufRead + Seek>(reader: &mut R, start: u64) -> JpegPrescanInfo {
    /// One pending Extended-XMP segment as zune pushes it
    /// (`ExtendedXmpSegment { guid, total_size, offset, data }`): enough
    /// to replay `reassemble_extended_xmp` exactly — guid/total equality
    /// against the offset-sorted first segment, offset contiguity, and
    /// the rolling data length against `total_size`.
    struct ExtXmpSeg {
        guid: Vec<u8>,
        total: u32,
        offset: u32,
        data_len: u64,
    }
    #[derive(Default)]
    struct Acc {
        info: JpegPrescanInfo,
        finished: bool, // reached EOI (or non-JPEG input)
        saw_sos: bool,
        sof_marker: Option<u8>,
        sof_num_components: usize,
        sof_sampling: Vec<(u32, u32)>,
        // Per-component IDs from the recorded SOF (in SOF order):
        // SOS scans must name only these IDs, each at most once.
        sof_component_ids: Vec<u8>,
        orientation: Option<u8>,
        // A malformed or duplicate SOF0/1/2 (zune rejects it): sticky —
        // no dims are recorded from it or any later SOF.
        sof_rejected: bool,
        // EOI before the first SOS, or a DAC (0xCC) / DNL (0xDC) marker:
        // zune's header decode errors on all three ("Premature End of
        // image" / "Parsing of the following header is not supported"),
        // so no dims from this walk may be trusted/answered.
        header_rejected: bool,
        // SOS scans seen by this walk (zune caps progressive decode
        // at 100 scans; exceeding it errors the decode).
        scan_count: usize,
        // A zune scan cap was exceeded, SOF-type-aware: more than 64
        // markers between scans in a BASELINE frame
        // (`MAX_INTER_SCAN_MARKERS` in `advance_to_next_sos`, which
        // only the baseline path calls), or more than 100 scans in a
        // PROGRESSIVE frame (zune's progressive `max_scans`). zune's
        // decode errors on both, so prescan dims must not be
        // trusted/answered (the over-limit inspect shortcut in
        // particular).
        caps_exceeded: bool,
        // Retained-entry counts for zune's per-segment Vec pushes
        // (ICC chunks, gain-map infos, Extended-XMP segments): their
        // outer Vecs grow by doubling, charged capacity-bound at the
        // end of the prescan.
        icc_entries: u64,
        gainmap_entries: u64,
        ext_xmp_entries: u64,
        // Overwritten-singleton APP kinds (see `OverwrittenCharge`):
        // APP1 Exif/XMP, APP2 MPF, APP13 IPTC. Charged at finalize as
        // latest-retained + old/new transient peak, never cumulatively.
        exif_charge: OverwrittenCharge,
        xmp_charge: OverwrittenCharge,
        mpf_charge: OverwrittenCharge,
        iptc_charge: OverwrittenCharge,
        // Extended-XMP assembly state (zune `reassemble_extended_xmp`,
        // attempted after every header-phase marker): `assembled` is
        // the retained reassembled Vec (+ its guid clone) in
        // after-prefix units; `pending` holds the not-yet-assembled
        // segments. A completed assembly CLEARS the pending segments
        // (their data Vecs are dropped), so the charge resets to the
        // single reassembled copy instead of accumulating 2x per
        // segment forever; `ext_xmp_peak` keeps the transient moment
        // (old assembled + pending segments + the new reassembled Vec
        // coexisting). Charged at finalize as
        // `max(peak, assembled + pending)`.
        ext_xmp_assembled: u64,
        ext_xmp_pending: Vec<ExtXmpSeg>,
        ext_xmp_pending_bytes: u64,
        ext_xmp_peak: u64,
    }
    const XMP_PREFIX: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
    const EXT_XMP_PREFIX: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
    const HDR_META_PREFIX: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0";
    const IPTC_PREFIX: &[u8] = b"Photoshop 3.0\0";
    let acc = (|| -> Option<Acc> {
        let mut acc = Acc::default();
        reader.seek(SeekFrom::Start(start)).ok()?;
        let mut soi = [0u8; 2];
        if reader.read_exact(&mut soi).is_err() || &soi != b"\xFF\xD8" {
            acc.finished = true;
            return Some(acc);
        }
        // Junk/fill byte budget for the resync scan (segment payloads are
        // seeked over and do not count). Exhaustion fails closed below.
        let mut scan_budget: usize = 1 << 20;
        // Inter-scan walk: zune keeps parsing markers between scans
        // (progressive spectral scans — and baseline restarts via
        // `advance_to_next_sos`), push-accumulating APP copies (ICC,
        // gain-map, Extended-XMP, …) into never-cleared info Vecs, so
        // an APP segment AFTER the first SOS is retained exactly like a
        // header one. The per-run budget is measured in BYTES (each
        // segment's marker+length+payload), mirroring zune's header
        // loop, which is unlimited in segment COUNT within the input
        // bytes: an ICC profile split into more than 256 APP2
        // segments is retained by zune exactly like a shorter one,
        // so a segment-count cap here would fail the metadata
        // charge closed far below zune's own retention. The byte
        // budget resets after each SOS payload (per-scan header
        // parse); entropy data between scans is skipped by
        // `jpeg_entropy_next_marker` under its own byte budget. A
        // GLOBAL segment cap bounds the total walk across SOS cycles
        // on top of the per-run byte budget — without it, alternating
        // tiny SOS/APP cycles (each costing only the entropy bytes
        // budgeted, and resetting the run budget) could iterate
        // millions of times. Past the global cap the walk stops
        // unfinished and the metadata charge fails closed at the cap
        // below, like the PNG/WebP/GIF prescan budgets.
        let mut entropy_budget: u64 = MAX_DECODE_BYTES;
        let mut pending_marker: Option<u8> = None;
        let mut run_bytes: u64 = 0;
        let mut segments_in_run = 0usize;
        let mut total_segments = 0usize;
        // Baseline `advance_to_next_sos` subsequent-marker state: set
        // by the first setup marker (DHT/DQT/DRI/COM/APP) of an
        // inter-scan run, cleared at each SOS. While set, zune's
        // advance loop length-skips `other` markers (DAC/DNL/dup-SOF/
        // unknown) instead of parsing them — see the DAC arm and the
        // `seg_len < 2` resync below. Progressive frames never enter
        // the advance loop (their markers all parse), so SOF2 never
        // sets it.
        let mut in_advance_next_sos = false;
        while run_bytes <= MAX_DECODE_BYTES {
            segments_in_run += 1;
            total_segments += 1;
            if total_segments > (1 << 20) {
                return Some(acc);
            }
            // Marker: byte-scan resync mirroring zune-jpeg's header loop
            // (or the marker the entropy skip already located).
            let marker: u8 = if let Some(m) = pending_marker.take() {
                m
            } else {
                'scan: loop {
                    let mut found_ff = false;
                    while scan_budget > 0 {
                        scan_budget -= 1;
                        let mut b = [0u8; 1];
                        match reader.read_exact(&mut b) {
                            Ok(()) => {}
                            Err(_) => return Some(acc),
                        }
                        if b[0] == 0xFF {
                            found_ff = true;
                            break;
                        }
                    }
                    if !found_ff {
                        return Some(acc);
                    }
                    let mut prev = 0xFFu8;
                    loop {
                        if scan_budget == 0 {
                            return Some(acc);
                        }
                        scan_budget -= 1;
                        let mut b = [0u8; 1];
                        if reader.read_exact(&mut b).is_err() {
                            return Some(acc);
                        }
                        if b[0] == 0xFF || b[0] == 0x00 {
                            prev = b[0];
                            continue;
                        }
                        if prev == 0xFF {
                            break 'scan b[0];
                        }
                        // FF00-stuffed: zune drops this byte as junk (its
                        // fill loop ends with prev == 0x00, so the marker
                        // test fails) and resumes scanning after it.
                        break;
                    }
                }
            };
            // Inter-scan marker cap (zune `advance_to_next_sos`):
            // more than 64 non-terminating markers between scans
            // errors the BASELINE decode. The cap is SOF-type-aware:
            // the progressive loop parses inter-scan markers one at a
            // time with no such limit (`advance_to_next_sos` is only
            // called from the baseline path), so a progressive frame
            // (SOF2) is exempt. The header run (before the first
            // SOS) is uncapped here — only the byte budget bounds it.
            if acc.saw_sos
                && acc.sof_marker != Some(0xC2)
                && !matches!(marker, 0xDA | 0xD9)
                && segments_in_run > 64
            {
                acc.caps_exceeded = true;
            }
            // Subsequent-marker snapshot for this iteration, then the
            // state update: a setup marker entering `advance_to_next_sos`
            // (baseline only, after a SOS) arms the length-skip path for
            // the markers that follow it in this run.
            let advance_subsequent = in_advance_next_sos;
            if acc.saw_sos
                && acc.sof_marker != Some(0xC2)
                && matches!(marker, 0xC4 | 0xDB | 0xDD | 0xFE | 0xE0..=0xEF)
            {
                in_advance_next_sos = true;
            }
            match marker {
                0xD9 => {
                    // EOI before any SOS: zune's header decode fails
                    // ("Premature End of image") — the recorded SOF dims
                    // must not be answered from the prescan.
                    if !acc.saw_sos {
                        acc.header_rejected = true;
                    }
                    acc.finished = true;
                    break;
                }
                0xCC | 0xDC => {
                    // DAC/DNL: zune's header decode (and its baseline
                    // first-inter-scan-marker / progressive marker
                    // parsing) errors on these instead of length-
                    // skipping them like unknown markers — EXCEPT as a
                    // subsequent marker inside baseline
                    // `advance_to_next_sos`, whose `other` arm
                    // length-skips them. Skip-by-length there (the
                    // generic skip below); reject everywhere else.
                    if !advance_subsequent {
                        acc.header_rejected = true;
                    }
                }
                0xDA => {
                    // SOS before any SOF: zune's header decode errors
                    // (no frame recorded yet), so no dims from this walk
                    // may be trusted — mirror the EOI-before-SOS arm.
                    if !acc.saw_sos && acc.sof_marker.is_none() {
                        acc.header_rejected = true;
                    }
                    // First-scan component count (SOS payload byte 0):
                    // a baseline/extended frame whose first scan carries
                    // fewer components than the frame retains full-frame
                    // coefficient blocks in zune, exactly like progressive.
                    // (Only the FIRST scan decides this; later scans fall
                    // through to the generic length-skip below.)
                    if !acc.saw_sos && acc.sof_marker.is_some_and(|m| m != 0xC2) {
                        // Peek the length + Ns, then seek back: the
                        // generic length-skip below re-reads them (the
                        // old code broke out of the walk here, so the
                        // consumption never mattered).
                        let sos_len_pos = reader.stream_position().ok();
                        let mut len_bytes = [0u8; 2];
                        if reader.read_exact(&mut len_bytes).is_ok()
                            && u16::from_be_bytes(len_bytes) >= 3
                        {
                            let mut ns = [0u8; 1];
                            if reader.read_exact(&mut ns).is_ok()
                                && (ns[0] as usize) < acc.sof_num_components
                            {
                                if let Some((width, height)) = acc.info.dims {
                                    acc.info.coeff_bytes =
                                        progressive_coeff_bytes(width, height, &acc.sof_sampling);
                                }
                            }
                        }
                        if let Some(pos) = sos_len_pos {
                            let _ = reader.seek(SeekFrom::Start(pos));
                        }
                    }
                    acc.saw_sos = true;
                    acc.scan_count += 1;
                    // The 100-scan cap is zune's PROGRESSIVE
                    // `max_scans` check only: the baseline loop has
                    // no scan-count limit (a second SOS with all
                    // components already scanned returns Ok), so
                    // only a progressive frame (SOF2) is capped here.
                    if acc.sof_marker == Some(0xC2) && acc.scan_count > 100 {
                        acc.caps_exceeded = true;
                    }
                }
                _ => {}
            }
            // Every other marker — including TEM (0x01), RSTn (0xD0-0xD7)
            // and repeated SOI — is length-skipped, mirroring zune's
            // UNKNOWN arm in `parse_marker_inner`.
            let mut len_bytes = [0u8; 2];
            if reader.read_exact(&mut len_bytes).is_err() {
                return Some(acc);
            }
            let seg_len = u64::from(u16::from_be_bytes(len_bytes));
            if seg_len < 2 {
                // Baseline `advance_to_next_sos` `other` arm: an
                // unknown marker with `length < 2` skips NOTHING and
                // the scan resyncs from the current position (just
                // past the length bytes) — mirror that here instead
                // of aborting the walk, but only for `other` markers:
                // the explicitly parsed setup/APP/SOS markers error
                // in zune on a short length. Everywhere else this
                // remains the fail-closed walk abort below.
                if advance_subsequent
                    && !matches!(
                        marker,
                        0xDA | 0xD9 | 0xC4 | 0xDB | 0xDD | 0xFE | 0xE0..=0xEF
                    )
                {
                    continue;
                }
                return Some(acc);
            }
            let payload_len = seg_len - 2;
            // Per-run byte budget: this segment's marker (2 B) +
            // length+payload (`seg_len` bytes) from the file.
            run_bytes = run_bytes.saturating_add(seg_len + 2);
            let payload_start = match reader.stream_position() {
                Ok(p) => p,
                Err(_) => return Some(acc),
            };
            // Short prefix peek for the APP segments zune copies.
            let peek_len = match marker {
                // APP1 peeks the Extended-XMP prefix PLUS its 40-byte
                // segment header (guid+total+offset): the assembly
                // replay at the charge site needs all three fields,
                // and the Exif/XMP prefix checks above only read the
                // head of the same buffer.
                0xE1 => payload_len.min(EXT_XMP_PREFIX.len() as u64 + 40) as usize,
                0xE2 => payload_len.min(HDR_META_PREFIX.len() as u64) as usize,
                0xED => payload_len.min(IPTC_PREFIX.len() as u64) as usize,
                // APP14: peek exactly what zune reads — 5 bytes for
                // its stream `peek_at(0, 5)` Adobe check, plus (only
                // when `seg_len >= 14`, where payload offset 11 is
                // inside the declared segment) the transform byte at
                // payload offset 11, 12 bytes total. A short declared
                // segment whose following input bytes spell "Adobe"
                // across the segment boundary is still an Adobe APP14
                // to zune (its whole-stream peek ignores the declared
                // length), and its `seg_len < 14` rejection applies —
                // capping the peek at the declared payload missed
                // those. The old fixed 13-byte peek read one byte past
                // a minimum-size APP14 payload and aborted the whole
                // walk on a short read zune's 5-byte peek survives;
                // the fill below now tolerates short reads (a peek
                // under 5 bytes is zune's peek error: header rejected).
                0xEE => {
                    if seg_len >= 14 {
                        12
                    } else {
                        5
                    }
                }
                _ => 0,
            };
            let mut peek = vec![0u8; peek_len];
            if marker == 0xEE {
                // Short-read-tolerant APP14 peek (see above): fill
                // what the input actually has; fewer than 5 bytes is
                // zune's `peek_at(0, 5)` error (header rejected), not
                // a walk abort. A transform byte missing from a
                // truncated segment reads as zune's `read_u8()` = 0.
                let mut filled = 0usize;
                while filled < peek_len {
                    match reader.read(&mut peek[filled..]) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(_) => break,
                    }
                }
                peek.truncate(filled);
                if filled < 5 {
                    acc.header_rejected = true;
                }
            } else if peek_len > 0 && reader.read_exact(&mut peek).is_err() {
                return Some(acc);
            }
            if marker == 0xDA {
                // SOS segment validity: Ls == 6 + 2*Ns with Ns in 1..=4
                // (Ns byte + 2 bytes per scanned component + 3 scan
                // parameter bytes, plus the 2 length bytes). A malformed
                // SOS makes zune's scan setup fail, so no dims from this
                // walk may be answered from the prescan.
                let sos_valid = payload_len >= 1 && {
                    let mut ns = [0u8; 1];
                    reader.seek(SeekFrom::Start(payload_start)).is_ok()
                        && reader.read_exact(&mut ns).is_ok()
                        && (1..=4).contains(&ns[0])
                        && seg_len == 6 + 2 * u64::from(ns[0])
                        && {
                            // Every scanned component ID must name a
                            // SOF component, with no duplicates: zune's
                            // scan setup indexes its frame components
                            // by these IDs, so an unknown or repeated
                            // ID makes the scan (and the dims answered
                            // from this walk) untrustworthy. Each SOS
                            // component entry is id(1) + td/ta(1); the
                            // reader position is restored below either
                            // way.
                            let mut seen_ids: Vec<u8> = Vec::new();
                            let mut ids_ok = true;
                            for _ in 0..ns[0] {
                                let mut entry = [0u8; 2];
                                if reader.read_exact(&mut entry).is_err()
                                    || !acc.sof_component_ids.contains(&entry[0])
                                    || seen_ids.contains(&entry[0])
                                {
                                    ids_ok = false;
                                    break;
                                }
                                seen_ids.push(entry[0]);
                            }
                            ids_ok
                        }
                        && {
                            // Scan parameters Ss/Se/AhAl (the 3 bytes
                            // after the component entries): zune's SOS
                            // setup rejects Ss/Se > 63 (coefficient
                            // indices) and Ah/Al > 13 (successive
                            // approximation bit positions, one nibble
                            // each) — an oversized-shortcut prescan must
                            // not answer dims for a scan zune refuses.
                            let mut sp = [0u8; 3];
                            reader.read_exact(&mut sp).is_ok()
                                && sp[0] <= 63
                                && sp[1] <= 63
                                && sp[2] >> 4 <= 13
                                && sp[2] & 0x0F <= 13
                        }
                };
                if !sos_valid {
                    acc.header_rejected = true;
                }
                let _ = reader.seek(SeekFrom::Start(payload_start));
            }
            // Segment-shape validations zune enforces while parsing
            // these headers (an oversized-shortcut prescan must not
            // answer dims for a stream zune's header decode refuses):
            // DRI length must be exactly 4; DHT table class <= 1,
            // index <= 3, symbol sum <= 256 (and within the remaining
            // segment, canonical codes not oversubscribed); DQT
            // precision must be 0 or 1 (table position <= 3) with the
            // table fitting the remaining segment; APP14 Adobe
            // transform must be <= 2 at the byte zune reads (payload
            // offset 11 — zune skips 6+5 from the payload and reads
            // there, never the spec transform byte at offset 12, so a
            // >2 offset-12 byte is zune-valid and must not reject).
            if marker == 0xDD && seg_len != 4 {
                acc.header_rejected = true;
            }
            if marker == 0xEE
                && peek.starts_with(b"Adobe")
                && (seg_len < 14 || peek.get(11).is_some_and(|&t| t > 2))
            {
                acc.header_rejected = true;
            }
            if marker == 0xEE
                && peek.starts_with(b"Adobe")
                && seg_len >= 14
                && !acc.saw_sos
                && acc.sof_marker.is_some()
            {
                // Post-SOF, pre-SOS Adobe APP14 (see `app14_after_sof`):
                // zune's header loop stops at SOS, so only an APP14
                // before the first SOS can overwrite the colorspace the
                // SOF recorded, and only one after that SOF overwrites
                // the 1-component Luma reset.
                acc.info.app14_after_sof = true;
            }
            if matches!(marker, 0xC4 | 0xDB) {
                // Segment payloads are u16-length bounded (<= 65533 B),
                // so reading the payload to validate its tables is a
                // bounded transient; the generic seek-skip below still
                // positions the walk past the segment either way.
                let mut payload = vec![0u8; payload_len as usize];
                let read_ok = reader.seek(SeekFrom::Start(payload_start)).is_ok()
                    && reader.read_exact(&mut payload).is_ok();
                let valid = read_ok && {
                    if marker == 0xC4 {
                        // DHT, mirroring zune's length accounting.
                        let mut valid = true;
                        let mut dht_length = payload_len as i32;
                        let mut off = 0usize;
                        while dht_length > 16 {
                            if off + 17 > payload.len() {
                                valid = false;
                                break;
                            }
                            let ht_info = payload[off];
                            let class = ht_info >> 4;
                            let index = ht_info & 0x0F;
                            if index >= 4 || class > 1 {
                                valid = false;
                                break;
                            }
                            let counts = &payload[off + 1..off + 17];
                            let symbols_sum: i32 = counts.iter().map(|&b| i32::from(b)).sum();
                            if symbols_sum > 256 {
                                valid = false;
                                break;
                            }
                            dht_length -= 17;
                            if symbols_sum > dht_length {
                                valid = false;
                                break;
                            }
                            // Canonical HuffmanTable codes must not be
                            // oversubscribed for their length.
                            let mut code: i32 = 0;
                            let mut over = false;
                            for (i, &c) in counts.iter().enumerate() {
                                code += i32::from(c);
                                if code >= (1i32 << (i + 1)) {
                                    over = true;
                                    break;
                                }
                                code <<= 1;
                            }
                            if over {
                                valid = false;
                                break;
                            }
                            // DC tables require every symbol <= 15
                            // (zune's HuffmanTable validation: DC
                            // symbols are magnitude categories;
                            // AC tables accept all byte values).
                            if class == 0
                                && !payload
                                    .get(off + 17..off + 17 + symbols_sum as usize)
                                    .is_some_and(|syms| syms.iter().all(|&s| s <= 15))
                            {
                                valid = false;
                                break;
                            }
                            dht_length -= symbols_sum;
                            off += 17 + symbols_sum as usize;
                        }
                        valid && dht_length <= 0
                    } else {
                        // DQT: each table is precision-tagged (0 = 8-bit,
                        // 1 = 16-bit) and must fit the remaining segment.
                        let mut valid = true;
                        let mut remaining = payload_len as i32;
                        let mut off = 0usize;
                        while remaining > 0 {
                            if off >= payload.len() {
                                valid = false;
                                break;
                            }
                            let info = payload[off];
                            let precision = i32::from(info >> 4);
                            let position = i32::from(info & 0x0F);
                            let table_bytes = 64 * (precision + 1);
                            if table_bytes + 1 > remaining {
                                valid = false;
                                break;
                            }
                            if precision > 1 || position >= 4 {
                                valid = false;
                                break;
                            }
                            remaining -= table_bytes + 1;
                            off += 1 + table_bytes as usize;
                        }
                        valid
                    }
                };
                if !valid {
                    acc.header_rejected = true;
                }
                let _ = reader.seek(SeekFrom::Start(payload_start));
            }
            match marker {
                0xE1 => {
                    // Orientation comes from the LAST pre-SOS Exif APP1
                    // (zune overwrites `exif_data` per header APP1, and
                    // the image crate derives orientation from that
                    // final chunk): a later Exif segment replaces an
                    // earlier orientation even when it yields none.
                    // Inter-scan APP1 segments never contribute.
                    if !acc.saw_sos && payload_len > 6 && peek.starts_with(b"Exif\0\0") {
                        acc.orientation = jpeg_exif_orientation(reader, payload_start, payload_len);
                    }
                    // Exif / standard XMP are overwritten singletons in
                    // zune (`exif_data`/`xmp_data` are `Option<Vec>`
                    // assignments): observe into the per-kind overwritten
                    // charges (latest retained + old/new transient peak,
                    // charged at finalize), never cumulatively — repeated
                    // singleton segments retain only the latest copy.
                    // Extended-XMP below pushes pending segments that
                    // reset on each completed header-phase assembly.
                    // Prefix-only segments charge nothing and must NOT
                    // observe(0): zune assigns nothing for a segment
                    // carrying exactly its prefix, and observe(0) would
                    // reset `latest` to 0, undercharging the next
                    // segment's old+new transient peak.
                    if peek.starts_with(b"Exif\0\0") {
                        if payload_len > 6 {
                            acc.exif_charge.observe(payload_len.saturating_sub(6));
                        }
                    } else if peek.starts_with(XMP_PREFIX) {
                        if payload_len > XMP_PREFIX.len() as u64 {
                            acc.xmp_charge
                                .observe(payload_len.saturating_sub(XMP_PREFIX.len() as u64));
                        }
                    }
                    // zune's ExtXMP arm requires payload STRICTLY longer
                    // than the prefix (`length > EXTENDED_XMP...len()`):
                    // a segment carrying exactly the 35-byte prefix and
                    // nothing else falls through to its unknown-APP1
                    // skip — no entry, no copy, no error. Rejecting it
                    // here (`header_rejected`) falsely refused dims for
                    // a stream zune accepts; only a payload LONGER than
                    // the prefix but truncated short of the 40-byte
                    // segment header is a header failure.
                    if payload_len > EXT_XMP_PREFIX.len() as u64 && peek.starts_with(EXT_XMP_PREFIX)
                    {
                        // Extended-XMP segments push into
                        // `extended_xmp_segments`, and zune's header loop
                        // attempts `reassemble_extended_xmp` after EVERY
                        // header-phase marker: a completed assembly keeps
                        // only the reassembled Vec (+ guid clone) and
                        // CLEARS the segment Vecs, so the charge resets
                        // instead of accumulating twice the after-prefix
                        // payload per segment forever (the old model
                        // falsely rejected near-cap JPEGs carrying repeat
                        // complete assemblies). Inter-scan segments are
                        // parsed by `parse_marker_inner` WITHOUT the
                        // reassembly attempt, so post-SOS segments simply
                        // accumulate pending. The peek carries the
                        // 40-byte segment header (guid 32 + total 4 +
                        // offset 4) for exactly this replay.
                        let after_prefix = payload_len.saturating_sub(EXT_XMP_PREFIX.len() as u64);
                        // zune pushes an ExtendedXmpSegment only with a
                        // full 40-byte segment header (guid+total+offset)
                        // after the prefix; a shorter Extended-XMP segment
                        // fails its header decode, so no dims from this
                        // walk may be trusted.
                        if after_prefix >= 40 {
                            acc.ext_xmp_entries = acc.ext_xmp_entries.saturating_add(1);
                            let hdr = &peek[EXT_XMP_PREFIX.len()..];
                            let seg = ExtXmpSeg {
                                guid: hdr[..32].to_vec(),
                                total: u32::from_be_bytes(hdr[32..36].try_into().unwrap()),
                                offset: u32::from_be_bytes(hdr[36..40].try_into().unwrap()),
                                data_len: after_prefix.saturating_sub(40),
                            };
                            acc.ext_xmp_pending.push(seg);
                            acc.ext_xmp_pending_bytes =
                                acc.ext_xmp_pending_bytes.saturating_add(after_prefix);
                            acc.ext_xmp_peak = acc.ext_xmp_peak.max(
                                acc.ext_xmp_assembled
                                    .saturating_add(acc.ext_xmp_pending_bytes),
                            );
                            if !acc.saw_sos {
                                // Replay one `reassemble_extended_xmp`
                                // attempt (equivalent to zune's
                                // after-every-marker attempt: the outcome
                                // only changes when the pending set does).
                                let mut pending = std::mem::take(&mut acc.ext_xmp_pending);
                                let pending_bytes = acc.ext_xmp_pending_bytes;
                                pending.sort_by_key(|s| s.offset);
                                let guid0 = pending[0].guid.clone();
                                let total0 = pending[0].total;
                                if pending.iter().any(|s| s.guid != guid0 || s.total != total0) {
                                    // Inconsistent segments: zune clears
                                    // the Vec, assembled result untouched.
                                    acc.ext_xmp_pending_bytes = 0;
                                } else {
                                    let mut rolling: u64 = 0;
                                    let mut complete = true;
                                    for s in &pending {
                                        if u64::from(s.offset) != rolling {
                                            complete = false;
                                            break;
                                        }
                                        rolling = rolling.saturating_add(s.data_len);
                                    }
                                    if complete && rolling == u64::from(total0) {
                                        // Assembly peak: old assembled +
                                        // pending segments + the new
                                        // reassembled Vec coexisting; then
                                        // the segments are dropped and only
                                        // the result (+ guid clone) is
                                        // retained (the charge RESET).
                                        acc.ext_xmp_peak = acc.ext_xmp_peak.max(
                                            acc.ext_xmp_assembled
                                                .saturating_add(pending_bytes)
                                                .saturating_add(rolling),
                                        );
                                        acc.ext_xmp_assembled = rolling.saturating_add(32);
                                        acc.ext_xmp_pending_bytes = 0;
                                    } else if rolling > u64::from(total0) {
                                        // Overflow: zune clears the Vec.
                                        acc.ext_xmp_pending_bytes = 0;
                                    } else {
                                        // Incomplete: segments stay pending.
                                        acc.ext_xmp_pending = pending;
                                    }
                                }
                            }
                        } else {
                            acc.header_rejected = true;
                            // Malformed short segment: zune errors before
                            // pushing; keep a conservative transient
                            // charge (the walk's dims are rejected anyway).
                            acc.ext_xmp_peak = acc.ext_xmp_peak.max(
                                acc.ext_xmp_assembled
                                    .saturating_add(acc.ext_xmp_pending_bytes)
                                    .saturating_add(after_prefix.saturating_mul(2)),
                            );
                        }
                    }
                }
                0xE2 => {
                    // ICC / gain-map segments push-accumulate entries
                    // (cumulative charge below); MPF is an overwritten
                    // singleton (`multi_picture_information` Option<Vec>
                    // assignment), observed into its overwritten charge.
                    if peek.starts_with(b"ICC_PROFILE\0") {
                        let extra = payload_len.saturating_sub(14);
                        if extra > 0 {
                            acc.icc_entries = acc.icc_entries.saturating_add(1);
                        }
                        acc.info.header_metadata_bytes =
                            acc.info.header_metadata_bytes.saturating_add(extra);
                    } else if peek.starts_with(HDR_META_PREFIX) {
                        let extra = payload_len.saturating_sub(HDR_META_PREFIX.len() as u64);
                        // zune pushes a GainMapInfo only for a 4-byte
                        // versions-only remainder or longer. For a
                        // remainder LONGER than the 4 version bytes it
                        // copies the FULL post-prefix remainder (version
                        // bytes included) into the entry's data, so
                        // charge the full remainder for `extra > 4`;
                        // the versions-only remainder (`extra == 4`)
                        // pushes an entry with empty data (charge 0),
                        // and a 1–3 byte remainder is not copied at all.
                        if extra >= 4 {
                            acc.gainmap_entries = acc.gainmap_entries.saturating_add(1);
                        }
                        if extra > 4 {
                            acc.info.header_metadata_bytes =
                                acc.info.header_metadata_bytes.saturating_add(extra);
                        }
                    } else if peek.starts_with(b"MPF\0") {
                        if payload_len > 4 {
                            acc.mpf_charge.observe(payload_len.saturating_sub(4));
                        }
                    }
                }
                0xED => {
                    // APP13 IPTC: zune copies the payload after the
                    // `Photoshop 3.0\0` prefix into `iptc_data`, retained
                    // in the decoder info for the whole decode — an
                    // overwritten singleton, so observe into the IPTC
                    // overwritten charge (latest + transient peak), never
                    // cumulatively across repeated segments.
                    if peek.starts_with(IPTC_PREFIX) && payload_len > IPTC_PREFIX.len() as u64 {
                        acc.iptc_charge
                            .observe(payload_len.saturating_sub(IPTC_PREFIX.len() as u64));
                    }
                }
                _ => {}
            }
            // In baseline `advance_to_next_sos` subsequent position a
            // (duplicate) SOF is an `other` marker: length-skipped by
            // the generic skip below, never re-parsed — zune's
            // two-SOF error only fires on the parse paths.
            if matches!(marker, 0xC0 | 0xC1 | 0xC2) && !advance_subsequent {
                // SOF payload: precision(1) height(2 BE) width(2 BE)
                // num_components(1), then per component id/sampling/qt.
                // Only SOF0/SOF1/SOF2 record a frame in zune: an earlier
                // fake SOF3.. segment must not shadow the real SOF2 dims
                // or its coefficient charge. The recorded frame is
                // validated the way zune's `parse_frame_header` +
                // `Components::from` validate it, so the oversized
                // prescan path cannot answer dims from a frame the
                // decoder itself would reject: precision == 8, nonzero
                // dims, 1 <= num_components <= 4, seg_len ==
                // 8 + 3*num_components, horizontal sampling a power of
                // two <= 4, vertical sampling in 1..=4, quantization
                // table < 4 — and no second SOF (zune's `seen_sof`).
                if acc.sof_marker.is_some() {
                    acc.sof_rejected = true;
                } else if !acc.sof_rejected {
                    if seg_len < 7 {
                        return Some(acc);
                    }
                    reader.seek(SeekFrom::Start(payload_start)).ok()?;
                    let mut sof = [0u8; 6];
                    if reader.read_exact(&mut sof).is_err() {
                        return Some(acc);
                    }
                    let height = u32::from(u16::from_be_bytes([sof[1], sof[2]]));
                    let width = u32::from(u16::from_be_bytes([sof[3], sof[4]]));
                    let num_components = sof[5] as usize;
                    let header_valid = sof[0] == 8
                        && width > 0
                        && height > 0
                        && (1..=4).contains(&num_components)
                        && seg_len == 8 + 3 * num_components as u64;
                    if !header_valid {
                        acc.sof_rejected = true;
                    } else {
                        let want = num_components * 3;
                        let mut comps = vec![0u8; want];
                        if reader.read_exact(&mut comps).is_err() {
                            return Some(acc);
                        }
                        let sampling: Vec<(u32, u32)> = comps
                            .chunks_exact(3)
                            .map(|c| (u32::from(c[1] >> 4), u32::from(c[1] & 0x0F)))
                            .collect();
                        let comps_valid = comps.chunks_exact(3).all(|c| {
                            let hs = u32::from(c[1] >> 4);
                            let vs = u32::from(c[1] & 0x0F);
                            matches!(hs, 1 | 2 | 4) && (1..=4).contains(&vs) && c[2] < 4
                        });
                        if !comps_valid {
                            acc.sof_rejected = true;
                        } else {
                            if marker == 0xC2 {
                                acc.info.coeff_bytes =
                                    progressive_coeff_bytes(width, height, &sampling);
                            }
                            acc.info.scratch_bytes = jpeg_scratch_bytes(width, &sampling);
                            acc.sof_sampling = sampling;
                            acc.sof_component_ids = comps.chunks_exact(3).map(|c| c[0]).collect();
                            acc.sof_marker = Some(marker);
                            acc.sof_num_components = num_components;
                            acc.info.dims = Some((width, height));
                        }
                    }
                }
            }
            // Skip this segment's payload by seek (bounded header read).
            // APP0 seg_len==6 exception (zune AVI1 mirror): zune's APP(0)
            // arm reads a fixed 5-byte buffer whenever seg_len > 5 (to
            // test for "AVI1\0"/MJPEG), then skips
            // `seg_len-5` saturating-sub-2 more bytes. At seg_len == 6
            // the payload is 4 bytes, so the read consumes one byte PAST
            // the segment — the 0xFF opening the next marker — and the
            // skip adds nothing: zune's stream lands one byte past the
            // payload end, its marker scan resyncs by skipping the
            // following segment entirely as junk, and a following SOF is
            // never seen. Seek to the same landed position here
            // (payload_len + 1) so this walk resyncs identically instead
            // of recognizing the following segment zune skips (at EOF
            // zune's read fails outright; seeking past the end ends this
            // walk unfinished the same way). Every other APP0 length is
            // exact: seg_len == 7 reads precisely its 5 payload bytes,
            // shorter lengths skip payload_len.
            let skip_len = if marker == 0xE0 && seg_len == 6 {
                payload_len + 1
            } else {
                payload_len
            };
            if reader
                .seek(SeekFrom::Start(payload_start.saturating_add(skip_len)))
                .is_err()
            {
                return Some(acc);
            }
            if marker == 0xDA {
                // SOS payload skipped: walk the entropy-coded scan data
                // to the next marker and keep counting segments (APP
                // copies between scans are retained by zune exactly
                // like header ones). EOF/budget exhaustion here means
                // the walk never reached EOI: fail closed below.
                match jpeg_entropy_next_marker(reader, &mut entropy_budget) {
                    Some(next) => {
                        pending_marker = Some(next);
                        segments_in_run = 0;
                        run_bytes = 0;
                        in_advance_next_sos = false;
                        continue;
                    }
                    None => return Some(acc),
                }
            }
        }
        Some(acc)
    })()
    .unwrap_or_default();
    let _ = reader.seek(SeekFrom::Start(start));
    let mut info = acc.info;
    // Per-entry overhead for zune's doubling entry Vecs (ICCChunk /
    // GainMapInfo / ExtendedXmpSegment pushes), capacity-bound per Vec
    // like the png iTXt Vec charge: `png_capacity_bound(count)` slots
    // at the per-entry overhead floor.
    for entries in [acc.icc_entries, acc.gainmap_entries, acc.ext_xmp_entries] {
        info.header_metadata_bytes = info
            .header_metadata_bytes
            .saturating_add(png_capacity_bound(entries).saturating_mul(PNG_ENTRY_OVERHEAD_BYTES));
    }
    // Overwritten-singleton APP kinds (APP1 Exif/XMP, APP2 MPF, APP13
    // IPTC): charge each kind's latest retained copy plus its old/new
    // transient peak (see `OverwrittenCharge`), instead of every segment
    // cumulatively. This is the same `header_metadata_bytes` the
    // >64 MiB inspect shortcut and the decode-peak check consume, so
    // repeated singleton segments no longer inflate those verdicts.
    let overwritten_total = acc
        .exif_charge
        .charge()
        .saturating_add(acc.xmp_charge.charge())
        .saturating_add(acc.mpf_charge.charge())
        .saturating_add(acc.iptc_charge.charge());
    info.header_metadata_bytes = info.header_metadata_bytes.saturating_add(overwritten_total);
    // Extended-XMP: the assembly-aware peak (pending segments reset to
    // the single reassembled copy on each completed assembly), never
    // below the finally-retained assembled + pending bytes.
    let ext_xmp_charge = acc.ext_xmp_peak.max(
        acc.ext_xmp_assembled
            .saturating_add(acc.ext_xmp_pending_bytes),
    );
    info.header_metadata_bytes = info.header_metadata_bytes.saturating_add(ext_xmp_charge);
    // An unfinished walk that never reached a SOS (EOF, scan/segment
    // budget exhaustion, or a `seg_len < 2` breakdown before any SOS)
    // likewise cannot answer dims: every such exit returns with
    // `finished == false` and `saw_sos == false`, whatever SOF was
    // recorded along the way.
    if acc.sof_rejected
        || acc.header_rejected
        || acc.caps_exceeded
        || (!acc.finished && !acc.saw_sos)
    {
        info.dims = None;
        info.num_components = 0;
        info.app14_after_sof = false;
    } else {
        info.num_components = acc.sof_num_components;
    }
    info.orientation = acc.orientation.unwrap_or(1);
    if !acc.finished {
        // Segment/scan budget exhausted (or the walk broke down) before
        // SOS/EOI: uncounted APP segments may still be copied by the
        // decoder during header decode, so fail the metadata charge
        // closed at the cap. (A non-JPEG input returns above with
        // `finished = true`.)
        info.header_metadata_bytes = MAX_DECODE_BYTES;
    }
    info
}

/// Pre-construction JPEG verdict: the image JPEG decoder `read_to_end`s the
/// whole input AND zune's header decode copies APP metadata out of it, so
/// at construction peak it simultaneously retains input + metadata copies.
/// Reject BEFORE `into_decoder()` when that transient alone exceeds the
/// decode budget — checking only afterwards (the old flow) had already
/// allocated it. `input_cap` is the `take()` cap the caller hands the
/// decoder (the effective retained input length).
fn jpeg_header_transient_over(prescan: &WebpPrescan, input_cap: u64) -> bool {
    prescan.is_jpeg
        && jpeg_read_to_end_peak(prescan.input_bytes.min(input_cap))
            .saturating_add(prescan.jpeg_header_metadata_bytes)
            > MAX_DECODE_BYTES
}

/// Pre-construction PNG verdict: `into_decoder()` itself reads the
/// ancillary chunks before IDAT (inflating `iCCP`, copying text chunks
/// into `Info`), so an ancillary peak that alone busts the budget must reject
/// BEFORE construction — checking only in `check_decoder_limits`
/// afterwards (the old flow) had already allocated it (a trailing-padded
/// or bomb `iCCP` peaked hundreds of MiB past the supposed ceiling
/// before the rejection). The prescan bound is capped at
/// [`MAX_DECODE_BYTES`], so `>=` is the bust test.
fn png_ancillary_transient_over(prescan: &WebpPrescan) -> bool {
    prescan.png_ancillary_bound >= MAX_DECODE_BYTES
}

/// Rejects a decoder whose header declares absurd dimensions/total_bytes, before
/// `from_decoder` allocates the full pixel buffer from those untrusted numbers.
/// For WebP the bound is retained-aware, summing EVERY buffer the vendored
/// decoder holds at peak (shared derivation with we-formats'
/// `webp_retained_peak`): the output buffer (`total_bytes`), plus for
/// animated WebP BOTH the full-canvas buffer and the current frame buffer
/// (sized by the ANMF frame dims when the prescan found them), macroblock-
/// padded YUV planes at the inner VP8 frame's own dims (~1.5 B/inner-px),
/// VP8L transform subimages, an uncompressed ALPH's 1 B/px plane or a
/// lossless ALPH's 4 B/px temporary + 1 B/px plane, and the VP8L
/// meta-Huffman tables (~118 KiB/group) plus entropy-image buffers
/// (6 B/entropy-px). A static VP8L decode peaks at ~7.5 B/px (3 B/px
/// output + 4 B/px temporary + transform subimages), charged as a floor.
fn check_decoder_limits<D: ImageDecoder>(
    decoder: &D,
    prescan: &WebpPrescan,
) -> PhotoApiResult<u64> {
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
    if prescan.vp8_dims_mismatch {
        return Err(PhotoApiError::Rejected(
            "image inner VP8 dimensions exceed the ANMF frame dimensions".to_string(),
        ));
    }
    let mut retained_peak = decoder.total_bytes();
    if prescan.is_webp {
        // Meta-Huffman groups are allocated before any output bound: an
        // unparseable counted VP8L stream (or a count over the shared cap)
        // refuses outright instead of charging nothing.
        const MAX_VP8L_META_GROUPS: u32 = 2_048;
        const VP8L_META_GROUP_BYTES: u64 = 118 * 1024;
        if prescan.meta_groups > MAX_VP8L_META_GROUPS {
            return Err(PhotoApiError::Rejected(format!(
                "image decodes to over {MAX_DECODE_BYTES} retained bytes, over the {MAX_DECODE_BYTES}-byte limit"
            )));
        }
        let (cw, ch) = prescan.canvas.unwrap_or((width, height));
        let canvas_px = u64::from(cw).saturating_mul(u64::from(ch));
        let canvas_bytes = canvas_px.saturating_mul(4);
        let frame_px = if prescan.frame_px > 0 {
            prescan.frame_px
        } else {
            canvas_px
        };
        if prescan.animated {
            // ALL THREE buffers coexist at the composite peak: the output
            // buffer (`total_bytes`, already counted), the retained
            // full-canvas buffer, and the current frame buffer.
            retained_peak = retained_peak
                .saturating_add(canvas_bytes)
                .saturating_add(frame_px.saturating_mul(4));
        }
        if prescan.vp8_padded_px > 0 || prescan.vp8_payload_bytes > 0 {
            // YUV planes at the inner VP8 frame's macroblock-padded dims
            // (~1.5 B/inner-px), retained while the RGBA output fills.
            retained_peak =
                retained_peak.saturating_add(prescan.vp8_padded_px.saturating_mul(3) / 2);
            // VP8 payload retention: `init_partitions` keeps one copy of
            // every partition, plus for the final partition BOTH the
            // `read_to_end` buffer (whose capacity can double past its
            // length) and the chunk copy it is copied into — charging
            // ~3× the consumed payload covers that final-partition peak,
            // and the retained `macroblocks` vec charges ~90 B per 16×16
            // macroblock (32 B entry at up-to-2× capacity, plus the old
            // buffer alive during the doubling growth) — mirroring
            // we-formats' `webp_retained_peak`.
            let mb_cols = prescan.vp8_padded_w / 16;
            retained_peak = retained_peak
                .saturating_add(
                    prescan
                        .vp8_payload_bytes
                        .saturating_mul(3)
                        .max(prescan.vp8_partition_claimed_bytes),
                )
                .saturating_add((prescan.vp8_padded_px / 256).saturating_mul(90))
                // Per-column retained vecs mirroring we-formats: the `top`
                // macroblock table (32 B/entry) and the border planes
                // (top y at padded width + 20, left borders 17+9+9, top
                // u/v at 8 B/column each), plus the boxed token-probability
                // tables (~4 KiB, allocated with the decoder).
                .saturating_add(mb_cols.saturating_mul(32))
                .saturating_add(
                    prescan
                        .vp8_padded_w
                        .saturating_add(55)
                        .saturating_add(mb_cols.saturating_mul(16)),
                )
                .saturating_add(4 * 1024);
        }
        if prescan.has_vp8l {
            if prescan.animated {
                // Transform subimages of the frame stream (~1/2 B/px).
                retained_peak = retained_peak.saturating_add(frame_px / 2);
            } else if prescan.vp8l_alpha || prescan.alph_lossless || prescan.alph_raw {
                // Alpha VP8L decodes directly into the RGBA output:
                // ~4.5 B/px (4 B/px output + transform subimages), no
                // no-alpha temporary buffer.
                retained_peak = retained_peak.max(canvas_px.saturating_mul(9) / 2);
            } else {
                // Static VP8L retained peak ~7.5 B/px: 3 B/px output
                // (already in `total_bytes` for a no-alpha stream; the
                // floor covers the alpha-less temp path regardless) +
                // 4 B/px temporary + transform subimages.
                retained_peak = retained_peak.max(canvas_px.saturating_mul(15) / 2);
            }
        }
        let alph_px = if prescan.animated {
            frame_px
        } else {
            canvas_px
        };
        if prescan.alph_lossless {
            retained_peak = retained_peak.saturating_add(alph_px.saturating_mul(5));
            // The lossless-ALPH VP8L stream also allocates transform
            // subimages (~1/2 B/px), on top of its temp+plane charges.
            retained_peak = retained_peak.saturating_add(alph_px / 2);
        } else if prescan.alph_raw {
            retained_peak = retained_peak.saturating_add(alph_px);
        }
        if prescan.meta_groups > 0 {
            // Even a single group allocates its Huffman tables (~118 KiB)
            // plus the color cache (≤8 KiB at 11 bits, the vendored max).
            retained_peak = retained_peak
                .saturating_add(
                    u64::from(prescan.meta_groups).saturating_mul(VP8L_META_GROUP_BYTES),
                )
                .saturating_add(8 * 1024);
        }
        retained_peak = retained_peak.saturating_add(prescan.entropy_px.saturating_mul(6));
    }
    if !prescan.is_webp {
        // Non-WebP decoders also retain buffers alongside the output
        // buffer `total_bytes` charges — at decode peak `from_decoder`
        // holds all of these simultaneously:
        // - JPEG: the whole encoded stream (the decoder `read_to_end`s
        //   it at construction, capped by the caller's `take`), charged
        //   at its `read_to_end` growth PEAK (old+new buffers coexist
        //   at the final doubling reserve — a >256 MiB input peaks at
        //   ~768 MiB transiently, far past its ~257 MiB length);
        // - PNG: pre-IDAT ancillary retention (decompressed `iCCP` profile,
        //   compressed `zTXt`/`iTXt`, 2x `tEXt`/`eXIf` — eXIf counts the
        //   retained copy plus the `orientation()` clone) from the
        //   prescan's measured chunk walk, plus the `UnfilteringBuffer`
        //   (`data_stream` Vec + scratch row) sized from the IHDR;
        // - GIF: the temporary subframe buffer for a first frame that
        //   cannot be written directly into the canvas output.
        if prescan.is_jpeg {
            retained_peak = retained_peak.saturating_add(jpeg_read_to_end_peak(
                prescan.input_bytes.min(MAX_DECODE_BYTES),
            ));
            // APP metadata copies (Exif/XMP/extXMP/ICC/gainmap/MPF/IPTC)
            // are retained in the decoder info alongside the input and
            // the output buffer through `decode_into` — up to ~256 APP
            // segments (~16.8 MiB) of copies on top of input+output.
            retained_peak = retained_peak.saturating_add(prescan.jpeg_header_metadata_bytes);
            // Progressive (SOF2) scans retain every component's i16
            // coefficient blocks through `decode_into` (~3 B/px at 4:2:0,
            // ~6 B/px at 4:4:4), on top of encoded input + RGBA output —
            // without this charge a near-cap 12000^2 progressive JPEG
            // peaks hundreds of MiB past the supposed ceiling.
            retained_peak = retained_peak.saturating_add(prescan.jpeg_coeff_bytes);
            // zune's per-component scratch (`raw_coeff` MCU row, `row`/
            // `row_up` carry, `first_row_upsample_dest`, `upsample_dest`
            // and the shared upsampler scratch) is allocated alongside
            // the coefficient blocks and output through decode.
            retained_peak = retained_peak.saturating_add(prescan.jpeg_scratch_bytes);
        }
        retained_peak = retained_peak
            .saturating_add(prescan.png_ancillary_bound)
            // png's UnfilteringBuffer (data_stream Vec + scratch row,
            // sized from the IHDR raw row length) is held alongside
            // the output buffer through `read_image`; 0 for non-PNG.
            .saturating_add(prescan.png_unfilter_bytes)
            .saturating_add(prescan.gif_subframe_bytes)
            .saturating_add(prescan.gif_extension_bytes)
            .saturating_add(prescan.tga_expansion_bytes);
    }
    if retained_peak > MAX_DECODE_BYTES {
        return Err(PhotoApiError::Rejected(format!(
            "image decodes to {retained_peak} retained bytes, over the {MAX_DECODE_BYTES}-byte limit"
        )));
    }
    Ok(retained_peak)
}

/// Planned destination dims for `DynamicImage::resize(max_w, max_h)`:
/// the source dims when they already fit, else the vendored
/// `resize_dimensions` result (aspect preserved, rounded, at least 1).
fn planned_fit_dims(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if w == 0 || h == 0 || (w <= max_w && h <= max_h) {
        return (w, h);
    }
    let ratio = (f64::from(max_w) / f64::from(w)).min(f64::from(max_h) / f64::from(h));
    (
        ((f64::from(w) * ratio).round() as u32).max(1),
        ((f64::from(h) * ratio).round() as u32).max(1),
    )
}

/// Whether the post-decode pipeline (resize -> orient -> RGBA convert)
/// peaks over [`MAX_DECODE_BYTES`], given the decode retained peak
/// (already bounded at decode; its buffers are dropped with the
/// decoder, so post-decode phases charge only the retained output
/// plus one working copy), the
/// source dims and the PLANNED raw destination dims (known before any
/// pixel buffer exists). `imageops::resize` is two-pass: its vertical
/// sample allocates an `Rgba32FImage` of `src_w * dest_h` pixels (16
/// B/px) while the source is alive, then the horizontal pass allocates
/// the destination — a tiny 16384^2 L8 source (256 MiB) resizing to
/// 8192^2 peaks past 2 GiB uncharged. Rotation (90/270/transpose)
/// allocates a second dest-sized buffer and `into_rgba8` a dest-sized
/// RGBA copy when the decoded variant is not already Rgba8; each phase's
/// peak is computed with only the buffers alive at that phase.
fn post_decode_peak_over(
    _retained_peak: u64,
    src_dims: (u32, u32),
    dest_raw: (u32, u32),
    orientation: Orientation,
    color_type: image::ColorType,
) -> bool {
    let bpp = u64::from(color_type.bytes_per_pixel()).max(1);
    // The decode-phase peak (`_retained_peak`, already bounded by
    // `check_decoder_limits`) does NOT carry into the post-decode
    // phases: `from_decoder` consumes and drops the decoder, freeing
    // every retained decode buffer (input copy, YUV/coeff planes,
    // canvas/frame buffers). What survives is only the decoded output
    // image, so each post-decode phase peaks at the retained OUTPUT
    // plus at most one working copy — never at the stale decode peak
    // plus a copy.
    let retained_output = u64::from(src_dims.0)
        .saturating_mul(u64::from(src_dims.1))
        .saturating_mul(bpp);
    let dest_px = u64::from(dest_raw.0).saturating_mul(u64::from(dest_raw.1));
    let dest_bytes = dest_px.saturating_mul(bpp);
    let resizing = dest_raw != src_dims;
    // Resize phase: retained output (the source image) + Rgba32F
    // intermediate (src_w x dest_h x 16) + destination buffer.
    let resize_peak = if resizing {
        retained_output
            .saturating_add(
                u64::from(src_dims.0)
                    .saturating_mul(u64::from(dest_raw.1))
                    .saturating_mul(16),
            )
            .saturating_add(dest_bytes)
    } else {
        retained_output
    };
    // Buffers alive after the decode/resize phases: the destination
    // itself (`dest_bytes == retained_output` when not resized).
    let dest_alive = dest_bytes;
    let rotate_peak = if matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    ) {
        dest_alive.saturating_add(dest_bytes)
    } else {
        0
    };
    let convert_peak = if color_type != image::ColorType::Rgba8 {
        dest_alive.saturating_add(dest_px.saturating_mul(4))
    } else {
        0
    };
    resize_peak.max(rotate_peak).max(convert_peak) > MAX_DECODE_BYTES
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

/// An `ImageReader` over `inner` with the format guessed from magic
/// bytes — plus the explicit TGA hint when guessing found nothing and
/// the prescan's strict header parse accepted the input as a TGA.
/// TGA has no magic bytes, so `with_guessed_format` alone left every
/// valid TGA `Unsupported` at all entry points (the expansion bound
/// was unreachable). A guessed format (e.g. BMP) always wins over the
/// hint, so a non-TGA that coincidentally parses as a TGA header is
/// never misrouted.
fn guessed_reader<R: BufRead + Seek>(
    inner: R,
    prescan: &WebpPrescan,
) -> std::io::Result<ImageReader<R>> {
    let mut reader = ImageReader::new(inner).with_guessed_format()?;
    if reader.format().is_none() && prescan.tga_plausible {
        reader.set_format(image::ImageFormat::Tga);
    }
    Ok(reader)
}

/// [`inspect_display_dimensions_from_reader`] body once the size/SOF prescans
/// have passed: build the decoder under the inspect allocation budget.
fn inspect_with_decoder<R: BufRead + Seek>(reader: R, prescan: &WebpPrescan) -> Option<(u32, u32)> {
    // GIF verdict PRE-construction: `GifDecoder::new` (inside
    // `into_decoder`) runs `read_info`, accumulating the XMP/ICC
    // application-extension Vecs with NO max_alloc gate (the gif
    // decoder ignores the image-crate limits the PNG/JPEG paths carry),
    // charged at Vec capacity by the prescan walk. Anything over the
    // 8 MiB inspect allocation budget rejects here, before the Vecs
    // are ever grown.
    if jpeg_header_transient_over(prescan, MAX_INSPECT_BYTES)
        || png_ancillary_transient_over(prescan)
        || prescan.gif_extension_bytes > INSPECT_MAX_ALLOC_BYTES
    {
        return None;
    }
    let mut reader = guessed_reader(reader, prescan).ok()?;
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
/// read); over-[`MAX_INSPECT_BYTES`] inputs are rejected outright EXCEPT
/// JPEGs, which are answered from the bounded SOF/EXIF prescan (streaming
/// header walk, dims judged within limits, orientation swap applied)
/// without ever handing the oversized stream to the decoder constructor.
/// A JPEG's SOF dimensions are prescanned (bounded header walk) so
/// over-limit dimensions are rejected without the JPEG decoder's
/// construction-time `read_to_end` ever allocating the whole stream. The
/// JPEG read itself is additionally capped with `take(MAX_INSPECT_BYTES)`.
pub fn inspect_display_dimensions_from_reader<R: BufRead + Seek>(
    mut reader: R,
) -> Option<(u32, u32)> {
    let start = reader.stream_position().unwrap_or(0);
    let stream_len = reader.seek(SeekFrom::End(0)).ok().map(|end| {
        let _ = reader.seek(SeekFrom::Start(start));
        end.saturating_sub(start)
    });
    // Size enforcement by seek-derived length (no load): an over-limit
    // stream is judged by format below — JPEGs are answered from the
    // bounded prescan, everything else is rejected outright before any
    // decoder construction (the prescans themselves only seek/read
    // bounded headers and chunked entropy, never the whole file).
    let over_inspect_size = stream_len.is_some_and(|len| len > MAX_INSPECT_BYTES);
    let prescan = webp_prescan(&mut reader);
    if prescan.over_exif_limit {
        return None;
    }
    let jpeg_info = jpeg_prescan(&mut reader, start);
    if let Some((w, h)) = jpeg_info.dims {
        // Colour-type-aware bound: the SOF component count is the
        // output bytes-per-pixel basis as the `image` crate reports it
        // (`ColorType::from_jpeg` over zune's output colorspace): a
        // 1-component frame is L8 (1 B/px) and every other component
        // count — 2 and 4 components included — decodes to Rgb8
        // (3 B/px), NOT 2 or 4 B/px. A flat x4 precheck rejected valid
        // 16384x16384 grayscale JPEGs whose real peak (~320 MiB) fits
        // the budget; `check_decoder_limits` still models the exact
        // retained total after construction. One exception: a
        // 1-component frame with a post-SOF Adobe APP14 (see
        // `JpegPrescanInfo::app14_after_sof`) has its Luma colorspace
        // overwritten by zune's APP14 arm and decodes to Rgb8 via the
        // image crate's unsupported-colorspace mapping — charge those
        // 3 B/px here too, or the shortcut undercounts by 3x.
        let bytes_per_pixel: u64 = match jpeg_info.num_components {
            1 if !jpeg_info.app14_after_sof => 1,
            _ => 3,
        };
        let over = w == 0
            || h == 0
            || w > MAX_DECODE_DIMENSION
            || h > MAX_DECODE_DIMENSION
            || u64::from(w)
                .saturating_mul(u64::from(h))
                .saturating_mul(bytes_per_pixel)
                > MAX_DECODE_BYTES;
        if over {
            return None;
        }
        if over_inspect_size {
            // Over-limit JPEG with in-limit prescan dims: answer from the
            // prescan alone (EXIF orientation swap included) — the stream
            // is never handed to the decoder, whose constructor would
            // `read_to_end` the oversized file. But the shortcut must not
            // bypass the retained-peak totals `check_decoder_limits`
            // would charge for this frame: the output buffer plus the
            // whole-input read-to-end peak, the APP header-metadata
            // copies, and the coefficient/scratch buffers retained
            // through decode. A near-cap progressive frame (or a huge
            // padded input) whose output alone fits can still bust the
            // budget on those charges, and must answer `None` here too.
            let retained_total = u64::from(w)
                .saturating_mul(u64::from(h))
                .saturating_mul(bytes_per_pixel)
                .saturating_add(jpeg_read_to_end_peak(
                    prescan.input_bytes.min(MAX_DECODE_BYTES),
                ))
                .saturating_add(prescan.jpeg_header_metadata_bytes)
                .saturating_add(prescan.jpeg_coeff_bytes)
                .saturating_add(prescan.jpeg_scratch_bytes);
            if retained_total > MAX_DECODE_BYTES {
                return None;
            }
            return Some(match jpeg_info.orientation {
                5 | 6 | 7 | 8 => (h, w),
                _ => (w, h),
            });
        }
    }
    if over_inspect_size {
        // Over-limit non-JPEG (or a JPEG whose prescan found no SOF):
        // rejected from the seek-derived length, as before.
        return None;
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

/// Decodes WITHOUT applying EXIF orientation: the caller shrinks to the
/// texture box first and rotates after (the box is square, so the order
/// does not change the result), keeping the rotation's double-buffer
/// peak at the shrunken size instead of the full sensor size.
fn decode_raw<R: BufRead + Seek>(
    mut reader: R,
    planned_dest: &dyn Fn((u32, u32)) -> (u32, u32),
) -> PhotoApiResult<(DynamicImage, Orientation)> {
    let prescan = webp_prescan(&mut reader);
    if prescan.over_exif_limit {
        return Err(PhotoApiError::Rejected(format!(
            "WebP EXIF chunk exceeds the {MAX_WEBP_EXIF_BYTES}-byte limit"
        )));
    }
    // Bounded reader into `into_decoder()`: the JPEG decoder reads the
    // whole stream to memory at construction, so the encoded input is
    // capped at the decode budget before any format decoder sees it.
    if jpeg_header_transient_over(&prescan, MAX_DECODE_BYTES)
        || png_ancillary_transient_over(&prescan)
    {
        return Err(PhotoApiError::Rejected(format!(
            "image decodes to over {MAX_DECODE_BYTES} retained bytes, over the {MAX_DECODE_BYTES}-byte limit"
        )));
    }
    let mut reader =
        guessed_reader(reader.take(MAX_DECODE_BYTES), &prescan).map_err(PhotoApiError::Io)?;
    reader.limits(decoder_limits(MAX_DECODE_BYTES));
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| PhotoApiError::Decode(e.to_string()))?;
    let retained_peak = check_decoder_limits(&decoder, &prescan)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    // Charge the post-decode resize/orient/convert phases HERE, before
    // `from_decoder` allocates the pixel buffer: the destination dims are
    // already planned from the header dims + orientation.
    let src_dims = decoder.dimensions();
    let dest_raw = planned_dest(src_dims);
    if post_decode_peak_over(
        retained_peak,
        src_dims,
        dest_raw,
        orientation,
        decoder.color_type(),
    ) {
        return Err(PhotoApiError::Rejected(format!(
            "image decodes to over {MAX_DECODE_BYTES} retained bytes, over the {MAX_DECODE_BYTES}-byte limit"
        )));
    }
    let dyn_img =
        DynamicImage::from_decoder(decoder).map_err(|e| PhotoApiError::Decode(e.to_string()))?;
    Ok((dyn_img, orientation))
}

fn decode_from_reader<R: BufRead + Seek>(
    reader: R,
    device_max_texture_dim_2d: u32,
) -> PhotoApiResult<DecodedGpuPhoto> {
    let max_dim = effective_max_dimension(device_max_texture_dim_2d);
    let (mut dyn_img, orientation) = decode_raw(reader, &|dims| {
        planned_fit_dims(dims.0, dims.1, max_dim, max_dim)
    })?;
    let (w, h) = (dyn_img.width(), dyn_img.height());
    // Shrink BEFORE rotating (square box: orientation only swaps the
    // axes), so an EXIF-rotated large photo never allocates a second
    // full-size buffer for the rotation on top of the decoded one.
    if w > max_dim || h > max_dim {
        dyn_img = dyn_img.resize(max_dim, max_dim, image::imageops::FilterType::Lanczos3);
    }
    dyn_img.apply_orientation(orientation);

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
    if jpeg_header_transient_over(&prescan, MAX_DECODE_BYTES)
        || png_ancillary_transient_over(&prescan)
    {
        return Err(PhotoApiError::Rejected(format!(
            "image decodes to over {MAX_DECODE_BYTES} retained bytes, over the {MAX_DECODE_BYTES}-byte limit"
        )));
    }
    let mut reader =
        guessed_reader(buf_reader.take(MAX_DECODE_BYTES), &prescan).map_err(PhotoApiError::Io)?;
    reader.limits(decoder_limits(MAX_DECODE_BYTES));
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| PhotoApiError::Decode(e.to_string()))?;
    let retained_peak = check_decoder_limits(&decoder, &prescan)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let swap = swaps_axes(orientation);
    let (w, h) = decoder.dimensions();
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
    // Planned raw destination (pre-orientation) for the resize charge:
    // reject BEFORE `from_decoder` allocates when the two-pass resize
    // intermediate (`src_w x dest_h x 16`) plus the dest/rotate/convert
    // copies would peak over budget.
    let dest_raw = if (tw, th) != shown {
        if swap {
            (th, tw)
        } else {
            (tw, th)
        }
    } else {
        (w, h)
    };
    if post_decode_peak_over(
        retained_peak,
        (w, h),
        dest_raw,
        orientation,
        decoder.color_type(),
    ) {
        return Err(PhotoApiError::Rejected(format!(
            "image decodes to over {MAX_DECODE_BYTES} retained bytes, over the {MAX_DECODE_BYTES}-byte limit"
        )));
    }
    let mut img =
        DynamicImage::from_decoder(decoder).map_err(|e| PhotoApiError::Decode(e.to_string()))?;
    if (tw, th) != shown {
        let (rw, rh) = dest_raw;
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
    if jpeg_header_transient_over(&prescan, MAX_DECODE_BYTES)
        || png_ancillary_transient_over(&prescan)
    {
        return Err(PhotoApiError::Rejected(format!(
            "image decodes to over {MAX_DECODE_BYTES} retained bytes, over the {MAX_DECODE_BYTES}-byte limit"
        )));
    }
    let mut reader =
        guessed_reader(buf_reader.take(MAX_DECODE_BYTES), &prescan).map_err(PhotoApiError::Io)?;
    reader.limits(decoder_limits(MAX_DECODE_BYTES));
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| PhotoApiError::Decode(e.to_string()))?;
    let _retained_peak = check_decoder_limits(&decoder, &prescan)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    // Charge the thumbnail destination BEFORE `from_decoder` allocates:
    // `thumbnail(800, 800)` allocates its destination while the decoded
    // source is still alive, so retained OUTPUT + dest bytes must fit
    // the budget. The decode-phase retained peak does not carry over:
    // `from_decoder` drops the decoder and its retained buffers.
    let src_dims = decoder.dimensions();
    if src_dims.0.max(src_dims.1) > 800 {
        let (tw, th) = planned_fit_dims(src_dims.0, src_dims.1, 800, 800);
        let bpp = u64::from(decoder.color_type().bytes_per_pixel()).max(1);
        let dest_bytes = u64::from(tw)
            .saturating_mul(u64::from(th))
            .saturating_mul(bpp);
        let retained_output = u64::from(src_dims.0)
            .saturating_mul(u64::from(src_dims.1))
            .saturating_mul(bpp);
        if retained_output.saturating_add(dest_bytes) > MAX_DECODE_BYTES {
            return Err(PhotoApiError::Rejected(format!(
                "image decodes to over {MAX_DECODE_BYTES} retained bytes, over the {MAX_DECODE_BYTES}-byte limit"
            )));
        }
    }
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
    fn app0_seg_len6_avi1_overread_mirrors_zune_stream_position() {
        // zune's APP(0) arm reads a fixed 5-byte "AVI1\0" buffer
        // whenever seg_len > 5. At seg_len == 6 the payload is 4 bytes,
        // so the read eats the next marker's 0xFF and zune's stream
        // lands one byte past the payload end; its marker scan then
        // resyncs by skipping the FOLLOWING segment entirely. Mirror
        // that landed position in the prescan skip: a following SOF2 is
        // never seen (no dims), while seg_len == 7 (read is exactly the
        // 5 payload bytes) still reaches it.
        fn seg(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
            out.extend_from_slice(&[0xFF, marker]);
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
        }
        let make = |app0_payload: &[u8]| -> Vec<u8> {
            let mut jpg = vec![0xFF, 0xD8];
            seg(&mut jpg, 0xE0, app0_payload);
            seg(
                &mut jpg,
                0xC2,
                &[8u8, 0, 48, 0, 64, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0],
            );
            seg(&mut jpg, 0xDA, &[1u8, 1, 0, 0, 0, 0]);
            jpg.extend_from_slice(&[0x11, 0xFF, 0x00, 0xFF, 0xD9]);
            jpg
        };
        let mut cursor = Cursor::new(make(b"AVI1"));
        assert_eq!(
            jpeg_prescan(&mut cursor, 0).dims,
            None,
            "APP0 seg_len==6 overreads the SOF2 marker's 0xFF in zune: SOF never seen"
        );
        let mut cursor = Cursor::new(make(b"AVI1\0"));
        assert_eq!(
            jpeg_prescan(&mut cursor, 0).dims,
            Some((64, 48)),
            "APP0 seg_len==7 reads exactly its 5 payload bytes: SOF2 seen"
        );
    }

    fn png_chunk(ty: &[u8; 4], data: &[u8]) -> Vec<u8> {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xEDB8_8320 & (0u32.wrapping_sub(crc & 1)));
                }
            }
            !crc
        }
        let mut out = Vec::new();
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(ty);
        out.extend_from_slice(data);
        let mut crc_data = Vec::from(*ty);
        crc_data.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_data).to_be_bytes());
        out
    }

    fn lcg_bytes(n: usize) -> Vec<u8> {
        let mut state = 0x1234_5678_9abc_def0u64;
        (0..n)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 56) as u8
            })
            .collect()
    }

    fn zlib_compress(data: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn png_ancillary_bound_charges_actual_retained_sizes_across_idat() {
        let profile = lcg_bytes(700_000);
        let mut iccp_data = b"ICC\0".to_vec();
        iccp_data.push(0);
        iccp_data.extend_from_slice(&zlib_compress(&profile));
        let ztxt_len = 600_003;
        let mut ztxt_data = b"k\0\x00".to_vec();
        ztxt_data.extend_from_slice(&lcg_bytes(600_000));
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(png_chunk(b"IHDR", &[0u8; 13]));
        png.extend(png_chunk(b"iCCP", &iccp_data));
        png.extend(png_chunk(b"zTXt", &ztxt_data));
        let mut text_data = b"k\0".to_vec();
        text_data.extend_from_slice(&vec![b'a'; 998]);
        png.extend(png_chunk(b"tEXt", &text_data));
        png.extend(png_chunk(b"eXIf", &vec![b'b'; 2000]));
        png.extend(png_chunk(b"IDAT", &[]));
        // The tEXt below sits after the FINAL (only) IDAT: a one-frame
        // decode peeks only its header, so it charges 0 (no retained
        // string, no second tEXt Vec entry) regardless of its size —
        // the finish-time tEXt overhead stays at capacity 1.
        let mut post_text = b"k\0".to_vec();
        post_text.extend_from_slice(&vec![b'c'; 500_000]);
        let post_text_len = post_text.len() as u64;
        png.extend(png_chunk(b"tEXt", &post_text));
        let mut cursor = Cursor::new(&png);
        let bound = png_ancillary_retained_bound(&mut cursor, 0, Some(png.len() as u64));
        let iccp_len = iccp_data.len() as u64;
        assert!(
            iccp_len > ztxt_len as u64 && iccp_len > post_text_len,
            "fixture assumes the iCCP chunk is the largest raw chunk"
        );
        // Raw chunk-buffer growth is charged ONCE at the largest chunk
        // (iCCP); every later chunk here is smaller and reuses it.
        // Retained copies/capacities stay per entry; entry overhead is
        // iCCP flat + eXIf flat + finish Vec capacities (zTXt 1, tEXt 1
        // — the post-final-IDAT tEXt is peek-only and charges 0).
        let expected = png_growth_peak(iccp_len)
            .saturating_add(png_growth_peak(700_000))
            .saturating_add(PNG_ENTRY_OVERHEAD_BYTES)
            .saturating_add(ztxt_len as u64)
            // Keyword String peak: the keyword is "k" (Latin-1 length
            // 1, no high bytes; collect capacity is the 8-byte Vec
            // minimum, net of its Latin-1 length 1 → +7 here).
            .saturating_add(png_keyword_string_peak(1, 0).saturating_sub(1))
            .saturating_add(png_growth_peak(2000))
            .saturating_add(4000)
            .saturating_add(PNG_ENTRY_OVERHEAD_BYTES)
            .saturating_add(png_capacity_bound(1).saturating_mul(PNG_ENTRY_OVERHEAD_BYTES))
            .saturating_add(png_capacity_bound(1).saturating_mul(PNG_ENTRY_OVERHEAD_BYTES));
        assert_eq!(
            bound, expected,
            "raw growth once at the largest chunk; retained charges per entry (iCCP profile peak, zTXt exact copy + keyword expansion bound, tEXt expanded peak pre-IDAT only, eXIf retained+orientation clones; post-final-IDAT tEXt peek-only 0; 112B/entry overhead)"
        );
    }

    #[test]
    fn png_keyword_string_charges_capacity_doubling_peak() {
        // The collect reserves the LATIN-1 length first, then doubles
        // once past it: peak = 3 * max(keyword_len, 8) whenever the
        // expanded length exceeds that initial capacity, else the
        // capacity itself. (The old next-pow2-of-expanded model
        // charged png_growth_peak(80) = 192 for a 79-byte keyword
        // with a single high byte — its real peak is 79 + 158 = 237 —
        // and 384 for a 79-byte all-high keyword, also really 237.)
        assert_eq!(png_keyword_string_peak(79, 1), 237);
        assert_eq!(png_keyword_string_peak(79, 79), 237);
        assert_eq!(png_keyword_string_peak(79, 0), 79);
        assert_eq!(png_keyword_string_peak(9, 1), 27);
        assert_eq!(png_keyword_string_peak(5, 5), 24);
        // Keyword [0xE9, 0xE9, 'k']: Latin-1 length 3, high count 2, so
        // the decoded String is 5 bytes, within the 8-byte minimum
        // initial capacity — peak 8; net of the 3 Latin-1 bytes
        // already inside the whole-chunk copy charge, the keyword
        // adds 5 — not its exact byte growth (2) and not its exact
        // expanded length (5).
        let mut ztxt_data = vec![0xE9u8, 0xE9, b'k', 0, 0];
        ztxt_data.extend_from_slice(&vec![b'z'; 100]);
        let chunk_len = ztxt_data.len() as u64;
        assert_eq!(chunk_len, 105);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(png_chunk(b"IHDR", &[0u8; 13]));
        png.extend(png_chunk(b"zTXt", &ztxt_data));
        png.extend(png_chunk(b"IDAT", &[]));
        png.extend(png_chunk(b"IEND", &[]));
        let mut cursor = Cursor::new(&png);
        let bound = png_ancillary_retained_bound(&mut cursor, 0, Some(png.len() as u64));
        let expected = png_growth_peak(chunk_len)
            .saturating_add(chunk_len)
            .saturating_add(png_keyword_string_peak(3, 2).saturating_sub(3))
            .saturating_add(png_capacity_bound(1).saturating_mul(PNG_ENTRY_OVERHEAD_BYTES));
        assert_eq!(
            bound, expected,
            "keyword charge is the doubling peak net of Latin-1 length"
        );
    }

    #[test]
    fn round55_itxt_rejected_inside_decode_charges_allocated_strings() {
        // png's `ITXtChunk::decode` allocates the keyword String BEFORE
        // the flag/method/language gates, the language-tag String before
        // the translated-keyword UTF-8 gate, and the uncompressed text
        // copy before its UTF-8 gate. A chunk rejected at those gates
        // retains no entry but DID allocate those strings — charged here
        // on top of the reused raw-buffer growth (IHDR 13 B is the
        // running raw maximum in every case below: peak(13) = 24).
        let bound_of = |data: &[u8]| {
            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            png.extend(png_chunk(b"IHDR", &[0u8; 13]));
            png.extend(png_chunk(b"iTXt", data));
            png.extend(png_chunk(b"IDAT", &[]));
            let mut cursor = Cursor::new(&png);
            png_ancillary_retained_bound(&mut cursor, 0, Some(png.len() as u64))
        };
        // KeywordOnly: bad compression flag (2). Keyword "key" peak 8.
        let mut data = b"key\0".to_vec();
        data.extend_from_slice(&[2, 0, 0, 0]);
        data.extend_from_slice(b"hello");
        assert_eq!(
            bound_of(&data),
            png_growth_peak(13) + png_keyword_string_peak(3, 0),
            "flag rejection still allocated the keyword String"
        );
        // KeywordAndLanguage: translated keyword not UTF-8. Keyword
        // peak 8 + language "en" (2). Chunk len 16: raw delta over the
        // IHDR maximum is peak(16)-peak(13) = 0.
        let mut data = b"key\0".to_vec();
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(b"en\0");
        data.extend_from_slice(&[0xFF, 0]);
        data.extend_from_slice(b"hello");
        assert_eq!(
            bound_of(&data),
            png_growth_peak(16) + png_keyword_string_peak(3, 0) + 2,
            "translated rejection also allocated the language String"
        );
        // All strings: uncompressed text not UTF-8. Keyword [E9 E9 k]
        // (len 3, high 2) peak 8 + language "en" (2) + translated "t"
        // (1) + text copy (4).
        let mut data = vec![0xE9, 0xE9, b'k', 0];
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(b"en\0");
        data.extend_from_slice(b"t\0");
        data.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
        assert_eq!(
            bound_of(&data),
            png_growth_peak(15) + png_keyword_string_peak(3, 2) + 2 + 1 + 4,
            "text rejection allocated keyword+language+translated+text"
        );
        // Slice-gate failure (no translated-keyword NUL): decode is
        // never reached, no strings — raw growth peak only. Chunk len
        // 19 sets the raw maximum: peak(19) telescopes over IHDR.
        let mut data = b"key\0".to_vec();
        data.extend_from_slice(&[2, 0, 0]);
        data.extend_from_slice(b"neverminated");
        assert_eq!(
            bound_of(&data),
            png_growth_peak(data.len() as u64),
            "missing separator allocates no strings"
        );
        // Bad CRC: png skips the parse entirely, so even a decode-stage
        // rejection charges no strings (raw growth only).
        let mut bad = b"key\0".to_vec();
        bad.extend_from_slice(&[2, 0, 0, 0]);
        bad.extend_from_slice(b"hello");
        let mut chunk = png_chunk(b"iTXt", &bad);
        *chunk.last_mut().unwrap() ^= 1;
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(png_chunk(b"IHDR", &[0u8; 13]));
        png.extend(&chunk);
        png.extend(png_chunk(b"IDAT", &[]));
        let mut cursor = Cursor::new(&png);
        assert_eq!(
            png_ancillary_retained_bound(&mut cursor, 0, Some(png.len() as u64)),
            png_growth_peak(13),
            "bad-CRC iTXt never reaches decode"
        );
    }

    #[test]
    fn round56_ztxt_invalid_method_charges_keyword_string() {
        // A zTXt chunk with a valid keyword but a non-zero compression
        // method byte is dropped — but its keyword String is charged
        // at the keyword peak on top of the reused raw-buffer growth
        // (IHDR 13 B is again the running raw maximum: peak(13) = 24).
        let bound_of = |data: &[u8]| {
            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            png.extend(png_chunk(b"IHDR", &[0u8; 13]));
            png.extend(png_chunk(b"zTXt", data));
            png.extend(png_chunk(b"IDAT", &[]));
            let mut cursor = Cursor::new(&png);
            png_ancillary_retained_bound(&mut cursor, 0, Some(png.len() as u64))
        };
        // Keyword "key" (3 B, no high bytes): peak 8.
        let mut data = b"key\0".to_vec();
        data.extend_from_slice(&[1]);
        data.extend_from_slice(b"hello");
        assert_eq!(
            bound_of(&data),
            png_growth_peak(13) + png_keyword_string_peak(3, 0),
            "invalid-method zTXt still charges the keyword String"
        );
        // High keyword byte: [E9 E9 k] (len 3, high 2) also peaks at 8.
        let mut data = vec![0xE9, 0xE9, b'k', 0];
        data.extend_from_slice(&[9]);
        data.extend_from_slice(b"hello");
        assert_eq!(
            bound_of(&data),
            png_growth_peak(13) + png_keyword_string_peak(3, 2),
            "invalid-method zTXt charges the expanded keyword peak"
        );
        // Bad CRC: png skips the parse entirely — raw growth only.
        let mut data = b"key\0".to_vec();
        data.extend_from_slice(&[1]);
        data.extend_from_slice(b"hello");
        let mut chunk = png_chunk(b"zTXt", &data);
        *chunk.last_mut().unwrap() ^= 1;
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(png_chunk(b"IHDR", &[0u8; 13]));
        png.extend(&chunk);
        png.extend(png_chunk(b"IDAT", &[]));
        let mut cursor = Cursor::new(&png);
        assert_eq!(
            png_ancillary_retained_bound(&mut cursor, 0, Some(png.len() as u64)),
            png_growth_peak(13),
            "bad-CRC zTXt never reaches the method gate"
        );
        // No method byte at all (chunk ends after the keyword NUL):
        // `parse_ztxt` errors before decode — raw growth only.
        assert_eq!(
            bound_of(b"key\0"),
            png_growth_peak(13),
            "method-less zTXt allocates no keyword String"
        );
    }

    #[test]
    fn round55_png_unfilter_buffer_peak_models_vendored_buffer() {
        // 1x1 grayscale-8: raw row 2 B, whole frame 2 B — peak length
        // is the frame itself; growth peak(2) = 3, plus the scratch row.
        assert_eq!(png_unfilter_buffer_peak(1, 1, 8, 0), 3 + 2);
        // 800x600 RGB-8: raw row 2401 B; frame 1,440,600 B. The
        // shift-back limit is max(128 KiB, align64(4*2401)) = 128 KiB,
        // so the length peaks at 128 KiB + row + 8 KiB = 141,665 B,
        // charged at its doubling-growth peak (next-pow2 262,144 *
        // 1.5) plus one scratch row.
        assert_eq!(
            png_unfilter_buffer_peak(800, 600, 8, 2),
            png_growth_peak(141_665) + 2401
        );
        // Sub-byte packed: 800px grayscale-1 raw row = 1 + ceil(800/8).
        assert_eq!(
            png_unfilter_buffer_peak(800, 600, 1, 0),
            png_growth_peak((128 * 1024 + 101 + 8 * 1024).min(600 * 101)) + 101
        );
        // Invalid color type / bit depth / zero dims fail closed.
        assert_eq!(png_unfilter_buffer_peak(8, 8, 8, 1), MAX_DECODE_BYTES);
        assert_eq!(png_unfilter_buffer_peak(8, 8, 3, 2), MAX_DECODE_BYTES);
        assert_eq!(png_unfilter_buffer_peak(0, 8, 8, 2), MAX_DECODE_BYTES);
    }

    #[test]
    fn png_iccp_empty_name_and_duplicate_match_decoder_retention() {
        let profile = lcg_bytes(100_000);
        let compressed = zlib_compress(&profile);
        // Empty profile name (NUL first): png's parse_iccp_raw rejects
        // it (InvalidKeywordSize, swallowed by parse_iccp), so the
        // decoder retains NO profile — the prescan charges only the
        // compressed chunk growth peak + entry overhead.
        let mut empty_data = vec![0u8, 0];
        empty_data.extend_from_slice(&compressed);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(png_chunk(b"IHDR", &[0u8; 13]));
        png.extend(png_chunk(b"iCCP", &empty_data));
        png.extend(png_chunk(b"IDAT", &[]));
        let mut cursor = Cursor::new(&png);
        let bound = png_ancillary_retained_bound(&mut cursor, 0, Some(png.len() as u64));
        assert_eq!(
            bound,
            png_growth_peak(empty_data.len() as u64) + PNG_ENTRY_OVERHEAD_BYTES,
            "empty-named iCCP charges no retained profile"
        );
        // Duplicate iCCP: first wins in the decoder (the duplicate is a
        // benign DuplicateChunk error, never inflated/retained), and it
        // re-reads into the SAME reused raw chunk buffer at the same
        // size — no new growth — so the duplicate charges nothing.
        let mut iccp_data = b"ICC\0".to_vec();
        iccp_data.push(0);
        iccp_data.extend_from_slice(&compressed);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(png_chunk(b"IHDR", &[0u8; 13]));
        png.extend(png_chunk(b"iCCP", &iccp_data));
        png.extend(png_chunk(b"iCCP", &iccp_data));
        png.extend(png_chunk(b"IDAT", &[]));
        let mut cursor = Cursor::new(&png);
        let bound = png_ancillary_retained_bound(&mut cursor, 0, Some(png.len() as u64));
        let first = png_growth_peak(iccp_data.len() as u64)
            + png_growth_peak(100_000)
            + PNG_ENTRY_OVERHEAD_BYTES;
        assert_eq!(
            bound, first,
            "duplicate iCCP charges no new raw growth (first wins, buffer reused)"
        );
    }

    #[test]
    fn jpeg_read_to_end_peak_charges_doubling_transient() {
        // Just over 256 MiB: final doubling reserve coexists
        // old(256 MiB) + new(512 MiB) = 768 MiB transient.
        assert_eq!(
            jpeg_read_to_end_peak(256 * 1024 * 1024 + 1),
            768 * 1024 * 1024
        );
        let over = |input_bytes: u64| {
            jpeg_header_transient_over(
                &WebpPrescan {
                    is_jpeg: true,
                    input_bytes,
                    ..Default::default()
                },
                MAX_DECODE_BYTES,
            )
        };
        // 300 MiB input: peak 768 MiB alone busts the 512 MiB budget
        // pre-construction (its length alone would have passed).
        assert!(over(300 * 1024 * 1024));
        // 200 MiB input: peak 384 MiB fits.
        assert!(!over(200 * 1024 * 1024));
    }

    #[test]
    fn jpeg_prescan_global_segment_cap_bounds_sos_cycles() {
        // Alternating tiny SOS cycles (entropy returns the next SOS
        // marker directly, so neither the per-run segment cap nor the
        // junk scan budget bounds the walk): the global segment cap
        // must stop the walk unfinished (metadata fails closed).
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend_from_slice(&b"\xFF\xDA\x00\x02".repeat(1_050_000));
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        let info = jpeg_prescan(&mut Cursor::new(&jpeg), 0);
        assert_eq!(info.header_metadata_bytes, MAX_DECODE_BYTES);
    }

    #[test]
    fn inspect_over_64mib_jpeg_answers_from_prescan_with_swap() {
        // A rotated JPEG padded (after EOI) past MAX_INSPECT_BYTES:
        // answered from the bounded SOF/EXIF prescan, swapped, without
        // handing the oversized stream to the decoder constructor.
        let mut big = with_exif_orientation(&make_jpeg(64, 48), 6);
        big.resize(MAX_INSPECT_BYTES as usize + 1, 0);
        assert_eq!(inspect_display_dimensions_from_bytes(&big), Some((48, 64)));
        // Orientation 1 keeps raw dims on the same path.
        let mut big = with_exif_orientation(&make_jpeg(64, 48), 1);
        big.resize(MAX_INSPECT_BYTES as usize + 1, 0);
        assert_eq!(inspect_display_dimensions_from_bytes(&big), Some((64, 48)));
        // Over-limit non-JPEG streams are still rejected outright.
        let junk = vec![0u8; MAX_INSPECT_BYTES as usize + 1];
        assert_eq!(inspect_display_dimensions_from_bytes(&junk), None);
    }

    #[test]
    fn png_ancillary_transient_gate_rejects_before_decoder_construction() {
        // A declared-huge pre-IDAT tEXt (header only, payload absent):
        // the prescan charge alone busts the budget, so the decode
        // rejects with `Rejected` before `into_decoder()` would ever
        // allocate the chunk buffer.
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(png_chunk(b"IHDR", &[0u8; 13]));
        png.extend(170_000_000u32.to_be_bytes());
        png.extend(b"tEXt");
        let mut cursor = Cursor::new(&png);
        let bound = png_ancillary_retained_bound(&mut cursor, 0, Some(png.len() as u64));
        assert_eq!(bound, MAX_DECODE_BYTES);
        let prescan = WebpPrescan {
            png_ancillary_bound: bound,
            ..Default::default()
        };
        assert!(png_ancillary_transient_over(&prescan));
        assert!(matches!(
            decode_photo_bytes_for_wgpu(&png, 8192),
            Err(PhotoApiError::Rejected(_))
        ));
    }

    #[test]
    fn progressive_coeff_bytes_use_mcu_padded_blocks() {
        // 4:2:0 at 24x24: MCUs are 2x2; Y holds 2x2 blocks/MCU (16
        // blocks), each chroma 1x1 (4 blocks) — the naive per-component
        // ceil would charge only 9 Y blocks and 4 per chroma.
        assert_eq!(
            progressive_coeff_bytes(24, 24, &[(2, 2), (1, 1), (1, 1)]),
            (16 + 4 + 4) * 128
        );
        // Aligned dims: 16x16 4:2:0 is exactly one MCU (4 Y blocks, 1
        // per chroma).
        assert_eq!(
            progressive_coeff_bytes(16, 16, &[(2, 2), (1, 1), (1, 1)]),
            (4 + 1 + 1) * 128
        );
    }

    #[test]
    fn jpeg_scratch_bytes_use_prefix_h_max_per_component() {
        // zune's setup_component_params folds h_max in component order:
        // the (1,1) first component freezes its width_stride at
        // ceil(800/8)*8 = 800 (prefix h_max 1), not the final-h_max
        // stride of 400. The (2,1) components stride 800 either way.
        // Total (raw_coeff + row/row_up + first_row + upsample_dest per
        // component, all i16, + shared max-stride scratch) = 118400;
        // the final-h_max model undercharged this frame at 96000.
        assert_eq!(jpeg_scratch_bytes(800, &[(1, 1), (2, 1), (2, 1)]), 118_400);
        // H-ratio resize (round-55): the (1,2) first component against
        // h_max/v_max (2,2) is SampleRatios::H with fix 1 — its
        // upsample_dest is allocated at 800*2*8 = 12800 samples but the
        // H worker resizes it to raw_coeff.len()*2 = 800*2*16 = 25600
        // samples per MCU row, peaking at old+new = 38400 samples
        // (76800 B). Total = 188800; the setup-allocation-only model
        // undercharged this frame at 137600.
        assert_eq!(jpeg_scratch_bytes(800, &[(1, 2), (2, 2)]), 188_800);
    }

    #[test]
    fn round55_extended_xmp_charge_resets_after_assembly() {
        // zune clears `extended_xmp_segments` on every completed
        // reassembly, retaining only the reassembled Vec (+ guid): the
        // prescan charge must reset per assembly (peak = old assembled
        // + pending + new result), not accumulate 2x per segment.
        fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = vec![0xFF, marker];
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
            out
        }
        fn ext_seg(guid: u8, total: u32, offset: u32, data: &[u8]) -> Vec<u8> {
            let mut p = b"http://ns.adobe.com/xmp/extension/\0".to_vec();
            p.extend_from_slice(&[guid; 32]);
            p.extend_from_slice(&total.to_be_bytes());
            p.extend_from_slice(&offset.to_be_bytes());
            p.extend_from_slice(data);
            seg(0xE1, &p)
        }
        fn header_with(exts: Vec<Vec<u8>>) -> Vec<u8> {
            let mut jpg = vec![0xFF, 0xD8];
            for e in exts {
                jpg.extend(e);
            }
            // SOF0 800x800, 1 component; SOS; one entropy byte; EOI.
            jpg.extend(seg(0xC0, &[8u8, 0x03, 0x20, 0x03, 0x20, 1, 1, 0x11, 0]));
            jpg.extend(seg(0xDA, &[1u8, 1, 0, 0, 0, 0]));
            jpg.extend_from_slice(&[0x11, 0xFF, 0xD9]);
            jpg
        }
        // Two complete single-segment assemblies (after-prefix 50 and
        // 46; data 10 and 6): assembly 1 peaks at 0+50+10=60 and resets
        // to assembled 10+32; assembly 2 peaks at 42+46+6=94. Final
        // charge = peak 94 (+ 2 entries at capacity-bound overhead).
        // The old cumulative model charged 2*50 + 2*46 = 192.
        let jpg = header_with(vec![
            ext_seg(b'g', 10, 0, b"0123456789"),
            ext_seg(b'h', 6, 0, b"abcdef"),
        ]);
        let info = jpeg_prescan(&mut Cursor::new(&jpg), 0);
        assert_eq!(info.dims, Some((800, 800)));
        assert_eq!(
            info.header_metadata_bytes,
            94 + 2 * PNG_ENTRY_OVERHEAD_BYTES,
            "second assembly resets the pending charge to its own peak"
        );
        // Incomplete-then-complete: seg1 (offset 0, 4 of 10 bytes) stays
        // pending after its attempt; seg2 (offset 4, 6 bytes) completes
        // it. Peak = 0 + (44+46) + 10 = 100 (+ 2 entry overheads).
        let jpg = header_with(vec![
            ext_seg(b'g', 10, 0, b"abcd"),
            ext_seg(b'g', 10, 4, b"123456"),
        ]);
        let info = jpeg_prescan(&mut Cursor::new(&jpg), 0);
        assert_eq!(info.dims, Some((800, 800)));
        assert_eq!(
            info.header_metadata_bytes,
            100 + 2 * PNG_ENTRY_OVERHEAD_BYTES,
            "completed two-segment assembly charges segments+result once"
        );
    }

    #[test]
    fn png_with_large_valid_iccp_still_decodes() {
        // A ~600 KiB (incompressible) ICC profile charged at
        // compressed*1032 exceeded the whole decode budget before; at its
        // actual decompressed size a tiny image decodes fine.
        use image::ImageEncoder as _;
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([10, 20, 30]));
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(img.as_raw(), 8, 8, image::ExtendedColorType::Rgb8)
            .unwrap();
        let profile = lcg_bytes(600_000);
        let mut iccp_data = b"ICC\0".to_vec();
        iccp_data.push(0);
        iccp_data.extend_from_slice(&zlib_compress(&profile));
        let chunk = png_chunk(b"iCCP", &iccp_data);
        // Splice after the IHDR chunk (8 sig + 4 len + 4 type + 13 data + 4 crc).
        let at = 33;
        png.splice(at..at, chunk);
        assert_eq!(inspect_display_dimensions_from_bytes(&png), Some((8, 8)));
        let decoded = decode_photo_bytes_for_wgpu(&png, 8192).unwrap();
        assert_eq!((decoded.width, decoded.height), (8, 8));
    }

    #[test]
    fn resize_intermediate_is_charged_before_decode() {
        // 16384x16384 L8 (256 MiB retained) shrinking to 8192x8192: the
        // two-pass resize intermediate alone is 16384*8192*16 = 2 GiB.
        assert!(post_decode_peak_over(
            256 * 1024 * 1024,
            (16384, 16384),
            (8192, 8192),
            Orientation::NoTransforms,
            image::ColorType::L8,
        ));
        assert_eq!(planned_fit_dims(16384, 16384, 8192, 8192), (8192, 8192));
        assert_eq!(planned_fit_dims(100, 50, 8192, 8192), (100, 50));
        // An ordinary shrink fits comfortably.
        assert!(!post_decode_peak_over(
            72_000_000,
            (6000, 4000),
            (2048, 1365),
            Orientation::NoTransforms,
            image::ColorType::Rgb8,
        ));
    }

    #[test]
    fn tga_expansion_bound_copies_only_colormapped_and_rgb5x1() {
        fn tga_header(
            image_type: u8,
            map_type: u8,
            map_entry: u8,
            w: u16,
            h: u16,
            depth: u8,
        ) -> Vec<u8> {
            let mut b = vec![0u8; 18];
            b[1] = map_type;
            b[2] = image_type;
            b[7] = map_entry;
            b[12..14].copy_from_slice(&w.to_le_bytes());
            b[14..16].copy_from_slice(&h.to_le_bytes());
            b[16] = depth;
            b
        }
        // Colour-mapped 8-bit indices: raw copy 100*50*1.
        let hdr = tga_header(1, 1, 24, 100, 50, 8);
        assert_eq!(tga_expansion_bound(&mut Cursor::new(&hdr), 0), 100 * 50);
        // 15-bit true-colour: raw copy 100*50*2.
        let hdr = tga_header(2, 0, 0, 100, 50, 16);
        assert_eq!(tga_expansion_bound(&mut Cursor::new(&hdr), 0), 100 * 50 * 2);
        // Colour map retained alongside the copy: 256 entries x 3 B
        // (24-bit entries) charged at 3 * 2^k (retained length 768 ->
        // pow2 capacity 1024 -> charge 3072) on top of the 100*50 raw
        // copy — the envelope covering the raw map Vec plus the
        // expanded Vec's growth transient (see `tga_expansion_bound`).
        let mut hdr = tga_header(1, 1, 24, 100, 50, 8);
        hdr[5..7].copy_from_slice(&256u16.to_le_bytes());
        assert_eq!(
            tga_expansion_bound(&mut Cursor::new(&hdr), 0),
            100 * 50 + 3 * png_capacity_bound(256 * 3)
        );
        // 15-bit entries retain the vendored decoder's 3 B/entry
        // pre-expansion (not the raw ceil(15/8) = 2 B/entry), charged
        // the same 3 * 2^k envelope (raw Vec + growth transient).
        let mut hdr = tga_header(1, 1, 15, 100, 50, 8);
        hdr[5..7].copy_from_slice(&256u16.to_le_bytes());
        assert_eq!(
            tga_expansion_bound(&mut Cursor::new(&hdr), 0),
            100 * 50 + 3 * png_capacity_bound(256 * 3)
        );
        // Non-colour-mapped Rgb5x1 (true-colour type 2, 16-bit) that
        // merely DECLARES a colour map (`map_type == 1`): the vendored
        // decoder never consumes/retains a map for a non-colour-mapped
        // image, so only the raw expansion copy is charged — no map
        // bytes on top.
        let mut hdr = tga_header(2, 1, 24, 100, 50, 16);
        hdr[5..7].copy_from_slice(&256u16.to_le_bytes());
        assert_eq!(
            tga_expansion_bound(&mut Cursor::new(&hdr), 0),
            100 * 50 * 2,
            "non-colour-mapped Rgb5x1 must not charge the declared map"
        );
        // 24-bit true-colour reads straight into the output: no copy.
        let hdr = tga_header(2, 0, 0, 100, 50, 24);
        assert_eq!(tga_expansion_bound(&mut Cursor::new(&hdr), 0), 0);
        // Unknown / zero image types mirror the vendored decoder's
        // grayscale mapping: type 0 and unknown bytes with a grayscale
        // tuple are plausible TGAs (hint purposes), a colour tuple
        // under an unknown type is not.
        for image_type in [0u8, 99] {
            let hdr = tga_header(image_type, 0, 0, 100, 50, 8);
            assert!(
                parse_tga_header(&mut Cursor::new(&hdr), 0).is_some(),
                "type {image_type} grayscale shape accepted like the vendored decoder"
            );
            let hdr = tga_header(image_type, 0, 0, 100, 50, 24);
            assert!(
                parse_tga_header(&mut Cursor::new(&hdr), 0).is_none(),
                "type {image_type} colour shape rejected (is_color = false)"
            );
        }
        let mut hdr = tga_header(0, 0, 0, 100, 50, 16);
        hdr[17] = 8; // attrib 8, other 8: LA-shaped grayscale tuple
        assert!(parse_tga_header(&mut Cursor::new(&hdr), 0).is_some());
    }

    #[test]
    fn valid_tga_inspects_and_decodes_via_format_hint() {
        // TGA has no magic bytes: guessing alone left every valid TGA
        // Unsupported. A minimal uncompressed true-colour 24-bit TGA
        // (2x2, BGR rows bottom-up) must inspect and decode through
        // the explicit hint.
        let mut tga = vec![0u8; 18];
        tga[2] = 2; // uncompressed true-colour
        tga[12..14].copy_from_slice(&2u16.to_le_bytes());
        tga[14..16].copy_from_slice(&2u16.to_le_bytes());
        tga[16] = 24;
        tga.extend_from_slice(&[10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120]);
        assert_eq!(inspect_display_dimensions_from_bytes(&tga), Some((2, 2)));
        let decoded = decode_photo_bytes_for_wgpu(&tga, 8192).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 2));
        // A header that does not parse as TGA stays undecodable.
        let mut bogus = tga.clone();
        bogus[2] = 99;
        assert_eq!(inspect_display_dimensions_from_bytes(&bogus), None);
        assert!(decode_photo_bytes_for_wgpu(&bogus, 8192).is_err());
    }

    #[test]
    fn jpeg_prescan_reads_sof2_sampling_and_app_metadata() {
        fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = vec![0xFF, marker];
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
            out
        }
        let mut jpeg = vec![0xFF, 0xD8];
        let mut app1 = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        app1.extend_from_slice(&vec![b'x'; 1000]);
        jpeg.extend(seg(0xE1, &app1));
        let mut app2 = b"ICC_PROFILE\0".to_vec();
        app2.extend_from_slice(&[1, 1]);
        app2.extend_from_slice(&vec![b'y'; 2000]);
        jpeg.extend(seg(0xE2, &app2));
        let mut app13 = b"Photoshop 3.0\0".to_vec();
        app13.extend_from_slice(&vec![b'z'; 500]);
        jpeg.extend(seg(0xED, &app13));
        // SOF2, 800x800, 4:2:0 (Y 2x2, Cb/Cr 1x1).
        let mut sof = vec![
            8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
        ];
        jpeg.extend(seg(0xC2, &sof));
        sof.clear();
        jpeg.extend(seg(0xDA, &[3u8, 1, 0, 2, 0, 3, 0, 0, 0, 0])); // SOS ends the walk
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        let info = jpeg_prescan(&mut Cursor::new(&jpeg), 0);
        assert_eq!(info.dims, Some((800, 800)));
        // Y: 100x100 blocks; Cb/Cr: 50x50 each -> 15000 blocks * 128 B.
        assert_eq!(info.coeff_bytes, 15_000 * 128);
        // APP1 XMP copy 1000 B + APP2 ICC copy 2000 B + APP13 IPTC copy
        // 500 B + one capacity-bound ICC entry overhead (112 B).
        assert_eq!(info.header_metadata_bytes, 3500 + PNG_ENTRY_OVERHEAD_BYTES);
        // Baseline SOF0 with a FULL first scan (SOS Ns=3 = frame
        // components) charges no coefficients.
        let mut baseline = jpeg.clone();
        let pos = baseline.windows(2).position(|w| w == [0xFF, 0xC2]).unwrap();
        baseline[pos + 1] = 0xC0;
        let sos = baseline.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
        baseline[sos + 4] = 3; // SOS Ns at payload start (after FF DA + len)
        let info = jpeg_prescan(&mut Cursor::new(&baseline), 0);
        assert_eq!(info.dims, Some((800, 800)));
        assert_eq!(info.coeff_bytes, 0);
        // Baseline SOF0 whose FIRST scan carries fewer components (Ns=1):
        // zune retains full-frame coefficient vectors, charged like SOF2.
        let mut partial = baseline.clone();
        partial[sos + 4] = 1;
        // Shrink the SOS segment to the Ns=1 form (Ls = 6 + 2*1 = 8):
        // drop the last 4 payload bytes and fix the length field.
        partial.drain(sos + 10..sos + 14);
        partial[sos + 2..sos + 4].copy_from_slice(&8u16.to_be_bytes());
        let info = jpeg_prescan(&mut Cursor::new(&partial), 0);
        assert_eq!(info.dims, Some((800, 800)));
        assert_eq!(info.coeff_bytes, 15_000 * 128);
        // Junk bytes + FF fill before the SOF2 segment: the byte-scan
        // resync still finds SOF2 (a length-walk from the junk byte landed
        // past it, missing dims/coeffs entirely).
        let mut junky = vec![0xFF, 0xD8, 0x42, 0xFF, 0xFF, 0xFF];
        junky.extend(seg(
            0xC2,
            &[
                8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
            ],
        ));
        junky.extend(seg(0xDA, &[3u8, 1, 0, 2, 0, 3, 0, 0, 0, 0]));
        let info = jpeg_prescan(&mut Cursor::new(&junky), 0);
        assert_eq!(info.dims, Some((800, 800)));
        assert_eq!(info.coeff_bytes, 15_000 * 128);
        // A fake SOF3 segment before the real SOF2 must not shadow its
        // dims/coeffs (zune records a frame only from SOF0/1/2).
        let mut fake = vec![0xFF, 0xD8];
        fake.extend(seg(0xC3, &[8u8, 0x00, 0x0A, 0x00, 0x0A, 1, 1, 0x11, 0]));
        fake.extend(seg(
            0xC2,
            &[
                8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
            ],
        ));
        fake.extend(seg(0xDA, &[3u8, 1, 0, 2, 0, 3, 0, 0, 0, 0]));
        let info = jpeg_prescan(&mut Cursor::new(&fake), 0);
        assert_eq!(info.dims, Some((800, 800)));
        assert_eq!(info.coeff_bytes, 15_000 * 128);
    }

    #[test]
    fn jpeg_prescan_counts_inter_scan_app_segments() {
        // zune parses markers BETWEEN scans (progressive spectral
        // selection, baseline restart via advance_to_next_sos) and
        // push-accumulates APP copies into never-cleared info Vecs: an
        // APP2 ICC segment after the first SOS is retained exactly like
        // a header one, so the prescan must walk inter-scan segments
        // (skipping entropy data incl. FF00-stuffed bytes and RSTn)
        // instead of stopping at the first SOS.
        fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = vec![0xFF, marker];
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
            out
        }
        fn sof(marker: u8) -> Vec<u8> {
            seg(
                marker,
                &[
                    8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
                ],
            )
        }
        fn app2_icc(n: usize) -> Vec<u8> {
            let mut p = b"ICC_PROFILE\0".to_vec();
            p.extend_from_slice(&[1, 1]);
            p.extend_from_slice(&vec![b'y'; n]);
            seg(0xE2, &p)
        }
        // Entropy bytes: plain data, an FF00-stuffed byte, an RST3.
        let entropy: [u8; 6] = [0x11, 0xFF, 0x00, 0x22, 0xFF, 0xD3];
        // Progressive: APP2 ICC (500 B copy) after scan 1, APP1
        // Extended-XMP (300 B after-prefix) after scan 2, then EOI. The
        // inter-scan segment is never reassembled (zune only attempts
        // reassembly in its header loop), so it charges once as pending
        // — not twice.
        let mut prog = vec![0xFF, 0xD8];
        prog.extend(sof(0xC2));
        prog.extend(seg(0xDA, &[1u8, 1, 0, 0, 0, 0]));
        prog.extend_from_slice(&entropy);
        prog.extend(app2_icc(500));
        prog.extend(seg(0xDA, &[1u8, 1, 0, 0, 0, 0]));
        prog.extend_from_slice(&entropy);
        let mut ext = b"http://ns.adobe.com/xmp/extension/\0".to_vec();
        ext.extend_from_slice(&vec![b'x'; 300]);
        prog.extend(seg(0xE1, &ext));
        prog.extend_from_slice(&[0xFF, 0xD9]);
        let info = jpeg_prescan(&mut Cursor::new(&prog), 0);
        assert_eq!(info.dims, Some((800, 800)));
        // One ICC entry + one Extended-XMP entry: capacity-bound
        // per-entry overhead (112 B each) on top of the copies.
        assert_eq!(
            info.header_metadata_bytes,
            500 + 300 + 2 * PNG_ENTRY_OVERHEAD_BYTES
        );
        // Baseline: same walk after its single SOS (advance_to_next_sos
        // restart): the inter-scan APP2 is counted too.
        let mut base = vec![0xFF, 0xD8];
        base.extend(sof(0xC0));
        base.extend(seg(0xDA, &[3u8, 1, 0, 2, 0, 3, 0, 0, 0, 0]));
        base.extend_from_slice(&entropy);
        base.extend(app2_icc(700));
        base.extend_from_slice(&[0xFF, 0xD9]);
        let info = jpeg_prescan(&mut Cursor::new(&base), 0);
        assert_eq!(info.dims, Some((800, 800)));
        assert_eq!(info.coeff_bytes, 0);
        assert_eq!(info.header_metadata_bytes, 700 + PNG_ENTRY_OVERHEAD_BYTES);
    }

    #[test]
    fn jpeg_prescan_segment_run_budget_is_by_bytes_and_scan_caps_gate_dims() {
        fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = vec![0xFF, marker];
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
            out
        }
        fn sof(marker: u8) -> Vec<u8> {
            seg(
                marker,
                &[
                    8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
                ],
            )
        }
        fn app2_icc(n: usize) -> Vec<u8> {
            let mut p = b"ICC_PROFILE\0".to_vec();
            p.extend_from_slice(&[1, 1]);
            p.extend_from_slice(&vec![b'y'; n]);
            seg(0xE2, &p)
        }
        let sos = seg(0xDA, &[1u8, 1, 0, 0, 0, 0]);
        // Entropy prefix that the scan skip walks to the next marker.
        let entropy: [u8; 3] = [0x11, 0x22, 0x33];

        // An ICC run of 300 segments in the header run: zune's header
        // loop is unlimited in segment count within the input bytes,
        // so the prescan byte budget retains all 300 copies instead
        // of failing the metadata charge closed at a segment cap.
        let mut many_icc = vec![0xFF, 0xD8];
        for _ in 0..300 {
            many_icc.extend(app2_icc(10));
        }
        many_icc.extend(sof(0xC2));
        many_icc.extend(sos.clone());
        many_icc.extend_from_slice(&entropy);
        many_icc.extend_from_slice(&[0xFF, 0xD9]);
        let info = jpeg_prescan(&mut Cursor::new(&many_icc), 0);
        assert_eq!(info.dims, Some((800, 800)));
        assert!(
            info.header_metadata_bytes > 0 && info.header_metadata_bytes < MAX_DECODE_BYTES,
            "300 ICC copies retained by bytes, not failed closed: {}",
            info.header_metadata_bytes
        );

        // Inter-scan cap: 64 markers between scans is zune's limit —
        // 64 APP2 segments still answer dims, 65 do not.
        for (count, expect_dims) in [(64usize, true), (65usize, false)] {
            let mut jpg = vec![0xFF, 0xD8];
            jpg.extend(sof(0xC0));
            jpg.extend(sos.clone());
            jpg.extend_from_slice(&entropy);
            for _ in 0..count {
                jpg.extend(app2_icc(10));
            }
            jpg.extend(sos.clone());
            jpg.extend_from_slice(&entropy);
            jpg.extend_from_slice(&[0xFF, 0xD9]);
            let info = jpeg_prescan(&mut Cursor::new(&jpg), 0);
            assert_eq!(
                info.dims.is_some(),
                expect_dims,
                "{count} inter-scan markers -> dims trusted = {expect_dims}"
            );
        }

        // Scan cap: 100 progressive scans answer dims, 101 do not
        // (zune's `max_scans` default).
        for (scans, expect_dims) in [(100usize, true), (101usize, false)] {
            let mut jpg = vec![0xFF, 0xD8];
            jpg.extend(sof(0xC2));
            for _ in 0..scans {
                jpg.extend(sos.clone());
                jpg.extend_from_slice(&entropy);
            }
            jpg.extend_from_slice(&[0xFF, 0xD9]);
            let info = jpeg_prescan(&mut Cursor::new(&jpg), 0);
            assert_eq!(
                info.dims.is_some(),
                expect_dims,
                "{scans} scans -> dims trusted = {expect_dims}"
            );
        }

        // SOF-type awareness, both caps the other way:
        // - 101 BASELINE scans still answer dims (the baseline loop
        //   has no scan-count cap).
        // - 65 inter-scan markers in a PROGRESSIVE frame still
        //   answer dims (`advance_to_next_sos` is baseline-only).
        let mut jpg = vec![0xFF, 0xD8];
        jpg.extend(sof(0xC0));
        for _ in 0..101 {
            jpg.extend(sos.clone());
            jpg.extend_from_slice(&entropy);
        }
        jpg.extend_from_slice(&[0xFF, 0xD9]);
        let info = jpeg_prescan(&mut Cursor::new(&jpg), 0);
        assert_eq!(
            info.dims,
            Some((800, 800)),
            "101 baseline scans answer dims"
        );

        let mut jpg = vec![0xFF, 0xD8];
        jpg.extend(sof(0xC2));
        jpg.extend(sos.clone());
        jpg.extend_from_slice(&entropy);
        for _ in 0..65 {
            jpg.extend(app2_icc(10));
        }
        jpg.extend(sos.clone());
        jpg.extend_from_slice(&entropy);
        jpg.extend_from_slice(&[0xFF, 0xD9]);
        let info = jpeg_prescan(&mut Cursor::new(&jpg), 0);
        assert_eq!(
            info.dims,
            Some((800, 800)),
            "65 progressive inter-scan markers answer dims"
        );
    }

    #[test]
    fn jpeg_prescan_rejects_dc_huffman_symbols_over_15() {
        fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = vec![0xFF, marker];
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
            out
        }
        fn sof() -> Vec<u8> {
            seg(
                0xC0,
                &[
                    8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
                ],
            )
        }
        // DHT with one length-1 code: counts[0]=1, one symbol.
        fn dht(ht_info: u8, symbol: u8) -> Vec<u8> {
            let mut p = vec![ht_info, 1];
            p.extend_from_slice(&[0u8; 15]);
            p.push(symbol);
            seg(0xC4, &p)
        }
        let sos = seg(0xDA, &[1u8, 1, 0, 0, 0, 0]);
        for (ht_info, symbol, expect_dims, label) in [
            (0x00u8, 15u8, true, "DC symbol 15"),
            (0x00, 16, false, "DC symbol 16"),
            (0x10, 16, true, "AC symbol 16"),
            (0x10, 255, true, "AC symbol 255"),
        ] {
            let mut jpg = vec![0xFF, 0xD8];
            jpg.extend(sof());
            jpg.extend(dht(ht_info, symbol));
            jpg.extend(sos.clone());
            jpg.extend_from_slice(&[0x11, 0x22, 0x33]);
            jpg.extend_from_slice(&[0xFF, 0xD9]);
            let info = jpeg_prescan(&mut Cursor::new(&jpg), 0);
            assert_eq!(
                info.dims.is_some(),
                expect_dims,
                "{label} -> dims trusted = {expect_dims}"
            );
        }
    }

    #[test]
    fn jpeg_prescan_charges_overwritten_singleton_app_kinds_by_latest_plus_transient() {
        // APP1 Exif/XMP, APP2 MPF and APP13 IPTC are overwritten
        // `Option<Vec<u8>>` singletons in zune: only the latest copy is
        // retained, plus the old+new transient peak during assignment.
        // Repeated segments of these kinds must NOT sum cumulatively
        // (the old model inflated the charge unboundedly and falsely
        // rejected near-cap JPEGs via the header-metadata verdicts,
        // including the >64 MiB inspect shortcut, all of which consume
        // this same `header_metadata_bytes`).
        fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = vec![0xFF, marker];
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
            out
        }
        fn prefixed(prefix: &[u8], n: usize) -> Vec<u8> {
            let mut p = prefix.to_vec();
            p.extend_from_slice(&vec![b'x'; n]);
            p
        }
        let mut jpeg = vec![0xFF, 0xD8];
        // Exif copies 1000, 1000, 300.
        for n in [1000usize, 1000, 300] {
            jpeg.extend(seg(0xE1, &prefixed(b"Exif\0\0", n)));
        }
        // Standard XMP copies 400, 200.
        for n in [400usize, 200] {
            jpeg.extend(seg(0xE1, &prefixed(b"http://ns.adobe.com/xap/1.0/\0", n)));
        }
        // MPF copies 300, 300.
        for n in [300usize, 300] {
            jpeg.extend(seg(0xE2, &prefixed(b"MPF\0", n)));
        }
        // IPTC copies 700, 700, 700.
        for _ in 0..3 {
            jpeg.extend(seg(0xED, &prefixed(b"Photoshop 3.0\0", 700)));
        }
        jpeg.extend(seg(
            0xC2,
            &[
                8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
            ],
        ));
        jpeg.extend(seg(0xDA, &[3u8, 1, 0, 2, 0, 3, 0, 0, 0, 0]));
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        let info = jpeg_prescan(&mut Cursor::new(&jpeg), 0);
        assert_eq!(info.dims, Some((800, 800)));
        // Per kind (latest + transient peak):
        // - Exif: max(1000, 1000+1000, 1000+300) = 2000 (latest is 300,
        //   but the 1000+1000 transient peak is retained in the charge)
        // - XMP: max(400, 400+200) = 600
        // - MPF: max(300, 300+300) = 600
        // - IPTC: max(700, 700+700, 700+700) = 1400
        // No push-accumulated kinds present, so no entry overhead. The
        // old cumulative model charged 2300+600+600+2100 = 5600; the
        // overwritten model charges 4600.
        assert_eq!(info.header_metadata_bytes, 2000 + 600 + 600 + 1400);
    }

    #[test]
    fn jpeg_prescan_rejects_zune_refused_segment_params() {
        fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = vec![0xFF, marker];
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
            out
        }
        fn base(extra: &[u8], sos_params: [u8; 3]) -> Vec<u8> {
            let mut jpeg = vec![0xFF, 0xD8];
            jpeg.extend(seg(
                0xC2,
                &[
                    8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
                ],
            ));
            jpeg.extend_from_slice(extra);
            jpeg.extend(seg(
                0xDA,
                &[1u8, 1, 0, sos_params[0], sos_params[1], sos_params[2]],
            ));
            jpeg.extend_from_slice(&[0x11, 0xFF, 0xD9]);
            jpeg
        }
        let dims = |jpeg: &[u8]| jpeg_prescan(&mut Cursor::new(jpeg), 0).dims;
        let ok = Some((800, 800));
        // SOS scan parameters: Ss/Se <= 63, Ah/Al <= 13 (zune SOS setup).
        for (params, label) in [
            ([64u8, 0, 0], "Ss>63"),
            ([0, 64, 0], "Se>63"),
            ([0, 0, 0xE0], "Ah>13"),
            ([0, 0, 0x0E], "Al>13"),
        ] {
            assert_eq!(dims(&base(&[], params)), None, "SOS {label} rejected");
        }
        assert_eq!(dims(&base(&[], [63, 63, 0xDD])), ok, "SOS bounds pass");
        // DRI: segment length must be exactly 4.
        assert_eq!(
            dims(&base(&seg(0xDD, &[0, 1, 2]), [0, 0, 0])),
            None,
            "DRI len 5 rejected"
        );
        assert_eq!(dims(&base(&seg(0xDD, &[0, 1]), [0, 0, 0])), ok, "DRI len 4");
        // DHT: class <= 1, index <= 3, symbol sum <= 256.
        let dht = |info: u8, counts: [u8; 16], symbols: &[u8]| {
            let mut p = vec![info];
            p.extend_from_slice(&counts);
            p.extend_from_slice(symbols);
            seg(0xC4, &p)
        };
        let mut one = [0u8; 16];
        one[0] = 1;
        assert_eq!(
            dims(&base(&dht(0x20, one, &[7]), [0, 0, 0])),
            None,
            "DHT class 2"
        );
        assert_eq!(
            dims(&base(&dht(0x04, one, &[7]), [0, 0, 0])),
            None,
            "DHT index 4"
        );
        let mut big = [0u8; 16];
        big[0] = 255;
        big[1] = 2;
        assert_eq!(
            dims(&base(&dht(0x00, big, &vec![0u8; 257]), [0, 0, 0])),
            None,
            "DHT symbol sum 257"
        );
        assert_eq!(
            dims(&base(&dht(0x00, one, &[7]), [0, 0, 0])),
            ok,
            "valid DHT"
        );
        // DQT: precision must be 0 or 1 (with the table fitting).
        let mut qt2 = vec![0x20u8];
        qt2.extend_from_slice(&vec![1u8; 192]);
        assert_eq!(
            dims(&base(&seg(0xDB, &qt2), [0, 0, 0])),
            None,
            "DQT precision 2"
        );
        let mut qt0 = vec![0x00u8];
        qt0.extend_from_slice(&vec![1u8; 64]);
        assert_eq!(dims(&base(&seg(0xDB, &qt0), [0, 0, 0])), ok, "valid DQT");
        // APP14 Adobe: transform <= 2 at payload offset 11, the only
        // byte zune reads (the spec transform byte at offset 12 is
        // never inspected by zune, so >2 there is zune-valid).
        let mut app14 = b"Adobe\0".to_vec();
        app14.extend_from_slice(&[0u8; 5]);
        app14.push(3);
        assert_eq!(
            dims(&base(&seg(0xEE, &app14), [0, 0, 0])),
            None,
            "APP14 transform@11"
        );
        let mut app14 = b"Adobe\0".to_vec();
        app14.extend_from_slice(&[0u8; 6]);
        app14.push(3);
        assert_eq!(
            dims(&base(&seg(0xEE, &app14), [0, 0, 0])),
            ok,
            "APP14 transform@12 >2 is zune-valid (zune reads offset 11 only)"
        );
        let mut app14 = b"Adobe\0".to_vec();
        app14.extend_from_slice(&[0u8; 6]);
        app14.push(1);
        assert_eq!(
            dims(&base(&seg(0xEE, &app14), [0, 0, 0])),
            ok,
            "valid APP14"
        );
        // ExtXMP with EXACTLY the 35-byte prefix: zune's strict `>`
        // falls through to unknown-APP1 (no entry, no rejection);
        // longer-but-truncated (< prefix+40) still rejects.
        let ext_prefix = b"http://ns.adobe.com/xmp/extension/\0";
        assert_eq!(
            dims(&base(&seg(0xE1, ext_prefix), [0, 0, 0])),
            ok,
            "exact ExtXMP prefix is unknown APP1, not a rejection"
        );
        let mut truncated = ext_prefix.to_vec();
        truncated.extend_from_slice(&[0u8; 10]);
        assert_eq!(
            dims(&base(&seg(0xE1, &truncated), [0, 0, 0])),
            None,
            "truncated ExtXMP header rejects"
        );
    }

    #[test]
    fn jpeg_prescan_advance_next_sos_skips_other_markers_by_length() {
        fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = vec![0xFF, marker];
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
            out
        }
        // 1-component SOF (800x800), SOS, entropy prefix.
        fn sof(marker: u8) -> Vec<u8> {
            seg(marker, &[8u8, 0x03, 0x20, 0x03, 0x20, 1, 1, 0x11, 0])
        }
        fn app2() -> Vec<u8> {
            let mut p = b"ICC_PROFILE\0".to_vec();
            p.extend_from_slice(&[1, 1]);
            p.extend_from_slice(&[b'y'; 4]);
            seg(0xE2, &p)
        }
        let sos = seg(0xDA, &[1u8, 1, 0, 0, 0, 0]);
        let dac = seg(0xCC, &[1, 2, 3, 4]);
        let dnl = seg(0xDC, &[0, 16]);
        // Unknown marker (0xF0) with seg_len 1 (< 2): no payload.
        let short_unknown = vec![0xFFu8, 0xF0, 0x00, 0x01];
        let build = |sof_marker: u8, inter: &[Vec<u8>]| {
            let mut jpg = vec![0xFF, 0xD8];
            jpg.extend(sof(sof_marker));
            jpg.extend(sos.clone());
            jpg.extend_from_slice(&[0x11, 0x22]);
            for part in inter {
                jpg.extend(part);
            }
            jpg.extend(sos.clone());
            jpg.extend_from_slice(&[0x11, 0xFF, 0xD9]);
            jpg
        };
        // Baseline `advance_to_next_sos`: after the APP2 setup marker,
        // DAC/DNL/duplicate-SOF length-skip and a short unknown
        // marker resyncs into the next SOS — dims survive.
        let info = jpeg_prescan(
            &mut Cursor::new(&build(
                0xC0,
                &[
                    app2(),
                    dac.clone(),
                    dnl.clone(),
                    sof(0xC0),
                    short_unknown.clone(),
                ],
            )),
            0,
        );
        assert_eq!(
            info.dims,
            Some((800, 800)),
            "advance-subsequent other markers skip by length / resync"
        );
        // DAC as the FIRST inter-scan marker: parsed (and rejected)
        // on the baseline first-marker path — dims must not answer.
        let info = jpeg_prescan(&mut Cursor::new(&build(0xC0, &[dac.clone(), app2()])), 0);
        assert_eq!(info.dims, None, "first-position DAC rejects");
        // Duplicate SOF as the first inter-scan marker: two-SOF error.
        let info = jpeg_prescan(&mut Cursor::new(&build(0xC0, &[sof(0xC0), app2()])), 0);
        assert_eq!(info.dims, None, "first-position duplicate SOF rejects");
        // Progressive: markers always parse, so even a subsequent DAC
        // (after APP2) rejects — advance_to_next_sos is baseline-only.
        let info = jpeg_prescan(
            &mut Cursor::new(&build(0xC2, &[app2(), dac.clone(), dnl])),
            0,
        );
        assert_eq!(info.dims, None, "progressive subsequent DAC rejects");
        let _ = short_unknown;
    }

    #[test]
    fn jpeg_prescan_records_only_post_sof_app14() {
        fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = vec![0xFF, marker];
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
            out
        }
        // 1-component SOF0 (800x800), SOS with the single component.
        fn gray_sof() -> Vec<u8> {
            seg(0xC0, &[8u8, 0x03, 0x20, 0x03, 0x20, 1, 1, 0x11, 0])
        }
        fn app14(transform: u8) -> Vec<u8> {
            let mut p = b"Adobe\0".to_vec();
            p.extend_from_slice(&[0u8; 5]);
            p.push(transform);
            p.push(0);
            seg(0xEE, &p)
        }
        fn build(order: &[Vec<u8>]) -> Vec<u8> {
            let mut jpeg = vec![0xFF, 0xD8];
            for part in order {
                jpeg.extend_from_slice(part);
            }
            jpeg.extend(seg(0xDA, &[1u8, 1, 0, 0, 0, 0]));
            jpeg.extend_from_slice(&[0x11, 0xFF, 0xD9]);
            jpeg
        }
        // APP14 after the SOF: zune's APP14 arm overwrites the
        // 1-component Luma reset (CMYK for transform 0), so the frame
        // decodes to Rgb8 — flagged for the shortcut's 3 B/px model.
        let post = build(&[gray_sof(), app14(0)]);
        let info = jpeg_prescan(&mut Cursor::new(&post), 0);
        assert_eq!(info.dims, Some((800, 800)));
        assert_eq!(info.num_components, 1);
        assert!(info.app14_after_sof, "post-SOF APP14 recorded");
        // APP14 before the SOF: the SOF arm's Luma reset wins — no flag.
        let pre = build(&[app14(0), gray_sof()]);
        let info = jpeg_prescan(&mut Cursor::new(&pre), 0);
        assert_eq!(info.dims, Some((800, 800)));
        assert!(
            !info.app14_after_sof,
            "pre-SOF APP14 does not overwrite the Luma reset"
        );
        // No APP14 at all: plain grayscale.
        let plain = build(&[gray_sof()]);
        let info = jpeg_prescan(&mut Cursor::new(&plain), 0);
        assert!(!info.app14_after_sof);
        // Cross-boundary Adobe: a short declared APP14 segment (payload
        // "Ad") whose FOLLOWING input bytes complete "Adobe" — zune's
        // whole-stream peek sees the Adobe identifier (and rejects on
        // seg_len < 14), so no dims may be answered.
        let short_app14 = vec![0xFFu8, 0xEE, 0x00, 0x04, b'A', b'd'];
        let continuation = b"obe\0\x00\x00".to_vec();
        let crossed = build(&[short_app14, continuation, gray_sof()]);
        let info = jpeg_prescan(&mut Cursor::new(&crossed), 0);
        assert_eq!(info.dims, None, "cross-boundary Adobe APP14 rejects");
        assert!(!info.app14_after_sof);
    }

    #[test]
    fn jpeg_prescan_prefix_only_singletons_and_gainmap_remainder_charges() {
        fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = vec![0xFF, marker];
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
            out
        }
        fn prefixed(prefix: &[u8], n: usize) -> Vec<u8> {
            let mut p = prefix.to_vec();
            p.extend_from_slice(&vec![b'x'; n]);
            p
        }
        const XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
        const HDR: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0";
        let mut jpeg = vec![0xFF, 0xD8];
        // Exif 1000, prefix-only, Exif 300: peak must stay 1000+300.
        jpeg.extend(seg(0xE1, &prefixed(b"Exif\0\0", 1000)));
        jpeg.extend(seg(0xE1, b"Exif\0\0"));
        jpeg.extend(seg(0xE1, &prefixed(b"Exif\0\0", 300)));
        // XMP 400, prefix-only, XMP 200: peak 400+200.
        jpeg.extend(seg(0xE1, &prefixed(XMP, 400)));
        jpeg.extend(seg(0xE1, XMP));
        jpeg.extend(seg(0xE1, &prefixed(XMP, 200)));
        // MPF 300, prefix-only, MPF 300: peak 300+300.
        jpeg.extend(seg(0xE2, &prefixed(b"MPF\0", 300)));
        jpeg.extend(seg(0xE2, b"MPF\0"));
        jpeg.extend(seg(0xE2, &prefixed(b"MPF\0", 300)));
        // IPTC 700, prefix-only, IPTC 700: peak 700+700.
        jpeg.extend(seg(0xED, &prefixed(b"Photoshop 3.0\0", 700)));
        jpeg.extend(seg(0xED, b"Photoshop 3.0\0"));
        jpeg.extend(seg(0xED, &prefixed(b"Photoshop 3.0\0", 700)));
        // Gain-map: remainder 2 (no entry, no charge), remainder 4
        // (versions only: entry, no data charge), remainder 4+100
        // (entry + the FULL 104-byte remainder as data).
        jpeg.extend(seg(0xE2, &prefixed(HDR, 2)));
        jpeg.extend(seg(0xE2, &prefixed(HDR, 4)));
        jpeg.extend(seg(0xE2, &prefixed(HDR, 104)));
        jpeg.extend(seg(
            0xC2,
            &[
                8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
            ],
        ));
        jpeg.extend(seg(0xDA, &[3u8, 1, 0, 2, 0, 3, 0, 0, 0, 0]));
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        let info = jpeg_prescan(&mut Cursor::new(&jpeg), 0);
        assert_eq!(info.dims, Some((800, 800)));
        let gainmap_entries_charge = png_capacity_bound(2).saturating_mul(PNG_ENTRY_OVERHEAD_BYTES);
        assert_eq!(
            info.header_metadata_bytes,
            1300 + 600 + 600 + 1400 + 104 + gainmap_entries_charge,
            "prefix-only segments observe nothing; gain-map charges the full remainder for remainder>4"
        );
    }

    #[test]
    fn gif_prescan_charges_converter_staging_and_xmp_icc_extensions() {
        fn gif_with(left: u16, packed: u8) -> Vec<u8> {
            let mut gif = b"GIF89a".to_vec();
            gif.extend_from_slice(&100u16.to_le_bytes()); // canvas w
            gif.extend_from_slice(&100u16.to_le_bytes()); // canvas h
            gif.extend_from_slice(&[0, 0, 0]); // packed(0), bg, aspect
                                               // XMP application extension: id sub-block + 10 + 20 data bytes
                                               // (retained with a length byte per sub-block: 11+21 = 32).
            gif.extend_from_slice(&[0x21, 0xFF, 11]);
            gif.extend_from_slice(b"XMP DataXMP");
            gif.extend_from_slice(&[10]);
            gif.extend_from_slice(&[b'x'; 10]);
            gif.extend_from_slice(&[20]);
            gif.extend_from_slice(&[b'x'; 20]);
            gif.push(0);
            // ICC application extension: id sub-block + 30 data bytes.
            gif.extend_from_slice(&[0x21, 0xFF, 11]);
            gif.extend_from_slice(b"ICCRGBG1012");
            gif.extend_from_slice(&[30]);
            gif.extend_from_slice(&[b'y'; 30]);
            gif.push(0);
            // Image descriptor.
            gif.push(0x2C);
            gif.extend_from_slice(&left.to_le_bytes());
            gif.extend_from_slice(&0u16.to_le_bytes()); // top
            gif.extend_from_slice(&100u16.to_le_bytes()); // w
            gif.extend_from_slice(&100u16.to_le_bytes()); // h
            gif.push(packed);
            gif
        }
        // Direct non-interlaced: whole-frame indexed staging (1 B/px)
        // while RGBA is alive — no longer free.
        let gif = gif_with(0, 0);
        let (subframe, extension) =
            gif_subframe_retained_bytes(&mut Cursor::new(&gif), 0, Some(gif.len() as u64));
        assert_eq!(subframe, 100 * 100);
        // XMP length 32 + terminator byte = 33 charges the growth
        // TRANSIENT at the amortized-doubling worst-case capacity
        // (1.5 * 2*33 = 99); ICC length 30 charges 1.5 * 2*30 = 90.
        assert_eq!(extension, 99 + 90);
        // Direct interlaced: one indexed row only.
        let gif = gif_with(0, 0x40);
        let (subframe, extension) =
            gif_subframe_retained_bytes(&mut Cursor::new(&gif), 0, Some(gif.len() as u64));
        assert_eq!(subframe, 100);
        assert_eq!(extension, 99 + 90);
        // Non-direct non-interlaced: 4 B/px subframe + 1 B/px staging.
        let gif = gif_with(10, 0);
        let (subframe, _) =
            gif_subframe_retained_bytes(&mut Cursor::new(&gif), 0, Some(gif.len() as u64));
        assert_eq!(subframe, 100 * 100 * 4 + 100 * 100);
        // Non-direct interlaced: 4 B/px subframe + one indexed row.
        let gif = gif_with(10, 0x40);
        let (subframe, _) =
            gif_subframe_retained_bytes(&mut Cursor::new(&gif), 0, Some(gif.len() as u64));
        assert_eq!(subframe, 100 * 100 * 4 + 100);
    }

    #[test]
    fn gif_prescan_budget_exhaustion_fails_extension_charge_closed() {
        // ~1.1M tiny sub-blocks burn the prescan iteration budget
        // before any XMP/ICC extension is counted: the extension
        // charge must fail closed at u64::MAX (not the counted-so-far
        // bytes), so the inspect gate rejects before GifDecoder grows
        // its Vecs.
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&100u16.to_le_bytes());
        gif.extend_from_slice(&100u16.to_le_bytes());
        gif.extend_from_slice(&[0, 0, 0]);
        gif.extend_from_slice(&[0x21, 0x01]);
        for _ in 0..1_100_000 {
            gif.extend_from_slice(&[1, b'x']);
        }
        gif.push(0);
        let (subframe, extension) =
            gif_subframe_retained_bytes(&mut Cursor::new(&gif), 0, Some(gif.len() as u64));
        assert_eq!(subframe, MAX_DECODE_BYTES);
        assert_eq!(extension, u64::MAX);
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
    fn webp_simple_path_top_level_exif_never_convicts() {
        // VP8L-first (simple) file: the decoder never builds the chunk
        // map, so a top-level EXIF chunk is never materialized by
        // `orientation()` — an oversized one must not convict.
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&u32::MAX.to_le_bytes());
        v.extend_from_slice(b"WEBP");
        v.extend_from_slice(b"VP8L");
        v.extend_from_slice(&5u32.to_le_bytes());
        v.extend_from_slice(&[0x2f, 0, 0, 0, 0]);
        v.push(0); // pad to even
        v.extend_from_slice(b"EXIF");
        v.extend_from_slice(&(9 * 1024 * 1024u32).to_le_bytes());
        let mut cursor = Cursor::new(v);
        assert!(!webp_exif_chunk_over_limit(&mut cursor));
        assert_eq!(cursor.position(), 0);
        // VP8-first (simple lossy) is gated the same way.
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&u32::MAX.to_le_bytes());
        v.extend_from_slice(b"WEBP");
        v.extend_from_slice(b"VP8 ");
        v.extend_from_slice(&4u32.to_le_bytes());
        v.extend_from_slice(&[0u8; 4]);
        v.extend_from_slice(b"EXIF");
        v.extend_from_slice(&(9 * 1024 * 1024u32).to_le_bytes());
        let mut cursor = Cursor::new(v);
        assert!(!webp_exif_chunk_over_limit(&mut cursor));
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
    fn webp_prescan_reads_second_anmf_alph_at_registered_range_start() {
        // STATIC VP8X (alpha flag, no animation): the first ANMF
        // subchunk's payload start is where chunk-map registration reads
        // the second header SEQUENTIALLY — we plant a fake "ALPH" header
        // there — while the REGISTERED second-subchunk range starts after
        // the first subchunk's claimed payload. The ALPH info byte at the
        // registered range start is lossless (1); the byte at the
        // sequential read+8 is raw (0). (On the ANIMATED path this same
        // file-shape is consumed by `read_frame` from the real first
        // subchunk instead, and the registered ALPH never charges.)
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&u32::MAX.to_le_bytes());
        v.extend_from_slice(b"WEBP");
        // VP8X: alpha flag (static), canvas 10x10.
        v.extend_from_slice(b"VP8X");
        v.extend_from_slice(&10u32.to_le_bytes());
        v.push(0x10);
        v.extend_from_slice(&[0, 0, 0]);
        v.extend_from_slice(&9u32.to_le_bytes()[0..3]);
        v.extend_from_slice(&9u32.to_le_bytes()[0..3]);
        // ANMF payload: 16-byte frame header (frame 4x3) + subchunks.
        let mut anmf = Vec::new();
        anmf.extend_from_slice(&[0, 0, 0]); // x
        anmf.extend_from_slice(&[0, 0, 0]); // y
        anmf.extend_from_slice(&3u32.to_le_bytes()[0..3]); // w-1 = 3
        anmf.extend_from_slice(&2u32.to_le_bytes()[0..3]); // h-1 = 2
        anmf.extend_from_slice(&220u32.to_le_bytes()[0..3]); // duration
        anmf.push(0); // frame info
                      // Subchunk 1: JUNK size 4 (its payload start is the sequential
                      // second-header read position; the registered second-subchunk
                      // range starts 4 bytes later than the sequential header).
        anmf.extend_from_slice(b"JUNK");
        anmf.extend_from_slice(&4u32.to_le_bytes());
        // At that sequential position: a fake ALPH header whose info byte
        // (sequential +8) reads raw.
        anmf.extend_from_slice(b"ALPH");
        anmf.extend_from_slice(&4u32.to_le_bytes());
        anmf.push(0x00);
        anmf.extend_from_slice(&[0, 0, 0]);
        // Registered second payload (after subchunk 1's claimed 4 bytes):
        // info byte lossless.
        anmf.push(0x01);
        anmf.extend_from_slice(&[0, 0, 0]);
        v.extend_from_slice(b"ANMF");
        v.extend_from_slice(&(anmf.len() as u32).to_le_bytes());
        v.extend_from_slice(&anmf);
        // A top-level VP8 puts the static path on its VP8 branch, where
        // the registered ALPH (chunk-map fallback) is consumed.
        v.extend_from_slice(b"VP8 ");
        v.extend_from_slice(&4u32.to_le_bytes());
        v.extend_from_slice(&[0, 0, 0, 0]);
        let mut cursor = Cursor::new(v);
        let prescan = webp_prescan(&mut cursor);
        assert!(!prescan.animated);
        assert_eq!(prescan.frame_px, 12);
        assert!(
            prescan.alph_lossless,
            "ALPH byte must come from the registered range start"
        );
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
