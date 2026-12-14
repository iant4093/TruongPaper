//! Static 3D `.mdl` meshes referenced directly by a scene `model` object (`MDLV0016`/`MDLV0023`).
//!
//! Layout (reverse-engineered from shipped workshop scenes; cross-checked with the viewers
//! `linux-wallpaperengine` / `wallpaper-engine-kde-plugin`):
//!
//! ```text
//! "MDLVnnnn" NUL | u32 legacy vertex format | u32 materials-per-mesh M
//! | u32 mesh (submesh) count
//! per mesh:
//!   M NUL-terminated material paths (the first mesh's first is kept
//!   as `material`)
//!   | u32 flags (bit0: indices are u32; bit1: one extra word follows;
//!     other bits are version flags with no inline payload here)
//!   | [u32 extra word when bit1]
//!   | [bbox min f32x3, max f32x3 (MDLV0017+)]
//!   | u32 vertex format bitmask (MDLV0015+; else the legacy format)
//!   | u32 vertex bytes | vertices (stride/field offsets computed
//!     from the format bits: position 0x1, PositionVec4 0x10000
//!     (second), normal 0x2, tangent4 0x4, blend indices/weights
//!     0x800000/0x1000000, texcoord vec2/vec3/vec4 0x8/0x10/0x20,
//!     further texcoord channels C1..C5 at bits 6/9/12/17/20,
//!     PositionC1 0x2000000, Color 0x8000 last — interleaved in
//!     that table order)
//!   | u32 index bytes | indices (u16, or u32 when the flags bit0 is
//!     set / the mesh has over 65535 vertices)
//!   | [MDLV0021+ texture-layout/bone-range blobs]
//!   | [MDLV0023+ clipping-mask groups]
//! Submeshes are merged into one vertex/index list (indices rebased
//! per part) since callers draw a single mesh with the first
//! material; the model bounding box is the union of the part boxes.
//! ```

use std::io::{Error, ErrorKind, Result as IoResult};

/// Bytes per static vertex in the FULL format (`0xF`:
/// `pos 12 + normal 12 + tangent 16 + uv 8`). Other format bitmask
/// subsets compute smaller strides (see `layout_from_format`).
pub const STATIC_VERTEX_STRIDE: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StaticMdlVertex {
    pub position: [f32; 3],
    pub normal: [f32; 3],
    pub tangent: [f32; 4],
    pub uv: [f32; 2],
}

#[derive(Debug, Clone)]
pub struct StaticMdl {
    pub version: String,
    /// VFS path of the material json (e.g. `materials/models/1/Material__50.json`).
    pub material: String,
    pub bbox_min: [f32; 3],
    pub bbox_max: [f32; 3],
    pub vertices: Vec<StaticMdlVertex>,
    pub indices: Vec<u32>,
}

