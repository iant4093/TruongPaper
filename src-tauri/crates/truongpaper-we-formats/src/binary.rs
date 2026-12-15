//! `.pkg` archive index reader and `.tex` texture decoder (spec section 3.1).
//!
//! **String encodings differ** (pitfall #3): `.pkg` uses `i32`-length-prefixed strings without a
//! terminator ([`WeBinaryExt::read_string_i32_size`]); `.tex` uses null-terminated C strings
//! ([`WeBinaryExt::read_n_string`]).

use std::collections::HashMap;
use std::io::{Cursor, Error, ErrorKind, Read, Result as IoResult, Seek, SeekFrom};

fn invalid(msg: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidData, msg.into())
}

/// Upper bound for a single decompressed mipmap (1 GiB). Rejects hostile `decompressed_bytes_count`.
const MAX_MIPMAP_BYTES: usize = 1 << 30;
/// Hard cap for LZ4 decompression output (256 MiB).
const MAX_LZ4_DECOMPRESSED_BYTES: usize = 256 << 20;
/// Most images, and most mipmaps per image, one TEX may declare.
const MAX_TEX_IMAGES: usize = 64;
const MAX_TEX_MIPMAPS: usize = 32;
/// Most TEXS sprite frames one TEX may declare (and the per-frame charge
/// against the total payload budget: eight 4-byte fields per frame record).
const MAX_TEX_FRAMES: usize = 65_536;
const TEX_FRAME_BYTES: usize = 32;
/// Most decoded payload bytes (all images and mipmaps together) one TEX may hold (512 MiB).
const MAX_TEX_TOTAL_BYTES: usize = 512 << 20;
/// Largest accepted TEX dimension in pixels.
const MAX_TEX_DIMENSION: i32 = 16_384;

pub trait WeBinaryExt: Read + Seek {
    fn read_u32_le(&mut self) -> IoResult<u32> {
        let mut b = [0u8; 4];
        self.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn read_i32_le(&mut self) -> IoResult<i32> {
        let mut b = [0u8; 4];
        self.read_exact(&mut b)?;
        Ok(i32::from_le_bytes(b))
    }

    fn read_f32_le(&mut self) -> IoResult<f32> {
        let mut b = [0u8; 4];
        self.read_exact(&mut b)?;
        Ok(f32::from_le_bytes(b))
    }

    /// Used by `.pkg` files: `[i32 length][utf8 bytes]` (NO null terminator).
    fn read_string_i32_size(&mut self, max_len: usize) -> IoResult<String> {
        let len = self.read_i32_le()?;
        if len < 0 || (len as usize) > max_len {
            return Err(invalid(format!("Invalid i32 string length: {len}")));
        }
        let mut buf = vec![0u8; len as usize];
        self.read_exact(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    /// Used by `.tex` files: null-terminated ASCII/UTF-8 string (e.g. `"TEXV0005\0"`).
    /// Reads at most `max_len` bytes before the terminator; errors if no terminator was found.
    fn read_n_string(&mut self, max_len: usize) -> IoResult<String> {
        let mut buf = Vec::with_capacity(16);
        let mut byte = [0u8; 1];
        loop {
            self.read_exact(&mut byte)?;
            if byte[0] == 0 {
                break;
            }
            if buf.len() >= max_len {
                return Err(invalid(format!(
                    "Null-terminated string exceeds {max_len} bytes"
                )));
            }
            buf.push(byte[0]);
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }
}

impl<T: Read + Seek> WeBinaryExt for T {}

// ============================================================================
// 1. PKG Archive Reader (PKGV0001 .. PKGV0022+)
// ============================================================================

#[derive(Debug, Clone)]
pub struct PkgEntry {
    pub full_path: String,
    /// Absolute byte offset inside the `.pkg` file.
    pub offset: usize,
    pub length: usize,
}

#[derive(Debug)]
pub struct PkgArchive {
    pub magic: String,
    /// Keyed by lower-cased, `/`-separated virtual path.
    pub entries: HashMap<String, PkgEntry>,
}

/// Canonical `.pkg` index key: `/`-separated, lower-cased, with empty and `.`
/// segments collapsed — the same normalization VFS lookups apply to the requested
/// path, so `./a//b` in the archive and `a/b` from a caller meet at one key.
pub(crate) fn normalize_pkg_key(path: &str) -> String {
    path.replace('\\', "/")
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect::<Vec<_>>()
        .join("/")
        .to_lowercase()
}

pub fn parse_pkg_index<R: Read + Seek>(reader: &mut R) -> IoResult<PkgArchive> {
    let magic = reader.read_string_i32_size(32)?;
    if !magic.starts_with("PKGV") {
        return Err(invalid(format!("Unexpected PKG magic: {magic}")));
    }

    let entry_count = reader.read_u32_le()? as usize;
    // Absolute entry cap: a real Wallpaper Engine package holds a handful of files, so
    // refuse absurd counts outright instead of iterating/allocating against a hostile
    // index whose remaining-bytes check alone can still permit millions of entries.
    const MAX_PKG_ENTRIES: usize = 1 << 20;
    if entry_count > MAX_PKG_ENTRIES {
        return Err(invalid(format!(
            "PKG entry count {entry_count} exceeds the {MAX_PKG_ENTRIES}-entry cap"
        )));
    }
    // Each entry needs at least 12 bytes (empty path + offset + length); reject counts the
    // remaining input cannot possibly hold, before iterating or allocating anything.
    let entries_start = reader.stream_position()?;
    let file_len = reader.seek(SeekFrom::End(0))?;
    let remaining = file_len.saturating_sub(entries_start);
    if entry_count as u64 > remaining / 12 {
        return Err(invalid(format!(
            "PKG entry count {entry_count} exceeds the remaining input ({remaining} bytes)"
        )));
    }
    // Pass 1: skip the directory to find where entry data starts (no per-entry retention).
    reader.seek(SeekFrom::Start(entries_start))?;
    for _ in 0..entry_count {
        let name_len = reader.read_i32_le()?;
        if name_len < 0 || name_len as usize > 512 {
            return Err(invalid(format!(
                "Invalid PKG entry name length: {name_len}"
            )));
        }
        reader.seek(SeekFrom::Current(name_len as i64 + 8))?;
    }
    let data_start = reader.stream_position()? as usize;
    // Pass 2: read and insert incrementally (the map grows amortized from a capped reserve,
    // so a sparse archive full of duplicate zero entries cannot amplify memory up front).
    reader.seek(SeekFrom::Start(entries_start))?;
    let mut entries = HashMap::with_capacity(entry_count.min(65_536));
    for _ in 0..entry_count {
        let full_path = reader.read_string_i32_size(512)?.replace('\\', "/");
        let rel_offset = reader.read_u32_le()? as usize;
        let length = reader.read_u32_le()? as usize;
        let offset = data_start
            .checked_add(rel_offset)
            .ok_or_else(|| invalid("PKG entry offset overflow"))?;
        // The entry's byte range must lie inside the file.
        let end = offset
            .checked_add(length)
            .ok_or_else(|| invalid("PKG entry offset overflow"))?;
        if end > file_len as usize {
            return Err(invalid(format!(
                "PKG entry {full_path:?} range {offset}..{end} exceeds file length {file_len}"
            )));
        }
        entries.insert(
            normalize_pkg_key(&full_path),
            PkgEntry {
                full_path,
                offset,
                length,
            },
        );
    }

    Ok(PkgArchive { magic, entries })
}

// ============================================================================
// 2. TEX Texture Reader (TEXV0005 / TEXI0001 / TEXB0001..0004 / TEXS0001..0003)
// ============================================================================

/// `FIF_MP4` in Wallpaper Engine's extended FreeImage format enumeration.
pub const FIF_MP4: i32 = 35;
/// Embedded TARGA image (FreeImage `FIF_TARGA`): TGA has no magic
/// bytes for the image crate's format guessing, so the declared
/// format must select the decoder explicitly.
pub const FIF_TGA: i32 = 17;
/// Embedded WEBP image, as resolved by the TEXB0004 parser.
///
/// Raw FreeImage `FIF_WEBP` is also 35, which Wallpaper Engine overloads with MP4; the
/// TEXB0004 `is_video_mp4` flag disambiguates (35 + flag = MP4 video, 35 without = WEBP
/// image). The parser stores this distinct marker for the WEBP case so `is_mp4()` and
/// the RGBA decoder can tell them apart. It is a resolved value, never read from disk.
pub const FIF_WEBP: i32 = 36;
/// `FIF_UNKNOWN`: pixels are raw / block-compressed, not an embedded image container.
pub const FIF_UNKNOWN: i32 = -1;

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TexFormat {
    RGBA8888 = 0,
    DXT5 = 4,
    DXT3 = 6,
    DXT1 = 7,
    RG88 = 8,
    R8 = 9,
}

impl TexFormat {
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::RGBA8888),
            4 => Some(Self::DXT5),
            6 => Some(Self::DXT3),
            7 => Some(Self::DXT1),
            8 => Some(Self::RG88),
            9 => Some(Self::R8),
            _ => None,
        }
    }
}

pub mod tex_flags {
    pub const NONE: i32 = 0;
    /// Use Nearest filter.
    pub const NO_INTERPOLATION: i32 = 1;
    /// Use ClampToEdge address mode.
    pub const CLAMP_UVS: i32 = 2;
    /// Has trailing TEXS frame info block.
    pub const IS_GIF: i32 = 4;
    pub const IS_VIDEO_TEXTURE: i32 = 32;
}

/// NPOT padding factor (pitfall #5): `image_dim / texture_dim`. Multiply sampled UVs by this so the
/// padded power-of-two border is never shown. Returns `1.0` for a zero texture dimension.
pub fn npot_uv_scale(image_dim: i32, texture_dim: i32) -> f32 {
    if texture_dim <= 0 {
        1.0
    } else {
        image_dim as f32 / texture_dim as f32
    }
}

#[derive(Debug, Clone)]
pub struct TexHeader {
    pub format: TexFormat,
    pub flags: i32,
    /// Padded power-of-two GPU width.
    pub texture_width: i32,
    /// Padded power-of-two GPU height.
    pub texture_height: i32,
    /// Actual visible content width (UV max_u = image_width / texture_width).
    pub image_width: i32,
    /// Actual visible content height (UV max_v = image_height / texture_height).
    pub image_height: i32,
    pub unk_int0: u32,
}

impl TexHeader {
    /// `[image_width / texture_width, image_height / texture_height]`.
    pub fn uv_scale(&self) -> [f32; 2] {
        [
            npot_uv_scale(self.image_width, self.texture_width),
            npot_uv_scale(self.image_height, self.texture_height),
        ]
    }
}

#[derive(Debug, Clone)]
pub struct TexMipmap {
    pub width: i32,
    pub height: i32,
    pub is_lz4_compressed: bool,
    pub decompressed_bytes_count: i32,
    /// Decompressed via `lz4_flex` when `is_lz4_compressed == true`.
    pub raw_bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct TexFrameInfo {
    pub image_id: i32,
    pub frametime: f32,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub width_y: f32,
    pub height_x: f32,
    pub height: f32,
}

#[derive(Debug, Clone)]
pub struct ParsedTex {
    pub header: TexHeader,
    /// FreeImageFormat: -1 = raw/DXT pixels, 0 = BMP, 2 = JPEG, 13 = PNG, 25 = GIF, 35 = MP4 video.
    pub free_image_format: i32,
    /// Effective TEXB container layout used for the mipmaps (1..=4, after the TEXB0004 downgrade).
    pub container_version: u32,
    pub images: Vec<Vec<TexMipmap>>,
    /// `(gif_width, gif_height, frames)`.
    pub sprite_frames: Option<(i32, i32, Vec<TexFrameInfo>)>,
}

impl ParsedTex {
    pub fn uv_scale(&self) -> [f32; 2] {
        self.header.uv_scale()
    }

    /// Embedded MP4 video: `FIF_MP4`, or (older `TEXB0003` exports, e.g. 3122339805) the
    /// `IS_VIDEO_TEXTURE` header flag / an ISO-BMFF `ftyp` box at the start of the payload.
    pub fn is_mp4(&self) -> bool {
        if self.free_image_format == FIF_MP4 {
            return true;
        }
        let flagged = self.header.flags & tex_flags::IS_VIDEO_TEXTURE != 0;
        let raw = self
            .images
            .first()
            .and_then(|mips| mips.first())
            .map(|m| m.raw_bytes.as_slice());
        // A WebP RIFF size field can spell `ftyp` at bytes 4..8: only
        // treat the payload as MP4 when it is NOT a RIFF/WEBP container.
        let ftyp = raw.is_some_and(|r| r.get(4..8) == Some(b"ftyp".as_slice()) && !is_webp_riff(r));
        flagged && ftyp
    }
}

/// Whether `raw` is a RIFF/WEBP container (magic at 0..4 and form at 8..12).
fn is_webp_riff(raw: &[u8]) -> bool {
    raw.get(0..4) == Some(b"RIFF".as_slice()) && raw.get(8..12) == Some(b"WEBP".as_slice())
}

/// Validates a raw FreeImage format value from disk: `FIF_UNKNOWN` (-1) or the known
/// FreeImage enumeration range (0 = BMP … 35 = WEBP/MP4-overloaded). Anything else
/// (other negatives, huge values) is rejected instead of being classified inconsistently
/// downstream (`< 0` as raw in one place, `!= UNKNOWN` as embedded in another).
fn validate_fif(fmt: i32) -> IoResult<i32> {
    if fmt == FIF_UNKNOWN || (0..=35).contains(&fmt) {
        Ok(fmt)
    } else {
        Err(invalid(format!("Unknown FreeImage format: {fmt}")))
    }
}

/// Resolves the TEXB container magic. Returns
/// `(effective_version, free_image_format, legacy_mp4_layout, condition_count)`.
///
/// RePKG rule (pitfall #4): `TEXB0004` whose resolved format is not `FIF_MP4` (35) uses the
/// **Version 3** mipmap layout.
///
/// The second `TEXB0004` word is read two ways in the wild, discriminated
/// by the legacy MP4 marker: `second == 1` with a raw/MP4 format word
/// (`FIF_UNKNOWN`/`FIF_MP4`) is the legacy video layout (per-mip
/// `param1/param2/conditionJson/param3` prefix, effective version 4).
/// Otherwise — WE 2.6+ "texture variants" — the word is a condition
/// COUNT: that many `{group, id, blend, NUL-terminated JSON condition}`
/// option records follow the header, the base mipmaps use the version-3
/// layout, and each mipmap's payload is followed by its patch groups
/// (skipped by the caller, who loads the BASE texture; see
/// `skip_texb0004_patch_groups`). A count of 0 is the plain texture
/// (no records, no patch groups). Raw 35 with a zero count is a WEBP
/// image (FreeImage FIF_WEBP), NOT an MP4 — routing it to the video path
/// loses the picture; with a nonzero count the overloaded 35 stays
/// `FIF_MP4` here and the post-loop payload sniff resolves MP4 vs WEBP
/// exactly like the TEXB0003 case.
fn read_container<R: Read + Seek>(r: &mut R, magic: &str) -> IoResult<(u32, i32, bool, u32)> {
    match magic {
        "TEXB0001" => Ok((1, FIF_UNKNOWN, false, 0)),
        "TEXB0002" => Ok((2, FIF_UNKNOWN, false, 0)),
        "TEXB0003" => Ok((3, validate_fif(r.read_i32_le()?)?, false, 0)),
        "TEXB0004" => {
            let fmt = validate_fif(r.read_i32_le()?)?;
            let second = r.read_i32_le()?;
            let legacy_mp4_marker = second == 1 && (fmt == FIF_UNKNOWN || fmt == FIF_MP4);
            if legacy_mp4_marker {
                Ok((4, FIF_MP4, true, 0))
            } else if second < 0 {
                Err(invalid(format!(
                    "TEXB0004 condition count is negative: {second}"
                )))
            } else {
                let fif = if fmt == FIF_MP4 && second == 0 {
                    FIF_WEBP
                } else {
                    fmt
                };
                Ok((3, fif, false, second as u32))
            }
        }
        other => Err(invalid(format!("Unknown TEXB magic: {other}"))),
    }
}

/// Skips one conditional mipmap's patch groups after its payload (WE
/// 2.6+ TEXB0004 variants; this parser loads the base texture only, so
/// variant patches are validated for shape and skipped, never retained
/// or decompressed — hence uncharged against the payload budget):
/// `u32 group count`, per group `u32 patch count`, per patch eight
/// `u32` words (`group, option id, x, y, width, height, format, stored
/// size`) followed by the stored bytes. Counts are bounded absolutely
/// (4096) and by the bytes remaining (each group is at least a count
/// word; each patch at least its 32-byte record), so a crafted count
/// cannot spin the skip loop past the input.
fn skip_texb0004_patch_groups(r: &mut Cursor<&[u8]>) -> IoResult<()> {
    const MAX_PATCH_GROUPS: u32 = 4096;
    const MAX_PATCHES_PER_GROUP: u32 = 4096;
    let groups = r.read_u32_le()?;
    if groups > MAX_PATCH_GROUPS || groups as usize > remaining(r) / 4 {
        return Err(invalid(format!(
            "TEXB0004 patch group count {groups} outside the remaining bytes"
        )));
    }
    for _ in 0..groups {
        let patches = r.read_u32_le()?;
        if patches > MAX_PATCHES_PER_GROUP || patches as usize > remaining(r) / 32 {
            return Err(invalid(format!(
                "TEXB0004 patch count {patches} outside the remaining bytes"
            )));
        }
        for _ in 0..patches {
            for _ in 0..7 {
                r.read_u32_le()?;
            }
            let size = r.read_u32_le()? as usize;
            if size > remaining(r) {
                return Err(invalid(format!(
                    "TEXB0004 patch payload of {size} bytes exceeds the remaining bytes"
                )));
            }
            r.set_position(r.position() + size as u64);
        }
    }
    Ok(())
}

fn remaining(r: &Cursor<&[u8]>) -> usize {
    r.get_ref().len().saturating_sub(r.position() as usize)
}

fn read_count(r: &mut Cursor<&[u8]>, what: &str) -> IoResult<usize> {
    let n = r.read_i32_le()?;
    if n < 0 {
        return Err(invalid(format!("Negative {what} count: {n}")));
    }
    Ok(n as usize)
}

pub fn parse_tex(bytes: &[u8]) -> IoResult<ParsedTex> {
    parse_tex_with_budget(bytes, MAX_TEX_TOTAL_BYTES)
}

fn parse_tex_with_budget(bytes: &[u8], total_budget: usize) -> IoResult<ParsedTex> {
    let mut r = Cursor::new(bytes);

    let magic1 = r.read_n_string(16)?;
    if magic1 != "TEXV0005" {
        return Err(invalid(format!("Invalid TEX magic1: {magic1}")));
    }

    let magic2 = r.read_n_string(16)?;
    if magic2 != "TEXI0001" {
        return Err(invalid(format!("Invalid TEX magic2: {magic2}")));
    }

    let format_raw = r.read_i32_le()?;
    let format = TexFormat::from_i32(format_raw)
        .ok_or_else(|| invalid(format!("Unknown TexFormat: {format_raw}")))?;

    let header = TexHeader {
        format,
        flags: r.read_i32_le()?,
        texture_width: r.read_i32_le()?,
        texture_height: r.read_i32_le()?,
        image_width: r.read_i32_le()?,
        image_height: r.read_i32_le()?,
        unk_int0: r.read_u32_le()?,
    };

    for (name, v) in [
        ("texture_width", header.texture_width),
        ("texture_height", header.texture_height),
        ("image_width", header.image_width),
        ("image_height", header.image_height),
    ] {
        if !(0..=MAX_TEX_DIMENSION).contains(&v) {
            return Err(invalid(format!(
                "TEX {name} {v} outside 0..={MAX_TEX_DIMENSION}"
            )));
        }
    }
    // The image dims are the visible content inside the (padded) texture dims, so
    // they can never legitimately exceed them: a larger image dim would make the
    // UV scale > 1 and sample outside the texture.
    if header.texture_width > 0 && header.image_width > header.texture_width {
        return Err(invalid(format!(
            "TEX image_width {} exceeds texture_width {}",
            header.image_width, header.texture_width
        )));
    }
    if header.texture_height > 0 && header.image_height > header.texture_height {
        return Err(invalid(format!(
            "TEX image_height {} exceeds texture_height {}",
            header.image_height, header.texture_height
        )));
    }

    let container_magic = r.read_n_string(16)?;
    let image_count = read_count(&mut r, "image")?;
    if image_count > MAX_TEX_IMAGES {
        return Err(invalid(format!(
            "TEX declares {image_count} images (limit {MAX_TEX_IMAGES})"
        )));
    }
    let mut budget_left = total_budget;
    let (container_version, mut free_image_format, legacy_mp4_layout, condition_count) =
        read_container(&mut r, &container_magic)?;
    // WE 2.6+ conditional TEXB0004: skip the option records between the
    // container header and the first image (`{group, id, blend, JSON}`
    // per option; each record is at least 13 bytes — 3 words + NUL — so
    // a count past `remaining / 13` cannot be real). The records only
    // gate variant patches this parser skips; the base mipmaps that
    // follow are the texture.
    if condition_count > 0 {
        if condition_count as usize > remaining(&r) / 13 {
            return Err(invalid(format!(
                "TEXB0004 condition count {condition_count} outside the remaining bytes"
            )));
        }
        for _ in 0..condition_count {
            r.read_u32_le()?; // group
            r.read_u32_le()?; // option id
            r.read_u32_le()?; // blend
            r.read_n_string(4096)?; // JSON condition
        }
    }

    let mut images = Vec::with_capacity(image_count.min(1024));
    for _ in 0..image_count {
        let mipmap_count = read_count(&mut r, "mipmap")?;
        if mipmap_count > MAX_TEX_MIPMAPS {
            return Err(invalid(format!(
                "TEX image declares {mipmap_count} mipmaps (limit {MAX_TEX_MIPMAPS})"
            )));
        }
        let mut mipmaps = Vec::with_capacity(mipmap_count.min(64));

        for _ in 0..mipmap_count {
            if legacy_mp4_layout {
                let _param1 = r.read_i32_le()?; // == 1
                let _param2 = r.read_i32_le()?; // == 2
                let _condition_json = r.read_n_string(4096)?;
                let _param3 = r.read_i32_le()?; // == 1
            }

            let width = r.read_i32_le()?;
            let height = r.read_i32_le()?;
            if !(0..=MAX_TEX_DIMENSION).contains(&width)
                || !(0..=MAX_TEX_DIMENSION).contains(&height)
            {
                return Err(invalid(format!(
                    "Mipmap dimensions {width}x{height} outside 0..={MAX_TEX_DIMENSION}"
                )));
            }
            let (is_lz4, decompressed_len) = if container_version >= 2 {
                (r.read_i32_le()? == 1, r.read_i32_le()?)
            } else {
                (false, 0)
            };

            let byte_count = read_count(&mut r, "mipmap byte")?;
            if byte_count > remaining(&r) {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    format!("Mipmap payload of {byte_count} bytes exceeds file size"),
                ));
            }
            // Borrow the payload from the input; only a stored (non-LZ4) payload is copied.
            let start = r.position() as usize;
            let payload: &[u8] = &bytes[start..start + byte_count];
            r.set_position((start + byte_count) as u64);
            // Charge the decoded size before allocating it.
            let charge = if is_lz4 {
                decompressed_len.max(0) as usize
            } else {
                byte_count
            };
            budget_left = budget_left
                .checked_sub(charge)
                .ok_or_else(|| invalid("TEX payloads exceed the total size limit"))?;

            let raw_bytes = if is_lz4 {
                if decompressed_len < 0
                    || decompressed_len as usize > MAX_LZ4_DECOMPRESSED_BYTES.min(MAX_MIPMAP_BYTES)
                {
                    return Err(invalid(format!(
                        "Invalid LZ4 decompressed size: {decompressed_len}"
                    )));
                }
                // Raw pixel formats never exceed 4 bytes/pixel (block formats are padded to
                // 4x4). Embedded images (FreeImage) and video are exempt from this check.
                // Legacy TEXB0003 exports carry `fif = -1` (raw) even for MP4 video: the
                // container header's IS_VIDEO_TEXTURE flag is the video signal available
                // pre-decompression (the payload `ftyp` sniff in `ParsedTex::is_mp4`
                // runs after), so flagged payloads are exempt here too instead of being
                // rejected for exceeding the pixel-data bound.
                let video_flagged = header.flags & tex_flags::IS_VIDEO_TEXTURE != 0;
                if free_image_format < 0 && !video_flagged {
                    // A zero-dimension raw mipmap has a zero pixel-data
                    // bound: decompressing up to the per-mipmap cap into a
                    // 0xN (or Nx0) texture is malformed, not merely
                    // oversized — reject it like the other consistency
                    // failures instead of skipping the bound entirely.
                    if width == 0 || height == 0 {
                        return Err(invalid(format!(
                            "LZ4 raw mipmap has zero dimension {width}x{height}"
                        )));
                    }
                    let padded = |d: i32| (d as usize).div_ceil(4) * 4;
                    let max_raw = padded(width) * padded(height) * 4;
                    if decompressed_len as usize > max_raw {
                        return Err(invalid(format!(
                            "LZ4 decompressed size {decompressed_len} exceeds {width}x{height} pixel data"
                        )));
                    }
                }
                lz4_flex::block::decompress(payload, decompressed_len as usize)
                    .map_err(|e| invalid(e.to_string()))?
            } else {
                payload.to_vec()
            };

            mipmaps.push(TexMipmap {
                width,
                height,
                is_lz4_compressed: is_lz4,
                decompressed_bytes_count: decompressed_len,
                raw_bytes,
            });
            // Conditional TEXB0004: this mipmap's variant patch groups
            // follow its payload; skip them so the next mipmap/image
            // (or the sprite section) stays aligned. Base-only load.
            if condition_count > 0 {
                skip_texb0004_patch_groups(&mut r)?;
            }
        }
        images.push(mipmaps);
    }

    // TEXB0003 carries no video flag, and its raw format value 35 is overloaded
    // (MP4 or WEBP, exactly like the flagged TEXB0004 case). Sniff the first
    // payload: an ISO-BMFF `ftyp` box means MP4, anything else is a WEBP image —
    // routing a WEBP to the video path would lose the picture.
    if container_version == 3 && free_image_format == FIF_MP4 {
        // Require the RIFF/WEBP magic check BEFORE the `ftyp` sniff: a
        // WebP's RIFF size field (bytes 4..8) can spell `ftyp`, and only
        // a non-RIFF payload may be treated as MP4.
        let raw = images
            .first()
            .and_then(|mips| mips.first())
            .map(|m| m.raw_bytes.as_slice());
        let ftyp = raw.is_some_and(|r| r.get(4..8) == Some(b"ftyp".as_slice()) && !is_webp_riff(r));
        if !ftyp {
            free_image_format = FIF_WEBP;
        }
    }

    // Animated sprite sheet frames when IsGif flag (4) is set.
    let sprite_frames = if (header.flags & tex_flags::IS_GIF) != 0 {
        let texs_magic = r.read_n_string(16)?;
        if !matches!(texs_magic.as_str(), "TEXS0001" | "TEXS0002" | "TEXS0003") {
            return Err(invalid(format!("Unknown TEXS magic: {texs_magic}")));
        }
        let frame_count = read_count(&mut r, "frame")?;
        if frame_count > MAX_TEX_FRAMES {
            return Err(invalid(format!(
                "TEXS declares {frame_count} frames (limit {MAX_TEX_FRAMES})"
            )));
        }
        // Charge the frame records against the same total budget as the payloads:
        // previously the count was neither capped (beyond the input bytes that
        // would fail the read) nor charged, so a crafted header could declare
        // unbounded frame records for free.
        let frame_charge = frame_count
            .checked_mul(TEX_FRAME_BYTES)
            .ok_or_else(|| invalid("TEXS frame count overflow"))?;
        budget_left
            .checked_sub(frame_charge)
            .ok_or_else(|| invalid("TEX payloads exceed the total size limit"))?;
        let (mut gif_w, mut gif_h) = if texs_magic == "TEXS0003" {
            (r.read_i32_le()?, r.read_i32_le()?)
        } else {
            (0, 0)
        };
        // Range-validate the declared gif dims (0 = derive from the first
        // frame below): a negative or absurd dimension must fail here
        // instead of flowing into texture sizing downstream.
        if !(0..=MAX_TEX_DIMENSION).contains(&gif_w) || !(0..=MAX_TEX_DIMENSION).contains(&gif_h) {
            return Err(invalid(format!(
                "TEXS gif dimensions {gif_w}x{gif_h} outside 0..={MAX_TEX_DIMENSION}"
            )));
        }

        let mut frames = Vec::with_capacity(frame_count.min(65_536));
        for _ in 0..frame_count {
            let f = if texs_magic == "TEXS0001" {
                TexFrameInfo {
                    image_id: r.read_i32_le()?,
                    frametime: r.read_f32_le()?,
                    x: r.read_i32_le()? as f32,
                    y: r.read_i32_le()? as f32,
                    width: r.read_i32_le()? as f32,
                    width_y: r.read_i32_le()? as f32,
                    height_x: r.read_i32_le()? as f32,
                    height: r.read_i32_le()? as f32,
                }
            } else {
                TexFrameInfo {
                    image_id: r.read_i32_le()?,
                    frametime: r.read_f32_le()?,
                    x: r.read_f32_le()?,
                    y: r.read_f32_le()?,
                    width: r.read_f32_le()?,
                    width_y: r.read_f32_le()?,
                    height_x: r.read_f32_le()?,
                    height: r.read_f32_le()?,
                }
            };
            frames.push(f);
        }
        if (gif_w == 0 || gif_h == 0) && !frames.is_empty() {
            gif_w = frames[0].width as i32;
            gif_h = frames[0].height as i32;
        }
        // The derived dims are range-validated too (a negative/absurd
        // first-frame size must not become the gif canvas size).
        if !(0..=MAX_TEX_DIMENSION).contains(&gif_w) || !(0..=MAX_TEX_DIMENSION).contains(&gif_h) {
            return Err(invalid(format!(
                "TEXS gif dimensions {gif_w}x{gif_h} outside 0..={MAX_TEX_DIMENSION}"
            )));
        }
        Some((gif_w, gif_h, frames))
    } else {
        None
    };

