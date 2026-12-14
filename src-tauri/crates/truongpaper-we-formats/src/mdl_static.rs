//! Static 3D `.mdl` meshes referenced directly by a scene `model` object (`MDLV0016`/`MDLV0023`).
//!
//! Layout (reverse-engineered from shipped workshop scenes; cross-checked with the viewers
//! `linux-wallpaperengine` / `wallpaper-engine-kde-plugin`):
//!
//! ```text
//! "MDLVnnnn" NUL | u32 flags | u32 skin count | u32 b | skin material
//! paths (NUL terminated, one per skin; the first is kept as `material`)
//! u32 skin-material flags (bit0: indices are u32; bit1: one extra word
//! follows) | [u32 extra word when bit1] | [bbox min f32x3, max f32x3
//! (MDLV0023 only)]
//! u32 vertex format (0xF = pos|normal|tangent|uv) | u32 vertex bytes | vertices (48 B each:
//!   pos f32x3, normal f32x3, tangent f32x4, uv f32x2)
//! u32 index bytes | indices (u16, or u32 when the flags bit0 is set /
//! the mesh has over 65535 vertices) | trailing zero padding
//! ```

use std::io::{Error, ErrorKind, Result as IoResult};

/// Bytes per static vertex (`pos 12 + normal 12 + tangent 16 + uv 8`).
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

/// Whether a vertex block header (`format`, `byte length`) at `at` is plausible.
/// `force_u32_indices` is the skin-material flags bit0: when set, the
/// index block stores u32 indices (12 bytes per triangle) at any vertex
/// count; otherwise only meshes over 65535 vertices store u32 indices
/// and smaller ones store u16 (6 bytes per triangle).
fn plausible_vertex_header(b: &[u8], at: usize, force_u32_indices: bool) -> bool {
    let (Some(fmt), Some(len)) = (u32_at(b, at), u32_at(b, at + 4)) else {
        return false;
    };
    if fmt != 0xF || len == 0 || !(len as usize).is_multiple_of(STATIC_VERTEX_STRIDE) {
        return false;
    }
    let idx_at = at + 8 + len as usize;
    let vertex_count = len as usize / STATIC_VERTEX_STRIDE;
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
    let vlen = u32_at(bytes, header + 4).unwrap_or(0) as usize;
    let vstart = header + 8;
    let count = vlen / STATIC_VERTEX_STRIDE;
    if vstart
        .checked_add(count * STATIC_VERTEX_STRIDE)
        .is_none_or(|e| e > bytes.len())
    {
        return Err(bad("vertex block exceeds file"));
    }
    let mut vertices = Vec::with_capacity(count);
    for i in 0..count {
        let o = vstart + i * STATIC_VERTEX_STRIDE;
        let f = |k: usize| f32_at(bytes, o + k * 4);
        vertices.push(StaticMdlVertex {
            position: [f(0), f(1), f(2)],
            normal: [f(3), f(4), f(5)],
            tangent: [f(6), f(7), f(8), f(9)],
            uv: [f(10), f(11)],
        });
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
        // Any other bit set is not the flags word of a real skin list.
        let bytes = build_flags(
            [15, 1, 1],
            &["materials/m.json"],
            3,
            &[0, 1, 2],
            false,
            0b100,
        );
        assert!(parse_static_mdl(&bytes).is_err(), "flags bit2 rejected");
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
