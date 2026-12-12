//! Static 3D `.mdl` meshes referenced directly by a scene `model` object (`MDLV0016`/`MDLV0023`).
//!
//! Layout (reverse-engineered from shipped workshop scenes; cross-checked with the viewers
//! `linux-wallpaperengine` / `wallpaper-engine-kde-plugin`):
//!
//! ```text
//! "MDLVnnnn" NUL | u32 flags | u32 a | u32 b | material path (NUL terminated)
//! u32 0 | [bbox min f32x3, max f32x3  (MDLV0023 only)]
//! u32 vertex format (0xF = pos|normal|tangent|uv) | u32 vertex bytes | vertices (48 B each:
//!   pos f32x3, normal f32x3, tangent f32x4, uv f32x2)
//! u32 index bytes | indices (u16 triangles) | trailing zero padding
//! ```
//!
//! A model with several materials stores one such mesh per material (material path, `u32 0`,
//! optional bbox, vertices, indices) after the first; they are found by their material path.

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

/// One mesh of a model: its material and its range in [`StaticMdl::indices`].
#[derive(Debug, Clone, PartialEq)]
pub struct StaticSubmesh {
    pub material: String,
    pub first_index: u32,
    pub index_count: u32,
}

#[derive(Debug, Clone)]
pub struct StaticMdl {
    pub version: String,
    /// VFS path of the first mesh's material json (e.g. `materials/models/1/Material__50.json`).
    pub material: String,
    pub bbox_min: [f32; 3],
    pub bbox_max: [f32; 3],
    /// All meshes' vertices; indices of later meshes are offset into this list.
    pub vertices: Vec<StaticMdlVertex>,
    pub indices: Vec<u32>,
    /// Each mesh with its own material. Empty means one mesh drawn with [`Self::material`].
    pub submeshes: Vec<StaticSubmesh>,
}

/// Most meshes read from one model.
const MAX_SUBMESHES: usize = 256;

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
fn plausible_vertex_header(b: &[u8], at: usize) -> bool {
    let (Some(fmt), Some(len)) = (u32_at(b, at), u32_at(b, at + 4)) else {
        return false;
    };
    if fmt != 0xF || len == 0 || !(len as usize).is_multiple_of(STATIC_VERTEX_STRIDE) {
        return false;
    }
    let idx_at = at + 8 + len as usize;
    match u32_at(b, idx_at) {
        Some(ilen) => ilen.is_multiple_of(6) && idx_at + 4 + ilen as usize <= b.len(),
        None => false,
    }
}

/// Vertex and index block whose header is at `header`. Returns them and the end offset.
fn read_mesh(bytes: &[u8], header: usize) -> IoResult<(Vec<StaticMdlVertex>, Vec<u32>, usize)> {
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
    let index_range = ilen_at
        .checked_add(4)
        .and_then(|from| Some(from..from.checked_add(ilen)?))
        .ok_or_else(|| bad("index block exceeds file"))?;
    let end = index_range.end;
    let index_bytes = bytes
        .get(index_range)
        .ok_or_else(|| bad("index block exceeds file"))?;
    let indices: Vec<u32> = index_bytes
        .chunks_exact(2)
        .map(|c| u32::from(u16::from_le_bytes([c[0], c[1]])))
        .collect();
    if indices.iter().any(|&i| i as usize >= count) {
        return Err(bad("index out of range"));
    }
    Ok((vertices, indices, end))
}

/// Next mesh at or after `from`: its material path (`materials/....json`, NUL terminated)
/// followed by `u32 0`, an optional bbox and a plausible vertex block.
fn find_next_mesh(bytes: &[u8], from: usize) -> Option<(String, usize)> {
    const SUFFIX: &[u8] = b".json\0";
    let mut p = from;
    while let Some(rel) = bytes
        .get(p..)?
        .windows(SUFFIX.len())
        .position(|w| w == SUFFIX)
    {
        let dot = p + rel;
        let name_end = dot + 5;
        let mut start = dot;
        while start > from && dot - start < 512 && (0x20..0x7f).contains(&bytes[start - 1]) {
            start -= 1;
        }
        let path = &bytes[start..name_end];
        if path.starts_with(b"materials/") {
            let after = name_end + 1 + 4;
            for header in [after, after + 24] {
                if plausible_vertex_header(bytes, header) {
                    return Some((String::from_utf8_lossy(path).into_owned(), header));
                }
            }
        }
        p = dot + 1;
    }
    None
}