    Ok(ParsedTex {
        header,
        free_image_format,
        container_version,
        images,
        sprite_frames,
    })
}

/// Decodes any `TexMipmap` (`DXT1`, `DXT3`, `DXT5`, `RG88`, `R8`, `RGBA8888`, or embedded
/// FreeImage PNG/JPEG/GIF) into tightly packed `width * height * 4` `RGBA8888` bytes ready for
/// `wgpu::Queue::write_texture`. This avoids `wgpu` BC1/BC2/BC3 4x4 block-alignment panics on
/// odd-sized textures (`width % 4 != 0 || height % 4 != 0`).
///
/// For an embedded image container the returned buffer uses the decoded image's own dimensions,
/// which may differ from `mipmap.width/height`.
/// Decodes a mipmap of an already-parsed texture, honouring the legacy MP4 detection
/// (`ParsedTex::is_mp4`: TEXB0003 + video flag + `ftyp` payload) that the bare
/// format-based entry point cannot see.
pub fn decode_parsed_tex_mipmap_to_rgba8(tex: &ParsedTex, mipmap: &TexMipmap) -> IoResult<Vec<u8>> {
    Ok(decode_parsed_tex_mipmap_to_rgba8_with_dims(tex, mipmap)?.0)
}

/// [`decode_parsed_tex_mipmap_to_rgba8`] plus the decoded dimensions:
/// for an embedded container the buffer is `decoded_width *
/// decoded_height * 4`, which may differ from `mipmap.width/height`
/// (callers creating a texture must use these returned dims, not the
/// mipmap's). Renderer callers (`scene_renderer`) already decode via
/// the `_with_dims` entry points and size their textures from these
/// returned dims.
pub fn decode_parsed_tex_mipmap_to_rgba8_with_dims(
    tex: &ParsedTex,
    mipmap: &TexMipmap,
) -> IoResult<(Vec<u8>, u32, u32)> {
    if tex.is_mp4() {
        return Err(Error::new(
            ErrorKind::Unsupported,
            "MP4 textures carry video and cannot be decoded to RGBA8",
        ));
    }
    decode_tex_mipmap_to_rgba8_with_dims(tex.header.format, tex.free_image_format, mipmap)
}

/// Retained-buffer features of a WebP container, for the decode peak probe.
/// Mirrors image-webp 0.2.4's actual allocations (see `decode_tex_mipmap_to_rgba8`):
/// the animated path retains a full-canvas buffer and the current frame
/// buffer, the lossy path retains VP8 YUV planes while filling RGBA, and
/// `read_alpha_chunk` for a LOSSLESS-compressed ALPH holds a 4B/px temporary
/// plus the extracted 1B/px green plane (an uncompressed ALPH holds just the
/// 1B/px plane). ALPH is only consumed alongside lossy VP8 (a VP8L image
/// ignores a sibling ALPH), so the ALPH flags are gated on VP8-without-VP8L.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct WebpRetained {
    animated: bool,
    lossy_vp8: bool,
    /// Consumed VP8L (static simple/extended, or animated first frame):
    /// VP8L decode retains its predictor/color-transform subimages
    /// (≤ ~1/2 B/px combined, see the charge site).
    vp8l: bool,
    alph_lossless: bool,
    alph_raw: bool,
    /// Dimensions from the consumed VP8 stream's own frame header
    /// (keyframe width/height fields), when parseable — the YUV planes are
    /// allocated from THOSE dims during decode, which can differ from the
    /// canvas/container dims (animated frame sub-rects, mismatched hostile
    /// headers). `None` falls back to the caller's dims at the probe site.
    vp8_dims: Option<(u32, u32)>,
    /// Meta-Huffman group count of the consumed VP8L stream(s) when the
    /// bounded header parse succeeds (`0` = not applicable; `u32::MAX` =
    /// unknown on a consumed VP8L path — unknown fails closed at the probe
    /// site instead of charging nothing). Charged per-group there.
    meta_groups: u32,
    /// Declared size (clamped to the buffer) of the consumed VP8 stream:
    /// `init_partitions` retains the partition buffers plus, for the final
    /// partition, BOTH the `read_to_end` buffer (capacity-doubled) and its
    /// chunk copy, so the probe charges ~3x this (see
    /// `webp_retained_peak`).
    vp8_payload_bytes: u64,
    /// Claimed partition allocations (`first_alloc + Σ ceil4(claimed_i)`)
    /// the decoder attempts from the VP8 partition headers, whether or not
    /// the claimed bytes are actually present: each non-final partition is
    /// allocated (`vec![[0; 4]; size.div_ceil(4)]`) BEFORE its `read_exact`,
    /// so a truncated stream claiming huge partitions peaks at the claimed
    /// total, and the probe charges `max(3×payload, claimed)` (see
    /// `webp_retained_peak`).
    vp8_partition_claimed_bytes: u64,
    /// Entropy-image pixel count of the consumed VP8L stream's meta-Huffman
    /// image (`w*h` of the subsampled entropy image, `0` when no meta image
    /// is present): the decoder retains its 4B/px data buffer (while it is
    /// collected into the 2B/px `Vec<u16>`), charged 6B/entropy-px there.
    entropy_px: u64,
    /// The consumed animated VP8 stream's header dims differ from the ANMF
    /// frame dims (either direction), or are zero against a nonzero frame: the decoder's
    /// frame path assumes the frame buffer holds the inner frame
    /// (`fill_rgba` panics otherwise), so the probe fails closed
    /// (`webp_retained_peak` returns `None`) instead of charging the
    /// caller's canvas dims for a mismatched inner frame.
    vp8_dims_mismatch: bool,
}

/// Width/height from a VP8 keyframe header at `payload` (frame tag 3 bytes,
/// `9D 01 2A` start code, then width/height as little-endian u16s whose low
/// 14 bits are the dimension and high 2 bits the pixel aspect scale).
/// `None` when the header is short, the start code is absent (not a
/// keyframe), or a dimension is zero.
fn vp8_header_dims(bytes: &[u8], payload: usize, size: usize) -> Option<(u32, u32)> {
    if size < 10 || payload.checked_add(10)? > bytes.len() {
        return None;
    }
    if bytes.get(payload + 3..payload + 6)? != [0x9d, 0x01, 0x2a] {
        return None;
    }
    let le16 = |at: usize| u32::from(u16::from_le_bytes([bytes[at], bytes[at + 1]])) & 0x3fff;
    let (w, h) = (le16(payload + 6), le16(payload + 8));
    (w > 0 && h > 0).then_some((w, h))
}

/// Like [`vp8_header_dims`] but INCLUDING zero dims: a zero-dimension
/// VP8 header against a nonzero ANMF frame is a mismatch to fail
/// closed on, not an absent header to charge at the caller's dims.
fn vp8_header_dims_raw(bytes: &[u8], payload: usize, size: usize) -> Option<(u32, u32)> {
    if size < 10 || payload.checked_add(10)? > bytes.len() {
        return None;
    }
    if bytes.get(payload + 3..payload + 6)? != [0x9d, 0x01, 0x2a] {
        return None;
    }
    let le16 = |at: usize| u32::from(u16::from_le_bytes([bytes[at], bytes[at + 1]])) & 0x3fff;
    Some((le16(payload + 6), le16(payload + 8)))
}

/// Animated inner-VP8 mismatch: header dims differing from the ANMF
/// frame dims in EITHER direction (a smaller inner frame is just as
/// invalid — the frame buffer is sized to the ANMF dims and `fill_rgba`
/// panics on a smaller inner frame), or a zero inner dimension (any
/// parseable ANMF frame is nonzero, its fields being stored as `dim - 1`).
fn vp8_dims_mismatch(bytes: &[u8], payload: usize, size: usize, frame: Option<(u32, u32)>) -> bool {
    let Some((w, h)) = vp8_header_dims_raw(bytes, payload, size) else {
        return false;
    };
    w == 0 || h == 0 || frame.is_some_and(|(fw, fh)| w != fw || h != fh)
}

/// Bounded VP8 boolean-decoder probe mirroring image-webp's header parse
/// up to `num_partitions` (first-partition bytes only; the final partial
/// chunk loads byte-by-byte plus the vendored one-past-the-end synthetic
/// zero byte, and a parse that runs past even that fails closed to the
/// first-partition allocation). See [`vp8_partition_claimed_bytes`].
struct Vp8BoolProbe<'a> {
    data: &'a [u8],
    /// Index of the next FULL 4-byte chunk to load.
    chunk_index: usize,
    /// Bytes of the final partial chunk (the vendored decoder pops the
    /// partial last chunk out of its chunk vec and loads it byte-by-byte
    /// from `final_bytes`), or empty slots past its length.
    final_bytes: [u8; 3],
    final_pos: usize,
    /// Remaining final bytes; `0` still allows the vendored decoder's ONE
    /// synthetic zero byte past the end (libwebp compatibility), after
    /// which reads fail closed. `-1` = exhausted / empty input.
    final_remaining: i32,
    value: u64,
    range: u32,
    bit_count: i32,
}

impl<'a> Vp8BoolProbe<'a> {
    fn new(data: &'a [u8]) -> Self {
        // Mirror the vendored `ArithmeticDecoder::init`: full chunks stay
        // in the chunk vec; the final partial chunk (data.len() % 4 bytes)
        // becomes `final_bytes`. An empty buffer fails init there (the pop
        // finds nothing), so no byte — not even the synthetic one — loads.
        let full_chunks = data.len() / 4;
        let rem = data.len() % 4;
        let mut final_bytes = [0u8; 3];
        if rem > 0 {
            final_bytes[..rem].copy_from_slice(&data[full_chunks * 4..]);
        }
        Self {
            data,
            chunk_index: 0,
            final_bytes,
            final_pos: 0,
            final_remaining: if data.is_empty() { -1 } else { rem as i32 },
            value: 0,
            range: 255,
            bit_count: -8,
        }
    }

    fn bit(&mut self, probability: u32) -> Option<bool> {
        if self.bit_count < 0 {
            let full_chunks = self.data.len() / 4;
            if self.chunk_index < full_chunks {
                let start = self.chunk_index.checked_mul(4)?;
                let chunk = self.data.get(start..start.checked_add(4)?)?;
                self.chunk_index += 1;
                self.value =
                    (self.value << 32) | u64::from(u32::from_be_bytes(chunk.try_into().ok()?));
                self.bit_count += 32;
            } else if self.final_remaining > 0 {
                let byte = self.final_bytes[self.final_pos];
                self.final_pos += 1;
                self.final_remaining -= 1;
                self.value = (self.value << 8) | u64::from(byte);
                self.bit_count += 8;
            } else if self.final_remaining == 0 {
                // The one synthetic zero byte past the end.
                self.final_remaining -= 1;
                self.value <<= 8;
                self.bit_count += 8;
            } else {
                return None;
            }
        }
        let split = 1 + (((self.range - 1) * probability) >> 8);
        let bigsplit = u64::from(split) << (self.bit_count as u32);
        let retval = if let Some(new_value) = self.value.checked_sub(bigsplit) {
            self.range -= split;
            self.value = new_value;
            true
        } else {
            self.range = split;
            false
        };
        let shift = self.range.leading_zeros().saturating_sub(24);
        self.range <<= shift;
        self.bit_count -= shift as i32;
        Some(retval)
    }

    fn flag(&mut self) -> Option<bool> {
        self.bit(128)
    }

    fn literal(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) + u32::from(self.flag()?);
        }
        Some(v)
    }

    fn optional_signed(&mut self, n: u32) -> Option<()> {
        if !self.flag()? {
            return Some(());
        }
        self.literal(n)?;
        self.flag()?;
        Some(())
    }
}

/// Claimed VP8 partition allocation total for the stream at `payload`
/// (declared `size`, clamped to `bytes`): the first-partition buffer the
/// decoder allocates from the frame tag (rounded to 4) plus, when the
/// boolean-coded uncompressed header parses to `num_partitions > 1` and
/// the claimed-size array is present in the clamped stream, each
/// non-final partition's claimed size rounded to 4 — the allocations
/// `init_partitions` makes before each `read_exact` can fail. Returns 0
/// when no complete frame tag (and, for keyframes, start code) is present,
/// and just the first allocation when the header/sizes do not parse
/// (the only allocation reached on those paths).
pub fn vp8_partition_claimed_bytes(bytes: &[u8], payload: usize, size: usize) -> u64 {
    const MAX_SEGMENTS: usize = 4;
    if size < 3 || payload.checked_add(3).is_none_or(|e| e > bytes.len()) {
        return 0;
    }
    let tag = u32::from_le_bytes([bytes[payload], bytes[payload + 1], bytes[payload + 2], 0]);
    let keyframe = tag & 1 == 0;
    let first_partition_size = (tag >> 5) as usize;
    let first_alloc = u64::try_from(first_partition_size.div_ceil(4) * 4).unwrap_or(u64::MAX);
    let header_len = if keyframe {
        if size < 10 || payload.checked_add(10).is_none_or(|e| e > bytes.len()) {
            return 0;
        }
        if bytes.get(payload + 3..payload + 6) != Some(&[0x9d, 0x01, 0x2a][..]) {
            return 0;
        }
        10usize
    } else {
        3usize
    };
    if first_partition_size == 0 {
        return first_alloc;
    }
    let present_end = payload.saturating_add(size).min(bytes.len());
    let first_start = payload.saturating_add(header_len);
    let first_end = first_start
        .saturating_add(first_partition_size)
        .min(present_end);
    let Some(first_data) = bytes.get(first_start..first_end) else {
        return first_alloc;
    };
    // Claimed total for a parsed partition count: first allocation plus
    // each non-final partition's claimed size (rounded to 4) from the
    // size array right after the first partition, when that array is
    // present in the clamped stream.
    let claimed_for = |num_partitions: usize| -> u64 {
        if num_partitions <= 1 {
            return first_alloc;
        }
        let sizes_start = first_start.saturating_add(first_partition_size);
        let sizes_len = 3 * (num_partitions - 1);
        if sizes_start
            .checked_add(sizes_len)
            .is_none_or(|e| e > present_end)
        {
            return first_alloc;
        }
        let mut total = first_alloc;
        for i in 0..num_partitions - 1 {
            let at = sizes_start + 3 * i;
            let claimed = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], 0]) as usize;
            total =
                total.saturating_add(u64::try_from(claimed.div_ceil(4) * 4).unwrap_or(u64::MAX));
        }
        total
    };
    // Boolean-header parse up to `num_partitions`, mirroring the vendored
    // decoder's field order (frame header → segment updates → loop-filter
    // fields → partition count). The loop-filter adjustment fields are the
    // one place the flag consumption is disputed between readings of the
    // format: vendored image-webp 0.2.4 (`read_loop_filter_adjustments`)
    // reads a nested update flag and only then the 8 delta optionals,
    // while a plainer reading consumes the deltas directly when the
    // adjustments-enabled flag is set. A single interpretation can
    // misalign and parse `num_partitions = 1` where the other (and the
    // actual decoder) allocates up to 8 partitions, losing the claimed
    // charge for a truncated max partition (~16 MiB). Charge the max over
    // BOTH interpretations so neither decoder's claimed partitions go
    // uncharged; overcharging only ever rejects nearer the cap.
    let parse_partitions = |nested_lf_flag: bool| -> Option<usize> {
        let mut br = Vp8BoolProbe::new(first_data);
        if keyframe {
            br.literal(1)?;
            br.literal(1)?;
        }
        if br.flag()? {
            let update_map = br.flag()?;
            let update_feature_data = br.flag()?;
            if update_feature_data {
                br.flag()?;
                for _ in 0..MAX_SEGMENTS {
                    br.optional_signed(7)?;
                }
                for _ in 0..MAX_SEGMENTS {
                    br.optional_signed(6)?;
                }
            }
            if update_map {
                for _ in 0..3 {
                    if br.flag()? {
                        br.literal(8)?;
                    }
                }
            }
        }
        br.flag()?;
        br.literal(6)?;
        br.literal(3)?;
        let lf_adjustments = br.flag()?;
        if lf_adjustments {
            let read_deltas = if nested_lf_flag { br.flag()? } else { true };
            if read_deltas {
                for _ in 0..8 {
                    br.optional_signed(6)?;
                }
            }
        }
        Some(1usize << br.literal(2)?)
    };
    let mut best = first_alloc;
    for nested_lf_flag in [true, false] {
        if let Some(num_partitions) = parse_partitions(nested_lf_flag) {
            best = best.max(claimed_for(num_partitions));
        }
    }
    best
}

/// Sniffs a WebP container's RIFF chunks for [`WebpRetained`], gated PER
/// CONSUMED PATH exactly as image-webp 0.2.4 consumes the file:
/// - animated (first-chunk VP8X animation flag): ONLY the first ANMF's
///   first-frame subchunks count (VP8 directly, VP8L directly, or ALPH
///   then VP8); stray top-level VP8/VP8L/ALPH chunks are ignored.
/// - simple (first chunk VP8 / VP8L): that first chunk alone decides;
///   stray later VP8L/ALPH (or VP8) chunks are never read.
/// - extended static (first chunk VP8X): the chunk-map priority of
///   `read_image` — VP8L consumed first (no YUV/ALPH charges regardless
///   of a stray VP8), else VP8 with ALPH only when the VP8X alpha flag
///   is set. First ALPH occurrence wins (the map's `or_insert`).
/// Only a VP8X at offset 12 (the first chunk) counts — a later VP8X is
/// unknown to the decoder — and its flags byte is read at the payload
/// regardless of the declared size (the decoder reads its fixed header
/// unconditionally; a size-0 VP8X still yields that byte). ALPH
/// compression comes from its first payload byte's low two bits
/// (0 = uncompressed, 1 = lossless VP8L; anything else is rejected by
/// the decoder before any temp buffer exists, counted as raw here).
/// Non-WebP input yields defaults. Chunk payloads are skipped by
/// declared size (bounds-checked, saturating).
/// WebP retained-feature sniff with the caller's byte cap threaded into
/// the VP8L meta/entropy early rejects: a probe running under a tighter
/// caller budget refuses hopeless streams from their headers instead of
/// counting entropy pixels the caller's cap would reject anyway.
fn sniff_webp_retained_capped(bytes: &[u8], cap: u64) -> WebpRetained {
    let mut out = WebpRetained::default();
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return out;
    }
    let mut has_vp8 = false;
    // First top-level ALPH wins (chunk-map `or_insert`): `Some(lossless)`.
    let mut top_alph_lossless: Option<bool> = None;
    let mut seen_vp8x = false;
    let mut seen_first_anmf = false;
    let mut vp8x_alpha = false;
    let mut vp8x_canvas: Option<(u32, u32)> = None;
    // First ANMF frame's own (width, height) from its 16-byte frame header
    // (x/y/width/height as 24-bit LE +1 for w/h): animated ALPH/VP8L
    // streams are decoded at FRAME dims, not canvas dims.
    let mut anmf_frame_dims: Option<(u32, u32)> = None;
    let mut top_vp8_payload: Option<(usize, usize)> = None;
    let mut top_vp8l_payload: Option<(usize, usize)> = None;
    let mut top_alph_payload: Option<(usize, usize)> = None;
    let mut first_chunk: [u8; 4] = [0; 4];
    if bytes.len() >= 16 {
        first_chunk.copy_from_slice(&bytes[12..16]);
    }
    // First ANMF's first two subchunks (fourcc, ALPH-lossless flag,
    // payload start, declared size), in BOTH registration models the
    // vendored decoder uses: `frame_subchunks` reads each header at its
    // real (assumed-offset) position — the animated `read_frame` path
    // seeks there after ALPH — while `frame_registered` mirrors the
    // chunk-map registration the static `read_image` path consumes: the
    // second header is read SEQUENTIALLY at the first subchunk's payload
    // start, but registered at the assumed offset after the first
    // subchunk's claimed payload.
    let mut frame_subchunks: Vec<([u8; 4], bool, usize, usize)> = Vec::new();
    let mut frame_registered: Vec<([u8; 4], bool, usize, usize)> = Vec::new();
    let read_size = |at: usize| -> usize {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize
    };
    let alph_is_lossless = |payload: usize, size: usize| -> bool {
        size >= 1 && bytes.get(payload).is_some_and(|b| b & 0b11 == 1)
    };
    // RIFF bound for the top-level scan: chunks starting at/after the
    // declared RIFF end are stray bytes the vendored decoder never
    // registers. Its VP8X branch scans to `riff_size + 8` plus the VP8X
    // chunk's rounded size (`max_position` in image-webp's VP8X loop,
    // measured from the VP8X payload), so a first-chunk VP8X extends the
    // reachable bound by exactly that rounded size — no further.
    let riff_size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let declared_end = riff_size.saturating_add(8);
    let mut scan_bound = declared_end;
    // Simple paths (first chunk VP8/VP8L) ignore the RIFF size: the
    // vendored decoder reads that first chunk header unconditionally, so
    // a `riff_size` ≤ 4 must not hide the consumed stream from the
    // charges below. Admit exactly the first header.
    if (&first_chunk == b"VP8 " || &first_chunk == b"VP8L") && scan_bound <= 12 {
        scan_bound = 13;
    }
    if &first_chunk == b"VP8X" && bytes.len() >= 20 {
        let vp8x_size = read_size(16);
        scan_bound = declared_end
            .saturating_add(vp8x_size)
            .saturating_add(vp8x_size & 1);
    }
    let mut offset = 12usize;
    while offset < scan_bound && offset.saturating_add(8) <= bytes.len() {
        let fourcc = &bytes[offset..offset + 4];
        let size = read_size(offset + 4);
        let payload = offset + 8;
        match fourcc {
            // Only the VP8X at offset 12 is ever read by the decoder, and
            // its flags byte is read regardless of the declared size.
            b"VP8X" if !seen_vp8x && offset == 12 && payload < bytes.len() => {
                seen_vp8x = true;
                let flags = bytes[payload];
                out.animated = flags & 0x02 != 0;
                vp8x_alpha = flags & 0x10 != 0;
                if payload + 10 <= bytes.len() {
                    let le24 = |at: usize| {
                        u32::from(bytes[at])
                            | (u32::from(bytes[at + 1]) << 8)
                            | (u32::from(bytes[at + 2]) << 16)
                    };
                    vp8x_canvas = Some((le24(payload + 4) + 1, le24(payload + 7) + 1));
                }
            }
            b"VP8 " => {
                has_vp8 = true;
                if top_vp8_payload.is_none() {
                    top_vp8_payload = Some((payload, size));
                }
            }
            b"VP8L" => {
                if top_vp8l_payload.is_none() {
                    top_vp8l_payload = Some((payload, size));
                }
            }
            b"ALPH" => {
                if top_alph_lossless.is_none() {
                    top_alph_lossless = Some(alph_is_lossless(payload, size));
                    top_alph_payload = Some((payload, size));
                }
            }
            b"ANMF" if !seen_first_anmf && size > 16 => {
                seen_first_anmf = true;
                if payload
                    .checked_add(16)
                    .is_some_and(|end| end <= bytes.len())
                {
                    let le24 = |at: usize| {
                        u32::from(bytes[at])
                            | (u32::from(bytes[at + 1]) << 8)
                            | (u32::from(bytes[at + 2]) << 16)
                    };
                    anmf_frame_dims = Some((le24(payload + 6) + 1, le24(payload + 9) + 1));
                }
                // First frame's first two subchunks, inside the claimed
                // ANMF bounds clamped to the buffer.
                let frame_end = payload.saturating_add(size).min(bytes.len());
                let mut sub = payload.saturating_add(16);
                let mut first_payload_start: Option<usize> = None;
                for idx in 0..2 {
                    if sub.saturating_add(8) > frame_end {
                        break;
                    }
                    let sub_fourcc = &bytes[sub..sub + 4];
                    let sub_size = read_size(sub + 4);
                    let sub_payload = sub + 8;
                    let mut fc = [0u8; 4];
                    fc.copy_from_slice(sub_fourcc);
                    frame_subchunks.push((
                        fc,
                        alph_is_lossless(sub_payload, sub_size),
                        sub_payload,
                        sub_size,
                    ));
                    // Chunk-map registration model (static path): the
                    // SECOND header is read sequentially at the first
                    // subchunk's payload start (wherever the stream
                    // actually is after the first header), while its
                    // registered range starts at the assumed offset
                    // after the first subchunk's claimed payload.
                    let reg_at = if idx == 1 {
                        first_payload_start
                    } else {
                        Some(sub)
                    };
                    if let Some(reg_at) = reg_at.filter(|at| at.saturating_add(8) <= bytes.len()) {
                        let reg_size = read_size(reg_at + 4);
                        let mut rfc = [0u8; 4];
                        rfc.copy_from_slice(&bytes[reg_at..reg_at + 4]);
                        frame_registered.push((
                            rfc,
                            alph_is_lossless(sub_payload, reg_size),
                            sub_payload,
                            reg_size,
                        ));
                    }
                    if idx == 0 {
                        first_payload_start = Some(sub_payload);
                    }
                    sub = sub
                        .saturating_add(8)
                        .saturating_add(sub_size)
                        .saturating_add(sub_size & 1);
                }
            }
            _ => {}
        }
        offset = offset
            .saturating_add(8)
            .saturating_add(size)
            .saturating_add(size & 1);
    }
    // Per-consumed-path gating (see the doc comment): stray chunks off
    // the consumed path never contribute charges.
    let payload_slice = |payload: usize, size: usize| -> Option<&[u8]> {
        if payload > bytes.len() {
            None
        } else {
            Some(&bytes[payload..payload.saturating_add(size).min(bytes.len())])
        }
    };
    let clamped_len = |payload: usize, size: usize| -> u64 {
        (size as u64).min(bytes.len().saturating_sub(payload) as u64)
    };
    if out.animated {
        // `read_frame` on the first frame only.
        match frame_subchunks.first() {
            Some((fc, _, payload, size)) if fc == b"VP8 " => {
                out.lossy_vp8 = true;
                out.vp8_dims = vp8_header_dims(bytes, *payload, *size);
                out.vp8_payload_bytes = clamped_len(*payload, *size);
                out.vp8_partition_claimed_bytes =
                    vp8_partition_claimed_bytes(bytes, *payload, *size);
                // Inner dims must fit the ANMF frame (see the field doc):
                // a mismatch fails closed at the probe instead of being
                // charged at the caller's dims.
                if vp8_dims_mismatch(bytes, *payload, *size, anmf_frame_dims) {
                    out.vp8_dims_mismatch = true;
                }
            }
            Some((fc, _, payload, size)) if fc == b"VP8L" => {
                out.vp8l = true;
                match payload_slice(*payload, *size)
                    .and_then(|data| vp8l_meta_info_capped(data, None, cap))
                {
                    Some((groups, entropy_px)) => {
                        out.meta_groups = groups;
                        out.entropy_px = entropy_px;
                    }
                    None => out.meta_groups = u32::MAX,
                }
            }
            Some((fc, alph_lossless, payload, size)) if fc == b"ALPH" => {
                // `read_frame` decodes the NEXT subchunk as VP8 with no
                // fourcc check at all — whatever it is, its VP8 header dims
                // drive the YUV allocation. Charge it unconditionally and
                // take the dims from that chunk's header when parseable.
                out.lossy_vp8 = true;
                if let Some((_, _, next_payload, next_size)) = frame_subchunks.get(1) {
                    out.vp8_dims = vp8_header_dims(bytes, *next_payload, *next_size);
                    out.vp8_payload_bytes = clamped_len(*next_payload, *next_size);
                    out.vp8_partition_claimed_bytes =
                        vp8_partition_claimed_bytes(bytes, *next_payload, *next_size);
                    // The ALPH branch's inner VP8 must fit the ANMF
                    // frame: exceeding (or zero-vs-nonzero) dims panic
                    // the decoder's `fill_rgba`, and previously fell
                    // back to caller dims here — fail closed instead.
                    if vp8_dims_mismatch(bytes, *next_payload, *next_size, anmf_frame_dims) {
                        out.vp8_dims_mismatch = true;
                    }
                }
                out.alph_lossless = *alph_lossless;
                out.alph_raw = !*alph_lossless;
                // `read_frame` rejects frame dims over 16384 before any
                // ALPH/VP8L decode: counting such a frame (raw or lossless)
                // must fail closed at the probe, never feed the entropy
                // loop dims the decoder itself would refuse.
                let frame_dims_refused =
                    anmf_frame_dims.is_some_and(|(w, h)| w > 16384 || h > 16384);
                if frame_dims_refused {
                    out.meta_groups = u32::MAX;
                } else if *alph_lossless {
                    // Lossless-compressed ALPH is itself a VP8L stream at
                    // FRAME dims (the ANMF frame header, not the canvas;
                    // info byte already consumed by `read_alpha_chunk`).
                    // It is a LosslessDecoder stream like any VP8L, so the
                    // VP8L subimage charge applies too.
                    out.vp8l = true;
                    match anmf_frame_dims.and_then(|dims| {
                        payload_slice(payload.saturating_add(1), size.saturating_sub(1))
                            .and_then(|data| vp8l_meta_info_capped(data, Some(dims), cap))
                    }) {
                        Some((groups, entropy_px)) => {
                            out.meta_groups = groups;
                            out.entropy_px = entropy_px;
                        }
                        None => out.meta_groups = u32::MAX,
                    }
                }
            }
            _ => {}
        }
    } else if &first_chunk == b"VP8 " {
        // Simple lossy: later stray VP8L/ALPH/VP8X chunks are never read.
        out.lossy_vp8 = true;
        if bytes.len() >= 20 {
            let size = read_size(16);
            out.vp8_dims = vp8_header_dims(bytes, 20, size);
            out.vp8_payload_bytes = clamped_len(20, size);
            out.vp8_partition_claimed_bytes = vp8_partition_claimed_bytes(bytes, 20, size);
        }
    } else if &first_chunk == b"VP8L" {
        // Simple lossless: no YUV/ALPH charges regardless of stray chunks.
        out.vp8l = true;
        match top_vp8l_payload
            .and_then(|(payload, size)| payload_slice(payload, size))
            .and_then(|data| vp8l_meta_info_capped(data, None, cap))
        {
            Some((groups, entropy_px)) => {
                out.meta_groups = groups;
                out.entropy_px = entropy_px;
            }
            None => out.meta_groups = u32::MAX,
        }
    } else if &first_chunk == b"VP8X" {
        // Extended static: `read_image` checks the VP8L map entry first;
        // ALPH is read only on the VP8 branch with the VP8X alpha flag.
        // The decoder's chunk map is filled with the first ANMF frame's
        // first two subchunks (`or_insert`) after the top-level scan, on
        // this path too: an ANMF VP8L/ALPH/VP8 fills any map slot the
        // top level left empty (first top-level occurrence still wins).
        let frame_payload = |want: &[u8; 4]| {
            frame_registered
                .iter()
                .find(|(fc, _, _, _)| fc == want)
                .map(|(_, _, payload, size)| (*payload, *size))
        };
        let eff_vp8l_payload = top_vp8l_payload.or_else(|| frame_payload(b"VP8L"));
        let eff_alph: Option<(bool, (usize, usize))> = match (top_alph_lossless, top_alph_payload) {
            (Some(lossless), Some(payload)) => Some((lossless, payload)),
            _ => frame_registered
                .iter()
                .find(|(fc, _, _, _)| fc == b"ALPH")
                .map(|(_, lossless, payload, size)| (*lossless, (*payload, *size))),
        };
        if eff_vp8l_payload.is_some() {
            out.vp8l = true;
            match eff_vp8l_payload
                .and_then(|(payload, size)| payload_slice(payload, size))
                .and_then(|data| vp8l_meta_info_capped(data, None, cap))
            {
                Some((groups, entropy_px)) => {
                    out.meta_groups = groups;
                    out.entropy_px = entropy_px;
                }
                None => out.meta_groups = u32::MAX,
            }
        } else if has_vp8 || frame_payload(b"VP8 ").is_some() {
            out.lossy_vp8 = true;
            let eff_vp8_payload = top_vp8_payload.or_else(|| frame_payload(b"VP8 "));
            if let Some((payload, size)) = eff_vp8_payload {
                out.vp8_dims = vp8_header_dims(bytes, payload, size);
                out.vp8_payload_bytes = clamped_len(payload, size);
                out.vp8_partition_claimed_bytes = vp8_partition_claimed_bytes(bytes, payload, size);
            }
            if vp8x_alpha {
                if let Some((alph_lossless, (payload, size))) = eff_alph {
                    out.alph_lossless = alph_lossless;
                    out.alph_raw = !alph_lossless;
                    if alph_lossless {
                        // Canvas dims on the static path (`read_image`
                        // passes the canvas size); VP8L subimage charge
                        // applies to this LosslessDecoder stream too.
                        out.vp8l = true;
                        match vp8x_canvas.and_then(|dims| {
                            payload_slice(payload.saturating_add(1), size.saturating_sub(1))
                                .and_then(|data| vp8l_meta_info_capped(data, Some(dims), cap))
                        }) {
                            Some((groups, entropy_px)) => {
                                out.meta_groups = groups;
                                out.entropy_px = entropy_px;
                            }
                            None => out.meta_groups = u32::MAX,
                        }
                    }
                }
            }
        }
    }
    out
}

