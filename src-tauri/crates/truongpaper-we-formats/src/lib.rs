//! `truongpaper-we-formats`: Wallpaper Engine binary format parsers (`.pkg` PKGV, `.tex` TEXV/TEXI/TEXB/TEXS,
//! `.mdl` MDLV/MDLS/MDLA), 4-layer Virtual File System (`WeVirtualFileSystem`), and `scene.json` schema.

pub mod binary;
pub mod mdl;
pub mod mdl_static;
pub mod scene_schema;
pub mod vfs;

pub use binary::{
    decode_container_image_bounded, decode_parsed_tex_mipmap_to_rgba8,
    decode_parsed_tex_mipmap_to_rgba8_with_dims, decode_tex_mipmap_to_rgba8,
    decode_tex_mipmap_to_rgba8_with_dims, embedded_retained_bound, embedded_retained_bound_capped,
    npot_uv_scale, parse_pkg_index, parse_tex, tex_flags, ParsedTex, PkgArchive, PkgEntry,
    TexFormat, TexFrameInfo, TexHeader, TexMipmap, WeBinaryExt, FIF_MP4, FIF_UNKNOWN, FIF_WEBP,
};
pub use mdl::{
    parse_mdl, MdlPuppetVertex, MdlSection, ParsedMdlMesh, MDL_TRIANGLE_BYTES, MDL_VERTEX_STRIDE,
};
pub use mdl_static::{parse_static_mdl, StaticMdl, StaticMdlVertex};
pub use scene_schema::{
    condition_matches, parse_effect_json, parse_material_json, parse_model_json, parse_scene_json,
    parse_user_properties, parse_vec2_or, parse_vec3_or, parse_vec4_or, parse_vec_components,
    resolve_bound_bool, resolve_bound_value, resolve_json_binding, EffectBindSlot, EffectFboSpec,
    EffectFile, EffectPassSpec, FlexibleVecString, MaterialFile, MaterialPassSpec, ModelJsonFile,
    OrthogonalProjection, SceneCamera, SceneEffectRef, SceneFile, SceneGeneral, SceneObject,
    ScenePassOverride, UserBoundValue, UserConditionSpec, UserPropertyMap,
};
pub use vfs::{
    bundled_assets_dir, fold_case, fold_dos_char, fold_str, set_bundled_assets_dir, MappedPkg,
    WallpaperVfs, WeVirtualFileSystem, RESERVED_VIDEO_HOST_PAGE,
};

use std::io::{self, Read};

/// Reads an `i32` length-prefixed UTF-8 string used in `.pkg` (`PKGV0001..PKGV0023`) headers.
/// Semantics aligned with [`binary::WeBinaryExt::read_string_i32_size`]: invalid UTF-8 is
/// lossy-decoded instead of rejecting the whole archive, and over-long declarations are
/// rejected — the only difference is this free function has no caller cap parameter, so it
/// uses a fixed 65_536-byte cap where the trait takes `max_len`.
pub fn read_string_i32_size<R: Read>(r: &mut R) -> io::Result<String> {
    let mut len_bytes = [0u8; 4];
    r.read_exact(&mut len_bytes)?;
    let len = i32::from_le_bytes(len_bytes);
    if !(0..=65_536).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid .pkg string length: {len}"),
        ));
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Reads a null-terminated C-string (up to `max_bytes` of content) used in `.tex`
/// (`TEXV`, `TEXI`, `TEXB`, `TEXS`) headers. Errors when no terminator arrives within
/// the limit — same semantics as `WeBinaryExt::read_n_string`, including lossy UTF-8
/// decoding — instead of returning a truncated string with the stream misaligned for
/// the next field.
pub fn read_n_string<R: Read>(r: &mut R, max_bytes: usize) -> io::Result<String> {
    let mut bytes = Vec::with_capacity(16);
    let mut byte = [0u8; 1];
    loop {
        r.read_exact(&mut byte)?;
        if byte[0] == 0 {
            break;
        }
        if bytes.len() >= max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Null-terminated string exceeds {max_bytes} bytes"),
            ));
        }
        bytes.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn reads_pkg_and_tex_strings() {
        let mut pkg_cursor = Cursor::new(vec![
            8, 0, 0, 0, b'P', b'K', b'G', b'V', b'0', b'0', b'0', b'2',
        ]);
        assert_eq!(read_string_i32_size(&mut pkg_cursor).unwrap(), "PKGV0002");

        let mut tex_cursor = Cursor::new(b"TEXV0005\0".to_vec());
        assert_eq!(read_n_string(&mut tex_cursor, 16).unwrap(), "TEXV0005");
    }
}
