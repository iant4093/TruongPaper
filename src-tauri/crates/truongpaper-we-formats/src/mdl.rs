//! `.mdl` puppet mesh parser (`MDLV0005`/`MDLV0013`/`MDLV0021`/`MDLV0023`, `MDLS`, `MDLA`).
//!
//! Layout verified against `linux-wallpaperengine` (`CImage::loadPuppetMesh`); see spec section 3.2.

use bytemuck::{Pod, Zeroable};
use std::io::{Error, ErrorKind, Result as IoResult};

/// Bytes per vertex in padded or extended mesh records.
pub const MDL_VERTEX_STRIDE: usize = 80;
const STANDARD_VERTEX_STRIDE: usize = 52;
const STANDARD_MESH_MARKER: usize = 0x01800009;
const EXTENDED_MESH_MARKER: usize = 0x0180000f;
/// Newer `MDLV0023` records (marker `0x0181000e`) carry one more word before the bone indices.
const WIDE_MESH_MARKER: usize = 0x0181000e;
const WIDE_VERTEX_STRIDE: usize = 84;
/// Unskinned puppet meshes (marker `0x00000009`, no `MDLS`/`MDLA`): 20-byte records of
/// position (`f32 x3`) and uv (`f32 x2`).
const FLAT_MESH_MARKER: usize = 0x9;
const FLAT_VERTEX_STRIDE: usize = 20;
/// The other unskinned puppet layout: 48-byte records of position,
/// normal, tangent and uv (uv at byte 40), with no bone data. It has
/// no marker of its own (the extended-mesh tag word also precedes
/// skinned 80-byte records), so the layout pass below tries it as a
/// fallback stride whose block must still validate structurally.
const FLAT48_VERTEX_STRIDE: usize = 48;
/// Bytes per triangle in a u16 index block (`3 * u16`); meshes with
/// over 65535 vertices store u32 indices instead (12 bytes/triangle).
pub const MDL_TRIANGLE_BYTES: usize = 6;

/// Parsed vertex (CPU/GPU side). Note `size_of::<MdlPuppetVertex>()` is 52, not the 80-byte
/// on-disk [`MDL_VERTEX_STRIDE`]; the 28 padding bytes in the file are dropped.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Pod, Zeroable)]
pub struct MdlPuppetVertex {
    pub position: [f32; 3],
    pub blend_indices: [u32; 4],
    pub blend_weights: [f32; 4],
    pub uv: [f32; 2],
}

/// A tagged trailing section (`MDLS` skeleton or `MDLA` animation) located in the file.
/// `offset` is the absolute byte offset of the 4-byte tag; `version` is e.g. `"MDLS0003"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdlSection {
    pub tag: String,
    pub version: String,
    pub offset: usize,
}

#[derive(Debug, Clone)]
pub struct ParsedMdlMesh {
    /// e.g. `"MDLV0023"`.
    pub version: String,
    pub vertices: Vec<MdlPuppetVertex>,
    /// Triangle indices widened to `u32` (meshes over 65535 vertices
    /// store u32 indices on disk; smaller ones store u16, widened here
    /// so callers never re-derive the on-disk width).
    pub indices: Vec<u32>,
    /// Newer mesh records insert seven words before the bone indices.
    pub extended_layout: bool,
    /// `MDLS` / `MDLA` sections found after the mesh block, in file order.
    pub sections: Vec<MdlSection>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum VertexLayout {
    Padded,
    Standard,
    Extended,
    /// 84-byte records: position, eight words of normal/tangent data, bones, weights, uv.
    Wide,
    /// 20-byte records: position and uv only, no bone data (bound to bone 0, weight 1).
    Flat,
    /// 48-byte unskinned records: position, normal, tangent, uv@40, no
    /// bone data (bound to bone 0, weight 1, like `Flat`).
    Flat48,
}

impl VertexLayout {
    fn stride(self) -> usize {
        match self {
            Self::Standard => STANDARD_VERTEX_STRIDE,
            Self::Padded | Self::Extended => MDL_VERTEX_STRIDE,
            Self::Wide => WIDE_VERTEX_STRIDE,
            Self::Flat => FLAT_VERTEX_STRIDE,
            Self::Flat48 => FLAT48_VERTEX_STRIDE,
        }
    }