/// Parses a static (non-skinned) 3D model: the first mesh, and any further meshes with their
/// own materials.
pub fn parse_static_mdl(bytes: &[u8]) -> IoResult<StaticMdl> {
    if bytes.len() < 32 || !bytes.starts_with(b"MDLV") {
        return Err(bad("Invalid .mdl magic header"));
    }
    let version = String::from_utf8_lossy(&bytes[..8]).into_owned();
    if !version[4..].bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad(format!("Invalid .mdl version tag: {version}")));
    }
    let name_at = 9 + 12;
    let name_end = bytes
        .get(name_at..)
        .and_then(|s| s.iter().position(|&c| c == 0))
        .ok_or_else(|| bad("unterminated material path"))?
        + name_at;
    let material = String::from_utf8_lossy(&bytes[name_at..name_end]).into_owned();

    // After `u32 0`: either the vertex header directly, or a 24-byte bounding box first.
    let after = name_end + 1 + 4;
    let (header, bbox) = if plausible_vertex_header(bytes, after) {
        (after, None)
    } else if plausible_vertex_header(bytes, after + 24) {
        (after + 24, Some(after))
    } else {
        return Err(bad("unsupported .mdl vertex layout"));
    };
    let (mut vertices, mut indices, mut end) = read_mesh(bytes, header)?;
    let first_mesh_vertices = vertices.len();
    let mut submeshes = vec![StaticSubmesh {
        material: material.clone(),
        first_index: 0,
        index_count: indices.len() as u32,
    }];
    while submeshes.len() < MAX_SUBMESHES {
        let Some((mesh_material, mesh_header)) = find_next_mesh(bytes, end) else {
            break;
        };
        // A block that does not read stops the scan; the meshes before it still draw.
        let Ok((more_vertices, more_indices, mesh_end)) = read_mesh(bytes, mesh_header) else {
            break;
        };
        let base = vertices.len() as u32;
        submeshes.push(StaticSubmesh {
            material: mesh_material,
            first_index: indices.len() as u32,
            index_count: more_indices.len() as u32,
        });
        vertices.extend(more_vertices);
        indices.extend(more_indices.into_iter().map(|i| i + base));
        end = mesh_end;
    }
    let (mut bbox_min, mut bbox_max) = match bbox {
        Some(b) => (
            [f32_at(bytes, b), f32_at(bytes, b + 4), f32_at(bytes, b + 8)],
            [
                f32_at(bytes, b + 12),
                f32_at(bytes, b + 16),
                f32_at(bytes, b + 20),
            ],
        ),
        None => ([f32::MAX; 3], [f32::MIN; 3]),
    };
    // Vertex bounds for a mesh without a stored box and for every later mesh.
    let from = if bbox.is_some() {
        first_mesh_vertices
    } else {
        0
    };
    for v in &vertices[from..] {
        for k in 0..3 {
            bbox_min[k] = bbox_min[k].min(v.position[k]);
            bbox_max[k] = bbox_max[k].max(v.position[k]);
        }
    }
    Ok(StaticMdl {
        version,
        material,
        bbox_min,
        bbox_max,
        vertices,
        indices,
        submeshes,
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

    #[test]
    fn each_mesh_keeps_its_own_material() {
        let mut b = build("MDLV0023", true);
        b.extend(b"materials/second.json\0");
        b.extend(0u32.to_le_bytes());
        b.extend(0xFu32.to_le_bytes());
        b.extend((3 * 48u32).to_le_bytes());
        for i in 0..3 {
            for v in [
                5.0 + i as f32,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                1.0,
                0.0,
                0.0,
                -1.0,
                0.0,
                0.0,
            ] {
                b.extend(v.to_le_bytes());
            }
        }
        b.extend(6u32.to_le_bytes());
        for i in [2u16, 1, 0] {
            b.extend(i.to_le_bytes());
        }
        let m = parse_static_mdl(&b).unwrap();
        assert_eq!(m.material, "materials/m.json");
        assert_eq!(m.vertices.len(), 6);
        assert_eq!(m.indices, vec![0, 1, 2, 5, 4, 3]);
        assert_eq!(
            m.submeshes,
            vec![
                StaticSubmesh {
                    material: "materials/m.json".into(),
                    first_index: 0,
                    index_count: 3,
                },
                StaticSubmesh {
                    material: "materials/second.json".into(),
                    first_index: 3,
                    index_count: 3,
                },
            ]
        );
        assert_eq!(m.bbox_max, [7.0, 1.0, 1.0]);
        // A single mesh still reports one submesh.
        assert_eq!(
            parse_static_mdl(&build("MDLV0016", false))
                .unwrap()
                .submeshes
                .len(),
            1
        );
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