/// Retained-buffer peak allowance (bytes) for a WebP of `w`×`h`, or `None`
/// when the consumed VP8L stream's meta-Huffman group count exceeds the cap
/// (refuse outright: group tables are allocated before any output bound).
/// Shared with the renderer's container decoder so both probes charge by
/// exactly the same formula (round-9 integration).
pub fn webp_retained_peak(bytes: &[u8], w: u32, h: u32) -> Option<u64> {
    webp_retained_peak_capped(bytes, w, h, MAX_TEX_TOTAL_BYTES as u64)
}

/// [`webp_retained_peak`] with the caller's byte cap threaded into the
/// VP8L meta/entropy early rejects (see [`sniff_webp_retained_capped`]):
/// under a tighter caller budget a stream whose header dims alone bust
/// that cap is refused (`None`) without counting its entropy image.
pub fn webp_retained_peak_capped(bytes: &[u8], w: u32, h: u32, cap: u64) -> Option<u64> {
    // Per-group charge derivation (vendored image-webp `HuffmanInfo`): a
    // meta group is five `HuffmanTree`s held simultaneously in the
    // retained `Vec<HuffmanCodeGroup>`. Each non-single tree allocates a
    // decoding table of up to 2^10 u32 entries (4 KiB) plus a tree-node
    // vec whose CAPACITY is `2 * tree_size` nodes (tree vectors are
    // pre-sized with `Vec::with_capacity(2 * tree_size)`; a node enum is
    // ~16 bytes). Across the five alphabets (~3.1k symbols with a maximal
    // color cache) the worst-case node capacity alone approaches six
    // figures, so the worst-case charge is ~118 KiB/group (the old
    // 32 KiB/group understated a maximal group roughly threefold, and a
    // 100 KiB estimate still missed the maximal tree-node capacities).
    // The group cap keeps the allowance inside the 512 MiB combined
    // decode budget with room for the image itself: 2048 groups ×
    // 118 KiB ≈ 236 MiB of group allowance at the cap.
    const MAX_VP8L_META_GROUPS: u32 = 2_048;
    const VP8L_META_GROUP_BYTES: u64 = 118 * 1024;
    let retained = sniff_webp_retained_capped(bytes, cap);
    if retained.meta_groups > MAX_VP8L_META_GROUPS || retained.vp8_dims_mismatch {
        return None;
    }
    let px = u64::from(w).saturating_mul(u64::from(h));
    let rgba_bytes = px.saturating_mul(4);
    let mut extra = 0u64;
    if retained.animated {
        extra = extra.saturating_add(rgba_bytes.saturating_mul(2));
    }
    if retained.lossy_vp8 {
        // YUV planes are allocated at the VP8 header's own dims (macroblock
        // padded), which the sniff parses from the consumed VP8 stream;
        // fall back to the caller's dims only when no header was parseable.
        let (vw, vh) = retained.vp8_dims.unwrap_or((w, h));
        let padded_px = u64::from(vw)
            .div_ceil(16)
            .saturating_mul(16)
            .saturating_mul(u64::from(vh).div_ceil(16).saturating_mul(16));
        extra = extra.saturating_add(padded_px.saturating_mul(3) / 2);
        // `init_partitions` retains the earlier partition buffers (one
        // copy each) and, for the final partition, BOTH the `read_to_end`
        // buffer (whose capacity can double past its length, leaving the
        // old buffer alive during growth) and the `vec![[0; 4]; …]` chunk
        // copy it is copied into — ~3x the consumed VP8 payload bounds
        // that final-partition peak. The claimed-size allocations (each
        // partition buffer is allocated from its claimed size BEFORE the
        // `read_exact` that can fail on a truncated stream) are charged
        // at their claimed total when that exceeds the 3x actual-payload
        // bound. Plus the retained `macroblocks` vec: one `MacroBlock`
        // (~32 B) per 16x16 macroblock, charged ~90 B transiently (entry
        // at up-to-2x Vec capacity plus the pre-growth buffer).
        extra = extra.saturating_add(
            retained
                .vp8_payload_bytes
                .saturating_mul(3)
                .max(retained.vp8_partition_claimed_bytes),
        );
        extra = extra.saturating_add((padded_px / 256).saturating_mul(90));
        // Per-column retained vecs the macroblock vec charge does not cover:
        // the `top` macroblock table (one ~32 B MacroBlock per column),
        // the border planes (`top_border_y` is `vw + 20` bytes, the left
        // borders are 17/9/9 bytes, `top_border_u/v` are 8 bytes per
        // column), and the boxed token-probability trees (~4 KiB, allocated
        // with the decoder before any header parse).
        let mb_width = u64::from(vw).div_ceil(16);
        extra = extra
            .saturating_add(mb_width.saturating_mul(32))
            .saturating_add(
                u64::from(vw)
                    .saturating_add(55)
                    .saturating_add(mb_width.saturating_mul(16)),
            )
            .saturating_add(4 * 1024);
    }
    if retained.vp8l {
        extra = extra.saturating_add(px / 2);
        // Meta-Huffman entropy image: while `read_huffman_codes` collects
        // the per-pixel meta codes into the retained `Vec<u16>` (2 B/px),
        // the 4 B/px entropy data buffer is still alive — 6 B/entropy-px
        // at peak, sized from the sniffed entropy-image dims.
        extra = extra.saturating_add(retained.entropy_px.saturating_mul(6));
    }
    if retained.alph_lossless {
        extra = extra.saturating_add(px.saturating_mul(5));
    } else if retained.alph_raw {
        extra = extra.saturating_add(px);
    }
    if retained.meta_groups > 0 {
        // A single group still allocates its Huffman tables (~118 KiB)
        // plus the color cache (≤8 KiB at 11 bits, the vendored maximum:
        // `read_color_cache` accepts 1..=11 bits × 4-byte entries).
        extra = extra
            .saturating_add(u64::from(retained.meta_groups).saturating_mul(VP8L_META_GROUP_BYTES))
            .saturating_add(8 * 1024);
    }
    Some(extra)
}

/// VP8L backward-distance plane map (image-webp `DISTANCE_MAP`, VP8L spec).
const VP8L_DISTANCE_MAP: [(i8, i8); 120] = [
    (0, 1),
    (1, 0),
    (1, 1),
    (-1, 1),
    (0, 2),
    (2, 0),
    (1, 2),
    (-1, 2),
    (2, 1),
    (-2, 1),
    (2, 2),
    (-2, 2),
    (0, 3),
    (3, 0),
    (1, 3),
    (-1, 3),
    (3, 1),
    (-3, 1),
    (2, 3),
    (-2, 3),
    (3, 2),
    (-3, 2),
    (0, 4),
    (4, 0),
    (1, 4),
    (-1, 4),
    (4, 1),
    (-4, 1),
    (3, 3),
    (-3, 3),
    (2, 4),
    (-2, 4),
    (4, 2),
    (-4, 2),
    (0, 5),
    (3, 4),
    (-3, 4),
    (4, 3),
    (-4, 3),
    (5, 0),
    (1, 5),
    (-1, 5),
    (5, 1),
    (-5, 1),
    (2, 5),
    (-2, 5),
    (5, 2),
    (-5, 2),
    (4, 4),
    (-4, 4),
    (3, 5),
    (-3, 5),
    (5, 3),
    (-5, 3),
    (0, 6),
    (6, 0),
    (1, 6),
    (-1, 6),
    (6, 1),
    (-6, 1),
    (2, 6),
    (-2, 6),
    (6, 2),
    (-6, 2),
    (4, 5),
    (-4, 5),
    (5, 4),
    (-5, 4),
    (3, 6),
    (-3, 6),
    (6, 3),
    (-6, 3),
    (0, 7),
    (7, 0),
    (1, 7),
    (-1, 7),
    (5, 5),
    (-5, 5),
    (7, 1),
    (-7, 1),
    (4, 6),
    (-4, 6),
    (6, 4),
    (-6, 4),
    (2, 7),
    (-2, 7),
    (7, 2),
    (-7, 2),
    (3, 7),
    (-3, 7),
    (7, 3),
    (-7, 3),
    (5, 6),
    (-5, 6),
    (6, 5),
    (-6, 5),
    (8, 0),
    (4, 7),
    (-4, 7),
    (7, 4),
    (-7, 4),
    (8, 1),
    (8, 2),
    (6, 6),
    (-6, 6),
    (8, 3),
    (5, 7),
    (-5, 7),
    (7, 5),
    (-7, 5),
    (8, 4),
    (6, 7),
    (-6, 7),
    (7, 6),
    (-7, 6),
    (8, 5),
    (7, 7),
    (-7, 7),
    (8, 6),
    (8, 7),
];

/// LSB-first bit reader over one VP8L stream (`None` past the end).
struct Vp8lBits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Vp8lBits<'a> {
    fn read(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for i in 0..n {
            let byte = *self.data.get(self.pos / 8)?;
            let bit = (byte >> (self.pos % 8)) & 1;
            v |= u32::from(bit) << i;
            self.pos += 1;
        }
        Some(v)
    }
}

/// Minimal canonical-Huffman representation for the bounded meta-group
/// parse: either a single symbol (no bits consumed) or an array table
/// decoded bit by bit (max length 15, image-webp's limit). The table
/// form is the standard canonical decode: `first_code[len]` is the
/// first code of that length, `count[len]` how many symbols carry it,
/// and `symbols` holds every symbol sorted by (length, code) — so a
/// lookup is a range check plus an indexed `Vec` read, never a hash of
/// the running code per bit (a hostile stream decoded ~1e9 HashMap
/// lookups before its pixel-count rejection ever ran).
enum MiniHuff {
    Single(u16),
    Table {
        first_code: [u32; 16],
        count: [u32; 16],
        first_index: [u32; 16],
        symbols: Vec<u16>,
    },
}

fn mini_from_lengths(lengths: &[u16]) -> Option<MiniHuff> {
    let mut hist = [0u32; 16];
    let mut nonzero: Vec<usize> = Vec::new();
    for (sym, &len) in lengths.iter().enumerate() {
        if len > 15 {
            return None;
        }
        if len > 0 {
            hist[len as usize] += 1;
            nonzero.push(sym);
        }
    }
    if nonzero.is_empty() {
        return None;
    }
    if nonzero.len() == 1 {
        return Some(MiniHuff::Single(nonzero[0] as u16));
    }
    let mut next = [0u32; 16];
    let mut curr = 0u32;
    for len in 1..=15usize {
        next[len] = curr;
        curr = (curr + hist[len]) << 1;
    }
    // Canonical codes are assigned in symbol order within each length,
    // so the (len, code)-sorted symbol list is just the symbols grouped
    // by length (each group already in code order).
    let first_code = next;
    let mut first_index = [0u32; 16];
    let mut symbols: Vec<u16> = Vec::with_capacity(nonzero.len());
    for len in 1..=15usize {
        first_index[len] = symbols.len() as u32;
        for (sym, &l) in lengths.iter().enumerate() {
            if l as usize == len {
                symbols.push(sym as u16);
            }
        }
    }
    Some(MiniHuff::Table {
        first_code,
        count: hist,
        first_index,
        symbols,
    })
}

fn mini_read_symbol(br: &mut Vp8lBits, tree: &MiniHuff) -> Option<u16> {
    match tree {
        MiniHuff::Single(sym) => Some(*sym),
        MiniHuff::Table {
            first_code,
            count,
            first_index,
            symbols,
        } => {
            let mut code = 0u32;
            for len in 1..=15usize {
                let bit = br.read(1)?;
                code = (code << 1) | bit;
                let n = count[len];
                if n > 0 && code >= first_code[len] && code - first_code[len] < n {
                    let idx = (first_index[len] + code - first_code[len]) as usize;
                    return symbols.get(idx).copied();
                }
            }
            None
        }
    }
}

/// Color-cache header: `Some(None)` = no cache, `Some(Some(bits))` =
/// present, outer `None` = parse failure.
fn vp8l_read_color_cache(br: &mut Vp8lBits) -> Option<Option<u8>> {
    if br.read(1)? == 0 {
        Some(None)
    } else {
        let bits = br.read(4)?;
        if !(1..=11).contains(&bits) {
            return None;
        }
        Some(Some(bits as u8))
    }
}

fn vp8l_read_code_lengths(
    br: &mut Vp8lBits,
    cl_tree: &MiniHuff,
    num_symbols: u16,
) -> Option<Vec<u16>> {
    let num = num_symbols as usize;
    let mut max_symbol: usize = if br.read(1)? == 1 {
        let length_nbits = 2 + 2 * br.read(3)?;
        let max_minus_two = br.read(length_nbits)? as usize;
        if max_minus_two > num.saturating_sub(2) {
            return None;
        }
        2 + max_minus_two
    } else {
        num
    };
    let mut lengths = vec![0u16; num];
    let mut prev_code_len: u16 = 8;
    let mut symbol = 0usize;
    while symbol < num {
        if max_symbol == 0 {
            break;
        }
        max_symbol -= 1;
        let code_len = mini_read_symbol(br, cl_tree)?;
        if code_len < 16 {
            lengths[symbol] = code_len;
            symbol += 1;
            if code_len != 0 {
                prev_code_len = code_len;
            }
        } else {
            let slot = (code_len - 16) as usize;
            if slot > 2 {
                return None;
            }
            let extra_bits = [2u32, 3, 7][slot];
            let repeat_offset = [3usize, 3, 11][slot];
            let repeat = br.read(extra_bits)? as usize + repeat_offset;
            if symbol + repeat > num {
                return None;
            }
            let length = if code_len == 16 { prev_code_len } else { 0 };
            for _ in 0..repeat {
                lengths[symbol] = length;
                symbol += 1;
            }
        }
    }
    Some(lengths)
}

fn vp8l_read_huffman_code(br: &mut Vp8lBits, alphabet: u16) -> Option<MiniHuff> {
    if br.read(1)? == 1 {
        // Simple code.
        let num_symbols = br.read(1)? + 1;
        let is_first_8bits = br.read(1)?;
        let zero_symbol = br.read(1 + 7 * is_first_8bits)? as u16;
        if zero_symbol >= alphabet {
            return None;
        }
        if num_symbols == 1 {
            return Some(MiniHuff::Single(zero_symbol));
        }
        let one_symbol = br.read(8)? as u16;
        if one_symbol >= alphabet {
            return None;
        }
        // Equal symbols do NOT collapse to a zero-bit `Single`: the
        // decoder's simple-code path builds a two-node tree
        // (`build_two_node`) even when both nodes carry the same symbol,
        // consuming exactly 1 bit per symbol read. Collapsing it here
        // desynced the prescan stream (every following symbol was read
        // from the wrong bit position, undercounting meta-Huffman
        // groups past the 2048 cap) — fall through to the 1-bit
        // two-symbol table below, which returns the same symbol for
        // either bit while consuming that bit.
        // Code 0 is the FIRST symbol and code 1 the second, whatever
        // their numeric order — a lengths-derived canonical table would
        // sort them numerically and swap the codes.
        let mut count = [0u32; 16];
        count[1] = 2;
        return Some(MiniHuff::Table {
            first_code: [0; 16],
            count,
            first_index: [0; 16],
            symbols: vec![zero_symbol, one_symbol],
        });
    }
    const CODE_LENGTH_CODE_ORDER: [usize; 19] = [
        17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
    ];
    let mut cl_lengths = [0u16; 19];
    let num_code_lengths = 4 + br.read(4)? as usize;
    for i in 0..num_code_lengths {
        cl_lengths[CODE_LENGTH_CODE_ORDER[i]] = br.read(3)? as u16;
    }
    let cl_tree = mini_from_lengths(&cl_lengths)?;
    let lengths = vp8l_read_code_lengths(br, &cl_tree, alphabet)?;
    mini_from_lengths(&lengths)
}

fn vp8l_copy_value(br: &mut Vp8lBits, prefix: u16) -> Option<usize> {
    if prefix < 4 {
        return Some(usize::from(prefix) + 1);
    }
    let extra_bits = ((prefix - 2) >> 1) as u32;
    let offset = (2 + (usize::from(prefix) & 1)) << extra_bits;
    let bits = br.read(extra_bits)? as usize;
    Some(offset + bits + 1)
}

fn vp8l_plane_distance(xsize: usize, plane_code: usize) -> usize {
    if plane_code > 120 {
        return plane_code - 120;
    }
    let Some(&(xoff, yoff)) = VP8L_DISTANCE_MAP.get(plane_code.wrapping_sub(1)) else {
        return 1;
    };
    let dist = i32::from(xoff) + i32::from(yoff) * xsize as i32;
    if dist < 1 {
        1
    } else {
        dist as usize
    }
}

/// Decode the meta-Huffman ENTROPY image stream boundedly (literal /
/// copy / color-cache symbols) and return the group count it encodes
/// (`max(pixel[0]<<8 | pixel[1]) + 1`). Counting is STREAMED: pixels are
/// not stored (only the running maximum and the produced count), so
/// multi-megapixel entropy images are counted the same way as small ones
/// instead of bailing to "unknown" past a pixel bound. Copies duplicate
/// an earlier pixel, whose code was already accounted for when that pixel
/// was first produced as a literal or cache entry, and the color-cache
/// inserts a copy would make cannot mint a value that was not already
/// counted — so neither affects the maximum, and bit consumption (the
/// length/distance symbols) is identical without materializing pixels.
/// Bails (`None`) only on off-script structure.
#[allow(dead_code)] // exercised directly by the entropy-bound test below
fn vp8l_entropy_groups(br: &mut Vp8lBits, ew: u32, eh: u32) -> Option<u32> {
    vp8l_entropy_groups_capped(br, ew, eh, MAX_TEX_TOTAL_BYTES as u64)
}

/// [`vp8l_entropy_groups`] with the caller's byte cap for the early
/// reject below (the retained-peak charge is 6 B/entropy pixel, so a
/// pixel count whose charge alone busts `cap` can only ever be
/// rejected downstream under that cap).
fn vp8l_entropy_groups_capped(br: &mut Vp8lBits, ew: u32, eh: u32, cap: u64) -> Option<u32> {
    // Refuse (never loop over) entropy dims past the decoder's own caps:
    // VP8L header dims are 14-bit (≤16384) and `read_frame` rejects ANMF
    // frame dims over 16384, but an implicit-dims (ALPH) stream takes its
    // dims from the 24-bit ANMF header — up to ~16M per axis — which must
    // not drive an unbounded counting loop here.
    if ew == 0 || eh == 0 || ew > 16384 || eh > 16384 {
        return None;
    }
    let count = (ew as usize).checked_mul(eh as usize)?;
    if count == 0 || count > 16384usize * 16384 {
        return None;
    }
    // Early size reject from the header dims alone, BEFORE any entropy
    // counting: the retained-peak charge for this image is 6 B per
    // entropy pixel (see `webp_retained_peak`), so a pixel count whose
    // charge alone busts the caller's cap can only ever be rejected
    // downstream — counting up to ~2.7e8 pixels (and a HashMap-free
    // table decode per bit) just to reach that verdict is the DoS this
    // bound removes. `None` propagates as the fail-closed unknown.
    if (count as u64).saturating_mul(6) > cap {
        return None;
    }
    let cache_bits = vp8l_read_color_cache(br)?;
    let mut cache: Option<(u32, Vec<[u8; 4]>)> =
        cache_bits.map(|bits| (u32::from(bits), vec![[0u8; 4]; 1usize << bits]));
    let cache_size = cache_bits.map_or(0u32, |bits| 1u32 << bits);
    let alphabets: [u16; 5] = [280 + cache_size as u16, 256, 256, 256, 40];
    let mut trees: Vec<MiniHuff> = Vec::with_capacity(5);
    for &alphabet in &alphabets {
        trees.push(vp8l_read_huffman_code(br, alphabet)?);
    }
    let cache_insert = |cache: &mut Option<(u32, Vec<[u8; 4]>)>, p: [u8; 4]| {
        if let Some((bits, entries)) = cache.as_mut() {
            let v = (u32::from(p[0]) << 16)
                | (u32::from(p[1]) << 8)
                | u32::from(p[2])
                | (u32::from(p[3]) << 24);
            let idx = (0x1e35a7bdu32.wrapping_mul(v)) >> (32 - *bits);
            if let Some(slot) = entries.get_mut(idx as usize) {
                *slot = p;
            }
        }
    };
    // All-single literal trees consume zero bits per pixel: the whole
    // stream is the same literal, filled directly (the decoder's own fast
    // path does the same) instead of iterating `count` times.
    let single_literal = match (&trees[0], &trees[1], &trees[2], &trees[3]) {
        (
            MiniHuff::Single(green),
            MiniHuff::Single(red),
            MiniHuff::Single(blue),
            MiniHuff::Single(alpha),
        ) if *green < 256 => Some([*red as u8, *green as u8, *blue as u8, *alpha as u8]),
        _ => None,
    };
    if let Some(pixel) = single_literal {
        let max_code = (u32::from(pixel[0]) << 8) | u32::from(pixel[1]);
        return Some(max_code + 1);
    }
    let mut produced = 0usize;
    let mut max_code = 0u32;
    while produced < count {
        let code = mini_read_symbol(br, &trees[0])?;
        if code < 256 {
            let red = mini_read_symbol(br, &trees[1])? as u8;
            let green = code as u8;
            let blue = mini_read_symbol(br, &trees[2])? as u8;
            let alpha = mini_read_symbol(br, &trees[3])? as u8;
            let pixel = [red, green, blue, alpha];
            cache_insert(&mut cache, pixel);
            max_code = max_code.max((u32::from(red) << 8) | u32::from(green));
            produced += 1;
        } else if code < 280 {
            let length = vp8l_copy_value(br, code - 256)?;
            let dist_symbol = mini_read_symbol(br, &trees[4])?;
            let dist_code = vp8l_copy_value(br, dist_symbol)?;
            let dist = vp8l_plane_distance(ew as usize, dist_code);
            if dist == 0 || dist > produced || length > count - produced {
                return None;
            }
            // Streamed copy: advance the count only (see the doc comment —
            // copied pixels duplicate an already-counted origin pixel, and
            // their cache inserts cannot mint an uncounted value).
            produced += length;
        } else {
            let cache = cache.as_ref()?;
            let pixel = *cache.1.get((code - 280) as usize)?;
            max_code = max_code.max((u32::from(pixel[0]) << 8) | u32::from(pixel[1]));
            produced += 1;
        }
    }
    Some(max_code + 1)
}

/// Bounded count of the meta-Huffman groups a VP8L stream declares.
/// `implicit` is `Some((w, h))` for a lossless ALPH stream (no
/// signature/dimension header; dims are the caller's). Transform-bearing
/// streams are counted too: predictor/color/indexing transform substreams
/// are skipped by decoding their (single-group, no-meta) image streams
/// boundedly — exactly the bit consumption the real decoder performs —
/// so the MAIN stream's entropy image is reached and counted regardless
/// of transforms. Bails (`None`) only on unparseable structure.
#[cfg(test)]
fn vp8l_meta_groups(data: &[u8], implicit: Option<(u32, u32)>) -> Option<u32> {
    vp8l_meta_info(data, implicit).map(|(groups, _)| groups)
}

/// Bounded `(meta-Huffman group count, entropy-image pixel count)` for one
/// VP8L stream: the group count of [`vp8l_meta_groups`] plus the main
/// stream's entropy-image dimensions (`0` when no meta image is present —
/// transform substreams' images are decoded only to advance the bit
/// position and are not retained by the decoder, so they do not count).
/// Implicit dims over 16384 on either axis are refused outright (mirrors
/// `read_frame`'s frame-dim cap; the entropy loop refuses them too).
fn vp8l_meta_info(data: &[u8], implicit: Option<(u32, u32)>) -> Option<(u32, u64)> {
    vp8l_meta_info_capped(data, implicit, MAX_TEX_TOTAL_BYTES as u64)
}