fn bad(msg: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidData, msg.into())
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn f32_at(b: &[u8], at: usize) -> f32 {
    f32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Computed static-vertex layout for one format bitmask word:
/// stride plus the byte offset of each field this parser keeps.
/// Fields are interleaved in fixed TABLE order (not bit order):
/// position, PositionVec4 (bit 16, second), normal, tangent4,
/// blend indices/weights (bits 23/24), then texcoord channels
/// (channel 0 as vec2/vec3/vec4 by bits 0x8/0x10/0x20, channels
/// C1..C5 at bits 6/9/12/17/20), PositionC1 (bit 25), and Color
/// (bit 15) last — so a subset format's offsets are the running
/// sums of the present fields' sizes. Missing kept fields read
/// as zeros downstream.
#[derive(Debug, Clone, Copy)]
struct VertexLayout {
    stride: usize,
    position: Option<usize>,
    normal: Option<usize>,
    tangent: Option<usize>,
    uv: Option<usize>,
}

fn layout_from_format(fmt: u32) -> Option<VertexLayout> {
    // Bits 0..=25 are the 26 defined WE attribute bits; anything above
    // is not a format this parser can stride. The bit assignment is
    // NOT the serialization order: bit 15 is Color and bit 16 is
    // PositionVec4 (they sit between the C3 and C4 texcoord trios in
    // bit order, shifting C4 to bits 17..19 and C5 to bits 20..22),
    // bits 23/24 are blend indices/weights, and bit 25 is PositionC1.
    const KNOWN_MASK: u32 = 0x03FF_FFFF;
    if fmt == 0 || fmt & !KNOWN_MASK != 0 {
        return None;
    }
    #[derive(Clone, Copy, PartialEq)]
    enum Field {
        Skip,
        Position,
        Normal,
        Tangent,
        Uv,
    }
    // (bit, byte size, field) in SERIALIZATION (table) order:
    // PositionVec4 second (right after Position), texcoord channels
    // in order, PositionC1 after C5, and Color LAST.
    let mut entries: Vec<(u32, usize, Field)> = vec![
        (0x1, 12, Field::Position),
        // PositionVec4 (bit 16, 16 B): second in the record. It feeds
        // the `position` slot when the plain vec3 Position is absent
        // (first Position-field entry in table order wins the slot).
        (1 << 16, 16, Field::Position),
        (0x2, 12, Field::Normal),
        (0x4, 16, Field::Tangent),
        (0x800000, 16, Field::Skip),  // blend indices (bit 23)
        (0x1000000, 16, Field::Skip), // blend weights (bit 24)
        (0x8, 8, Field::Uv),          // texcoord vec2
        (0x10, 12, Field::Uv),        // texcoord vec3
        (0x20, 16, Field::Uv),        // texcoord vec4 (uv + second set)
    ];
    // Texcoord channels C1..C5: three variant bits each (vec2/vec3/
    // vec4, 8/12/16 bytes) at bits 6..8 (C1), 9..11 (C2), 12..14 (C3),
    // 17..19 (C4) and 20..22 (C5) — bits 15/16 are Color/PositionVec4,
    // so C4/C5 do NOT continue the 3-bit stride from C1. Only channel
    // 0 feeds `uv`; the rest are skipped stride.
    for base in [0x40u32, 0x200, 0x1000, 1 << 17, 1 << 20] {
        entries.push((base, 8, Field::Skip));
        entries.push((base << 1, 12, Field::Skip));
        entries.push((base << 2, 16, Field::Skip));
    }
    // PositionC1 (bit 25, vec3-sized second position channel) after
    // C5, then Color (bit 15, vec4) LAST in the record.
    entries.push((1 << 25, 12, Field::Skip));
    entries.push((1 << 15, 16, Field::Skip));
    let mut layout = VertexLayout {
        stride: 0,
        position: None,
        normal: None,
        tangent: None,
        uv: None,
    };
    for (bit, size, field) in entries {
        if fmt & bit == 0 {
            continue;
        }
        let slot = match field {
            Field::Position => &mut layout.position,
            Field::Normal => &mut layout.normal,
            Field::Tangent => &mut layout.tangent,
            Field::Uv => &mut layout.uv,
            Field::Skip => {
                layout.stride += size;
                continue;
            }
        };
        if slot.is_none() {
            *slot = Some(layout.stride);
        }
        layout.stride += size;
    }
    (layout.stride > 0).then_some(layout)
}

/// One vertex read through a computed layout. `base` must be in
/// bounds for a full stride (callers check the block extent first);
/// absent fields are zero.
fn read_static_vertex(bytes: &[u8], base: usize, layout: &VertexLayout) -> StaticMdlVertex {
    let field3 = |at: Option<usize>| match at {
        Some(o) => [
            f32_at(bytes, base + o),
            f32_at(bytes, base + o + 4),
            f32_at(bytes, base + o + 8),
        ],
        None => [0.0; 3],
    };
    StaticMdlVertex {
        position: field3(layout.position),
        normal: field3(layout.normal),
        tangent: match layout.tangent {
            Some(o) => [
                f32_at(bytes, base + o),
                f32_at(bytes, base + o + 4),
                f32_at(bytes, base + o + 8),
                f32_at(bytes, base + o + 12),
            ],
            None => [0.0; 4],
        },
        // vec3/vec4 texcoord variants keep their first two floats.
        uv: match layout.uv {
            Some(o) => [f32_at(bytes, base + o), f32_at(bytes, base + o + 4)],
            None => [0.0; 2],
        },
    }
}

/// NUL-terminated string at `pos` plus the offset just past the NUL.
fn read_cstring(bytes: &[u8], pos: usize) -> Option<(String, usize)> {
    let rest = bytes.get(pos..)?;
    let end = rest.iter().position(|&c| c == 0)?;
    Some((
        String::from_utf8_lossy(&rest[..end]).into_owned(),
        pos + end + 1,
    ))
}

/// Axis-aligned bounds of a vertex set (the no-bbox fallback).
fn bounds_of(vertices: &[StaticMdlVertex]) -> ([f32; 3], [f32; 3]) {
    let mut lo = [f32::MAX; 3];
    let mut hi = [f32::MIN; 3];
    for v in vertices {
        for k in 0..3 {
            lo[k] = lo[k].min(v.position[k]);
            hi[k] = hi[k].max(v.position[k]);
        }
    }
    (lo, hi)
}

/// Whether a vertex block header (`format`, `byte length`) at `at` is plausible.
/// `force_u32_indices` is the skin-material flags bit0: when set, the
/// index block stores u32 indices (12 bytes per triangle) at any vertex
/// count; otherwise only meshes over 65535 vertices store u32 indices
/// and smaller ones store u16 (6 bytes per triangle).
fn plausible_vertex_header(b: &[u8], at: usize, force_u32_indices: bool) -> bool {
    let (Some(fmt), Some(len)) = (u32_at(b, at), u32_at(b, at + 4)) else {
        return false;
    };
    let Some(layout) = layout_from_format(fmt) else {
        return false;
    };
    if len == 0 || !(len as usize).is_multiple_of(layout.stride) {
        return false;
    }
    let idx_at = at + 8 + len as usize;
    let vertex_count = len as usize / layout.stride;
    let triangle_bytes = if force_u32_indices || vertex_count > 65535 {
        12
    } else {
        6
    };
    match u32_at(b, idx_at) {
        Some(ilen) => {
            ilen > 0
                && (ilen as usize).is_multiple_of(triangle_bytes)
                && idx_at + 4 + ilen as usize <= b.len()
        }
        None => false,
    }
}

/// Structured multi-submesh parse (the reader layout): header words
/// are `legacyFormat | materialsPerMesh M | meshCount`, and every
/// mesh repeats `M` material strings, its flags word, the optional
/// extra word / bounding box / per-mesh format word, then its vertex
/// and index blobs. Submeshes merge into one vertex/index list with
/// per-part index rebasing. Any structural failure (bad counts,
/// non-dividing blob lengths, out-of-range indices, truncation)
/// rejects the whole attempt so the legacy single-block fallback
/// below can still read files whose header words mean something
/// else (skin-count candidates).
fn parse_structured_static_mdl(bytes: &[u8], version_num: u32) -> IoResult<StaticMdl> {
    let legacy_format = u32_at(bytes, 9).ok_or_else(|| bad("truncated .mdl header"))?;
    let materials_per_mesh =
        u32_at(bytes, 13).ok_or_else(|| bad("truncated .mdl header"))? as usize;
    let mesh_count = u32_at(bytes, 17).ok_or_else(|| bad("truncated .mdl header"))? as usize;
    if !(1..=1024).contains(&materials_per_mesh) || !(1..=1024).contains(&mesh_count) {
        return Err(bad("implausible .mdl mesh/material counts"));
    }
    let mut pos = 21usize;
    let mut material: Option<String> = None;
    let mut vertices: Vec<StaticMdlVertex> = Vec::new();
    let mut indices: Vec<u32> = Vec::new();
    let mut boxes: Vec<Option<([f32; 3], [f32; 3])>> = Vec::new();
    for mesh_idx in 0..mesh_count {
        for mat_idx in 0..materials_per_mesh {
            let (path, next) =
                read_cstring(bytes, pos).ok_or_else(|| bad("truncated material path"))?;
            if path.is_empty() {
                return Err(bad("empty material path"));
            }
            if mesh_idx == 0 && mat_idx == 0 {
                material = Some(path);
            }
            pos = next;
        }
        let flags = u32_at(bytes, pos).ok_or_else(|| bad("truncated mesh flags"))?;
        pos += 4;
        let wide_flag = flags & 0b01 != 0;
        if flags & 0b10 != 0 {
            u32_at(bytes, pos).ok_or_else(|| bad("truncated mesh flags extra word"))?;
            pos += 4;
        }
        let bbox = if version_num >= 17 {
            if pos.checked_add(24).is_none_or(|end| end > bytes.len()) {
                return Err(bad("truncated mesh bounding box"));
            }
            let b = (
                [
                    f32_at(bytes, pos),
                    f32_at(bytes, pos + 4),
                    f32_at(bytes, pos + 8),
                ],
                [
                    f32_at(bytes, pos + 12),
                    f32_at(bytes, pos + 16),
                    f32_at(bytes, pos + 20),
                ],
            );
            pos += 24;
            Some(b)
        } else {
            None
        };
        let fmt = if version_num >= 15 {
            let f = u32_at(bytes, pos).ok_or_else(|| bad("truncated vertex format"))?;
            pos += 4;
            f
        } else {
            legacy_format
        };
        let layout = layout_from_format(fmt).ok_or_else(|| bad("unsupported vertex format"))?;
        let vlen = u32_at(bytes, pos).ok_or_else(|| bad("truncated vertex block"))? as usize;
        pos += 4;
        if vlen == 0 || vlen % layout.stride != 0 {
            return Err(bad("vertex block length is not a stride multiple"));
        }
        let vstart = pos;
        if vstart.checked_add(vlen).is_none_or(|end| end > bytes.len()) {
            return Err(bad("vertex block exceeds file"));
        }
        let vcount = vlen / layout.stride;
        let base = vertices.len();
        for i in 0..vcount {
            vertices.push(read_static_vertex(
                bytes,
                vstart + i * layout.stride,
                &layout,
            ));
        }
        pos = vstart + vlen;
        let ilen = u32_at(bytes, pos).ok_or_else(|| bad("truncated index block"))? as usize;
        pos += 4;
        // A zero width flag on a mesh too large for 16-bit indices
        // contradicts itself; the vertex count wins when the byte
        // count divides into u32 triangles.
        let wide = wide_flag || (vcount > 65535 && ilen % 12 == 0);
        let triangle_bytes = if wide { 12 } else { 6 };
        if ilen % triangle_bytes != 0 {
            return Err(bad("index block length is not a triangle multiple"));
        }
        if pos.checked_add(ilen).is_none_or(|end| end > bytes.len()) {
            return Err(bad("index block exceeds file"));
        }
        let index_bytes = &bytes[pos..pos + ilen];
        let part_indices: Vec<u32> = if wide {
            index_bytes
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect()
        } else {
            index_bytes
                .chunks_exact(2)
                .map(|c| u32::from(u16::from_le_bytes([c[0], c[1]])))
                .collect()
        };
        if part_indices.iter().any(|&i| i as usize >= vcount) {
            return Err(bad("index out of range"));
        }
        for idx in part_indices {
            let rebased = u32::try_from(base).map_err(|_| bad("vertex count overflow"))? + idx;
            indices.push(rebased);
        }
        pos += ilen;
        // MDLV0021+ per-mesh blobs: a texture-layout block (`u8 has`,
        // then a length-prefixed blob) and a bone-range blob (`u8 has`,
        // then a length-prefixed blob) — BOTH length-prefixed: the
        // first blob's word is its byte length, not a fixed header
        // word followed by a vertex-count-derived skip.
        if version_num >= 21 {
            // EOF exactly at a blob boundary means the blob is absent
            // (files may end at the index blob); a present blob must
            // still parse in full.
            if let Some(&has) = bytes.get(pos) {
                pos += 1;
                if has != 0 {
                    let len = u32_at(bytes, pos).ok_or_else(|| bad("truncated v21 blob"))? as usize;
                    pos += 4;
                    if pos.checked_add(len).is_none_or(|end| end > bytes.len()) {
                        return Err(bad("v21 blob exceeds file"));
                    }
                    pos += len;
                }
                if let Some(&has) = bytes.get(pos) {
                    pos += 1;
                    if has != 0 {
                        let len =
                            u32_at(bytes, pos).ok_or_else(|| bad("truncated v21 blob"))? as usize;
                        pos += 4;
                        if pos.checked_add(len).is_none_or(|end| end > bytes.len()) {
                            return Err(bad("v21 blob exceeds file"));
                        }
                        pos += len;
                    }
                }
            }
        }
        // MDLV0023+ clipping-mask groups after the index blob:
        // `u32 n`, then n records of `u64 id, cstr name, u32 flags,
        // u32 nA + nA*u32, u32 nB + nB*u32`.
        if version_num >= 23 && pos < bytes.len() {
            // A file that ends exactly at the index blob carries no
            // groups section at all; anything present must parse.
            let groups = u32_at(bytes, pos).ok_or_else(|| bad("truncated groups"))? as usize;
            pos += 4;
            for _ in 0..groups {
                if pos.checked_add(8).is_none_or(|end| end > bytes.len()) {
                    return Err(bad("truncated group record"));
                }
                pos += 8; // u64 id
                let (_, next) =
                    read_cstring(bytes, pos).ok_or_else(|| bad("truncated group name"))?;
                pos = next;
                // u32 flags, then two (count, count × u32) lists.
                u32_at(bytes, pos).ok_or_else(|| bad("truncated group record"))?;
                pos += 4;
                for _ in 0..2 {
                    let n =
                        u32_at(bytes, pos).ok_or_else(|| bad("truncated group record"))? as usize;
                    pos += 4;
                    let skip = n.checked_mul(4).ok_or_else(|| bad("group list overflow"))?;
                    if pos.checked_add(skip).is_none_or(|end| end > bytes.len()) {
                        return Err(bad("group list exceeds file"));
                    }
                    pos += skip;
                }
            }
        }
        boxes.push(bbox);
    }
    if vertices.is_empty() {
        return Err(bad("no vertices in .mdl"));
    }
    let (bbox_min, bbox_max) = if boxes.iter().all(|b| b.is_some()) {
        let mut lo = [f32::MAX; 3];
        let mut hi = [f32::MIN; 3];
        for b in boxes.iter().flatten() {
            for k in 0..3 {
                lo[k] = lo[k].min(b.0[k]);
                hi[k] = hi[k].max(b.1[k]);
            }
        }
        (lo, hi)
    } else {
        bounds_of(&vertices)
    };
    Ok(StaticMdl {
        version: String::from_utf8_lossy(&bytes[..8]).into_owned(),
        material: material.unwrap_or_default(),
        bbox_min,
        bbox_max,
        vertices,
        indices,
    })
}

/// Parses a static (non-skinned) 3D mesh, keeping the first of its
/// skin material paths as `material`.
pub fn parse_static_mdl(bytes: &[u8]) -> IoResult<StaticMdl> {
    if bytes.len() < 32 || !bytes.starts_with(b"MDLV") {
        return Err(bad("Invalid .mdl magic header"));
    }
    let version = String::from_utf8_lossy(&bytes[..8]).into_owned();
    if !version[4..].bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad(format!("Invalid .mdl version tag: {version}")));
    }
    // Structured multi-submesh layout first (legacy format |
    // materials-per-mesh | mesh count, per-mesh blocks); files whose
    // header words mean a skin count instead fall through to the
    // legacy single-block candidate search below.
    let version_num: u32 = version[4..].parse().unwrap_or(0);
    if let Ok(mesh) = parse_structured_static_mdl(bytes, version_num) {
        return Ok(mesh);
    }
    // Skin/material strings: the 12 header bytes after the version hold
    // the skin count in one of their words, followed by that many
    // NUL-terminated material paths (MDLV0023 models can carry several
    // skins; the scene `skin` index selects one). The parser keeps the
    // FIRST skin as `material`. The count word's exact slot among the
    // three header words is not relied on: each candidate count is
    // tried and only accepted when the strings land exactly on a
    // plausible vertex header (after the skin-material flags word and
    // its optional extra word, plus the optional 24-byte bounding
    // box), which unambiguous files satisfy
    // for exactly one count. The historical single-skin count (1) is
    // the final fallback for files whose header words carry no count.
    let name_at = 9 + 12;
    let mut count_candidates: Vec<u32> = Vec::new();
    for word_at in [9 + 4usize, 9 + 8, 9] {
        if let Some(w) = u32_at(bytes, word_at) {
            if !count_candidates.contains(&w) {
                count_candidates.push(w);
            }
        }
    }
    if !count_candidates.contains(&1) {
        count_candidates.push(1);
    }
    let mut parsed_skins: Option<(String, usize, Option<usize>, bool)> = None;
    for count in count_candidates {
        if count > 1024 {
            continue;
        }
        let mut pos = name_at;
        let mut first: Option<String> = None;
        let mut ok = true;
        for skin in 0..count {
            let Some(rel_end) = bytes
                .get(pos..)
                .and_then(|s| s.iter().position(|&c| c == 0))
            else {
                ok = false;
                break;
            };
            let end = pos + rel_end;
            if end == pos && count > 0 {
                // An empty skin string is padding, not a material path:
                // this candidate count overran the real string list.
                ok = false;
                break;
            }
            if skin == 0 {
                first = Some(String::from_utf8_lossy(&bytes[pos..end]).into_owned());
            }
            pos = end + 1;
        }
        if !ok {
            continue;
        }
        // The word at `pos` is the skin-material FLAGS word: bit0 means
        // the index block stores u32 indices, bit1 means one extra word
        // follows before the vertex header (or the 24-byte bounding
        // box). Any other bit set makes this candidate count the wrong
        // skin list, however plausible the following header looks.
        let Some(flags) = u32_at(bytes, pos) else {
            continue;
        };
        if flags & !0b11 != 0 {
            continue;
        }
        // After the flags word (plus the extra word when bit1 is set):
        // either the vertex header directly, or a 24-byte bounding box first.
        let after = pos + 4 + if flags & 0b10 != 0 { 4 } else { 0 };
        let force_u32_indices = flags & 0b01 != 0;
        if plausible_vertex_header(bytes, after, force_u32_indices) {
            parsed_skins = Some((first.unwrap_or_default(), after, None, force_u32_indices));
            break;
        }
        if plausible_vertex_header(bytes, after + 24, force_u32_indices) {
            parsed_skins = Some((
                first.unwrap_or_default(),
                after + 24,
                Some(after),
                force_u32_indices,
            ));
            break;
        }
    }
    let (material, header, bbox, force_u32_indices) = match parsed_skins {
        Some((material, header, bbox, force_u32_indices)) => {
            (material, header, bbox, force_u32_indices)
        }
        None => return Err(bad("unsupported .mdl vertex layout")),
    };
    let fmt = u32_at(bytes, header).ok_or_else(|| bad("truncated vertex format"))?;
    let layout = layout_from_format(fmt).ok_or_else(|| bad("unsupported vertex format"))?;
    let vlen = u32_at(bytes, header + 4).unwrap_or(0) as usize;
    let vstart = header + 8;
    let count = vlen / layout.stride;
    if vstart
        .checked_add(count.checked_mul(layout.stride).unwrap_or(usize::MAX))
        .is_none_or(|e| e > bytes.len())
    {
        return Err(bad("vertex block exceeds file"));
    }
    let mut vertices = Vec::with_capacity(count);
    for i in 0..count {
        vertices.push(read_static_vertex(
            bytes,
            vstart + i * layout.stride,
            &layout,
        ));
    }
    let ilen_at = vstart + vlen;
    let ilen = u32_at(bytes, ilen_at).unwrap_or(0) as usize;
    let index_bytes = ilen_at
        .checked_add(4)
        .and_then(|from| Some(from..from.checked_add(ilen)?))
        .and_then(|range| bytes.get(range))
        .ok_or_else(|| bad("index block exceeds file"))?;
    // Index width follows the flags bit0 (see `plausible_vertex_header`),
    // with the vertex-count rule as the legacy fallback: reading u32
    // indices as u16 pairs would scramble every index's halves into two
    // bogus indices.
    let indices: Vec<u32> = if force_u32_indices || count > 65535 {
        index_bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    } else {
        index_bytes
            .chunks_exact(2)
            .map(|c| u32::from(u16::from_le_bytes([c[0], c[1]])))
            .collect()
    };
    if indices.iter().any(|&i| i as usize >= count) {
        return Err(bad("index out of range"));
    }
    let (bbox_min, bbox_max) = match bbox {
        Some(b) => (
            [f32_at(bytes, b), f32_at(bytes, b + 4), f32_at(bytes, b + 8)],
            [
                f32_at(bytes, b + 12),
                f32_at(bytes, b + 16),
                f32_at(bytes, b + 20),
            ],
        ),
        None => {
            let mut lo = [f32::MAX; 3];
            let mut hi = [f32::MIN; 3];
            for v in &vertices {
                for k in 0..3 {
                    lo[k] = lo[k].min(v.position[k]);
                    hi[k] = hi[k].max(v.position[k]);
                }
            }
            (lo, hi)
        }
    };
    Ok(StaticMdl {
        version,
        material,
        bbox_min,
        bbox_max,
        vertices,
        indices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(version: &str, with_bbox: bool) -> Vec<u8> {
        let mut b = version.as_bytes().to_vec();
        b.push(0);
        for v in [15u32, 1, 1] {
            b.extend(v.to_le_bytes());
        }
        b.extend(b"materials/m.json\0");
        b.extend(0u32.to_le_bytes());
        if with_bbox {
            for v in [-1f32, -1.0, -1.0, 1.0, 1.0, 1.0] {
                b.extend(v.to_le_bytes());
            }
        }
        b.extend(0xFu32.to_le_bytes());
        b.extend((3 * 48u32).to_le_bytes());
        for i in 0..3 {
            for v in [
                i as f32, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, -1.0, 0.5, i as f32,
            ] {
                b.extend(v.to_le_bytes());
            }
        }
        b.extend(6u32.to_le_bytes());
        for i in [0u16, 1, 2] {
            b.extend(i.to_le_bytes());
        }
        b.extend([0u8; 7]);
        b
    }

    #[test]
    fn parses_with_and_without_bbox() {
        let a = parse_static_mdl(&build("MDLV0023", true)).unwrap();
        assert_eq!(a.material, "materials/m.json");
        assert_eq!(a.vertices.len(), 3);
        assert_eq!(a.indices, vec![0, 1, 2]);
        assert_eq!(a.bbox_min, [-1.0; 3]);
        assert_eq!(a.vertices[2].position, [2.0, 0.0, 0.0]);
        assert_eq!(a.vertices[1].normal, [0.0, 0.0, 1.0]);
        assert_eq!(a.vertices[1].uv, [0.5, 1.0]);
        let b = parse_static_mdl(&build("MDLV0016", false)).unwrap();
        assert_eq!(b.vertices.len(), 3);
        assert_eq!(b.bbox_max, [2.0, 0.0, 0.0]);
    }

    fn build_custom(
        words: [u32; 3],
        skins: &[&str],
        vertex_count: usize,
        indices: &[u32],
        u32_indices: bool,
    ) -> Vec<u8> {
        build_flags(words, skins, vertex_count, indices, u32_indices, 0)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_flags(
        words: [u32; 3],
        skins: &[&str],
        vertex_count: usize,
        indices: &[u32],
        u32_indices: bool,
        flags: u32,
    ) -> Vec<u8> {
        let mut b = b"MDLV0023".to_vec();
        b.push(0);
        for v in words {
            b.extend(v.to_le_bytes());
        }
        for skin in skins {
            b.extend(skin.as_bytes());
            b.push(0);
        }
        // Skin-material flags word; bit1 carries one extra word after it.
        b.extend(flags.to_le_bytes());
        if flags & 0b10 != 0 {
            b.extend(0xDEAD_BEEFu32.to_le_bytes());
        }
        for v in [-1f32, -1.0, -1.0, 1.0, 1.0, 1.0] {
            b.extend(v.to_le_bytes());
        }
        b.extend(0xFu32.to_le_bytes());
        b.extend(((vertex_count * 48) as u32).to_le_bytes());
        for _ in 0..vertex_count {
            b.extend([0u8; 48]);
        }
        if u32_indices {
            b.extend(((indices.len() * 4) as u32).to_le_bytes());
            for &i in indices {
                b.extend(i.to_le_bytes());
            }
        } else {
            b.extend(((indices.len() * 2) as u32).to_le_bytes());
            for &i in indices {
                b.extend((i as u16).to_le_bytes());
            }
        }
        b
    }

    #[test]
    fn parses_multiple_skins_keeping_the_first_material() {
        // The skin count sits in one of the three header words; the
        // strings after it are the skins, and only the first is kept.
        for words in [[15, 2, 1], [2, 1, 1], [15, 1, 2]] {
            let bytes = build_custom(
                words,
                &["materials/first.json", "materials/second.json"],
                3,
                &[0, 1, 2],
                false,
            );
            let parsed = parse_static_mdl(&bytes).unwrap();
            assert_eq!(parsed.material, "materials/first.json", "words {words:?}");
            assert_eq!(parsed.vertices.len(), 3);
            assert_eq!(parsed.indices, vec![0, 1, 2]);
        }
    }

    /// Structured-layout builder for one mesh: header words
    /// `[legacy_fmt, 1, 1]`, one material, flags 0, per-mesh format
    /// word (V>=15), then the given per-vertex float rows.
    fn build_subset(version: &str, fmt: u32, rows: &[&[f32]], indices: &[u32]) -> Vec<u8> {
        let vnum: u32 = version[4..].parse().unwrap();
        let mut b = version.as_bytes().to_vec();
        b.push(0);
        for v in [fmt, 1u32, 1] {
            b.extend(v.to_le_bytes());
        }
        b.extend(b"materials/m.json\0");
        b.extend(0u32.to_le_bytes()); // flags
        if vnum >= 15 {
            b.extend(fmt.to_le_bytes());
        }
        let stride_bytes = rows[0].len() * 4;
        b.extend(((rows.len() * stride_bytes) as u32).to_le_bytes());
        for row in rows {
            assert_eq!(row.len() * 4, stride_bytes);
            for v in *row {
                b.extend(v.to_le_bytes());
            }
        }
        b.extend(((indices.len() * 2) as u32).to_le_bytes());
        for &i in indices {
            b.extend((i as u16).to_le_bytes());
        }
        b
    }

    #[test]
    fn parses_vertex_format_bitmask_subsets() {
        // 0x9 pos+uv (20 B): no normal/tangent in file -> zeros.
        let bytes = build_subset(
            "MDLV0013",
            0x9,
            &[&[1.0, 2.0, 3.0, 0.25, 0.75], &[4.0, 5.0, 6.0, 1.0, 0.0]],
            &[0, 1, 0],
        );
        let m = parse_static_mdl(&bytes).unwrap();
        assert_eq!(m.vertices.len(), 2);
        assert_eq!(m.vertices[0].position, [1.0, 2.0, 3.0]);
        assert_eq!(m.vertices[0].uv, [0.25, 0.75]);
        assert_eq!(m.vertices[0].normal, [0.0; 3]);
        assert_eq!(m.vertices[0].tangent, [0.0; 4]);
        assert_eq!(m.indices, vec![0, 1, 0]);

        // 0xB pos+normal+uv (32 B).
        let bytes = build_subset(
            "MDLV0016",
            0xB,
            &[&[1.0, 2.0, 3.0, 0.0, 1.0, 0.0, 0.5, 0.5]],
            &[0, 0, 0],
        );
        let m = parse_static_mdl(&bytes).unwrap();
        assert_eq!(m.vertices[0].normal, [0.0, 1.0, 0.0]);
        assert_eq!(m.vertices[0].uv, [0.5, 0.5]);
        assert_eq!(m.vertices[0].tangent, [0.0; 4]);

        // 0x27 pos+normal+tangent+uvVec4 (56 B): uv is the vec4's
        // first two floats at offset 40, the second set is skipped.
        let bytes = build_subset(
            "MDLV0016",
            0x27,
            &[&[
                1.0, 2.0, 3.0, // pos
                0.0, 1.0, 0.0, // normal
                1.0, 0.0, 0.0, 1.0, // tangent
                0.1, 0.2, 0.3, 0.4, // uv vec4
            ]],
            &[0, 0, 0],
        );
        let m = parse_static_mdl(&bytes).unwrap();
        assert_eq!(m.vertices[0].tangent, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(m.vertices[0].uv, [0.1, 0.2]);

        // 0x3 pos+normal only (24 B): uv absent -> zeros.
        let bytes = build_subset(
            "MDLV0016",
            0x3,
            &[&[1.0, 2.0, 3.0, 0.0, 0.0, 1.0]],
            &[0, 0, 0],
        );
        let m = parse_static_mdl(&bytes).unwrap();
        assert_eq!(m.vertices[0].normal, [0.0, 0.0, 1.0]);
        assert_eq!(m.vertices[0].uv, [0.0; 2]);

        // PositionVec4 is bit 16 (16 B) and SECOND in the record:
        // with no plain Position, the vec4's first three floats feed
        // `position` and the normal starts right after it at byte 16.
        let bytes = build_subset(
            "MDLV0016",
            (1 << 16) | 0x2 | 0x4 | 0x8,
            &[&[
                1.0, 2.0, 3.0, 9.0, // positionVec4 (w skipped downstream)
                0.0, 1.0, 0.0, // normal @16
                1.0, 0.0, 0.0, 1.0, // tangent @28
                0.25, 0.75, // uv @44
            ]],
            &[0, 0, 0],
        );
        let m = parse_static_mdl(&bytes).unwrap();
        assert_eq!(m.vertices[0].position, [1.0, 2.0, 3.0]);
        assert_eq!(m.vertices[0].normal, [0.0, 1.0, 0.0]);
        assert_eq!(m.vertices[0].tangent, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(m.vertices[0].uv, [0.25, 0.75]);

        // Color is bit 15 (16 B) and LAST: the full 0xF record plus a
        // trailing color quad leaves every kept offset unchanged.
        let bytes = build_subset(
            "MDLV0016",
            0xF | (1 << 15),
            &[&[
                1.0, 2.0, 3.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.5, 0.5, // 48 B record
                1.0, 0.0, 0.0, 1.0, // color @48 (skipped)
            ]],
            &[0, 0, 0],
        );
        let m = parse_static_mdl(&bytes).unwrap();
        assert_eq!(m.vertices[0].position, [1.0, 2.0, 3.0]);
        assert_eq!(m.vertices[0].uv, [0.5, 0.5]);

        // C4 is bits 17..19 and C5 bits 20..22 (not 15..20): a C4 vec4
        // (bit 19) and a C5 vec2 (bit 20) after the uv channel are
        // skipped stride, and PositionC1 (bit 25, 12 B) sits after C5
        // and before the trailing Color.
        let bytes = build_subset(
            "MDLV0023",
            0xF | (1 << 19) | (1 << 20) | (1 << 25) | (1 << 15),
            &[&[
                1.0, 2.0, 3.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.5, 0.5, // base 48 B
                7.0, 8.0, 9.0, 10.0, // C4 vec4
                11.0, 12.0, // C5 vec2
                13.0, 14.0, 15.0, // PositionC1
                1.0, 1.0, 1.0, 1.0, // Color last
            ]],
            &[0, 0, 0],
        );
        let m = parse_static_mdl(&bytes).unwrap();
        assert_eq!(m.vertices[0].position, [1.0, 2.0, 3.0]);
        assert_eq!(m.vertices[0].uv, [0.5, 0.5]);

        // A format above bit 24 alone (PositionC1 only, bit 25) is a
        // defined subset, not an unsupported format.
        let bytes = build_subset("MDLV0023", 1 << 25, &[&[7.0, 8.0, 9.0]], &[0, 0, 0]);
        let m = parse_static_mdl(&bytes).unwrap();
        assert_eq!(m.vertices[0].position, [0.0; 3]);
    }

    #[test]
    fn v21_first_blob_is_length_prefixed() {
        // MDLV0021 structured mesh whose first trailing blob carries a
        // 4-byte payload (NOT 12 bytes per vertex): the second blob
        // and the following mesh must still line up. The old
        // fixed-skip read consumed 12*vcount bytes for blob one and
        // desynchronised the walk.
        let mut b = b"MDLV0021".to_vec();
        b.push(0);
        for v in [15u32, 1, 2] {
            b.extend(v.to_le_bytes());
        }
        // Mesh 1: material, flags, bbox (V>=17), format, one vertex.
        b.extend(b"materials/a.json\0");
        b.extend(0u32.to_le_bytes());
        for v in [-1.0f32, -1.0, -1.0, 1.0, 1.0, 1.0] {
            b.extend(v.to_le_bytes());
        }
        b.extend(15u32.to_le_bytes());
        b.extend(48u32.to_le_bytes());
        let row = [
            1.0f32, 2.0, 3.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.5, 0.5,
        ];
        for v in row {
            b.extend(v.to_le_bytes());
        }
        b.extend(6u32.to_le_bytes());
        for i in [0u16, 0, 0] {
            b.extend(i.to_le_bytes());
        }
        // Blob 1: has=1, length=4, 4 payload bytes. Blob 2: has=0.
        b.push(1);
        b.extend(4u32.to_le_bytes());
        b.extend_from_slice(&[0xAA; 4]);
        b.push(0);
        // Mesh 2 (same shape): proves the walk stayed synchronised.
        b.extend(b"materials/b.json\0");
        b.extend(0u32.to_le_bytes());
        for v in [-2.0f32, -2.0, -2.0, 2.0, 2.0, 2.0] {
            b.extend(v.to_le_bytes());
        }
        b.extend(15u32.to_le_bytes());
        b.extend(48u32.to_le_bytes());
        for v in row {
            b.extend(v.to_le_bytes());
        }
        b.extend(6u32.to_le_bytes());
        for i in [0u16, 0, 0] {
            b.extend(i.to_le_bytes());
        }
        b.push(0);
        b.push(0);
        let m = parse_static_mdl(&b).unwrap();
        assert_eq!(m.vertices.len(), 2);
        assert_eq!(m.vertices[0].position, [1.0, 2.0, 3.0]);
        assert_eq!(m.vertices[1].position, [1.0, 2.0, 3.0]);
        assert_eq!(m.bbox_min, [-2.0; 3]);
    }

    #[test]
    fn parses_multiple_submeshes_merged_with_rebased_indices() {
        // MDLV0016, legacy=15, M=1, meshCount=2: each mesh repeats
        // its material string, flags and format word. Indices of
        // part 2 rebase by part 1's vertex count in the merge.
        let mut b = b"MDLV0016".to_vec();
        b.push(0);
        for v in [15u32, 1, 2] {
            b.extend(v.to_le_bytes());
        }
        let part = |b: &mut Vec<u8>, mat: &str, rows: &[&[f32]], idx: &[u16]| {
            b.extend(mat.as_bytes());
            b.push(0);
            b.extend(0u32.to_le_bytes()); // flags
            b.extend(15u32.to_le_bytes()); // format
            b.extend(((rows.len() * 48) as u32).to_le_bytes());
            for row in rows {
                for v in *row {
                    b.extend(v.to_le_bytes());
                }
            }
            b.extend(((idx.len() * 2) as u32).to_le_bytes());
            for &i in idx {
                b.extend(i.to_le_bytes());
            }
        };
        let row = |x: f32| [x, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.5, 0.5];
        let r0 = row(0.0);
        let r1 = row(1.0);
        let r2 = row(2.0);
        let r3 = row(10.0);
        let r4 = row(20.0);
        part(&mut b, "materials/a.json", &[&r0, &r1, &r2], &[0, 1, 2]);
        part(&mut b, "materials/b.json", &[&r3, &r4], &[1, 0, 1]);
        let m = parse_static_mdl(&b).unwrap();
        assert_eq!(m.material, "materials/a.json");
        assert_eq!(m.vertices.len(), 5);
        assert_eq!(m.vertices[3].position, [10.0, 0.0, 0.0]);
        assert_eq!(m.indices, vec![0, 1, 2, 4, 3, 4]);
        // No in-file bbox (V16): computed union over both parts.
        assert_eq!(m.bbox_min, [0.0, 0.0, 0.0]);
        assert_eq!(m.bbox_max, [20.0, 0.0, 0.0]);
    }

    #[test]
    fn parses_u32_indices_over_65535_vertices() {
        // Over 65535 vertices the index block stores u32 indices, not
        // u16 pairs (which would scramble each index's halves).
        let bytes = build_custom(
            [15, 1, 1],
            &["materials/m.json"],
            65_537,
            &[0, 65_536, 1],
            true,
        );
        let parsed = parse_static_mdl(&bytes).unwrap();
        assert_eq!(parsed.vertices.len(), 65_537);
        assert_eq!(parsed.indices, vec![0, 65_536, 1]);
    }

    #[test]
    fn parses_skin_material_flags_bit0_u32_and_bit1_extra_word() {
        // Bit0 alone: a SMALL mesh storing u32 indices (the vertex-count
        // rule alone would read them as u16 pairs).
        let bytes = build_flags([15, 1, 1], &["materials/m.json"], 3, &[0, 2, 1], true, 0b01);
        let parsed = parse_static_mdl(&bytes).unwrap();
        assert_eq!(parsed.indices, vec![0, 2, 1], "flags bit0");
        // Bit1 alone: one extra word follows the flags, indices stay u16.
        let bytes = build_flags(
            [15, 1, 1],
            &["materials/m.json"],
            3,
            &[0, 1, 2],
            false,
            0b10,
        );
        let parsed = parse_static_mdl(&bytes).unwrap();
        assert_eq!(parsed.indices, vec![0, 1, 2], "flags bit1 extra word");
        assert_eq!(parsed.bbox_min, [-1.0; 3], "flags bit1 bbox after extra");
        // Both bits: extra word skipped, u32 indices read.
        let bytes = build_flags([15, 1, 1], &["materials/m.json"], 3, &[2, 1, 0], true, 0b11);
        let parsed = parse_static_mdl(&bytes).unwrap();
        assert_eq!(parsed.indices, vec![2, 1, 0], "flags bits 0+1");
        // Bit2 (0x4, SKINNING_ALPHA in the reader's flags word) has no
        // inline payload in this layout: the structured parse accepts
        // it and reads the block normally. (The legacy skin-count
        // candidate search still rejects unknown flag bits when it is
        // the path that lands.)
        let bytes = build_flags(
            [15, 1, 1],
            &["materials/m.json"],
            3,
            &[0, 1, 2],
            false,
            0b100,
        );
        let parsed = parse_static_mdl(&bytes).unwrap();
        assert_eq!(parsed.indices, vec![0, 1, 2], "flags bit2 no payload");
    }

    #[test]
    fn rejects_garbage_and_bad_indices() {
        assert!(parse_static_mdl(b"nope").is_err());
        let mut b = build("MDLV0023", true);
        let n = b.len();
        b[n - 7 - 6] = 9; // index 9 >= 3 vertices
        assert!(parse_static_mdl(&b).is_err());
    }

    #[test]
    fn hostile_lengths_are_errors_not_panics() {
        let good = build("MDLV0023", true);
        // Index block length claims more bytes than the file holds.
        let ilen_at = good.len() - 7 - 6 - 4;
        let mut b = good.clone();
        b[ilen_at..ilen_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_static_mdl(&b).is_err());
        // Every truncation either parses or errors; none may panic.
        for n in 0..good.len() {
            let _ = parse_static_mdl(&good[..n]);
        }
    }
}