    fn bone_offset(self) -> usize {
        match self {
            Self::Extended => 40,
            Self::Wide => 44,
            Self::Standard | Self::Padded | Self::Flat | Self::Flat48 => 12,
        }
    }
}

impl ParsedMdlMesh {
    pub fn section(&self, tag: &str) -> Option<&MdlSection> {
        self.sections.iter().find(|s| s.tag == tag)
    }
}

fn read_u32(bytes: &[u8], at: usize) -> Option<usize> {
    let b = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
}

fn read_f32(b: &[u8], at: usize) -> f32 {
    f32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn read_u32_raw(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn find_tag(bytes: &[u8], tag: &[u8; 4], from: usize) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(4)
        .position(|w| w == tag)
        .map(|p| p + from)
}

/// Whether a structured section header sits at `pos`: the tag, exactly
/// four version digits, a NUL terminator (the version is a C string,
/// `MDLS0003\0`), and room for the fixed fields that follow it (8 bytes:
/// `MDLS` u32 size + u16 bone count + u16 unknown; `MDLA` u32 size +
/// u32 animation count). Bare tag byte sequences inside material names
/// or vertex data do not qualify.
fn section_header_at(bytes: &[u8], pos: usize, tag: &[u8; 4]) -> bool {
    let Some(rest) = bytes.get(pos..) else {
        return false;
    };
    rest.len() >= 4 + 4 + 1 + 8
        && &rest[..4] == tag
        && rest[4..8].iter().all(u8::is_ascii_digit)
        && rest[8] == 0
}

/// Whether a structured `MDLS` skeleton header sits at `pos` (see
/// [`section_header_at`]).
fn mdls_header_at(bytes: &[u8], pos: usize) -> bool {
    section_header_at(bytes, pos, b"MDLS")
}

/// Structured-`MDLS` candidate positions at or after `from`, ascending,
/// STOPPING as soon as `limit` candidates are collected: the caller only
/// ever tries the first few (see `MAX_MDLS_ATTEMPTS`), and a file stuffed
/// with structured lookalikes must not force a full-scan Vec proportional
/// to its size before the cap applies.
fn mdls_candidates(bytes: &[u8], from: usize, limit: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut search_from = from;
    while out.len() < limit {
        let Some(pos) = find_tag(bytes, b"MDLS", search_from) else {
            break;
        };
        if mdls_header_at(bytes, pos) {
            out.push(pos);
        }
        search_from = pos + 4;
    }
    out
}

/// First structured section tag (`MDLS`/`MDLA` followed by four ASCII
/// digits, a NUL, and room for the fixed trailing fields — see
/// [`section_header_at`], e.g. `MDLS0003\0` + 8 bytes) at or after
/// `from`, as `(offset, version)`. Candidates failing the structure
/// check are skipped and the search retries at later positions, so a
/// digit-tagged lookalike inside following data cannot shadow the real
/// section. Byte matching only — no allocation while scanning.
fn find_section_tag(bytes: &[u8], tag: &[u8; 4], from: usize) -> Option<(usize, [u8; 8])> {
    let mut search_from = from;
    while let Some(pos) = find_tag(bytes, tag, search_from) {
        if section_header_at(bytes, pos, tag) {
            let mut version = [0u8; 8];
            version.copy_from_slice(&bytes[pos..pos + 8]);
            return Some((pos, version));
        }
        search_from = pos + 4;
    }
    None
}

/// Locates the trailing sections downstream actually reads: the FIRST
/// `MDLS` skeleton and the first `MDLA` FOLLOWING it (the animation parse
/// requires `offset > mdls.offset`). Both are found by streaming tag
/// searches and the scan STOPS at the second hit — a file repeating
/// `MDLS0003`/`MDLA0004` patterns for megabytes must not collect millions
/// of sections (two `String` allocations per match) that no caller reads
/// past the first of each kind. Strings are built only for the (at most
/// two) returned sections.
fn find_sections(bytes: &[u8], from: usize) -> Vec<MdlSection> {
    let mut out = Vec::new();
    let Some((mdls_offset, mdls_version)) = find_section_tag(bytes, b"MDLS", from) else {
        return out;
    };
    out.push(MdlSection {
        tag: "MDLS".to_string(),
        version: String::from_utf8_lossy(&mdls_version).into_owned(),
        offset: mdls_offset,
    });
    if let Some((mdla_offset, mdla_version)) = find_section_tag(bytes, b"MDLA", mdls_offset + 8) {
        out.push(MdlSection {
            tag: "MDLA".to_string(),
            version: String::from_utf8_lossy(&mdla_version).into_owned(),
            offset: mdla_offset,
        });
    }
    out
}

/// Parses the puppet mesh. `layer_size` is the layer's `[size_x, size_y]`; vertices are transformed
/// to layer space: `pos = (size_x/2 + x, size_y/2 - y, z)`.
pub fn parse_mdl(bytes: &[u8], layer_size: [f32; 2]) -> IoResult<ParsedMdlMesh> {
    if bytes.len() < 24 || !bytes.starts_with(b"MDLV") {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "Invalid .mdl magic header",
        ));
    }
    let version = String::from_utf8_lossy(&bytes[..8]).into_owned();
    if !version[4..].bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("Invalid .mdl version tag: {version}"),
        ));
    }

    /// See `index_budget` below.
    const MAX_INDEX_CHECKS: usize = 16 * 1024 * 1024;

    // The mesh block ends where the "MDLS" skeleton section begins (if
    // any). Bare `MDLS` bytes inside material/vertex data must not
    // truncate the mesh block: candidate ends are the positions of
    // STRUCTURED MDLS headers (see `mdls_header_at`), tried in order,
    // with the full length as the final candidate (unskinned meshes
    // have no MDLS at all). A candidate that is too early (a false
    // header inside the mesh data before the index block ends) simply
    // fails its attempt and the search continues with the next
    // candidate. Attempts are capped so a file stuffed with structured
    // lookalikes cannot force a rescan per candidate; the shared index
    // budget below bounds the total index work across all attempts.
    const MAX_MDLS_ATTEMPTS: usize = 7;
    // Lazy: collection stops at the attempt cap (the full-length fallback
    // limit is appended below), never scanning the whole file into a Vec.
    let mut scan_limits: Vec<usize> = mdls_candidates(bytes, 9, MAX_MDLS_ATTEMPTS);
    scan_limits.push(bytes.len());
    // Indices checked across every candidate offset. Real files match on the first candidate;
    // a crafted file could make each offset check a long index run (quadratic: minutes for a
    // few MB on the render thread).
    let index_budget = std::cell::Cell::new(MAX_INDEX_CHECKS);
    // Memoized per-(offset, layout) verdicts across every limit/layout
    // pass: index validity is limit-independent (once the block fits
    // the limit), so a crafted file with MDLS headers near EOF cannot
    // force the same long index runs to be rechecked up to 8 limits ×
    // 5 passes. Limit-INDEPENDENT structural failures (unreadable or
    // non-multiple vertex/index byte counts) are memoized too: every
    // repeat pass previously re-examined each such offset and charged
    // the global scan budget for it, so a file of lookalike offsets
    // could exhaust the budget before the search reached the real
    // block. The one limit-DEPENDENT failure (the index block runs
    // past the current scan limit) is deliberately NOT memoized — a
    // later, larger limit may fit it.
    let block_cache: std::cell::RefCell<std::collections::HashMap<(usize, VertexLayout), bool>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    // Bound the memo: a crafted ~20 MB file can otherwise mint ~10M
    // distinct (offset, layout) keys. Past the cap, stop inserting —
    // the cache is only an optimization; verdicts are still computed
    // (under the budgets) on a miss.
    const MAX_BLOCK_CACHE_ENTRIES: usize = 1 << 16;
    let remember = |key: (usize, VertexLayout), valid: bool| {
        let mut cache = block_cache.borrow_mut();
        if cache.len() < MAX_BLOCK_CACHE_ENTRIES {
            cache.insert(key, valid);
        }
    };
    let find_block = |offset: usize, layout: VertexLayout, limit: usize| {
        let key = (offset, layout);
        let v_start = offset + 8;
        let Some(v_bytes) = read_u32(bytes, offset + 4) else {
            remember(key, false);
            return None;
        };
        if v_bytes == 0 || v_bytes % layout.stride() != 0 {
            remember(key, false);
            return None;
        }
        let Some(i_start) = v_start.checked_add(v_bytes).and_then(|p| p.checked_add(4)) else {
            remember(key, false);
            return None;
        };
        let Some(i_bytes) = read_u32(bytes, i_start - 4) else {
            remember(key, false);
            return None;
        };
        // Index width follows the vertex count (mirrors the static
        // parser): over 65535 vertices the block stores u32 indices
        // (12 B/triangle), smaller ones u16 (6 B/triangle) — reading
        // u32 indices as u16 pairs would scramble every index.
        let vertex_count = v_bytes / layout.stride();
        let index_width = if vertex_count > 65535 { 4 } else { 2 };
        let triangle_bytes = 3 * index_width;
        if i_bytes == 0 || i_bytes % triangle_bytes != 0 {
            remember(key, false);
            return None;
        }
        // Limit-dependent: not memoized (see the cache note above).
        if i_start.checked_add(i_bytes).is_none_or(|end| end > limit) {
            return None;
        }
        if let Some(valid) = block_cache.borrow().get(&key).copied() {
            return valid.then_some((v_start, v_bytes, i_bytes, layout));
        }
        // Charged only for the indices actually checked (the scan stops at the first bad one).
        let mut checked = 0usize;
        let mut valid = true;
        let mut budget_exhausted = false;
        for chunk in bytes[i_start..i_start + i_bytes].chunks(index_width) {
            let idx = if index_width == 4 {
                u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as usize
            } else {
                usize::from(u16::from_le_bytes([chunk[0], chunk[1]]))
            };
            if checked == index_budget.get() {
                index_budget.set(0);
                budget_exhausted = true;
                break;
            }
            checked += 1;
            if idx >= vertex_count {
                valid = false;
                break;
            }
        }
        if !budget_exhausted {
            index_budget.set(index_budget.get() - checked);
        }
        if budget_exhausted {
            return None;
        }
        remember(key, valid);
        if !valid {
            return None;
        }
        Some((v_start, v_bytes, i_bytes, layout))
    };
    // Global scan budget across every limit/layout pass (cache-miss
    // offset examinations; memo hits and pass-0 marker misses are free
    // — see the scan loop): a crafted file cannot multiply the charged
    // scan work by the attempt/pass count. The cap scales
    // with the input (a legitimate walk scans each offset at most once
    // per pass before memoization short-circuits the repeats).
    let scan_budget = std::cell::Cell::new(bytes.len().saturating_mul(4).saturating_add(1 << 20));
    let mut found_block = None;
    'outer: for &limit in &scan_limits {
        let offsets = 9..limit.saturating_sub(16);
        for pass in 0..5 {
            if scan_budget.get() == 0 {
                break 'outer;
            }
            found_block = offsets.clone().find_map(|offset| {
                let layout = match pass {
                    0 => match read_u32(bytes, offset)? {
                        STANDARD_MESH_MARKER => VertexLayout::Standard,
                        EXTENDED_MESH_MARKER => VertexLayout::Extended,
                        WIDE_MESH_MARKER => VertexLayout::Wide,
                        FLAT_MESH_MARKER => VertexLayout::Flat,
                        _ => return None,
                    },
                    1 => VertexLayout::Padded,
                    // 48-byte unskinned records (uv@40, no bones): the
                    // upstream layout order tries this right after the
                    // 80-byte skinned stride (legacy 52-byte skinned
                    // meshes can also divide by 48, hence Standard is
                    // not demoted below it for MDLV0013-0016 — those
                    // files carry the standard marker pass 0 handles).
                    2 => VertexLayout::Flat48,
                    3 => VertexLayout::Standard,
                    _ => VertexLayout::Wide,
                };
                // Memo first, budget second: an offset whose index verdict
                // is already memoized (repeat limit/layout passes over the
                // same lookalikes) is a cache hit and must be FREE — the
                // old charge-before-lookup let repeat passes over
                // lookalike offsets exhaust the global scan budget before
                // the search ever reached later offsets. Only a cache
                // miss (a fresh examination, marker-word read included)
                // charges the budget.
                let cache_hit = block_cache.borrow().contains_key(&(offset, layout));
                if !cache_hit {
                    if scan_budget.get() == 0 {
                        return None;
                    }
                    scan_budget.set(scan_budget.get() - 1);
                }
                find_block(offset, layout, limit)
            });
            if found_block.is_some() {
                break 'outer;
            }
        }
    }

    let (v_start, v_bytes, i_bytes, layout) = found_block.ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidData,
            "Could not locate a valid puppet mesh block in .mdl",
        )
    })?;

    let stride = layout.stride();
    let v_count = v_bytes / stride;
    let bones = layout.bone_offset();
    let mut vertices = Vec::with_capacity(v_count);
    let half_w = layer_size[0] * 0.5;
    let half_h = layer_size[1] * 0.5;

    for i in 0..v_count {
        let start = v_start + i * stride;
        let b = &bytes[start..start + stride];
        let x = read_f32(b, 0);
        let y = read_f32(b, 4);
        let z = read_f32(b, 8);
        let uv = [read_f32(b, stride - 8), read_f32(b, stride - 4)];
        if matches!(layout, VertexLayout::Flat | VertexLayout::Flat48) {
            vertices.push(MdlPuppetVertex {
                position: [half_w + x, half_h - y, z],
                blend_indices: [0; 4],
                blend_weights: [1.0, 0.0, 0.0, 0.0],
                uv,
            });
            continue;
        }
        vertices.push(MdlPuppetVertex {
            position: [half_w + x, half_h - y, z],
            blend_indices: [
                read_u32_raw(b, bones),
                read_u32_raw(b, bones + 4),
                read_u32_raw(b, bones + 8),
                read_u32_raw(b, bones + 12),
            ],
            blend_weights: [
                read_f32(b, bones + 16),
                read_f32(b, bones + 20),
                read_f32(b, bones + 24),
                read_f32(b, bones + 28),
            ],
            uv,
        });
    }

    let i_start = v_start + v_bytes + 4;
    // Widened to Vec<u32> internally: u32 indices (over 65535
    // vertices) read directly, u16 indices widened — mirrors the
    // width detection in `find_block` above.
    let indices: Vec<u32> = if v_count > 65535 {
        bytes[i_start..i_start + i_bytes]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect()
    } else {
        bytes[i_start..i_start + i_bytes]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u32::from(u16::from_le_bytes(*c)))
            .collect()
    };

    let sections = find_sections(bytes, i_start + i_bytes);

    Ok(ParsedMdlMesh {
        version,
        vertices,
        indices,
        extended_layout: matches!(layout, VertexLayout::Extended | VertexLayout::Wide),
        sections,
    })
}