/// [`vp8l_meta_info`] with the caller's byte cap threaded into both
/// early rejects (header dims here, entropy dims in
/// [`vp8l_entropy_groups_capped`]).
fn vp8l_meta_info_capped(
    data: &[u8],
    implicit: Option<(u32, u32)>,
    cap: u64,
) -> Option<(u32, u64)> {
    if let Some((w, h)) = implicit {
        if w == 0 || h == 0 || w > 16384 || h > 16384 {
            return None;
        }
    }
    let mut br = Vp8lBits { data, pos: 0 };
    let (mut w, h) = match implicit {
        Some(dims) => dims,
        None => {
            if br.read(8)? != 0x2f {
                return None;
            }
            let w = br.read(14)? + 1;
            let h = br.read(14)? + 1;
            let _alpha_used = br.read(1)?;
            if br.read(3)? != 0 {
                return None;
            }
            (w, h)
        }
    };
    // Early size reject from the header pixel count, BEFORE the
    // transform substreams and the entropy-image counting loop: the
    // RGBA output alone at these dims (4 B/px) busting the caller's
    // cap means every downstream probe under that cap rejects this
    // stream — counting up to ~1.7e7 entropy pixels (each a multi-bit
    // table walk) just to reach that verdict is precisely the
    // wasted-work shape to refuse up front. `None` propagates as the
    // fail-closed unknown.
    if u64::from(w).saturating_mul(u64::from(h)).saturating_mul(4) > cap {
        return None;
    }
    // Transform loop (mirrors image-webp `read_transforms`): each transform
    // type may appear at most once; predictor/color carry a subsampled
    // image substream, indexing carries the palette image plus a width
    // subsampling, subtract-green carries nothing. Substreams are decoded
    // with the same bounded single-group reader as an entropy image
    // (`read_meta = false` in the decoder) purely to advance the bit
    // position to the main stream.
    let subsample = |size: u32, bits: u32| (size + ((1u32 << bits) - 1)) >> bits;
    let mut seen_transform = [false; 4];
    loop {
        if br.read(1)? == 0 {
            break;
        }
        let transform_type = br.read(2)? as usize;
        if seen_transform[transform_type] {
            return None;
        }
        seen_transform[transform_type] = true;
        match transform_type {
            0 | 1 => {
                let size_bits = br.read(3)? + 2;
                let _ = vp8l_entropy_groups_capped(
                    &mut br,
                    subsample(w, size_bits),
                    subsample(h, size_bits),
                    cap,
                )?;
            }
            2 => {}
            3 => {
                let table_size = br.read(8)? + 1;
                let _ = vp8l_entropy_groups_capped(&mut br, table_size, 1, cap)?;
                let bits = if table_size <= 2 {
                    3
                } else if table_size <= 4 {
                    2
                } else if table_size <= 16 {
                    1
                } else {
                    0
                };
                w = subsample(w, bits);
            }
            _ => return None,
        }
    }
    let _main_color_cache = vp8l_read_color_cache(&mut br)?;
    if br.read(1)? == 0 {
        return Some((1, 0));
    }
    let huffman_bits = br.read(3)? + 2;
    let ew = (w + ((1u32 << huffman_bits) - 1)) >> huffman_bits;
    let eh = (h + ((1u32 << huffman_bits) - 1)) >> huffman_bits;
    let groups = vp8l_entropy_groups_capped(&mut br, ew, eh, cap)?;
    Some((groups, u64::from(ew).saturating_mul(u64::from(eh))))
}

/// Public shared meta-Huffman count for other crates' WebP prescans (the
/// photo-api decoder charges groups and entropy-image buffers by exactly
/// the same derivation as [`webp_retained_peak`]): `(group count,
/// entropy-image pixel count)` for one VP8L stream, or `None` when the
/// stream does not parse boundedly (including implicit dims over 16384).
pub fn vp8l_meta_group_info(data: &[u8], implicit: Option<(u32, u32)>) -> Option<(u32, u64)> {
    vp8l_meta_info(data, implicit)
}

/// [`vp8l_meta_group_info`] with the caller's byte cap for the header /
/// entropy early rejects: under a tighter caller budget an oversized
/// stream resolves to `None` from its header dims alone.
pub fn vp8l_meta_group_info_capped(
    data: &[u8],
    implicit: Option<(u32, u32)>,
    cap: u64,
) -> Option<(u32, u64)> {
    vp8l_meta_info_capped(data, implicit, cap)
}

/// Decompressed-profile size of one `iCCP` chunk payload (profile name +
/// method byte + zlib stream), measured by a bounded counting inflate —
/// the same derivation photo-api's decoder prescan uses, with the same
/// 512 MiB ceiling. `None` only on a malformed chunk header (the caller
/// then charges the compressed length only). An INFLATE error returns the
/// bytes counted SO FAR plus one read-buffer allowance: fdeflate
/// allocates the inflated Vec as it goes (a corrupt-Adler stream still
/// allocates the full inflated profile before the png decoder swallows
/// the error), so the partial count is a lower bound on an allocation
/// already made — but the failing call's own output (up to this
/// function's 64 KiB read buffer, discarded uncounted) can exceed it,
/// so 64 KiB is added on the error path rather than undercharging.
fn embedded_iccp_profile_len(chunk_data: &[u8], cap: u64) -> Option<u64> {
    use std::io::Read as _;
    let nul = chunk_data[..chunk_data.len().min(81)]
        .iter()
        .position(|&b| b == 0)?;
    // Empty profile name (NUL at 0): png rejects InvalidKeywordSize
    // (swallowed, no profile retained) — no inflate, compressed only.
    if nul == 0 {
        return None;
    }
    if chunk_data.get(nul + 1) != Some(&0) {
        return None;
    }
    let compressed = chunk_data.get(nul + 2..)?;
    let mut decoder = flate2::read::ZlibDecoder::new(compressed);
    let mut total = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        match decoder.read(&mut buf) {
            Ok(0) => return Some(total),
            Ok(n) => {
                total = total.saturating_add(n as u64);
                if total > cap {
                    return Some(cap);
                }
            }
            Err(_) => return Some(total.saturating_add(64 * 1024)),
        }
    }
}

/// Retained i16 coefficient-block bytes for a JPEG frame whose scans
/// retain full-frame coefficient vectors — progressive (SOF2) frames, and
/// baseline/extended frames whose first scan is partial (see
/// `embedded_jpeg_retained_bound`): the same derivation as photo-api's
/// `progressive_coeff_bytes`:
/// per component MCU-padded DCT blocks at 128 B/block
/// (`ceil(w/(8*h_max)) * hs` by `ceil(h/(8*v_max)) * vs`, ~3 B/px
/// at 4:2:0, ~6 B/px at 4:4:4). A zero sampling nibble is malformed:
/// fail closed at the cap.
fn embedded_progressive_coeff_bytes(w: u32, h: u32, sampling: &[(u32, u32)], cap: u64) -> u64 {
    if sampling.is_empty() {
        return 0;
    }
    let h_max = sampling.iter().map(|c| c.0).max().unwrap_or(0);
    let v_max = sampling.iter().map(|c| c.1).max().unwrap_or(0);
    if h_max == 0 || v_max == 0 {
        return cap;
    }
    let mut total = 0u64;
    for &(hs, vs) in sampling {
        if hs == 0 || vs == 0 {
            return cap;
        }
        // MCU-padded blocks (mirrors photo-api): MCUs are
        // `ceil(w / (8*h_max))` by `ceil(h / (8*v_max))`, each holding
        // `hs*vs` blocks of this component — up to hs-1/vs-1 extra
        // blocks per row/column over the naive per-component ceil.
        let mcus_x = u64::from(w).div_ceil(8 * u64::from(h_max));
        let mcus_y = u64::from(h).div_ceil(8 * u64::from(v_max));
        let blocks = mcus_x
            .saturating_mul(u64::from(hs))
            .saturating_mul(mcus_y.saturating_mul(u64::from(vs)));
        total = total.saturating_add(blocks.saturating_mul(128));
        if total >= cap {
            return cap;
        }
    }
    total
}

/// Retained bytes for an embedded JPEG beyond its native + RGBA buffers,
/// mirroring photo-api's prescan: the whole-input copy (`read_to_end`
/// at decoder construction, retained for the decode), the APP segment
/// copies zune-jpeg makes during header decode and retains in its info
/// struct through `decode_into` (APP1 Exif/XMP/Extended-XMP — the
/// extended form is copied twice, segment + reassembled Vec — APP2
/// ICC/gain-map/MPF, APP13 IPTC), and retained i16 coefficient blocks:
/// always for a progressive (SOF2) frame, and for a baseline/extended
/// frame whose first scan (SOS) carries fewer components than the frame
/// (zune retains full-frame coefficient vectors on a partial first scan).
/// The marker search mirrors zune-jpeg's header loop byte-for-byte
/// (verified against the vendored zune-jpeg 0.5 `decode_headers_internal`
/// / `parse_marker_inner`): non-FF junk bytes between segments are
/// skipped (non-strict mode), FF fill bytes are skipped, an FF00-stuffed
/// byte drops the following byte as junk, and TEM/RST/SOI plus every
/// other unhandled marker are LENGTH-skipped exactly like zune's UNKNOWN
/// arm (RST markers carry a length there — they are not standalone). Only
/// SOF0/SOF1/SOF2 record a frame (zune rejects other SOF markers), so a
/// fake SOF3.. segment cannot shadow the real SOF2 dims/coeffs. The
/// segment walk is bounded (per-run BYTE budget, junk/fill scan
/// budget 1 MiB, entropy budget the cap) and continues between scans
/// (inter-scan APP copies are retained like header ones); not reaching
/// EOI fails closed at the cap (uncounted APP segments might still be
/// copied).
/// Entropy-coded scan-data skip after an SOS payload (mirrors
/// photo-api's `jpeg_entropy_next_marker`): FF00-stuffed bytes and RSTn
/// markers are scan data, FF fill is skipped, any other FF-prefixed
/// byte is the next marker. `None` on EOF or budget exhaustion.
fn embedded_jpeg_entropy_next_marker(raw: &[u8], pos: &mut usize, budget: &mut u64) -> Option<u8> {
    let mut in_ff = false;
    loop {
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        let b = *raw.get(*pos)?;
        *pos += 1;
        if !in_ff {
            if b == 0xFF {
                in_ff = true;
            }
            continue;
        }
        if b == 0xFF {
            continue;
        }
        in_ff = false;
        match b {
            0x00 | 0xD0..=0xD7 => continue,
            marker => return Some(marker),
        }
    }
}

/// Charge model for an APP segment kind zune OVERWRITES in its info
/// struct (`exif_data`, `xmp_data`, `iptc_data`,
/// `multi_picture_information` are `Option<Vec<u8>>` assignments, not
/// pushes): the retained charge is the latest segment's copy, but the
/// peak includes the transient moment where the old Vec and the new
/// Vec coexist during assignment (`old + new`). Charging every segment
/// cumulatively (the old model) overstates retention for repeated
/// segments of these kinds; push-accumulated kinds (ICC chunks,
/// gain-map infos, Extended-XMP segments) keep the cumulative charge.
#[derive(Default)]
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

/// Per-component zune-jpeg scratch retained through decode, ported from
/// photo-api's `jpeg_scratch_bytes` (mirroring `Components::
/// setup_upsample_scanline` + the per-scan `raw_coeff` allocation + the
/// shared upsampler scratch space, all `i16`): `raw_coeff` is
/// `width_stride * vs * 8` samples, `row`/`row_up` are
/// `width_stride * vs` each, `first_row_upsample_dest` is
/// `vs * width_stride * ratio`, and `upsample_dest` is
/// `width_stride * ratio * fix * 8`, the last four only for subsampled
/// frames; `width_stride` is `hs * ceil(w / (8*h_max_prefix)) * 8` with
/// `h_max_prefix` the running maximum of `hs` up to this component
/// (zune's `setup_component_params` folds each component into
/// `h_max`/`mcu_x` in order and freezes its stride there — a later
/// component raising `h_max` does not shrink earlier strides) and
/// `ratio` is the final-maxima factor `(h_max/hs) * (v_max/vs)`. A zero
/// sampling nibble is malformed: fail closed at the cap.
fn embedded_jpeg_scratch_bytes(w: u32, sampling: &[(u32, u32)], cap: u64) -> u64 {
    if sampling.is_empty() {
        return 0;
    }
    let h_max = sampling.iter().map(|c| c.0).max().unwrap_or(0);
    let v_max = sampling.iter().map(|c| c.1).max().unwrap_or(0);
    if h_max == 0 || v_max == 0 {
        return cap;
    }
    let interleaved = h_max != 1 || v_max != 1;
    // zune's annoying-bug correction trigger: luma (first component)
    // sampled 2x in either direction.
    let luma_gt_1 = sampling[0].0 == 2 || sampling[0].1 == 2;
    let mut total = 0u64;
    let mut max_stride = 0u64;
    let mut prefix_h_max = 0u64;
    for (idx, &(hs, vs)) in sampling.iter().enumerate() {
        if hs == 0 || vs == 0 {
            return cap;
        }
        prefix_h_max = prefix_h_max.max(u64::from(hs));
        let mcus_x = u64::from(w).div_ceil(8 * prefix_h_max);
        let width_stride = u64::from(hs).saturating_mul(mcus_x).saturating_mul(8);
        max_stride = max_stride.max(width_stride);
        let (hs, vs) = (u64::from(hs), u64::from(vs));
        // raw_coeff: one MCU row of i16 coefficients.
        total = total.saturating_add(width_stride.saturating_mul(vs).saturating_mul(8 * 2));
        if interleaved {
            let ratio = (u64::from(h_max) / hs).saturating_mul(u64::from(v_max) / vs);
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
            // upsample_dest.
            total = total.saturating_add(
                width_stride
                    .saturating_mul(ratio)
                    .saturating_mul(fix)
                    .saturating_mul(8 * 2),
            );
        }
        if total >= cap {
            return cap;
        }
    }
    if interleaved {
        // Shared upsampler scratch space (one buffer, widest stride).
        total = total.saturating_add(max_stride.saturating_mul(8 * 2));
    }
    total.min(cap)
}

fn embedded_jpeg_retained_bound(raw: &[u8], cap: u64) -> u64 {
    const XMP_PREFIX: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
    const EXT_XMP_PREFIX: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
    const HDR_META_PREFIX: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0";
    const IPTC_PREFIX: &[u8] = b"Photoshop 3.0\0";
    let mut header_metadata: u64 = 0;
    // APP entry-Vec counts (ICC / gain-map / extended-XMP): their slot
    // overhead is charged once at finalize at the Vecs' doubling
    // CAPACITY (`png_capacity_bound(count) * slot`), mirroring
    // photo-api's prescan — not a flat per-entry slot in the walk.
    let mut icc_entries: u64 = 0;
    let mut gainmap_entries: u64 = 0;
    let mut ext_xmp_entries: u64 = 0;
    // Overwritten-singleton APP kinds (see `OverwrittenCharge`).
    let mut exif_charge = OverwrittenCharge::default();
    let mut xmp_charge = OverwrittenCharge::default();
    let mut mpf_charge = OverwrittenCharge::default();
    let mut iptc_charge = OverwrittenCharge::default();
    let mut coeff_bytes: u64 = 0;
    let mut scratch_bytes: u64 = 0;
    let mut finished = false;
    // First real SOF0/SOF1/SOF2: marker, component count, sampling, dims.
    let mut sof_marker: Option<u8> = None;
    let mut sof_num_components: usize = 0;
    let mut sof_sampling: Vec<(u32, u32)> = Vec::new();
    let mut sof_dims: (u32, u32) = (0, 0);
    let mut pos = 2usize; // past SOI
    let mut scan_budget: usize = 1 << 20;
    // Byte-scan resync to the next marker, mirroring zune's loop: find an
    // FF, skip the FF/00 fill run after it, and accept the next byte as a
    // marker only when the run's last byte is FF (an FF00-stuffed byte
    // drops the following byte as junk). `None` on EOF; budget exhaustion
    // is reported by the caller via the returned `false` flag slot.
    fn next_marker(raw: &[u8], pos: &mut usize, budget: &mut usize) -> Option<u8> {
        loop {
            let mut found_ff = false;
            while *budget > 0 {
                *budget -= 1;
                let b = *raw.get(*pos)?;
                *pos += 1;
                if b == 0xFF {
                    found_ff = true;
                    break;
                }
            }
            if !found_ff {
                return None;
            }
            let mut prev = 0xFFu8;
            loop {
                if *budget == 0 {
                    return None;
                }
                *budget -= 1;
                let b = *raw.get(*pos)?;
                *pos += 1;
                if b == 0xFF || b == 0x00 {
                    prev = b;
                    continue;
                }
                if prev == 0xFF {
                    return Some(b);
                }
                // FF00-stuffed: drop this byte as junk, resume scanning.
                break;
            }
        }
    }
    // Inter-scan walk (mirrors photo-api): zune keeps parsing markers
    // between scans and push-accumulates APP copies into never-cleared
    // info Vecs, so APP segments after the first SOS count too. The
    // per-run budget is measured in BYTES (each segment's marker +
    // length + payload), mirroring zune's header loop, which is
    // unlimited in segment COUNT within the input bytes: an ICC
    // profile split into more than 256 APP2 segments is retained by
    // zune exactly like a shorter one, so the old 256-segment count
    // cap here failed the bound closed far below zune's own retention.
    // The byte budget resets after each SOS payload; entropy data is
    // skipped under its own byte budget.
    let mut entropy_budget: u64 = cap;
    let mut pending_marker: Option<u8> = None;
    let mut saw_sos = false;
    let mut run_bytes: u64 = 0;
    // TOTAL segment cap across all inter-scan cycles (the per-run
    // byte budget above resets at every SOS): zune push-accumulates APP
    // copies into never-cleared Vecs across unlimited cycles, so past
    // this many total segments the charge fails closed at the cap
    // instead of walking (and retaining) unbounded cycles.
    let mut total_segments = 0usize;
    while run_bytes <= cap {
        total_segments += 1;
        if total_segments > (1 << 20) {
            return cap;
        }
        let marker = match pending_marker.take() {
            Some(m) => m,
            None => match next_marker(raw, &mut pos, &mut scan_budget) {
                Some(m) => m,
                None => break,
            },
        };
        match marker {
            0xD9 => {
                finished = true;
                break;
            }
            0xDA => {
                // SOS Ns (first payload byte): a baseline/extended frame
                // whose first scan has fewer components than the frame
                // retains full-frame coefficient blocks, like SOF2.
                // (First scan only; later scans fall through to the
                // generic length-skip below.)
                if !saw_sos && sof_marker.is_some_and(|m| m != 0xC2) {
                    if let Some(len_bytes) = raw.get(pos..pos + 2) {
                        let seg_len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]);
                        if seg_len >= 3 {
                            if let Some(&ns) = raw.get(pos + 2) {
                                if (ns as usize) < sof_num_components {
                                    coeff_bytes = embedded_progressive_coeff_bytes(
                                        sof_dims.0,
                                        sof_dims.1,
                                        &sof_sampling,
                                        cap,
                                    );
                                }
                            }
                        }
                    }
                }
                saw_sos = true;
            }
            _ => {}
        }
        // Every other marker — TEM (0x01), RSTn, repeated SOI, SOF3+,
        // DAC/DNL, APP, DQT/DHT, COM, unknown — is length-skipped,
        // mirroring zune's UNKNOWN arm.
        let Some(len_bytes) = raw.get(pos..pos + 2) else {
            return cap;
        };
        let seg_len = u64::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
        if seg_len < 2 {
            return cap;
        }
        pos += 2;
        // Per-run byte budget: this segment's marker (2 B) + its
        // length+payload (`seg_len` bytes) from the input.
        run_bytes = run_bytes.saturating_add(seg_len + 2);
        let payload_len = (seg_len - 2) as usize;
        let payload_start = pos;
        let payload_end = payload_start.saturating_add(payload_len);
        let peek = |n: usize| -> &[u8] {
            let end = payload_start
                .saturating_add(n)
                .min(payload_end)
                .min(raw.len());
            &raw[payload_start..end]
        };
        match marker {
            0xE1 => {
                if peek(EXT_XMP_PREFIX.len()).starts_with(EXT_XMP_PREFIX) {
                    // Extended-XMP segment entry retained per segment in
                    // zune's `extended_xmp_segments`: slot (56 B: two u32
                    // fields + guid/data Vec slots) + the 32 B guid Vec +
                    // the data Vec at alloc-rounded capacity. The data
                    // follows the 44 B segment header (guid 32 + total
                    // size 4 + offset 8) after the prefix.
                    let after_prefix =
                        (payload_len as u64).saturating_sub(EXT_XMP_PREFIX.len() as u64);
                    let data_len = after_prefix.saturating_sub(44);
                    // Slot overhead (56 B struct + 32 B guid Vec) is
                    // charged at finalize at Vec capacity (see
                    // `ext_xmp_entries`); zune pushes an entry only
                    // with a full segment header (guid+total+offset).
                    if after_prefix >= 40 {
                        ext_xmp_entries = ext_xmp_entries.saturating_add(1);
                    }
                    header_metadata = header_metadata.saturating_add(png_capacity_bound(data_len));
                    // Reassembled Extended-XMP Vec: a second retained copy.
                    header_metadata = header_metadata.saturating_add(after_prefix);
                } else if peek(6).starts_with(b"Exif\0\0") {
                    // Prefix-only segments charge nothing and must NOT
                    // observe(0): zune assigns nothing for a segment
                    // carrying exactly its prefix, and observe(0) would
                    // reset `latest` to 0, undercharging the next
                    // segment's old+new transient peak (photo-api twin).
                    if payload_len > 6 {
                        exif_charge.observe((payload_len as u64).saturating_sub(6));
                    }
                } else if peek(XMP_PREFIX.len()).starts_with(XMP_PREFIX) {
                    if payload_len > XMP_PREFIX.len() {
                        xmp_charge
                            .observe((payload_len as u64).saturating_sub(XMP_PREFIX.len() as u64));
                    }
                }
            }
            0xE2 => {
                // Each ICC segment is retained as an `ICCChunk` (32 B
                // slot) holding a heap copy of its data in zune's
                // never-cleared `icc_data` — across unlimited inter-scan
                // cycles — so charge the data at alloc-rounded capacity
                // plus the slot, not the payload alone. Gain-map
                // segments similarly retain a `GainMapInfo` entry
                // (24 B slot + data Vec) per segment.
                if peek(14).starts_with(b"ICC_PROFILE\0") {
                    let data_len = (payload_len as u64).saturating_sub(14);
                    // 32 B slot charged at finalize at Vec capacity;
                    // an entry is pushed only with data present.
                    if data_len > 0 {
                        icc_entries = icc_entries.saturating_add(1);
                    }
                    header_metadata = header_metadata.saturating_add(png_capacity_bound(data_len));
                } else if peek(HDR_META_PREFIX.len()).starts_with(HDR_META_PREFIX) {
                    let extra = (payload_len as u64).saturating_sub(HDR_META_PREFIX.len() as u64);
                    // 24 B slot charged at finalize at Vec capacity;
                    // an entry is pushed for a versions-only remainder
                    // or longer.
                    if extra >= 4 {
                        gainmap_entries = gainmap_entries.saturating_add(1);
                    }
                    let charge = if extra > 4 {
                        png_capacity_bound(extra)
                    } else if extra == 4 {
                        0 // versions-only entry: slot only (finalize)
                    } else {
                        extra
                    };
                    header_metadata = header_metadata.saturating_add(charge);
                } else if peek(4).starts_with(b"MPF\0") {
                    if payload_len > 4 {
                        mpf_charge.observe((payload_len as u64).saturating_sub(4));
                    }
                }
            }
            0xED => {
                if peek(IPTC_PREFIX.len()).starts_with(IPTC_PREFIX)
                    && payload_len > IPTC_PREFIX.len()
                {
                    iptc_charge
                        .observe((payload_len as u64).saturating_sub(IPTC_PREFIX.len() as u64));
                }
            }
            _ => {}
        }
        if matches!(marker, 0xC0 | 0xC1 | 0xC2) {
            // Validate the recorded frame the way zune's frame-header
            // parse does (mirroring photo-api's prescan): precision 8,
            // nonzero dims, 1..=4 components (photo-api's twin accepts
            // 2-component frames too; >4 is rejected), seg_len == 8 +
            // 3*ncomp, sampling hs in {1,2,4}, vs in 1..=4, quant table
            // < 4, and no second SOF. Any failure fails the bound closed
            // at the cap.
            if sof_marker.is_some() || payload_len < 6 {
                return cap;
            }
            sof_marker = Some(marker);
            let Some(sof) = raw.get(payload_start..payload_start + 6) else {
                return cap;
            };
            let height = u32::from(u16::from_be_bytes([sof[1], sof[2]]));
            let width = u32::from(u16::from_be_bytes([sof[3], sof[4]]));
            let num_components = sof[5] as usize;
            let header_valid = sof[0] == 8
                && width > 0
                && height > 0
                && (1..=4).contains(&num_components)
                && seg_len == 8 + 3 * num_components as u64;
            if !header_valid {
                return cap;
            }
            let want = num_components * 3;
            let Some(comps) = raw.get(payload_start + 6..payload_start + 6 + want) else {
                return cap;
            };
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
                return cap;
            }
            sof_dims = (width, height);
            sof_num_components = num_components;
            sof_sampling = sampling;
            scratch_bytes = embedded_jpeg_scratch_bytes(width, &sof_sampling, cap);
            if marker == 0xC2 {
                coeff_bytes = embedded_progressive_coeff_bytes(width, height, &sof_sampling, cap);
            }
        }
        if payload_end > raw.len() {
            return cap;
        }
        pos = payload_end;
        if marker == 0xDA {
            // Walk entropy data to the next marker and keep counting
            // segments; EOF/budget exhaustion before EOI fails closed.
            match embedded_jpeg_entropy_next_marker(raw, &mut pos, &mut entropy_budget) {
                Some(next) => {
                    pending_marker = Some(next);
                    run_bytes = 0;
                    continue;
                }
                None => return cap,
            }
        }
    }
    if !finished {
        return cap;
    }
    // APP entry-Vec slot overhead, per kind (ICCChunk 32 B,
    // GainMapInfo 24 B, ExtendedXmpSegment 56 B + 32 B guid Vec). The
    // ICC/GainMap Vecs are push-grown: at the final doubling growth
    // the old half-capacity buffer coexists with the new one, so they
    // charge the Vec GROWTH PEAK in slots
    // (`png_vec_growth_peak_elems(count) * slot` — effectively 48 B /
    // 36 B per capacity slot) instead of capacity alone.
    header_metadata = header_metadata
        .saturating_add(png_vec_growth_peak_elems(icc_entries).saturating_mul(32))
        .saturating_add(png_vec_growth_peak_elems(gainmap_entries).saturating_mul(24))
        .saturating_add(png_capacity_bound(ext_xmp_entries).saturating_mul(56 + 32));
    let overwritten_total = exif_charge
        .charge()
        .saturating_add(xmp_charge.charge())
        .saturating_add(mpf_charge.charge())
        .saturating_add(iptc_charge.charge());
    // Whole-input copy charged at its doubling-GROWTH PEAK
    // (`jpeg_read_to_end_peak`: next_pow2 + half), not its length —
    // a just-over-256 MiB input peaks near 768 MiB while its length
    // charges ~257 MiB (photo-api twin).
    jpeg_read_to_end_peak(raw.len() as u64)
        .saturating_add(header_metadata)
        .saturating_add(overwritten_total)
        .saturating_add(coeff_bytes)
        .saturating_add(scratch_bytes)
        .min(cap)
}

/// Retained bytes for an embedded GIF beyond its native + RGBA buffers,
/// mirroring photo-api's GIF prescan: for the first frame, the image
/// crate's temporary subframe buffer (4 B/px) when the frame cannot be
/// written directly into the canvas, plus the gif crate
/// `PixelConverter`'s indexed staging (whole frame at 1 B/px for a
/// non-interlaced frame — direct-write frames included — one row for
/// an interlaced frame); plus the XMP/ICC application-extension Vecs
/// accumulated at `read_info` and retained through the decode (each
/// capped at the gif crate's 50,000,000-byte per-Vec limit).
fn embedded_gif_retained_bound(raw: &[u8], cap: u64) -> u64 {
    const GIF_VEC_CAP: u64 = 50_000_000;
    const XMP_APP_ID: &[u8] = b"XMP DataXMP";
    const ICC_APP_ID: &[u8] = b"ICCRGBG1012";
    let Some(lsd) = raw.get(6..11) else {
        return 0;
    };
    let canvas_w = u64::from(u16::from_le_bytes([lsd[0], lsd[1]]));
    let canvas_h = u64::from(u16::from_le_bytes([lsd[2], lsd[3]]));
    let mut rel = 13usize;
    if lsd[4] & 0x80 != 0 {
        rel = rel.saturating_add(3 * (1usize << ((lsd[4] & 0x07) + 1)));
    }
    let mut xmp_peak = 0u64;
    let mut icc_peak = 0u64;
    let extension_total = |xmp_peak: u64, icc_peak: u64| -> u64 {
        // Charge Vec CAPACITY at the amortized-doubling worst case
        // (~2×len), then the 1.5× GROWTH TRANSIENT on top of that
        // capacity, mirroring photo-api's GIF prescan: the gif crate
        // grows these Vecs with `try_reserve` per sub-block — the first
        // allocation is exactly the first chunk, later growth doubles —
        // so a final length `len` from a non-power-of-two first chunk
        // can hold a ~2·len buffer (a 6.5 MiB-length Vec can hold a
        // ~13 MiB buffer). At that final growth the old (~len) and new
        // (~2·len) buffers coexist, so the peak is 1.5× the capacity
        // bound (~3·len worst case, e.g. len 256 grown in 255-byte
        // chunks peaks at 255 + 510 = 765) — charging only the 2·len
        // capacity undercounted the transient the decoder allocates.
        // Small Vecs floor at the 8-byte minimum allocation.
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
            return cap;
        }
        budget -= 1;
        let Some(&sep) = raw.get(rel) else {
            return extension_total(xmp_peak, icc_peak).min(cap);
        };
        rel += 1;
        match sep {
            0x3B => return extension_total(xmp_peak, icc_peak).min(cap),
            0x21 => {
                let Some(&label) = raw.get(rel) else {
                    return extension_total(xmp_peak, icc_peak).min(cap);
                };
                rel += 1;
                let is_app = label == 0xFF;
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
                        return cap;
                    }
                    budget -= 1;
                    let Some(&sz) = raw.get(rel) else {
                        return extension_total(xmp_peak, icc_peak).min(cap);
                    };
                    rel += 1;
                    if sz == 0 {
                        // Terminator sub-block: the gif crate still
                        // processes it through the XMP arm
                        // (`try_reserve(1)` + a 0 length-byte push), so
                        // it counts toward the retained XMP length (and
                        // can trigger the final doubling the capacity
                        // charge above bounds). ICC reserves 0 here.
                        if app_kind == Some(AppKind::Xmp) {
                            xmp_cur = xmp_cur.saturating_add(1).min(GIF_VEC_CAP);
                            xmp_peak = xmp_peak.max(xmp_cur);
                        }
                        break;
                    }
                    if is_app && first_sub_block {
                        first_sub_block = false;
                        if sz == 11 {
                            if let Some(ident) = raw.get(rel..rel + 11) {
                                if ident == XMP_APP_ID {
                                    app_kind = Some(AppKind::Xmp);
                                    xmp_cur = 0;
                                } else if ident == ICC_APP_ID {
                                    app_kind = Some(AppKind::Icc);
                                    icc_cur = 0;
                                }
                            }
                        }
                    } else if let Some(kind) = app_kind {
                        match kind {
                            AppKind::Xmp => {
                                xmp_cur = xmp_cur
                                    .saturating_add(1)
                                    .saturating_add(u64::from(sz))
                                    .min(GIF_VEC_CAP);
                                xmp_peak = xmp_peak.max(xmp_cur);
                            }
                            AppKind::Icc => {
                                icc_cur = icc_cur.saturating_add(u64::from(sz)).min(GIF_VEC_CAP);
                                icc_peak = icc_peak.max(icc_cur);
                            }
                        }
                    }
                    rel = rel.saturating_add(usize::from(sz));
                }
            }
            0x2C => {
                let Some(desc) = raw.get(rel..rel + 9) else {
                    return extension_total(xmp_peak, icc_peak).min(cap);
                };
                let left = u64::from(u16::from_le_bytes([desc[0], desc[1]]));
                let top = u64::from(u16::from_le_bytes([desc[2], desc[3]]));
                let w = u64::from(u16::from_le_bytes([desc[4], desc[5]]));
                let h = u64::from(u16::from_le_bytes([desc[6], desc[7]]));
                let interlaced = desc[8] & 0x40 != 0;
                let direct = left == 0 && w == canvas_w && top.saturating_add(h) <= canvas_h;
                let frame_px = w.saturating_mul(h);
                let indexed = if interlaced { w } else { frame_px };
                let subframe = if direct {
                    indexed
                } else {
                    frame_px.saturating_mul(4).saturating_add(indexed)
                };
                return subframe
                    .saturating_add(extension_total(xmp_peak, icc_peak))
                    .min(cap);
            }
            _ => return extension_total(xmp_peak, icc_peak).min(cap),
        }
    }
}

/// Reflected CRC-32 table (IEEE polynomial, as PNG chunk CRCs use);
/// mirrors photo-api's `png_chunk_crc_valid`.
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

/// Whether the PNG chunk whose length field sits at `rel` in `raw`
/// (declared data length `chunk_len`) carries a valid CRC over its
/// type + data. The png decoder validates the CRC while reading a
/// chunk and skips the ancillary parse entirely on a mismatch, so a
/// bad-CRC `iCCP`/`eXIf` never sets the decoder's seen state and a
/// following good chunk is still the first (inflated/cloned/charged).
/// Truncated chunks (data or CRC bytes past the buffer) are invalid:
/// charged compressed-only and never marked seen.
fn embedded_png_chunk_crc_valid(raw: &[u8], rel: usize, chunk_len: usize) -> bool {
    let Some(type_start) = rel.checked_add(4) else {
        return false;
    };
    let Some(data_start) = type_start.checked_add(4) else {
        return false;
    };
    let Some(data_end) = data_start.checked_add(chunk_len) else {
        return false;
    };
    let Some(crc_end) = data_end.checked_add(4) else {
        return false;
    };
    if crc_end > raw.len() {
        return false;
    }
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in &raw[type_start..data_end] {
        let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
        crc = PNG_CRC_TABLE[idx] ^ (crc >> 8);
    }
    let stored = u32::from_be_bytes([
        raw[data_end],
        raw[data_end + 1],
        raw[data_end + 2],
        raw[data_end + 3],
    ]);
    stored == crc ^ 0xFFFF_FFFF
}

/// Capacity a doubling-grown Vec holds for `len` bytes: the next power
/// of two at/above the length (0 for empty). Mirrors photo-api's PNG
/// ancillary model exactly (same constants): the png decoder's chunk,
/// profile and string buffers retain CAPACITY, not length.
fn png_capacity_bound(len: u64) -> u64 {
    if len == 0 {
        0
    } else {
        len.next_power_of_two()
    }
}

/// Peak bytes while a doubling-grown Vec reaches `len`: capacity +
/// capacity/2 (the new buffer coexists with the old at the final
/// `reserve_exact` growth). Mirrors photo-api.
fn png_growth_peak(len: u64) -> u64 {
    let cap = png_capacity_bound(len);
    cap.saturating_add(cap / 2)
}

/// Peak element slots while a push-grown Vec of entry structs reaches
/// `count` entries: at the final doubling growth the old
/// (half-capacity) buffer coexists with the new `next_pow2(count)`
/// buffer, so the peak is `final_cap + final_cap / 2` slots — the
/// element-count twin of [`png_growth_peak`]. Charged for the png
/// iTXt Vec, whose push-reallocation transient the retained-capacity
/// charge alone undercounts. Mirrors photo-api.
fn png_vec_growth_peak_elems(count: u64) -> u64 {
    let cap = png_capacity_bound(count);
    cap.saturating_add(cap / 2)
}

/// Peak bytes while a whole-input `read_to_end` buffer grows to
/// `len`: std Vec growth doubles capacity at the final reserve, so
/// the old (half-capacity) and new (full-capacity) buffers coexist —
/// the same old+new model as [`png_growth_peak`] (`next_pow2(len)`
/// plus half of it). Mirrors photo-api's JPEG whole-input charge.
fn jpeg_read_to_end_peak(len: u64) -> u64 {
    png_growth_peak(len)
}

/// Growth transient of the ONE reused raw chunk buffer for a chunk of
/// `chunk_len`, telescoping across chunks: only a new maximum length
/// grows the buffer, by the positive delta between successive growth
/// peaks. Smaller chunks reuse the grown buffer for free. Mirrors
/// photo-api's `raw_growth_delta`.
fn raw_growth_delta(max_so_far: &mut u64, chunk_len: u64) -> u64 {
    if chunk_len > *max_so_far {
        let delta = png_growth_peak(chunk_len).saturating_sub(png_growth_peak(*max_so_far));
        *max_so_far = chunk_len;
        delta
    } else {
        0
    }
}

/// Peak while fdeflate's `decompress_to_vec_bounded` inflates a profile
/// of `len` bytes: it grows the output Vec in fixed 32 KiB resize steps
/// (reallocating copy-on-grow), so at the peak the retained capacity
/// (`next_pow2(len)`) coexists with the already-inflated `len` bytes of
/// old buffer — old+new ≈ capacity + len, materially above the
/// doubling-growth peak (`1.5 * capacity`) the chunk buffer charges
/// (e.g. a 256 MiB profile peaks at 512 MiB on this model alone).
fn iccp_inflate_peak(len: u64) -> u64 {
    png_capacity_bound(len).saturating_add(len)
}

/// Per-entry `Info` overhead retained beyond payload bytes (text-chunk
/// structs, Vec slots, heap-string bookkeeping): 112 B per counted
/// ancillary entry, mirroring photo-api. Millions of minimal entries
/// otherwise charge only their few payload bytes while retaining
/// hundreds of MiB of entry structs.
const PNG_ENTRY_OVERHEAD_BYTES: u64 = 112;

/// Structural validity of a PNG text-chunk payload, mirroring
/// photo-api's `png_text_chunk_validity` (vendored png's
/// `split_keyword`/`parse_text`/`parse_ztxt`/`parse_itxt` gates, whose
/// format errors are benign: the chunk is dropped, never retained):
/// keyword NUL with length 1..=79, zTXt method byte 0, iTXt compression
/// flag 0/1 with method 0 when compressed, an ASCII language tag, a
/// UTF-8 translated keyword, and UTF-8 uncompressed text.
fn embedded_png_text_valid(data: &[u8], ty: &[u8]) -> bool {
    let Some(nul) = data.iter().position(|&b| b == 0) else {
        return false;
    };
    if !(1..=79).contains(&nul) {
        return false;
    }
    let rest = &data[nul + 1..];
    match ty {
        b"tEXt" => true,
        b"zTXt" => rest.first() == Some(&0),
        b"iTXt" => {
            let Some(&flag) = rest.first() else {
                return false;
            };
            if !matches!(flag, 0 | 1) {
                return false;
            }
            let Some(&method) = rest.get(1) else {
                return false;
            };
            if flag == 1 && method != 0 {
                return false;
            }
            let after_flag = &rest[2..];
            let Some(lang_nul) = after_flag.iter().position(|&b| b == 0) else {
                return false;
            };
            if !after_flag[..lang_nul].iter().all(|&b| b < 128) {
                return false;
            }
            let after_lang = &after_flag[lang_nul + 1..];
            let Some(key_nul) = after_lang.iter().position(|&b| b == 0) else {
                return false;
            };
            if std::str::from_utf8(&after_lang[..key_nul]).is_err() {
                return false;
            }
            if flag == 0 && std::str::from_utf8(&after_lang[key_nul + 1..]).is_err() {
                return false;
            }
            true
        }
        _ => true,
    }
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
/// coexisting (`initial + 2*initial`). Twin of photo-api's
/// `png_keyword_string_peak` (79-byte keyword with 1 high byte peaks
/// at 237, not the next-pow2-of-expanded 192; 79 all-high also peaks
/// at 237, not 384).
fn embedded_png_keyword_string_peak(keyword_len: u64, high: u64) -> u64 {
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

/// Extra charge for a text chunk's keyword `String` ON TOP OF the
/// whole-chunk copy charge (which already contains the keyword's
/// Latin-1 bytes): the keyword String's doubling-growth PEAK
/// ([`embedded_png_keyword_string_peak`]) net of its Latin-1 length —
/// NOT merely its exact byte growth (the high-byte count, which
/// undercharged sparse-high keywords: a 79-byte keyword with one high
/// byte peaks at 237 B, i.e. +158 over its Latin-1 length inside the
/// copy, not +1). With no NUL in the first 79 bytes (a truncated
/// chunk whose keyword is not yet readable) the maximum
/// valid-keyword peak net of its length (79 all-high: 237 − 79) is
/// charged fail-closed.
/// Peak retained bytes of vendored png's `UnfilteringBuffer` for an
/// IHDR of `width`×`height` at the given bit depth / color type —
/// twin of photo-api's `png_unfilter_buffer_peak`: the `data_stream`
/// Vec peaks near `shift_back_limit + one row + one 8 KiB growth
/// step` (and never past the whole raw frame), charged at the
/// doubling-growth peak, plus one scratch row. An IHDR png itself
/// rejects (zero dimensions, unknown bit depth/color type) never
/// reaches the allocation (`parse_ihdr` validates before
/// `Reader::read_info` constructs the buffer), so it charges 0 here
/// rather than photo-api's fail-closed sentinel — the decode below
/// still rejects it before constructing anything.
fn embedded_png_unfilter_buffer_peak(
    width: u32,
    height: u32,
    bit_depth: u64,
    color_type: u64,
) -> u64 {
    let samples: u64 = match color_type {
        0 | 3 => 1,
        2 => 3,
        4 => 2,
        6 => 4,
        _ => return 0,
    };
    if !matches!(bit_depth, 1 | 2 | 4 | 8 | 16) || width == 0 || height == 0 {
        return 0;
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

fn embedded_png_keyword_growth(data: &[u8]) -> u64 {
    let scan = &data[..data.len().min(79)];
    match scan.iter().position(|&b| b == 0) {
        Some(nul) => {
            let high = scan[..nul].iter().filter(|&&b| b >= 0x80).count() as u64;
            embedded_png_keyword_string_peak(nul as u64, high).saturating_sub(nul as u64)
        }
        None => embedded_png_keyword_string_peak(79, 79).saturating_sub(79),
    }
}

/// Extra retained bytes an embedded PNG/JPEG/GIF holds beyond its native +
/// RGBA buffers, mirroring photo-api's decoder prescan (same 512 MiB
/// ceiling): a JPEG's whole-input copy plus APP metadata copies and
/// progressive coefficients (see `embedded_jpeg_retained_bound`), a
/// GIF's subframe/converter staging plus XMP/ICC extension Vecs (see
/// `embedded_gif_retained_bound`), and a PNG's ancillary retention
/// measured like photo-api: the walk runs to `IEND` (not just to the
/// first IDAT), charging inter-IDAT retained ancillary like pre-IDAT
/// ones — `iCCP` at compressed-buffer + decompressed-profile growth
/// peaks (both buffers coexist through the inflate; after IDAT begins
/// png rejects it, so it charges the raw-buffer growth delta alone),
/// `zTXt`/`iTXt` at raw growth delta + retained compressed copy at its
/// exact length plus the keyword String's doubling-growth PEAK net
/// of its Latin-1 length (see [`embedded_png_keyword_growth`]; no
/// phantom whole-chunk capacity charge), `tEXt` at raw growth
/// delta + retained-text growth
/// peak (up to 2 B/byte expanded), `eXIf` at raw growth delta + TWO
/// copies (retained buffer + `orientation()` clone), the fixed-size
/// Process chunks at raw growth delta alone — every counted entry also charged
/// [`PNG_ENTRY_OVERHEAD_BYTES`] (flat for `iCCP`/`eXIf`; for the text
/// kinds per-kind Vec: iTXt at its push-growth peak slots, `zTXt`/`tEXt`
/// capacity-bound — each times `PNG_ENTRY_OVERHEAD_BYTES`), and
/// the chunk walk capped at 1<<20 chunks (fail closed past it) like
/// photo-api. The reused raw chunk buffer's growth is charged ONCE
/// telescopically ([`raw_growth_delta`]), not per chunk. The one
/// plus the `UnfilteringBuffer` peak sized from the IHDR (twin of
/// photo-api's `png_unfilter_bytes`). The one
/// exception to walking to `IEND`: chunks after the FINAL IDAT are
/// never read by a single-frame decode beyond peeking the first such
/// chunk's header (the decoder stops there), so that first post-final
/// chunk charges header-only (0) and the walk stops. `0` for other
/// formats. Published for the renderer's container-image decode path,
/// which pre-charges this bound before constructing its decoder (the
/// in-crate container path in `decode_tex_mipmap_to_rgba8_with_dims`
/// already charges it before `into_decoder`).
pub fn embedded_retained_bound(raw: &[u8]) -> u64 {
    embedded_retained_bound_capped(raw, 512 * 1024 * 1024)
}

/// [`embedded_retained_bound`] with the saturation ceiling taken from
/// the caller's budget instead of a fixed 512 MiB: every fail-closed
/// return and the final clamp saturate at `cap`, so a caller whose
/// budget exceeds 512 MiB is charged the TRUE bound (a PNG/JPEG/GIF
/// whose retained buffers exceed 512 MiB is not undercharged to
/// exactly 512 MiB and waved through a larger budget), and a caller
/// with a smaller budget saturates at that budget. `cap == 0`
/// saturates to 0 — callers must reject a zero budget before relying
/// on the bound ([`decode_container_image_bounded`] does).
pub fn embedded_retained_bound_capped(raw: &[u8], cap: u64) -> u64 {
    if raw.starts_with(b"\xFF\xD8") {
        return embedded_jpeg_retained_bound(raw, cap);
    }
    if raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a") {
        return embedded_gif_retained_bound(raw, cap);
    }
    if !raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        return 0;
    }
    // UnfilteringBuffer twin (photo-api's `png_unfilter_bytes`): the
    // streaming decoder holds it alongside the output through decode.
    // Charged from the IHDR at offset 16 when the first chunk really
    // is a 13-byte IHDR; anything else never reaches the allocation
    // (the decoder rejects it first) and charges 0.
    let mut bound = if raw.len() >= 26
        && u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]) == 13
        && &raw[12..16] == b"IHDR"
    {
        embedded_png_unfilter_buffer_peak(
            u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]),
            u32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]),
            u64::from(raw[24]),
            u64::from(raw[25]),
        )
    } else {
        0
    };
    let mut rel = 8usize;
    // iTXt entries are retained in a Vec<ITXtChunk>: its push-grown
    // capacity (next power of two at/above the entry count, up to 2x
    // entries) is retained through decode, and at the final doubling
    // growth the old half-capacity buffer coexists with the new one,
    // so the per-entry overhead for iTXt is charged once at the end
    // as the Vec growth PEAK in slots
    // (`png_vec_growth_peak_elems(entries)`, capacity + capacity/2)
    // times PNG_ENTRY_OVERHEAD_BYTES (the ITXtChunk struct size)
    // instead of a flat per-entry or capacity-only charge that
    // undercounts the Vec growth transient.
    let mut itxt_entries: u64 = 0;
    // zTXt/tEXt entries are likewise retained in per-kind Vecs in png:
    // their 112 B entry overhead is capacity-bound for each Vec
    // (charged after the walk), not flat per entry.
    let mut ztxt_entries: u64 = 0;
    let mut txt_entries: u64 = 0;
    // png accepts only the FIRST iCCP (first wins, duplicates are
    // benign-rejected pre-inflate): duplicates charge their compressed
    // growth peak only, never inflated/retained.
    let mut seen_iccp = false;
    // png accepts only the FIRST eXIf chunk (duplicates are benign
    // DuplicateChunk errors, never cloned/retained).
    let mut seen_exif = false;
    // Chunk-count cap mirroring photo-api's walk budget: past 1<<20
    // chunks the scan fails closed at the cap instead of walking (and
    // charging entry-by-entry) an unbounded chunk list.
    let mut chunk_count = 0usize;
    // End offset (just past data+CRC) of the LAST IDAT chunk, from a
    // header-only pre-scan. Ancillary chunks before that point —
    // pre-IDAT and inter-IDAT alike — are read and retained by the
    // decoder and charged below. The first chunk AT/AFTER that point
    // is the single post-final chunk a one-frame decode peeks at
    // (header only) before stopping: it charges 0 and ends the walk,
    // so retained copies after the IDAT stream are never charged.
    // Budget-exhausted prescan: running the full `1 << 20` header budget
    // without reaching IEND/EOF means the `final_idat_end` below may be
    // stale (a later real IDAT/ancillary lies beyond the prescan), so
    // stopping the main walk there would undercharge inter-IDAT
    // ancillary that a one-frame decode retains. Fail closed at the cap
    // instead (mirrors photo-api's `prescan_exhausted` return).
    let (final_idat_end, prescan_exhausted): (Option<usize>, bool) = {
        let mut scan_rel = 8usize;
        let mut end: Option<usize> = None;
        let mut exhausted = true;
        for _ in 0..(1 << 20) {
            if scan_rel.saturating_add(8) > raw.len() {
                exhausted = false;
                break;
            }
            let scan_len = u32::from_be_bytes([
                raw[scan_rel],
                raw[scan_rel + 1],
                raw[scan_rel + 2],
                raw[scan_rel + 3],
            ]) as usize;
            let scan_ty = &raw[scan_rel + 4..scan_rel + 8];
            if scan_ty == b"IEND" {
                exhausted = false;
                break;
            }
            let data_end = scan_rel.saturating_add(8).saturating_add(scan_len);
            if scan_ty == b"IDAT" {
                end = Some(data_end.saturating_add(4).min(raw.len()));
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
    if prescan_exhausted {
        // Fail closed at the cap (never the partial bound): the
        // prescan's `final_idat_end` may predate the real final IDAT,
        // so the post-final stop in the walk below must not use it.
        return cap;
    }
    let mut seen_idat = false;
    // Reused raw chunk buffer: largest ancillary chunk length whose
    // growth peak has been charged so far (see `raw_growth_delta`).
    let mut max_raw_chunk_len: u64 = 0;
    while rel.saturating_add(8) <= raw.len() {
        chunk_count += 1;
        if chunk_count > (1 << 20) {
            return cap;
        }
        let chunk_len = u32::from_be_bytes([raw[rel], raw[rel + 1], raw[rel + 2], raw[rel + 3]]);
        let ty = &raw[rel + 4..rel + 8];
        if ty == b"IEND" {
            break;
        }
        if !prescan_exhausted && seen_idat && final_idat_end.is_some_and(|end| rel >= end) {
            // First post-final-IDAT chunk: its header is peeked, its
            // data is never read or retained. Charge header-only (0)
            // and stop — later chunks are never reached by the decode.
            // (`prescan_exhausted` already returned cap above; the flag
            // guard keeps this stop from ever trusting a stale end.)
            break;
        }
        if ty == b"IDAT" {
            seen_idat = true;
            match rel
                .saturating_add(8)
                .saturating_add(chunk_len as usize)
                .saturating_add(4)
            {
                next if next > rel => {
                    rel = next;
                    continue;
                }
                _ => break,
            }
        }
        let data_start = rel + 8;
        let data_end = data_start.saturating_add(chunk_len as usize).min(raw.len());
        // Structurally invalid text chunks are benignly dropped by png
        // before retention: they charge only the compressed chunk
        // buffer growth peak (a chunk truncated by the end of the
        // buffer keeps the full fail-closed charge, mirroring
        // photo-api's Unknown verdict).
        //
        // CRC gate (like the iCCP/eXIf arms below): png validates the
        // chunk CRC while reading and skips the ancillary parse
        // entirely on a mismatch, so a bad-CRC text chunk is never
        // retained or counted as an entry — compressed peak only. The
        // gate applies only when the whole chunk (data + CRC) is
        // present; a truncated chunk keeps the fail-closed charge
        // above instead of being downgraded by its absent CRC.
        let chunk_fully_present = rel
            .saturating_add(8)
            .saturating_add(chunk_len as usize)
            .saturating_add(4)
            <= raw.len();
        let crc_ok =
            !chunk_fully_present || embedded_png_chunk_crc_valid(raw, rel, chunk_len as usize);
        let text_valid = crc_ok
            && (data_end - data_start < chunk_len as usize
                || embedded_png_text_valid(&raw[data_start..data_end], ty));
        let extra = match ty {
            // Compressed chunk buffer growth peak + decompressed
            // retained profile growth peak coexist through the
            // inflate; a malformed profile charges only the compressed
            // buffer peak (no profile is retained then).
            b"iCCP" => {
                let raw_delta = raw_growth_delta(&mut max_raw_chunk_len, u64::from(chunk_len));
                if seen_iccp
                    || seen_idat
                    || !embedded_png_chunk_crc_valid(raw, rel, chunk_len as usize)
                {
                    // Duplicate, post-IDAT-begin (png rejects an iCCP
                    // once IDAT has started — raw buffer only, no
                    // inflate/retention), or bad-CRC (png skips bad-CRC
                    // chunks pre-parse, so they don't set have-iccp
                    // either and a later good iCCP is still inflated):
                    // raw-buffer growth delta only.
                    raw_delta
                } else {
                    seen_iccp = true;
                    raw_delta
                        .saturating_add(iccp_inflate_peak(
                            embedded_iccp_profile_len(&raw[data_start..data_end], cap).unwrap_or(0),
                        ))
                        .saturating_add(PNG_ENTRY_OVERHEAD_BYTES)
                }
            }
            // Raw chunk buffer growth delta + retained compressed copy
            // at its exact length (the keyword slice is part of that
            // copy — no phantom whole-chunk capacity charge) + the
            // keyword String's doubling-growth peak net of its
            // Latin-1 length (already inside the copy above); the entry
            // overhead is capacity-bound for the whole Vec after the
            // walk (like iTXt). Invalid: compressed growth peak only.
            b"zTXt" => {
                let raw_delta = raw_growth_delta(&mut max_raw_chunk_len, u64::from(chunk_len));
                if text_valid {
                    ztxt_entries = ztxt_entries.saturating_add(1);
                    raw_delta
                        .saturating_add(u64::from(chunk_len))
                        .saturating_add(embedded_png_keyword_growth(&raw[data_start..data_end]))
                } else if chunk_fully_present && crc_ok {
                    // Invalid compression method (valid keyword, method
                    // byte present and non-zero): no entry retained,
                    // but the keyword String is charged at its peak —
                    // twin of photo-api's ZtxtInvalidMethod arm. A
                    // missing method byte or invalid keyword charges
                    // raw growth only.
                    let data = &raw[data_start..data_end];
                    match data.iter().position(|&b| b == 0) {
                        Some(nul)
                            if (1..=79).contains(&nul)
                                && data.get(nul + 1).is_some_and(|&m| m != 0) =>
                        {
                            let high = data[..nul].iter().filter(|&&b| b >= 0x80).count() as u64;
                            raw_delta
                                .saturating_add(embedded_png_keyword_string_peak(nul as u64, high))
                        }
                        _ => raw_delta,
                    }
                } else {
                    raw_delta
                }
            }
            // iTXt: raw/copy charges as zTXt (including the keyword
            // expansion growth), but the entry overhead is the Vec
            // growth PEAK for the whole Vec (charged after the walk
            // from `itxt_entries`), not flat per entry.
            // Invalid: compressed growth peak only, and no Vec entry.
            b"iTXt" => {
                let raw_delta = raw_growth_delta(&mut max_raw_chunk_len, u64::from(chunk_len));
                if text_valid {
                    itxt_entries = itxt_entries.saturating_add(1);
                    raw_delta
                        .saturating_add(u64::from(chunk_len))
                        .saturating_add(embedded_png_keyword_growth(&raw[data_start..data_end]))
                } else {
                    raw_delta
                }
            }
            // Raw chunk buffer growth delta + retained text growth peak
            // (up to 2 B/byte as UTF-8); entry overhead capacity-bound
            // after the walk (like iTXt). Invalid: peak only.
            b"tEXt" => {
                let raw_delta = raw_growth_delta(&mut max_raw_chunk_len, u64::from(chunk_len));
                if text_valid {
                    txt_entries = txt_entries.saturating_add(1);
                    raw_delta
                        .saturating_add(png_growth_peak(u64::from(chunk_len).saturating_mul(2)))
                } else {
                    raw_delta
                }
            }
            // First eXIf only: raw chunk buffer growth peak + TWO copies
            // of the chunk (the buffer retained in `Info` for the decode
            // and the clone the default `orientation()` makes via
            // `exif_metadata()` — mirroring photo-api's 2× charge) +
            // entry overhead. Duplicates are benignly rejected
            // pre-clone: compressed growth peak only.
            b"eXIf" => {
                let raw_delta = raw_growth_delta(&mut max_raw_chunk_len, u64::from(chunk_len));
                if seen_exif || !embedded_png_chunk_crc_valid(raw, rel, chunk_len as usize) {
                    // Duplicate or bad-CRC (see the iCCP arm): raw-buffer
                    // growth delta only, and the chunk does not count as
                    // the seen first eXIf.
                    raw_delta
                } else {
                    seen_exif = true;
                    raw_delta
                        .saturating_add(u64::from(chunk_len).saturating_mul(2))
                        .saturating_add(PNG_ENTRY_OVERHEAD_BYTES)
                }
            }
            // Fixed-size Process chunks (mirroring photo-api): vendored
            // png buffers only the kinds it processes through the ONE
            // reused raw chunk buffer, in their in-range lengths — the
            // known fixed-size kinds below. Their growth delta charges
            // like every other raw-buffer growth (a PLTE-only PNG's peak
            // transient is this buffer, not zero); everything else here
            // is slice-skipped with no raw-buffer growth and must not
            // update the running raw maximum.
            _ => {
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
                    raw_growth_delta(&mut max_raw_chunk_len, u64::from(chunk_len))
                } else {
                    0
                }
            }
        };
        bound = bound.saturating_add(extra);
        if bound >= cap {
            return cap;
        }
        match data_start
            .saturating_add(chunk_len as usize)
            .saturating_add(4)
        {
            next if next > rel => rel = next,
            _ => break,
        }
    }
    // Per-kind Vec charges (see `itxt_entries` above): the iTXt Vec
    // charges its push-growth PEAK slots at 112 B each; the other
    // text kinds retain next-pow2 capacity slots at 112 B each.
    bound = bound
        .saturating_add(
            png_vec_growth_peak_elems(itxt_entries).saturating_mul(PNG_ENTRY_OVERHEAD_BYTES),
        )
        .saturating_add(png_capacity_bound(ztxt_entries).saturating_mul(PNG_ENTRY_OVERHEAD_BYTES))
        .saturating_add(png_capacity_bound(txt_entries).saturating_mul(PNG_ENTRY_OVERHEAD_BYTES));
    bound.min(cap)
}

/// Decodes a guessed-format container image (`PNG`/`JPEG`/`GIF`/`WebP`/…)
/// to RGBA8 under an explicit retained-peak budget `cap`, for callers
/// (the renderer's container-image route) that own their size limits:
/// the [`embedded_retained_bound`] charge is computed from the raw
/// bytes and rejected against `cap` BEFORE any decoder is constructed
/// (decoder construction itself allocates the retained buffers the
/// bound charges — a JPEG input copy, a PNG iCCP inflate), then the
/// combined native + RGBA + WebP-retained + embedded peak must also
/// fit `cap` before the decode runs. `cap == 0` rejects outright.
/// Mirrors the container branch of
/// [`decode_tex_mipmap_to_rgba8_with_dims`] (including its 16_384px
/// side cap) with `cap` in place of the fixed 512 MiB ceiling.
pub fn decode_container_image_bounded(bytes: &[u8], cap: u64) -> IoResult<image::RgbaImage> {
    use image::ImageDecoder as _;
    if cap == 0 {
        return Err(invalid("Container image decode cap is zero"));
    }
    // Retained-input charge BEFORE `into_decoder`: construction alone
    // allocates charged buffers, so a bound that busts the budget
    // rejects here, before that allocation. The bound saturates at
    // THIS call's `cap`, not a fixed 512 MiB.
    let embedded_extra = embedded_retained_bound_capped(bytes, cap);
    if embedded_extra >= cap {
        return Err(invalid(
            "Decoded image too large to convert to RGBA8 within the size cap",
        ));
    }
    let make_reader = || {
        let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|e| invalid(format!("Container image decode failed: {e}")))?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        limits.max_alloc = Some(cap);
        reader.limits(limits);
        Ok::<_, Error>(reader)
    };
    // Probe in a scope: the probe decoder's retained buffers drop at
    // the end of the block, BEFORE the second (real) decode below,
    // so the two decoders' native/retained allocations never coexist
    // (the peak charge above accounts them as one decode's peak).
    let peak_bytes = {
        let probe = make_reader()?;
        let decoder = probe
            .into_decoder()
            .map_err(|e| invalid(format!("Container image decode failed: {e}")))?;
        let (w, h) = decoder.dimensions();
        let native_bpp = (decoder.color_type().bytes_per_pixel() as u64).max(1);
        let px = u64::from(w).saturating_mul(u64::from(h));
        let rgba_bytes = px.saturating_mul(4);
        let mut peak_bytes = if decoder.color_type() == image::ColorType::Rgba8 {
            rgba_bytes
        } else {
            px.saturating_mul(native_bpp).saturating_add(rgba_bytes)
        };
        let retained_extra = webp_retained_peak_capped(bytes, w, h, cap)
            .ok_or_else(|| invalid("WebP VP8L meta-Huffman group count exceeds the limit"))?;
        peak_bytes = peak_bytes
            .saturating_add(retained_extra)
            .saturating_add(embedded_extra);
        peak_bytes
        // `decoder` (and the probe reader behind it) drop here.
    };
    if peak_bytes > cap {
        return Err(invalid(
            "Decoded image too large to convert to RGBA8 within the size cap",
        ));
    }
    let img = make_reader()?
        .decode()
        .map_err(|e| invalid(format!("Container image decode failed: {e}")))?;
    let decoded_rgba = u64::from(img.width())
        .checked_mul(u64::from(img.height()))
        .and_then(|pixels| pixels.checked_mul(4));
    if !decoded_rgba.is_some_and(|b| b <= cap) {
        return Err(invalid(
            "Decoded image too large to convert to RGBA8 within the size cap",
        ));
    }
    Ok(match img {
        image::DynamicImage::ImageRgba8(buf) => buf,
        other => other.to_rgba8(),
    })
}