#[cfg(test)]
mod scan_budget_tests {
    #[test]
    fn crafted_mesh_scan_stays_fast() {
        // Repeating "00 00 0F 00" with one invalid index far in: every offset looks like a block
        // whose index run is checked almost to the end (quadratic without the budget).
        let mut bytes = b"MDLV0023".to_vec();
        bytes.resize(16, 0);
        while bytes.len() < 2_800_000 {
            bytes.extend_from_slice(&[0, 0, 0x0F, 0]);
        }
        bytes[1_966_092..1_966_096].copy_from_slice(&[0xFF; 4]);
        let started = std::time::Instant::now();
        assert!(super::parse_mdl(&bytes, [1.0, 1.0]).is_err());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f32le(v: f32) -> [u8; 4] {
        v.to_le_bytes()
    }

    /// One 80-byte vertex.
    fn vertex(pos: [f32; 3], idx: [u32; 4], w: [f32; 4], uv: [f32; 2]) -> Vec<u8> {
        let mut b = Vec::new();
        for p in pos {
            b.extend(f32le(p));
        }
        for i in idx {
            b.extend(i.to_le_bytes());
        }
        for x in w {
            b.extend(f32le(x));
        }
        b.extend([0u8; 28]); // bytes 44..72
        for t in uv {
            b.extend(f32le(t));
        }
        assert_eq!(b.len(), MDL_VERTEX_STRIDE);
        b
    }

    fn build_mdl(magic: &str, with_sections: bool) -> Vec<u8> {
        let mut b = magic.as_bytes().to_vec();
        b.push(0); // 9-byte magic
        b.extend([0u8; 3]); // pad so the block header lands at a non-trivial offset
                            // header_offset = 12: [u32 unk][u32 vertex_bytes][vertices][u32 index_bytes][indices]
        b.extend(1u32.to_le_bytes());
        b.extend((2 * 80u32).to_le_bytes());
        b.extend(vertex(
            [10.0, 4.0, 1.0],
            [1, 2, 3, 4],
            [0.5, 0.5, 0.0, 0.0],
            [0.25, 0.75],
        ));
        b.extend(vertex(
            [-10.0, -4.0, 2.0],
            [0, 0, 0, 0],
            [1.0, 0.0, 0.0, 0.0],
            [1.0, 0.0],
        ));
        b.extend(6u32.to_le_bytes());
        for i in [0u16, 1, 0] {
            b.extend(i.to_le_bytes());
        }
        if with_sections {
            b.extend(b"MDLS0003\0");
            b.extend([0u8; 16]);
            b.extend(b"MDLA0004\0");
            b.extend([0u8; 8]);
        }
        b
    }

    #[test]
    fn vertex_stride_is_80_bytes_on_disk() {
        assert_eq!(MDL_VERTEX_STRIDE, 80);
        // Fields: 12 + 16 + 16 + 8 = 52 bytes parsed; the 28 padding bytes are skipped.
        assert_eq!(std::mem::size_of::<MdlPuppetVertex>(), 52);
        assert_eq!(
            MDL_VERTEX_STRIDE - std::mem::size_of::<MdlPuppetVertex>(),
            28
        );
    }

    #[test]
    fn parses_mesh_block_and_applies_layer_transform() {
        for magic in ["MDLV0005", "MDLV0013", "MDLV0021", "MDLV0023"] {
            let mdl = parse_mdl(&build_mdl(magic, false), [200.0, 100.0]).unwrap();
            assert_eq!(mdl.version, magic);
            assert_eq!(mdl.vertices.len(), 2);
            assert_eq!(mdl.indices, vec![0, 1, 0]);
            // (size_x/2 + x, size_y/2 - y, z)
            assert_eq!(mdl.vertices[0].position, [110.0, 46.0, 1.0]);
            assert_eq!(mdl.vertices[1].position, [90.0, 54.0, 2.0]);
            assert_eq!(mdl.vertices[0].blend_indices, [1, 2, 3, 4]);
            assert_eq!(mdl.vertices[0].blend_weights, [0.5, 0.5, 0.0, 0.0]);
            assert_eq!(mdl.vertices[0].uv, [0.25, 0.75]);
            assert!(mdl.sections.is_empty());
        }
    }

    #[test]
    fn parses_wide_84_byte_records() {
        let mut b = b"MDLV0023\0".to_vec();
        b.extend(WIDE_MESH_MARKER.to_le_bytes()[..4].iter());
        b.extend([1u8, 0, 0, 0, 1, 0, 0, 0]);
        b.extend(b"materials/x.json\0");
        b.extend(WIDE_MESH_MARKER.to_le_bytes()[..4].iter());
        b.extend((2 * 84u32).to_le_bytes());
        for (pos, idx, w, uv) in [
            (
                [10.0f32, 4.0, 0.0],
                [3u32, 0, 0, 0],
                [1.0f32, 0.0, 0.0, 0.0],
                [0.25f32, 0.75f32],
            ),
            (
                [-10.0, -4.0, 0.0],
                [0, 0, 0, 0],
                [0.5, 0.5, 0.0, 0.0],
                [1.0, 0.0],
            ),
        ] {
            let mut v = Vec::new();
            for p in pos {
                v.extend(f32le(p));
            }
            v.extend([0u8; 32]); // normal / tangent words
            for i in idx {
                v.extend(i.to_le_bytes());
            }
            for x in w {
                v.extend(f32le(x));
            }
            for t in uv {
                v.extend(f32le(t));
            }
            assert_eq!(v.len(), 84);
            b.extend(v);
        }
        b.extend(6u32.to_le_bytes());
        for i in [0u16, 1, 0] {
            b.extend(i.to_le_bytes());
        }
        let mdl = parse_mdl(&b, [200.0, 100.0]).unwrap();
        assert_eq!(mdl.vertices.len(), 2);
        assert_eq!(mdl.vertices[0].position, [110.0, 46.0, 0.0]);
        assert_eq!(mdl.vertices[0].blend_indices, [3, 0, 0, 0]);
        assert_eq!(mdl.vertices[1].blend_weights, [0.5, 0.5, 0.0, 0.0]);
        assert_eq!(mdl.vertices[0].uv, [0.25, 0.75]);
        assert_eq!(mdl.indices, vec![0, 1, 0]);
    }

    #[test]
    fn parses_flat_20_byte_records_without_skeleton() {
        let mut b = b"MDLV0016\0".to_vec();
        b.extend(FLAT_MESH_MARKER.to_le_bytes()[..4].iter());
        b.extend([1u8, 0, 0, 0, 1, 0, 0, 0]);
        b.extend(b"materials/x.json\0");
        b.extend(0u32.to_le_bytes());
        b.extend(FLAT_MESH_MARKER.to_le_bytes()[..4].iter());
        b.extend((2 * 20u32).to_le_bytes());
        for (pos, uv) in [
            ([10.0f32, 4.0, 0.0], [0.25f32, 0.75f32]),
            ([-10.0, -4.0, 0.0], [1.0, 0.0]),
        ] {
            for p in pos {
                b.extend(f32le(p));
            }
            for t in uv {
                b.extend(f32le(t));
            }
        }
        b.extend(6u32.to_le_bytes());
        for i in [0u16, 1, 0] {
            b.extend(i.to_le_bytes());
        }
        b.push(0);
        let mdl = parse_mdl(&b, [200.0, 100.0]).unwrap();
        assert_eq!(mdl.vertices.len(), 2);
        assert_eq!(mdl.vertices[0].position, [110.0, 46.0, 0.0]);
        assert_eq!(mdl.vertices[0].uv, [0.25, 0.75]);
        assert_eq!(mdl.vertices[1].blend_indices, [0; 4]);
        assert_eq!(mdl.vertices[1].blend_weights, [1.0, 0.0, 0.0, 0.0]);
        assert_eq!(mdl.indices, vec![0, 1, 0]);
        assert!(mdl.sections.is_empty());
    }

    #[test]
    fn parses_48_byte_unskinned_records() {
        // 48-byte unskinned layout: position, normal, tangent, uv@40,
        // no bone data. The block carries the extended-mesh tag word
        // (as upstream files do), so the marker pass (80-byte stride)
        // and the padded pass reject it on stride divisibility and
        // the Flat48 fallback pass must land it.
        let mut b = b"MDLV0021\0".to_vec();
        b.extend(EXTENDED_MESH_MARKER.to_le_bytes()[..4].iter());
        b.extend([1u8, 0, 0, 0, 1, 0, 0, 0]);
        b.extend(b"materials/x.json\0");
        b.extend(0u32.to_le_bytes());
        b.extend(EXTENDED_MESH_MARKER.to_le_bytes()[..4].iter());
        b.extend((2 * 48u32).to_le_bytes());
        for (pos, uv) in [
            ([10.0f32, 4.0, 0.0], [0.25f32, 0.75f32]),
            ([-10.0, -4.0, 0.0], [1.0, 0.0]),
        ] {
            for p in pos {
                b.extend(f32le(p));
            }
            b.extend([0u8; 12]); // normal
            b.extend([0u8; 16]); // tangent (uv must NOT be read from here)
            for t in uv {
                b.extend(f32le(t));
            }
        }
        b.extend(6u32.to_le_bytes());
        for i in [0u16, 1, 0] {
            b.extend(i.to_le_bytes());
        }
        let mdl = parse_mdl(&b, [200.0, 100.0]).unwrap();
        assert_eq!(mdl.vertices.len(), 2);
        assert_eq!(mdl.vertices[0].position, [110.0, 46.0, 0.0]);
        assert_eq!(mdl.vertices[0].uv, [0.25, 0.75]);
        assert_eq!(mdl.vertices[1].uv, [1.0, 0.0]);
        assert_eq!(mdl.vertices[0].blend_indices, [0; 4]);
        assert_eq!(mdl.vertices[0].blend_weights, [1.0, 0.0, 0.0, 0.0]);
        assert_eq!(mdl.indices, vec![0, 1, 0]);
        assert!(!mdl.extended_layout);
    }

    #[test]
    fn parses_u32_indices_over_65535_vertices() {
        // Over 65535 vertices the index block stores u32 indices;
        // reading them as u16 pairs would scramble every index.
        let mut b = b"MDLV0016\0".to_vec();
        b.extend(FLAT_MESH_MARKER.to_le_bytes()[..4].iter());
        b.extend([1u8, 0, 0, 0, 1, 0, 0, 0]);
        b.extend(b"materials/x.json\0");
        b.extend(0u32.to_le_bytes());
        b.extend(FLAT_MESH_MARKER.to_le_bytes()[..4].iter());
        let vertex_count = 65_537u32;
        b.extend((vertex_count * 20).to_le_bytes());
        for _ in 0..vertex_count {
            b.extend([0u8; 20]);
        }
        b.extend(12u32.to_le_bytes());
        for i in [0u32, 65_536, 1] {
            b.extend(i.to_le_bytes());
        }
        let mdl = parse_mdl(&b, [0.0, 0.0]).unwrap();
        assert_eq!(mdl.vertices.len(), 65_537);
        assert_eq!(mdl.indices, vec![0, 65_536, 1]);
    }

    #[test]
    fn locates_mds_and_mda_sections() {
        let bytes = build_mdl("MDLV0023", true);
        let mdl = parse_mdl(&bytes, [100.0, 100.0]).unwrap();
        assert_eq!(mdl.vertices.len(), 2);
        let s = mdl.section("MDLS").unwrap();
        assert_eq!(s.version, "MDLS0003");
        assert_eq!(&bytes[s.offset..s.offset + 8], b"MDLS0003");
        let a = mdl.section("MDLA").unwrap();
        assert_eq!(a.version, "MDLA0004");
        assert!(a.offset > s.offset);
    }

    #[test]
    fn unstructured_section_lookalikes_do_not_shadow_real_sections() {
        // `MDLS9999`/`MDLA9999` byte runs WITHOUT the NUL terminator
        // (and trailing fixed fields) after the mesh block are not
        // structured headers: the search must retry later candidates
        // and land on the real `MDLS0003`/`MDLA0004` sections.
        let mut b = build_mdl("MDLV0023", false);
        b.extend(b"MDLS9999");
        b.extend([0xFF; 8]);
        let real_mdls = b.len();
        b.extend(b"MDLS0003\0");
        b.extend([0u8; 16]);
        b.extend(b"MDLA9999");
        b.extend([0xFF; 8]);
        let real_mdla = b.len();
        b.extend(b"MDLA0004\0");
        b.extend([0u8; 8]);
        let mdl = parse_mdl(&b, [100.0, 100.0]).unwrap();
        let s = mdl.section("MDLS").unwrap();
        assert_eq!(s.version, "MDLS0003");
        assert_eq!(s.offset, real_mdls);
        let a = mdl.section("MDLA").unwrap();
        assert_eq!(a.version, "MDLA0004");
        assert_eq!(a.offset, real_mdla);
    }

    #[test]
    fn false_mdls_bytes_in_material_name_do_not_truncate_the_mesh_block() {
        // A bare `MDLS` and even a structured-looking `MDLS0001\0` inside
        // the material name sit before the mesh block; neither may become
        // the scan limit that truncates the real index block. The search
        // must move on to the real MDLS0003 section after the indices.
        let mut b = b"MDLV0023\0".to_vec();
        b.extend(b"materials/MDLS-scratch-MDLS0001\0padpadpad");
        b.extend(1u32.to_le_bytes());
        b.extend((2 * 80u32).to_le_bytes());
        b.extend(vertex(
            [10.0, 4.0, 1.0],
            [1, 2, 3, 4],
            [0.5, 0.5, 0.0, 0.0],
            [0.25, 0.75],
        ));
        b.extend(vertex(
            [-10.0, -4.0, 2.0],
            [0, 0, 0, 0],
            [1.0, 0.0, 0.0, 0.0],
            [1.0, 0.0],
        ));
        b.extend(6u32.to_le_bytes());
        for i in [0u16, 1, 0] {
            b.extend(i.to_le_bytes());
        }
        let real_mdls = b.len();
        b.extend(b"MDLS0003\0");
        b.extend([0u8; 16]);
        let mdl = parse_mdl(&b, [200.0, 100.0]).unwrap();
        assert_eq!(mdl.vertices.len(), 2);
        assert_eq!(mdl.indices, vec![0, 1, 0]);
        let s = mdl.section("MDLS").unwrap();
        assert_eq!(s.version, "MDLS0003");
        assert_eq!(s.offset, real_mdls);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_mdl(b"nope", [1.0, 1.0]).is_err());
        assert!(parse_mdl(
            &[
                b'M', b'D', b'L', b'V', b'0', b'0', b'2', b'1', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0
            ],
            [1.0, 1.0]
        )
        .is_err());
    }
}