/// Backwards-compatible wrapper over
/// [`decode_tex_mipmap_to_rgba8_with_dims`]: drops the decoded
/// dimensions. For an embedded container those may differ from
/// `mipmap.width/height`; texture-creating callers should use the
/// `_with_dims` entry point and size from the returned dims.
pub fn decode_tex_mipmap_to_rgba8(
    format: TexFormat,
    free_image_format: i32,
    mipmap: &TexMipmap,
) -> IoResult<Vec<u8>> {
    Ok(decode_tex_mipmap_to_rgba8_with_dims(format, free_image_format, mipmap)?.0)
}

/// Decodes a mipmap to RGBA8888 and returns the buffer together with
/// the decoded `(width, height)` the buffer actually holds: the
/// mipmap dims for native formats, the embedded image's own dims
/// for FreeImage containers.
pub fn decode_tex_mipmap_to_rgba8_with_dims(
    format: TexFormat,
    free_image_format: i32,
    mipmap: &TexMipmap,
) -> IoResult<(Vec<u8>, u32, u32)> {
    if free_image_format == FIF_MP4 {
        return Err(Error::new(
            ErrorKind::Unsupported,
            "FIF_MP4 textures carry video and cannot be decoded to RGBA8",
        ));
    }
    // NOTE: no `ftyp` sniff here. The flag-aware MP4 check lives in
    // `decode_parsed_tex_mipmap_to_rgba8`/`ParsedTex::is_mp4` (header video flag +
    // `ftyp`); this bare entry point has no header/flag info, and sniffing `ftyp`
    // alone would override that decision — an unflagged raw texture whose pixel
    // data happens to contain `ftyp` at bytes 4..8 is not a video. Callers that
    // bypass `decode_parsed_tex_mipmap_to_rgba8` must consult `ParsedTex::is_mp4`
    // themselves (the renderer does).

    // 1. Embedded standard image container (PNG / JPEG / BMP / GIF / WEBP / TGA).
    if free_image_format != FIF_UNKNOWN {
        // Downloaded files can declare huge sizes, so cap them before decoding.
        // 512 MiB, aligned with the container parser's total payload budget
        // (`MAX_TEX_TOTAL_BYTES`) and the renderer's decode estimator, which
        // accounts native + RGBA peaks against the same ceiling.
        const MAX_RGBA_BYTES: u64 = 512 * 1024 * 1024;
        let make_reader = || {
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(16_384);
            limits.max_image_height = Some(16_384);
            limits.max_alloc = Some(MAX_RGBA_BYTES);
            // TGA carries no magic bytes, so format guessing can never
            // select it: a declared FIF_TGA is decoded as TGA explicitly.
            let mut reader = if free_image_format == FIF_TGA {
                image::ImageReader::with_format(
                    std::io::Cursor::new(&mipmap.raw_bytes),
                    image::ImageFormat::Tga,
                )
            } else {
                image::ImageReader::new(std::io::Cursor::new(&mipmap.raw_bytes))
                    .with_guessed_format()
                    .map_err(|e| invalid(format!("FreeImage decode failed: {e}")))?
            };
            reader.limits(limits);
            Ok::<_, Error>(reader)
        };
        // Probe-reject on the COMBINED peak before decoding (mirrors the renderer's
        // container-image estimator): `max_alloc` alone caps each allocation at
        // 512 MiB, but the RGBA conversion holds the native buffer alive while the
        // RGBA copy allocates, so native + RGBA together must fit the one budget.
        // A true RGBA8 decode converts in place (no second buffer), so its peak is
        // the RGBA alone — EXCEPT WebP, whose decoder RETAINS buffers alongside the
        // output RGBA8 image (animated canvas+frame, VP8 YUV planes, and the ALPH
        // temp/green buffers for lossless-compressed alpha). The sniff below
        // accounts for each per image-webp's internals.
        {
            use image::ImageDecoder as _;
            // PNG/JPEG retained-input charge, computed from the raw bytes
            // BEFORE the probe constructs a decoder (construction itself
            // allocates the JPEG input copy / inflates the PNG iCCP): a
            // charge that alone busts the budget rejects here, before that
            // allocation; otherwise it joins the combined peak below.
            let embedded_extra = embedded_retained_bound(&mipmap.raw_bytes);
            if embedded_extra >= MAX_RGBA_BYTES {
                return Err(invalid(
                    "Decoded image too large to convert to RGBA8 within the size cap",
                ));
            }
            let probe = make_reader()?;
            let decoder = probe
                .into_decoder()
                .map_err(|e| invalid(format!("FreeImage decode failed: {e}")))?;
            let (w, h) = decoder.dimensions();
            let native_bpp = (decoder.color_type().bytes_per_pixel() as u64).max(1);
            let px = u64::from(w).saturating_mul(u64::from(h));
            let rgba_bytes = px.saturating_mul(4);
            let mut peak_bytes = if decoder.color_type() == image::ColorType::Rgba8 {
                rgba_bytes
            } else {
                px.saturating_mul(native_bpp).saturating_add(rgba_bytes)
            };
            // FIF_TGA colour-mapped (image types 1/9): the TGA decoder
            // stages the whole index plane (`ceil(pixel_depth/8)` B/px
            // from the 18-byte header at offset 16) in a raw buffer
            // while expanding it into the native output above, so the
            // index-expansion buffer coexists with native + RGBA.
            if free_image_format == FIF_TGA && matches!(mipmap.raw_bytes.get(2), Some(1 | 9)) {
                let index_bpp =
                    u64::from(mipmap.raw_bytes.get(16).copied().unwrap_or(0)).div_ceil(8);
                peak_bytes = peak_bytes.saturating_add(px.saturating_mul(index_bpp));
                // Colour-map Vec retained while indices expand: the
                // TGA decoder reads `map_length` entries (header
                // offset 5, LE u16) at `map_entry_size` bits (offset
                // 7) into a Vec when a colour map is present (offset
                // 1 == 1), kept for the whole decode. Charge its
                // capacity bound (`entries * entry_bytes`):
                // 15/16-bit entries expand to 3-byte RGB entries and
                // the pre-expansion Vec coexists with the expanded
                // one during that conversion, so charge both then.
                if mipmap.raw_bytes.get(1).copied() == Some(1) {
                    let entries = u64::from(u16::from_le_bytes([
                        mipmap.raw_bytes.get(5).copied().unwrap_or(0),
                        mipmap.raw_bytes.get(6).copied().unwrap_or(0),
                    ]));
                    let entry_bits = u64::from(mipmap.raw_bytes.get(7).copied().unwrap_or(0));
                    let stored_entry_bytes = if matches!(entry_bits, 15 | 16) {
                        3
                    } else {
                        entry_bits.div_ceil(8)
                    };
                    let map_len = entries.saturating_mul(stored_entry_bytes);
                    peak_bytes = peak_bytes.saturating_add(png_capacity_bound(map_len));
                    if matches!(entry_bits, 15 | 16) {
                        peak_bytes = peak_bytes.saturating_add(entries.saturating_mul(2));
                    }
                }
            }
            // Retained-buffer peak, mirroring image-webp 0.2.4 internals
            // (per-pixel, summed conservatively as simultaneous maxima):
            //   peak = output RGBA (already in `peak_bytes`)
            //        + animated: canvas 4B/px + frame 4B/px
            //        + ALPH temp: lossless 4B/px temp + 1B/px green plane,
            //          uncompressed 1B/px alpha plane
            //        + lossy VP8: YUV planes at MACROBLOCK-PADDED dims
            //          (ceil16(w) x ceil16(h) luma + 1/4+1/4 chroma)
            //        + VP8L: predictor + color-transform subimages, each
            //          retained at `ceil(w/2^bits) * ceil(h/2^bits) * 4`
            //          bytes over the whole decode; worst case bits=2 is
            //          ~1/4 B/px per transform, ~1/2 B/px for both (the
            //          vendored `LosslessDecoder` holds both `*_data`
            //          buffers in its transform table while the main
            //          stream fills the output buffer counted above).
            // Retained charges via the shared probe (meta-group cap refusal
            // included); see `webp_retained_peak`.
            let retained_extra = webp_retained_peak_capped(&mipmap.raw_bytes, w, h, MAX_RGBA_BYTES)
                .ok_or_else(|| invalid("WebP VP8L meta-Huffman group count exceeds the limit"))?;
            peak_bytes = peak_bytes
                .saturating_add(retained_extra)
                // PNG iCCP / JPEG whole-input copy retention (see
                // `embedded_retained_bound`): previously uncharged, so a
                // near-cap embedded image could exceed the budget by the
                // full retained-input size on top of native + RGBA.
                .saturating_add(embedded_extra);
            if peak_bytes > MAX_RGBA_BYTES {
                return Err(invalid(
                    "Decoded image too large to convert to RGBA8 within the size cap",
                ));
            }
        }
        let img = make_reader()?
            .decode()
            .map_err(|e| invalid(format!("FreeImage decode failed: {e}")))?;
        let rgba_bytes = u64::from(img.width())
            .checked_mul(u64::from(img.height()))
            .and_then(|pixels| pixels.checked_mul(4));
        if !rgba_bytes.is_some_and(|bytes| bytes <= MAX_RGBA_BYTES) {
            return Err(invalid(
                "Decoded image too large to convert to RGBA8 within the size cap",
            ));
        }
        let (decoded_w, decoded_h) = (img.width(), img.height());
        return Ok((
            match img {
                image::DynamicImage::ImageRgba8(buf) => buf.into_raw(),
                other => other.into_rgba8().into_raw(),
            },
            decoded_w,
            decoded_h,
        ));
    }

    // 2. Native Wallpaper Engine pixel & block-compressed formats.
    if mipmap.width < 0 || mipmap.height < 0 {
        return Err(invalid("Negative mipmap dimensions"));
    }
    // A zero dimension is malformed for a native mipmap, not a 1xN
    // texture: reject it outright instead of clamping it up to 1 and
    // decoding a phantom row/column out of the payload bounds below.
    if mipmap.width == 0 || mipmap.height == 0 {
        return Err(invalid("Mipmap dimensions must be nonzero"));
    }
    let w = mipmap.width as usize;
    let h = mipmap.height as usize;
    let pixels = w
        .checked_mul(h)
        .filter(|p| p.saturating_mul(4) <= MAX_MIPMAP_BYTES)
        .ok_or_else(|| invalid("Mipmap dimensions too large"))?;
    let src = &mipmap.raw_bytes;
    // Validate the SOURCE length against the format's minimum BEFORE allocating the
    // RGBA output: a header declaring huge dimensions over a tiny payload must be
    // rejected as truncated instead of forcing a `pixels * 4` allocation (up to the
    // 1 GiB mipmap cap) for data that is not even present.
    let required_src = match format {
        TexFormat::RGBA8888 => pixels.checked_mul(4),
        TexFormat::R8 => Some(pixels),
        TexFormat::RG88 => pixels.checked_mul(2),
        TexFormat::DXT1 => w
            .div_ceil(4)
            .checked_mul(h.div_ceil(4))
            .and_then(|blocks| blocks.checked_mul(8)),
        TexFormat::DXT3 | TexFormat::DXT5 => w
            .div_ceil(4)
            .checked_mul(h.div_ceil(4))
            .and_then(|blocks| blocks.checked_mul(16)),
    }
    .ok_or_else(|| invalid("Mipmap dimensions too large"))?;
    if src.len() < required_src {
        return Err(Error::new(
            ErrorKind::UnexpectedEof,
            "Truncated mipmap payload",
        ));
    }
    let mut out = vec![0u8; pixels * 4];
    match format {
        TexFormat::RGBA8888 => {
            let expected = pixels * 4;
            if src.len() < expected {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "Truncated RGBA8888 mipmap",
                ));
            }
            out.copy_from_slice(&src[..expected]);
        }
        TexFormat::R8 => {
            if src.len() < pixels {
                return Err(Error::new(ErrorKind::UnexpectedEof, "Truncated R8 mipmap"));
            }
            for (i, &r) in src[..pixels].iter().enumerate() {
                out[i * 4..i * 4 + 4].copy_from_slice(&[r, r, r, r]);
            }
        }
        TexFormat::RG88 => {
            if src.len() < pixels * 2 {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "Truncated RG88 mipmap",
                ));
            }
            for i in 0..pixels {
                let r = src[i * 2];
                let g = src[i * 2 + 1];
                out[i * 4..i * 4 + 4].copy_from_slice(&[r, r, r, g]);
            }
        }
        TexFormat::DXT1 => {
            decode_bc_blocks(src, w, h, 8, &mut out, |b, px| {
                decode_dxt1_block(b, px, true)
            })?;
        }
        TexFormat::DXT3 => {
            decode_bc_blocks(src, w, h, 16, &mut out, decode_dxt3_block)?;
        }
        TexFormat::DXT5 => {
            decode_bc_blocks(src, w, h, 16, &mut out, decode_dxt5_block)?;
        }
    }

    Ok((out, w as u32, h as u32))
}

fn decode_bc_blocks<F>(
    src: &[u8],
    width: usize,
    height: usize,
    block_bytes: usize,
    out_rgba: &mut [u8],
    decode_block: F,
) -> IoResult<()>
where
    F: Fn(&[u8], &mut [[u8; 4]; 16]),
{
    let blocks_x = width.div_ceil(4);
    let blocks_y = height.div_ceil(4);
    let mut offset = 0usize;
    let mut pixels = [[0u8; 4]; 16];

    for by in 0..blocks_y {
        for bx in 0..blocks_x {
            if offset + block_bytes > src.len() {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "Truncated DXT/BC mipmap",
                ));
            }
            decode_block(&src[offset..offset + block_bytes], &mut pixels);
            offset += block_bytes;

            for py in 0..4 {
                let y = by * 4 + py;
                if y >= height {
                    continue;
                }
                for px in 0..4 {
                    let x = bx * 4 + px;
                    if x >= width {
                        continue;
                    }
                    let dst_idx = (y * width + x) * 4;
                    out_rgba[dst_idx..dst_idx + 4].copy_from_slice(&pixels[py * 4 + px]);
                }
            }
        }
    }
    Ok(())
}

fn rgb565_to_rgb888(c: u16) -> [u8; 3] {
    let r = ((c >> 11) & 0x1F) as u8;
    let g = ((c >> 5) & 0x3F) as u8;
    let b = (c & 0x1F) as u8;
    [
        (r << 3) | (r >> 2),
        (g << 2) | (g >> 4),
        (b << 3) | (b >> 2),
    ]
}

/// BC1 colour block. `allow_punch_through` is `true` for DXT1 (`c0 <= c1` selects the 3-colour +
/// transparent mode). BC2/BC3 colour blocks always use the 4-colour mode, so they pass `false`.
fn decode_dxt1_block(block: &[u8], out: &mut [[u8; 4]; 16], allow_punch_through: bool) {
    let c0 = u16::from_le_bytes([block[0], block[1]]);
    let c1 = u16::from_le_bytes([block[2], block[3]]);
    let bits = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
    let rgb0 = rgb565_to_rgb888(c0);
    let rgb1 = rgb565_to_rgb888(c1);

    let mut palette = [[0u8; 4]; 4];
    palette[0] = [rgb0[0], rgb0[1], rgb0[2], 255];
    palette[1] = [rgb1[0], rgb1[1], rgb1[2], 255];
    if c0 > c1 || !allow_punch_through {
        for i in 0..3 {
            palette[2][i] = ((2 * rgb0[i] as u16 + rgb1[i] as u16) / 3) as u8;
            palette[3][i] = ((rgb0[i] as u16 + 2 * rgb1[i] as u16) / 3) as u8;
        }
        palette[2][3] = 255;
        palette[3][3] = 255;
    } else {
        for i in 0..3 {
            palette[2][i] = ((rgb0[i] as u16 + rgb1[i] as u16) / 2) as u8;
        }
        palette[2][3] = 255;
        palette[3] = [0, 0, 0, 0];
    }

    for (i, px) in out.iter_mut().enumerate() {
        let idx = ((bits >> (i * 2)) & 0x03) as usize;
        *px = palette[idx];
    }
}

fn decode_dxt3_block(block: &[u8], out: &mut [[u8; 4]; 16]) {
    decode_dxt1_block(&block[8..16], out, false);
    let alpha_bits = u64::from_le_bytes([
        block[0], block[1], block[2], block[3], block[4], block[5], block[6], block[7],
    ]);
    for (i, px) in out.iter_mut().enumerate() {
        let a4 = ((alpha_bits >> (i * 4)) & 0x0F) as u8;
        px[3] = (a4 << 4) | a4;
    }
}

fn decode_dxt5_block(block: &[u8], out: &mut [[u8; 4]; 16]) {
    decode_dxt1_block(&block[8..16], out, false);
    let a0 = block[0];
    let a1 = block[1];
    let mut alphas = [0u8; 8];
    alphas[0] = a0;
    alphas[1] = a1;
    if a0 > a1 {
        for i in 1..7 {
            alphas[i + 1] = (((7 - i as u16) * a0 as u16 + (i as u16) * a1 as u16) / 7) as u8;
        }
    } else {
        for i in 1..5 {
            alphas[i + 1] = (((5 - i as u16) * a0 as u16 + (i as u16) * a1 as u16) / 5) as u8;
        }
        alphas[6] = 0;
        alphas[7] = 255;
    }

    let mut alpha_indices: u64 = 0;
    for i in 0..6 {
        alpha_indices |= (block[2 + i] as u64) << (i * 8);
    }
    for (i, px) in out.iter_mut().enumerate() {
        let idx = ((alpha_indices >> (i * 3)) & 0x07) as usize;
        px[3] = alphas[idx];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- fixture helpers -------------------------------------------------------------------

    fn nstr(s: &str) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        v
    }

    fn i32le(v: i32) -> Vec<u8> {
        v.to_le_bytes().to_vec()
    }

    fn f32le(v: f32) -> Vec<u8> {
        v.to_le_bytes().to_vec()
    }

    /// TEXV0005 + TEXI0001 + header fields (format RGBA8888, 512x256 padded, 300x200 image).
    fn tex_header(format: i32, flags: i32) -> Vec<u8> {
        let mut b = nstr("TEXV0005");
        b.extend(nstr("TEXI0001"));
        for v in [format, flags, 512, 256, 300, 200, 0] {
            b.extend(i32le(v));
        }
        b
    }

    fn mip_v1(w: i32, h: i32, data: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(i32le(w));
        b.extend(i32le(h));
        b.extend(i32le(data.len() as i32));
        b.extend_from_slice(data);
        b
    }

    fn mip_v2(w: i32, h: i32, lz4: bool, dec_len: i32, data: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(i32le(w));
        b.extend(i32le(h));
        b.extend(i32le(lz4 as i32));
        b.extend(i32le(dec_len));
        b.extend(i32le(data.len() as i32));
        b.extend_from_slice(data);
        b
    }

    // ---- pkg -------------------------------------------------------------------------------

    #[test]
    fn pkg_string_i32_size_vs_tex_null_string() {
        let mut c = Cursor::new(vec![
            8, 0, 0, 0, b'P', b'K', b'G', b'V', b'0', b'0', b'0', b'2',
        ]);
        assert_eq!(c.read_string_i32_size(32).unwrap(), "PKGV0002");
        assert_eq!(c.position(), 12);

        let mut t = Cursor::new(b"TEXV0005\0".to_vec());
        assert_eq!(t.read_n_string(16).unwrap(), "TEXV0005");
        assert_eq!(t.position(), 9);

        // Over-long and negative lengths are rejected.
        let mut bad = Cursor::new(vec![0xFF, 0xFF, 0xFF, 0xFF]);
        assert!(bad.read_string_i32_size(32).is_err());
        let mut long = Cursor::new(vec![64, 0, 0, 0]);
        assert!(long.read_string_i32_size(32).is_err());
        // Unterminated null string errors instead of silently truncating.
        let mut unterminated = Cursor::new(vec![b'A'; 40]);
        assert!(unterminated.read_n_string(16).is_err());
    }

    #[test]
    fn pkg_index_parses_entries_with_absolute_offsets() {
        let mut b = Vec::new();
        let magic = b"PKGV0019";
        b.extend(i32le(magic.len() as i32));
        b.extend_from_slice(magic);
        b.extend(i32le(2));
        for (name, off, len) in [
            ("Shaders\\Foo.vert", 0i32, 5i32),
            ("materials/bg.tex", 5, 3),
        ] {
            b.extend(i32le(name.len() as i32));
            b.extend_from_slice(name.as_bytes());
            b.extend(i32le(off));
            b.extend(i32le(len));
        }
        let data_start = b.len();
        b.extend_from_slice(b"hello");
        b.extend_from_slice(b"abc");

        let pkg = parse_pkg_index(&mut Cursor::new(&b[..])).unwrap();
        assert_eq!(pkg.magic, "PKGV0019");
        let e = &pkg.entries["shaders/foo.vert"];
        assert_eq!(e.full_path, "Shaders/Foo.vert");
        assert_eq!((e.offset, e.length), (data_start, 5));
        let e = &pkg.entries["materials/bg.tex"];
        assert_eq!(&b[e.offset..e.offset + e.length], b"abc");
    }

    #[test]
    fn pkg_rejects_bad_magic() {
        let mut b = i32le(4);
        b.extend_from_slice(b"NOPE");
        assert!(parse_pkg_index(&mut Cursor::new(&b[..])).is_err());
    }

    // ---- tex header / container versions --------------------------------------------------

    #[test]
    fn tex_header_and_texb0001_detection() {
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0001"));
        b.extend(i32le(1)); // image count
        b.extend(i32le(1)); // mipmap count
        b.extend(mip_v1(2, 1, &[1, 2, 3, 4, 5, 6, 7, 8]));
        let t = parse_tex(&b).unwrap();
        assert_eq!(t.header.format, TexFormat::RGBA8888);
        assert_eq!(t.container_version, 1);
        assert_eq!(t.free_image_format, FIF_UNKNOWN);
        assert_eq!(t.images[0][0].raw_bytes, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(!t.images[0][0].is_lz4_compressed);
        assert!(t.sprite_frames.is_none());
    }

    #[test]
    fn tex_rejects_lz4_size_beyond_pixel_data_and_huge_dimensions() {
        let raw = vec![0u8; 1024];
        let comp = lz4_flex::block::compress(&raw);
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0002"));
        b.extend(i32le(1));
        b.extend(i32le(1));
        // 2x2 pixels -> at most 4x4x4 = 64 bytes after block padding.
        b.extend(mip_v2(2, 2, true, raw.len() as i32, &comp));
        assert!(parse_tex(&b).is_err());

        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0002"));
        b.extend(i32le(1));
        b.extend(i32le(1));
        b.extend(mip_v2(20_000, 1, false, 0, &[1]));
        assert!(parse_tex(&b).is_err());

        let mut b = nstr("TEXV0005");
        b.extend(nstr("TEXI0001"));
        for v in [0, 0, 32_768, 256, 300, 200, 0] {
            b.extend(i32le(v));
        }
        b.extend(nstr("TEXB0002"));
        assert!(parse_tex(&b).is_err());
    }

    #[test]
    fn tex_rejects_huge_image_and_mipmap_counts() {
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0001"));
        b.extend(i32le(i32::MAX)); // image count
        assert!(parse_tex(&b).is_err());

        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0001"));
        b.extend(i32le(1));
        b.extend(i32le(i32::MAX)); // mipmap count
        assert!(parse_tex(&b).is_err());
    }

    #[test]
    fn tex_total_payload_budget_is_enforced() {
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0001"));
        b.extend(i32le(1));
        b.extend(i32le(3));
        for _ in 0..3 {
            b.extend(mip_v1(2, 1, &[0u8; 8]));
        }
        assert!(parse_tex_with_budget(&b, 24).is_ok());
        assert!(parse_tex_with_budget(&b, 23).is_err());
    }

    #[test]
    fn tex_texb0002_lz4_roundtrip() {
        let raw: Vec<u8> = (0..64u8).collect();
        let comp = lz4_flex::block::compress(&raw);
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0002"));
        b.extend(i32le(1));
        b.extend(i32le(1));
        b.extend(mip_v2(4, 4, true, raw.len() as i32, &comp));
        let t = parse_tex(&b).unwrap();
        assert_eq!(t.container_version, 2);
        assert!(t.images[0][0].is_lz4_compressed);
        assert_eq!(t.images[0][0].raw_bytes, raw);
    }

    #[test]
    fn tex_texb0003_reads_free_image_format() {
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0003"));
        b.extend(i32le(1));
        b.extend(i32le(13)); // FIF_PNG
        b.extend(i32le(1));
        b.extend(mip_v2(1, 1, false, 0, &[9, 9]));
        let t = parse_tex(&b).unwrap();
        assert_eq!(t.container_version, 3);
        assert_eq!(t.free_image_format, 13);
    }

    /// Regression (3122339805): TEXB0003 RGBA8888 textures with the video flag carry an MP4
    /// payload (`ftyp` box), not pixels.
    #[test]
    fn tex_texb0003_flagged_video_with_ftyp_is_mp4() {
        let mp4 = b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2";
        let build = |flags: i32, data: &[u8]| {
            let mut b = tex_header(0, flags);
            b.extend(nstr("TEXB0003"));
            b.extend(i32le(1));
            b.extend(i32le(FIF_UNKNOWN));
            b.extend(i32le(1));
            b.extend(mip_v2(300, 200, false, 0, data));
            parse_tex(&b).unwrap()
        };
        assert!(build(tex_flags::IS_VIDEO_TEXTURE | 3, mp4).is_mp4());
        assert!(!build(tex_flags::IS_VIDEO_TEXTURE, &[0u8; 16]).is_mp4());
    }

    #[test]
    fn tex_texb0003_webp_with_ftyp_spelled_riff_size_is_not_mp4() {
        // A WebP RIFF size field (bytes 4..8) spelling `ftyp` must not
        // be sniffed as an MP4 box: the RIFF/WEBP magic wins.
        let webp = b"RIFFftypWEBPVP8 \0\0\0\0";
        let mut b = tex_header(0, tex_flags::IS_VIDEO_TEXTURE | 3);
        b.extend(nstr("TEXB0003"));
        b.extend(i32le(1));
        b.extend(i32le(35)); // FIF_WEBP/MP4-overloaded
        b.extend(i32le(1));
        b.extend(mip_v2(300, 200, false, 0, webp));
        let t = parse_tex(&b).unwrap();
        assert!(!t.is_mp4());
        assert_eq!(t.free_image_format, FIF_WEBP);
    }

    #[test]
    fn tex_texb0004_downgrades_to_v3_when_not_mp4() {
        // fmt = 13 (PNG), is_video_mp4 = 0 -> not FIF_MP4 -> Version 3 mipmap layout (no v4 prefix).
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0004"));
        b.extend(i32le(1)); // image count
        b.extend(i32le(13)); // free image format
        b.extend(i32le(0)); // is_video_mp4
        b.extend(i32le(1)); // mipmap count
        b.extend(mip_v2(1, 1, false, 0, &[7, 7, 7]));
        let t = parse_tex(&b).unwrap();
        assert_eq!(
            t.container_version, 3,
            "TEXB0004 w/o MP4 must use v3 layout"
        );
        assert_eq!(t.free_image_format, 13);
        assert_eq!(t.images[0][0].raw_bytes, vec![7, 7, 7]);

        // fmt = -1 and not video also downgrades.
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0004"));
        b.extend(i32le(1));
        b.extend(i32le(-1));
        b.extend(i32le(0));
        b.extend(i32le(1));
        b.extend(mip_v2(1, 1, false, 0, &[1]));
        let t = parse_tex(&b).unwrap();
        assert_eq!(t.container_version, 3);
        assert_eq!(t.free_image_format, FIF_UNKNOWN);
    }

    #[test]
    fn tex_texb0004_keeps_v4_layout_for_mp4() {
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0004"));
        b.extend(i32le(1));
        b.extend(i32le(-1)); // fmt
        b.extend(i32le(1)); // is_video_mp4 -> FIF_MP4
        b.extend(i32le(1)); // mipmap count
        b.extend(i32le(1)); // param1
        b.extend(i32le(2)); // param2
        b.extend(nstr("{}")); // condition json
        b.extend(i32le(1)); // param3
        b.extend(mip_v2(1, 1, false, 0, &[0xAA, 0xBB]));
        let t = parse_tex(&b).unwrap();
        assert_eq!(t.container_version, 4);
        assert_eq!(t.free_image_format, FIF_MP4);
        assert!(t.is_mp4());
        assert_eq!(t.images[0][0].raw_bytes, vec![0xAA, 0xBB]);
        let err = decode_tex_mipmap_to_rgba8(t.header.format, t.free_image_format, &t.images[0][0])
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn tex_texb0004_conditional_records_and_patches_align_base_mips() {
        // WE 2.6+ texture variants: the second container word is a
        // condition COUNT (not the legacy MP4 marker), option records
        // follow the header, and each mipmap payload is followed by
        // patch groups. The parser loads the base texture: records and
        // patches are skipped, mips stay aligned (2 mips here so a
        // skipped patch group must land exactly on mip 2).
        fn patch(id: i32, payload: &[u8]) -> Vec<u8> {
            let mut p = Vec::new();
            for v in [1, id, 0, 0, 2, 2, 13] {
                p.extend(i32le(v));
            }
            p.extend(i32le(payload.len() as i32));
            p.extend_from_slice(payload);
            p
        }
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0004"));
        b.extend(i32le(1)); // image count
        b.extend(i32le(13)); // FIF_PNG base format
        b.extend(i32le(2)); // condition count
        for (id, blend, json) in [
            (1, 0, "{\"condition\":\"a\"}"),
            (2, 1, "{\"condition\":\"b\"}"),
        ] {
            b.extend(i32le(1)); // group
            b.extend(i32le(id));
            b.extend(i32le(blend));
            b.extend(nstr(json));
        }
        b.extend(i32le(2)); // mipmap count
        b.extend(mip_v2(2, 2, false, 0, &[1, 2, 3]));
        b.extend(i32le(1)); // patch groups
        b.extend(i32le(2)); // patches in the group
        b.extend(patch(1, &[9, 9, 9, 9]));
        b.extend(patch(2, &[8, 8]));
        b.extend(mip_v2(1, 1, false, 0, &[4, 5]));
        b.extend(i32le(1)); // patch groups
        b.extend(i32le(1));
        b.extend(patch(1, &[7, 7, 7]));
        let t = parse_tex(&b).unwrap();
        assert_eq!(
            t.container_version, 3,
            "conditional base mips use v3 layout"
        );
        assert_eq!(t.free_image_format, 13);
        assert_eq!(t.images[0].len(), 2);
        assert_eq!(t.images[0][0].raw_bytes, vec![1, 2, 3]);
        assert_eq!(t.images[0][1].raw_bytes, vec![4, 5]);

        // An insane condition count (past what the remaining bytes
        // could hold at 13 bytes/record) is rejected, not spun on.
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0004"));
        b.extend(i32le(1));
        b.extend(i32le(13));
        b.extend(i32le(1_000_000));
        b.extend(i32le(1));
        b.extend(mip_v2(1, 1, false, 0, &[1]));
        assert!(parse_tex(&b).is_err());

        // A patch group count past the remaining bytes is rejected too.
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0004"));
        b.extend(i32le(1));
        b.extend(i32le(13));
        b.extend(i32le(1)); // one condition
        b.extend(i32le(1));
        b.extend(i32le(1));
        b.extend(i32le(0));
        b.extend(nstr("{}"));
        b.extend(i32le(1));
        b.extend(mip_v2(1, 1, false, 0, &[1]));
        b.extend(i32le(99_999)); // patch groups: far past the remaining bytes
        assert!(parse_tex(&b).is_err());
    }

    #[test]
    fn tex_rejects_bad_magics_and_oversized_payload() {
        let mut b = nstr("TEXV0004");
        b.extend(nstr("TEXI0001"));
        assert!(parse_tex(&b).is_err());

        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0009"));
        b.extend(i32le(1));
        assert!(parse_tex(&b).is_err());

        // Declared payload far larger than the buffer.
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0001"));
        b.extend(i32le(1));
        b.extend(i32le(1));
        b.extend(i32le(1));
        b.extend(i32le(1));
        b.extend(i32le(i32::MAX));
        assert!(parse_tex(&b).is_err());
    }

    #[test]
    fn tex_texs_sprite_frames() {
        let mut b = tex_header(0, tex_flags::IS_GIF);
        b.extend(nstr("TEXB0001"));
        b.extend(i32le(0)); // no images
        b.extend(nstr("TEXS0003"));
        b.extend(i32le(1)); // frame count
        b.extend(i32le(64)); // gif w
        b.extend(i32le(32)); // gif h
        b.extend(i32le(0)); // image id
        b.extend(f32le(0.1)); // frametime
        for v in [1.0f32, 2.0, 64.0, 0.0, 0.0, 32.0] {
            b.extend(f32le(v));
        }
        let t = parse_tex(&b).unwrap();
        let (w, h, frames) = t.sprite_frames.unwrap();
        assert_eq!((w, h), (64, 32));
        assert_eq!(frames.len(), 1);
        assert_eq!((frames[0].x, frames[0].y), (1.0, 2.0));
        assert_eq!((frames[0].width, frames[0].height), (64.0, 32.0));

        // TEXS0001 uses i32 geometry and infers gif size from frame 0.
        let mut b = tex_header(0, tex_flags::IS_GIF);
        b.extend(nstr("TEXB0001"));
        b.extend(i32le(0));
        b.extend(nstr("TEXS0001"));
        b.extend(i32le(1));
        b.extend(i32le(0));
        b.extend(f32le(0.5));
        for v in [0, 0, 16, 0, 0, 8] {
            b.extend(i32le(v));
        }
        let (w, h, frames) = parse_tex(&b).unwrap().sprite_frames.unwrap();
        assert_eq!((w, h), (16, 8));
        assert_eq!(frames[0].frametime, 0.5);
    }

    #[test]
    fn tex_texs_gif_dimensions_range_validated() {
        // TEXS0003 declared gif dims outside 0..=MAX_TEX_DIMENSION reject.
        for bad in [-1, MAX_TEX_DIMENSION + 1, i32::MAX] {
            let mut b = tex_header(0, tex_flags::IS_GIF);
            b.extend(nstr("TEXB0001"));
            b.extend(i32le(0));
            b.extend(nstr("TEXS0003"));
            b.extend(i32le(1));
            b.extend(i32le(bad));
            b.extend(i32le(32));
            b.extend(i32le(0));
            b.extend(f32le(0.1));
            for v in [1.0f32, 2.0, 64.0, 0.0, 0.0, 32.0] {
                b.extend(f32le(v));
            }
            let err = parse_tex(&b).unwrap_err();
            assert!(
                err.to_string().contains("gif dimensions"),
                "bad dim {bad}: {err}"
            );
        }
        // TEXS0001 dims derived from frame 0 are validated the same way.
        let mut b = tex_header(0, tex_flags::IS_GIF);
        b.extend(nstr("TEXB0001"));
        b.extend(i32le(0));
        b.extend(nstr("TEXS0001"));
        b.extend(i32le(1));
        b.extend(i32le(0));
        b.extend(f32le(0.5));
        for v in [0, 0, -4, 0, 0, 8] {
            b.extend(i32le(v));
        }
        let err = parse_tex(&b).unwrap_err();
        assert!(
            err.to_string().contains("gif dimensions"),
            "negative derived dim: {err}"
        );
    }

    #[test]
    fn native_decode_zero_mipmap_dimension_is_error() {
        // Zero dims are malformed for native formats (no `.max(1)` clamp
        // inventing a 1xN texture out of the payload).
        for (w, h) in [(0, 4), (4, 0), (0, 0)] {
            let err = decode_tex_mipmap_to_rgba8(
                TexFormat::RGBA8888,
                FIF_UNKNOWN,
                &mip(w, h, vec![0u8; 64]),
            )
            .unwrap_err();
            assert!(err.to_string().contains("nonzero"), "{w}x{h}: {err}");
        }
    }

    #[test]
    fn vp8l_capped_probes_thread_caller_cap() {
        struct BW(Vec<u8>, usize);
        impl BW {
            fn put(&mut self, val: u32, n: u32) {
                for i in 0..n {
                    let idx = self.1 / 8;
                    if idx == self.0.len() {
                        self.0.push(0);
                    }
                    if (val >> i) & 1 == 1 {
                        self.0[idx] |= 1 << (self.1 % 8);
                    }
                    self.1 += 1;
                }
            }
        }
        // Minimal VP8L stream: 4x4 header, no transforms, no color
        // cache, no meta-Huffman image (groups = 1, entropy_px = 0).
        let mut bw = BW(Vec::new(), 0);
        bw.put(0x2f, 8);
        bw.put(3, 14);
        bw.put(3, 14);
        bw.put(0, 1);
        bw.put(0, 3);
        bw.put(0, 1); // no transforms
        bw.put(0, 1); // no color cache
        bw.put(0, 1); // no meta-Huffman image
                      // Default cap (512 MiB) counts it; a caller cap below the bare
                      // RGBA charge (4*4*4 = 64) refuses it from the header alone.
        assert_eq!(vp8l_meta_group_info(&bw.0, None), Some((1, 0)));
        assert_eq!(vp8l_meta_group_info_capped(&bw.0, None, 63), None);
        assert_eq!(vp8l_meta_group_info_capped(&bw.0, None, 64), Some((1, 0)));
        // The retained-peak probe threads the same cap through the sniff.
        let mut webp = Vec::new();
        webp.extend_from_slice(b"RIFF");
        webp.extend_from_slice(&(12 + bw.0.len() as u32).to_le_bytes());
        webp.extend_from_slice(b"WEBPVP8L");
        webp.extend_from_slice(&(bw.0.len() as u32).to_le_bytes());
        webp.extend_from_slice(&bw.0);
        assert!(webp_retained_peak(&webp, 4, 4).is_some());
        assert_eq!(webp_retained_peak_capped(&webp, 4, 4, 63), None);
        assert!(webp_retained_peak_capped(&webp, 4, 4, u64::MAX).is_some());
    }

    // ---- NPOT uv scale ---------------------------------------------------------------------

    #[test]
    fn npot_uv_scale_math() {
        let mut b = tex_header(0, 0);
        b.extend(nstr("TEXB0001"));
        b.extend(i32le(0));
        let t = parse_tex(&b).unwrap();
        // image 300x200 inside padded 512x256.
        let [su, sv] = t.uv_scale();
        assert!((su - 300.0 / 512.0).abs() < 1e-6);
        assert!((sv - 200.0 / 256.0).abs() < 1e-6);
        assert_eq!(npot_uv_scale(256, 256), 1.0);
        assert_eq!(npot_uv_scale(10, 0), 1.0);
    }

    // ---- pixel decoders --------------------------------------------------------------------

    fn mip(w: i32, h: i32, data: Vec<u8>) -> TexMipmap {
        TexMipmap {
            width: w,
            height: h,
            is_lz4_compressed: false,
            decompressed_bytes_count: 0,
            raw_bytes: data,
        }
    }

    #[test]
    fn decode_uncompressed_formats() {
        let rgba = decode_tex_mipmap_to_rgba8(
            TexFormat::RGBA8888,
            FIF_UNKNOWN,
            &mip(1, 1, vec![1, 2, 3, 4]),
        )
        .unwrap();
        assert_eq!(rgba, vec![1, 2, 3, 4]);

        let r8 = decode_tex_mipmap_to_rgba8(TexFormat::R8, FIF_UNKNOWN, &mip(2, 1, vec![10, 20]))
            .unwrap();
        assert_eq!(r8, vec![10, 10, 10, 10, 20, 20, 20, 20]);

        let rg = decode_tex_mipmap_to_rgba8(TexFormat::RG88, FIF_UNKNOWN, &mip(1, 1, vec![5, 9]))
            .unwrap();
        assert_eq!(rg, vec![5, 5, 5, 9]);

        assert!(
            decode_tex_mipmap_to_rgba8(TexFormat::R8, FIF_UNKNOWN, &mip(4, 4, vec![0; 3])).is_err()
        );
    }

    #[test]
    fn decode_bc_blocks_handle_non_multiple_of_four() {
        // DXT1 block: c0 = pure red (0xF800), c1 = 0, all indices 0 -> red.
        let dxt1 = [0x00, 0xF8, 0x00, 0x00, 0, 0, 0, 0];
        let px =
            decode_tex_mipmap_to_rgba8(TexFormat::DXT1, FIF_UNKNOWN, &mip(3, 2, dxt1.to_vec()))
                .unwrap();
        assert_eq!(px.len(), 3 * 2 * 4);
        assert!(px.chunks(4).all(|p| p == [255, 0, 0, 255]));

        // DXT5 block: alpha endpoints 255/0 with all-zero indices -> alpha 255; colour red.
        let mut dxt5 = vec![255, 0, 0, 0, 0, 0, 0, 0];
        dxt5.extend_from_slice(&dxt1);
        let px =
            decode_tex_mipmap_to_rgba8(TexFormat::DXT5, FIF_UNKNOWN, &mip(4, 4, dxt5)).unwrap();
        assert_eq!(px.len(), 4 * 4 * 4);
        assert!(px.chunks(4).all(|p| p == [255, 0, 0, 255]));

        // DXT3 block: explicit 4-bit alpha 0x8 -> 0x88. BC2 colour uses the 4-colour mode even if
        // c0 <= c1, so index 3 is an opaque blend rather than transparent black.
        let mut dxt3 = vec![0x88; 8];
        dxt3.extend_from_slice(&[0x00, 0x00, 0x00, 0xF8, 0xFF, 0xFF, 0xFF, 0xFF]);
        let px =
            decode_tex_mipmap_to_rgba8(TexFormat::DXT3, FIF_UNKNOWN, &mip(4, 4, dxt3)).unwrap();
        assert_eq!(px.len(), 4 * 4 * 4);
        assert!(px.chunks(4).all(|p| p[3] == 0x88 && p[0] > 0));

        assert!(
            decode_tex_mipmap_to_rgba8(TexFormat::DXT1, FIF_UNKNOWN, &mip(4, 4, vec![0; 4]))
                .is_err()
        );
    }

    #[test]
    fn vp8l_meta_group_count_is_bounded_and_counted() {
        struct BW(Vec<u8>, usize);
        impl BW {
            fn put(&mut self, val: u32, n: u32) {
                for i in 0..n {
                    let idx = self.1 / 8;
                    if idx == self.0.len() {
                        self.0.push(0);
                    }
                    if (val >> i) & 1 == 1 {
                        self.0[idx] |= 1 << (self.1 % 8);
                    }
                    self.1 += 1;
                }
            }
        }
        let mut bw = BW(Vec::new(), 0);
        // VP8L header: 4x4, alpha used, version 0. No transforms, no main
        // color cache, meta-Huffman present with huffman_bits=2.
        bw.put(0x2f, 8);
        bw.put(3, 14);
        bw.put(3, 14);
        bw.put(1, 1);
        bw.put(0, 3);
        bw.put(0, 1);
        bw.put(0, 1);
        bw.put(1, 1);
        bw.put(0, 3);
        // Entropy stream (1x1), no color cache, five simple codes:
        // green tree picks G=255 (bit 0), red tree single 255, blue
        // single 0, alpha single 255, distance single 0.
        bw.put(0, 1);
        bw.put(1, 1);
        bw.put(1, 1);
        bw.put(1, 1);
        bw.put(255, 8);
        bw.put(0, 8);
        bw.put(1, 1);
        bw.put(0, 1);
        bw.put(1, 1);
        bw.put(255, 8);
        bw.put(1, 1);
        bw.put(0, 1);
        bw.put(0, 1);
        bw.put(0, 1);
        bw.put(1, 1);
        bw.put(0, 1);
        bw.put(1, 1);
        bw.put(255, 8);
        bw.put(1, 1);
        bw.put(0, 1);
        bw.put(0, 1);
        bw.put(0, 1);
        // The single entropy pixel: green via bit 0.
        bw.put(0, 1);
        assert_eq!(vp8l_meta_groups(&bw.0, None), Some(65536));
        // Wrapped as a WebP container, the probe refuses the extreme
        // group count before decoding.
        let mut webp = Vec::new();
        webp.extend_from_slice(b"RIFF");
        webp.extend_from_slice(&(12 + bw.0.len() as u32).to_le_bytes());
        webp.extend_from_slice(b"WEBPVP8L");
        webp.extend_from_slice(&(bw.0.len() as u32).to_le_bytes());
        webp.extend_from_slice(&bw.0);
        let err = decode_tex_mipmap_to_rgba8(TexFormat::RGBA8888, FIF_WEBP, &mip(4, 4, webp))
            .unwrap_err();
        assert!(
            err.to_string().contains("meta-Huffman"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn vp8l_equal_symbol_simple_code_consumes_one_bit_per_symbol() {
        struct BW(Vec<u8>, usize);
        impl BW {
            fn put(&mut self, val: u32, n: u32) {
                for i in 0..n {
                    let idx = self.1 / 8;
                    if idx == self.0.len() {
                        self.0.push(0);
                    }
                    if (val >> i) & 1 == 1 {
                        self.0[idx] |= 1 << (self.1 % 8);
                    }
                    self.1 += 1;
                }
            }
        }
        let mut bw = BW(Vec::new(), 0);
        // Simple code, 2 symbols, both = 5 (8-bit first symbol form),
        // then sentinel bits 1,0,1,1 for alignment checks.
        bw.put(1, 1);
        bw.put(1, 1);
        bw.put(1, 1);
        bw.put(5, 8);
        bw.put(5, 8);
        bw.put(0b1101, 4);
        let mut br = Vp8lBits {
            data: &bw.0,
            pos: 0,
        };
        let tree = vp8l_read_huffman_code(&mut br, 256).expect("simple code parses");
        // image-webp's build_two_node consumes 1 bit/symbol even when
        // both nodes carry the same symbol: two reads return 5 and
        // leave the reader aligned on the sentinel bits.
        assert_eq!(mini_read_symbol(&mut br, &tree), Some(5));
        assert_eq!(mini_read_symbol(&mut br, &tree), Some(5));
        // The two symbol reads consumed the sentinel's low bits (1,0);
        // the remaining sentinel bits (1,1) are still aligned.
        assert_eq!(br.read(2), Some(0b11));
    }

    #[test]
    fn vp8l_transform_bearing_stream_still_counts_main_groups() {
        struct BW(Vec<u8>, usize);
        impl BW {
            fn put(&mut self, val: u32, n: u32) {
                for i in 0..n {
                    let idx = self.1 / 8;
                    if idx == self.0.len() {
                        self.0.push(0);
                    }
                    if (val >> i) & 1 == 1 {
                        self.0[idx] |= 1 << (self.1 % 8);
                    }
                    self.1 += 1;
                }
            }
            fn simple_single(&mut self, symbol: u32) {
                // Simple code, one symbol: is_first_8bits selects 1- or 8-bit symbol.
                self.put(1, 1);
                self.put(0, 1);
                if symbol < 2 {
                    self.put(0, 1);
                    self.put(symbol, 1);
                } else {
                    self.put(1, 1);
                    self.put(symbol, 8);
                }
            }
        }
        let mut bw = BW(Vec::new(), 0);
        // 4x4 header.
        bw.put(0x2f, 8);
        bw.put(3, 14);
        bw.put(3, 14);
        bw.put(1, 1);
        bw.put(0, 3);
        // Predictor transform (type 0), size_bits=2: 1x1 substream.
        bw.put(1, 1);
        bw.put(0, 2);
        bw.put(0, 3);
        bw.put(0, 1); // substream: no color cache
        bw.simple_single(0); // green
        bw.simple_single(1); // red
        bw.simple_single(0); // blue
        bw.simple_single(1); // alpha
        bw.simple_single(0); // distance
                             // (The single literal pixel consumes no further bits.)
                             // Subtract-green transform (type 2), then end of transforms.
        bw.put(1, 1);
        bw.put(2, 2);
        bw.put(0, 1);
        // Main stream: no color cache, no meta-Huffman -> exactly 1 group.
        bw.put(0, 1);
        bw.put(0, 1);
        assert_eq!(vp8l_meta_groups(&bw.0, None), Some(1));
    }

    #[test]
    fn vp8l_entropy_streaming_counts_multi_megapixel_entropy() {
        struct BW(Vec<u8>, usize);
        impl BW {
            fn put(&mut self, val: u32, n: u32) {
                for i in 0..n {
                    let idx = self.1 / 8;
                    if idx == self.0.len() {
                        self.0.push(0);
                    }
                    if (val >> i) & 1 == 1 {
                        self.0[idx] |= 1 << (self.1 % 8);
                    }
                    self.1 += 1;
                }
            }
            fn simple_single(&mut self, symbol: u32) {
                self.put(1, 1);
                self.put(0, 1);
                if symbol < 2 {
                    self.put(0, 1);
                    self.put(symbol, 1);
                } else {
                    self.put(1, 1);
                    self.put(symbol, 8);
                }
            }
        }
        let mut bw = BW(Vec::new(), 0);
        // 8192x8192 header; meta bits=2 -> entropy image 2048x2048 = 4M+
        // pixels (past the old 1Mpx bail that reported "unknown").
        bw.put(0x2f, 8);
        bw.put(8191, 14);
        bw.put(8191, 14);
        bw.put(1, 1);
        bw.put(0, 3);
        bw.put(0, 1); // no transforms
        bw.put(0, 1); // main: no color cache
        bw.put(1, 1); // meta-Huffman present
        bw.put(0, 3); // huffman_bits = 2
        bw.put(0, 1); // entropy: no color cache
        bw.simple_single(255); // green
        bw.simple_single(255); // red
        bw.simple_single(0); // blue
        bw.simple_single(255); // alpha
        bw.simple_single(0); // distance
        assert_eq!(vp8l_meta_groups(&bw.0, None), Some(65536));
    }

    #[test]
    fn mini_huffman_table_decodes_canonical_codes() {
        // Lengths [1,2,3,3]: codes 0, 10, 110, 111 for symbols 0..3.
        let tree = mini_from_lengths(&[1, 2, 3, 3]).unwrap();
        let read_with_bits = |bits: &[u32]| {
            let mut byte = 0u8;
            for (i, &b) in bits.iter().enumerate() {
                byte |= (b as u8) << i;
            }
            let mut br = Vp8lBits {
                data: &[byte],
                pos: 0,
            };
            mini_read_symbol(&mut br, &tree)
        };
        assert_eq!(read_with_bits(&[0]), Some(0));
        assert_eq!(read_with_bits(&[1, 0]), Some(1));
        assert_eq!(read_with_bits(&[1, 1, 0]), Some(2));
        assert_eq!(read_with_bits(&[1, 1, 1]), Some(3));
        // A lone symbol consumes no bits.
        let single = mini_from_lengths(&[0, 4, 0]).unwrap();
        let mut br = Vp8lBits { data: &[], pos: 0 };
        assert_eq!(mini_read_symbol(&mut br, &single), Some(1));
        assert_eq!(br.pos, 0);
    }

    #[test]
    fn vp8l_entropy_rejects_oversized_dims_before_counting() {
        // 16384x16384 header, no meta-Huffman: the entropy image is the
        // full 16384x16384 = 268M pixels, whose 6 B/px charge alone
        // busts the 512 MiB cap — rejected from the header dims before
        // any per-pixel counting (the stream carries no pixel data at
        // all after the header, so only the early bound explains the
        // immediate `None` here rather than a tree parse).
        struct BW(Vec<u8>, usize);
        impl BW {
            fn put(&mut self, val: u32, n: u32) {
                for i in 0..n {
                    let idx = self.1 / 8;
                    if idx == self.0.len() {
                        self.0.push(0);
                    }
                    if (val >> i) & 1 == 1 {
                        self.0[idx] |= 1 << (self.1 % 8);
                    }
                    self.1 += 1;
                }
            }
        }
        let mut bw = BW(Vec::new(), 0);
        bw.put(0x2f, 8);
        bw.put(16383, 14);
        bw.put(16383, 14);
        bw.put(1, 1);
        bw.put(0, 3);
        bw.put(0, 1); // no transforms
        bw.put(0, 1); // main: no color cache
        bw.put(1, 1); // meta-Huffman present
        bw.put(0, 3); // huffman_bits = 2 -> entropy 4096x4096; the header pixel bound rejects first regardless
        assert_eq!(vp8l_meta_groups(&bw.0, None), None);
        // Directly: entropy groups at the oversized dims refuse at once,
        // consuming no bits — the pixel-count bound decided it.
        let mut br = Vp8lBits { data: &[], pos: 0 };
        assert_eq!(vp8l_entropy_groups(&mut br, 16384, 16384), None);
        assert_eq!(br.pos, 0, "rejected from dims alone, before counting");
    }

    #[test]
    fn webp_lossless_roundtrip_passes_the_retained_peak_probe() {
        // A real encoder VP8L stream (predictor/subtract-green transforms
        // per the encoder defaults) must pass the meta-group probe: the
        // transform substreams are skipped boundedly and the main stream
        // counted, never failing closed as "unknown".
        let mut img = image::RgbaImage::new(8, 8);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgba([(x * 32) as u8, (y * 32) as u8, ((x + y) * 16) as u8, 200]);
        }
        let mut webp = Vec::new();
        img.write_to(&mut Cursor::new(&mut webp), image::ImageFormat::WebP)
            .unwrap();
        let out =
            decode_tex_mipmap_to_rgba8(TexFormat::RGBA8888, FIF_WEBP, &mip(8, 8, webp)).unwrap();
        assert_eq!(out, img.into_raw());
    }

    #[test]
    fn decode_embedded_png() {
        let mut png = Vec::new();
        let img = image::RgbaImage::from_pixel(2, 1, image::Rgba([1, 2, 3, 255]));
        img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let out = decode_tex_mipmap_to_rgba8(TexFormat::RGBA8888, 13, &mip(2, 1, png)).unwrap();
        assert_eq!(out, vec![1, 2, 3, 255, 1, 2, 3, 255]);
    }

    #[test]
    fn decode_container_image_bounded_charges_before_decoder() {
        let mut png = Vec::new();
        let img = image::RgbaImage::from_pixel(2, 1, image::Rgba([1, 2, 3, 255]));
        img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        // Generous cap: decodes exactly like the in-crate container path.
        let out = decode_container_image_bounded(&png, 512 * 1024 * 1024).unwrap();
        assert_eq!(out.into_raw(), vec![1, 2, 3, 255, 1, 2, 3, 255]);
        // A cap below the 8-byte RGBA peak rejects (any retained charge
        // only raises the peak).
        assert!(decode_container_image_bounded(&png, 4).is_err());
        // Zero cap rejects outright.
        assert!(decode_container_image_bounded(&png, 0).is_err());
        // A malformed JPEG scan fails the retained bound closed at its
        // 512 MiB cap, so even a mid-size budget rejects BEFORE the
        // decoder is constructed.
        let junk_jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        assert!(decode_container_image_bounded(&junk_jpeg, 1024 * 1024).is_err());
    }

    #[test]
    fn animated_alph_vp8_dims_mismatch_fails_closed() {
        // Animated WebP whose first ANMF frame is 100x100, carrying an
        // ALPH subchunk then a VP8 stream: inner VP8 dims exceeding the
        // frame (or zero) must fail the retained-peak probe closed —
        // the decoder's frame path would panic filling the frame
        // buffer, and charging caller dims hid the mismatch.
        let build = |vp8_w: u16, vp8_h: u16| {
            let mut vp8 = vec![0u8; 10];
            vp8[3..6].copy_from_slice(&[0x9d, 0x01, 0x2a]);
            vp8[6..8].copy_from_slice(&vp8_w.to_le_bytes());
            vp8[8..10].copy_from_slice(&vp8_h.to_le_bytes());
            let mut anmf_payload = vec![0u8; 16];
            // Frame width/height are 24-bit LE (dim - 1) at +6/+9: 100x100.
            anmf_payload[6..9].copy_from_slice(&99u32.to_le_bytes()[..3]);
            anmf_payload[9..12].copy_from_slice(&99u32.to_le_bytes()[..3]);
            let mut anmf = Vec::new();
            anmf.extend_from_slice(b"ANMF");
            let alph = [0u8; 1]; // raw ALPH: info byte 0
            let anmf_size =
                16 + 8 + alph.len() + (alph.len() & 1) + 8 + vp8.len() + (vp8.len() & 1);
            anmf.extend_from_slice(&(anmf_size as u32).to_le_bytes());
            anmf.extend_from_slice(&anmf_payload);
            anmf.extend_from_slice(b"ALPH");
            anmf.extend_from_slice(&(alph.len() as u32).to_le_bytes());
            anmf.extend_from_slice(&alph);
            if alph.len() & 1 == 1 {
                anmf.push(0);
            }
            anmf.extend_from_slice(b"VP8 ");
            anmf.extend_from_slice(&(vp8.len() as u32).to_le_bytes());
            anmf.extend_from_slice(&vp8);
            if vp8.len() & 1 == 1 {
                anmf.push(0);
            }
            let mut vp8x_payload = vec![0u8; 10];
            vp8x_payload[0] = 0x02; // animation flag
            let mut vp8x = Vec::new();
            vp8x.extend_from_slice(b"VP8X");
            vp8x.extend_from_slice(&10u32.to_le_bytes());
            vp8x.extend_from_slice(&vp8x_payload);
            let riff_size = 4 + vp8x.len() + anmf.len();
            let mut bytes = Vec::new();
            bytes.extend_from_slice(b"RIFF");
            bytes.extend_from_slice(&(riff_size as u32).to_le_bytes());
            bytes.extend_from_slice(b"WEBP");
            bytes.extend_from_slice(&vp8x);
            bytes.extend_from_slice(&anmf);
            bytes
        };
        // Matching inner dims probe to a charge like any animated VP8.
        assert!(webp_retained_peak(&build(100, 100), 100, 100).is_some());
        // Exceeding the ANMF frame fails closed.
        assert_eq!(webp_retained_peak(&build(200, 100), 100, 100), None);
        assert_eq!(webp_retained_peak(&build(100, 200), 100, 100), None);
        // SMALLER inner dims fail closed too: the frame buffer is sized to
        // the ANMF dims and filling it from a smaller inner frame panics.
        assert_eq!(webp_retained_peak(&build(99, 100), 100, 100), None);
        assert_eq!(webp_retained_peak(&build(100, 99), 100, 100), None);
        assert_eq!(webp_retained_peak(&build(50, 50), 100, 100), None);
        // Zero inner dims against the nonzero frame fail closed too
        // (previously charged at the caller's dims).
        assert_eq!(webp_retained_peak(&build(0, 100), 100, 100), None);
        assert_eq!(webp_retained_peak(&build(100, 0), 100, 100), None);
    }

    #[test]
    fn vp8_partition_claimed_charges_both_lf_flag_interpretations() {
        // Real libvpx keyframe header (64x48, first partition 128 B;
        // loop-filter adjustments enabled with delta update): the
        // vendored nested-flag parse reads num_partitions=1, the plainer
        // single-flag parse reads 4. The claimed charge must include the
        // size-array entries the 4-partition reading claims, not just the
        // first-partition allocation.
        let mut bytes: Vec<u8> = vec![
            0x10, 0x10, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x00, 0x30, 0x00, 0x00, 0x07, 0x08, 0x85,
            0x85, 0x88, 0x85, 0x84, 0x88, 0x02, 0x02, 0x02, 0x75, 0xba, 0x24, 0xef, 0x3e, 0x5b,
            0xf9, 0x29, 0xf8, 0xc1, 0xf2, 0x13, 0x68, 0x7e, 0x85, 0xf7, 0xb3, 0xf6, 0xaf, 0x70,
            0x90, 0x82, 0xf5, 0xc7, 0xd4, 0x07, 0xb6, 0x2f, 0xf0, 0x1c, 0xe3, 0xdf, 0xdd, 0xff,
            0x28, 0x37, 0x88, 0x37, 0x93, 0x7f, 0x80, 0xfa, 0x9c, 0xf5, 0x00, 0xf9, 0x2a, 0xfe,
            0xc9, 0x7c, 0x00, 0xfe, 0xb7, 0xfa, 0x88, 0xff, 0x55, 0xbb, 0xb9, 0xf4, 0x07, 0xf9,
            0x1d, 0x9f, 0xfe, 0x0e, 0x2d, 0x04, 0xbc, 0x01, 0xf4, 0x01, 0xf6, 0xbf, 0xb8, 0xbd,
            0xf6, 0x0c, 0xa0, 0xdd, 0xc4, 0x63, 0x46, 0xa1, 0xd0, 0x11, 0xad, 0xe8, 0xdc, 0x2b,
            0x25, 0x7a, 0xec, 0xbf, 0x8a, 0xd1, 0x0e, 0xf5, 0xb9, 0x1b, 0xfc, 0xd5, 0x04, 0xe1,
            0x0b, 0xd5, 0x2f, 0x65, 0xbd, 0x6a, 0xe3, 0xf4, 0x94, 0x4c, 0x48, 0x80,
        ];
        assert_eq!(bytes.len(), 138);
        for claimed in [1000u32, 2000, 3000, 4000, 5000, 6000, 7000] {
            bytes.extend_from_slice(&claimed.to_le_bytes()[..3]);
        }
        // first_alloc = ceil4(128) = 128; 4-partition reading claims
        // three more entries (1000 + 2000 + 3000).
        assert_eq!(
            vp8_partition_claimed_bytes(&bytes, 0, bytes.len()),
            128 + 6000
        );
    }

    #[test]
    fn embedded_retained_bound_covers_jpeg_copy_and_png_iccp() {
        fn seg(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
            out.extend_from_slice(&[0xFF, marker]);
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
        }
        // zune per-component scratch for the 800x800 4:2:0 frames below.
        let scratch_800 =
            embedded_jpeg_scratch_bytes(800, &[(2, 2), (1, 1), (1, 1)], 512 * 1024 * 1024);
        // JPEG: whole-input copy only (an unknown APP0 segment, one
        // SOS, entropy, EOI).
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        jpeg.extend_from_slice(&4090u16.to_be_bytes());
        jpeg.resize(jpeg.len() + 4088, 0);
        seg(&mut jpeg, 0xDA, &[1u8, 0, 0, 0, 0, 0]);
        jpeg.extend_from_slice(&[0x11, 0xFF, 0x00, 0xFF, 0xD9]);
        assert_eq!(
            embedded_retained_bound(&jpeg),
            jpeg_read_to_end_peak(jpeg.len() as u64)
        );
        // Progressive JPEG: input copy + APP13 IPTC copy + SOF2
        // coefficient blocks (800x800 4:2:0 -> 15000 blocks * 128 B).
        let mut prog = vec![0xFF, 0xD8];
        let mut app13 = b"Photoshop 3.0\0".to_vec();
        app13.extend_from_slice(&vec![b'z'; 500]);
        seg(&mut prog, 0xED, &app13);
        seg(
            &mut prog,
            0xC2,
            &[
                8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
            ],
        );
        seg(&mut prog, 0xDA, &[1u8, 0, 0, 0, 0, 0]);
        prog.extend_from_slice(&[0x11, 0xFF, 0x00, 0xFF, 0xD9]);
        assert_eq!(
            embedded_retained_bound(&prog),
            jpeg_read_to_end_peak(prog.len() as u64) + 500 + 15_000 * 128 + scratch_800
        );
        // Inter-scan APP2 ICC after the first SOS (entropy incl. an
        // RSTn between): retained like a header copy.
        let mut prog2 = vec![0xFF, 0xD8];
        seg(
            &mut prog2,
            0xC2,
            &[
                8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
            ],
        );
        seg(&mut prog2, 0xDA, &[1u8, 0, 0, 0, 0, 0]);
        prog2.extend_from_slice(&[0x11, 0xFF, 0x00, 0xFF, 0xD3]);
        let mut icc = b"ICC_PROFILE\0".to_vec();
        icc.extend_from_slice(&[1, 1]);
        icc.extend_from_slice(&vec![b'y'; 640]);
        seg(&mut prog2, 0xE2, &icc);
        seg(&mut prog2, 0xDA, &[1u8, 0, 0, 0, 0, 0]);
        prog2.extend_from_slice(&[0x22, 0xFF, 0xD9]);
        // ICC data charged at alloc-rounded capacity (640 -> 1024) + 32 B slot.
        assert_eq!(
            embedded_retained_bound(&prog2),
            jpeg_read_to_end_peak(prog2.len() as u64) + 1024 + 32 + 15_000 * 128 + scratch_800
        );
        // GIF: direct non-interlaced frame charges whole-frame indexed
        // staging (1 B/px) plus XMP (11+21) and ICC (30) extension bytes.
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&100u16.to_le_bytes());
        gif.extend_from_slice(&100u16.to_le_bytes());
        gif.extend_from_slice(&[0, 0, 0]);
        gif.extend_from_slice(&[0x21, 0xFF, 11]);
        gif.extend_from_slice(b"XMP DataXMP");
        gif.extend_from_slice(&[10]);
        gif.extend_from_slice(&[b'x'; 10]);
        gif.extend_from_slice(&[20]);
        gif.extend_from_slice(&[b'x'; 20]);
        gif.push(0);
        gif.extend_from_slice(&[0x21, 0xFF, 11]);
        gif.extend_from_slice(b"ICCRGBG1012");
        gif.extend_from_slice(&[30]);
        gif.extend_from_slice(&[b'y'; 30]);
        gif.push(0);
        gif.push(0x2C);
        gif.extend_from_slice(&0u16.to_le_bytes());
        gif.extend_from_slice(&0u16.to_le_bytes());
        gif.extend_from_slice(&100u16.to_le_bytes());
        gif.extend_from_slice(&100u16.to_le_bytes());
        gif.push(0);
        // XMP/ICC charged at the 1.5x growth transient over the
        // 2x-length capacity bound (photo-api mirror): XMP length is 33
        // (11 + 21 data/length bytes + 1 terminator byte, which the gif
        // crate still pushes through its XMP arm) -> capacity 66,
        // transient 66 + 33 = 99; ICC length 30 (no terminator byte) ->
        // capacity 60, transient 60 + 30 = 90.
        assert_eq!(embedded_retained_bound(&gif), 100 * 100 + 99 + 90);
        // PNG: iCCP at compressed + decompressed, zTXt at 2x, pre-IDAT only.
        fn chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(ty);
            out.extend_from_slice(data);
            // Valid CRC over type+data: the walk CRC-validates iCCP/eXIf
            // before marking them seen, so the first iCCP below must be a
            // good-CRC chunk to be inflated/charged as the first.
            let mut crc: u32 = 0xFFFF_FFFF;
            for &b in ty.iter().chain(data.iter()) {
                let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
                crc = PNG_CRC_TABLE[idx] ^ (crc >> 8);
            }
            out.extend_from_slice(&(crc ^ 0xFFFF_FFFF).to_be_bytes());
        }
        use std::io::Write as _;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&vec![9u8; 50_000]).unwrap();
        let profile = enc.finish().unwrap();
        let mut iccp = b"ICC\0".to_vec();
        iccp.push(0);
        iccp.extend_from_slice(&profile);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut png, b"IHDR", &[0u8; 13]);
        chunk(&mut png, b"iCCP", &iccp);
        // Valid zTXt payload (keyword NUL + method 0), 1234 bytes total.
        let mut ztxt = b"key\0\0".to_vec();
        ztxt.extend_from_slice(&vec![b'z'; 1229]);
        chunk(&mut png, b"zTXt", &ztxt);
        chunk(&mut png, b"IDAT", &[]);
        chunk(&mut png, b"tEXt", &vec![b't'; 9999]); // post-final-IDAT: header peek only, not counted
                                                     // The reused raw chunk buffer's growth telescopes: the iCCP
                                                     // delta (peak(iccp_len)) plus the zTXt delta
                                                     // (peak(1234) - peak(iccp_len)) sums to the largest chunk's
                                                     // peak alone — the smaller first chunk's peak is not summed
                                                     // again per chunk.
        assert_eq!(
            embedded_retained_bound(&png),
            png_growth_peak(1234)
                + iccp_inflate_peak(50_000)
                + 2 * PNG_ENTRY_OVERHEAD_BYTES
                + 1234
                // Keyword String peak net of Latin-1 length: "key" is
                // 3 bytes, no high bytes — collect capacity is the
                // 8-byte Vec minimum -> +5 over the copy charge.
                + embedded_png_keyword_string_peak(3, 0).saturating_sub(3),
            "iCCP inflate + telescoped raw delta/zTXt exact copy + keyword peak (+112/entry), post-final-IDAT ignored"
        );
        // Keyword-string peak model (photo-api twin values): a sparse-
        // high 79-byte keyword peaks at 237 (not next-pow2-of-expanded
        // 192), an all-high one also at 237 (not 384), and growth is
        // charged net of the Latin-1 length already inside the copy.
        assert_eq!(embedded_png_keyword_string_peak(79, 1), 237);
        assert_eq!(embedded_png_keyword_string_peak(79, 79), 237);
        assert_eq!(embedded_png_keyword_string_peak(79, 0), 79);
        assert_eq!(embedded_png_keyword_string_peak(9, 1), 27);
        assert_eq!(embedded_png_keyword_string_peak(5, 5), 24);
        assert_eq!(embedded_png_keyword_growth(b"key\0\0"), 5);
        assert_eq!(embedded_png_keyword_growth(&[0xE9, 0xE9, b'k', 0, 0]), 5);
        // Bad-CRC text chunks (tEXt/zTXt/iTXt): png skips the ancillary
        // parse entirely on a CRC mismatch, so each charges ONLY its
        // compressed growth peak — no retained copy/capacity, no entry
        // overhead, no iTXt Vec slot — exactly like bad-CRC iCCP/eXIf.
        {
            let text = b"key\0value".to_vec();
            let ztxt_bad = b"key\0\0zzz".to_vec();
            let itxt_bad = b"key\0\x00\x00\0\0text".to_vec();
            let mut badpng = b"\x89PNG\r\n\x1a\n".to_vec();
            chunk(&mut badpng, b"IHDR", &[0u8; 13]);
            for (ty, data) in [
                (b"tEXt".as_slice(), &text),
                (b"zTXt".as_slice(), &ztxt_bad),
                (b"iTXt".as_slice(), &itxt_bad),
            ] {
                chunk(&mut badpng, ty.try_into().unwrap(), data);
                let last = badpng.len() - 1;
                badpng[last] ^= 1; // corrupt the stored CRC
            }
            chunk(&mut badpng, b"IDAT", &[]);
            // Telescoped raw-buffer growth: successive maxima only
            // (IHDR 13 -> delta peak(13); the smaller bad-CRC text
            // chunks 9/8/12 -> 0), summing to the largest chunk's peak
            // — never each chunk's full peak. (Round-53: the fixed-size
            // IHDR Process chunk now charges its growth delta too.)
            assert_eq!(
                embedded_retained_bound(&badpng),
                png_growth_peak(13),
                "bad-CRC text chunks charge telescoped raw growth only"
            );
        }
        // Junk byte before APP2 + SOF2: byte-scan resync (zune-style)
        // still finds both (a length-walk from the junk byte overshoots).
        let mut junky = vec![0xFF, 0xD8, 0x42];
        let mut app2 = b"ICC_PROFILE\0".to_vec();
        app2.extend_from_slice(&[1, 1]);
        app2.extend_from_slice(&vec![b'y'; 2000]);
        seg(&mut junky, 0xE2, &app2);
        seg(
            &mut junky,
            0xC2,
            &[
                8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
            ],
        );
        seg(&mut junky, 0xDA, &[1u8, 0, 0, 0, 0, 0]);
        junky.extend_from_slice(&[0x11, 0xFF, 0xD9]);
        assert_eq!(
            embedded_retained_bound(&junky),
            jpeg_read_to_end_peak(junky.len() as u64) + 2048 + 32 + 15_000 * 128 + scratch_800
        );
        // RST marker is LENGTH-skipped (zune UNKNOWN arm): a planted FFDA
        // inside its payload must not end the walk before the APP2 copy.
        let mut rst = vec![0xFF, 0xD8];
        seg(&mut rst, 0xD5, &[0xFF, 0xDA, 0x00, 0x06, 1, 2]);
        seg(&mut rst, 0xE2, &app2);
        seg(&mut rst, 0xDA, &[1u8, 0, 0, 0, 0, 0]);
        rst.extend_from_slice(&[0x11, 0xFF, 0xD9]);
        assert_eq!(
            embedded_retained_bound(&rst),
            jpeg_read_to_end_peak(rst.len() as u64) + 2048 + 32
        );
        // Fake SOF3 before the real SOF2 does not shadow dims/coeffs.
        let mut fake = vec![0xFF, 0xD8];
        seg(
            &mut fake,
            0xC3,
            &[8u8, 0x00, 0x0A, 0x00, 0x0A, 1, 1, 0x11, 0],
        );
        seg(
            &mut fake,
            0xC2,
            &[
                8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
            ],
        );
        seg(&mut fake, 0xDA, &[1u8, 0, 0, 0, 0, 0]);
        fake.extend_from_slice(&[0x11, 0xFF, 0xD9]);
        assert_eq!(
            embedded_retained_bound(&fake),
            jpeg_read_to_end_peak(fake.len() as u64) + 15_000 * 128 + scratch_800
        );
        // Baseline SOF0: full first scan (Ns=3) charges no coefficients;
        // partial first scan (Ns=1) retains full-frame blocks like SOF2.
        let mut base = vec![0xFF, 0xD8];
        seg(
            &mut base,
            0xC0,
            &[
                8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
            ],
        );
        seg(&mut base, 0xDA, &[3u8, 0, 0, 0, 0, 0, 0]);
        base.extend_from_slice(&[0x11, 0xFF, 0x00, 0xFF, 0xD9]);
        assert_eq!(
            embedded_retained_bound(&base),
            jpeg_read_to_end_peak(base.len() as u64) + scratch_800
        );
        let mut partial = base.clone();
        let sos_pos = partial.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
        partial[sos_pos + 4] = 1;
        assert_eq!(
            embedded_retained_bound(&partial),
            jpeg_read_to_end_peak(partial.len() as u64) + 15_000 * 128 + scratch_800
        );
        // Other formats charge nothing here.
        assert_eq!(embedded_retained_bound(b"RIFF....WEBP"), 0);
    }

    #[test]
    fn embedded_png_chunk_walk_caps_at_one_million_chunks() {
        // Minimal empty iTXt chunks: past 1<<20 pre-IDAT chunks the walk
        // fails closed at the cap (per-entry charges alone would also
        // accumulate, but the count cap bounds the walk itself).
        fn chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(ty);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0, 0, 0, 0]);
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut png, b"IHDR", &[0u8; 13]);
        for _ in 0..((1 << 20) + 1) {
            chunk(&mut png, b"iTXt", &[]);
        }
        chunk(&mut png, b"IDAT", &[]);
        assert_eq!(embedded_retained_bound(&png), 512 * 1024 * 1024);
        // Round-48: the capped bound saturates at the CALLER's cap,
        // not a hard 512 MiB — a budget above 512 MiB is charged the
        // fail-closed cap itself, never undercharged to 512 MiB.
        assert_eq!(
            embedded_retained_bound_capped(&png, 1024 * 1024 * 1024),
            1024 * 1024 * 1024
        );
        assert_eq!(embedded_retained_bound_capped(&png, 12_345), 12_345);
        // Growth-peak helpers: capacity and old+new transient.
        assert_eq!(png_capacity_bound(0), 0);
        assert_eq!(png_capacity_bound(1), 1);
        assert_eq!(png_capacity_bound(65), 128);
        assert_eq!(png_growth_peak(65), 128 + 64);
        assert_eq!(
            png_growth_peak(170 * 1024 * 1024),
            256 * 1024 * 1024 * 3 / 2
        );
    }

    #[test]
    fn round56_embedded_png_unfilter_buffer_and_ztxt_invalid_method_twin_charges() {
        fn chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(ty);
            out.extend_from_slice(data);
            let mut crc: u32 = 0xFFFF_FFFF;
            for &b in ty.iter().chain(data.iter()) {
                let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
                crc = PNG_CRC_TABLE[idx] ^ (crc >> 8);
            }
            out.extend_from_slice(&(crc ^ 0xFFFF_FFFF).to_be_bytes());
        }
        fn ihdr(width: u32, height: u32, bit_depth: u8, color_type: u8) -> Vec<u8> {
            let mut d = Vec::with_capacity(13);
            d.extend_from_slice(&width.to_be_bytes());
            d.extend_from_slice(&height.to_be_bytes());
            d.extend_from_slice(&[bit_depth, color_type, 0, 0, 0]);
            d
        }
        // Valid IHDR: the UnfilteringBuffer peak (photo-api twin) is
        // charged alongside the IHDR raw-buffer growth delta.
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut png, b"IHDR", &ihdr(800, 600, 8, 2));
        chunk(&mut png, b"IDAT", &[]);
        chunk(&mut png, b"IEND", &[]);
        let mut max_raw: u64 = 0;
        let d_ihdr = raw_growth_delta(&mut max_raw, 13);
        assert_eq!(
            embedded_retained_bound(&png),
            d_ihdr + embedded_png_unfilter_buffer_peak(800, 600, 8, 2),
            "valid IHDR charges the UnfilteringBuffer peak"
        );
        // The twin model itself (photo-api values): 800x600 RGB-8
        // peaks at growth(141_665) + one 2401-byte scratch row.
        assert_eq!(
            embedded_png_unfilter_buffer_peak(800, 600, 8, 2),
            png_growth_peak(141_665) + 2401
        );
        // Invalid IHDR (zero dims): png rejects it in `parse_ihdr`
        // before allocating the buffer — no unfilter charge.
        assert_eq!(embedded_png_unfilter_buffer_peak(0, 600, 8, 2), 0);
        assert_eq!(embedded_png_unfilter_buffer_peak(800, 600, 3, 2), 0);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut png, b"IHDR", &[0u8; 13]);
        chunk(&mut png, b"IDAT", &[]);
        chunk(&mut png, b"IEND", &[]);
        assert_eq!(embedded_retained_bound(&png), d_ihdr);
        // Invalid-method zTXt (CRC-valid): keyword String peak charged
        // (photo-api ZtxtInvalidMethod twin); bad-CRC charges none.
        let mut data = b"key\0".to_vec();
        data.extend_from_slice(&[1]);
        data.extend_from_slice(b"hello");
        let make = |corrupt_crc: bool| {
            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            chunk(&mut png, b"IHDR", &[0u8; 13]);
            let mut c = Vec::new();
            chunk(&mut c, b"zTXt", &data);
            if corrupt_crc {
                let last = c.len() - 1;
                c[last] ^= 1;
            }
            png.extend_from_slice(&c);
            chunk(&mut png, b"IDAT", &[]);
            png
        };
        let mut max_raw: u64 = 0;
        let d1 = raw_growth_delta(&mut max_raw, 13);
        let d2 = raw_growth_delta(&mut max_raw, data.len() as u64);
        assert_eq!(
            embedded_retained_bound(&make(false)),
            d1 + d2 + embedded_png_keyword_string_peak(3, 0),
            "invalid-method zTXt charges the keyword peak"
        );
        assert_eq!(
            embedded_retained_bound(&make(true)),
            d1 + d2,
            "bad-CRC zTXt never reaches the method gate"
        );
    }

    #[test]
    fn embedded_png_charges_inter_idat_but_only_peeks_post_final_idat() {
        fn chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(ty);
            out.extend_from_slice(data);
            let mut crc: u32 = 0xFFFF_FFFF;
            for &b in ty.iter().chain(data.iter()) {
                let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
                crc = PNG_CRC_TABLE[idx] ^ (crc >> 8);
            }
            out.extend_from_slice(&(crc ^ 0xFFFF_FFFF).to_be_bytes());
        }
        // Inter-IDAT ancillary (between the first and final IDAT) is
        // read and retained like pre-IDAT text; an inter-IDAT iCCP is
        // rejected by png once IDAT began (raw delta only). Chunks
        // after the FINAL IDAT are never read beyond the first one's
        // header peek: neither its data nor any later chunk charges.
        let mut inter = b"key\0value".to_vec();
        inter.resize(100, b'x');
        let mut inter_iccp = b"ICC\0\0".to_vec();
        inter_iccp.resize(200, b'y');
        let make = |post_len: usize| {
            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            chunk(&mut png, b"IHDR", &[0u8; 13]);
            chunk(&mut png, b"IDAT", &[]);
            chunk(&mut png, b"tEXt", &inter);
            chunk(&mut png, b"iCCP", &inter_iccp);
            chunk(&mut png, b"IDAT", &[]);
            chunk(&mut png, b"tEXt", &vec![b't'; post_len]);
            chunk(&mut png, b"eXIf", &vec![b'e'; 500]);
            chunk(&mut png, b"IEND", &[]);
            png
        };
        let mut max_raw: u64 = 0;
        let d_text = raw_growth_delta(&mut max_raw, 100);
        let d_iccp = raw_growth_delta(&mut max_raw, 200);
        let expected = d_text
            + png_growth_peak(200)
            + d_iccp
            + png_capacity_bound(1) * PNG_ENTRY_OVERHEAD_BYTES;
        assert_eq!(embedded_retained_bound(&make(9999)), expected);
        // A different post-final chunk size charges identically:
        // header-only peek, no data retention.
        assert_eq!(embedded_retained_bound(&make(5)), expected);
    }

    #[test]
    fn round53_exif_double_charge_fixed_chunks_and_jpeg_byte_budget() {
        fn chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(ty);
            out.extend_from_slice(data);
            let mut crc: u32 = 0xFFFF_FFFF;
            for &b in ty.iter().chain(data.iter()) {
                let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
                crc = PNG_CRC_TABLE[idx] ^ (crc >> 8);
            }
            out.extend_from_slice(&(crc ^ 0xFFFF_FFFF).to_be_bytes());
        }
        // PNG: IHDR (13) and gAMA (4) are fixed-size Process chunks whose
        // raw-buffer growth telescopes into the largest chunk's peak;
        // the first good-CRC eXIf charges TWO copies (retained +
        // orientation clone) + entry overhead.
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut png, b"IHDR", &[0u8; 13]);
        chunk(&mut png, b"gAMA", &[0u8; 4]);
        chunk(&mut png, b"eXIf", &vec![b'e'; 500]);
        chunk(&mut png, b"IDAT", &[]);
        chunk(&mut png, b"IEND", &[]);
        assert_eq!(
            embedded_retained_bound(&png),
            png_growth_peak(500) + 2 * 500 + PNG_ENTRY_OVERHEAD_BYTES
        );

        // JPEG: >256 APP2 ICC segments in one scan run are retained by
        // zune (byte-budgeted walk), not failed closed at a segment
        // count cap.
        fn seg(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
            out.extend_from_slice(&[0xFF, marker]);
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
        }
        let scratch_800 =
            embedded_jpeg_scratch_bytes(800, &[(2, 2), (1, 1), (1, 1)], 512 * 1024 * 1024);
        let mut jpg = vec![0xFF, 0xD8];
        seg(
            &mut jpg,
            0xC2,
            &[
                8u8, 0x03, 0x20, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
            ],
        );
        let mut icc = b"ICC_PROFILE\0".to_vec();
        icc.extend_from_slice(&[1, 1]);
        icc.extend_from_slice(&vec![b'y'; 10]);
        for _ in 0..300 {
            seg(&mut jpg, 0xE2, &icc);
        }
        seg(&mut jpg, 0xDA, &[1u8, 0, 0, 0, 0, 0]);
        jpg.extend_from_slice(&[0x11, 0xFF, 0xD9]);
        // Each ICC segment charges its post-prefix data (payload 24 B -
        // 14 B header = 10 B) at capacity, plus the entry Vec's
        // growth-peak slots at finalize — computed with the same
        // helpers the bound uses.
        let data_len = (icc.len() - 14) as u64;
        let expected = jpeg_read_to_end_peak(jpg.len() as u64)
            + 300 * png_capacity_bound(data_len)
            + png_vec_growth_peak_elems(300) * 32
            + 15_000 * 128
            + scratch_800;
        assert_eq!(embedded_retained_bound(&jpg), expected);
    }
}
