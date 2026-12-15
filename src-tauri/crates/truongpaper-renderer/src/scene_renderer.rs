//! `wgpu` executor for a loaded [`SceneGraph`].
//!
//! The pure helpers ([`pack_uniform_block`], [`layer_quad_vertices`],
//! [`texture_bind_group_layout_entries`], [`reflect_texture_slots`],
//! [`vertex_attribute_locations`], [`map_material_constants`]) are unit tested headlessly. The
//! [`SceneRenderer`] itself needs a `wgpu::Device` and is compile-checked only.
//!
//! Rendering model:
//! - Each image/composition layer runs its [`EffectChainPlan`]: the base texture (or, for
//!   composition layers, the `_rt_FullFrameBuffer` copy of the scene so far) is drawn into
//!   ping-pong target A with the layer material's WE shader, effect passes run in plan order and
//!   the last ping-pong output is composited into the scene target with the layer's world MVP
//!   and material blending.
//! - Solid layers draw a colored quad; particle layers draw the 68-byte sprite vertices with a
//!   built-in WGSL sprite shader ([`SCENE_PARTICLE_WGSL`]) instead of `genericparticle.vert`.
//! - Bloom runs after all layers (`shaders/bloom.wgsl`), then the scene target is blitted into
//!   the caller's view.
//! - Puppets are skinned on the CPU with [`PuppetDeformer`] every frame and the material shader
//!   is compiled without the `SKINNING`/`BONECOUNT` combos: the shader preprocessor's std140
//!   reflection cannot size `uniform mat4x3 g_Bones[BONECOUNT]`, so GPU skinning would get a
//!   wrong uniform layout. [`crate::puppet::puppet_combos`] is kept for a future GPU path.
//! - Shader compile and pipeline errors are caught with `wgpu` error scopes; the affected pass
//!   falls back to a plain texture copy instead of panicking.
//! - Embedded MP4 `.tex` layers get a white placeholder texture sized from the `.tex` header in
//!   [`EMBEDDED_VIDEO_FORMAT`] (BGRA); the host decodes the video on the platform side and
//!   pushes frames with [`SceneRenderer::upload_video_frame`] (see
//!   [`SceneRenderer::embedded_video_paths`]). BGRA frames of the texture size are uploaded
//!   without a CPU conversion ([`plan_video_upload`]).

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use ab_glyph::FontVec;
use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Vec2, Vec3, Vec4};
use truongpaper_we_formats::{
    decode_tex_mipmap_to_rgba8, decode_tex_mipmap_to_rgba8_with_dims, fold_case, parse_mdl,
    parse_tex, resolve_bound_bool, resolve_bound_value, MdlPuppetVertex, TexFormat,
    WeVirtualFileSystem, FIF_UNKNOWN,
};
use wgpu::util::DeviceExt;

use crate::diagnostics::DiagnosticsLog;
use crate::effect_chain::{
    shader_default_textures, short_name, BlendMode, BloomPassPlan, BloomPlan, BloomStage,
    EffectChainPlan, EffectStep, RenderTargetId, TextureBinding, BLOOM_VERTEX_ENTRY_POINT,
    RT_FULL_FRAME_BUFFER, RT_SCENE,
};
use crate::json::Value;
use crate::model3d::{
    GpuModel, ModelFrame, ModelMaterial, ModelResources, ModelTextureSource, DEFAULT_LIGHT_DIR,
};
use crate::particle_tree::{plan_draw_sets, DrawSetPlan, SetGeometry};
use crate::particles::SpriteParticleVertex;
use crate::puppet::{
    layered_bone_matrices, parse_mdl_skeleton_or_rest, PuppetDeformer, PuppetLayer, PuppetSkeleton,
};
use crate::scene_assets::{material_texture_path, shader_stage_paths, MaterialFile};
use crate::scene_graph::{CameraState, SceneGraph, SceneLayer, SceneLayerKind};
use crate::scene_math::{finite_inverse, mat4_mul_sane, PassMatrices};
use crate::shader_preprocessor::{
    attribute_declarations, compile_we_shader_pair, joined_uniform_lines, parse_matrix_dims,
    parse_uniform_comment_metadata, preprocess_we_shader_pair, sampler2d_declarator_names,
    std140_scalar_align_and_size, we_extra_sampler_slots, ReflectedUniformField,
    UniformCommentMetadata, WE_SAMPLER_BINDING_OFFSET,
};
use crate::sprite::{sprite_atlas_count, AtlasPacker, SpriteSheet};
use crate::text::{
    bitmap_size, grow_text_box, load_font, native_bitmap_size, rasterize, FontMetrics, TextCache,
    TextKey, TextStyle,
};
use crate::video_runtime::{tightly_packed_rows, VideoFrame, VideoPixelFormat};

// ------------------------------------------------------------------------------------------
// Pure helpers
// ------------------------------------------------------------------------------------------

/// Converts a decoded video frame into tightly packed RGBA8 rows of exactly `width x height`
/// (nearest-neighbour scaling when the sizes differ; BGRA frames are swizzled). Used to feed the
/// placeholder texture of an embedded MP4 `.tex`. Returns `None` for invalid frames.
pub fn video_frame_to_rgba(frame: &VideoFrame, width: u32, height: u32) -> Option<Vec<u8>> {
    if !frame.is_valid() || width == 0 || height == 0 {
        return None;
    }
    let packed = tightly_packed_rows(frame);
    let (fw, fh) = (frame.width as usize, frame.height as usize);
    let (w, h) = (width as usize, height as usize);
    let bgra = frame.format == VideoPixelFormat::Bgra8;
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let sy = (y * fh / h).min(fh - 1);
        for x in 0..w {
            let sx = (x * fw / w).min(fw - 1);
            let s = (sy * fw + sx) * 4;
            let d = (y * w + x) * 4;
            let px = &packed[s..s + 4];
            if bgra {
                out[d..d + 4].copy_from_slice(&[px[2], px[1], px[0], px[3]]);
            } else {
                out[d..d + 4].copy_from_slice(px);
            }
        }
    }
    Some(out)
}

/// Texture format of embedded-video textures. Platform decoders deliver BGRA, so a frame of the
/// texture's size is written as is (same unorm encoding as the RGBA scene textures).
pub const EMBEDDED_VIDEO_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// How a decoded frame reaches an embedded-video texture of `width x height`.
#[derive(Debug, PartialEq)]
pub enum VideoUpload<'a> {
    /// BGRA frame of exactly the texture size: uploaded directly with its row stride.
    Direct { data: &'a [u8], bytes_per_row: u32 },
    /// Any other frame: scaled / swizzled on the CPU into tightly packed BGRA rows.
    Converted(Vec<u8>),
}

/// Chooses the upload path for `frame` into an [`EMBEDDED_VIDEO_FORMAT`] texture. Returns
/// `None` for invalid frames or an empty texture.
pub fn plan_video_upload(frame: &VideoFrame, width: u32, height: u32) -> Option<VideoUpload<'_>> {
    if !frame.is_valid() || width == 0 || height == 0 {
        return None;
    }
    if frame.format == VideoPixelFormat::Bgra8 && frame.width == width && frame.height == height {
        if let Ok(bytes_per_row) = u32::try_from(frame.stride) {
            return Some(VideoUpload::Direct {
                data: &frame.data,
                bytes_per_row,
            });
        }
    }
    let mut bgra = video_frame_to_rgba(frame, width, height)?;
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    Some(VideoUpload::Converted(bgra))
}

/// Layer quad vertex: `a_Position` (vec3, offset 0) + `a_TexCoord` (vec2, offset 12).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Pod, Zeroable)]
pub struct LayerVertex {
    pub position: [f32; 3],
    pub texcoord: [f32; 2],
}
const _: () = assert!(std::mem::size_of::<LayerVertex>() == 20);

/// Two triangles over the 4 vertices of [`layer_quad_vertices`].
pub const QUAD_INDICES: [u16; 6] = [0, 1, 2, 2, 1, 3];

/// Quad centered on the origin in layer-local units (`±size/2`, y up). Order: bottom-left,
/// bottom-right, top-left, top-right. UV `(0,0)` is the top-left texel; UVs are multiplied by
/// `uv_scale` so NPOT padding is never sampled (pitfall #5).
pub fn layer_quad_vertices(size: Vec2, uv_scale: [f32; 2]) -> [LayerVertex; 4] {
    let (hw, hh) = (size.x * 0.5, size.y * 0.5);
    let [su, sv] = uv_scale;
    [
        LayerVertex {
            position: [-hw, -hh, 0.0],
            texcoord: [0.0, sv],
        },
        LayerVertex {
            position: [hw, -hh, 0.0],
            texcoord: [su, sv],
        },
        LayerVertex {
            position: [-hw, hh, 0.0],
            texcoord: [0.0, 0.0],
        },
        LayerVertex {
            position: [hw, hh, 0.0],
            texcoord: [su, 0.0],
        },
    ]
}

/// Base quad sampling one sprite-sheet frame (frame 0) instead of the
/// whole atlas: used when the base shader is absent/failed and the
/// plain-copy fallback draws the layer (the shader path's per-frame
/// `g_Texture0Rotation`/`Translation` uniforms do not exist there, so
/// the frame rect is baked into the quad UVs via the sheet's affine
/// frame mapping).
pub fn sprite_frame_quad(
    size: Vec2,
    sheet: &crate::sprite::SpriteSheet,
    frame: usize,
) -> [LayerVertex; 4] {
    let (hw, hh) = (size.x * 0.5, size.y * 0.5);
    let uv = |u: f32, v: f32| sheet.map_uv(frame, [u, v]);
    [
        LayerVertex {
            position: [-hw, -hh, 0.0],
            texcoord: uv(0.0, 1.0),
        },
        LayerVertex {
            position: [hw, -hh, 0.0],
            texcoord: uv(1.0, 1.0),
        },
        LayerVertex {
            position: [-hw, hh, 0.0],
            texcoord: uv(0.0, 0.0),
        },
        LayerVertex {
            position: [hw, hh, 0.0],
            texcoord: uv(1.0, 0.0),
        },
    ]
}

/// Whether a translated vertex shader copies `a_Position` into a varying and also transforms it by
/// `g_ModelViewProjectionMatrix` (custom effects such as the editor's "my first shader").
pub fn vertex_wants_pixel_positions(vert: &str) -> bool {
    static COPY: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let copy = COPY.get_or_init(|| {
        regex::Regex::new(r"\bv_\w+(?:\.\w+)?\s*=\s*a_Position\b").expect("valid regex")
    });
    vert.contains("g_ModelViewProjectionMatrix") && copy.is_match(vert)
}

/// Layer size in whole pixels, the same rounding/cap the plan builder
/// baked (`size_px` in `effect_chain`): the per-frame effective-size
/// check compares against this so an unchanged size stays a cheap
/// no-op and any difference means the baked FBOs/quads are stale.
fn layer_baked_size_px(v: f32) -> u32 {
    if v.is_finite() && v >= 1.0 {
        v.round().min(16384.0) as u32
    } else {
        1
    }
}

/// Orthographic projection mapping a layer-local quad of `size` onto a whole FBO.
pub fn layer_local_projection(size: Vec2) -> Mat4 {
    let half = |v: f32| {
        if v.is_finite() {
            v.max(1.0) * 0.5
        } else {
            0.5
        }
    };
    let (hw, hh) = (half(size.x), half(size.y));
    Mat4::orthographic_rh(-hw, hw, -hh, hh, -1.0, 1.0)
}

/// `colorBlendMode` values composited with the backdrop-reading blend shader (Wallpaper
/// Engine's blend list: 1 darken, 2 multiply, 3 colour burn, 4 linear burn, 5 darker colour,
/// 6 lighten, 7 screen, 8 colour dodge, 9 linear dodge / add, 10 lighter colour, 11 overlay,
/// 12 soft light, 13 hard light, 14 vivid light, 15 linear light, 16 pin light, 17 hard mix,
/// 18 difference, 19 exclusion, 20 subtract, 21 reflect, 22 glow, 23 phoenix, 24 average,
/// 25 negation, 26 hue, 27 saturation, 28 colour, 29 luminosity, 30 tint (multiply),
/// 31 additive light). 0 is normal.
pub fn is_color_blend_mode(mode: i32) -> bool {
    matches!(mode, 1..=17 | 18..=20 | 21..=30 | 31)
}

/// Matrix for drawing the clip-space full-frame quad into a composition layer's own FBO.
///
/// A composition layer (`copybackground`) captures the part of the screen *behind its own
/// bounds*: the layer is a window onto the scene, and an effect-free one composites back exactly
/// over what it covers. So a screen clip position `p` lands in the FBO at
/// `local * inverse(layer_mvp) * p` (screen -> layer-local units -> FBO clip). Fullscreen layers
/// cover the screen, so the capture is the identity. Output depth is flattened to 0.
pub fn composition_capture_matrix(fullscreen: bool, local: Mat4, layer_mvp: Mat4) -> Mat4 {
    if fullscreen {
        return Mat4::IDENTITY;
    }
    if !(local.is_finite() && layer_mvp.is_finite()) {
        return Mat4::IDENTITY;
    }
    // Layers are flat (input z = 0) and may have a zero z scale, so invert the xy/w part only.
    let mut flat = layer_mvp;
    flat.z_axis = glam::Vec4::Z;
    let mut rows = flat.transpose();
    rows.z_axis = glam::Vec4::Z;
    let flat = rows.transpose();
    // NaN comparisons are false, so a non-finite determinant must be rejected explicitly.
    if !flat.determinant().is_finite() || flat.determinant().abs() <= f32::EPSILON * f32::EPSILON {
        return Mat4::IDENTITY;
    }
    let captured = mat4_mul_sane(local, finite_inverse(&flat));
    if !captured.is_finite() {
        return Mat4::IDENTITY;
    }
    let mut rows = captured.transpose();
    rows.z_axis = glam::Vec4::ZERO;
    rows.transpose()
}

/// Set-1 layout entries for WE textures: `texture_2d` at binding `N` and its filtering sampler
/// at `N + 8` (matches `translate_we_shader_pair`).
pub fn texture_bind_group_layout_entries(texture_slots: &[u32]) -> Vec<wgpu::BindGroupLayoutEntry> {
    let vis = wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT;
    let mut out = Vec::with_capacity(texture_slots.len() * 2);
    for &n in texture_slots {
        out.push(wgpu::BindGroupLayoutEntry {
            binding: n,
            visibility: vis,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        });
        out.push(wgpu::BindGroupLayoutEntry {
            binding: n + WE_SAMPLER_BINDING_OFFSET,
            visibility: vis,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        });
    }
    out
}

/// Texture slots of every `uniform sampler2D` declared in `sources`, sorted:
/// `g_Texture0`..`g_Texture7` map to 0..7 and any other sampler name to its
/// deterministic extra slot (see `we_extra_sampler_slots`), matching the bindings
/// `translate_we_shader_pair` emits.
pub fn reflect_texture_slots(sources: &[&str]) -> Vec<u32> {
    let mut slots = Vec::new();
    let push = |n: u32, slots: &mut Vec<u32>| {
        if !slots.contains(&n) {
            slots.push(n);
        }
    };
    for src in sources {
        // Joined uniform lines (wrapped declarations), split at
        // statement boundaries: two sampler declarations sharing one
        // physical line reflect both slots, like the translator's
        // statement split emits them (the old per-line whole-line
        // parse garbled the first name and reflected neither).
        for line in joined_uniform_lines(src) {
            for stmt in line.split(';') {
                // Shared whitespace-flexible parser with the emitter and the extra-slot
                // allocation, so a tab-aligned declaration reflects at the same slot it
                // is emitted at (array samplers reflect under their base name, which is
                // what the parser returns).
                let Some(declared) = sampler2d_declarator_names(stmt) else {
                    continue;
                };
                for name in &declared {
                    if let Some(n) = name
                        .strip_prefix("g_Texture")
                        .and_then(|d| d.parse::<u32>().ok())
                        .filter(|n| *n < 8)
                    {
                        push(n, &mut slots);
                    }
                }
            }
        }
    }
    for slot in we_extra_sampler_slots(sources).values() {
        push(*slot, &mut slots);
    }
    slots.sort_unstable();
    slots
}

/// One `attribute <type> <name>;` declaration with the location `translate_we_shader_pair`
/// assigns (declaration order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VertexAttributeDecl {
    pub location: u32,
    pub glsl_type: String,
    pub name: String,
}

/// Lists the vertex attributes of a preprocessed WE vertex shader in location order.
/// Delegates to the preprocessor's attribute scan, which mirrors the
/// translator's location assignment (precision/qualifier prefixes,
/// grouped declarators, same-line remainders, matrix/array slot
/// advancement) — the old `attribute `-prefix ordinal scan missed or
/// mislocated `a_Position`/`a_TexCoord` in all of those shapes.
pub fn vertex_attribute_locations(vertex_src: &str) -> Vec<VertexAttributeDecl> {
    attribute_declarations(vertex_src)
        .into_iter()
        .map(|(location, glsl_type, name)| VertexAttributeDecl {
            location,
            glsl_type,
            name,
        })
        .collect()
}

/// Maps WE attributes onto [`LayerVertex`]: `a_Position` (vec3) and `a_TexCoord` (vec2).
/// Other attributes are not provided (the pipeline then fails validation and the pass falls
/// back to a plain copy).
pub fn layer_vertex_attributes(decls: &[VertexAttributeDecl]) -> Vec<wgpu::VertexAttribute> {
    decls
        .iter()
        .filter_map(|d| {
            let ty = d.glsl_type.as_str();
            match (d.name.as_str(), ty) {
                ("a_Position", "vec3" | "float3") => Some(wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Float32x3,
                    offset: 0,
                    shader_location: d.location,
                }),
                ("a_TexCoord", "vec2" | "float2") => Some(wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Float32x2,
                    offset: 12,
                    shader_location: d.location,
                }),
                _ => None,
            }
        })
        .collect()
}

/// Inputs for [`pack_uniform_block`].
#[derive(Debug, Clone)]
pub struct UniformValues {
    pub matrices: PassMatrices,
    pub time: f32,
    pub daytime: f32,
    pub pointer: Vec2,
    pub pointer_last: Vec2,
    /// `g_ParallaxPosition`: `(0.5, 0.5)` at rest, shifted by the pointer when the scene's camera
    /// parallax is on (what the stock `depthparallax` effect reads).
    pub parallax_position: Vec2,
    /// `(1/scene_width, 1/scene_height)`.
    pub texel_size: Vec2,
    /// `g_TextureNResolution = (texture_w, texture_h, image_w, image_h)`.
    pub texture_resolutions: [Vec4; 8],
    /// Spritesheet frame mapping for slot 0 (`g_Texture0Rotation`, `g_Texture0Translation`).
    pub texture0_rotation: Vec4,
    pub texture0_translation: Vec2,
    pub alpha: f32,
    pub color: Vec3,
    pub brightness: f32,
    pub ambient_color: Vec3,
    pub skylight_color: Vec3,
    pub audio_left: [f32; 64],
    pub audio_right: [f32; 64],
    /// Non-builtin uniforms by GLSL name (see [`map_material_constants`]).
    pub constants: HashMap<String, Vec<f32>>,
}

impl Default for UniformValues {
    fn default() -> Self {
        Self {
            matrices: PassMatrices {
                model_view_projection: Mat4::IDENTITY,
                model_view_projection_inverse: Mat4::IDENTITY,
                model: Mat4::IDENTITY,
                model_inverse: Mat4::IDENTITY,
                view_projection: Mat4::IDENTITY,
                view: Mat4::IDENTITY,
                capture: Mat4::IDENTITY,
            },
            time: 0.0,
            daytime: 0.5,
            pointer: Vec2::splat(0.5),
            pointer_last: Vec2::splat(0.5),
            parallax_position: Vec2::splat(0.5),
            texel_size: Vec2::new(1.0 / 1920.0, 1.0 / 1080.0),
            texture_resolutions: [Vec4::ONE; 8],
            texture0_rotation: Vec4::new(1.0, 0.0, 0.0, 1.0),
            texture0_translation: Vec2::ZERO,
            alpha: 1.0,
            color: Vec3::ONE,
            brightness: 1.0,
            ambient_color: Vec3::splat(0.3),
            skylight_color: Vec3::splat(0.3),
            audio_left: [0.0; 64],
            audio_right: [0.0; 64],
            constants: HashMap::new(),
        }
    }
}

/// Averages groups of `64 / bands` bins (`bands` 16 or 32; 64 returns the input).
/// Non-divisor band counts distribute the remainder over the first
/// groups (sizes differ by at most one), so every one of the 64 bins
/// is covered — the old fixed `64 / bands` group silently dropped
/// the tail bins (`bands = 48` covered only bins 0..48).
pub fn downsample_spectrum(src: &[f32; 64], bands: usize) -> Vec<f32> {
    let bands = bands.clamp(1, 64);
    let base = 64 / bands;
    let rem = 64 % bands;
    let mut out = Vec::with_capacity(bands);
    let mut start = 0usize;
    for i in 0..bands {
        let group = base + usize::from(i < rem);
        out.push(src[start..start + group].iter().sum::<f32>() / group as f32);
        start += group;
    }
    out
}

fn texture_index(name: &str, suffix: &str) -> Option<usize> {
    name.strip_prefix("g_Texture")?
        .strip_suffix(suffix)?
        .parse::<usize>()
        .ok()
        .filter(|n| *n < 8)
}

/// Built-in uniform values (`WE_BUILTIN_UNIFORMS`) as flat column-major floats.
pub fn builtin_uniform_floats(name: &str, v: &UniformValues) -> Option<Vec<f32>> {
    let mut out = Vec::new();
    builtin_uniform_into(name, v, &mut out).then_some(out)
}

/// Like [`builtin_uniform_floats`], but writes into `out` (cleared first) so a caller can reuse
/// one buffer for every field. Returns false for an unknown name.
pub fn builtin_uniform_into(name: &str, v: &UniformValues, out: &mut Vec<f32>) -> bool {
    out.clear();
    let m = &v.matrices;
    match name {
        "g_ModelViewProjectionMatrix" | "g_EffectModelViewProjectionMatrix" => {
            out.extend_from_slice(&m.model_view_projection.to_cols_array())
        }
        "g_ModelViewProjectionMatrixInverse" => {
            out.extend_from_slice(&m.model_view_projection_inverse.to_cols_array())
        }
        "g_ModelMatrix" => out.extend_from_slice(&m.model.to_cols_array()),
        "g_ModelMatrixInverse" => out.extend_from_slice(&m.model_inverse.to_cols_array()),
        "g_ViewProjectionMatrix" => out.extend_from_slice(&m.view_projection.to_cols_array()),
        "g_Time" => out.push(v.time),
        "g_Daytime" => out.push(v.daytime),
        "g_PointerPosition" => out.extend_from_slice(&v.pointer.to_array()),
        "g_PointerPositionLast" => out.extend_from_slice(&v.pointer_last.to_array()),
        "g_ParallaxPosition" => out.extend_from_slice(&v.parallax_position.to_array()),
        // Effect passes draw in texture space with no extra rotation.
        "g_EffectTextureProjectionMatrix" | "g_EffectTextureProjectionMatrixInverse" => {
            out.extend_from_slice(&Mat4::IDENTITY.to_cols_array())
        }
        "g_TexelSize" => out.extend_from_slice(&v.texel_size.to_array()),
        "g_TexelSizeHalf" => out.extend_from_slice(&(v.texel_size * 0.5).to_array()),
        "g_Alpha" | "g_UserAlpha" => out.push(v.alpha),
        "g_Brightness" => out.push(v.brightness),
        "g_Color" | "g_CompositeColor" => out.extend_from_slice(&v.color.to_array()),
        "g_Color4" => out.extend_from_slice(&v.color.extend(v.alpha).to_array()),
        "g_LightAmbientColor" => out.extend_from_slice(&v.ambient_color.to_array()),
        "g_LightSkylightColor" => out.extend_from_slice(&v.skylight_color.to_array()),
        "g_OrientationUp" | "g_ViewUp" => out.extend_from_slice(&[0.0, 1.0, 0.0]),
        "g_OrientationRight" | "g_ViewRight" => out.extend_from_slice(&[1.0, 0.0, 0.0]),
        "g_OrientationForward" => out.extend_from_slice(&[0.0, 0.0, 1.0]),
        "g_EyePosition" => out.extend_from_slice(&[0.0, 0.0, 1000.0]),
        "g_Texture0Rotation" => out.extend_from_slice(&v.texture0_rotation.to_array()),
        "g_Texture0Translation" => out.extend_from_slice(&v.texture0_translation.to_array()),
        "g_AudioSpectrum16Left" => out.extend(downsample_spectrum(&v.audio_left, 16)),
        "g_AudioSpectrum16Right" => out.extend(downsample_spectrum(&v.audio_right, 16)),
        "g_AudioSpectrum32Left" => out.extend(downsample_spectrum(&v.audio_left, 32)),
        "g_AudioSpectrum32Right" => out.extend(downsample_spectrum(&v.audio_right, 32)),
        "g_AudioSpectrum64Left" => out.extend_from_slice(&v.audio_left),
        "g_AudioSpectrum64Right" => out.extend_from_slice(&v.audio_right),
        other => match texture_index(other, "Resolution") {
            Some(n) => out.extend_from_slice(&v.texture_resolutions[n].to_array()),
            None => return false,
        },
    }
    true
}

/// Number to floats: numbers, booleans, `"x y z"` strings, numeric arrays and `{ "value": .. }`.
/// A value that overflows f32 to a non-finite component is rejected instead of being
/// packed into the uniform block.
pub fn json_value_floats(v: &Value) -> Option<Vec<f32>> {
    match v {
        Value::Number(n) | Value::BigNumber(n, _) => {
            let f = *n as f32;
            f.is_finite().then_some(vec![f])
        }
        Value::Bool(b) => Some(vec![if *b { 1.0 } else { 0.0 }]),
        Value::String(s) => {
            // A bad/non-finite token rejects the whole value: dropping it (the old
            // `parse_vec_components` behaviour) shifts later components into wrong slots.
            let mut c = Vec::new();
            for tok in s
                .split(|ch: char| ch.is_whitespace() || ch == ',')
                .filter(|t| !t.is_empty())
            {
                match tok.parse::<f32>() {
                    Ok(v) if v.is_finite() => c.push(v),
                    _ => return None,
                }
            }
            (!c.is_empty()).then_some(c)
        }
        Value::Array(a) => {
            let c: Vec<f32> = a
                .iter()
                .filter_map(Value::as_f64)
                .map(|n| n as f32)
                .collect();
            if c.len() != a.len() || c.is_empty() || c.iter().any(|v| !v.is_finite()) {
                None
            } else {
                Some(c)
            }
        }
        Value::Object(_) => v.get("value").and_then(json_value_floats),
        Value::Null => None,
    }
}

/// Layer id of a `_rt_imageLayerComposite_<id>_a` / `_b` texture name (WE ping-pongs `_a`/`_b`;
/// both mean the layer's finished image).
pub fn parse_layer_composite(name: &str) -> Option<i32> {
    name.strip_prefix("_rt_imageLayerComposite_")
        .and_then(|n| n.strip_suffix("_a").or_else(|| n.strip_suffix("_b")))
        .and_then(|id| id.parse().ok())
}

/// Render-target slot a `_rt_` texture name refers to (see
/// `parse_layer_composite`): classified from the name alone so the
/// view can be resolved after any `&mut self` texture ensures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RtSlotKind {
    FullFrame,
    /// The layer's own composite: no finished image yet, binds white
    /// (the image base path's rule).
    White,
    LayerOutput(i32),
}

fn rt_slot_kind(raw: &str, own_layer: Option<i32>) -> Option<RtSlotKind> {
    let n = raw.trim();
    if n == RT_FULL_FRAME_BUFFER {
        Some(RtSlotKind::FullFrame)
    } else if let Some(id) = parse_layer_composite(n) {
        Some(if Some(id) == own_layer {
            RtSlotKind::White
        } else {
            RtSlotKind::LayerOutput(id)
        })
    } else {
        None
    }
}

/// Texture paths a model layer ensures at load (slots 0 and 2 of its material's
/// first pass, as in `load_model3d`). Used by the reload keep-set so a model's
/// textures are not evicted right before they are re-ensured.
fn model_texture_paths(vfs: &WeVirtualFileSystem, mdl_path: &str) -> Vec<String> {
    let Ok(bytes) = vfs.read_bytes(mdl_path) else {
        return Vec::new();
    };
    let Ok(mesh) = truongpaper_we_formats::parse_static_mdl(&bytes) else {
        return Vec::new();
    };
    let Some(material) = vfs
        .read_string(&mesh.material)
        .ok()
        .and_then(|t| MaterialFile::from_json_str(&t).ok())
    else {
        return Vec::new();
    };
    let Some(pass) = material.passes.first() else {
        return Vec::new();
    };
    [0usize, 2]
        .iter()
        .filter_map(|&slot| pass.textures.get(slot).and_then(|t| t.as_deref()))
        .map(|name| name.trim())
        .filter(|name| {
            !name.is_empty()
                && parse_layer_composite(name).is_none()
                && *name != RT_FULL_FRAME_BUFFER
        })
        .map(material_texture_path)
        .collect()
}

/// Composite layer ids sampled by the texture slots of a model's material.
fn model_composite_refs(vfs: &WeVirtualFileSystem, mdl_path: &str) -> Vec<i32> {
    let Ok(bytes) = vfs.read_bytes(mdl_path) else {
        return Vec::new();
    };
    let Ok(mesh) = truongpaper_we_formats::parse_static_mdl(&bytes) else {
        return Vec::new();
    };
    let Some(material) = vfs
        .read_string(&mesh.material)
        .ok()
        .and_then(|t| MaterialFile::from_json_str(&t).ok())
    else {
        return Vec::new();
    };
    material
        .passes
        .first()
        .map(|p| {
            p.textures
                .iter()
                .flatten()
                .filter_map(|n| parse_layer_composite(n.trim()))
                .collect()
        })
        .unwrap_or_default()
}

/// Maps material `constantshadervalues` (keyed by the uniform comment `material` key, or by the
/// uniform name) to GLSL uniform names, falling back to each uniform's comment `default`.
pub fn map_material_constants(
    metadata: &[UniformCommentMetadata],
    constants: &HashMap<String, Value>,
) -> HashMap<String, Vec<f32>> {
    let mut out = HashMap::new();
    for meta in metadata {
        if meta.glsl_type == "sampler2D" {
            continue;
        }
        // First PARSEABLE candidate wins: a present-but-unparseable
        // material value (wrong-typed, out-of-range floats) must fall
        // back to the name-keyed value, then the metadata default,
        // instead of suppressing the uniform entirely (a 0.0) — the
        // old chain selected the present value and failed closed.
        let mut parsed: Option<Vec<f32>> = None;
        for candidate in [
            meta.material.as_deref().and_then(|k| constants.get(k)),
            constants.get(&meta.name),
            meta.default.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(f) = json_value_floats(candidate) {
                parsed = Some(f);
                break;
            }
        }
        if let Some(mut f) = parsed {
            // A scalar (e.g. a user slider bound to a `vec2` scale) fills every component.
            let n = type_components(&meta.glsl_type);
            if f.len() == 1 && (2..=4).contains(&n) && !meta.glsl_type.starts_with('m') {
                f = vec![f[0]; n];
            }
            out.insert(meta.name.clone(), f);
        }
    }
    for (k, v) in constants {
        if k.starts_with("g_") && !out.contains_key(k) {
            if let Some(f) = json_value_floats(v) {
                out.insert(k.clone(), f);
            }
        }
    }
    // Composite-pass identity defaults (common_composite.h): when no
    // material/metadata supplies them, the GLSL uniforms would read 0 —
    // alpha 0 makes the composite invisible and color 0 blacks it out.
    // Unsupplied must be identity: alpha 1, offset 0. (Color is supplied
    // by the builtin layer color; its metadata default covers the rest.)
    for (name, default) in [
        ("g_CompositeAlpha", vec![1.0f32]),
        ("g_CompositeOffset", vec![0.0f32, 0.0]),
        ("g_CompositeColor", vec![1.0f32, 1.0, 1.0]),
    ] {
        out.entry(name.to_string()).or_insert(default);
    }
    out
}

fn put_bytes(buf: &mut [u8], at: usize, bytes: [u8; 4]) {
    if let Some(dst) = at.checked_add(4).and_then(|end| buf.get_mut(at..end)) {
        dst.copy_from_slice(&bytes);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum ScalarKind {
    Float,
    Int,
    Uint,
}

fn put_scalar(buf: &mut [u8], at: usize, v: f32, kind: ScalarKind) {
    let bytes = match kind {
        ScalarKind::Float => v.to_le_bytes(),
        ScalarKind::Int => (v.round() as i32).to_le_bytes(),
        ScalarKind::Uint => (v.round() as u32).to_le_bytes(),
    };
    put_bytes(buf, at, bytes);
}

/// Component count of one (non-array) value of `ty`, mirroring the
/// preprocessor's type spellings: every scalar/vector family
/// (float/int/uint/bool, GLSL and HLSL spellings) and every matrix
/// (`cols × rows`, shared `parse_matrix_dims`). Unknown types keep the
/// historical vec4-sized default.
fn type_components(ty: &str) -> usize {
    match ty {
        "float" | "int" | "uint" | "bool" => 1,
        "vec2" | "ivec2" | "uvec2" | "bvec2" | "float2" | "int2" | "uint2" | "bool2" => 2,
        "vec3" | "ivec3" | "uvec3" | "bvec3" | "float3" | "int3" | "uint3" | "bool3" => 3,
        "vec4" | "ivec4" | "uvec4" | "bvec4" | "float4" | "int4" | "uint4" | "bool4" => 4,
        _ => parse_matrix_dims(ty).map_or(4, |(cols, rows)| cols * rows),
    }
}

/// Scalar storage kind of a type spelling's family: integer/bool
/// families (`int`/`ivec`/`bool`/`bvec`/`intN`…, `uint`/`uvec`/`uintN`…)
/// pack as integers, everything else as floats.
fn scalar_kind_of(ty: &str) -> ScalarKind {
    if ty.starts_with("uint") || ty.starts_with("uvec") || ty.starts_with("umat") {
        ScalarKind::Uint
    } else if ty.starts_with("int")
        || ty.starts_with("ivec")
        || ty.starts_with("bool")
        || ty.starts_with("bvec")
        || ty.starts_with("imat")
        || ty.starts_with("bmat")
    {
        // `imat*`/`umat*`/`bmat*` matrix spellings (accepted by
        // `parse_matrix_dims`/`type_components`) pack their columns as
        // rounded integers like the vector families, not f32 bits.
        ScalarKind::Int
    } else {
        ScalarKind::Float
    }
}

/// Writes built-in uniforms and material constants into a std140 block at the offsets reflected
/// by `translate_we_shader_pair`. Arrays use a 16-byte element stride; `int`/`ivecN`/`bool`
/// fields are written as `i32`; `mat3` is written as 3 padded columns. Unknown uniforms stay 0.
pub fn pack_uniform_block(
    fields: &[ReflectedUniformField],
    size: usize,
    values: &UniformValues,
) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut floats = Vec::new();
    pack_uniform_block_into(
        fields,
        size,
        values,
        &values.constants,
        &mut buf,
        &mut floats,
    );
    buf
}

/// [`pack_uniform_block`] with the material constants passed separately and the output and float
/// scratch buffers reused by the caller, so a frame allocates nothing here.
pub fn pack_uniform_block_into(
    fields: &[ReflectedUniformField],
    size: usize,
    values: &UniformValues,
    constants: &HashMap<String, Vec<f32>>,
    buf: &mut Vec<u8>,
    floats: &mut Vec<f32>,
) {
    buf.clear();
    // CPU scratch guard: a reflected block size past the sane scene
    // budget must not allocate/retain an unbounded Vec here (passes
    // are rejected at build time against the device limit; this caps
    // direct callers too — field writes past the buffer are dropped
    // by `put_bytes` bounds checks).
    buf.resize(size.max(16).min(MAX_SCENE_UNIFORM_BLOCK_SIZE), 0);
    for field in fields {
        let base = field.name.split('[').next().unwrap_or(&field.name).trim();
        let array_len = field
            .name
            .split_once('[')
            .and_then(|(_, rest)| rest.trim_end_matches(']').trim().parse::<usize>().ok());
        let data: &[f32] = if builtin_uniform_into(base, values, floats) {
            floats
        } else if let Some(c) = constants.get(base) {
            c
        } else {
            continue;
        };
        let ty = field.glsl_type.as_str();
        let comps = type_components(ty);
        let kind = scalar_kind_of(ty);
        let off = field.byte_offset;
        // Mirror the preprocessor's std140 layout exactly (shared
        // `std140_scalar_align_and_size`): array elements stride by the
        // element size rounded up to 16, matrix columns pad to 16-byte
        // strides, and every vector family sizes by its true component
        // count — the previous flat `type_components` default-4 packing
        // corrupted mat2/non-square matrices, matrix arrays, and
        // uint/bool vectors. The element count comes from the reflected
        // byte size (which already folds every bracket dimension,
        // including `const int` lengths the name alone cannot resolve);
        // a literal-dimension product is the fallback for hand-built
        // fields whose size was not reflected.
        let (_, elem_size) = std140_scalar_align_and_size(ty);
        let elem_stride = elem_size.div_ceil(16).saturating_mul(16).max(16);
        let matrix = parse_matrix_dims(ty);
        let write_matrix = |buf: &mut [u8],
                            at: usize,
                            src: &[f32],
                            cols: usize,
                            rows: usize,
                            src_stride: usize,
                            kind: ScalarKind| {
            for col in 0..cols {
                for row in 0..rows {
                    if let Some(v) = src.get(col * src_stride + row) {
                        put_scalar(buf, at + 16 * col + 4 * row, *v, kind);
                    }
                }
            }
        };
        let is_array = field.name.contains('[');
        if is_array {
            let n = match field.byte_size / elem_stride {
                0 => array_len.unwrap_or(0),
                n => n,
            };
            for i in 0..n {
                let Some(elem) = data.get(i * comps..) else {
                    break;
                };
                let elem_off = off + elem_stride * i;
                match matrix {
                    Some((cols, rows)) => write_matrix(buf, elem_off, elem, cols, rows, rows, kind),
                    None => {
                        for (c, v) in elem.iter().take(comps).enumerate() {
                            put_scalar(buf, elem_off + 4 * c, *v, kind);
                        }
                    }
                }
            }
        } else if let Some((cols, rows)) = matrix {
            // Legacy source shape (mat3 from a 16-float source reads
            // vec4-padded columns); a tight column-major source of
            // exactly one value per component reads with `rows` stride.
            let src_stride = if rows < 4 && data.len() >= cols * 4 {
                4
            } else {
                rows
            };
            write_matrix(buf, off, data, cols, rows, src_stride, kind);
        } else {
            for (c, v) in data.iter().take(comps).enumerate() {
                put_scalar(buf, off + 4 * c, *v, kind);
            }
        }
    }
}

// ------------------------------------------------------------------------------------------
// Built-in WGSL
// ------------------------------------------------------------------------------------------

/// Textured quad used for composites, copies, solid layers and the final blit.
pub const SCENE_COMPOSITE_WGSL: &str = r#"
struct SimpleUniforms {
    mvp: mat4x4<f32>,
    color: vec4<f32>,
    tint: vec4<f32>,
};
@group(0) @binding(0) var<uniform> u: SimpleUniforms;
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var src_sampler: sampler;
@group(1) @binding(0) var scene_backdrop: texture_2d<f32>;
// Source/output-clamp bounds for `fs_main`, rewritten per blend mode by
// `blend_bounded_wgsl` (see `ensure_composite_pipeline`).
const TP_BLEND_SRC_MIN: f32 = -65504.0;
const TP_BLEND_SRC_MAX: f32 = 65504.0;
const TP_BLEND_OUT_MIN: f32 = -65504.0;
const TP_BLEND_OUT_MAX: f32 = 65504.0;

struct VsIn {
    @location(0) position: vec3<f32>,
    @location(1) uv: vec2<f32>,
};
struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(v: VsIn) -> VsOut {
    var out: VsOut;
    out.position = u.mvp * vec4<f32>(v.position, 1.0);
    out.uv = v.uv;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    // Like the particle shader: clamp the product to the f16 range and
    // select NaN components to 0 instead of storing inf/NaN into the target.
    let product = textureSample(src_tex, src_sampler, in.uv) * u.color;
    let rgb_clamped = clamp(product.rgb, vec3<f32>(TP_BLEND_SRC_MIN), vec3<f32>(TP_BLEND_SRC_MAX));
    let rgb = select(vec3<f32>(0.0), rgb_clamped, product.rgb == product.rgb);
    // Output clamp: the fragment result itself (pre-blend) is bounded too,
    // per blend mode (`blend_bounded_wgsl`).
    let rgb_out = clamp(rgb, vec3<f32>(TP_BLEND_OUT_MIN), vec3<f32>(TP_BLEND_OUT_MAX));
    let a = select(clamp(product.a, 0.0, 1.0), 0.0, product.a != product.a);
    return vec4<f32>(rgb_out, a);
}

// Non-separable HSL helpers for blend modes 26-29, mirroring the
// GLSL `TpBlend*` helpers in common_blending.h exactly.
fn tp_blend_lum(c: vec3<f32>) -> f32 { return dot(c, vec3<f32>(0.3, 0.59, 0.11)); }
fn tp_blend_clip_color(c_in: vec3<f32>) -> vec3<f32> {
    var c = c_in;
    let l = tp_blend_lum(c);
    let n = min(min(c.x, c.y), c.z);
    let x = max(max(c.x, c.y), c.z);
    if n < 0.0 { c = l + (c - vec3<f32>(l)) * l / max(l - n, 1e-6); }
    if x > 1.0 { c = l + (c - vec3<f32>(l)) * (1.0 - l) / max(x - l, 1e-6); }
    return c;
}
fn tp_blend_set_lum(c: vec3<f32>, l: f32) -> vec3<f32> {
    return tp_blend_clip_color(c + vec3<f32>(l - tp_blend_lum(c)));
}
fn tp_blend_sat(c: vec3<f32>) -> f32 {
    return max(max(c.x, c.y), c.z) - min(min(c.x, c.y), c.z);
}
fn tp_blend_set_sat(c: vec3<f32>, s: f32) -> vec3<f32> {
    let n = min(min(c.x, c.y), c.z);
    let x = max(max(c.x, c.y), c.z);
    if x > n { return (c - vec3<f32>(n)) * s / (x - n); }
    return vec3<f32>(0.0);
}

@fragment
fn fs_layer_color(in: VsOut) -> @location(0) vec4<f32> {
    // `u.color` carries only the blend mode here (x component), so the
    // layer tint rides the dedicated `tint` uniform and multiplies the
    // source before the blend maths (identity for untinted layers).
    let src = textureSample(src_tex, src_sampler, in.uv) * u.tint;
    let dst = textureLoad(scene_backdrop, vec2<i32>(in.position.xy), 0);
    // NaN alpha is fully transparent (clamp alone propagates NaN).
    let alpha = select(clamp(src.a, 0.0, 1.0), 0.0, src.a != src.a);
    // Sanitise the backdrop before any blend maths: a non-finite HDR
    // backdrop pixel (inf/NaN in the half-float scene) would poison every
    // mode branch and the final mix even at alpha 0.
    let b_clamped = clamp(dst.rgb, vec3<f32>(-65504.0), vec3<f32>(65504.0));
    let b = select(vec3<f32>(0.0), b_clamped, dst.rgb == dst.rgb);
    // The source layer colour is sanitised exactly like the backdrop: an
    // inf/NaN source pixel would otherwise poison every blend mode (and a
    // huge finite source overflows the f16 store on the modes below).
    let l_clamped = clamp(src.rgb, vec3<f32>(-65504.0), vec3<f32>(65504.0));
    let l = select(vec3<f32>(0.0), l_clamped, src.rgb == src.rgb);
    let mode = i32(u.color.x + 0.5);
    var rgb = l;
    switch mode {
        case 1: { rgb = min(b, l); }
        // Darker Color (WE imageblending enum): the WHOLE colour with
        // the lesser total luminance wins — not case 1's per-channel
        // min, which mixes channels from both colours into a third
        // colour neither input had.
        case 5: { rgb = select(l, b, dot(b, vec3<f32>(0.3, 0.59, 0.11)) <= dot(l, vec3<f32>(0.3, 0.59, 0.11))); }
        case 2: { rgb = b * l; }
        case 3: { rgb = select(1.0 - min(vec3(1.0), (1.0 - clamp(b, vec3(0.0), vec3(1.0))) / l), l, l <= vec3(0.0)); }
        case 4: { rgb = max(b + l - 1.0, vec3(0.0)); }
        case 20: { rgb = max(b - l, vec3(0.0)); }
        // Reflect (21): b*b/(1-l) capped at 1 (l >= 1 keeps l).
        case 21: { rgb = mix(min(b * b / max(vec3<f32>(1.0) - l, vec3<f32>(1e-4)), vec3<f32>(1.0)), l, step(vec3<f32>(1.0), l)); }
        // Glow (22): reflect with operands swapped.
        case 22: { rgb = mix(min(l * l / max(vec3<f32>(1.0) - b, vec3<f32>(1e-4)), vec3<f32>(1.0)), b, step(vec3<f32>(1.0), b)); }
        // Phoenix (23).
        case 23: { rgb = min(b, l) - max(b, l) + vec3<f32>(1.0); }
        // Average (24).
        case 24: { rgb = (b + l) * 0.5; }
        // Negation (25).
        case 25: { rgb = vec3<f32>(1.0) - abs(vec3<f32>(1.0) - b - l); }
        // Hue (26) / Saturation (27): non-separable HSL modes.
        case 26: { rgb = tp_blend_set_lum(tp_blend_set_sat(l, tp_blend_sat(b)), tp_blend_lum(b)); }
        case 27: { rgb = tp_blend_set_lum(tp_blend_set_sat(b, tp_blend_sat(l)), tp_blend_lum(b)); }
        // Colour (28).
        case 28: { rgb = tp_blend_set_lum(l, tp_blend_lum(b)); }
        // Luminosity (29).
        case 29: { rgb = tp_blend_set_lum(b, tp_blend_lum(l)); }
        // Tint (30): the colour multiplies the image (white = no change).
        case 30: { rgb = b * l; }
        case 6: { rgb = max(b, l); }
        // Lighter Color: the whole colour with the greater total
        // luminance wins (mirrors Darker Color case 5).
        case 10: { rgb = select(l, b, dot(b, vec3<f32>(0.3, 0.59, 0.11)) >= dot(l, vec3<f32>(0.3, 0.59, 0.11))); }
        case 7: { rgb = b + l - b * l; }
        case 8: { rgb = select(min(vec3(1.0), b / max(1.0 - l, vec3(1e-4))), l, l >= vec3(1.0)); }
        case 9: { rgb = min(b + l, vec3<f32>(1.0)); }
        case 11: { rgb = mix(2.0 * b * l, 1.0 - 2.0 * (1.0 - b) * (1.0 - l), step(vec3(0.5), b)); }
        case 12: {
            let low = b - (1.0 - 2.0 * l) * b * (1.0 - b);
            let high = b + (2.0 * l - 1.0) * (sqrt(max(b, vec3(0.0))) - b);
            rgb = mix(low, high, step(vec3(0.5), l));
        }
        case 13: { rgb = mix(2.0 * b * l, 1.0 - 2.0 * (1.0 - b) * (1.0 - l), step(vec3(0.5), l)); }
        // Vivid Light (14): l < 0.5 colour-burns at 2l, else colour-dodges
        // at 2(l-0.5): GLSL BlendVividLight per channel, guards included.
        case 14: {
            let bc = clamp(b, vec3<f32>(0.0), vec3<f32>(1.0));
            let burn_x = 2.0 * l;
            let burn = select(max(vec3<f32>(1.0) - (vec3<f32>(1.0) - bc) / burn_x, vec3<f32>(0.0)), burn_x, burn_x <= vec3<f32>(0.0));
            let dodge_x = 2.0 * (l - vec3<f32>(0.5));
            let dodge = select(min(b / max(vec3<f32>(1.0) - dodge_x, vec3<f32>(1e-4)), vec3<f32>(1.0)), dodge_x, dodge_x >= vec3<f32>(1.0));
            rgb = mix(burn, dodge, step(vec3<f32>(0.5), l));
        }
        // Linear Light (15): l < 0.5 subtracts at 2l, else adds at 2(l-0.5).
        case 15: { rgb = mix(max(b + 2.0 * l - vec3<f32>(1.0), vec3<f32>(0.0)), min(b + 2.0 * l - vec3<f32>(1.0), vec3<f32>(1.0)), step(vec3<f32>(0.5), l)); }
        // Pin Light (16): l < 0.5 darkens at 2l, else lightens at 2(l-0.5).
        case 16: { rgb = mix(min(b, 2.0 * l), max(b, 2.0 * (l - vec3<f32>(0.5))), step(vec3<f32>(0.5), l)); }
        // Hard Mix (17): vivid light thresholded to 0/1 per channel.
        case 17: {
            let bc = clamp(b, vec3<f32>(0.0), vec3<f32>(1.0));
            let burn_x = 2.0 * l;
            let burn = select(max(vec3<f32>(1.0) - (vec3<f32>(1.0) - bc) / burn_x, vec3<f32>(0.0)), burn_x, burn_x <= vec3<f32>(0.0));
            let dodge_x = 2.0 * (l - vec3<f32>(0.5));
            let dodge = select(min(b / max(vec3<f32>(1.0) - dodge_x, vec3<f32>(1e-4)), vec3<f32>(1.0)), dodge_x, dodge_x >= vec3<f32>(1.0));
            let vivid = mix(burn, dodge, step(vec3<f32>(0.5), l));
            rgb = step(vec3<f32>(0.5), vivid);
        }
        case 18: { rgb = abs(b - l); }
        case 19: { rgb = b + l - 2.0 * b * l; }
        case 31: { rgb = b + l; }
        default: {}
    }
    // Saturate branch results to the f16 range: soft-light / burn / overlay
    // (and the other arithmetic modes) on HDR backdrops overflow f32
    // intermediates (e.g. burn's division by ~0, overlay's 2*b*l) and would
    // store infinity into the half-float scene target.
    let rgb_clamped = clamp(rgb, vec3<f32>(-65504.0), vec3<f32>(65504.0));
    let rgb_safe = select(vec3<f32>(0.0), rgb_clamped, rgb == rgb);
    let dst_a = select(clamp(dst.a, 0.0, 1.0), 0.0, dst.a != dst.a);
    // Half-range output clamp (the additive destination invariant, see
    // `blend_bounded_wgsl`): this pipeline *replaces* the destination
    // (Normal blend), so an unclamped mix here wrote up to ±65504 and a
    // following additive particle/model/composite draw (src ≤32752) summed
    // past the f16 range in the blend unit. The blend maths above stays
    // full-range; only the stored result is clamped to ±32752 (with the
    // backdrop pass-through at alpha 0 clamped the same way — the same
    // documented trade-off particle/model writes already make).
    let mixed = mix(b, rgb_safe, alpha);
    let out_clamped = clamp(mixed, vec3<f32>(-32752.0), vec3<f32>(32752.0));
    let out_rgb = select(vec3<f32>(0.0), out_clamped, mixed == mixed);
    return vec4(out_rgb, dst_a);
}
"#;

/// Refracting sprite particle shader (`REFRACT` combo of `genericparticle`).
pub const SCENE_PARTICLE_REFRACT_WGSL: &str = include_str!("particle_refract.wgsl");

/// Sprite particle shader for the 68-byte [`SpriteParticleVertex`] layout.
pub const SCENE_PARTICLE_WGSL: &str = r#"
struct SimpleUniforms {
    mvp: mat4x4<f32>,
    color: vec4<f32>,
};
@group(0) @binding(0) var<uniform> u: SimpleUniforms;
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var src_sampler: sampler;
// Source/output-clamp bounds for `fs_main`, rewritten per blend mode by
// `blend_bounded_wgsl` (see `ensure_particle_pipeline`).
const TP_BLEND_SRC_MIN: f32 = -65504.0;
const TP_BLEND_SRC_MAX: f32 = 65504.0;
const TP_BLEND_OUT_MIN: f32 = -65504.0;
const TP_BLEND_OUT_MAX: f32 = 65504.0;

struct VsIn {
    @location(0) position: vec3<f32>,
    @location(1) texcoord_rot_size: vec4<f32>,
    @location(2) color: vec4<f32>,
    @location(3) velocity_life: vec4<f32>,
    @location(4) rotation_xy: vec2<f32>,
};
struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
};

@vertex
fn vs_main(v: VsIn) -> VsOut {
    let uv = v.texcoord_rot_size.xy;
    let half_size = v.texcoord_rot_size.w;
    let corner = vec2<f32>(uv.x - 0.5, 0.5 - uv.y) * 2.0 * half_size;
    let c = cos(v.texcoord_rot_size.z);
    let s = sin(v.texcoord_rot_size.z);
    let rotated = vec2<f32>(corner.x * c - corner.y * s, corner.x * s + corner.y * c);
    var out: VsOut;
    out.position = u.mvp * vec4<f32>(v.position + vec3<f32>(rotated, 0.0), 1.0);
    // `rotation_xy` carries the sampling uv (a sprite-sheet frame remaps it); `uv` only places
    // the quad corner.
    out.uv = v.rotation_xy;
    // Clamp the vertex colour product here (NaN -> 0): an overflowing
    // product written into the varying interpolates inf/NaN across the
    // whole quad before the fragment stage ever runs.
    let product = v.color * u.color;
    let clamped = clamp(product, vec4<f32>(-65504.0), vec4<f32>(65504.0));
    out.color = select(vec4<f32>(0.0), clamped, product == product);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    // Clamp the colour product to the f16 range: a huge per-particle colour
    // otherwise multiplies to infinity in the HDR target. Alpha is a
    // coverage factor here (as in the model shader): clamp it to [0, 1]
    // with NaN treated as fully transparent instead of blending NaN.
    let product = textureSample(src_tex, src_sampler, in.uv) * in.color;
    let rgb = clamp(product.rgb, vec3<f32>(TP_BLEND_SRC_MIN), vec3<f32>(TP_BLEND_SRC_MAX));
    let a = select(clamp(product.a, 0.0, 1.0), 0.0, product.a != product.a);
    // Output clamp: the fragment result itself (pre-blend) is bounded too,
    // per blend mode (`blend_bounded_wgsl`).
    let rgb_out = clamp(
        select(rgb, vec3<f32>(0.0), product.rgb != product.rgb),
        vec3<f32>(TP_BLEND_OUT_MIN),
        vec3<f32>(TP_BLEND_OUT_MAX),
    );
    return vec4<f32>(rgb_out, a);
}
"#;

/// Bounded source clamp for the hardware-blended pipelines (additive /
/// multiply / screen): the blend unit computes `src*dst`-style products
/// and sums with no saturation, so a source already clamped to the full
/// f16 range can still overflow the half-float target in the blend
/// (`65504 * 65504`, `src + dst`). Without reading the destination (a
/// feedback hazard — compare the bloom snapshot in `bloom.wgsl`) the
/// source range is pre-clamped so the blend stays in range:
/// multiply `[-1, 1]` and screen `[0, 1]` bound their results by the
/// destination magnitude; additive keeps half-range headroom (`±32752`).
/// Particle and composite pipelines apply this rewrite for *every* blend
/// mode — including normal/translucent, which also clamp to `±32752` —
/// and model pipelines use the same half-range variant. Both the source
/// AND the fragment output are clamped in-shader (`TP_BLEND_SRC_*` /
/// `TP_BLEND_OUT_*`), so every *pre-blend* contribution is ≤32752.
/// What that does and does not guarantee, precisely:
/// - Replace (normal) writes store the clamped output: ≤32752 truly.
/// - Translucent writes are a convex mix (`src·a + dst·(1−a)`, a∈[0,1]
///   in these shaders) of two ≤32752 values: ≤32752 while the
///   destination already satisfies the bound.
/// - `fs_layer_color` (which computes its result in-shader) and the
///   custom-effect wrapper in `compile_we_shader_pair` clamp their
///   RESULT to ±32752 the same way.
/// - HARDWARE additive/multiply results are computed in the blend unit
///   AFTER the fragment stage, so no fragment clamp can bound the
///   stored result: repeated additive draws accumulate
///   (`dst + src·a`, src ≤32752) and can pass 32752, up to f16 overflow
///   after enough accumulation over a bright destination. Bounding
///   that would require reading the destination per draw (a feedback
///   hazard for in-pass accumulation), so it remains a residual risk:
///   an additive draw over a destination already above the half range
///   (from earlier additive accumulation, custom multiply passes, or
///   the bloom pass) can overflow to infinity in the f16 target. The
///   final scene blit is itself source/output-clamped, so infinity
///   does not reach the display, but it can enter the HDR scene and
///   bloom before that. Tradeoff: HDR highlights above 32752 written
///   by replace/translucent draws are clipped at write time.
/// Per-blend-mode fragment source clamp bounds (the hardware blend
/// unit computes `src*dst`/`src + dst`-style terms with no
/// saturation): multiply `[-1, 1]` and screen `[0, 1]` bound their
/// results by the destination magnitude, additive keeps half-range
/// headroom, normal/translucent store/mix within `±32752`. Shared by
/// [`blend_bounded_wgsl`] and the custom-WE-shader wrapper in
/// `compile_we_shader_pair` (which takes the bounds per pass).
fn blend_src_bounds(blend: BlendMode) -> (f32, f32) {
    match blend {
        BlendMode::Additive => (-32752.0f32, 32752.0f32),
        BlendMode::Multiply => (-1.0, 1.0),
        BlendMode::Screen => (0.0, 1.0),
        BlendMode::Normal | BlendMode::Translucent => (-32752.0f32, 32752.0f32),
    }
}

pub fn blend_bounded_wgsl(base: &str, blend: BlendMode) -> String {
    let (min, max) = blend_src_bounds(blend);
    let (out_min, out_max) = match blend {
        BlendMode::Additive | BlendMode::Normal | BlendMode::Translucent => {
            (-32752.0f32, 32752.0f32)
        }
        // Multiply/screen fragment outputs are already ≤1 in magnitude
        // via the source clamp; the output bound only needs to not bite.
        BlendMode::Multiply | BlendMode::Screen => (-65504.0f32, 65504.0f32),
    };
    base.replace(
        "const TP_BLEND_SRC_MIN: f32 = -65504.0;",
        &format!("const TP_BLEND_SRC_MIN: f32 = {min};"),
    )
    .replace(
        "const TP_BLEND_SRC_MAX: f32 = 65504.0;",
        &format!("const TP_BLEND_SRC_MAX: f32 = {max};"),
    )
    .replace(
        "const TP_BLEND_OUT_MIN: f32 = -65504.0;",
        &format!("const TP_BLEND_OUT_MIN: f32 = {out_min};"),
    )
    .replace(
        "const TP_BLEND_OUT_MAX: f32 = 65504.0;",
        &format!("const TP_BLEND_OUT_MAX: f32 = {out_max};"),
    )
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct SimpleUniforms {
    mvp: [f32; 16],
    color: [f32; 4],
    /// Source multiplier for the composite module's `fs_layer_color`
    /// (identity except where a tint must ride alongside the blend-mode
    /// `color`); the other simple WGSL modules ignore the trailing
    /// field, and their bindings simply carry the extra bytes.
    tint: [f32; 4],
}

impl SimpleUniforms {
    fn new(mvp: Mat4, color: Vec4) -> Self {
        Self {
            mvp: mvp.to_cols_array(),
            color: color.to_array(),
            tint: Vec4::ONE.to_array(),
        }
    }

    fn new_with_tint(mvp: Mat4, color: Vec4, tint: Vec4) -> Self {
        Self {
            mvp: mvp.to_cols_array(),
            color: color.to_array(),
            tint: tint.to_array(),
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct BloomUniforms {
    texel_size: [f32; 2],
    strength: f32,
    threshold: f32,
}

// ------------------------------------------------------------------------------------------
// GPU state
// ------------------------------------------------------------------------------------------

/// Per-frame inputs for [`SceneRenderer::render`].
#[derive(Debug, Clone, Copy)]
pub struct FrameUniformInputs {
    pub time: f32,
    /// `[0,1]` on the monitor.
    pub pointer: Vec2,
    /// `[left, right]` 64-band spectrum.
    pub audio_64: [[f32; 64]; 2],
    /// Local UTC offset in seconds for `g_Daytime` (the local—not UTC—
    /// fraction of day): a host with a platform clock passes its local
    /// offset here; `None` (or a non-finite value) falls back to the
    /// system local timezone via `chrono::Local`, mirroring the
    /// timeline wall-clock fallback.
    pub local_offset_secs: Option<f32>,
}

impl Default for FrameUniformInputs {
    fn default() -> Self {
        Self {
            time: 0.0,
            pointer: Vec2::splat(0.5),
            audio_64: [[0.0; 64]; 2],
            local_offset_secs: None,
        }
    }
}

/// Format of uploaded assets and per-layer effect FBOs.
pub const FBO_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
/// Format of the scene accumulation target, `_rt_FullFrameBuffer` and bloom targets. Half-float
/// so bright (HDR) values survive until bloom; the final blit converts to the output format.
pub const HDR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

struct GpuTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    /// Stable identity of `texture` for the model depth cache, assigned
    /// once at creation (never reused, survives the struct moving).
    depth_identity: usize,
}

struct GpuTexture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    resolution: Vec4,
    uv_scale: [f32; 2],
    tex_format: Option<TexFormat>,
    sprite: Option<std::sync::Arc<SpriteSheet>>,
    /// `.tex` header flag `ClampUVs`: sample with ClampToEdge instead of Repeat.
    clamp_uvs: bool,
}

struct SimpleDraw {
    uniform: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

/// Sane per-pass uniform-block budget (bytes): a reflected block past
/// the device's `max_uniform_buffer_binding_size` (or past this budget)
/// is rejected before any GPU/CPU allocation for it.
const MAX_SCENE_UNIFORM_BLOCK_SIZE: usize = 1 << 20;

/// Scratch buffers and the last uploaded bytes of one pass's uniform block.
#[derive(Default)]
struct UniformUpload {
    /// Bytes currently in the GPU buffer (empty until the first upload).
    last: Vec<u8>,
    bytes: Vec<u8>,
    floats: Vec<f32>,
    /// Script-driven constants last mapped, and what they were mapped from.
    live_src: HashMap<String, Value>,
    live_mapped: HashMap<String, Vec<f32>>,
}

/// Remaps script-driven constants into `mapped` when `live` differs from `src`. Returns
/// whether it remapped (so an unchanged frame allocates nothing).
fn refresh_live_constants(
    src: &mut HashMap<String, Value>,
    mapped: &mut HashMap<String, Vec<f32>>,
    base: &HashMap<String, Value>,
    metadata: &[UniformCommentMetadata],
    live: &HashMap<String, Value>,
) -> bool {
    if src == live {
        return false;
    }
    let mut raw = base.clone();
    raw.extend(live.iter().map(|(k, v)| (k.clone(), v.clone())));
    *mapped = map_material_constants(metadata, &raw);
    *src = live.clone();
    true
}

/// Cache key of a compiled WE pass pipeline: shader, sorted combos,
/// bound texture slots, tex0 format (debug spelling), target format
/// and blend — everything that determines the preprocessed sources,
/// compiled modules and pipeline of one pass (per-pass bind groups
/// and uniform buffers stay per-instance).
type WePassCacheKey = (
    String,
    Vec<(String, i32)>,
    [bool; 8],
    String,
    wgpu::TextureFormat,
    BlendMode,
    // FNV-1a hash of the two stage files' current VFS contents: without
    // it a shader edited on disk (same path/combos) kept hitting the
    // stale compiled pipeline for the whole session.
    u64,
);

/// A compiled WE pass pipeline shared by every pass with the same
/// [`WePassCacheKey`] (like the composite/particle pipeline caches):
/// previously `build_we_pass` re-preprocessed, re-translated through
/// naga and re-created the modules+pipeline for every pass.
struct CachedWePipeline {
    pipeline: Arc<wgpu::RenderPipeline>,
    tex_layout: Arc<wgpu::BindGroupLayout>,
    uniform_fields: Vec<ReflectedUniformField>,
    uniform_size: usize,
    slots: Vec<u32>,
    metadata: Vec<UniformCommentMetadata>,
    pixel_space: bool,
}

struct GpuPass {
    pipeline: Arc<wgpu::RenderPipeline>,
    uniform_buffer: wgpu::Buffer,
    upload: std::sync::Mutex<UniformUpload>,
    uniform_bind_group: wgpu::BindGroup,
    texture_bind_group: wgpu::BindGroup,
    uniform_fields: Vec<ReflectedUniformField>,
    uniform_size: usize,
    constants: HashMap<String, Vec<f32>>,
    /// Reflected uniform metadata and the unmapped material constants, kept so scripted
    /// `constantshadervalues` can re-map a live value each frame.
    metadata: Vec<UniformCommentMetadata>,
    raw_constants: HashMap<String, Value>,
    resolutions: [Vec4; 8],
    sprite: Option<std::sync::Arc<SpriteSheet>>,
    target: RenderTargetId,
    effect_index: usize,
    pass_index: usize,
    /// The vertex shader forwards `a_Position` to a varying and projects it with
    /// `g_ModelViewProjectionMatrix`, so it expects layer-space pixel positions.
    pixel_space: bool,
    /// Logical / allocated size of the pass's target; not 1 when `budget_fbo` shrank it.
    texel_scale: Vec2,
    /// Reflected texture slots bound in `texture_bind_group` (texture
    /// binding `slot`, sampler at `slot + WE_SAMPLER_BINDING_OFFSET`):
    /// retained so a live layer-size resize can rebuild the bind group
    /// against recreated targets without re-reading the shader.
    texture_slots: Vec<u32>,
}

enum GpuStep {
    DrawBase,
    Pass(Option<Box<GpuPass>>),
    Copy {
        draw: SimpleDraw,
        /// Where the copy reads from, checked at draw time: a copy whose source
        /// target was never allocated (budget) must be skipped, not white-filled
        /// from the fallback binding `target_binding` built the draw with.
        source: RenderTargetId,
        target: RenderTargetId,
    },
    Composite {
        draw: SimpleDraw,
        blending: BlendMode,
        source: RenderTargetId,
    },
}

struct GpuPuppet {
    skeleton: std::sync::Arc<PuppetSkeleton>,
    /// Model-space vertices (layer-local, y up).
    vertices: std::sync::Arc<Vec<MdlPuppetVertex>>,
    vertex_buffer: wgpu::Buffer,
    index_buffer: std::sync::Arc<wgpu::Buffer>,
    index_count: u32,
    /// Hash of the pose inputs (clips, blend, rate, time) last skinned and uploaded.
    pose_hash: Option<u64>,
    /// Reused CPU vertex scratch (no per-frame allocation).
    scratch: Vec<LayerVertex>,
}

/// Static puppet data shared per path (skeleton, rest vertices, index buffer): every
/// layer of the same puppet re-uploaded them all before. The posed vertex buffer stays
/// per-instance (poses differ per layer).
struct CachedPuppet {
    skeleton: std::sync::Arc<PuppetSkeleton>,
    vertices: std::sync::Arc<Vec<MdlPuppetVertex>>,
    index_buffer: std::sync::Arc<wgpu::Buffer>,
    index_count: u32,
}

/// Whether a base shader stage is one of the bundled `genericimage*` shaders, which sample
/// `g_Texture0` once and multiply it by the layer tint (linear, so the draw size does not change
/// the result).
fn is_stock_tint_shader(src: &str) -> bool {
    src.trim_start()
        .starts_with("// TruongPaper clean-room base shader for image layers")
}

/// Provenance-checked stock test for the direct-draw bypass: the first-line
/// comment alone is *not* trusted, because package shaders resolve through
/// the wallpaper loose-file/`scene.pkg`/`gifscene.pkg` layers *before* the
/// trusted core/bundled/builtin layers — a crafted package shader copying
/// that comment line would otherwise earn the size-independent draw and
/// diverge from the FBO path. The bypass requires the path to resolve from
/// a trusted layer: no untrusted layer carries it, and the VFS bytes equal
/// the bytes read directly from the trusted core/bundled roots (in VFS
/// priority order) or the in-memory builtin table.
fn is_bundled_stock_shader(vfs: &WeVirtualFileSystem, path: &str) -> bool {
    let Ok(rel) = WeVirtualFileSystem::sanitize_virtual_path(path) else {
        return false;
    };
    if vfs.wallpaper_dir.join(&rel).is_file() {
        return false;
    }
    if vfs
        .scene_pkg
        .as_ref()
        .is_some_and(|pkg| pkg.read_entry(&rel).is_some())
        || vfs
            .gifscene_pkg
            .as_ref()
            .is_some_and(|pkg| pkg.read_entry(&rel).is_some())
    {
        return false;
    }
    let Ok(bytes) = vfs.read_bytes(path) else {
        return false;
    };
    if !is_stock_tint_shader(&String::from_utf8_lossy(&bytes)) {
        return false;
    }
    for root in [Some(&vfs.core_assets_dir), vfs.bundled_assets_dir.as_ref()]
        .into_iter()
        .flatten()
    {
        if let Ok(trusted) = std::fs::read(root.join(&rel)) {
            return trusted == bytes;
        }
    }
    let folded_rel = fold_case(&rel);
    vfs.builtin_virtual_files
        .iter()
        .find(|(k, _)| fold_case(k) == folded_rel)
        .is_some_and(|(_, trusted)| *trusted == bytes.as_slice())
}

/// The composite blend of a plan that is only `DrawBase` into FBO A followed by `Composite` of
/// FBO A (no effect pass, no copy, no full-frame binding).
fn plain_image_blend(plan: &EffectChainPlan) -> Option<BlendMode> {
    match plan.steps.as_slice() {
        [EffectStep::DrawBase {
            into: RenderTargetId::FboA,
        }, EffectStep::Composite {
            source: RenderTargetId::FboA,
            blending,
        }] if !plan.uses_full_frame_buffer => Some(*blending),
        _ => None,
    }
}

/// Whether a composition layer's base must be the scene copy. Simulated over the
/// *whole* chain, not just the first consuming step: a pass binding a chain
/// buffer (`FboA`/`FboB`/`Named`/`FullFrame`) that no earlier step has written
/// reads the `DrawBase` output, so the base must be the scene copy. That covers
/// the later-pass trap the first-step check missed: a first pass reading a
/// `LayerOutput` in slot 0 but writing a *non-swapping* named target leaves
/// `current` at `FboA`, so a later pass's default slot 0 (`FboA`, inserted by the
/// plan builder) reads the never-written base. Chain targets an earlier pass
/// actually wrote are intermediates and do not force the scene base.
fn composition_samples_scene(plan: &EffectChainPlan) -> bool {
    use std::collections::HashSet;
    // Chain targets written so far (DrawBase's FboA is the placeholder base, not
    // a definition).
    let mut defined: HashSet<RenderTargetId> = HashSet::new();
    // Ping-pong `current` for passes with no explicit slot-0 binding (manually
    // built plans may omit it; builder-made plans always insert slot 0).
    let mut current = RenderTargetId::FboA;
    let consumes_undefined_base =
        |defined: &HashSet<RenderTargetId>, id: &RenderTargetId| -> bool {
            matches!(
                id,
                RenderTargetId::FboA
                    | RenderTargetId::FboB
                    | RenderTargetId::Named { .. }
                    | RenderTargetId::FullFrame
            ) && !defined.contains(id)
        };
    for step in &plan.steps {
        match step {
            EffectStep::DrawBase { .. } => continue,
            EffectStep::Copy {
                source,
                target,
                swap,
                ..
            } => {
                if consumes_undefined_base(&defined, source) {
                    return true;
                }
                defined.insert(target.clone());
                // Only a swapping copy advances the ping-pong current
                // (mirrors the plan builder/twin simulation): advancing
                // on any copy target misclassified hand-built plans.
                if *swap {
                    current = target.clone();
                }
            }
            EffectStep::Pass(p) => {
                let mut consumed: Vec<&RenderTargetId> = p
                    .textures
                    .values()
                    .filter_map(|b| match b {
                        TextureBinding::Target(id) => Some(id),
                        TextureBinding::Asset(_) => None,
                    })
                    .collect();
                if !p.textures.contains_key(&0) {
                    consumed.push(&current);
                }
                if consumed
                    .iter()
                    .any(|id| consumes_undefined_base(&defined, id))
                {
                    return true;
                }
                defined.insert(p.target.clone());
                if p.swaps {
                    current = p.target.clone();
                }
            }
            // A bare composite consumes the DrawBase output directly.
            EffectStep::Composite { source, .. } => {
                return consumes_undefined_base(&defined, source);
            }
        }
    }
    false
}

/// Whether any step of `plan` writes, reads or samples the target `id`. Targets nothing uses
/// (typically FBO B of a layer without effects) are not allocated.
fn plan_uses_target(plan: &EffectChainPlan, id: &RenderTargetId) -> bool {
    plan.steps.iter().any(|step| match step {
        EffectStep::DrawBase { into } => into == id,
        EffectStep::Pass(p) => {
            &p.target == id
                || p.textures
                    .values()
                    .any(|b| matches!(b, TextureBinding::Target(t) if t == id))
        }
        EffectStep::Copy { source, target, .. } => source == id || target == id,
        EffectStep::Composite { source, .. } => source == id,
    }) || {
        // A pass that failed to compile falls back to a copy from the other ping-pong buffer.
        matches!(id, RenderTargetId::FboA | RenderTargetId::FboB)
            && plan
                .steps
                .iter()
                .any(|s| matches!(s, EffectStep::Pass(p) if p.swaps))
    }
}

struct GpuEffectLayer {
    plan: EffectChainPlan,
    targets: HashMap<RenderTargetId, GpuTarget>,
    base: Option<GpuPass>,
    base_copy: Option<SimpleDraw>,
    steps: Vec<GpuStep>,
    base_quad: wgpu::Buffer,
    effect_quad: wgpu::Buffer,
    puppet: Option<GpuPuppet>,
    is_composition: bool,
    samples_scene: bool,
    /// The image base pass binds `_rt_FullFrameBuffer` (a texture_paths slot), which
    /// the plan's `uses_full_frame_buffer` (effect passes only) does not see.
    base_uses_full_frame: bool,
    /// Shader-comment `default` textures for the base pass's EMPTY
    /// slots (`(slot, raw default name)`, resolved at load from the
    /// base material's shader like effect passes): retained so a live
    /// rebind re-resolves the same defaults instead of reverting those
    /// slots to white. Empty = no authored texture at that slot.
    base_default_slots: Vec<(u32, String)>,
    fullscreen: bool,
    /// A plain image layer (no effect passes) drawn straight into the destination with this
    /// blend, instead of through FBO A and a composite pass. No FBO is allocated for it.
    direct: Option<BlendMode>,
    /// A retry-populated output ended the load-time direct fallback,
    /// but the base pass is still the load-time direct pipeline
    /// (HDR format + direct blend baked in): `direct` stays set
    /// until `rebind_effect_layer` rebuilds the base pass for FboA
    /// (or confirms there is no shader base to rebuild), so draws
    /// never run the direct pipeline into the FBO target.
    direct_base_pending: bool,
    /// Composition layers with child layers: the children render into this group target
    /// (layer-local space) instead of the scene, and it is the layer's base image.
    group: Option<GpuGroup>,
    /// Precomputed at load (after groups are built): any descendant
    /// member binds `_rt_FullFrameBuffer`, samples the scene, or is a
    /// full-frame particle set — the group-entry scene snapshot must
    /// be refreshed before this layer draws.
    members_need_full_frame: bool,
    /// Layer size the plan FBOs/quads were baked at (mirrors
    /// `plan.width`/`plan.height`): compared per frame against the live
    /// `transform.size` so a size change rebuilds them instead of being
    /// ignored until reload.
    baked_size: (u32, u32),
    /// Whether this layer's output was REFERENCED at load (so a layer
    /// output target was desired): tracked because a load-time budget
    /// failure leaves no `layer_outputs` entry to key the refresh
    /// rebuild off — the desire must survive so a later shrink that
    /// frees budget can retry the allocation (see
    /// `refresh_effect_layer_size`).
    output_desired: bool,
    /// Set by `refresh_effect_layer_size` when a previously-missing
    /// (budget-failed) target/output allocation retries successfully:
    /// gates the degraded-step rebuild in `rebind_effect_layer` so a
    /// plain rebind never recompiles passes that failed for other
    /// reasons. Consumed (cleared) by that rebuild.
    targets_retried: bool,
}

/// Render group of a composition layer (Wallpaper Engine composition layers render their
/// children into themselves, so the layer's effects apply to the whole group).
struct GpuGroup {
    target: GpuTarget,
    /// Draws the group target as the layer's base image.
    base: SimpleDraw,
    /// `copybackground`: draws the scene behind the layer into the group before the children.
    backdrop: Option<SimpleDraw>,
    /// Layer indices of the group's direct members, in draw order.
    members: Vec<usize>,
}

/// One draw set of a particle layer: every system (parent and children) sharing a material.
struct GpuParticleSet {
    draw: SimpleDraw,
    vertex_buffer: wgpu::Buffer,
    index_buffer: wgpu::Buffer,
    capacity: usize,
    blending: BlendMode,
    /// Indices written by the last `update`.
    index_count: u32,
    /// Sprite sets use the fixed quad pattern, written once at load; only ropes upload indices.
    rope: bool,
    /// Set for `REFRACT` materials: the sprite shows the scene behind it.
    refract: Option<GpuRefract>,
    /// Colour slot 0 binds `_rt_FullFrameBuffer` (bound at load): the
    /// plain draw path must refresh the full-frame copy before
    /// drawing (only the refract path used to), or it samples a
    /// blank/stale frame.
    binds_full_frame: bool,
    /// Colour-slot sources recorded at load (`tex_path` asset / `_rt_`
    /// slot kind), so the draw bind group can be rebuilt against fresh
    /// views when a referenced layer output is replaced on a resize.
    tex_path: Option<String>,
    slot0_rt_kind: Option<RtSlotKind>,
    /// Colour slot 0 declared an `_rt_` render target (recognised or
    /// not): an unrecognised one binds transparent black on rebind,
    /// never the soft dot.
    slot0_is_rt: bool,
}

/// Normal map and strength of a refracting particle material.
struct GpuRefract {
    /// Normal map, scene copy and strength; built once at load. `None` when the normal map is
    /// missing (nothing to draw).
    group: Option<wgpu::BindGroup>,
    /// Refract-params uniform buffer (strength + per-draw destination
    /// dims, rewritten each refract draw for the actual target).
    params: Option<wgpu::Buffer>,
    /// `REFRACT` amount (`rp.amount.x`).
    amount: f32,
    /// Normal-map sources recorded at load (asset path / `_rt_` slot
    /// kind), for rebuilding `group` after a layer-output replacement.
    normal_path: Option<String>,
    normal_rt_kind: Option<RtSlotKind>,
}

/// A solid layer: the quad is built at load and rewritten only if the layer size changes.
struct GpuSolid {
    draw: SimpleDraw,
    quad: wgpu::Buffer,
    size: std::sync::Mutex<Vec2>,
}

/// Index pattern `[0,1,2,0,2,3] + 4i` of `quads` sprite quads (`quads * 4` must fit in `u16`).
/// Counts past 16384 quads (65536 vertices) clamp instead of wrapping
/// the u16 base index (`(q * 4) as u16` at quad 16384 wraps to 0 and
/// draws garbage triangles from vertex 0).
fn sprite_quad_indices(quads: usize) -> Vec<u16> {
    let quads = quads.min(16384);
    let mut out = Vec::with_capacity(quads * 6);
    for q in 0..quads {
        let b = (q * 4) as u16;
        out.extend_from_slice(&[b, b + 1, b + 2, b, b + 2, b + 3]);
    }
    out
}

/// `ui_editor_properties_refract_amount` of a material pass (the stock default is 0.05).
/// Goes through [`json_value_floats`] so string (`"0.5"`), bound
/// (`{"value": …}` / user-bound) and array forms read like every other
/// material constant instead of only plain JSON numbers.
fn refract_amount(constants: &HashMap<String, Value>) -> f32 {
    constants
        .get("ui_editor_properties_refract_amount")
        .and_then(json_value_floats)
        .and_then(|mut v| {
            if v.is_empty() {
                None
            } else {
                Some(v.remove(0))
            }
        })
        .filter(|v| v.is_finite())
        .unwrap_or(0.05)
}

struct GpuParticles {
    /// Draw order: the system first, then its children.
    sets: Vec<GpuParticleSet>,
    /// Index of each set's plan entry in `plan`, parallel to `sets`.
    set_plan: Vec<usize>,
    plan: Vec<DrawSetPlan>,
    /// Sprite sheet of each plan entry's texture.
    sheets: Vec<Option<std::sync::Arc<SpriteSheet>>>,
    /// Per-frame geometry scratch, parallel to `plan` (keeps its capacity between frames).
    geo: Vec<SetGeometry>,
}

/// Aggregate bytes (CPU cache + GPU texture) all text layers of one
/// loaded scene may hold together: a quarter of the scene FBO budget.
/// Each layer's cache alone may retain 64 MiB before this existed,
/// so N text layers held ~64 MiB × N of
/// CPU bitmaps plus a same-sized GPU texture each, charged against
/// nothing. Over the cap a text update fails soft: the previous
/// bitmap (or the 1×1 transparent placeholder) stays on screen.
const MAX_SCENE_TEXT_BYTES: u64 = MAX_FBO_BYTES / 4;

/// Bytes one text layer currently holds against
/// [`MAX_SCENE_TEXT_BYTES`]: retained CPU cache plus its GPU texture.
fn text_layer_bytes(t: &GpuText) -> u64 {
    t.cache.total_bytes().saturating_add(
        u64::from(t.tex_w)
            .saturating_mul(u64::from(t.tex_h))
            .saturating_mul(4),
    )
}

/// A rasterized text layer: the bitmap is rebuilt only when the string or style changes.
struct GpuText {
    font: Arc<FontVec>,
    cache: TextCache,
    draw: SimpleDraw,
    quad: wgpu::Buffer,
    /// Current GPU bitmap texture extent (1×1 placeholder until the
    /// first in-budget upload), for aggregate text-byte accounting.
    tex_w: u32,
    tex_h: u32,
    /// Size of the quad in layer units (the layer size, or the bitmap size for auto-sized text).
    quad_size: Vec2,
    /// Offset of the quad center from the layer center (a box grown for long text).
    quad_offset: Vec2,
    /// Inputs of the last `update_text`; an identical call is a no-op (no allocation).
    last_input: Option<(String, TextStyle, Vec2)>,
    /// Keeps the bitmap texture alive for `draw`.
    _texture: wgpu::Texture,
}

enum GpuLayer {
    Model(Box<GpuModel>),
    Text(Box<GpuText>),
    Effects(Box<GpuEffectLayer>),
    Solid(Box<GpuSolid>),
    Particles(Box<GpuParticles>),
}

struct GpuBloom {
    targets: HashMap<&'static str, GpuTarget>,
    passes: Vec<(BloomPassPlan, wgpu::Buffer, wgpu::BindGroup)>,
    pipelines: HashMap<BloomStage, wgpu::RenderPipeline>,
}

/// Executes [`EffectChainPlan`]s, particles and bloom for a [`SceneGraph`].
pub struct SceneRenderer {
    target_format: wgpu::TextureFormat,
    scene: GpuTarget,
    full_frame: GpuTarget,
    /// True when `scene` has changed since the last copy into `full_frame` this frame.
    full_frame_stale: std::sync::atomic::AtomicBool,
    /// Plain image layers drawn straight into the destination (the
    /// direct-draw bypass, no FBO round trip) during the last
    /// [`Self::render`]: reset at render entry, incremented by
    /// `draw_direct`. Distinguishes the direct path from the FBO path
    /// for A/B verification (identical pixels alone cannot).
    direct_draw_count: std::sync::atomic::AtomicUsize,
    simple_layout: wgpu::BindGroupLayout,
    ubo_layout: wgpu::BindGroupLayout,
    color_blend_layout: wgpu::BindGroupLayout,
    color_blend_pipeline: wgpu::RenderPipeline,
    color_blend_backdrop: wgpu::BindGroup,
    bloom_module: wgpu::ShaderModule,
    composite_pipelines: HashMap<(wgpu::TextureFormat, BlendMode), wgpu::RenderPipeline>,
    particle_pipelines: HashMap<BlendMode, wgpu::RenderPipeline>,
    /// Compiled WE pass pipelines by [`WePassCacheKey`], shared across
    /// passes/layers (and loads) with identical shader+combos+slots.
    /// Interior mutability: `build_we_pass` keeps its `&self` receiver
    /// because callers pass slot bindings borrowed from `self`.
    we_pass_pipelines: std::cell::RefCell<HashMap<WePassCacheKey, CachedWePipeline>>,
    /// Refracting-particle bind layout (normal map, scene copy, strength) and pipeline.
    particle_refract: Option<(wgpu::BindGroupLayout, wgpu::RenderPipeline)>,
    clamp_sampler: wgpu::Sampler,
    repeat_sampler: wgpu::Sampler,
    white: GpuTexture,
    /// Fallback for textures that are named but missing or unreadable (Wallpaper Engine draws
    /// nothing for them; white made big solid boxes, e.g. 2983846453).
    transparent: GpuTexture,
    soft_particle: wgpu::TextureView,
    fullscreen_quad: wgpu::Buffer,
    quad_indices: wgpu::Buffer,
    textures: HashMap<String, GpuTexture>,
    /// Embedded MP4 `.tex` paths -> placeholder texture size.
    video_textures: HashMap<String, (u32, u32)>,
    /// CPU-decoded `.tex` assets handed in by [`SceneRenderer::load_with_decoded`]; consumed by
    /// `ensure_texture`.
    predecoded: HashMap<String, Result<TexDecode, String>>,
    /// Paths `ensure_texture` was asked for since the last load started; `reload` drops the rest.
    used_textures: std::collections::HashSet<String>,
    /// Paths whose decode/upload already failed (or blew the texture budget) during this
    /// load, with the reason. Without this negative cache every layer naming the same bad
    /// texture re-decoded it from disk on the render thread.
    failed_textures: HashMap<String, String>,
    /// Remounted VFS retained from the last load, for rebuilding
    /// degraded effect steps (`Pass(None)` / passthrough copies) when
    /// a budget-failed target allocation retries successfully on a
    /// live resize — `render` has no VFS handle, and `build_we_pass`
    /// needs one to read shader sources. Remounted from the load
    /// VFS's public dirs (bundled dir carried over); rebuild failures
    /// fail soft to the degraded step.
    shader_vfs: Option<Box<WeVirtualFileSystem>>,
    layers: Vec<Option<GpuLayer>>,
    /// Composition layer whose group each layer draws into (`None` = the scene).
    group_owner: Vec<Option<usize>>,
    layer_outputs: HashMap<i32, GpuTarget>,
    /// Scaled layer-output copy draws keyed by (layer index, layer id,
    /// source size, output size): rebuilt on load/resize instead of
    /// allocating a fresh uniform buffer + bind group per frame.
    /// Interior mutability: the render paths keep `&self` receivers.
    scaled_copy_draws: std::cell::RefCell<
        HashMap<(usize, RenderTargetId, (u32, u32), (u32, u32)), std::sync::Arc<SimpleDraw>>,
    >,
    bloom: Option<GpuBloom>,
    blit: SimpleDraw,
    model3d: Option<ModelResources>,
    last_pointer: Vec2,
    diagnostics: DiagnosticsLog,
    /// Bytes of render targets this scene may still allocate.
    fbo_bytes_left: u64,
    /// Live model extra-depth charges already deducted from
    /// `fbo_bytes_left` by [`Self::sync_model_depth_charges`]: the
    /// model allocates those depth targets lazily inside its own draw
    /// path, so the renderer folds the delta into its aggregate budget
    /// before any further allocation reads it.
    model_depth_live_synced: u64,
    /// Bytes of particle vertex/index buffers this scene may still allocate
    /// (charged per draw set at load, so the aggregate is bounded).
    particle_buffer_bytes_left: u64,
    /// Static puppet data by path (see `CachedPuppet`); cleared on every load with the
    /// buffer budget it was charged against.
    puppet_cache: HashMap<String, std::sync::Arc<CachedPuppet>>,
}

fn block_on<F: Future>(device: &wgpu::Device, fut: F) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
        let _ = device.poll(wgpu::Maintain::Wait);
        std::thread::yield_now();
    }
}

/// Runs `f` inside a validation error scope.
fn with_validation<T>(device: &wgpu::Device, f: impl FnOnce() -> T) -> Result<T, String> {
    device.push_error_scope(wgpu::ErrorFilter::Validation);
    let out = f();
    match block_on(device, device.pop_error_scope()) {
        Some(err) => Err(err.to_string()),
        None => Ok(out),
    }
}

/// Most pixels in one render target (about 6300 x 6300).
const MAX_TARGET_PIXELS: u64 = 40_000_000;
/// Bytes all render targets of one loaded scene may take together.
const MAX_FBO_BYTES: u64 = 1024 * 1024 * 1024;

/// Scales `(w, h)` down, keeping the aspect ratio, until both sides fit `max_dim` and the
/// area fits `max_pixels`. Never returns a zero side.
fn fit_extent(w: u32, h: u32, max_dim: u32, max_pixels: u64) -> (u32, u32) {
    let (w, h) = (w.max(1), h.max(1));
    let mut scale = 1.0f64;
    let max_dim = max_dim.max(1);
    scale = scale
        .min(max_dim as f64 / w as f64)
        .min(max_dim as f64 / h as f64);
    let px = w as f64 * h as f64 * scale * scale;
    if px > max_pixels as f64 {
        scale *= (max_pixels as f64 / px).sqrt();
    }
    if scale >= 1.0 {
        return (w, h);
    }
    let fw = ((w as f64 * scale).floor() as u32).clamp(1, max_dim);
    let fh = ((h as f64 * scale).floor() as u32).clamp(1, max_dim);
    (fw, fh)
}

/// Factor by which texels of an FBO allocated at `actual` are larger than at `logical` size.
fn shrink_ratio(logical: (u32, u32), actual: (u32, u32)) -> Vec2 {
    Vec2::new(
        logical.0.max(1) as f32 / actual.0.max(1) as f32,
        logical.1.max(1) as f32 / actual.1.max(1) as f32,
    )
}

/// Bytes per pixel of the scene and full-frame targets.
fn scene_target_bpp() -> u64 {
    u64::from(HDR_FORMAT.block_copy_size(None).unwrap_or(8))
}

/// Scene size in pixels, clamped to what the device and the pixel budget allow.
fn clamp_scene_size(device: &wgpu::Device, size: Vec2) -> (u32, u32) {
    let px = |v: f32| {
        if v.is_finite() {
            v.round().clamp(1.0, 1.0e6) as u32
        } else {
            1
        }
    };
    fit_extent(
        px(size.x),
        px(size.y),
        device.limits().max_texture_dimension_2d,
        MAX_TARGET_PIXELS,
    )
}

fn create_target(
    device: &wgpu::Device,
    label: &str,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> GpuTarget {
    let (width, height) = fit_extent(
        width,
        height,
        device.limits().max_texture_dimension_2d,
        MAX_TARGET_PIXELS,
    );
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    static NEXT_DEPTH_IDENTITY: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(1);
    let depth_identity = NEXT_DEPTH_IDENTITY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    GpuTarget {
        texture,
        view,
        width,
        height,
        format,
        depth_identity,
    }
}

fn upload_rgba(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    label: &str,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> (wgpu::Texture, wgpu::TextureView) {
    upload_texture(device, queue, label, width, height, FBO_FORMAT, rgba)
}

fn upload_rgba_sized(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    label: &str,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> ((wgpu::Texture, wgpu::TextureView), (u32, u32)) {
    upload_texture_sized(device, queue, label, width, height, FBO_FORMAT, rgba)
}

fn upload_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    label: &str,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    rgba: &[u8],
) -> (wgpu::Texture, wgpu::TextureView) {
    upload_texture_sized(device, queue, label, width, height, format, rgba).0
}

/// Like [`upload_texture`] but also returns the uploaded `(width, height)`, so
/// callers can keep texture metadata (resolution/uv_scale) in sync with what was
/// actually uploaded instead of the original (possibly larger) source size.
#[allow(clippy::too_many_arguments)]
fn upload_texture_sized(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    label: &str,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    rgba: &[u8],
) -> ((wgpu::Texture, wgpu::TextureView), (u32, u32)) {
    // Clamp to the device limit like `create_target`: a native texture larger than
    // `max_texture_dimension_2d` fails validation outright. Unlike `create_target`
    // there is no extra 40MP cap here — the scene texture byte budget already
    // bounds decoded textures, and cropping a texture to 40MP while keeping its
    // original resolution metadata mismatches every UV lookup. The write below
    // copies only the top-left region out of the caller's full-size buffer.
    let src_width = width;
    let (width, height) = fit_extent(
        width,
        height,
        device.limits().max_texture_dimension_2d,
        u64::MAX,
    );
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        wgpu::ImageCopyTexture {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        rgba,
        wgpu::ImageDataLayout {
            offset: 0,
            bytes_per_row: Some(4 * src_width),
            rows_per_image: Some(height),
        },
        size,
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    ((texture, view), (width, height))
}

/// Adjusts decoded resolution metadata to the size actually uploaded (which the
/// device-limit clamp may have shrunk): `xy` becomes the uploaded size and the
/// visible `zw` clamps down to it, keeping `uv_scale` consistent.
fn uploaded_resolution(resolution: Vec4, uploaded: (u32, u32)) -> (Vec4, [f32; 2]) {
    let (w, h) = (uploaded.0.max(1) as f32, uploaded.1.max(1) as f32);
    let visible_w = if resolution.z.is_finite() && resolution.z > 0.0 {
        resolution.z.min(w)
    } else {
        w
    };
    let visible_h = if resolution.w.is_finite() && resolution.w > 0.0 {
        resolution.w.min(h)
    } else {
        h
    };
    let adjusted = Vec4::new(w, h, visible_w, visible_h);
    (adjusted, [visible_w / w, visible_h / h])
}

/// `images[0][0]` of a `.tex` decoded to RGBA8.
pub struct DecodedTex {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    resolution: Vec4,
    uv_scale: [f32; 2],
    format: TexFormat,
    sprite: Option<std::sync::Arc<SpriteSheet>>,
    clamp_uvs: bool,
}

/// Result of decoding a `.tex` asset.
pub enum TexDecode {
    Image(DecodedTex),
    /// `FIF_MP4` texture: frames come from a platform decoder at runtime
    /// ([`SceneRenderer::upload_video_frame`]); `width`/`height` size the placeholder texture.
    EmbeddedVideo {
        width: u32,
        height: u32,
        resolution: Vec4,
    },
}

/// `.tex` assets decoded to CPU buffers without a GPU device; see [`predecode_textures`].
#[derive(Default)]
pub struct PredecodedTextures {
    map: HashMap<String, Result<TexDecode, String>>,
}

impl PredecodedTextures {
    /// The decoded result recorded for `path`, when predecode covered
    /// it (the scene texture paths from `scene_texture_paths`).
    pub fn get(&self, path: &str) -> Option<&Result<TexDecode, String>> {
        self.map.get(path)
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Texture paths `SceneRenderer::load` will request for image, composition and particle layers
/// (model and puppet textures are decoded on demand at load time).
fn scene_texture_paths(vfs: &WeVirtualFileSystem, graph: &SceneGraph) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut add = |p: &str| {
        if !p.trim().is_empty() && !p.starts_with("_rt_") && seen.insert(p.to_string()) {
            out.push(p.to_string());
        }
    };
    for layer in &graph.layers {
        match &layer.kind {
            SceneLayerKind::Image {
                texture_paths,
                material,
                ..
            } => {
                for p in texture_paths.iter().flatten() {
                    add(p);
                }
                // Base-pass shader-comment defaults for empty slots are
                // sampled textures too: predecode/retain them with the
                // authored slots.
                for (_, name) in
                    SceneRenderer::base_default_slots(vfs, texture_paths, material.as_ref())
                {
                    let raw = name.trim();
                    if !raw.starts_with("_rt_") {
                        add(&material_texture_path(raw));
                    }
                }
            }
            SceneLayerKind::Particle { spec, .. } => {
                for entry in plan_draw_sets(spec) {
                    let Some(pass) = vfs
                        .read_string(&entry.material)
                        .ok()
                        .and_then(|s| MaterialFile::from_json_str(&s).ok())
                        .and_then(|m| m.passes.into_iter().next())
                    else {
                        continue;
                    };
                    for slot in [0usize, 1] {
                        // Slot 1 is only used by REFRACT particles; others never load it.
                        if slot == 1 && pass.combos.get("REFRACT").copied().unwrap_or(0) == 0 {
                            continue;
                        }
                        if let Some(Some(t)) = pass.textures.get(slot) {
                            // Whitespace-only slots are no texture (the
                            // model-path filter): they must not become a
                            // bogus `materials/.tex` predecode entry.
                            // `_rt_` slots are render targets, not
                            // assets: skip them by their raw name (the
                            // `add` guard only sees the mangled
                            // `materials/_rt_*.tex` path otherwise).
                            if !t.trim().is_empty()
                                && rt_slot_kind(t, layer.id).is_none()
                                && !t.trim().starts_with("_rt_")
                            {
                                add(&material_texture_path(t));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if matches!(
            layer.kind,
            SceneLayerKind::Image { .. } | SceneLayerKind::Composition { .. }
        ) {
            let plan = EffectChainPlan::build(vfs, layer, &graph.user_props);
            for pass in plan.passes() {
                for b in pass.textures.values() {
                    if let TextureBinding::Asset(p) = b {
                        add(p);
                    }
                }
            }
        }
    }
    out
}

/// Header-only dimensions of a `.tex`: fixed header fields plus the first
/// mipmap's dimensions and payload offset, mirroring `parse_tex`'s layout
/// march without touching (let alone decompressing) any payload. `None` when
/// the header is malformed.
struct TexHeaderDims {
    texture_width: i32,
    texture_height: i32,
    image_width: i32,
    image_height: i32,
    mip_width: i32,
    mip_height: i32,
    is_mp4: bool,
    /// First mip's LZ4 decompressed length (0 when uncompressed/absent).
    decompressed_len: i32,
    /// Summed per-mip decoded-size estimate over every image/mip header marched
    /// (0 when the march could not read past the first mip).
    mip_total_bytes: u64,
    /// Dimensions parsed (bounded, header-only) from the embedded payload
    /// itself — the container image's IHDR/SOF/WebP header or an MP4 track's
    /// `tkhd` size — which can disagree with every `.tex` header field.
    payload_width: i32,
    payload_height: i32,
    /// Total uncompressed payload bytes over every marched mip: the LZ4
    /// decompressed length where compressed, else the stored byte count.
    payload_total_bytes: u64,
    /// Summed decoded-size estimates probed from *every* image's first
    /// payload container header (native bytes-per-pixel per image, see
    /// `tex_payload_native_estimate`). Mip header dims are
    /// untrusted (they can understate the container), and probing only the
    /// first image's payload missed later images entirely.
    payload_estimate_bytes: u64,
    /// Worst-case `AtlasPacker` buffer for a multi-image GIF sprite
    /// sheet (0 unless the header flags a GIF with more than one
    /// image): the packer buffer coexists with the part being decoded
    /// and is not covered by any per-image estimate above.
    atlas_packed_bytes: u64,
    /// RGBA bytes of the largest probed payload image (`pw*ph*4`, max
    /// over every image, not just the first): atlas packing decodes one
    /// part at a time (native buffer + its RGBA result live together),
    /// so a large later part's RGBA must be charged even when the
    /// first image is tiny — the `payload_width/height` fields only
    /// carry the first image's dims.
    payload_max_area_bytes: u64,
    /// Largest reserved capacity of a wide-retry (256 MiB head) probe
    /// buffer: the retry allocation itself (LZ4 head capacity, charged
    /// at the bytes actually reserved) coexists with the file bytes
    /// during the estimate and was previously uncounted.
    probe_wide_capacity_bytes: u64,
}

/// Bounded head read for payload header probes (JPEG SOF scans, PNG IHDR,
/// MP4 `tkhd` search) and for the LZ4 first-payload sniff: headers can sit
/// behind megabytes of container preamble (EXIF/app segments, `free`
/// boxes), so an 8 MiB cap missed large payloads entirely. The bound is a
/// *memory* bound, not a search bound: the probe slices the first N bytes
/// of the already-loaded payload (no copy for uncompressed payloads) and
/// the LZ4 sniff decompresses into at most this many bytes.
const PROBE_HEAD_BYTES: usize = 64 * 1024 * 1024;

/// Wider *search* bound for container headers when the first head found
/// none (dims lie: a JPEG SOF behind >64 MiB of EXIF/app segments, an MP4
/// `moov` deep in the file). Slicing the already-loaded payload costs no
/// allocation, so uncompressed probes may scan this far; LZ4 payloads are
/// still decompressed into at most [`PROBE_HEAD_BYTES`] and charged the
/// worst case instead when the header is not in that prefix (see the
/// probe loop in `parse_tex_header_dims_with_cancel`).
const PROBE_SCAN_BYTES: usize = 256 * 1024 * 1024;

/// Images probed per `.tex`, mirroring the real parser's cap
/// (`MAX_TEX_IMAGES` in truongpaper-we-formats): probing every marched
/// image let a crafted header make the estimator decompress thousands of
/// payload heads the decoder would reject anyway.
const MAX_PROBE_IMAGES: i32 = 64;

/// Decodes only the first `cap` bytes of an LZ4 *block* stream. Sequences
/// decode strictly in order, so a header probe never needs the whole
/// payload: an LZ4 payload decompressing past [`PROBE_HEAD_BYTES`] used to
/// skip the probe entirely (`tex_first_payload` returned `None`), losing
/// the container dims and misreading TEXB0003 FIF35 (MP4-vs-WebP) payloads
/// over the bound. Stops at `cap` output bytes (truncating the final
/// literal/match copy) or at the first corrupt/truncated sequence after a
/// non-empty prefix — the decoded prefix is still a valid header probe.
fn lz4_block_head(payload: &[u8], cap: usize) -> Option<Vec<u8>> {
    if cap == 0 || payload.is_empty() {
        return None;
    }
    let mut out: Vec<u8> = Vec::with_capacity(cap);
    let mut inp = 0usize;
    let read_ext_len = |inp: &mut usize, base: usize| -> Option<usize> {
        let mut len = base;
        loop {
            let b = *payload.get(*inp)?;
            *inp += 1;
            len += b as usize;
            if b != 255 {
                return Some(len);
            }
        }
    };
    'sequences: while inp < payload.len() && out.len() < cap {
        let token = payload[inp];
        inp += 1;
        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            match read_ext_len(&mut inp, lit_len) {
                Some(v) => lit_len = v,
                None => break 'sequences,
            }
        }
        let lit_take = lit_len
            .min(payload.len().saturating_sub(inp))
            .min(cap - out.len());
        out.extend_from_slice(&payload[inp..inp + lit_take]);
        inp += lit_len;
        if inp > payload.len() || out.len() >= cap {
            break 'sequences;
        }
        if inp >= payload.len() {
            break 'sequences;
        }
        let Some(offset_bytes) = payload.get(inp..inp + 2) else {
            break 'sequences;
        };
        let offset = u16::from_le_bytes([offset_bytes[0], offset_bytes[1]]) as usize;
        inp += 2;
        if offset == 0 || offset > out.len() {
            break 'sequences;
        }
        let mut match_len = (token & 0x0f) as usize;
        if match_len == 15 {
            match read_ext_len(&mut inp, match_len) {
                Some(v) => match_len = v,
                None => break 'sequences,
            }
        }
        match_len += 4;
        for _ in 0..match_len {
            if out.len() >= cap {
                break 'sequences;
            }
            let idx = out.len() - offset;
            let b = out[idx];
            out.push(b);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// First-mip payload bytes for header sniffing. An LZ4-compressed payload is
/// decompressed first (bounded: never allocates more than
/// [`PROBE_HEAD_BYTES`] for a header peek) — sniffing the compressed bytes
/// read garbage and routed LZ4 MP4s to the image path (and vice versa).
/// Payloads decompressing past the bound still probe their head via
/// [`lz4_block_head`]. `None` when the payload is out of range.
fn tex_first_payload<'a>(
    bytes: &'a [u8],
    payload_pos: usize,
    byte_count: i32,
    lz4: bool,
    decompressed_len: i32,
) -> Option<std::borrow::Cow<'a, [u8]>> {
    tex_first_payload_with_head(
        bytes,
        payload_pos,
        byte_count,
        lz4,
        decompressed_len,
        PROBE_HEAD_BYTES,
    )
}

fn tex_first_payload_with_head<'a>(
    bytes: &'a [u8],
    payload_pos: usize,
    byte_count: i32,
    lz4: bool,
    decompressed_len: i32,
    head_cap: usize,
) -> Option<std::borrow::Cow<'a, [u8]>> {
    if byte_count < 0 {
        return None;
    }
    let payload = bytes.get(payload_pos..payload_pos.saturating_add(byte_count as usize))?;
    if lz4 {
        if decompressed_len <= 0 {
            return None;
        }
        if decompressed_len as usize > head_cap {
            // Over the full-decompress bound: decode only the head — the
            // container header (PNG IHDR, JPEG SOF, MP4 `ftyp`/`moov`) is
            // what the probe reads, and it lives in the prefix.
            return lz4_block_head(payload, head_cap).map(std::borrow::Cow::Owned);
        }
        lz4_flex::block::decompress(payload, decompressed_len as usize)
            .ok()
            .map(std::borrow::Cow::Owned)
    } else {
        Some(std::borrow::Cow::Borrowed(payload))
    }
}

/// Whether a first-mip payload is an MP4 (`ftyp` at offset 4).
fn tex_payload_is_mp4(payload: &[u8]) -> bool {
    // A RIFF container (WebP/WAV) whose size field happens to read
    // `ftyp` at offset 4 is not an MP4: routing it to `mp4_track_dims`
    // yielded `(0, 0)` and bypassed the 512 MiB reservation charged to
    // each of the four predecode workers (twin fix in binary.rs).
    payload.get(4..8) == Some(b"ftyp".as_slice()) && payload.get(..4) != Some(b"RIFF".as_slice())
}

fn mp4_word_at(buf: &[u8], at: usize) -> Option<u32> {
    buf.get(at..at + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// Box header at `pos` within `end` of `buf`: `(box_end, type, payload_start)`.
fn mp4_read_box(buf: &[u8], pos: usize, end: usize) -> Option<(usize, [u8; 4], usize)> {
    if pos + 8 > end {
        return None;
    }
    let size32 = mp4_word_at(buf, pos)?;
    let ty = [
        buf.get(pos + 4)?,
        buf.get(pos + 5)?,
        buf.get(pos + 6)?,
        buf.get(pos + 7)?,
    ];
    // buf indexing above is bounds-checked by the get()s (ty is [u8;4] of refs copied below).
    let ty = [*ty[0], *ty[1], *ty[2], *ty[3]];
    let (box_end, payload) = if size32 == 1 {
        if pos + 16 > end {
            return None;
        }
        let hi = mp4_word_at(buf, pos + 8)? as u64;
        let lo = mp4_word_at(buf, pos + 12)? as u64;
        let large = (hi << 32) | lo;
        if large < 16 || large > (end - pos) as u64 {
            return None;
        }
        (pos + large as usize, pos + 16)
    } else if size32 == 0 {
        (end, pos + 8)
    } else {
        let size = size32 as usize;
        if size < 8 || size > end - pos {
            return None;
        }
        (pos + size, pos + 8)
    };
    Some((box_end, ty, payload))
}

fn mp4_tkhd_at(buf: &[u8], box_start: usize, box_end: usize) -> Option<(i32, i32)> {
    if box_end < box_start + 16 || box_end - 8 < box_start {
        return None;
    }
    let w = (mp4_word_at(buf, box_end - 8)? >> 16) as i32;
    let h = (mp4_word_at(buf, box_end - 4)? >> 16) as i32;
    (w > 0 && h > 0).then_some((w, h))
}

/// Count-based cap on top-level boxes marched by the MP4 dimension
/// walks: a buffer of minimum 8-byte boxes over a whole-file/head scan
/// window otherwise iterates tens of millions of times in the
/// estimator probe (on the render thread, ignoring cancellation).
/// Hitting the cap is charged worst-case dims (the unseen remainder
/// could contain any track size), not a partial best.
const MP4_MAX_TOP_LEVEL_BOXES: usize = 100_000;

/// Largest-area `tkhd` linked through a top-level `moov`/`trak` structure
/// in `buf` (the structural walk `mp4_track_dims` applies to its head
/// scan, parameterised over the buffer so whole-file and tail windows
/// can run the same trust rule). `None` when no linked track dims exist.
fn mp4_structural_dims(buf: &[u8]) -> Option<(i32, i32)> {
    const MAX_MOOV_RANGES: usize = 32;
    const MAX_TOP_LEVEL_BOXES: usize = MP4_MAX_TOP_LEVEL_BOXES;
    let mut moov_ranges: Vec<(usize, usize)> = Vec::new();
    let mut moov_overflow = false;
    let mut top_level_capped = false;
    {
        let mut pos = 0usize;
        let mut boxes_seen = 0usize;
        while let Some((box_end, ty, payload)) = mp4_read_box(buf, pos, buf.len()) {
            boxes_seen += 1;
            if boxes_seen > MAX_TOP_LEVEL_BOXES {
                top_level_capped = true;
                break;
            }
            if &ty == b"moov" {
                if moov_ranges.len() >= MAX_MOOV_RANGES {
                    moov_overflow = true;
                    break;
                }
                moov_ranges.push((payload, box_end));
            }
            if box_end <= pos {
                break;
            }
            pos = box_end;
        }
    }
    if top_level_capped {
        return Some((16384, 16384));
    }
    if moov_overflow {
        // Same worst-case charging as the other caps: clearing the
        // ranges silently fell through to partial/fallback results.
        return Some((16384, 16384));
    }
    let (mut best, mut area) = ((0i32, 0i32), 0u64);
    let mut visited = 0usize;
    let mut stack: Vec<(usize, usize, bool, usize)> = moov_ranges
        .into_iter()
        .map(|(a, b)| (a, b, false, 0))
        .collect();
    while let Some((start, end, in_trak, depth)) = stack.pop() {
        if depth > 6 {
            continue;
        }
        let mut pos = start;
        while let Some((box_end, ty, payload)) = mp4_read_box(buf, pos, end) {
            visited += 1;
            if visited > 10_000 {
                break;
            }
            if &ty == b"tkhd" && in_trak {
                if let Some((w, h)) = mp4_tkhd_at(buf, pos, box_end) {
                    let a = w as u64 * h as u64;
                    if a > area {
                        area = a;
                        best = (w.min(16384), h.min(16384));
                    }
                }
            } else if matches!(
                &ty,
                b"moov"
                    | b"trak"
                    | b"mdia"
                    | b"minf"
                    | b"stbl"
                    | b"edts"
                    | b"udta"
                    | b"sinf"
                    | b"schi"
                    | b"mvex"
                    | b"moof"
                    | b"traf"
            ) {
                stack.push((payload, box_end, in_trak || &ty == b"trak", depth + 1));
            }
            if box_end <= pos {
                break;
            }
            pos = box_end;
        }
        if visited > 10_000 {
            break;
        }
    }
    // Inner-walk cap hit: the unvisited remainder could hold any track
    // size, so charge worst-case dims instead of the partial best.
    if visited > 10_000 {
        return Some((16384, 16384));
    }
    (area > 0).then_some(best)
}

/// Largest `trak`/`tkhd` dims of each structurally parsed `moov` box in a
/// tail window, preferring the LAST linked `moov` (the real EOF header):
/// a fabricated `tkhd` byte pattern inside `mdat` data in the same window
/// must not win merely for appearing first.
fn mp4_tail_linked_dims(tail: &[u8]) -> Option<(i32, i32)> {
    // Occurrence/iteration caps, mirroring `mp4_structural_dims`: the tail
    // window is 64 MiB of mostly `mdat` bytes, and a crafted window of
    // repeated `moov` patterns (each with a plausible size word) otherwise
    // re-walks child boxes per occurrence — quadratic estimator CPU.
    // Hitting a cap charges worst-case dims (the unseen remainder could
    // hold any track size), exactly like the structural walk's caps.
    const MAX_TAIL_MOOV_OCCURRENCES: usize = 1024;
    const MAX_TAIL_VISITED: usize = 10_000;
    let mut linked: Option<(i32, i32)> = None;
    let mut from = 0usize;
    let mut occurrences = 0usize;
    let mut visited = 0usize;
    while from + 4 <= tail.len() {
        let Some(rel) = tail[from..]
            .windows(4)
            .position(|w| w == b"moov".as_slice())
        else {
            break;
        };
        occurrences += 1;
        if occurrences > MAX_TAIL_MOOV_OCCURRENCES {
            return Some((16384, 16384));
        }
        let idx = from + rel;
        from = idx + 4;
        if idx < 4 {
            continue;
        }
        let box_start = idx - 4;
        let Some((box_end, ty, payload)) = mp4_read_box(tail, box_start, tail.len()) else {
            continue;
        };
        if &ty != b"moov" {
            continue;
        }
        let (mut best, mut area) = ((0i32, 0i32), 0u64);
        let mut pos = payload;
        while let Some((child_end, child_ty, child_payload)) = mp4_read_box(tail, pos, box_end) {
            visited += 1;
            if visited > MAX_TAIL_VISITED {
                return Some((16384, 16384));
            }
            if &child_ty == b"trak" {
                let mut tpos = child_payload;
                while let Some((tk_end, tk_ty, _)) = mp4_read_box(tail, tpos, child_end) {
                    visited += 1;
                    if visited > MAX_TAIL_VISITED {
                        return Some((16384, 16384));
                    }
                    if &tk_ty == b"tkhd" {
                        if let Some((w, h)) = mp4_tkhd_at(tail, tpos, tk_end) {
                            if w <= 16384 && h <= 16384 {
                                let a = w as u64 * h as u64;
                                if a > area {
                                    area = a;
                                    best = (w, h);
                                }
                            }
                        }
                    }
                    if tk_end <= tpos {
                        break;
                    }
                    tpos = tk_end;
                }
            }
            if child_end <= pos {
                break;
            }
            pos = child_end;
        }
        if area > 0 {
            linked = Some(best);
        }
    }
    linked
}

/// Largest track dimensions from MP4 `tkhd` boxes in the bounded head of the
/// payload (width/height are the box's trailing 16.16 fixed-point fields).
/// `(0, 0)` when no usable `tkhd` is found.
///
/// A byte scan for `tkhd` anywhere (the old probe) also matches the four
/// bytes inside `mdat` video data, where a preceding size field and trailing
/// words can fabricate a huge track and win the largest-area pick. The
/// structural parse below therefore walks top-level boxes and only trusts
/// `tkhd` boxes inside a `moov`/`trak` when a `moov` is present in the head;
/// the byte scan remains as a fallback for truncated/faststart-less files,
/// returning the *first* plausible candidate (box fits the scanned length,
/// dimensions sane) rather than the largest fabrication.
fn mp4_track_dims(data: &[u8]) -> (i32, i32) {
    let scan = &data[..data.len().min(PROBE_SCAN_BYTES)];
    let word = |at: usize| -> Option<u32> {
        scan.get(at..at + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    // Box header at `pos` within `end`: (box_end, type, payload_start).
    // Handles 64-bit large sizes and size-0 (to parent end) boxes.
    let read_box = |pos: usize, end: usize| -> Option<(usize, [u8; 4], usize)> {
        if pos + 8 > end {
            return None;
        }
        let size32 = word(pos)?;
        let ty = [scan[pos + 4], scan[pos + 5], scan[pos + 6], scan[pos + 7]];
        let (box_end, payload) = if size32 == 1 {
            if pos + 16 > end {
                return None;
            }
            let hi = word(pos + 8)? as u64;
            let lo = word(pos + 12)? as u64;
            let large = (hi << 32) | lo;
            if large < 16 || large > (end - pos) as u64 {
                return None;
            }
            (pos + large as usize, pos + 16)
        } else if size32 == 0 {
            (end, pos + 8)
        } else {
            let size = size32 as usize;
            if size < 8 || size > end - pos {
                return None;
            }
            (pos + size, pos + 8)
        };
        Some((box_end, ty, payload))
    };
    let tkhd_dims = |box_start: usize, box_end: usize| -> Option<(i32, i32)> {
        if box_end < box_start + 16 || box_end - 8 < box_start {
            return None;
        }
        let w = (word(box_end - 8)? >> 16) as i32;
        let h = (word(box_end - 4)? >> 16) as i32;
        (w > 0 && h > 0).then_some((w, h))
    };
    // Whole-file structural walk when the payload fits twice the head
    // scan window: the top-level walk jumps over `mdat` by box size, so
    // an EOF `moov` is found (and trusted over any in-`mdat` fabrication)
    // without scanning the media bytes.
    if data.len() > PROBE_SCAN_BYTES && data.len() <= 2 * PROBE_SCAN_BYTES {
        if let Some(best) = mp4_structural_dims(data) {
            return best;
        }
    }
    // Structural walk: top-level boxes, then `moov` (and nested containers)
    // looking for `tkhd` as a direct `trak` descendant. Bounded depth/count.
    let (mut best, mut area) = ((0i32, 0i32), 0u64);
    // Bounded collection: a crafted head of minimum-size boxes could push
    // millions of `moov` ranges (8+ bytes of Vec each) before the walk
    // above ever started. Past the cap the structural walk is abandoned
    // entirely (`moov_ranges` cleared) and the byte-scan fallback below
    // decides, exactly as for a file with no top-level `moov`.
    const MAX_MOOV_RANGES: usize = 32;
    let mut moov_ranges: Vec<(usize, usize)> = Vec::new();
    let mut moov_overflow = false;
    {
        let mut pos = 0usize;
        let mut boxes_seen = 0usize;
        while let Some((box_end, ty, payload)) = read_box(pos, scan.len()) {
            boxes_seen += 1;
            if boxes_seen > MP4_MAX_TOP_LEVEL_BOXES {
                // Same cap as `mp4_structural_dims`: the unseen
                // remainder could contain any track size, so charge
                // worst-case dims instead of marching ~33M minimum-size
                // boxes over the head window on the render thread.
                return (16384, 16384);
            }
            if &ty == b"moov" {
                if moov_ranges.len() >= MAX_MOOV_RANGES {
                    moov_overflow = true;
                    break;
                }
                moov_ranges.push((payload, box_end));
            }
            if box_end <= pos {
                break;
            }
            pos = box_end;
        }
    }
    if moov_overflow {
        // Same worst-case charging as the walk caps: abandoning the
        // ranges to the byte-scan fallback returned a partial
        // first-plausible dims for a crafted multi-moov head.
        return (16384, 16384);
    }
    let mut visited = 0usize;
    let mut stack: Vec<(usize, usize, bool, usize)> = moov_ranges
        .into_iter()
        .map(|(a, b)| (a, b, false, 0))
        .collect();
    while let Some((start, end, in_trak, depth)) = stack.pop() {
        if depth > 6 {
            continue;
        }
        let mut pos = start;
        while let Some((box_end, ty, payload)) = read_box(pos, end) {
            visited += 1;
            if visited > 10_000 {
                break;
            }
            if &ty == b"tkhd" && in_trak {
                if let Some((w, h)) = tkhd_dims(pos, box_end) {
                    let a = w as u64 * h as u64;
                    if a > area {
                        area = a;
                        best = (w.min(16384), h.min(16384));
                    }
                }
            } else if matches!(
                &ty,
                b"moov"
                    | b"trak"
                    | b"mdia"
                    | b"minf"
                    | b"stbl"
                    | b"edts"
                    | b"udta"
                    | b"sinf"
                    | b"schi"
                    | b"mvex"
                    | b"moof"
                    | b"traf"
            ) {
                stack.push((payload, box_end, in_trak || &ty == b"trak", depth + 1));
            }
            if box_end <= pos {
                break;
            }
            pos = box_end;
        }
        if visited > 10_000 {
            break;
        }
    }
    // Inner-walk cap hit: the unvisited remainder could hold any track
    // size, so charge worst-case dims instead of the partial best
    // (mirroring `mp4_structural_dims`' caps).
    if visited > 10_000 {
        return (16384, 16384);
    }
    if area > 0 {
        return best;
    }
    // Tail-linked `moov` (files too large for the whole-file walk): a
    // structurally linked EOF header beats both byte-scan fallbacks
    // below, whose first-plausible rule lets a fabricated `tkhd` inside
    // `mdat` data win over the real header at EOF.
    if data.len() > PROBE_SCAN_BYTES {
        let tail = &data[data.len() - PROBE_HEAD_BYTES.min(data.len())..];
        if let Some(dims) = mp4_tail_linked_dims(tail) {
            return dims;
        }
    }
    // Fallback byte scan: first plausible `tkhd` (box size sane against the
    // scanned length, dimensions within the container caps), never the
    // largest-area fabrication an `mdat` pattern could produce.
    // Occurrence-capped like the walks: a crafted head repeating `tkhd`
    // every 4 bytes otherwise iterates tens of millions of implausible
    // candidates on the render/loader thread. The unseen remainder
    // could hold any track size, so the cap charges worst-case dims.
    const MAX_FALLBACK_OCCURRENCES: usize = 100_000;
    let mut from = 0usize;
    let mut occurrences = 0usize;
    while from + 4 <= scan.len() {
        let Some(rel) = scan[from..]
            .windows(4)
            .position(|w| w == b"tkhd".as_slice())
        else {
            break;
        };
        occurrences += 1;
        if occurrences > MAX_FALLBACK_OCCURRENCES {
            return (16384, 16384);
        }
        let idx = from + rel;
        from = idx + 4;
        if idx < 4 {
            continue;
        }
        let box_start = idx - 4;
        let Some(size) = word(box_start).map(|v| v as usize) else {
            continue;
        };
        // `size` 1 = 64-bit large size, 0 = to EOF: neither is a plain tkhd.
        if size < 16 || box_start + size > scan.len() {
            continue;
        }
        if let Some((w, h)) = tkhd_dims(box_start, box_start + size) {
            if w <= 16384 && h <= 16384 {
                return (w, h);
            }
        }
    }
    // Tail window: non-faststart MP4s carry `moov` at the END of the file,
    // past even the 256 MiB head scan for large payloads. Byte-scan the
    // last PROBE_HEAD_BYTES for the same first-plausible `tkhd`.
    if data.len() > PROBE_HEAD_BYTES {
        let tail = &data[data.len() - PROBE_HEAD_BYTES..];
        let tail_word = |at: usize| -> Option<u32> {
            tail.get(at..at + 4)
                .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        };
        let mut from = 0usize;
        let mut occurrences = 0usize;
        while from + 4 <= tail.len() {
            let Some(rel) = tail[from..]
                .windows(4)
                .position(|w| w == b"tkhd".as_slice())
            else {
                break;
            };
            occurrences += 1;
            if occurrences > MAX_FALLBACK_OCCURRENCES {
                return (16384, 16384);
            }
            let idx = from + rel;
            from = idx + 4;
            if idx < 4 {
                continue;
            }
            let box_start = idx - 4;
            let Some(size) = tail_word(box_start).map(|v| v as usize) else {
                continue;
            };
            if size < 16 || box_start + size > tail.len() {
                continue;
            }
            let box_end = box_start + size;
            let (Some(w), Some(h)) = (
                tail_word(box_end - 8).map(|v| (v >> 16) as i32),
                tail_word(box_end - 4).map(|v| (v >> 16) as i32),
            ) else {
                continue;
            };
            if w > 0 && h > 0 && w <= 16384 && h <= 16384 {
                return (w, h);
            }
        }
    }
    (0, 0)
}

/// Dimensions of an embedded container image from its header only (PNG IHDR,
/// JPEG SOF, WebP/GIF/BMP headers via the `image` crate's dimension probe —
/// no pixel decode). Bounded to the first [`PROBE_HEAD_BYTES`] of payload
/// (a slice of the already-loaded bytes, so the bound costs no allocation).
fn container_image_dims(data: &[u8]) -> (i32, i32) {
    use image::ImageDecoder as _;
    // First the cheap 64 MiB head; when no header is found there and the
    // payload is longer, retry with the wider 256 MiB search bound
    // (headers can sit behind megabytes of preamble, and the `.tex`
    // header dims can lie about the container's real size).
    for cap in [PROBE_HEAD_BYTES, PROBE_SCAN_BYTES] {
        let head = &data[..data.len().min(cap)];
        if let Ok(reader) =
            image::ImageReader::new(std::io::Cursor::new(head)).with_guessed_format()
        {
            if let Ok(decoder) = reader.into_decoder() {
                let (w, h) = decoder.dimensions();
                if w > 0 && h > 0 {
                    return (w.min(16384) as i32, h.min(16384) as i32);
                }
            }
        }
        if data.len() <= cap {
            break;
        }
    }
    (0, 0)
}

/// Native decoded-size estimate for one probed payload at `pw`x`ph`,
/// charged per image at the format's real bytes-per-pixel instead of a
/// flat RGBA8 `* 4`: 16-bit PNGs decode to 16-bit channels (up to
/// 8 B/px), float TIFFs to 16 B/px, and WebP retains its canvas plus
/// (for lossy) YUV420 planes and (with ALPH) an alpha plane while the
/// RGBA result is produced. Unknown formats keep the safe `* 4` floor.
fn tex_payload_native_estimate(payload: &[u8], pw: i32, ph: i32) -> u64 {
    let px = u64::from(pw as u32).saturating_mul(u64::from(ph as u32));
    // PNG: IHDR bit depth (offset 24) / colour type (offset 25) decide
    // the native channel width; 16-bit samples decode at 2 B/sample.
    if payload.starts_with(b"\x89PNG\r\n\x1a\n") && payload.len() >= 26 {
        if payload[24] == 16 {
            let bpp = match payload[25] {
                0 => 2u64, // grey16
                2 => 6,    // rgb16
                4 => 4,    // grey+alpha16
                _ => 8,    // rgba16 (and palette16, expanded on decode)
            };
            return px.saturating_mul(bpp.max(4));
        }
        return px.saturating_mul(4);
    }
    // TIFF: first IFD's BitsPerSample × SamplesPerPixel (16 B/px for
    // float32 RGBA, 8 B/px for uint16 RGBA).
    if payload.starts_with(b"II*\0") || payload.starts_with(b"MM\0*") {
        let le = payload[0] == b'I';
        let u16_at = |at: usize| -> Option<u16> {
            let b = payload.get(at..at + 2)?;
            Some(if le {
                u16::from_le_bytes([b[0], b[1]])
            } else {
                u16::from_be_bytes([b[0], b[1]])
            })
        };
        let u32_at = |at: usize| -> Option<u32> {
            let b = payload.get(at..at + 4)?;
            Some(if le {
                u32::from_le_bytes([b[0], b[1], b[2], b[3]])
            } else {
                u32::from_be_bytes([b[0], b[1], b[2], b[3]])
            })
        };
        if let Some(ifd_off) = u32_at(4).map(|v| v as usize) {
            if let Some(count) = u16_at(ifd_off).map(|v| v as usize) {
                let (mut bits, mut samples) = (8u64, 4u64);
                for i in 0..count {
                    let entry = ifd_off + 2 + i * 12;
                    let Some(tag) = u16_at(entry) else { break };
                    let Some(typ) = u16_at(entry + 2) else { break };
                    let Some(cnt) = u32_at(entry + 4) else { break };
                    let Some(val_off) = u32_at(entry + 8) else {
                        break;
                    };
                    // SHORT (3) values sit inline in the value field
                    // (endian-first); larger counts go through an offset.
                    let short_at = |k: usize| -> Option<u16> {
                        let base = entry + 8 + k * 2;
                        if cnt as usize * 2 <= 4 {
                            u16_at(base)
                        } else {
                            u16_at(val_off as usize + k * 2)
                        }
                    };
                    let _ = typ;
                    match tag {
                        258 => {
                            if let Some(v) = short_at(0) {
                                if v > 0 {
                                    bits = v as u64;
                                }
                            }
                        }
                        277 => {
                            if let Some(v) = short_at(0) {
                                if v > 0 {
                                    samples = v as u64;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let bpp = bits.saturating_mul(samples) / 8;
                return px.saturating_mul(bpp.max(4));
            }
        }
        return px.saturating_mul(4);
    }
    // WebP: retained canvas (RGBA, 4 B/px) plus the shared retained-peak
    // allowance (`webp_retained_peak`, the same formula the decoder
    // charges): VP8 YUV planes at the VP8 header's own padded dims, VP8
    // partition/macroblock retention, VP8L meta-Huffman tables and
    // entropy image, ALPH retention and animated-frame retention. The
    // old chunk walk charged only canvas + YUV + a flat ALPH plane and
    // missed every retained table/frame the decoder actually holds.
    // Over-cap meta groups map to `u64::MAX` (refuse outright), matching
    // the decoder's peak rejection.
    if payload.starts_with(b"RIFF") && payload.get(8..12) == Some(b"WEBP".as_slice()) {
        let retained = webp_retained_extra(payload, pw.max(0) as u32, ph.max(0) as u32);
        return px.saturating_mul(4).saturating_add(retained);
    }
    px.saturating_mul(4)
}

/// Dimensions declared by the embedded payload itself: MP4 track size for
/// video payloads, container-image header dims otherwise.
fn tex_payload_dims(payload: &[u8]) -> (i32, i32) {
    if tex_payload_is_mp4(payload) {
        mp4_track_dims(payload)
    } else {
        container_image_dims(payload)
    }
}

fn parse_tex_header_dims(bytes: &[u8]) -> Option<TexHeaderDims> {
    parse_tex_header_dims_with_probe(bytes, true)
}

fn parse_tex_header_dims_with_probe(bytes: &[u8], probe_payloads: bool) -> Option<TexHeaderDims> {
    parse_tex_header_dims_with_cancel(bytes, probe_payloads, &|| true)
}

/// `parse_tex_header_dims_with_probe` with the payload probe optional: with
/// `probe_payloads == false` no payload is decompressed or container-parsed
/// (header/mip march only), so a caller can reserve budget from the cheap
/// header estimate *before* any probe decompression runs. `should_continue`
/// is polled between probed images so a stale load stops probing (each
/// probe can decompress a payload head) instead of running to completion.
fn parse_tex_header_dims_with_cancel(
    bytes: &[u8],
    probe_payloads: bool,
    should_continue: &(dyn Fn() -> bool + Sync),
) -> Option<TexHeaderDims> {
    let mut pos = 0usize;
    let cstr = |pos: &mut usize, max: usize| -> Option<String> {
        let rest = bytes.get(*pos..)?;
        let end = rest.iter().position(|&b| b == 0)?;
        if end > max {
            return None;
        }
        let s = String::from_utf8_lossy(&rest[..end]).into_owned();
        *pos += end + 1;
        Some(s)
    };
    let i32_at = |pos: &mut usize| -> Option<i32> {
        let b = bytes.get(*pos..*pos + 4)?;
        *pos += 4;
        Some(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    if cstr(&mut pos, 16)? != "TEXV0005" || cstr(&mut pos, 16)? != "TEXI0001" {
        return None;
    }
    let _format = i32_at(&mut pos)?;
    let flags = i32_at(&mut pos)?;
    let texture_width = i32_at(&mut pos)?;
    let texture_height = i32_at(&mut pos)?;
    let image_width = i32_at(&mut pos)?;
    let image_height = i32_at(&mut pos)?;
    let _unk = i32_at(&mut pos)?;
    let dim_ok = |v: i32| (0..=16384).contains(&v);
    if ![texture_width, texture_height, image_width, image_height]
        .iter()
        .all(|&v| dim_ok(v))
    {
        return None;
    }
    let container = cstr(&mut pos, 16)?;
    let image_count = i32_at(&mut pos)?;
    if image_count < 0 {
        return None;
    }
    // Container resolution, mirroring `read_container` in truongpaper-we-formats.
    const FIF_UNKNOWN: i32 = -1;
    const FIF_MP4: i32 = 35;
    const FIF_WEBP: i32 = 36;
    let valid_fif = |f: i32| f == FIF_UNKNOWN || (0..=35).contains(&f);
    // WE 2.6+ conditional TEXB0004 condition-record count (0 = plain):
    // the records sit between this header and the first image, and each
    // mipmap's payload is followed by its patch groups (skipped in the
    // march below), mirroring `read_container` in truongpaper-we-formats.
    let mut condition_count: u32 = 0;
    let (version, fif) = match container.as_str() {
        "TEXB0001" => (1u32, FIF_UNKNOWN),
        "TEXB0002" => (2, FIF_UNKNOWN),
        "TEXB0003" => {
            let f = i32_at(&mut pos)?;
            if !valid_fif(f) {
                return None;
            }
            (3, f)
        }
        "TEXB0004" => {
            let fmt = i32_at(&mut pos)?;
            if !valid_fif(fmt) {
                return None;
            }
            let second = i32_at(&mut pos)?;
            // Legacy MP4 marker discrimination (the count==1 / fmt in
            // {-1, 35} ambiguity is unresolvable in the wild and stays
            // read as the legacy video layout, exactly like the real
            // parser): per-mip param/condition prefix, version 4.
            if second == 1 && (fmt == FIF_UNKNOWN || fmt == FIF_MP4) {
                (4, FIF_MP4)
            } else if second < 0 {
                return None;
            } else {
                // Condition count: raw 35 with a ZERO count is WEBP;
                // with a nonzero count the overloaded 35 stays MP4
                // here and the payload `ftyp` sniff below resolves it.
                let fif = if fmt == FIF_MP4 && second == 0 {
                    FIF_WEBP
                } else {
                    fmt
                };
                condition_count = second as u32;
                // Skip the option records `{group, id, blend, NUL JSON}`
                // before the first image (each at least 13 bytes); a
                // count past the remaining bytes cannot be real.
                let remaining = bytes.len().saturating_sub(pos);
                if second as usize > remaining / 13 {
                    return None;
                }
                for _ in 0..second {
                    i32_at(&mut pos)?;
                    i32_at(&mut pos)?;
                    i32_at(&mut pos)?;
                    cstr(&mut pos, 4096)?;
                }
                (3, fif)
            }
        }
        _ => return None,
    };
    // TEXB0003 format 35 — and conditional TEXB0004 with raw 35 — is
    // overloaded (MP4 or WEBP, decided by the payload `ftyp` sniff in
    // the real parser): track it so the estimator resolves it the same
    // way instead of always treating a WEBP as a tiny MP4 placeholder.
    let texb0003_fif35 =
        matches!(container.as_str(), "TEXB0003" | "TEXB0004") && fif == FIF_MP4 && version == 3;
    let mut dims = TexHeaderDims {
        texture_width,
        texture_height,
        image_width,
        image_height,
        mip_width: 0,
        mip_height: 0,
        is_mp4: fif == FIF_MP4,
        decompressed_len: 0,
        mip_total_bytes: 0,
        payload_width: 0,
        payload_height: 0,
        payload_total_bytes: 0,
        payload_estimate_bytes: 0,
        atlas_packed_bytes: if flags & truongpaper_we_formats::tex_flags::IS_GIF != 0
            && image_count > 1
        {
            crate::sprite::MAX_PACKED_BYTES as u64
        } else {
            0
        },
        payload_max_area_bytes: 0,
        probe_wide_capacity_bytes: 0,
    };
    if image_count == 0 {
        return Some(dims);
    }
    let mipmap_count = i32_at(&mut pos)?;
    // March every mip header (all images, all mips) by skipping each payload via
    // its byte_count — no decompression — and sum the per-mip decoded estimates.
    // The old first-mip-only read under-reserved multi-mip textures by the whole
    // chain below mip 0. The march stops at the first unreadable header and keeps
    // the partial total (this is an estimate, not a parse).
    let mut first_payload: Option<(usize, i32, bool, i32)> = None;
    // First payload of *every* image, for the container-dims probe below:
    // mip header dims can understate the embedded container, and later
    // images' payloads were never probed at all.
    let mut image_first_payloads: Vec<(usize, i32, bool, i32)> = Vec::new();
    let mut total: u64 = 0;
    let mut payload_total: u64 = 0;
    // Mirror the real parser's image cap: later images are rejected by
    // `read_container` anyway, and marching/probing thousands of them
    // only burned estimator CPU.
    'images: for img in 0..image_count.min(MAX_PROBE_IMAGES) {
        // Poll between images (the ensure_texture path passes an
        // always-true token, where the count/saturation bounds below
        // are what limit the render-thread march).
        if !should_continue() {
            break 'images;
        }
        let count = if img == 0 {
            // Mirror the real parser's first-image mip cap (32): an
            // uncapped header count marched crafted zero-byte mip
            // headers for the whole file length before saturating.
            mipmap_count.min(32)
        } else {
            match i32_at(&mut pos) {
                Some(c) if c > 0 => c.min(1024),
                // A zero-mip later image contributes nothing but does not
                // end the march: its count field was still consumed, so
                // the next image's headers follow it.
                Some(_) => continue 'images,
                None => break 'images,
            }
        };
        // A zero-mip first image likewise continues to later images (and
        // their payload totals) instead of returning empty dims.
        if count <= 0 {
            continue 'images;
        }
        let mut image_first_recorded = false;
        for _ in 0..count {
            if version == 4 {
                if i32_at(&mut pos).is_none()
                    || i32_at(&mut pos).is_none()
                    || cstr(&mut pos, 4096).is_none()
                    || i32_at(&mut pos).is_none()
                {
                    break 'images;
                }
            }
            let (Some(mw), Some(mh)) = (i32_at(&mut pos), i32_at(&mut pos)) else {
                break 'images;
            };
            if !dim_ok(mw) || !dim_ok(mh) {
                break 'images;
            }
            let (lz4, decomp) = if version >= 2 {
                let (Some(l), Some(d)) = (i32_at(&mut pos), i32_at(&mut pos)) else {
                    break 'images;
                };
                (l == 1, d)
            } else {
                (false, 0)
            };
            let Some(byte_count) = i32_at(&mut pos) else {
                break 'images;
            };
            if byte_count < 0 {
                break 'images;
            }
            if first_payload.is_none() {
                dims.mip_width = mw;
                dims.mip_height = mh;
                dims.decompressed_len = decomp;
                first_payload = Some((pos, byte_count, lz4, decomp));
            }
            if !image_first_recorded {
                image_first_payloads.push((pos, byte_count, lz4, decomp));
                image_first_recorded = true;
            }
            let cw = u64::try_from(mw).unwrap_or(0).clamp(1, 16384);
            let ch = u64::try_from(mh).unwrap_or(0).clamp(1, 16384);
            let mut est = cw.saturating_mul(ch).saturating_mul(4);
            if lz4 {
                est = est.max(u64::try_from(decomp).unwrap_or(0));
            }
            total = total.saturating_add(est);
            // Uncompressed payload size of this mip (decompressed length
            // for LZ4, stored byte count otherwise), summed over the march.
            payload_total = payload_total.saturating_add(
                u64::try_from(if lz4 && decomp > 0 {
                    decomp
                } else {
                    byte_count
                })
                .unwrap_or(0),
            );
            // Saturation early-exit: once a total alone exceeds the
            // largest budget any caller checks against, marching the
            // remaining headers cannot change the verdict.
            if total > MAX_SCENE_TEXTURE_BYTES || payload_total > MAX_SCENE_TEXTURE_BYTES {
                break 'images;
            }
            match pos.checked_add(byte_count as usize) {
                Some(next) if next <= bytes.len() => pos = next,
                _ => break 'images,
            }
            // Conditional TEXB0004: this mipmap's patch groups follow
            // its payload (`u32` group count, per group `u32` patch
            // count, per patch eight `u32` words with the stored size
            // last, then the stored bytes) — skip them so the next mip
            // header stays aligned, bounded like the real parser
            // (counts capped absolutely and by remaining bytes; a
            // malformed group ends the march with the partial total).
            if condition_count > 0 {
                let skip_patch_groups = |pos: &mut usize| -> Option<()> {
                    let groups = i32_at(pos)?;
                    if !(0..=4096).contains(&groups)
                        || groups as usize > bytes.len().saturating_sub(*pos) / 4
                    {
                        return None;
                    }
                    for _ in 0..groups {
                        let patches = i32_at(pos)?;
                        if !(0..=4096).contains(&patches)
                            || patches as usize > bytes.len().saturating_sub(*pos) / 32
                        {
                            return None;
                        }
                        for _ in 0..patches {
                            for _ in 0..7 {
                                i32_at(pos)?;
                            }
                            let size = i32_at(pos)?;
                            if size < 0 || size as usize > bytes.len().saturating_sub(*pos) {
                                return None;
                            }
                            *pos += size as usize;
                        }
                    }
                    Some(())
                };
                if skip_patch_groups(&mut pos).is_none() {
                    break 'images;
                }
            }
        }
    }
    dims.mip_total_bytes = total;
    dims.payload_total_bytes = payload_total;
    let _ = first_payload;
    if probe_payloads {
        // Probe *every* image's first payload (bounded header parse): the
        // container dims are the trustworthy decoded size per image, mip
        // header dims can disagree with them, and a later image can be the
        // large one. The first payload overall still drives the legacy
        // `payload_width/height` + MP4-sniff fields.
        let mut payload_estimate_total: u64 = 0;
        for (idx, &(payload_pos, byte_count, lz4, decomp)) in
            image_first_payloads.iter().enumerate()
        {
            if !should_continue() {
                break;
            }
            // Saturation check BEFORE probing this payload: the header
            // march totals alone (plus estimates already probed) may
            // already exceed every budget — probing more payload heads
            // (each an LZ4 decompression) cannot change that verdict.
            if total
                .saturating_add(payload_total)
                .saturating_add(payload_estimate_total)
                >= MAX_SCENE_TEXTURE_BYTES
            {
                break;
            }
            let Some(payload) = tex_first_payload(bytes, payload_pos, byte_count, lz4, decomp)
            else {
                continue;
            };
            let (pw, ph) = tex_payload_dims(&payload);
            if pw > 0 && ph > 0 {
                // WebP retained charge: like the dims probe's wider
                // retry, charge from a 256 MiB head when the 64 MiB
                // probe head is truncated — the retained-peak sniff
                // walks RIFF chunks, and frames/ALPH past a truncated
                // head were silently undercharged. (Uncompressed
                // payloads arrive whole; only LZ4 heads truncate.)
                let wide_payload = if lz4
                    && decomp as usize > PROBE_HEAD_BYTES
                    && payload.len() >= PROBE_HEAD_BYTES
                    && payload.starts_with(b"RIFF")
                    && payload.get(8..12) == Some(b"WEBP".as_slice())
                    && should_continue()
                {
                    tex_first_payload_with_head(
                        bytes,
                        payload_pos,
                        byte_count,
                        lz4,
                        decomp,
                        PROBE_SCAN_BYTES,
                    )
                } else {
                    None
                };
                let charge_payload: &[u8] = wide_payload.as_deref().unwrap_or(&payload);
                if wide_payload.is_some() {
                    // Charge the wide probe's reserved capacity in
                    // full: `lz4_block_head(payload, PROBE_SCAN_BYTES)`
                    // reserves `with_capacity(cap)` = the full 256 MiB
                    // cap whether or not the decoded prefix (or the
                    // claimed decompressed length) fills it, and that
                    // allocation is live during the estimate.
                    let capacity = PROBE_SCAN_BYTES as u64;
                    dims.probe_wide_capacity_bytes = dims.probe_wide_capacity_bytes.max(capacity);
                }
                // Largest single part's RGBA (atlas parts decode one at a
                // time next to their native buffer; see the field doc).
                dims.payload_max_area_bytes = dims.payload_max_area_bytes.max(
                    u64::from(pw as u32)
                        .saturating_mul(u64::from(ph as u32))
                        .saturating_mul(4),
                );
                // Native-side estimate per image at the format's real
                // bytes-per-pixel (16F/float/WebP retained planes are
                // larger than the flat RGBA8 assumption).
                payload_estimate_total = payload_estimate_total
                    .saturating_add(tex_payload_native_estimate(charge_payload, pw, ph));
            } else {
                // No header found in the examined prefix, but the payload
                // continues past what was scanned/decompressed: the real
                // header (and dims) may sit beyond the bound, so charge
                // the full container cap instead of zero.
                let truncated = (decomp > 0 && decomp as usize > PROBE_HEAD_BYTES)
                    || byte_count as usize > PROBE_SCAN_BYTES;
                if truncated {
                    payload_estimate_total =
                        payload_estimate_total.saturating_add(16384u64 * 16384 * 4);
                }
            }
            if idx == 0 {
                dims.payload_width = pw;
                dims.payload_height = ph;
                if texb0003_fif35 {
                    dims.is_mp4 = tex_payload_is_mp4(&payload);
                } else if !dims.is_mp4 && flags & 32 != 0 {
                    dims.is_mp4 = tex_payload_is_mp4(&payload);
                }
            }
            // Saturation early-exit (after the first image's dims are
            // recorded): probing more payloads cannot change a verdict
            // the saturated total already exceeds every budget.
            if payload_estimate_total > MAX_SCENE_TEXTURE_BYTES {
                break;
            }
        }
        dims.payload_estimate_bytes = payload_estimate_total;
    }
    Some(dims)
}

/// Estimated decoded RGBA bytes of a `.tex`, used to reserve predecode
/// budget up front. The reservation is the *simultaneous* peak, not the
/// largest single floor: the carrier file bytes stay allocated for the
/// whole decode, the retained (uncompressed) mip payloads and the marched
/// mip-chain estimate coexist with them, the per-image container-probed
/// decoded buffers (`payload_estimate_bytes`, the native side of the
/// decode) are live while the RGBA result (`w*h*4`, from the largest of
/// the header texture dims, header image dims and first-mip dims — they
/// can disagree) is produced, and the first mip's LZ4 decompressed length
/// is the native buffer for the base image. Taking the max of those
/// floors under-reserved every decode whose components were individually
/// modest but simultaneous.
fn tex_estimated_rgba_bytes(bytes: &[u8]) -> u64 {
    tex_estimated_rgba_bytes_with_probe(bytes, true)
}

fn tex_estimated_rgba_bytes_with_probe(bytes: &[u8], probe_payloads: bool) -> u64 {
    tex_estimated_rgba_bytes_with_cancel(bytes, probe_payloads, &|| true)
}

fn tex_estimated_rgba_bytes_with_cancel(
    bytes: &[u8],
    probe_payloads: bool,
    should_continue: &(dyn Fn() -> bool + Sync),
) -> u64 {
    if let Some(dims) = parse_tex_header_dims_with_cancel(bytes, probe_payloads, should_continue) {
        let pick = |image: i32, texture: i32| -> u64 {
            let v = if image > 0 { image } else { texture };
            u64::try_from(v)
                .unwrap_or(0)
                .clamp(1, MAX_EMBEDDED_VIDEO_DIMENSION as u64)
        };
        // The first mip's decompressed length (LZ4) is a floor for the reservation
        // when the header/mip dimensions disagree with the actual payload.
        let decompressed = u64::try_from(dims.decompressed_len).unwrap_or(0);
        // Simultaneous peak (see the doc comment): file + retained
        // uncompressed mip payloads + mip-chain estimate + per-image
        // container-probed decoded buffers + first-mip native + RGBA.
        let simultaneous = |rgba: u64| -> u64 {
            (bytes.len() as u64)
                .saturating_add(dims.payload_total_bytes)
                .saturating_add(dims.mip_total_bytes)
                .saturating_add(dims.payload_estimate_bytes)
                .saturating_add(dims.atlas_packed_bytes)
                .saturating_add(dims.probe_wide_capacity_bytes)
                .saturating_add(decompressed)
                // The largest probed part's RGBA coexists with its native
                // buffer during atlas packing; the header-picked `rgba`
                // only sees the first image's dims.
                .saturating_add(rgba.max(dims.payload_max_area_bytes))
        };
        if dims.is_mp4 {
            // Header dims, the embedded track's own dims, the decompressed
            // floor and the marched mip total all reserve: the MP4 branch
            // used to ignore `mip_total_bytes` (and the payload), so a video
            // whose mip chain/header claimed more than the header pick
            // under-reserved.
            let w = pick(dims.image_width, dims.texture_width).max(pick(dims.payload_width, 0));
            let h = pick(dims.image_height, dims.texture_height).max(pick(dims.payload_height, 0));
            // Simultaneous sum, not max-of-floors (see the doc comment):
            // the MP4 branch used to ignore components that coexist with
            // the track-sized RGBA placeholder.
            return simultaneous(w.saturating_mul(h).saturating_mul(4));
        }
        let w = [
            dims.texture_width,
            dims.image_width,
            dims.mip_width,
            dims.payload_width,
        ]
        .iter()
        .filter_map(|v| u64::try_from(*v).ok())
        .max()
        .unwrap_or(0);
        let h = [
            dims.texture_height,
            dims.image_height,
            dims.mip_height,
            dims.payload_height,
        ]
        .iter()
        .filter_map(|v| u64::try_from(*v).ok())
        .max()
        .unwrap_or(0);
        if w > 0 && h > 0 {
            // Simultaneous sum (doc comment): marched mip chain, retained
            // payloads, per-image container probes, native and RGBA all
            // co-reside during the decode.
            return simultaneous(w.saturating_mul(h).saturating_mul(4));
        }
        if decompressed > 0 || dims.mip_total_bytes > 0 || dims.payload_total_bytes > 0 {
            return simultaneous(0);
        }
    }
    (bytes.len() as u64).saturating_mul(4)
}

/// Decodes the scene's `.tex` assets into CPU RGBA buffers. Needs no GPU, so it can run on a
/// loader thread; pass the result to [`SceneRenderer::load_with_decoded`]. Decoding fans out
/// over a few threads. `should_continue` is polled between textures so a stale load stops early.
pub fn predecode_textures(
    vfs: &WeVirtualFileSystem,
    graph: &SceneGraph,
    should_continue: &(dyn Fn() -> bool + Sync),
) -> PredecodedTextures {
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    let paths = scene_texture_paths(vfs, graph);
    let next = AtomicUsize::new(0);
    let bytes = AtomicU64::new(0);
    let big = AtomicBool::new(false);
    let results = std::sync::Mutex::new(HashMap::with_capacity(paths.len()));
    let max_threads = std::thread::available_parallelism()
        .map_or(2, |n| n.get())
        .clamp(1, 4)
        .min(paths.len().max(1));
    // Any texture above ~16 MP: its decode is large, so run fewer at once.
    let work = |limit: usize, id: usize| {
        while should_continue() {
            if id >= limit && big.load(Ordering::Relaxed) {
                break;
            }
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(path) = paths.get(i) else { break };
            // Reserve atomically *before* any probe decompression and before
            // decoding: charging after the decode let every worker start a
            // huge decode concurrently, each unaware of the others'
            // in-flight allocations — and the estimator's own LZ4/container
            // probe decompresses payload heads, so probing first reproduced
            // the same race one step earlier. Phase 1 reserves the cheap
            // file-size/header-only bound (no payload probe: header march
            // only, floored at the carrier size already in memory); phase 2
            // probes and refines the reservation to the full simultaneous
            // estimate (topping up or releasing the difference), so at most
            // the reserved bound's worth of probe work runs per worker.
            let try_reserve = |amount: u64| -> bool {
                bytes
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                        // Zero-counter waiver only for an amount that fits
                        // the budget on its own: waiving an over-budget
                        // amount whenever the counter happens to read 0
                        // let one multi-GiB texture reserve — and then
                        // read/decode — unboundedly against an empty
                        // counter.
                        if (cur == 0 && amount <= PREDECODE_BUDGET_BYTES)
                            || cur.saturating_add(amount) <= PREDECODE_BUDGET_BYTES
                        {
                            Some(cur.saturating_add(amount))
                        } else {
                            None
                        }
                    })
                    .is_ok()
            };
            let release = |amount: u64| {
                let _ = bytes.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    Some(cur.saturating_sub(amount))
                });
            };
            // Stat-reserve the carrier size BEFORE `read_bytes`: the file
            // bytes are in flight from the read on, and counting them
            // here means the zero-counter waiver and the remaining
            // headroom other workers see already account for this read.
            // (Reading first let every worker pull its file into memory
            // uncounted, then race the reserve.)
            let stat_size = vfs
                .open_asset(path)
                .map(|asset| asset.size() as u64)
                .unwrap_or(0);
            // A carrier larger than the whole predecode budget can never
            // fit: reject it from predecode WITHOUT reading it into
            // memory (the render thread decodes it on demand if needed).
            // The reservation itself is capped at the budget.
            if stat_size > PREDECODE_BUDGET_BYTES {
                continue;
            }
            let stat_reserve = stat_size.min(PREDECODE_BUDGET_BYTES);
            if !try_reserve(stat_reserve) {
                if bytes.load(Ordering::Relaxed) >= PREDECODE_BUDGET_BYTES {
                    break;
                }
                continue;
            }
            let file_bytes = match vfs.read_bytes(path) {
                Ok(b) => b,
                Err(e) => {
                    release(stat_reserve);
                    if let Ok(mut map) = results.lock() {
                        map.insert(path.clone(), Err(e.to_string()));
                    }
                    continue;
                }
            };
            // Big-texture throttle from the HEADER dims at fetch:
            // setting the flag only after decode let every worker
            // start a huge decode concurrently before the first one
            // finished and raised it.
            if !big.load(Ordering::Relaxed) {
                if let Some(dims) =
                    parse_tex_header_dims_with_cancel(&file_bytes, false, should_continue)
                {
                    let area = |w: i32, h: i32| -> u64 {
                        u64::try_from(w).unwrap_or(0) * u64::try_from(h).unwrap_or(0)
                    };
                    if area(dims.texture_width, dims.texture_height) > PREDECODE_BIG_PIXELS
                        || area(dims.image_width, dims.image_height) > PREDECODE_BIG_PIXELS
                        || area(dims.mip_width, dims.mip_height) > PREDECODE_BIG_PIXELS
                    {
                        big.store(true, Ordering::Relaxed);
                    }
                }
            }
            let pre_estimate =
                tex_estimated_rgba_bytes_with_cancel(&file_bytes, false, should_continue)
                    .max(file_bytes.len() as u64);
            // Top the stat reservation up to the header-only bound (the
            // counter already holds `stat_reserve` for this read).
            if pre_estimate > stat_reserve && !try_reserve(pre_estimate - stat_reserve) {
                // This texture does not fit the remaining budget: skip it
                // (it decodes on the render thread when needed) and try
                // the next, smaller one. Only a globally exhausted budget
                // (nothing more can ever fit) stops the worker.
                release(stat_reserve);
                if bytes.load(Ordering::Relaxed) >= PREDECODE_BUDGET_BYTES {
                    break;
                }
                continue;
            }
            let mut reserved_estimate = stat_reserve.max(pre_estimate);
            // Cancellation before the probe: skip the decode entirely
            // instead of decoding at a partial estimate.
            if !should_continue() {
                release(reserved_estimate);
                break;
            }
            let estimate = tex_estimated_rgba_bytes_with_cancel(&file_bytes, true, should_continue);
            if estimate > reserved_estimate {
                if !try_reserve(estimate - reserved_estimate) {
                    release(reserved_estimate);
                    if bytes.load(Ordering::Relaxed) >= PREDECODE_BUDGET_BYTES {
                        break;
                    }
                    continue;
                }
                reserved_estimate = estimate;
            } else if estimate < reserved_estimate {
                release(reserved_estimate - estimate);
                reserved_estimate = estimate;
            }
            // Cancellation during the probe (which stops at a partial
            // estimate): skip the decode entirely — decoding here would
            // spend the stale load's work against an under-reservation.
            if !should_continue() {
                release(reserved_estimate);
                break;
            }
            let _ = reserved_estimate;
            let decoded = decode_tex_file(&file_bytes);
            let actual = match &decoded {
                Ok(TexDecode::Image(d)) => d.rgba.len() as u64,
                _ => 0,
            };
            let _ = bytes.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(estimate).saturating_add(actual))
            });
            if let Ok(TexDecode::Image(d)) = &decoded {
                if u64::from(d.width) * u64::from(d.height) > PREDECODE_BIG_PIXELS {
                    big.store(true, Ordering::Relaxed);
                }
            }
            if let Ok(mut map) = results.lock() {
                map.insert(path.clone(), decoded);
            }
        }
    };
    std::thread::scope(|scope| {
        for id in 1..max_threads {
            let work = &work;
            scope.spawn(move || work(PREDECODE_BIG_THREADS, id));
        }
        work(PREDECODE_BIG_THREADS, 0);
    });
    PredecodedTextures {
        map: results.into_inner().unwrap_or_default(),
    }
}

/// Total decoded RGBA the predecoder may hold before the rest is left to the render thread.
const PREDECODE_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

/// Most texture memory one scene may hold. Real scenes use a few hundred MB; each `.tex` may be
/// up to 16384² (1 GiB as RGBA), and a small crafted package can name dozens of them, which
/// would exhaust memory (an allocation failure aborts the app). Textures past it draw the
/// placeholder.
const MAX_SCENE_TEXTURE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// A texture above this many pixels switches predecoding to [`PREDECODE_BIG_THREADS`] threads.
const PREDECODE_BIG_PIXELS: u64 = 16 * 1000 * 1000;
const PREDECODE_BIG_THREADS: usize = 2;

/// True when a script or user property can change the value after load (so a tint above 1 may
/// appear later, which the 8-bit offscreen path clamps per pixel and the direct path cannot).
fn tint_is_driven<T: Clone>(v: &truongpaper_we_formats::UserBoundValue<T>) -> bool {
    v.script().is_some() || v.user_property_name().is_some()
}

/// Tint for a direct-drawn layer. The offscreen path stores 8-bit, which clamps; the direct path
/// writes into an HDR target, so a script or property that pushes colour, brightness or alpha
/// above 1 after load must be clamped here.
fn direct_tint(color: Vec3, brightness: f32, alpha: f32) -> Vec4 {
    // Product in f64: two finite f32 inputs can overflow f32 (e.g. 1e38 * 10),
    // and that overflow must saturate to 1.0, not collapse to 0/black via a
    // non-finite check on the f32 product. NaN products (inf * 0, NaN inputs) are 0.
    let comp = |c: f32| {
        let v = c as f64 * brightness as f64;
        if v.is_nan() {
            0.0
        } else {
            v.clamp(0.0, 1.0) as f32
        }
    };
    let a = alpha as f64;
    Vec3::new(comp(color.x), comp(color.y), comp(color.z)).extend(if a.is_nan() {
        0.0
    } else {
        a.clamp(0.0, 1.0) as f32
    })
}

/// Tint for layers drawn straight into the HDR scene (`Text`/`Solid`/`Particles`/`Model`):
/// unlike the direct-draw FBO-equivalence path, values above 1 are intentional here (the
/// half-float scene target is what makes bloom thresholds work), so only the poisonous
/// cases are sanitised — NaN products become 0, negatives clamp to 0, and the product is
/// computed in f64 and saturated at the half-float maximum instead of overflowing to inf.
fn hdr_tint(color: Vec3, brightness: f32, alpha: f32) -> Vec4 {
    let comp = |c: f32| {
        let v = c as f64 * brightness as f64;
        if v.is_nan() {
            0.0
        } else {
            v.clamp(0.0, 65504.0) as f32
        }
    };
    let a = if alpha.is_nan() {
        0.0
    } else {
        alpha.clamp(0.0, 1.0)
    };
    Vec3::new(comp(color.x), comp(color.y), comp(color.z)).extend(a)
}

/// `a + b` per component in f64, saturated to the half-float target range
/// `[0, 65504]` (NaN -> 0): two large finite ambient terms must not sum past the
/// f16 maximum (or below zero) into an infinite/negative uniform.
fn saturating_add3(a: Vec3, b: Vec3) -> Vec3 {
    let comp = |x: f32, y: f32| {
        let v = x as f64 + y as f64;
        if v.is_nan() {
            0.0
        } else {
            v.clamp(0.0, 65504.0) as f32
        }
    };
    Vec3::new(comp(a.x, b.x), comp(a.y, b.y), comp(a.z, b.z))
}

/// A raw builtin-uniform scalar (`g_Alpha`/`g_Brightness`/colour component): finite
/// values pass through saturated to the half-float range, NaN becomes 0 — the
/// *unfolded* value custom shaders expect, unlike the folded tint used for copies.
fn hdr_scalar(v: f32) -> f32 {
    if v.is_nan() {
        0.0
    } else {
        (v as f64).clamp(-65504.0, 65504.0) as f32
    }
}

/// Copy size between two targets of possibly different extent (a budget-shrunk source).
fn copy_extent(a: wgpu::Extent3d, b: wgpu::Extent3d) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: a.width.min(b.width),
        height: a.height.min(b.height),
        depth_or_array_layers: a.depth_or_array_layers.min(b.depth_or_array_layers),
    }
}

/// Drops map entries whose key is not in `used`.
fn retain_used<V>(map: &mut HashMap<String, V>, used: &std::collections::HashSet<String>) {
    map.retain(|k, _| used.contains(k));
}

/// Largest edge of an embedded-video placeholder texture.
const MAX_EMBEDDED_VIDEO_DIMENSION: u32 = 4096;

/// Largest edge and decoded size of an image inside a `.tex` (PNG, JPEG, ...).
const MAX_IMAGE_DIMENSION: u32 = 16384;
const MAX_IMAGE_ALLOC: u64 = 512 * 1024 * 1024;

/// WebP decoder-retained buffers beyond the native+RGBA peak, via the shared
/// probe in `truongpaper-we-formats` (single formula for both decoders,
/// round-9): per-consumed-path gating, first-ALPH-wins, VP8L charges and
/// meta-Huffman group refusal. `None` (over the group cap) maps to
/// `u64::MAX` so the peak check rejects outright.
fn webp_retained_extra(bytes: &[u8], w: u32, h: u32) -> u64 {
    truongpaper_we_formats::binary::webp_retained_peak(bytes, w, h).unwrap_or(u64::MAX)
}

/// Decodes a container image with size limits, so a tiny file cannot expand into gigabytes.
fn decode_container_image(bytes: &[u8]) -> Result<image::RgbaImage, String> {
    use image::ImageDecoder as _;
    // Pre-charge the embedded retained-input bound BEFORE constructing
    // the decoder: `into_decoder()` itself copies the JPEG input and
    // inflates PNG profiles, so a raw-length post-hoc charge arrives
    // too late (the we-formats decode path pre-charges the same bound).
    let retained_bound = truongpaper_we_formats::binary::embedded_retained_bound(bytes);
    // Carrier + bound precheck: the caller's input bytes stay live
    // for the whole decode (a `.tex` carrier is retained by the
    // caller while its mip slice decodes), so the carrier itself
    // counts against the cap up front — a huge carrier with a small
    // retained bound (BMP/WebP streams charge 0 there) previously
    // passed the precheck and only the dims gate stood between it
    // and a second full-size decode allocation.
    let carrier_bytes = bytes.len() as u64;
    if carrier_bytes.saturating_add(retained_bound) >= MAX_IMAGE_ALLOC {
        return Err(format!(
            "container image carrier+retained bound {} exceeds the {MAX_IMAGE_ALLOC}-byte cap",
            carrier_bytes.saturating_add(retained_bound)
        ));
    }
    let make_reader = || {
        let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|e| e.to_string())?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
        limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
        limits.max_alloc = Some(MAX_IMAGE_ALLOC);
        reader.limits(limits);
        Ok::<_, String>(reader)
    };
    // Bound the peak before decoding: `max_alloc` caps the decoder's native-format
    // buffer, but `to_rgba8()` keeps that buffer alive while allocating the RGBA
    // copy, so the peak is native + RGBA (e.g. an L8 frame at 256 MiB native
    // converts to a 1 GiB RGBA buffer: ~1.25 GiB peak against a 512 MiB cap).
    // RGBA8 inputs are reused in place below, so their peak is the RGBA alone.
    // Probe in a scope: the probe decoder's retained buffers drop at
    // the end of the block, BEFORE the second (real) decode below, so
    // the two decoders' native/retained allocations never coexist
    // (the peak charge accounts one decode's peak) — mirroring the
    // we-formats `decode_container_image_bounded` probe scope.
    let (w, h, native_bpp, peak_bytes) = {
        let probe = make_reader()?;
        let decoder = probe.into_decoder().map_err(|e| e.to_string())?;
        let (w, h) = decoder.dimensions();
        if w > MAX_IMAGE_DIMENSION || h > MAX_IMAGE_DIMENSION {
            return Err(format!(
                "container image {w}x{h} exceeds the {MAX_IMAGE_DIMENSION}px side cap"
            ));
        }
        let native_bpp = (decoder.color_type().bytes_per_pixel() as u64).max(1);
        let px = u64::from(w).saturating_mul(u64::from(h));
        let rgba_bytes = px.saturating_mul(4);
        // Only a true RGBA8 buffer is consumed in place below; other 4bpp types (LA16…)
        // still convert while the native buffer is alive, so their peak is native + RGBA.
        // Embedded-container retained-input charge (mirrors the
        // we-formats `embedded_retained_bound` the explicit decode path
        // charges internally): the decoders retain a whole-input copy
        // (JPEG) or the canvas/ancillary buffers (GIF frames, PNG iCCP/
        // text chunks) alongside the native+RGBA peak, so charge the raw
        // input size for those signatures here too. Other signatures
        // (BMP/WebP/TGA streams) retain no input copy — WebP's retained
        // buffers are charged separately below.
        let embedded_charge = retained_bound.min(MAX_IMAGE_ALLOC);
        // The peak includes the carrier input itself (retained by
        // the caller across the decode, charged above) on top of the
        // retained-input copy and the native+RGBA buffers.
        let peak_bytes = (if decoder.color_type() == image::ColorType::Rgba8 {
            rgba_bytes
        } else {
            px.saturating_mul(native_bpp).saturating_add(rgba_bytes)
        })
        .saturating_add(webp_retained_extra(bytes, w, h))
        .saturating_add(embedded_charge)
        .saturating_add(bytes.len() as u64);
        (w, h, native_bpp, peak_bytes)
        // `decoder` (and the probe reader behind it) drop here.
    };
    if peak_bytes > MAX_IMAGE_ALLOC {
        return Err(format!(
            "container image {w}x{h} would peak at {peak_bytes} bytes (native {native_bpp}bpp + RGBA), over the {MAX_IMAGE_ALLOC} byte cap"
        ));
    }
    let decoded = make_reader()?.decode().map_err(|e| e.to_string())?;
    // Consume an RGBA8 buffer in place (no second allocation); other formats
    // convert while the native buffer is still alive, which the peak check
    // above has already accounted for.
    Ok(match decoded {
        image::DynamicImage::ImageRgba8(buf) => buf,
        other => other.to_rgba8(),
    })
}

fn decode_tex_file(bytes: &[u8]) -> Result<TexDecode, String> {
    let tex = parse_tex(bytes).map_err(|e| e.to_string())?;
    if tex.is_mp4() {
        let h_ = &tex.header;
        // Unclamped per-axis pick: the aspect-preserving fit below applies
        // the 4096 cap to the *pair*, so clamping here would distort the
        // aspect before the fit ever sees it.
        // Signed pick BEFORE the >0 test: the header fields are i32,
        // and casting to u32 first turned a negative width into a
        // huge positive one that won the pick (mirrors the estimator
        // probe's signed pick in `tex_estimated_rgba_bytes`).
        let pick = |image: i32, texture: i32| {
            let v = if image > 0 { image } else { texture };
            u32::try_from(v).unwrap_or(0).max(1)
        };
        // Size the placeholder from the probed MP4 track dims too (the same
        // bounded estimator probe `tex_estimated_rgba_bytes` uses): the
        // `.tex` header fields can disagree with the track's own `tkhd`
        // size, and the header-only pick under-sized the placeholder then.
        let probe = parse_tex_header_dims(bytes);
        let payload_dims = probe.as_ref().and_then(|d| {
            (d.payload_width > 0 && d.payload_height > 0)
                .then_some((d.payload_width as u32, d.payload_height as u32))
        });
        // Prefer the track's own (tkhd) dimensions as a single source pair:
        // taking the per-axis max of header and track dims hybridises two
        // aspects (e.g. a 4:3 header over a 16:9 track) into a placeholder
        // aspect neither source declares.
        let (raw_w, raw_h) = payload_dims.unwrap_or_else(|| {
            (
                pick(h_.image_width, h_.texture_width),
                pick(h_.image_height, h_.texture_height),
            )
        });
        // Aspect-preserving fit to the placeholder cap: clamping each axis
        // independently to 4096 turned an 8192x1024 track into a 4:1
        // placeholder (the source is 8:1). Scale both axes by the same
        // factor (never upscale) so the placeholder keeps the source
        // aspect whichever single source pair produced it.
        let (width, height) = {
            let cap = MAX_EMBEDDED_VIDEO_DIMENSION as f64;
            let longest = (raw_w.max(raw_h)) as f64;
            if longest > cap {
                let k = cap / longest;
                (
                    (((raw_w as f64 * k).round() as u32).clamp(1, MAX_EMBEDDED_VIDEO_DIMENSION)),
                    (((raw_h as f64 * k).round() as u32).clamp(1, MAX_EMBEDDED_VIDEO_DIMENSION)),
                )
            } else {
                (
                    raw_w.clamp(1, MAX_EMBEDDED_VIDEO_DIMENSION),
                    raw_h.clamp(1, MAX_EMBEDDED_VIDEO_DIMENSION),
                )
            }
        };
        return Ok(TexDecode::EmbeddedVideo {
            width,
            height,
            resolution: Vec4::new(width as f32, height as f32, width as f32, height as f32),
        });
    }
    let decode_image = |index: usize| -> Result<(Vec<u8>, u32, u32), String> {
        let mip = tex
            .images
            .get(index)
            .and_then(|i| i.first())
            .ok_or("texture has no mipmaps")?;
        if tex.free_image_format == truongpaper_we_formats::binary::FIF_TGA {
            // TGA carries no magic bytes, so format GUESSING can never
            // select it: a declared FIF_TGA routes through the
            // explicit we-formats decode with the declared format
            // (which also charges its embedded retained-input bound
            // internally) instead of `decode_container_image`.
            let (rgba, dw, dh) =
                decode_tex_mipmap_to_rgba8_with_dims(tex.header.format, tex.free_image_format, mip)
                    .map_err(|e| e.to_string())?;
            Ok((rgba, dw.max(1), dh.max(1)))
        } else if tex.free_image_format != FIF_UNKNOWN {
            let img = decode_container_image(&mip.raw_bytes)?;
            let (w, h) = img.dimensions();
            Ok((img.into_raw(), w, h))
        } else {
            let (rgba, dw, dh) =
                decode_tex_mipmap_to_rgba8_with_dims(tex.header.format, tex.free_image_format, mip)
                    .map_err(|e| e.to_string())?;
            Ok((rgba, dw.max(1), dh.max(1)))
        }
    };
    let (mut rgba, mut w, mut h) = decode_image(0)?;
    let mut sheet_frames = tex.sprite_frames.as_ref().map(|(_, _, f)| f.clone());
    // Frames spread over several atlas images (`image_id`) are packed into one texture.
    let mut stacked = false;
    if let Some(frames) = sheet_frames.as_mut() {
        let wanted = sprite_atlas_count(frames).min(tex.images.len());
        if wanted > 1 {
            // One part at a time: the peak is the packed sheet plus the part being added.
            if let Some(mut packer) = AtlasPacker::new(w, h, wanted) {
                let mut ok = packer.add(0, &rgba, w, h);
                // Part 0 is in the packer now; free it before the next part is decoded.
                let part0 = std::mem::take(&mut rgba);
                drop(part0);
                for i in 1..wanted {
                    if !ok {
                        break;
                    }
                    // A corrupt later part takes the same first-atlas
                    // fallback as a pack failure below, instead of
                    // propagating and killing the whole texture.
                    match decode_image(i) {
                        Ok((part, pw, ph)) => {
                            ok = packer.add(i, &part, pw, ph);
                        }
                        Err(_) => {
                            ok = false;
                        }
                    }
                }
                if ok {
                    let packed = packer.finish(frames);
                    (rgba, w, h) = (packed.rgba, packed.width, packed.height);
                    stacked = true;
                } else {
                    // Packing failed: fall back to the unpacked first atlas.
                    (rgba, w, h) = decode_image(0)?;
                }
            }
        }
        if !stacked {
            // Not stacked: the texture holds only the first atlas, so
            // frames belonging to other atlases would map onto wrong
            // regions of it. Restrict the sheet to first-atlas frames.
            frames.retain(|f| f.image_id <= 0);
        }
    }
    if rgba.len() < (w as usize) * (h as usize) * 4 {
        return Err("decoded texture is smaller than its dimensions".into());
    }
    let h_ = &tex.header;
    let sprite = sheet_frames
        .as_ref()
        .and_then(|frames| SpriteSheet::new(frames, w, h))
        .map(std::sync::Arc::new);
    // The header describes the original storage allocation. A decoded mip may already
    // be trimmed to the image dimensions, so UVs must follow the uploaded texture.
    let visible_width = u32::try_from(h_.image_width)
        .ok()
        .filter(|v| *v > 0)
        .filter(|_| !stacked)
        .unwrap_or(w)
        .min(w);
    let visible_height = u32::try_from(h_.image_height)
        .ok()
        .filter(|v| *v > 0)
        .filter(|_| !stacked)
        .unwrap_or(h)
        .min(h);
    let resolution = Vec4::new(
        w as f32,
        h as f32,
        visible_width as f32,
        visible_height as f32,
    );
    Ok(TexDecode::Image(DecodedTex {
        rgba,
        width: w,
        height: h,
        resolution,
        uv_scale: [resolution.z / resolution.x, resolution.w / resolution.y],
        format: h_.format,
        sprite,
        clamp_uvs: h_.flags & truongpaper_we_formats::tex_flags::CLAMP_UVS != 0,
    }))
}

/// Bind-group layout entries of the color-blend backdrop (group 1 of
/// `fs_layer_color`: the non-filterable scene-copy texture), shared
/// with the smoke example so its hand-built layout matches production.
pub fn color_blend_backdrop_layout_entries() -> [wgpu::BindGroupLayoutEntry; 1] {
    [wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }]
}

pub fn simple_layout_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    let vis = wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT;
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: vis,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: vis,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 2,
            visibility: vis,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        },
    ]
}

/// Bind-group layout entries of the scene bloom passes (production
/// `build_bloom`): the simple layout (uniform/texture/sampler) plus
/// binding 3, the pre-bloom scene snapshot `fs_combine` samples.
pub fn bloom_bind_group_layout_entries() -> [wgpu::BindGroupLayoutEntry; 4] {
    let [entry0, entry1, entry2] = simple_layout_entries();
    [
        entry0,
        entry1,
        entry2,
        wgpu::BindGroupLayoutEntry {
            binding: 3,
            visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
    ]
}

/// Bind-group layout entries of the particle-refract second bind
/// group (production `ensure_refract_pipeline`): scene copy and
/// normal textures plus the refract uniforms, all fragment-visible.
pub fn particle_refract_bind_group_layout_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    let tex = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    [
        tex(0),
        tex(1),
        wgpu::BindGroupLayoutEntry {
            binding: 2,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        },
    ]
}

pub fn layer_vertex_layout(attrs: &[wgpu::VertexAttribute]) -> wgpu::VertexBufferLayout<'_> {
    wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<LayerVertex>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: attrs,
    }
}

/// Production `LayerVertex` vertex attributes for the scene composite
/// pipelines (position + texcoord), shared with the smoke example so
/// its hand-built pipelines validate the exact layout production draws
/// with (mirrors [`PARTICLE_ATTRS`]).
pub const COMPOSITE_ATTRS: [wgpu::VertexAttribute; 2] =
    wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x2];
/// Production `SpriteParticleVertex` layout (68-byte stride), shared
/// with the smoke example's hand-built particle pipelines so they
/// validate the exact attributes production draws with.
pub const PARTICLE_ATTRS: [wgpu::VertexAttribute; 5] = wgpu::vertex_attr_array![
    0 => Float32x3, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4, 4 => Float32x2
];

fn run_pass(
    encoder: &mut wgpu::CommandEncoder,
    label: &str,
    view: &wgpu::TextureView,
    clear: Option<wgpu::Color>,
    f: impl FnOnce(&mut wgpu::RenderPass<'_>),
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            ops: wgpu::Operations {
                load: match clear {
                    Some(c) => wgpu::LoadOp::Clear(c),
                    None => wgpu::LoadOp::Load,
                },
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
    });
    f(&mut pass);
}

/// A texture view plus its `g_TextureNResolution` and sampler choice.
struct SlotBinding<'a> {
    view: &'a wgpu::TextureView,
    resolution: Vec4,
    repeat: bool,
}

impl SceneRenderer {
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target_format: wgpu::TextureFormat,
        scene_size: Vec2,
    ) -> Self {
        let (w, h) = clamp_scene_size(device, scene_size);
        let simple_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene_simple_bgl"),
            entries: &simple_layout_entries(),
        });
        let ubo_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene_we_ubo_bgl"),
            entries: &[simple_layout_entries()[0]],
        });
        let module = |label: &str, src: &str| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(src.to_string().into()),
            })
        };
        // Only the `fs_layer_color` pipeline is built from this shared
        // module (composite pipelines get bounded variants, see
        // `ensure_composite_pipeline`); the pipeline keeps it alive.
        let composite_module = module("scene_composite", SCENE_COMPOSITE_WGSL);
        let bloom_module = module("bloom.wgsl", crate::BLOOM_WGSL);
        let sampler = |label: &str, mode: wgpu::AddressMode| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(label),
                address_mode_u: mode,
                address_mode_v: mode,
                address_mode_w: mode,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                mipmap_filter: wgpu::FilterMode::Nearest,
                ..Default::default()
            })
        };
        let clamp_sampler = sampler("scene_clamp", wgpu::AddressMode::ClampToEdge);
        let repeat_sampler = sampler("scene_repeat", wgpu::AddressMode::Repeat);
        let (white_tex, white_view) = upload_rgba(device, queue, "scene_white", 1, 1, &[255; 4]);
        let white = GpuTexture {
            texture: white_tex,
            view: white_view,
            resolution: Vec4::ONE,
            uv_scale: [1.0, 1.0],
            sprite: None,
            tex_format: None,
            clamp_uvs: false,
        };
        let (clear_tex, clear_view) =
            upload_rgba(device, queue, "scene_transparent", 1, 1, &[0; 4]);
        let transparent = GpuTexture {
            texture: clear_tex,
            view: clear_view,
            resolution: Vec4::ONE,
            uv_scale: [1.0, 1.0],
            sprite: None,
            tex_format: None,
            clamp_uvs: false,
        };
        const SPRITE_SIZE: u32 = 32;
        let mut sprite = Vec::with_capacity((SPRITE_SIZE * SPRITE_SIZE * 4) as usize);
        for y in 0..SPRITE_SIZE {
            for x in 0..SPRITE_SIZE {
                let uv = (Vec2::new(x as f32, y as f32) + Vec2::splat(0.5)) / SPRITE_SIZE as f32;
                let falloff = (1.0 - (uv * 2.0 - Vec2::ONE).length()).max(0.0);
                sprite.extend_from_slice(&[255, 255, 255, (255.0 * falloff.powf(1.5)) as u8]);
            }
        }
        let (_, soft_particle) = upload_rgba(
            device,
            queue,
            "scene_soft_particle",
            SPRITE_SIZE,
            SPRITE_SIZE,
            &sprite,
        );
        let fullscreen_quad = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("scene_fullscreen_quad"),
            contents: bytemuck::cast_slice(&layer_quad_vertices(Vec2::splat(2.0), [1.0, 1.0])),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let quad_indices = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("scene_quad_indices"),
            contents: bytemuck::cast_slice(&QUAD_INDICES),
            usage: wgpu::BufferUsages::INDEX,
        });
        let scene = create_target(device, "scene_target", w, h, HDR_FORMAT);
        let full_frame = create_target(device, RT_FULL_FRAME_BUFFER, w, h, HDR_FORMAT);
        let color_blend_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("scene_color_blend_backdrop"),
                entries: &color_blend_backdrop_layout_entries(),
            });
        let color_blend_pipeline = Self::build_composite_pipeline(
            device,
            &composite_module,
            &[&simple_layout, &color_blend_layout],
            HDR_FORMAT,
            BlendMode::Normal,
            "fs_layer_color",
        );
        let color_blend_backdrop =
            Self::make_backdrop_group(device, &color_blend_layout, &full_frame.view);

        let mut renderer = Self {
            target_format,
            blit: Self::make_simple_draw_raw(
                device,
                &simple_layout,
                &scene.view,
                &clamp_sampler,
                SimpleUniforms::new(Mat4::IDENTITY, Vec4::ONE),
            ),
            scene,
            full_frame,
            simple_layout,
            ubo_layout,
            color_blend_layout,
            color_blend_pipeline,
            color_blend_backdrop,
            bloom_module,
            composite_pipelines: HashMap::new(),
            particle_pipelines: HashMap::new(),
            we_pass_pipelines: std::cell::RefCell::new(HashMap::new()),
            particle_refract: None,
            full_frame_stale: std::sync::atomic::AtomicBool::new(true),
            direct_draw_count: std::sync::atomic::AtomicUsize::new(0),
            clamp_sampler,
            repeat_sampler,
            white,
            transparent,
            soft_particle,
            fullscreen_quad,
            quad_indices,
            textures: HashMap::new(),
            video_textures: HashMap::new(),
            predecoded: HashMap::new(),
            used_textures: std::collections::HashSet::new(),
            failed_textures: HashMap::new(),
            layers: Vec::new(),
            group_owner: Vec::new(),
            layer_outputs: HashMap::new(),
            scaled_copy_draws: std::cell::RefCell::new(HashMap::new()),
            bloom: None,
            model3d: None,
            last_pointer: Vec2::splat(0.5),
            diagnostics: DiagnosticsLog::default(),
            fbo_bytes_left: MAX_FBO_BYTES,
            model_depth_live_synced: 0,
            particle_buffer_bytes_left: MAX_FBO_BYTES,
            puppet_cache: HashMap::new(),
            shader_vfs: None,
        };
        for blend in [
            BlendMode::Normal,
            BlendMode::Translucent,
            BlendMode::Additive,
            BlendMode::Multiply,
            BlendMode::Screen,
        ] {
            renderer.ensure_composite_pipeline(device, HDR_FORMAT, blend);
        }
        renderer.ensure_composite_pipeline(device, FBO_FORMAT, BlendMode::Normal);
        renderer.ensure_composite_pipeline(device, target_format, BlendMode::Normal);
        renderer
    }

    fn make_simple_draw_raw(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
        uniforms: SimpleUniforms,
    ) -> SimpleDraw {
        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("scene_simple_uniforms"),
            contents: bytemuck::bytes_of(&uniforms),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("scene_simple_bg"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });
        SimpleDraw {
            uniform,
            bind_group,
        }
    }

    fn make_simple_draw(&self, device: &wgpu::Device, view: &wgpu::TextureView) -> SimpleDraw {
        Self::make_simple_draw_raw(
            device,
            &self.simple_layout,
            view,
            &self.clamp_sampler,
            SimpleUniforms::new(Mat4::IDENTITY, Vec4::ONE),
        )
    }

    /// Cached scaled-copy draw for a layer-output copy (see
    /// `scaled_copy_draws`): the same (layer, sizes) pair reuses its
    /// uniform buffer + bind group across frames; the cache is
    /// cleared on load and on layer-size refresh (target rebuild).
    fn scaled_copy_draw(
        &self,
        device: &wgpu::Device,
        key: (usize, RenderTargetId, (u32, u32), (u32, u32)),
        view: &wgpu::TextureView,
    ) -> std::sync::Arc<SimpleDraw> {
        if let Ok(cache) = self.scaled_copy_draws.try_borrow() {
            if let Some(draw) = cache.get(&key) {
                return draw.clone();
            }
        }
        let draw = std::sync::Arc::new(self.make_simple_draw(device, view));
        if let Ok(mut cache) = self.scaled_copy_draws.try_borrow_mut() {
            if cache.len() >= 64 {
                cache.clear();
            }
            cache.insert(key, draw.clone());
        }
        draw
    }

    fn ensure_composite_pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        blend: BlendMode,
    ) {
        if self.composite_pipelines.contains_key(&(format, blend)) {
            return;
        }
        // Every blend gets the source-clamped variant (see
        // `blend_bounded_wgsl`): Normal/Translucent composites previously
        // kept the shared module's full-range ±65504 clamp, so a composite
        // write broke the ±32752 destination invariant for a following
        // additive draw (dst 65504 + src 32752 overflows f16 in the blend
        // unit). Only `fs_main` reads the clamp constants; the
        // `fs_layer_color` pipeline keeps the shared module and clamps its
        // own output to ±32752 in-shader instead.
        let variant = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("scene_composite_bounded"),
            source: wgpu::ShaderSource::Wgsl(
                blend_bounded_wgsl(SCENE_COMPOSITE_WGSL, blend).into(),
            ),
        });
        let module = &variant;
        let pipeline = Self::build_composite_pipeline(
            device,
            module,
            &[&self.simple_layout],
            format,
            blend,
            "fs_main",
        );
        self.composite_pipelines.insert((format, blend), pipeline);
    }

    fn build_composite_pipeline(
        device: &wgpu::Device,
        module: &wgpu::ShaderModule,
        bind_group_layouts: &[&wgpu::BindGroupLayout],
        format: wgpu::TextureFormat,
        blend: BlendMode,
        fragment: &str,
    ) -> wgpu::RenderPipeline {
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("scene_composite_layout"),
            bind_group_layouts,
            push_constant_ranges: &[],
        });
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("scene_composite"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module,
                entry_point: Some("vs_main"),
                buffers: &[layer_vertex_layout(&COMPOSITE_ATTRS)],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some(fragment),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: blend.to_wgpu_blend(),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        })
    }

    fn make_backdrop_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        view: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("scene_color_blend_backdrop"),
            layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            }],
        })
    }

    /// Builds the pipeline of `REFRACT` particles (translucent blend, scene copy as input).
    fn ensure_refract_pipeline(&mut self, device: &wgpu::Device) {
        if self.particle_refract.is_some() {
            return;
        }
        let group1 = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene_particle_refract_bgl"),
            entries: &particle_refract_bind_group_layout_entries(),
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("scene_particle_refract"),
            source: wgpu::ShaderSource::Wgsl(SCENE_PARTICLE_REFRACT_WGSL.into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("scene_particle_refract_layout"),
            bind_group_layouts: &[&self.simple_layout, &group1],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("scene_particles_refract"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<SpriteParticleVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &PARTICLE_ATTRS,
                }],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: HDR_FORMAT,
                    // The refracted colour already carries the scene's alpha: keep the destination alpha.
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::SrcAlpha,
                            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::Zero,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        self.particle_refract = Some((group1, pipeline));
    }

    fn ensure_particle_pipeline(&mut self, device: &wgpu::Device, blend: BlendMode) {
        if self.particle_pipelines.contains_key(&blend) {
            return;
        }
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("scene_particle_layout"),
            bind_group_layouts: &[&self.simple_layout],
            push_constant_ranges: &[],
        });
        // Every blend gets the source-clamped variant (see
        // `blend_bounded_wgsl`): normal/translucent particle writes clamp
        // to ±32752 too, upholding the dst invariant for a following
        // additive draw. The pipeline keeps the module alive itself.
        let variant = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("scene_particles_bounded"),
            source: wgpu::ShaderSource::Wgsl(blend_bounded_wgsl(SCENE_PARTICLE_WGSL, blend).into()),
        });
        let module = &variant;
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("scene_particles"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module,
                entry_point: Some("vs_main"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<SpriteParticleVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &PARTICLE_ATTRS,
                }],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: HDR_FORMAT,
                    blend: blend.to_wgpu_blend(),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        self.particle_pipelines.insert(blend, pipeline);
    }

    /// Folds the model resources' live extra-depth charges into the
    /// aggregate FBO budget: allocations/evictions inside model draws
    /// move only the model's own live total, so before any allocation
    /// here reads `fbo_bytes_left`, deduct (or refund) the delta since
    /// the last sync. Without this, retained depth targets sat outside
    /// `MAX_FBO_BYTES` while other targets spent the same bytes again.
    fn sync_model_depth_charges(&mut self) {
        let live = self
            .model3d
            .as_ref()
            .map(|m| m.depth_charged_live())
            .unwrap_or(0);
        if live > self.model_depth_live_synced {
            self.fbo_bytes_left = self
                .fbo_bytes_left
                .saturating_sub(live - self.model_depth_live_synced);
        } else if live < self.model_depth_live_synced {
            self.fbo_bytes_left = self
                .fbo_bytes_left
                .saturating_add(self.model_depth_live_synced - live)
                .min(MAX_FBO_BYTES);
        }
        self.model_depth_live_synced = live;
    }

    /// Refreshes the model depth sub-budget from the aggregate remainder
    /// after syncing live charges in: `fbo_bytes_left` is net of the
    /// live charges at this point, and `set_depth_budget` expects the
    /// external gross remainder (it subtracts the live total itself),
    /// so pass `net + live`. The model's remaining allowance then
    /// equals the aggregate remainder — never forgiving retained depth.
    fn refresh_model_depth_budget(&mut self) {
        self.sync_model_depth_charges();
        if let Some(m) = &self.model3d {
            let live = m.depth_charged_live();
            m.set_depth_budget(self.fbo_bytes_left.saturating_add(live));
        }
    }

    /// Takes `w x h` of `format` from the scene's render-target byte budget, scaling it down
    /// when the budget runs short. Returns the size to allocate, or `None` when the
    /// budget is exhausted — funding a 1px target at zero budget would allocate
    /// past the cap on every call.
    fn budget_fbo(
        &mut self,
        device: &wgpu::Device,
        w: u32,
        h: u32,
        format: wgpu::TextureFormat,
    ) -> Option<(u32, u32)> {
        self.sync_model_depth_charges();
        if self.fbo_bytes_left == 0 {
            return None;
        }
        let bpp = u64::from(format.block_copy_size(None).unwrap_or(8)).max(1);
        let (mut w, mut h) = fit_extent(
            w,
            h,
            device.limits().max_texture_dimension_2d,
            MAX_TARGET_PIXELS,
        );
        let left_px = self.fbo_bytes_left / bpp;
        if left_px == 0 {
            return None;
        }
        if u64::from(w) * u64::from(h) > left_px {
            (w, h) = fit_extent(w, h, u32::MAX, left_px);
            // `fit_extent` keeps both sides >= 1, so a very elongated target can
            // still overshoot the pixel budget by rounding; clamp directly.
            if u64::from(w) * u64::from(h) > left_px {
                let scale = (left_px as f64 / (u64::from(w) * u64::from(h)) as f64).sqrt();
                w = (((w as f64 * scale).floor()) as u32).max(1);
                h = (((h as f64 * scale).floor()) as u32).max(1);
                if u64::from(w) * u64::from(h) > left_px {
                    if w >= h {
                        w = ((left_px / u64::from(h.max(1))).max(1)) as u32;
                    } else {
                        h = ((left_px / u64::from(w.max(1))).max(1)) as u32;
                    }
                }
            }
        }
        self.fbo_bytes_left = self
            .fbo_bytes_left
            .saturating_sub(u64::from(w) * u64::from(h) * bpp);
        Some((w, h))
    }

    /// Returns a replaced target's bytes to the FBO budget (capped at
    /// the scene total), so a live resize re-charges only the delta
    /// instead of draining the budget on every size change.
    fn refund_fbo_bytes(&mut self, w: u32, h: u32, format: wgpu::TextureFormat) {
        self.sync_model_depth_charges();
        let bpp = u64::from(format.block_copy_size(None).unwrap_or(8)).max(1);
        let bytes = u64::from(w) * u64::from(h) * bpp;
        self.fbo_bytes_left = self.fbo_bytes_left.saturating_add(bytes).min(MAX_FBO_BYTES);
    }

    /// Shader-comment `default` textures for the base pass's empty
    /// slots, resolved like effect passes (`effect_chain`): the base
    /// material's first-pass shader names a default per sampler slot,
    /// and a slot with no authored texture samples it (combo-gated
    /// defaults stay excluded inside `shader_default_textures`, so
    /// their combo stays off). Empty = the slot index is past the
    /// authored list or holds `None`.
    fn base_default_slots(
        vfs: &WeVirtualFileSystem,
        texture_paths: &[Option<String>],
        material: Option<&MaterialFile>,
    ) -> Vec<(u32, String)> {
        let Some(mpass) = material.and_then(|m| m.passes.first()) else {
            return Vec::new();
        };
        shader_default_textures(vfs, &mpass.shader)
            .into_iter()
            .filter(|(slot, _)| {
                texture_paths
                    .get(*slot as usize)
                    .is_none_or(|p| p.is_none())
            })
            .collect()
    }

    /// Inserts one base-pass default-texture binding for `slot` when
    /// the slot is still empty, classified exactly like an authored
    /// `texture_paths` slot (full-frame / other-layer composite /
    /// own-composite white / other `_rt_` white / asset).
    fn insert_base_default_binding<'a>(
        &'a self,
        bindings: &mut BTreeMap<u32, SlotBinding<'a>>,
        layer: &SceneLayer,
        targets: &'a HashMap<RenderTargetId, GpuTarget>,
        plan: &'a EffectChainPlan,
        slot: u32,
        raw: &str,
    ) {
        let raw = raw.trim();
        let b = if raw == RT_FULL_FRAME_BUFFER {
            self.target_binding(
                &RenderTargetId::FullFrame,
                targets,
                plan.all_fbos()
                    .find(|f| f.id == RenderTargetId::FullFrame)
                    .and_then(|f| f.uvs),
            )
        } else if let Some(id) = parse_layer_composite(raw) {
            if Some(id) == layer.id {
                self.white_binding()
            } else {
                self.target_binding(
                    &RenderTargetId::LayerOutput(id),
                    targets,
                    plan.all_fbos()
                        .find(|f| f.id == RenderTargetId::LayerOutput(id))
                        .and_then(|f| f.uvs),
                )
            }
        } else if raw.starts_with("_rt_") {
            self.white_binding()
        } else {
            self.asset_binding(&material_texture_path(raw))
        };
        bindings.entry(slot).or_insert(b);
    }

    /// Image-layer base-pass slot bindings against `targets` — the same
    /// classification `load_effect_layer` builds at load (full-frame /
    /// other-layer composite / own-white / asset), factored out so a
    /// live resize rebinds identically.
    fn base_slot_bindings<'a>(
        &'a self,
        layer: &'a SceneLayer,
        targets: &'a HashMap<RenderTargetId, GpuTarget>,
        plan: &'a EffectChainPlan,
        default_slots: &[(u32, String)],
    ) -> BTreeMap<u32, SlotBinding<'a>> {
        let mut bindings = BTreeMap::new();
        let SceneLayerKind::Image { texture_paths, .. } = &layer.kind else {
            return bindings;
        };
        for (slot, path) in texture_paths.iter().enumerate().take(8) {
            if let Some(p) = path {
                let b = if p == RT_FULL_FRAME_BUFFER {
                    self.target_binding(
                        &RenderTargetId::FullFrame,
                        targets,
                        plan.all_fbos()
                            .find(|f| f.id == RenderTargetId::FullFrame)
                            .and_then(|f| f.uvs),
                    )
                } else if let Some(id) = parse_layer_composite(p) {
                    if Some(id) == layer.id {
                        self.white_binding()
                    } else {
                        self.target_binding(
                            &RenderTargetId::LayerOutput(id),
                            targets,
                            plan.all_fbos()
                                .find(|f| f.id == RenderTargetId::LayerOutput(id))
                                .and_then(|f| f.uvs),
                        )
                    }
                } else if p.starts_with("_rt_") {
                    self.white_binding()
                } else {
                    self.asset_binding(p)
                };
                bindings.insert(slot as u32, b);
            }
        }
        // Empty slots take the shader-comment defaults recorded at
        // load, so a live rebind matches the load-time bindings.
        for (slot, raw) in default_slots {
            self.insert_base_default_binding(&mut bindings, layer, targets, plan, *slot, raw);
        }
        bindings
    }

    /// Rebuilds a pass's texture bind group (same pipeline layout and
    /// reflected slots as at load) against current target views, and
    /// refreshes the pass's per-slot resolution uniforms.
    fn rebind_pass_texture_bind_group(
        &self,
        device: &wgpu::Device,
        pass: &mut GpuPass,
        bindings: &BTreeMap<u32, SlotBinding<'_>>,
    ) {
        let layout = pass.pipeline.get_bind_group_layout(1);
        let white = self.white_binding();
        let mut entries = Vec::with_capacity(pass.texture_slots.len() * 2);
        for &slot in &pass.texture_slots {
            let b = bindings.get(&slot).unwrap_or(&white);
            if let Some(r) = pass.resolutions.get_mut(slot as usize) {
                *r = b.resolution;
            }
            entries.push(wgpu::BindGroupEntry {
                binding: slot,
                resource: wgpu::BindingResource::TextureView(b.view),
            });
            entries.push(wgpu::BindGroupEntry {
                binding: slot + WE_SAMPLER_BINDING_OFFSET,
                resource: wgpu::BindingResource::Sampler(if b.repeat {
                    &self.repeat_sampler
                } else {
                    &self.clamp_sampler
                }),
            });
        }
        pass.texture_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("scene_we_textures_bg_rebind"),
            layout: &layout,
            entries: &entries,
        });
    }

    /// Rebinds every bind group of `fx` that references a render target
    /// (`base`/pass texture groups, copy/composite simple draws, the
    /// plain-copy base) against the current targets — used after target
    /// recreation on a live size change, for this layer and (when a
    /// referenced layer's output was replaced) for every layer.
    fn rebind_effect_layer(
        &self,
        device: &wgpu::Device,
        layer: &SceneLayer,
        fx: &mut GpuEffectLayer,
    ) {
        // Plain-copy base view (slot-0 composite/full-frame/asset rules
        // mirror `load_effect_layer`'s fallback selection).
        let base_copy_view: Option<&wgpu::TextureView> = if fx.base_copy.is_some() {
            if fx.samples_scene {
                Some(&self.full_frame.view)
            } else if let SceneLayerKind::Image { texture_paths, .. } = &layer.kind {
                let tex0 = texture_paths
                    .first()
                    .cloned()
                    .flatten()
                    .and_then(|p| self.textures.get(&p));
                let named = texture_paths
                    .first()
                    .is_some_and(|p| p.as_deref().is_some_and(|p| !p.starts_with("_rt_")));
                let slot0_full_frame =
                    matches!(texture_paths.first(), Some(Some(p)) if p == RT_FULL_FRAME_BUFFER);
                let slot0_composite = texture_paths
                    .first()
                    .and_then(|p| p.as_deref())
                    .and_then(parse_layer_composite)
                    .filter(|id| Some(*id) != layer.id)
                    .and_then(|id| self.layer_outputs.get(&id))
                    .map(|t| &t.view);
                let fallback = if slot0_full_frame {
                    &self.full_frame.view
                } else if let Some(view) = slot0_composite {
                    view
                } else if named {
                    &self.transparent.view
                } else {
                    &self.white.view
                };
                Some(tex0.map(|t| &t.view).unwrap_or(fallback))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(view) = base_copy_view {
            fx.base_copy = Some(self.make_simple_draw(device, view));
        }
        let GpuEffectLayer {
            plan,
            targets,
            base,
            steps,
            base_default_slots,
            direct,
            direct_base_pending,
            targets_retried: targets_retried_flag,
            ..
        } = fx;
        // Consume the target-retry flag up front (see the rebuild
        // below); it is re-set at the end of the rebuild when any
        // degraded step remains, so a failed rebuild retries on the
        // next rebind instead of being lost.
        let targets_retried = *targets_retried_flag;
        *targets_retried_flag = false;
        // Direct-base rebuild (see `direct_base_pending`): rebuild
        // the load-time direct base pass for FboA now that the
        // retry allocated it, and only then clear `direct`. Any
        // failure (no FboA yet, no shader VFS, no material pass,
        // compile error) keeps the direct draw and the pending
        // flag, so the next resize retries instead of drawing the
        // mismatched pipeline into the FBO.
        if *direct_base_pending {
            let fboa_ready = targets.contains_key(&RenderTargetId::FboA)
                || !plan_uses_target(plan, &RenderTargetId::FboA);
            let mut cleared = false;
            if fboa_ready {
                if base.is_none() {
                    // Plain-copy base: no baked pipeline format/blend
                    // to rebuild (its draw rebinds above).
                    cleared = true;
                } else if let Some(vfs) = self.shader_vfs.as_deref() {
                    if let SceneLayerKind::Image {
                        material,
                        texture_paths,
                        ..
                    } = &layer.kind
                    {
                        if let Some(mpass) = material.as_ref().and_then(|m| m.passes.first()) {
                            let bindings =
                                self.base_slot_bindings(layer, targets, plan, base_default_slots);
                            let tex0 = texture_paths
                                .first()
                                .cloned()
                                .flatten()
                                .and_then(|p| self.textures.get(&p));
                            let tex0_format = tex0.and_then(|t| t.tex_format);
                            if let Ok(mut rebuilt) = self.build_we_pass(
                                device,
                                vfs,
                                &mpass.shader,
                                &mpass.combos,
                                &mpass.constantshadervalues,
                                &bindings,
                                tex0_format,
                                RenderTargetId::FboA,
                                FBO_FORMAT,
                                BlendMode::Normal,
                            ) {
                                rebuilt.sprite = tex0.and_then(|t| t.sprite.clone());
                                if let (Some(d), Some(t)) = (
                                    plan.all_fbos().find(|f| f.id == RenderTargetId::FboA),
                                    targets.get(&RenderTargetId::FboA),
                                ) {
                                    rebuilt.texel_scale =
                                        shrink_ratio((d.width, d.height), (t.width, t.height));
                                }
                                *base = Some(rebuilt);
                                cleared = true;
                            }
                        }
                    }
                }
            }
            if cleared {
                *direct = None;
                *direct_base_pending = false;
            }
        }
        if let Some(pass) = base.as_mut() {
            let bindings = self.base_slot_bindings(layer, targets, plan, base_default_slots);
            self.rebind_pass_texture_bind_group(device, pass, &bindings);
            if let (Some(d), Some(t)) = (
                plan.all_fbos().find(|f| f.id == RenderTargetId::FboA),
                targets.get(&RenderTargetId::FboA),
            ) {
                pass.texel_scale = shrink_ratio((d.width, d.height), (t.width, t.height));
            }
        }
        // Target-retry rebuild: steps degraded at load because their
        // target allocation budget-failed (`Pass(None)`, or a
        // passthrough `Copy` of the pre-effect buffer for a failed
        // effect) rebuild for real now that the retry allocated the
        // target. Gated on `targets_retried` (set only by a successful
        // retry allocation in `refresh_effect_layer_size`) so plain
        // rebinds never recompile unrelated broken passes; a rebuild
        // that still fails keeps the degraded step for the next retry.
        if targets_retried {
            if let Some(vfs) = self.shader_vfs.as_deref() {
                let target_format = |id: &RenderTargetId| match id {
                    RenderTargetId::FullFrame | RenderTargetId::Scene => Some(HDR_FORMAT),
                    other => targets.get(other).map(|t: &GpuTarget| t.format),
                };
                let mut rebuilt_effects: std::collections::HashSet<usize> = Default::default();
                // All-or-nothing PER EFFECT: stage every degraded pass
                // of an effect first and commit only when ALL of them
                // rebuild — committing pass-by-pass left a half-real
                // chain running (real early passes feeding degraded
                // downstream steps) when a later pass still failed.
                let mut degraded_by_effect: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
                for (idx, (gpu_step, plan_step)) in steps.iter().zip(plan.steps.iter()).enumerate()
                {
                    let EffectStep::Pass(p) = plan_step else {
                        continue;
                    };
                    if !matches!(gpu_step, GpuStep::Pass(None) | GpuStep::Copy { .. }) {
                        continue;
                    }
                    degraded_by_effect
                        .entry(p.effect_index)
                        .or_default()
                        .push(idx);
                }
                for (effect_index, indices) in degraded_by_effect {
                    let mut staged: Vec<(usize, Box<GpuStep>)> = Vec::new();
                    let mut all_built = true;
                    for &idx in &indices {
                        let EffectStep::Pass(p) = &plan.steps[idx] else {
                            all_built = false;
                            break;
                        };
                        let Some(fmt) = target_format(&p.target) else {
                            all_built = false;
                            break;
                        };
                        let mut bindings: BTreeMap<u32, SlotBinding<'_>> = BTreeMap::new();
                        for (slot, b) in &p.textures {
                            bindings.insert(
                                *slot,
                                match b {
                                    TextureBinding::Target(id) => self.target_binding(
                                        id,
                                        targets,
                                        plan.all_fbos().find(|f| &f.id == id).and_then(|f| f.uvs),
                                    ),
                                    TextureBinding::Asset(path) => self.asset_binding(path),
                                },
                            );
                        }
                        let tex0_format = match p.textures.get(&0) {
                            Some(TextureBinding::Asset(path)) => {
                                self.textures.get(path).and_then(|t| t.tex_format)
                            }
                            _ => None,
                        };
                        match self.build_we_pass(
                            device,
                            vfs,
                            &p.shader,
                            &p.combos,
                            &p.constants,
                            &bindings,
                            tex0_format,
                            p.target.clone(),
                            fmt,
                            p.blending,
                        ) {
                            Ok(mut pass) => {
                                pass.effect_index = p.effect_index;
                                pass.pass_index = p.pass_index;
                                if let (Some(d), Some(t)) = (
                                    plan.all_fbos().find(|f| f.id == p.target),
                                    targets.get(&p.target),
                                ) {
                                    pass.texel_scale =
                                        shrink_ratio((d.width, d.height), (t.width, t.height));
                                }
                                staged.push((idx, Box::new(GpuStep::Pass(Some(Box::new(pass))))));
                            }
                            Err(_) => {
                                all_built = false;
                                break;
                            }
                        }
                    }
                    if all_built && staged.len() == indices.len() {
                        for (idx, step) in staged {
                            steps[idx] = *step;
                        }
                        rebuilt_effects.insert(effect_index);
                    }
                }
                if !rebuilt_effects.is_empty() {
                    // Restore planned copies for effects whose passes
                    // are whole again (every pass step is a real pass):
                    // copies degraded to passthrough/`Pass(None)` ride
                    // only on failed effects at load.
                    let complete: std::collections::HashSet<usize> = rebuilt_effects
                        .iter()
                        .copied()
                        .filter(|ei| {
                            plan.steps
                                .iter()
                                .zip(steps.iter())
                                .all(|(ps, gs)| match ps {
                                    EffectStep::Pass(p) if p.effect_index == *ei => {
                                        matches!(gs, GpuStep::Pass(Some(_)))
                                    }
                                    _ => true,
                                })
                        })
                        .collect();
                    for (gpu_step, plan_step) in steps.iter_mut().zip(plan.steps.iter()) {
                        let EffectStep::Copy {
                            source,
                            target,
                            effect_index,
                            ..
                        } = plan_step
                        else {
                            continue;
                        };
                        if !complete.contains(effect_index) {
                            continue;
                        }
                        let degraded = matches!(gpu_step, GpuStep::Pass(None))
                            || matches!(gpu_step, GpuStep::Copy { source: s, .. } if s != source);
                        if degraded {
                            *gpu_step = GpuStep::Copy {
                                draw: self.make_simple_draw(
                                    device,
                                    self.target_binding(source, targets, None).view,
                                ),
                                source: source.clone(),
                                target: target.clone(),
                            };
                        }
                    }
                }
            }
        }
        if targets_retried {
            // Re-set the flag when any degraded step remains (a
            // failed pass rebuild, a missing target format, or no
            // shader VFS this rebind): consuming it unconditionally
            // lost the retry — the next resize's recreate job is not
            // a retry allocation, so nothing ever re-set it and the
            // steps stayed degraded forever.
            let still_degraded = steps.iter().zip(plan.steps.iter()).any(
                |(gpu_step, plan_step)| match plan_step {
                    EffectStep::Pass(_) => matches!(gpu_step, GpuStep::Pass(None)),
                    EffectStep::Copy { source, .. } => {
                        matches!(gpu_step, GpuStep::Pass(None))
                            || matches!(gpu_step, GpuStep::Copy { source: s, .. } if s != source)
                    }
                    _ => false,
                },
            );
            if still_degraded {
                *targets_retried_flag = true;
            }
        }
        for (gpu_step, plan_step) in steps.iter_mut().zip(plan.steps.iter()) {
            match gpu_step {
                GpuStep::Copy { draw, source, .. } | GpuStep::Composite { draw, source, .. } => {
                    *draw = self
                        .make_simple_draw(device, self.target_binding(source, targets, None).view);
                }
                GpuStep::Pass(Some(pass)) => {
                    if let EffectStep::Pass(p) = plan_step {
                        let mut bindings: BTreeMap<u32, SlotBinding<'_>> = BTreeMap::new();
                        for (slot, b) in &p.textures {
                            bindings.insert(
                                *slot,
                                match b {
                                    TextureBinding::Target(id) => self.target_binding(
                                        id,
                                        targets,
                                        plan.all_fbos().find(|f| &f.id == id).and_then(|f| f.uvs),
                                    ),
                                    TextureBinding::Asset(path) => self.asset_binding(path),
                                },
                            );
                        }
                        self.rebind_pass_texture_bind_group(device, pass, &bindings);
                        if let (Some(d), Some(t)) = (
                            plan.all_fbos().find(|f| f.id == p.target),
                            targets.get(&p.target),
                        ) {
                            pass.texel_scale =
                                shrink_ratio((d.width, d.height), (t.width, t.height));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Resolves one recorded model texture slot source to its current
    /// view (layer output / asset), falling back like the load path
    /// (`white` for diffuse, `transparent` for mask) when unresolvable.
    fn model_slot_view<'a>(
        &'a self,
        source: &'a Option<ModelTextureSource>,
        fallback: &'a wgpu::TextureView,
    ) -> &'a wgpu::TextureView {
        match source {
            Some(ModelTextureSource::LayerOutput(id)) => self
                .layer_outputs
                .get(id)
                .map(|t| &t.view)
                .unwrap_or(fallback),
            Some(ModelTextureSource::FullFrame) => &self.full_frame.view,
            Some(ModelTextureSource::Asset(path)) => {
                self.textures.get(path).map(|t| &t.view).unwrap_or(fallback)
            }
            None => fallback,
        }
    }

    /// Rebuilds a model layer's bind group against current views after a
    /// referenced layer output was replaced on a live resize (the
    /// load-time diffuse/mask views would otherwise sample the retired
    /// target).
    fn rebind_model_layer(&self, device: &wgpu::Device, model: &mut GpuModel) {
        let Some(res) = &self.model3d else {
            return;
        };
        let sources = model.texture_sources().clone();
        let diffuse = self.model_slot_view(&sources[0], &self.white.view);
        let mask = self.model_slot_view(&sources[1], &self.transparent.view);
        res.rebind_model(device, model, diffuse, mask);
    }

    /// Rebuilds every particle set's draw bind group (and refract group)
    /// against current views after a referenced layer output was
    /// replaced on a live resize, mirroring the load-time resolution
    /// (asset texture / `_rt_` slot / soft-dot fallback).
    fn rebind_particles(&self, device: &wgpu::Device, ps: &mut GpuParticles) {
        for set in &mut ps.sets {
            let view = match set.tex_path.as_deref() {
                Some(p) => self
                    .textures
                    .get(p)
                    .map(|t| &t.view)
                    .unwrap_or(&self.transparent.view),
                None => match set.slot0_rt_kind {
                    Some(k) => self.rt_slot_view(k).unwrap_or(&self.transparent.view),
                    None if set.slot0_is_rt => &self.transparent.view,
                    None => &self.soft_particle,
                },
            };
            set.draw = Self::make_simple_draw_raw(
                device,
                &self.simple_layout,
                view,
                &self.clamp_sampler,
                SimpleUniforms::new(Mat4::IDENTITY, Vec4::ONE),
            );
            if let Some(r) = set.refract.as_mut() {
                let normal_view = match r.normal_path.as_deref() {
                    Some(p) => self
                        .textures
                        .get(p)
                        .map(|t| &t.view)
                        .or_else(|| r.normal_rt_kind.and_then(|k| self.rt_slot_view(k))),
                    None => r.normal_rt_kind.and_then(|k| self.rt_slot_view(k)),
                };
                let new_group = match (&self.particle_refract, normal_view, &r.params) {
                    (Some((layout, _)), Some(normal_view), Some(params)) => {
                        Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("scene_particle_refract_bg_rebind"),
                            layout,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: wgpu::BindingResource::TextureView(normal_view),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu::BindingResource::TextureView(
                                        &self.full_frame.view,
                                    ),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 2,
                                    resource: params.as_entire_binding(),
                                },
                            ],
                        }))
                    }
                    _ => None,
                };
                r.group = new_group;
            }
        }
    }

    /// Rebuilds a layer's plan targets, group target, layer output and
    /// quads at `new_size` after a live `transform.size` change (the
    /// baked sizes were only ever correct until reload). Returns true
    /// when the layer's referenced output target was replaced, so
    /// referencing layers rebind too.
    fn refresh_effect_layer_size(
        &mut self,
        device: &wgpu::Device,
        li: usize,
        layer: &SceneLayer,
        new_size: (u32, u32),
    ) -> bool {
        let Some(GpuLayer::Effects(mut fx)) = self.layers[li].take() else {
            return false;
        };
        // Targets are rebuilt below: cached scaled-copy draws bind the
        // old source views and must not survive the resize.
        self.scaled_copy_draws.borrow_mut().clear();
        let mut output_replaced = false;
        fx.plan.resize(new_size.0, new_size.1);
        fx.baked_size = new_size;
        // Two-pass rebuild mirroring load allocation order: pass 1
        // refunds every SHRINKING allocation first so growers charge
        // against the freed budget; pass 2 allocates in load order —
        // referenced layer output, then plan FBOs in plan order, then
        // the group target. The old interleaved HashMap-order loop
        // could starve a grower behind an arbitrary shrinker and
        // allocate 1px fallbacks despite the total fitting.
        enum RebuildKind {
            Output,
            Target(RenderTargetId),
            Group,
        }
        struct RebuildJob {
            kind: RebuildKind,
            old_w: u32,
            old_h: u32,
            old_format: wgpu::TextureFormat,
            new_w: u32,
            new_h: u32,
            new_format: wgpu::TextureFormat,
            refunded: bool,
            /// True when the old allocation was missing (load-time
            /// budget failure): the allocation is retried on this
            /// shrink, but only inserted when the budget now fits —
            /// a still-exhausted budget keeps it missing for the next
            /// shrink instead of inserting a 1px stand-in.
            retry: bool,
        }
        let alloc_bytes = |w: u32, h: u32, format: wgpu::TextureFormat| -> u64 {
            let bpp = u64::from(format.block_copy_size(None).unwrap_or(8)).max(1);
            u64::from(w) * u64::from(h) * bpp
        };
        let mut jobs: Vec<RebuildJob> = Vec::new();
        let old_output = layer.id.and_then(|id| self.layer_outputs.remove(&id));
        if let Some(old) = &old_output {
            jobs.push(RebuildJob {
                kind: RebuildKind::Output,
                old_w: old.width,
                old_h: old.height,
                old_format: FBO_FORMAT,
                new_w: fx.plan.width,
                new_h: fx.plan.height,
                new_format: FBO_FORMAT,
                refunded: false,
                retry: false,
            });
        } else if fx.output_desired && layer.id.is_some() {
            // Load-time budget failure left no output entry: retry
            // the desired allocation now that shrinking jobs refund
            // first (pass 1) — it may fit this time. Populated even
            // when `fx.direct` is set: a direct layer is only direct
            // because `direct_draw_blend` saw no output entry at load
            // (its budget failure), so gating the retry on
            // `direct.is_none()` starved it forever.
            jobs.push(RebuildJob {
                kind: RebuildKind::Output,
                old_w: 0,
                old_h: 0,
                old_format: FBO_FORMAT,
                new_w: fx.plan.width,
                new_h: fx.plan.height,
                new_format: FBO_FORMAT,
                refunded: false,
                retry: true,
            });
        }
        let old_targets = std::mem::take(&mut fx.targets);
        // Targets dropped from the resized plan refund outright (no job).
        for (id, old) in &old_targets {
            if !fx.plan.all_fbos().any(|d| &d.id == id) {
                self.refund_fbo_bytes(old.width, old.height, old.format);
            }
        }
        // Plan FBOs recreate the targets allocated at load, in plan
        // order — plus DESIRED targets whose load allocation failed
        // the budget (absent from `old_targets`): the desire is the
        // load-time predicate recomputed on the resized plan
        // (`direct` layers allocate no FBOs; unused FBOs never did),
        // and the retry joins pass 2 in plan order after shrinkers
        // refunded in pass 1.
        for desc in fx.plan.all_fbos() {
            // Direct layers allocate no FBOs — except a pending
            // direct-base rebuild (`direct_base_pending`): its FboA
            // was allocated by the pending block below on an earlier
            // resize, and skipping the job here DROPPED that target
            // (taken into `old_targets` above, neither refunded —
            // it is in-plan — nor reinserted: a budget leak) and
            // stranded the pending rebuild with no FboA to retry
            // against. Pending layers recreate/retry plan targets
            // like non-direct ones until the rebind clears `direct`.
            if (fx.direct.is_some() && !fx.direct_base_pending)
                || !plan_uses_target(&fx.plan, &desc.id)
            {
                continue;
            }
            match old_targets.get(&desc.id) {
                Some(old) => jobs.push(RebuildJob {
                    kind: RebuildKind::Target(desc.id.clone()),
                    old_w: old.width,
                    old_h: old.height,
                    old_format: old.format,
                    new_w: desc.width,
                    new_h: desc.height,
                    new_format: desc.format,
                    refunded: false,
                    retry: false,
                }),
                None => jobs.push(RebuildJob {
                    kind: RebuildKind::Target(desc.id.clone()),
                    old_w: 0,
                    old_h: 0,
                    old_format: desc.format,
                    new_w: desc.width,
                    new_h: desc.height,
                    new_format: desc.format,
                    refunded: false,
                    retry: true,
                }),
            }
        }
        // Composition group target (+ its base draw, which binds it).
        if let Some(group) = fx.group.as_ref() {
            jobs.push(RebuildJob {
                kind: RebuildKind::Group,
                old_w: group.target.width,
                old_h: group.target.height,
                old_format: HDR_FORMAT,
                new_w: fx.plan.width,
                new_h: fx.plan.height,
                new_format: HDR_FORMAT,
                refunded: false,
                retry: false,
            });
        }
        // Pass 1: refund shrinkers first.
        for job in &mut jobs {
            if alloc_bytes(job.new_w, job.new_h, job.new_format)
                < alloc_bytes(job.old_w, job.old_h, job.old_format)
            {
                self.refund_fbo_bytes(job.old_w, job.old_h, job.old_format);
                job.refunded = true;
            }
        }
        // Pass 2: refund-then-charge the rest and allocate, in order.
        let mut output_retry_populated = false;
        for job in jobs {
            if !job.refunded {
                self.refund_fbo_bytes(job.old_w, job.old_h, job.old_format);
            }
            let allocated = self.budget_fbo(device, job.new_w, job.new_h, job.new_format);
            if job.retry && allocated.is_none() {
                // Budget still exhausted: keep the retry missing for
                // the next shrink instead of inserting a 1px stand-in
                // that budget-failed entries never had at load.
                continue;
            }
            let (w, h) = allocated.unwrap_or((1, 1));
            if job.retry
                && allocated.is_some()
                && matches!(job.kind, RebuildKind::Target(_) | RebuildKind::Output)
            {
                // A previously-missing target now exists: degraded
                // steps (`Pass(None)`/passthrough copies) rebuild in
                // the rebind below.
                fx.targets_retried = true;
            }
            let retry_populated = job.retry && allocated.is_some();
            match job.kind {
                RebuildKind::Output => {
                    if let Some(id) = layer.id {
                        self.layer_outputs.insert(
                            id,
                            create_target(device, "scene_layer_output", w, h, FBO_FORMAT),
                        );
                        output_replaced = true;
                        if retry_populated {
                            output_retry_populated = true;
                        }
                    }
                }
                RebuildKind::Target(id) => {
                    let label = format!("{}:{:?}", layer.key(), id);
                    fx.targets
                        .insert(id, create_target(device, &label, w, h, job.new_format));
                }
                RebuildKind::Group => {
                    if let Some(group) = fx.group.as_mut() {
                        group.target = create_target(device, "scene_group", w, h, HDR_FORMAT);
                        group.base = self.make_simple_draw(device, &group.target.view);
                    }
                }
            }
        }
        // A retry-populated output ends the direct-draw fallback —
        // but only once the base pass is rebuilt for FboA in the
        // rebind below: clearing `fx.direct` here drew the
        // load-time direct pipeline (HDR format + direct blend)
        // into FboA. Mark pending and allocate the plan targets
        // the job build skipped under the direct gate; the rebind
        // rebuilds the base pass and clears `direct` on success.
        // Retryable: an already-pending layer whose FboA allocation
        // or base rebuild failed last resize re-enters here on every
        // resize (not only on the output-retry resize), allocating
        // any still-missing target — budget failures charge nothing,
        // so a failed retry leaks nothing and simply stays pending.
        if (output_retry_populated || fx.direct_base_pending) && fx.direct.is_some() {
            fx.direct_base_pending = true;
            let missing: Vec<(RenderTargetId, u32, u32, wgpu::TextureFormat)> = fx
                .plan
                .all_fbos()
                .filter(|desc| {
                    !fx.targets.contains_key(&desc.id) && plan_uses_target(&fx.plan, &desc.id)
                })
                .map(|desc| (desc.id.clone(), desc.width, desc.height, desc.format))
                .collect();
            for (id, w, h, format) in missing {
                if let Some((w, h)) = self.budget_fbo(device, w, h, format) {
                    let label = format!("{}:{:?}", layer.key(), id);
                    fx.targets
                        .insert(id, create_target(device, &label, w, h, format));
                    fx.targets_retried = true;
                }
            }
        }
        // Quads at the new size (sprite-sheet plain-copy fallback keeps
        // frame 0's rect, recomputed at the new size like at load).
        let layer_size = Vec2::new(new_size.0 as f32, new_size.1 as f32);
        let tex0 = match &layer.kind {
            SceneLayerKind::Image { texture_paths, .. } => texture_paths
                .first()
                .cloned()
                .flatten()
                .and_then(|p| self.textures.get(&p)),
            _ => None,
        };
        let base_uv = tex0
            .filter(|t| t.sprite.is_none())
            .map(|t| t.uv_scale)
            .unwrap_or([1.0, 1.0]);
        let base_vertices = if fx.base.is_none() {
            match tex0.and_then(|t| t.sprite.clone()) {
                Some(sheet) => sprite_frame_quad(layer_size, &sheet, 0),
                None => layer_quad_vertices(layer_size, base_uv),
            }
        } else {
            layer_quad_vertices(layer_size, base_uv)
        };
        fx.base_quad = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("scene_layer_base_quad"),
            contents: bytemuck::cast_slice(&base_vertices),
            usage: wgpu::BufferUsages::VERTEX,
        });
        fx.effect_quad = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("scene_layer_effect_quad"),
            contents: bytemuck::cast_slice(&layer_quad_vertices(layer_size, [1.0, 1.0])),
            usage: wgpu::BufferUsages::VERTEX,
        });
        self.rebind_effect_layer(device, layer, &mut fx);
        self.layers[li] = Some(GpuLayer::Effects(fx));
        // The model depth sub-budget is a load-time snapshot of
        // `fbo_bytes_left`; a resize refund/charge above moves the real
        // remainder, so refresh it or later depth growth spends against
        // the stale (pre-resize) figure and can push the aggregate past
        // `MAX_FBO_BYTES`. The refresh syncs live model depth charges
        // into the aggregate first (and `set_depth_budget` subtracts
        // them again on its side), so retained depth targets are never
        // forgiven by the overwrite.
        self.refresh_model_depth_budget();
        output_replaced
    }

    /// Loads a `.tex` asset into the cache. Returns `false` on failure (the failure is
    /// negative-cached for the rest of this load so repeat layers do not re-decode).
    fn ensure_texture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        vfs: &WeVirtualFileSystem,
        path: &str,
        warnings: &mut Vec<String>,
    ) -> bool {
        self.used_textures.insert(path.to_string());
        if self.textures.contains_key(path) {
            return true;
        }
        if self.failed_textures.contains_key(path) {
            return false;
        }
        let in_use: u64 = self.textures.values().fold(0u64, |acc, t| {
            acc.saturating_add(
                u64::from(t.texture.width())
                    .saturating_mul(u64::from(t.texture.height()))
                    .saturating_mul(4),
            )
        });
        let budget_err = format!(
            "the scene's textures would need more than {} GB of memory",
            MAX_SCENE_TEXTURE_BYTES >> 30
        );
        let decoded = match self.predecoded.remove(path) {
            Some(done) => done,
            None => {
                if !self.predecoded.is_empty() {
                    tracing::debug!("texture {path} was not predecoded; decoding on this thread");
                }
                // Stat-reserve before reading: a carrier larger than the
                // remaining scene budget is rejected without pulling it
                // into memory at all (the header estimate below still
                // gates the decoded size once the bytes are in hand).
                let stat_size = vfs
                    .open_asset(path)
                    .map(|asset| asset.size() as u64)
                    .unwrap_or(0);
                if in_use.saturating_add(stat_size) > MAX_SCENE_TEXTURE_BYTES {
                    Err(budget_err.clone())
                } else {
                    match vfs.read_bytes(path) {
                        Err(e) => Err(e.to_string()),
                        Ok(bytes) => {
                            // Budget before decode, from the header estimate: decoding first
                            // and rejecting afterwards wasted the full decode per layer.
                            let estimate = tex_estimated_rgba_bytes(&bytes);
                            if in_use.saturating_add(estimate) > MAX_SCENE_TEXTURE_BYTES {
                                Err(budget_err.clone())
                            } else {
                                decode_tex_file(&bytes)
                            }
                        }
                    }
                }
            }
        };
        let wanted = match &decoded {
            Ok(TexDecode::Image(d)) => u64::from(d.width)
                .saturating_mul(u64::from(d.height))
                .saturating_mul(4),
            Ok(TexDecode::EmbeddedVideo { width, height, .. }) => u64::from(*width)
                .saturating_mul(u64::from(*height))
                .saturating_mul(4),
            Err(_) => 0,
        };
        let decoded = if in_use.saturating_add(wanted) > MAX_SCENE_TEXTURE_BYTES {
            Err(budget_err)
        } else {
            decoded
        };
        match decoded {
            Ok(TexDecode::Image(d)) => {
                let ((texture, view), uploaded) =
                    upload_rgba_sized(device, queue, path, d.width, d.height, &d.rgba);
                let (resolution, uv_scale) = uploaded_resolution(d.resolution, uploaded);
                self.textures.insert(
                    path.to_string(),
                    GpuTexture {
                        texture,
                        view,
                        resolution,
                        uv_scale,
                        tex_format: Some(d.format),
                        sprite: d.sprite,
                        clamp_uvs: d.clamp_uvs,
                    },
                );
                true
            }
            Ok(TexDecode::EmbeddedVideo {
                width,
                height,
                resolution,
            }) => {
                // White until the host uploads the first decoded frame.
                let white = vec![255u8; width as usize * height as usize * 4];
                let ((texture, view), uploaded) = upload_texture_sized(
                    device,
                    queue,
                    path,
                    width,
                    height,
                    EMBEDDED_VIDEO_FORMAT,
                    &white,
                );
                let (resolution, _) = uploaded_resolution(resolution, uploaded);
                self.textures.insert(
                    path.to_string(),
                    GpuTexture {
                        texture,
                        view,
                        resolution,
                        uv_scale: [1.0, 1.0],
                        tex_format: None,
                        sprite: None,
                        clamp_uvs: false,
                    },
                );
                // Frame uploads must target the uploaded size, not the nominal one.
                self.video_textures.insert(path.to_string(), uploaded);
                true
            }
            Err(e) => {
                // Negative cache: later layers naming this texture reuse the failure
                // instead of re-decoding it (the old code cached nothing on failure).
                self.failed_textures.insert(path.to_string(), e.clone());
                let msg = format!("texture {path}: {e}; using a fallback texture");
                tracing::warn!("{msg}");
                warnings.push(msg);
                self.diagnostics.push(format!(
                    "Texture {} unreadable; a placeholder is drawn instead",
                    short_name(path)
                ));
                false
            }
        }
    }

    /// VFS paths of every embedded MP4 `.tex` used by the loaded scene. Each one shows white
    /// until frames are pushed with [`Self::upload_video_frame`].
    pub fn embedded_video_paths(&self) -> Vec<String> {
        let mut paths: Vec<String> = self.video_textures.keys().cloned().collect();
        paths.sort();
        paths
    }

    /// Writes a decoded frame into the embedded-video texture loaded for `path`. BGRA frames of
    /// the texture size are written directly; others are scaled / swizzled to the texture size
    /// (existing bind groups stay valid). Returns `false` when `path` is not an embedded video
    /// or the frame is invalid.
    pub fn upload_video_frame(&self, queue: &wgpu::Queue, path: &str, frame: &VideoFrame) -> bool {
        let (Some(&(width, height)), Some(tex)) =
            (self.video_textures.get(path), self.textures.get(path))
        else {
            return false;
        };
        let Some(upload) = plan_video_upload(frame, width, height) else {
            return false;
        };
        let (data, bytes_per_row): (&[u8], u32) = match &upload {
            VideoUpload::Direct {
                data,
                bytes_per_row,
            } => (data, *bytes_per_row),
            VideoUpload::Converted(bgra) => (bgra, 4 * width),
        };
        queue.write_texture(
            wgpu::ImageCopyTexture {
                texture: &tex.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            data,
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        true
    }

    fn asset_binding(&self, path: &str) -> SlotBinding<'_> {
        match self.textures.get(path) {
            Some(t) => SlotBinding {
                view: &t.view,
                resolution: t.resolution,
                repeat: !t.clamp_uvs,
            },
            None => SlotBinding {
                view: &self.transparent.view,
                resolution: Vec4::ONE,
                repeat: false,
            },
        }
    }

    fn white_binding(&self) -> SlotBinding<'_> {
        SlotBinding {
            view: &self.white.view,
            resolution: Vec4::ONE,
            repeat: false,
        }
    }

    /// Resolves a classified `_rt_` slot (see `rt_slot_kind`) to its
    /// current view: the full-frame copy, white for the layer's own
    /// composite, or another layer's finished composite (allocated by
    /// the load-time referenced scan; unallocated stays unbound).
    fn rt_slot_view(&self, kind: RtSlotKind) -> Option<&wgpu::TextureView> {
        match kind {
            RtSlotKind::FullFrame => Some(&self.full_frame.view),
            RtSlotKind::White => Some(&self.white.view),
            RtSlotKind::LayerOutput(id) => self.layer_outputs.get(&id).map(|t| &t.view),
        }
    }

    fn target_binding<'a>(
        &'a self,
        id: &RenderTargetId,
        targets: &'a HashMap<RenderTargetId, GpuTarget>,
        uv_rect: Option<[f32; 4]>,
    ) -> SlotBinding<'a> {
        let t = match id {
            RenderTargetId::FullFrame => Some(&self.full_frame),
            RenderTargetId::Scene => Some(&self.scene),
            RenderTargetId::LayerOutput(id) => self.layer_outputs.get(id),
            other => targets.get(other),
        };
        match t {
            Some(t) => {
                // `FboDesc.uvs` sub-rect: the sampled region is only that
                // fraction of the target, so the visible (`resolution.zw`)
                // size the pass's uniform carries scales by the rect span
                // (the `xy` half stays the full texture size).
                let (vis_w, vis_h) = match uv_rect {
                    Some([u0, v0, u1, v1])
                        if [u0, v0, u1, v1].iter().all(|v| v.is_finite()) && u1 > u0 && v1 > v0 =>
                    {
                        (
                            t.width as f32 * (u1 - u0).clamp(0.0, 1.0),
                            t.height as f32 * (v1 - v0).clamp(0.0, 1.0),
                        )
                    }
                    _ => (t.width as f32, t.height as f32),
                };
                SlotBinding {
                    view: &t.view,
                    resolution: Vec4::new(t.width as f32, t.height as f32, vis_w, vis_h),
                    repeat: false,
                }
            }
            None => self.white_binding(),
        }
    }

    /// Preprocesses, compiles and builds the pipeline + bind groups for one WE material pass.
    /// The compiled pipeline (and its reflection metadata) is cached
    /// by [`WePassCacheKey`] across passes; only the per-pass uniform
    /// buffer and texture bind group are built fresh.
    #[allow(clippy::too_many_arguments)]
    fn build_we_pass(
        &self,
        device: &wgpu::Device,
        vfs: &WeVirtualFileSystem,
        shader: &str,
        combos: &HashMap<String, i32>,
        constants: &HashMap<String, Value>,
        bindings: &BTreeMap<u32, SlotBinding<'_>>,
        tex0_format: Option<TexFormat>,
        target: RenderTargetId,
        target_format: wgpu::TextureFormat,
        blending: BlendMode,
    ) -> Result<GpuPass, String> {
        // A pass whose uniform block exceeds the device binding limit
        // (or the sane scene budget) is rejected before allocation —
        // callers fall back to a plain copy / skipped pass with a
        // diagnostic, instead of an unbounded buffer + CPU scratch.
        let uniform_budget = (device.limits().max_uniform_buffer_binding_size as usize)
            .min(MAX_SCENE_UNIFORM_BLOCK_SIZE);
        let mut bound = [false; 8];
        for slot in bindings.keys() {
            if let Some(b) = bound.get_mut(*slot as usize) {
                *b = true;
            }
        }
        // Shader-comment defaults for empty slots (the effect-chain
        // resolution): a defaulted slot counts as bound for the
        // preprocess/cache-key scans below, and the bind-group build
        // resolves it when the caller left the slot empty.
        let shader_defaults: Vec<(u32, String)> = shader_default_textures(vfs, shader);
        for (slot, _) in &shader_defaults {
            if let Some(b) = bound.get_mut(*slot as usize) {
                *b = true;
            }
        }
        let mut combo_pairs: Vec<(String, i32)> =
            combos.iter().map(|(k, v)| (k.clone(), *v)).collect();
        combo_pairs.sort();
        // Content identity of the stage files (FNV-1a over path +
        // bytes): the cache must miss when a shader file's contents
        // change under the same path.
        let (cvpath, cfpath) = shader_stage_paths(shader);
        let mut content_hash: u64 = 0xcbf2_9ce4_8422_2325;
        for part in [cvpath.as_str(), cfpath.as_str()] {
            for b in part.bytes() {
                content_hash ^= u64::from(b);
                content_hash = content_hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            match vfs.read_bytes(part) {
                Ok(bytes) => {
                    content_hash ^= bytes.len() as u64;
                    content_hash = content_hash.wrapping_mul(0x0000_0100_0000_01b3);
                    for &b in &bytes {
                        content_hash ^= u64::from(b);
                        content_hash = content_hash.wrapping_mul(0x0000_0100_0000_01b3);
                    }
                }
                Err(_) => {
                    content_hash ^= 0xff;
                    content_hash = content_hash.wrapping_mul(0x0000_0100_0000_01b3);
                }
            }
        }
        let cache_key: WePassCacheKey = (
            shader.to_string(),
            combo_pairs,
            bound,
            format!("{tex0_format:?}"),
            target_format,
            blending,
            content_hash,
        );
        // Owned lookup first: holding the `RefCell` borrow in the
        // `if let` scrutinee kept it live through the `else` arm, so
        // the `try_borrow_mut` insert below always failed and the
        // cache stayed empty forever.
        let cached_hit = self.we_pass_pipelines.borrow().get(&cache_key).map(|c| {
            (
                c.pipeline.clone(),
                c.tex_layout.clone(),
                c.slots.clone(),
                c.metadata.clone(),
                c.uniform_fields.clone(),
                c.uniform_size,
                c.pixel_space,
            )
        });
        let (pipeline, tex_layout, slots, metadata, uniform_fields, uniform_size, pixel_space) =
            if let Some(cached) = cached_hit {
                cached
            } else {
                let (vpath, fpath) = shader_stage_paths(shader);
                let (vert, frag) =
                    preprocess_we_shader_pair(vfs, &vpath, &fpath, combos, tex0_format, &bound)
                        .map_err(|e| format!("{vpath}, {fpath}: {e}"))?;
                let (blend_src_min, blend_src_max) = blend_src_bounds(blending);
                let compiled = with_validation(device, || {
                    compile_we_shader_pair(
                        device,
                        shader,
                        &vert,
                        &frag,
                        blend_src_min,
                        blend_src_max,
                    )
                })??;
                let uniform_size = (compiled.uniform_buffer_size.max(16).saturating_add(15)) & !15;
                if uniform_size > uniform_budget {
                    return Err(format!(
                        "pass {shader}: uniform block {uniform_size} bytes exceeds limit {uniform_budget}"
                    ));
                }
                let slots = reflect_texture_slots(&[&vert, &frag]);
                let metadata = parse_uniform_comment_metadata(&format!("{vert}\n{frag}"));
                let attrs = layer_vertex_attributes(&vertex_attribute_locations(&vert));

                let tex_layout =
                    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some("scene_we_textures_bgl"),
                        entries: &texture_bind_group_layout_entries(&slots),
                    });
                let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("scene_we_layout"),
                    bind_group_layouts: &[&self.ubo_layout, &tex_layout],
                    push_constant_ranges: &[],
                });
                let pipeline = with_validation(device, || {
                    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                        label: Some(shader),
                        layout: Some(&layout),
                        vertex: wgpu::VertexState {
                            module: &compiled.vertex_module,
                            entry_point: Some("main"),
                            buffers: &[layer_vertex_layout(&attrs)],
                            compilation_options: wgpu::PipelineCompilationOptions::default(),
                        },
                        fragment: Some(wgpu::FragmentState {
                            module: &compiled.fragment_module,
                            entry_point: Some("main"),
                            targets: &[Some(wgpu::ColorTargetState {
                                format: target_format,
                                blend: blending.to_wgpu_blend(),
                                write_mask: wgpu::ColorWrites::ALL,
                            })],
                            compilation_options: wgpu::PipelineCompilationOptions::default(),
                        }),
                        primitive: wgpu::PrimitiveState::default(),
                        depth_stencil: None,
                        multisample: wgpu::MultisampleState::default(),
                        multiview: None,
                        cache: None,
                    })
                })
                .map_err(|e| format!("pipeline {shader}: {e}"))?;

                let pixel_space = vertex_wants_pixel_positions(&vert);
                let pipeline = Arc::new(pipeline);
                let tex_layout = Arc::new(tex_layout);
                // Bounded cache: a scene cycling through many distinct
                // shader/combo sets must not retain pipelines forever.
                if let Ok(mut cache) = self.we_pass_pipelines.try_borrow_mut() {
                    if cache.len() >= 128 {
                        cache.clear();
                    }
                    cache.insert(
                        cache_key,
                        CachedWePipeline {
                            pipeline: pipeline.clone(),
                            tex_layout: tex_layout.clone(),
                            uniform_fields: compiled.uniform_fields.clone(),
                            uniform_size,
                            slots: slots.clone(),
                            metadata: metadata.clone(),
                            pixel_space,
                        },
                    );
                }
                (
                    pipeline,
                    tex_layout,
                    slots,
                    metadata,
                    compiled.uniform_fields,
                    uniform_size,
                    pixel_space,
                )
            };
        if uniform_size > uniform_budget {
            return Err(format!(
                "pass {shader}: uniform block {uniform_size} bytes exceeds limit {uniform_budget}"
            ));
        }
        let raw_constants = constants.clone();
        let constants = map_material_constants(&metadata, constants);
        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("scene_we_ubo"),
            size: uniform_size as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("scene_we_ubo_bg"),
            layout: &self.ubo_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });
        let mut resolutions = [Vec4::ONE; 8];
        let white = self.white_binding();
        let mut entries = Vec::with_capacity(slots.len() * 2);
        for &slot in &slots {
            // Empty slot: the shader-comment default texture for this
            // slot when the caller did not bind one (base-pass callers
            // pre-bind defaults; effect passes carry them in the plan).
            let mut default_binding = None;
            let b = match bindings.get(&slot) {
                Some(b) => b,
                None => {
                    if let Some((_, name)) = shader_defaults.iter().find(|(s, _)| *s == slot) {
                        let raw = name.trim();
                        if !raw.starts_with("_rt_") {
                            default_binding = Some(self.asset_binding(&material_texture_path(raw)));
                        }
                    }
                    default_binding.as_ref().unwrap_or(&white)
                }
            };
            // Extra (non-g_TextureN) sampler slots have no resolution-uniform slot.
            if let Some(r) = resolutions.get_mut(slot as usize) {
                *r = b.resolution;
            }
            entries.push(wgpu::BindGroupEntry {
                binding: slot,
                resource: wgpu::BindingResource::TextureView(b.view),
            });
            entries.push(wgpu::BindGroupEntry {
                binding: slot + WE_SAMPLER_BINDING_OFFSET,
                resource: wgpu::BindingResource::Sampler(if b.repeat {
                    &self.repeat_sampler
                } else {
                    &self.clamp_sampler
                }),
            });
        }
        let texture_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("scene_we_textures_bg"),
            layout: &tex_layout,
            entries: &entries,
        });
        Ok(GpuPass {
            pixel_space,
            texel_scale: Vec2::ONE,
            pipeline,
            uniform_buffer,
            upload: std::sync::Mutex::new(UniformUpload::default()),
            uniform_bind_group,
            texture_bind_group,
            uniform_fields,
            uniform_size,
            constants,
            metadata,
            raw_constants,
            resolutions,
            sprite: None,
            target,
            effect_index: 0,
            pass_index: 0,
            texture_slots: slots,
        })
    }

    /// Short human-readable notes about content skipped or approximated by the last
    /// [`Self::load`] (skipped effect passes, shaders that fell back to a copy, missing
    /// textures or fonts). Deduplicated, at most 50 entries.
    pub fn diagnostics(&self) -> Vec<String> {
        self.diagnostics.to_vec()
    }

    /// Layers drawn via the direct-draw bypass (no FBO round trip)
    /// during the last [`Self::render`] — see `direct_draw_count`.
    pub fn direct_draw_count(&self) -> usize {
        self.direct_draw_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Like [`Self::load`], but textures decoded ahead of time by [`predecode_textures`] (on a
    /// worker thread) are uploaded instead of decoded here. Anything missing from `decoded` is
    /// decoded on the calling thread, so the result is identical to `load`.
    pub fn load_with_decoded(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        vfs: &WeVirtualFileSystem,
        graph: &SceneGraph,
        decoded: PredecodedTextures,
    ) -> Vec<String> {
        self.predecoded = decoded.map;
        let warnings = self.load(device, queue, vfs, graph);
        // Free whatever the scene never asked for.
        self.predecoded = HashMap::new();
        warnings
    }

    /// Uploads textures, compiles every pass shader and allocates FBOs for `graph`. Returns
    /// non-fatal warnings (failed shaders fall back to plain copies, missing textures to white).
    pub fn load(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        vfs: &WeVirtualFileSystem,
        graph: &SceneGraph,
    ) -> Vec<String> {
        self.load_impl(device, queue, vfs, graph, false)
    }

    /// Reloads the same scene after a property change: like [`Self::load`], but decoded textures
    /// stay on the GPU, so only shaders and targets are rebuilt. Textures the new graph no longer
    /// asks for are dropped afterwards. Only valid for the scene (same `vfs`) that is loaded.
    pub fn reload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        vfs: &WeVirtualFileSystem,
        graph: &SceneGraph,
    ) -> Vec<String> {
        let warnings = self.load_impl(device, queue, vfs, graph, true);
        let used = std::mem::take(&mut self.used_textures);
        retain_used(&mut self.textures, &used);
        retain_used(&mut self.video_textures, &used);
        self.used_textures = used;
        warnings
    }

    fn load_impl(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        vfs: &WeVirtualFileSystem,
        graph: &SceneGraph,
        keep_textures: bool,
    ) -> Vec<String> {
        let mut warnings = Vec::new();
        // Retain a remounted VFS for degraded-step rebuilds on target
        // retry (see the `shader_vfs` field): same dirs + bundled dir
        // as the load VFS, remounted so the mmap-backed packages get a
        // second handle rather than cloning the (non-clone) mount.
        {
            let remounted =
                WeVirtualFileSystem::mount(vfs.wallpaper_dir.clone(), vfs.core_assets_dir.clone())
                    .with_bundled_assets_dir(vfs.bundled_assets_dir.clone());
            self.shader_vfs = Some(Box::new(remounted));
        }
        let (w, h) = clamp_scene_size(device, graph.scene_size);
        // Free what the previous scene left behind; this scene reloads what it needs.
        self.used_textures.clear();
        // Failures are retried on a fresh load/reload, but deduped within it.
        self.failed_textures.clear();
        if !keep_textures {
            self.textures.clear();
            self.video_textures.clear();
        } else {
            // Evict now, not after the load: `ensure_texture`'s in-use byte sum would
            // otherwise count stale textures this reload is about to drop and reject
            // new textures against a budget that is actually free.
            let mut needed: std::collections::HashSet<String> =
                scene_texture_paths(vfs, graph).into_iter().collect();
            // Model slot 0/2 textures are ensured by `load_model3d` but absent
            // from `scene_texture_paths`; without them a reload evicted them and
            // paid a full re-decode/re-upload for every model texture.
            for layer in &graph.layers {
                if let SceneLayerKind::Model { mdl_path } = &layer.kind {
                    needed.extend(model_texture_paths(vfs, mdl_path));
                }
            }
            retain_used(&mut self.textures, &needed);
            retain_used(&mut self.video_textures, &needed);
        }
        self.fbo_bytes_left = MAX_FBO_BYTES;
        self.particle_buffer_bytes_left = MAX_FBO_BYTES;
        // The scene and full-frame targets count against the render-target budget too.
        self.fbo_bytes_left = self
            .fbo_bytes_left
            .saturating_sub(2 * u64::from(w) * u64::from(h) * scene_target_bpp());
        if (self.scene.width, self.scene.height) != (w, h) {
            self.scene = create_target(device, "scene_target", w, h, HDR_FORMAT);
            self.full_frame = create_target(device, RT_FULL_FRAME_BUFFER, w, h, HDR_FORMAT);
            self.color_blend_backdrop =
                Self::make_backdrop_group(device, &self.color_blend_layout, &self.full_frame.view);
            self.blit = self.make_simple_draw(device, &self.scene.view);
        }
        self.layers.clear();
        self.layer_outputs.clear();
        self.scaled_copy_draws.borrow_mut().clear();
        self.bloom = None;
        self.model3d = None;
        self.model_depth_live_synced = 0;
        self.puppet_cache.clear();
        // Reloads rebuild every shader pass below: drop the compiled
        // pipeline cache so no stale pipeline survives into the new
        // scene (the content hash in each key covers on-disk edits
        // within a load; this covers scene-to-scene retention).
        self.we_pass_pipelines.borrow_mut().clear();
        self.diagnostics = DiagnosticsLog::default();

        let mut plans: Vec<_> = graph
            .layers
            .iter()
            .map(|layer| {
                matches!(
                    layer.kind,
                    SceneLayerKind::Image { .. } | SceneLayerKind::Composition { .. }
                )
                .then(|| EffectChainPlan::build(vfs, layer, &graph.user_props))
            })
            .collect();
        let mut referenced: std::collections::HashSet<i32> = plans
            .iter()
            .flatten()
            .flat_map(|plan| plan.passes())
            .flat_map(|pass| pass.textures.values())
            .filter_map(|binding| match binding {
                TextureBinding::Target(RenderTargetId::LayerOutput(id)) => Some(*id),
                _ => None,
            })
            .collect();
        // Copy-step sources can also sample another layer's composite
        // (`copy` from `_rt_imageLayerComposite_<id>_a`): those references
        // allocate the referenced LayerOutput just like pass textures do,
        // or the copy reads a missing target.
        referenced.extend(
            plans
                .iter()
                .flatten()
                .flat_map(|plan| plan.steps.iter())
                .filter_map(|step| match step {
                    EffectStep::Copy {
                        source: RenderTargetId::LayerOutput(id),
                        ..
                    } => Some(*id),
                    _ => None,
                }),
        );
        // 3D model materials may also sample another layer's composite (a skybox painted by a
        // hidden image layer).
        for layer in &graph.layers {
            if let SceneLayerKind::Model { mdl_path } = &layer.kind {
                referenced.extend(model_composite_refs(vfs, mdl_path));
            }
        }
        // Image base-pass texture slots may sample another layer's composite
        // too (`_rt_imageLayerComposite_<id>_*` in `texture_paths`); those
        // references must allocate the referenced layer's output just like
        // effect-pass and model references do, or the base binding falls
        // back to white. A layer's own composite is its current source (the
        // effect resolver's rule), not a LayerOutput reference.
        for layer in &graph.layers {
            if let SceneLayerKind::Image {
                texture_paths,
                material,
                ..
            } = &layer.kind
            {
                for id in texture_paths
                    .iter()
                    .flatten()
                    .filter_map(|p| parse_layer_composite(p))
                {
                    if Some(id) != layer.id {
                        referenced.insert(id);
                    }
                }
                // A base-pass default naming a composite allocates the
                // referenced output too, like an authored slot.
                for id in Self::base_default_slots(vfs, texture_paths, material.as_ref())
                    .iter()
                    .filter_map(|(_, name)| parse_layer_composite(name.trim()))
                {
                    if Some(id) != layer.id {
                        referenced.insert(id);
                    }
                }
            }
        }
        // Particle material slots may sample another layer's composite
        // too (colour slot 0 / refract normal slot 1): without this
        // scan the referenced output is never allocated and the
        // particle path binds transparent black instead.
        for layer in &graph.layers {
            if let SceneLayerKind::Particle { spec, .. } = &layer.kind {
                for entry in plan_draw_sets(spec) {
                    let first = vfs
                        .read_string(&entry.material)
                        .ok()
                        .and_then(|s| MaterialFile::from_json_str(&s).ok())
                        .and_then(|m| m.passes.into_iter().next());
                    if let Some(first) = first {
                        for id in first
                            .textures
                            .iter()
                            .flatten()
                            .filter_map(|p| parse_layer_composite(p))
                        {
                            if Some(id) != layer.id {
                                referenced.insert(id);
                            }
                        }
                    }
                }
            }
        }
        for (layer, plan) in graph.layers.iter().zip(&plans) {
            if let (Some(id), Some(plan)) = (layer.id, plan) {
                if referenced.contains(&id) {
                    if let Some((lw, lh)) =
                        self.budget_fbo(device, plan.width, plan.height, FBO_FORMAT)
                    {
                        self.layer_outputs.insert(
                            id,
                            create_target(device, "scene_layer_output", lw, lh, FBO_FORMAT),
                        );
                    }
                }
            }
        }
        let mut fonts: HashMap<Option<String>, Option<Arc<FontVec>>> = HashMap::new();
        for (layer_index, (layer, plan)) in graph.layers.iter().zip(plans.drain(..)).enumerate() {
            // A composition (passthrough) layer with no visible effect just redraws what is
            // behind it; Wallpaper Engine draws nothing for it (linux-wallpaperengine skips it
            // too). Skipping avoids resampling the scene through a small FBO.
            // A plan is a plain passthrough iff its steps are exactly
            // `[DrawBase, Composite]` (builder-made plans always carry
            // those two steps, so the old empty-steps predicate never
            // fired): a Copy-bearing plan still has to execute its copies.
            // The composite must also be Normal-blended — any other blend
            // of the base over the scene is not a passthrough.
            // Excluded from the skip too:
            // - color-blend compositions: their group composite runs the
            //   backdrop blend shader over the scene copy, which drawing
            //   the children directly (Normal) does not reproduce;
            // - `copybackground: false` compositions: they are isolated
            //   groups (children accumulate on a cleared buffer and blend
            //   as a unit), so the group target must be retained — only a
            //   copybackground group (the default) is a true passthrough
            //   whose children may draw straight through;
            // - tinted compositions: drawing children straight through
            //   drops the group's colour×brightness/alpha multiply, so
            //   the skip requires an identity tint that cannot change
            //   after load (animation/script/user-driven tints included).
            let copy_background = graph
                .scene
                .objects
                .get(layer.object_index)
                .and_then(|o| o.copybackground)
                .unwrap_or(true);
            let tint_is_identity = direct_tint(layer.color, layer.brightness, layer.alpha)
                == Vec4::ONE
                && !graph.layer_tint_may_change(layer_index)
                && graph.scene.objects.get(layer.object_index).is_none_or(|o| {
                    !tint_is_driven(&o.alpha)
                        && !tint_is_driven(&o.brightness)
                        && !tint_is_driven(&o.color)
                });
            if matches!(layer.kind, SceneLayerKind::Composition { .. })
                && !is_color_blend_mode(layer.color_blend_mode)
                && copy_background
                && tint_is_identity
                && plan.as_ref().is_some_and(|p| {
                    p.steps.is_empty() || plain_image_blend(p) == Some(BlendMode::Normal)
                })
                && layer.id.is_none_or(|id| !referenced.contains(&id))
            {
                // Forward the skipped plan's warnings/diagnostics like
                // `load_effect_layer` would — skipping must not swallow
                // the plan's explanations for what it dropped.
                if let Some(p) = &plan {
                    warnings.extend(p.warnings.iter().cloned());
                    self.diagnostics.extend(p.diagnostics.iter().cloned());
                }
                self.layers.push(None);
                continue;
            }
            let gpu = match &layer.kind {
                SceneLayerKind::Text { style, .. } => {
                    let font = fonts
                        .entry(style.font.clone())
                        .or_insert_with(|| load_font(vfs, style.font.as_deref()).ok().map(Arc::new))
                        .clone();
                    match font {
                        Some(font) => Some(GpuLayer::Text(Box::new(
                            self.new_gpu_text(device, queue, font),
                        ))),
                        None => {
                            let msg = format!(
                                "text layer '{}' skipped: no font could be loaded",
                                layer.key()
                            );
                            tracing::warn!("{msg}");
                            warnings.push(msg);
                            self.diagnostics.push(format!(
                                "Text layer '{}' skipped: no usable font",
                                layer.key()
                            ));
                            None
                        }
                    }
                }
                SceneLayerKind::Image { .. } | SceneLayerKind::Composition { .. } => match plan {
                    Some(plan) => self
                        .load_effect_layer(
                            device,
                            queue,
                            vfs,
                            layer,
                            plan,
                            graph
                                .scene
                                .objects
                                .get(layer.object_index)
                                .is_some_and(|o| {
                                    tint_is_driven(&o.alpha)
                                        || tint_is_driven(&o.brightness)
                                        || tint_is_driven(&o.color)
                                })
                                || graph.layer_tint_may_change(layer_index),
                            &mut warnings,
                        )
                        .map(|mut l| {
                            // Remember the load-time referenced desire
                            // even when the output allocation itself
                            // failed the budget at load (no entry):
                            // a later shrink retries it in refresh.
                            l.output_desired = layer.id.is_some_and(|id| referenced.contains(&id));
                            GpuLayer::Effects(Box::new(l))
                        }),
                    // A missing plan for an image/composition layer is a programming
                    // error upstream, but never a panic on the render thread.
                    None => {
                        let msg = format!("image layer '{}' skipped: no effect plan", layer.key());
                        tracing::warn!("{msg}");
                        warnings.push(msg);
                        None
                    }
                },
                SceneLayerKind::Solid { .. } => {
                    let size = layer.transform.size;
                    Some(GpuLayer::Solid(Box::new(GpuSolid {
                        draw: Self::make_simple_draw_raw(
                            device,
                            &self.simple_layout,
                            &self.white.view,
                            &self.clamp_sampler,
                            SimpleUniforms::new(Mat4::IDENTITY, Vec4::ONE),
                        ),
                        quad: device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                            label: Some("scene_solid_quad"),
                            contents: bytemuck::cast_slice(&layer_quad_vertices(size, [1.0, 1.0])),
                            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                        }),
                        size: std::sync::Mutex::new(size),
                    })))
                }
                SceneLayerKind::Particle { spec, path } => 'particle: {
                    // A system draws through its own renderer and through its child systems
                    // (a glow, trail and body following one emitter), each with its own
                    // material; systems sharing a material share one draw set.
                    let plan = plan_draw_sets(spec);
                    let mut sets = Vec::new();
                    let mut set_plan = Vec::new();
                    let mut sheets = vec![None; plan.len()];
                    for (pi, entry) in plan.iter().enumerate() {
                        let first_pass = vfs
                            .read_string(&entry.material)
                            .ok()
                            .and_then(|s| MaterialFile::from_json_str(&s).ok())
                            .and_then(|m| m.passes.into_iter().next());
                        // `REFRACT` particles show the scene behind them bent by a normal map; the
                        // colour texture is only a mask.
                        let refract_info = first_pass
                            .as_ref()
                            .filter(|p| p.combos.get("REFRACT").copied().unwrap_or(0) != 0)
                            .map(|p| {
                                // Empty/whitespace slot names take no
                                // texture (the model-path filter): they
                                // must not become a bogus "materials/.tex"
                                // asset path. `_rt_` slot names are render
                                // targets, not assets: keep the raw name
                                // for `rt_slot_view` resolution below
                                // instead of mangling it to a `.tex` path.
                                let raw = p
                                    .textures
                                    .get(1)
                                    .cloned()
                                    .flatten()
                                    .filter(|t| !t.trim().is_empty());
                                (
                                    raw.clone()
                                        .filter(|t| !t.trim().starts_with("_rt_"))
                                        .map(|t| material_texture_path(&t)),
                                    refract_amount(&p.constantshadervalues),
                                    raw,
                                )
                            });
                        // `_rt_` colour slots bind render targets (see
                        // `rt_slot_view`), never a mangled asset path.
                        let slot0_rt_kind = first_pass
                            .as_ref()
                            .and_then(|p| p.textures.first().cloned().flatten())
                            .filter(|t| !t.trim().is_empty())
                            .and_then(|t| rt_slot_kind(&t, layer.id));
                        // Any `_rt_` colour slot — recognised or not — is a
                        // render target, never the soft-particle dot.
                        let slot0_is_rt = first_pass
                            .as_ref()
                            .and_then(|p| p.textures.first().cloned().flatten())
                            .is_some_and(|t| t.trim().starts_with("_rt_"));
                        let tex_path = first_pass.map(|p| {
                            (
                                p.textures
                                    .first()
                                    .cloned()
                                    .flatten()
                                    // Empty-name filter like the model path
                                    // (trimmed: a whitespace-only slot is no
                                    // texture either): no texture slot →
                                    // `None` below → the soft-dot fallback
                                    // instead of a missing asset bound as
                                    // transparent black. `_rt_` names are
                                    // render targets handled above.
                                    .filter(|t| {
                                        !t.trim().is_empty() && !t.trim().starts_with("_rt_")
                                    })
                                    .map(|t| material_texture_path(&t)),
                                BlendMode::parse(&p.blending),
                            )
                        });
                        let (tex_path, blending) = match tex_path {
                            Some((t, b)) => (t, b),
                            None => (None, BlendMode::Translucent),
                        };
                        let blending = if blending == BlendMode::Normal || refract_info.is_some() {
                            BlendMode::Translucent
                        } else {
                            blending
                        };
                        if let Some(p) = &tex_path {
                            self.ensure_texture(device, queue, vfs, p, &mut warnings);
                        }
                        let refract = refract_info.map(|(normal_path, amount, normal_raw)| {
                            if let Some(p) = &normal_path {
                                self.ensure_texture(device, queue, vfs, p, &mut warnings);
                            }
                            let normal_rt_kind = normal_raw
                                .as_deref()
                                .and_then(|n| rt_slot_kind(n, layer.id));
                            self.ensure_refract_pipeline(device);
                            // 32-byte `RefractParams` (amount vec4 +
                            // dest_dims vec2 padded): dest dims are
                            // written per draw for the actual target.
                            let params =
                                device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                                    label: Some("scene_particle_refract_params"),
                                    contents: bytemuck::cast_slice(&[
                                        amount, 0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
                                    ]),
                                    usage: wgpu::BufferUsages::UNIFORM
                                        | wgpu::BufferUsages::COPY_DST,
                                });
                            let normal_view = normal_path
                                .as_ref()
                                .and_then(|p| self.textures.get(p))
                                .map(|t| &t.view)
                                .or_else(|| normal_rt_kind.and_then(|k| self.rt_slot_view(k)));
                            let group = match (&self.particle_refract, normal_view) {
                                (Some((layout, _)), Some(normal_view)) => {
                                    Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                                        label: Some("scene_particle_refract_bg"),
                                        layout,
                                        entries: &[
                                            wgpu::BindGroupEntry {
                                                binding: 0,
                                                resource: wgpu::BindingResource::TextureView(
                                                    normal_view,
                                                ),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 1,
                                                resource: wgpu::BindingResource::TextureView(
                                                    &self.full_frame.view,
                                                ),
                                            },
                                            wgpu::BindGroupEntry {
                                                binding: 2,
                                                resource: params.as_entire_binding(),
                                            },
                                        ],
                                    }))
                                }
                                _ => None,
                            };
                            GpuRefract {
                                group,
                                params: Some(params),
                                amount,
                                normal_path: normal_path.clone(),
                                normal_rt_kind,
                            }
                        });
                        self.ensure_particle_pipeline(device, blending);
                        if let Some(p) = &tex_path {
                            sheets[pi] = self.textures.get(p).and_then(|t| t.sprite.clone());
                        }
                        // Missing sprite texture -> nothing drawn; no texture named -> soft dot.
                        // A `_rt_` colour slot binds its render target
                        // (full-frame copy / another layer's composite)
                        // instead of the transparent fallback.
                        let view = match tex_path.as_deref() {
                            Some(p) => self
                                .textures
                                .get(p)
                                .map(|t| &t.view)
                                .unwrap_or(&self.transparent.view),
                            // An unresolvable `_rt_` slot (e.g. a LayerOutput
                            // that was never allocated) draws nothing —
                            // transparent, like refract's missing group —
                            // instead of a soft-particle dot. The soft dot
                            // is only for sets with no colour slot at all.
                            None => match slot0_rt_kind {
                                Some(k) => self.rt_slot_view(k).unwrap_or(&self.transparent.view),
                                // Unknown `_rt_` slot name: transparent black,
                                // not the soft dot (the slot declared a
                                // render target, just not a recognised one).
                                None if slot0_is_rt => &self.transparent.view,
                                None => &self.soft_particle,
                            },
                        };
                        let draw = Self::make_simple_draw_raw(
                            device,
                            &self.simple_layout,
                            view,
                            &self.clamp_sampler,
                            SimpleUniforms::new(Mat4::IDENTITY, Vec4::ONE),
                        );
                        // Charge this set's vertex+index bytes against the global
                        // particle-buffer budget, shrinking (or skipping) the set
                        // when the aggregate budget runs out: per-set capacity
                        // caps alone let many sets/layers sum to unbounded GPU
                        // memory.
                        let bytes_per_quad =
                            (4 * std::mem::size_of::<SpriteParticleVertex>() + 6 * 2) as u64;
                        let affordable =
                            (self.particle_buffer_bytes_left / bytes_per_quad.max(1)) as usize;
                        // Clamp to the u16 indexable quad count before
                        // `sprite_quad_indices` (and before the buffer
                        // sizes / budget charge below): an entry
                        // capacity past 16384 wrapped the index base.
                        let capacity = entry.capacity.max(1).min(affordable).min(16384);
                        if capacity == 0 {
                            continue;
                        }
                        self.particle_buffer_bytes_left = self
                            .particle_buffer_bytes_left
                            .saturating_sub(capacity as u64 * bytes_per_quad);
                        let vertex_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                            label: Some("scene_particle_vertices"),
                            size: (capacity * 4 * std::mem::size_of::<SpriteParticleVertex>())
                                as u64,
                            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                            mapped_at_creation: false,
                        });
                        let index_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                            label: Some("scene_particle_indices"),
                            size: (capacity * 6 * 2) as u64,
                            usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                            mapped_at_creation: false,
                        });
                        let rope = plan[pi].rope;
                        if !rope {
                            queue.write_buffer(
                                &index_buffer,
                                0,
                                bytemuck::cast_slice(&sprite_quad_indices(capacity)),
                            );
                        }
                        sets.push(GpuParticleSet {
                            rope,
                            draw,
                            vertex_buffer,
                            index_buffer,
                            capacity,
                            blending,
                            index_count: 0,
                            refract,
                            binds_full_frame: matches!(slot0_rt_kind, Some(RtSlotKind::FullFrame)),
                            tex_path: tex_path.clone(),
                            slot0_rt_kind,
                            slot0_is_rt,
                        });
                        set_plan.push(pi);
                    }
                    if sets.is_empty() {
                        if plan.is_empty() {
                            let msg = format!(
                                "layer '{}' particle {path}: no renderer and no loadable child \
                                 system; layer draws nothing",
                                layer.key()
                            );
                            tracing::warn!("{msg}");
                            warnings.push(msg);
                        }
                        break 'particle None;
                    }
                    Some(GpuLayer::Particles(Box::new(GpuParticles {
                        sets,
                        set_plan,
                        geo: plan
                            .iter()
                            .map(|e| SetGeometry {
                                skip_sprite_indices: !e.rope,
                                ..SetGeometry::default()
                            })
                            .collect(),
                        plan,
                        sheets,
                    })))
                }
                SceneLayerKind::Model { mdl_path } => self
                    .load_model3d(device, queue, vfs, mdl_path, &mut warnings)
                    .map(|m| GpuLayer::Model(Box::new(m))),
                SceneLayerKind::Sound { .. } | SceneLayerKind::Group => None,
            };
            self.layers.push(gpu);
        }
        self.build_groups(device, graph);
        let (mut image_layers, mut direct_layers, mut fbos) = (0usize, 0usize, 0usize);
        for gpu in self.layers.iter().flatten() {
            if let GpuLayer::Effects(fx) = gpu {
                image_layers += 1;
                direct_layers += usize::from(fx.direct.is_some());
                fbos += fx.targets.len();
            }
        }
        tracing::debug!(
            "scene layers: {image_layers} effect/image, {direct_layers} drawn directly, {fbos} layer FBOs"
        );

        let bloom =
            BloomPlan::from_general(&graph.scene.general, &graph.user_props, graph.scene_size);
        if bloom.enabled {
            self.bloom = Some(self.build_bloom(device, bloom));
        }
        // Extra model depth targets (group sizes / later targets) draw from what is
        // left of the FBO budget now that every load-time allocation is charged.
        self.refresh_model_depth_budget();
        warnings
    }

    /// Loads a 3D `model` object: the `.mdl` mesh, its material json and the diffuse/mask textures.
    fn load_model3d(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        vfs: &WeVirtualFileSystem,
        mdl_path: &str,
        warnings: &mut Vec<String>,
    ) -> Option<GpuModel> {
        let mut fail = |this: &mut Self, msg: String| {
            tracing::warn!("{msg}");
            warnings.push(msg);
            this.diagnostics.push(format!(
                "3D model '{mdl_path}' skipped: asset missing or invalid"
            ));
        };
        let mesh = match vfs
            .read_bytes(mdl_path)
            .map_err(|e| e.to_string())
            .and_then(|b| truongpaper_we_formats::parse_static_mdl(&b).map_err(|e| e.to_string()))
        {
            Ok(m) => m,
            Err(e) => {
                fail(self, format!("cannot load model {mdl_path}: {e}"));
                return None;
            }
        };
        let material_file = vfs
            .read_string(&mesh.material)
            .map_err(|e| e.to_string())
            .and_then(|t| MaterialFile::from_json_str(&t).map_err(|e| e.to_string()));
        let pass = match material_file {
            Ok(m) if !m.passes.is_empty() => m.passes[0].clone(),
            Ok(_) => {
                fail(
                    self,
                    format!("model material {} has no passes", mesh.material),
                );
                return None;
            }
            Err(e) => {
                fail(
                    self,
                    format!("cannot load model material {}: {e}", mesh.material),
                );
                return None;
            }
        };
        let mut slot_paths = [None, None];
        let mut slot_outputs: [Option<i32>; 2] = [None, None];
        let mut slot_full_frame = [false, false];
        for (i, slot) in [0usize, 2].into_iter().enumerate() {
            if let Some(name) = pass
                .textures
                .get(slot)
                .and_then(|t| t.as_deref())
                .filter(|s| !s.trim().is_empty())
            {
                // `_rt_FullFrameBuffer` (and the other full-frame RT
                // names `rt_slot_kind` classifies) is a render-target
                // binding like `_rt_imageLayerComposite_<id>`, not a
                // `materials/_rt_*.tex` asset: classify it before the
                // material path fallback.
                if name.trim() == RT_FULL_FRAME_BUFFER {
                    slot_full_frame[i] = true;
                    continue;
                }
                if let Some(id) = parse_layer_composite(name.trim()) {
                    slot_outputs[i] = Some(id);
                    continue;
                }
                let path = material_texture_path(name);
                // `fail` borrows `warnings` mutably; texture warnings go to a scratch list.
                let mut tex_warnings = Vec::new();
                if self.ensure_texture(device, queue, vfs, &path, &mut tex_warnings) {
                    slot_paths[i] = Some(path);
                }
                for w in tex_warnings {
                    tracing::warn!("{w}");
                }
            }
        }
        let diffuse = if slot_full_frame[0] {
            &self.full_frame.view
        } else {
            slot_outputs[0]
                .and_then(|id| self.layer_outputs.get(&id))
                .map(|t| &t.view)
                .or_else(|| {
                    slot_paths[0]
                        .as_ref()
                        .and_then(|p| self.textures.get(p))
                        .map(|t| &t.view)
                })
                .unwrap_or(&self.white.view)
        };
        let mask = if slot_full_frame[1] {
            &self.full_frame.view
        } else {
            slot_outputs[1]
                .and_then(|id| self.layer_outputs.get(&id))
                .map(|t| &t.view)
                .or_else(|| {
                    slot_paths[1]
                        .as_ref()
                        .and_then(|p| self.textures.get(p))
                        .map(|t| &t.view)
                })
                .unwrap_or(&self.transparent.view)
        };
        let (w, h) = (self.scene.width, self.scene.height);
        if self.model3d.is_none() {
            // The Depth32Float target at scene size is render-target memory too:
            // check it against the budget *before* allocating (a saturated subtract
            // allocated past the cap anyway), and skip the model layer when short.
            let depth_bytes = u64::from(w).saturating_mul(u64::from(h)).saturating_mul(4);
            if self.fbo_bytes_left < depth_bytes {
                fail(
                    self,
                    format!(
                        "cannot load model {mdl_path}: depth target needs {depth_bytes} bytes, budget has {}",
                        self.fbo_bytes_left
                    ),
                );
                return None;
            }
            // No manual deduction here: `ModelResources::new` carries
            // the pre-created target in its live-charge total, and
            // `sync_model_depth_charges` folds that delta into
            // `fbo_bytes_left` — the same accounting as every lazy
            // depth target, so adoption/eviction of the pre-created
            // target refunds through the delta instead of stranding
            // an external charge the replacement would pay again.
            self.model3d = Some(ModelResources::new(device, HDR_FORMAT, w, h));
        }
        // Charge the mesh buffers against the buffer budget — once per model path for
        // the deduped vertex/index buffers, plus the per-instance uniform — and skip
        // the layer when the budget cannot cover them.
        let res = self.model3d.as_mut().expect("just created");
        let mesh_bytes = ModelResources::mesh_buffer_bytes(&mesh);
        let charge = if res.mesh_cached(mdl_path) {
            0
        } else {
            mesh_bytes
        } + 256;
        if self.particle_buffer_bytes_left < charge {
            fail(
                self,
                format!(
                    "cannot load model {mdl_path}: mesh buffers need {charge} bytes, budget has {}",
                    self.particle_buffer_bytes_left
                ),
            );
            return None;
        }
        self.particle_buffer_bytes_left -= charge;
        let res = self.model3d.as_mut().expect("just created");
        let mut model = res.create_model_cached(
            device,
            mdl_path,
            &mesh,
            ModelMaterial::from_pass(&pass),
            diffuse,
            mask,
        );
        // Record the slot sources the bind group was built from so a
        // live-resize output replacement can rebind against fresh views.
        model.set_texture_sources([
            if slot_full_frame[0] {
                Some(ModelTextureSource::FullFrame)
            } else {
                slot_outputs[0]
                    .map(ModelTextureSource::LayerOutput)
                    .or_else(|| slot_paths[0].clone().map(ModelTextureSource::Asset))
            },
            if slot_full_frame[1] {
                Some(ModelTextureSource::FullFrame)
            } else {
                slot_outputs[1]
                    .map(ModelTextureSource::LayerOutput)
                    .or_else(|| slot_paths[1].clone().map(ModelTextureSource::Asset))
            },
        ]);
        Some(model)
    }

    /// Assigns every layer to the nearest ancestor composition layer that is drawn, and gives
    /// those compositions a group target.
    fn build_groups(&mut self, device: &wgpu::Device, graph: &SceneGraph) {
        let n = graph.layers.len().min(self.layers.len());
        // Ancestor walks hop through transform-only parent objects that
        // are not layers, so the hop bound is the total scene-object
        // count (every hop follows a parent pointer to a distinct
        // object unless the graph cycles), not the layer count — a
        // chain of empties longer than the layer count truncated the
        // walk and mis-parented the child to top-level, bypassing its
        // group effects/backdrop.
        let max_hops = graph.scene.objects.len();
        let by_object: HashMap<usize, usize> = graph.layers[..n]
            .iter()
            .enumerate()
            .map(|(li, l)| (l.object_index, li))
            .collect();
        // Precomputed (not a closure over `self`): the group-build loop below
        // mutably borrows `self` (budget, group targets) while re-parenting
        // walks this predicate.
        let is_group: Vec<bool> = (0..n)
            .map(|li| {
                matches!(graph.layers[li].kind, SceneLayerKind::Composition { .. })
                    && matches!(self.layers[li], Some(GpuLayer::Effects(_)))
            })
            .collect();
        let is_group = |li: usize| is_group[li];
        let mut owner = vec![None; n];
        // Memoised nearest-group-ancestor per scene object (path
        // compression over the shared parent chains): the naive
        // per-layer walk was O(n·depth) on 10⁴–10⁵-layer scenes.
        let mut ancestor_of: HashMap<usize, Option<usize>> = HashMap::new();
        for (li, slot) in owner.iter_mut().enumerate() {
            let mut cur = graph.layers[li].parent_object;
            let mut visited: Vec<usize> = Vec::new();
            let mut hops = 0usize;
            let mut terminal: Option<Option<usize>> = None;
            while let Some(obj) = cur {
                if hops > max_hops {
                    break;
                }
                hops += 1;
                if let Some(&res) = ancestor_of.get(&obj) {
                    terminal = Some(res);
                    break;
                }
                visited.push(obj);
                match by_object.get(&obj) {
                    Some(&pi) if is_group(pi) => {
                        terminal = Some(Some(pi));
                        break;
                    }
                    Some(&pi) => cur = graph.layers[pi].parent_object,
                    // Transform-only parent node: keep walking through the scene objects.
                    None => cur = graph.object_parent(obj),
                }
                if cur.is_none() {
                    terminal = Some(None);
                }
            }
            // Hop-cap/cycle walks (terminal still `None`): the walk
            // only exceeds the object count by revisiting objects,
            // so no group ancestor exists along the explored chain —
            // memoise that too, or every layer sharing a cyclic
            // chain re-walks the full cap (O(n·objects) freeze).
            let res = terminal.unwrap_or(None);
            *slot = res;
            for v in visited {
                ancestor_of.insert(v, res);
            }
        }
        // Owner index built once (maintained on failed-group re-parenting
        // below) instead of rescanning the owner vec per group (O(n²)).
        let mut members_by_owner: Vec<Vec<usize>> = (0..n).map(|_| Vec::new()).collect();
        for (li, &o) in owner.iter().enumerate() {
            if let Some(g) = o {
                members_by_owner[g].push(li);
            }
        }
        // Groups whose target allocation failed, so re-parenting can skip them
        // (an ancestor processed later that fails re-parents again from there).
        let mut failed_groups: std::collections::HashSet<usize> = std::collections::HashSet::new();
        for gi in 0..n {
            let members: Vec<usize> = std::mem::take(&mut members_by_owner[gi]);
            if members.is_empty() {
                continue;
            }
            let copy_bg = graph
                .scene
                .objects
                .get(graph.layers[gi].object_index)
                .and_then(|o| o.copybackground)
                .unwrap_or(true);
            let Some(GpuLayer::Effects(fx)) = self.layers[gi].as_ref() else {
                continue;
            };
            let (gw, gh) = (fx.plan.width, fx.plan.height);
            let Some((gw, gh)) = self.budget_fbo(device, gw, gh, HDR_FORMAT) else {
                // No group target: re-parent the children to the nearest
                // *surviving* ancestor group instead of clearing them to
                // top-level (their nearest surviving composition still captures
                // them, and a top-level draw would double-draw against the
                // ancestor's backdrop). Only when no ancestor group survives do
                // they degrade to top-level.
                failed_groups.insert(gi);
                let mut ancestor: Option<usize> = None;
                let mut cur = graph.layers[gi].parent_object;
                let mut hops = 0;
                while let (Some(obj), true) = (cur, hops <= max_hops) {
                    hops += 1;
                    match by_object.get(&obj) {
                        Some(&pi) if is_group(pi) && pi != gi && !failed_groups.contains(&pi) => {
                            ancestor = Some(pi);
                            break;
                        }
                        Some(&pi) => cur = graph.layers[pi].parent_object,
                        None => cur = graph.object_parent(obj),
                    }
                }
                let reparented: Vec<usize> = members.clone();
                for &li in &reparented {
                    owner[li] = ancestor;
                }
                if let Some(ai) = ancestor {
                    members_by_owner[ai].extend(reparented.iter().copied());
                    // Later-built path: the ancestor's member list is taken
                    // as-is when its group is built, so merged re-parented
                    // members must be sorted into layer order here too
                    // (the already-built path below sorts its fold-in).
                    members_by_owner[ai].sort_unstable();
                    members_by_owner[ai].dedup();
                }
                // An already-built ancestor group captured its members by value:
                // fold the re-parented children into its list (index order kept).
                if let Some(ai) = ancestor {
                    if let Some(GpuLayer::Effects(fx)) = self.layers[ai].as_mut() {
                        if let Some(group) = fx.group.as_mut() {
                            group.members.extend(reparented);
                            group.members.sort_unstable();
                            group.members.dedup();
                        }
                    }
                }
                continue;
            };
            let target = create_target(device, "scene_group", gw, gh, HDR_FORMAT);
            let base = self.make_simple_draw(device, &target.view);
            let backdrop = copy_bg.then(|| self.make_simple_draw(device, &self.full_frame.view));
            if let Some(GpuLayer::Effects(fx)) = self.layers[gi].as_mut() {
                fx.samples_scene = false;
                fx.group = Some(GpuGroup {
                    target,
                    base,
                    backdrop,
                    members,
                });
            }
        }
        self.group_owner = owner;
        // Precompute each group owner's `members_need_full_frame` flag
        // once at load (the flags walk the whole descendant tree —
        // doing it per frame cloned the member list and re-walked the
        // tree every group draw).
        let flags: Vec<bool> = self
            .layers
            .iter()
            .map(|layer| {
                let Some(Some(GpuLayer::Effects(fx))) = layer.as_ref().map(Some) else {
                    return false;
                };
                let Some(group) = &fx.group else {
                    return false;
                };
                let mut need = false;
                let mut stack: Vec<usize> = group.members.clone();
                let mut seen: std::collections::HashSet<usize> = std::collections::HashSet::new();
                while let Some(mi) = stack.pop() {
                    if !seen.insert(mi) {
                        continue;
                    }
                    if let Some(Some(GpuLayer::Effects(mfx))) = self.layers.get(mi) {
                        if mfx.plan.uses_full_frame_buffer
                            || mfx.base_uses_full_frame
                            || mfx.samples_scene
                        {
                            need = true;
                            break;
                        }
                        if let Some(mg) = &mfx.group {
                            stack.extend(mg.members.iter().copied());
                        }
                    }
                    if let Some(Some(GpuLayer::Particles(mps))) = self.layers.get(mi) {
                        if mps.sets.iter().any(|s| s.binds_full_frame) {
                            need = true;
                            break;
                        }
                    }
                    // Model members bind `_rt_FullFrameBuffer` through a
                    // per-slot texture source (diffuse/mask), which the
                    // Effects/Particles checks above never see: a group
                    // containing only such a model skipped the
                    // full-frame copy its draw reads.
                    if let Some(Some(GpuLayer::Model(model))) = self.layers.get(mi) {
                        if model
                            .texture_sources()
                            .iter()
                            .any(|s| matches!(s, Some(ModelTextureSource::FullFrame)))
                        {
                            need = true;
                            break;
                        }
                    }
                }
                need
            })
            .collect();
        for (layer, flag) in self.layers.iter_mut().zip(flags) {
            if let Some(GpuLayer::Effects(fx)) = layer.as_mut() {
                fx.members_need_full_frame = flag;
            }
        }
    }

    /// The blend a plain image layer can be drawn with straight into its destination (see
    /// [`GpuEffectLayer::direct`]), or `None` when it needs the FBO round trip. The result must
    /// match the two-pass render, so every case that the FBO changes is refused: another layer
    /// reading the output, a backdrop blend, a puppet, a base texture that is resampled to the
    /// layer size, and a tint above 1 (the 8-bit FBO clamps it, the HDR scene does not).
    fn direct_draw_blend(
        &self,
        vfs: &WeVirtualFileSystem,
        layer: &SceneLayer,
        plan: &EffectChainPlan,
        is_composition: bool,
        fullscreen: bool,
        samples_scene: bool,
    ) -> Option<BlendMode> {
        // Debug switch for A/B pixel checks of the direct path.
        if std::env::var_os("TRUONGPAPER_NO_DIRECT_DRAW").is_some() {
            return None;
        }
        let SceneLayerKind::Image {
            texture_paths,
            material,
            puppet_path: None,
            ..
        } = &layer.kind
        else {
            return None;
        };
        // A base shader runs per output pixel. Drawn at screen size instead of texture size, only
        // a shader that samples the image once and scales it linearly gives the same result
        // (a flow-map shader, for one, does not), so custom base shaders keep the FBO.
        if let Some(mpass) = material.as_ref().and_then(|m| m.passes.first()) {
            let (vert, frag) = shader_stage_paths(&mpass.shader);
            // Provenance-checked (see `is_bundled_stock_shader`): a package
            // shader that merely copies the bundled first-line comment does
            // not earn the bypass.
            let stock = |path: &str| is_bundled_stock_shader(vfs, path);
            if !(stock(&vert) && stock(&frag)) {
                return None;
            }
        }
        if is_composition
            || fullscreen
            || samples_scene
            || is_color_blend_mode(layer.color_blend_mode)
            || layer
                .id
                .is_some_and(|id| self.layer_outputs.contains_key(&id))
            || texture_paths
                .iter()
                .flatten()
                .any(|p| p == RT_FULL_FRAME_BUFFER)
            // A layer-composite slot needs its referenced composite bound
            // through the FBO/shader path; a direct draw would sample it
            // as a plain (missing) texture instead.
            || texture_paths
                .iter()
                .flatten()
                .any(|p| parse_layer_composite(p).is_some())
        {
            return None;
        }
        // Validate per FACTOR, not just the f64 product: the FBO path
        // saturates each factor (colour, then brightness) into the
        // 8-bit round trip, so compensating extremes whose product
        // lands in [0, 1] (`100 * 0.005`, `-2 * -0.25`) produce a
        // different pixel there than the direct draw's clamped
        // product. Each factor must itself be finite and in [0, 1]
        // (then the product is too — the f64 product check is kept
        // as the exactness proof for the uploaded tint).
        let factor_ok = |v: f32| {
            let v = v as f64;
            v.is_finite() && (0.0..=1.0).contains(&v)
        };
        let tint_ok = factor_ok(layer.brightness)
            && [layer.color.x, layer.color.y, layer.color.z]
                .iter()
                .all(|&c| {
                    factor_ok(c)
                        && ((c as f64 * layer.brightness as f64).is_finite()
                            && (0.0..=1.0).contains(&(c as f64 * layer.brightness as f64)))
                });
        let alpha_ok = {
            let a = layer.alpha as f64;
            a.is_finite() && (0.0..=1.0).contains(&a)
        };
        if !(tint_ok && alpha_ok) {
            return None;
        }
        let tex0 = texture_paths
            .first()
            .cloned()
            .flatten()
            .and_then(|p| self.textures.get(&p));
        if let Some(t) = tex0 {
            // The FBO has the layer size; a differently sized image is resampled into it first.
            if t.resolution.z != plan.width as f32 || t.resolution.w != plan.height as f32 {
                return None;
            }
        }
        plain_image_blend(plan)
    }

    #[allow(clippy::too_many_arguments)]
    fn load_effect_layer(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        vfs: &WeVirtualFileSystem,
        layer: &SceneLayer,
        plan: EffectChainPlan,
        tint_driven: bool,
        warnings: &mut Vec<String>,
    ) -> Option<GpuEffectLayer> {
        warnings.extend(plan.warnings.iter().cloned());
        let is_composition = matches!(layer.kind, SceneLayerKind::Composition { .. });
        let fullscreen = matches!(&layer.kind, SceneLayerKind::Composition { model, model_path, .. }
            if model.fullscreen == Some(true) || model_path.eq_ignore_ascii_case("models/util/fullscreenlayer.json"));
        // The scene-copy base is needed when any step consumes a chain buffer no
        // earlier step wrote (see `composition_samples_scene` for the simulation,
        // including later passes' default slot 0 after a non-swapping write).
        let samples_scene = is_composition && composition_samples_scene(&plan);

        // Phase 1 (mutable): textures and pipelines.
        let mut asset_paths: Vec<String> = Vec::new();
        // Base-pass shader-comment defaults for empty slots, resolved
        // once here: their assets join the ensure scan below, the
        // bindings built later insert them, and the resolved list is
        // retained on the layer for live rebinds.
        let mut base_default_slots: Vec<(u32, String)> = Vec::new();
        if let SceneLayerKind::Image {
            texture_paths,
            material,
            ..
        } = &layer.kind
        {
            asset_paths.extend(
                texture_paths
                    .iter()
                    .flatten()
                    .filter(|p| !p.starts_with("_rt_"))
                    .cloned(),
            );
            base_default_slots = Self::base_default_slots(vfs, texture_paths, material.as_ref());
            for (_, name) in &base_default_slots {
                let raw = name.trim();
                if !raw.starts_with("_rt_") {
                    asset_paths.push(material_texture_path(raw));
                }
            }
        }
        for pass in plan.passes() {
            for b in pass.textures.values() {
                if let TextureBinding::Asset(p) = b {
                    asset_paths.push(p.clone());
                }
            }
        }
        for p in &asset_paths {
            self.ensure_texture(device, queue, vfs, p, warnings);
        }
        for fbo in plan.all_fbos() {
            self.ensure_composite_pipeline(device, fbo.format, BlendMode::Normal);
        }

        let direct = self
            .direct_draw_blend(vfs, layer, &plan, is_composition, fullscreen, samples_scene)
            .filter(|_| !tint_driven);

        // Phase 2 (immutable): targets, passes, bind groups.
        let mut targets = HashMap::new();
        for fbo in plan.all_fbos() {
            if direct.is_some() || !plan_uses_target(&plan, &fbo.id) {
                continue;
            }
            let label = format!("{}:{:?}", layer.key(), fbo.id);
            if let Some((fw, fh)) = self.budget_fbo(device, fbo.width, fbo.height, fbo.format) {
                targets.insert(
                    fbo.id.clone(),
                    create_target(device, &label, fw, fh, fbo.format),
                );
            }
        }
        let target_format = |id: &RenderTargetId| match id {
            RenderTargetId::FullFrame | RenderTargetId::Scene => Some(HDR_FORMAT),
            other => targets.get(other).map(|t: &GpuTarget| t.format),
        };
        let layer_size = Vec2::new(plan.width as f32, plan.height as f32);

        let mut local_diag: Vec<String> = Vec::new();
        local_diag.extend(plan.diagnostics.iter().cloned());
        // Shader-comment defaults naming `_rt_FullFrameBuffer` count
        // too: an empty slot filled from the base shader's default
        // binds the full-frame copy (`insert_base_default_binding`),
        // so the flag (and with it `members_need_full_frame`, which
        // reads this flag) must include the resolved default slots.
        let base_uses_full_frame = matches!(&layer.kind, SceneLayerKind::Image { texture_paths, .. }
            if texture_paths.iter().flatten().any(|p| p == RT_FULL_FRAME_BUFFER))
            || base_default_slots
                .iter()
                .any(|(_, raw)| raw.trim() == RT_FULL_FRAME_BUFFER);
        let (mut base, mut base_copy, mut base_uv) = (None, None, [1.0f32, 1.0]);
        let mut fallback_sprite_quad: Option<[LayerVertex; 4]> = None;
        if samples_scene {
            base_copy = Some(self.make_simple_draw(device, &self.full_frame.view));
        } else if let SceneLayerKind::Image {
            material,
            texture_paths,
            ..
        } = &layer.kind
        {
            let mut bindings = BTreeMap::new();
            for (slot, path) in texture_paths.iter().enumerate().take(8) {
                if let Some(p) = path {
                    let b = if p == RT_FULL_FRAME_BUFFER {
                        self.target_binding(
                            &RenderTargetId::FullFrame,
                            &targets,
                            plan.all_fbos()
                                .find(|f| f.id == RenderTargetId::FullFrame)
                                .and_then(|f| f.uvs),
                        )
                    } else if let Some(id) = parse_layer_composite(p) {
                        // Another layer's finished composite (allocated by the
                        // load-time referenced scan, which now includes these
                        // base slots); this layer's own composite has no
                        // finished image yet, so it stays white.
                        if Some(id) == layer.id {
                            self.white_binding()
                        } else {
                            self.target_binding(
                                &RenderTargetId::LayerOutput(id),
                                &targets,
                                plan.all_fbos()
                                    .find(|f| f.id == RenderTargetId::LayerOutput(id))
                                    .and_then(|f| f.uvs),
                            )
                        }
                    } else if p.starts_with("_rt_") {
                        self.white_binding()
                    } else {
                        self.asset_binding(p)
                    };
                    bindings.insert(slot as u32, b);
                }
            }
            // Empty slots take the base shader's comment defaults
            // (resolved in Phase 1), like effect passes.
            for (slot, raw) in &base_default_slots {
                self.insert_base_default_binding(&mut bindings, layer, &targets, &plan, *slot, raw);
            }
            let tex0 = texture_paths
                .first()
                .cloned()
                .flatten()
                .and_then(|p| self.textures.get(&p));
            base_uv = tex0
                .filter(|t| t.sprite.is_none())
                .map(|t| t.uv_scale)
                .unwrap_or([1.0, 1.0]);
            let tex0_format = tex0.and_then(|t| t.tex_format);
            // No base texture slot -> white (solid-style image); a named but missing one -> clear.
            // `_rt_FullFrameBuffer` in slot 0 is the scene copy source, not a
            // missing texture: the plain-copy fallback must copy the full frame,
            // not fill white (the shader path already binds it via target_binding).
            let named = texture_paths
                .first()
                .is_some_and(|p| p.as_deref().is_some_and(|p| !p.starts_with("_rt_")));
            let slot0_is_full_frame =
                matches!(texture_paths.first(), Some(Some(p)) if p == RT_FULL_FRAME_BUFFER);
            // A layer-composite slot 0 binds the referenced layer's finished
            // composite in the shader path above; the plain-copy fallback
            // must do the same instead of filling white (its own composite
            // has no finished image yet, so that one stays white).
            let slot0_composite = texture_paths
                .first()
                .and_then(|p| p.as_deref())
                .and_then(parse_layer_composite)
                .filter(|id| Some(*id) != layer.id)
                .and_then(|id| self.layer_outputs.get(&id))
                .map(|t| &t.view);
            let fallback = if slot0_is_full_frame {
                &self.full_frame.view
            } else if let Some(view) = slot0_composite {
                view
            } else if named {
                &self.transparent.view
            } else {
                &self.white.view
            };
            let tex0_view = tex0.map(|t| &t.view).unwrap_or(fallback);
            if let Some(mpass) = material.as_ref().and_then(|m| m.passes.first()) {
                match self.build_we_pass(
                    device,
                    vfs,
                    &mpass.shader,
                    &mpass.combos,
                    &mpass.constantshadervalues,
                    &bindings,
                    tex0_format,
                    RenderTargetId::FboA,
                    if direct.is_some() {
                        HDR_FORMAT
                    } else {
                        FBO_FORMAT
                    },
                    direct.unwrap_or(BlendMode::Normal),
                ) {
                    Ok(mut p) => {
                        p.sprite = tex0.and_then(|t| t.sprite.clone());
                        // Shrunk-FboA texel scale like the effect passes:
                        // the base pass writes into FboA too.
                        if let (Some(d), Some(t)) = (
                            plan.all_fbos().find(|f| f.id == RenderTargetId::FboA),
                            targets.get(&RenderTargetId::FboA),
                        ) {
                            p.texel_scale = shrink_ratio((d.width, d.height), (t.width, t.height));
                        }
                        base = Some(p);
                    }
                    Err(e) => {
                        let msg = format!(
                            "layer '{}' base shader: {e}; using a plain copy",
                            layer.key()
                        );
                        tracing::warn!("{msg}");
                        warnings.push(msg);
                        local_diag.push(format!(
                            "Layer '{}' shader {} failed to compile; drawn as a plain copy",
                            layer.key(),
                            short_name(&mpass.shader)
                        ));
                    }
                }
            }
            if base.is_none() {
                base_copy = Some(self.make_simple_draw(device, tex0_view));
                // Plain-copy fallback for a sprite-sheet layer: bake
                // frame 0's rect into the quad UVs (below) so the copy
                // samples that frame instead of squeezing the whole
                // atlas into the quad.
                if let Some(sheet) = tex0.and_then(|t| t.sprite.clone()) {
                    fallback_sprite_quad = Some(sprite_frame_quad(layer_size, &sheet, 0));
                }
            }
        }

        let mut steps = Vec::with_capacity(plan.steps.len());
        let mut failed_effects = std::collections::HashSet::new();
        for step in &plan.steps {
            steps.push(match step {
                EffectStep::DrawBase { .. } => GpuStep::DrawBase,
                EffectStep::Pass(p) => match target_format(&p.target) {
                    None => {
                        let msg = format!(
                            "layer '{}' effect {} pass {}: no usable render target; pass skipped",
                            layer.key(),
                            p.effect_file,
                            p.pass_index
                        );
                        tracing::warn!("{msg}");
                        warnings.push(msg);
                        local_diag.push(format!(
                            "Effect {} skipped: pass {} has no usable render target",
                            short_name(&p.effect_file),
                            p.pass_index
                        ));
                        // Mark the whole effect failed like a compile failure: its
                        // later passes would otherwise run against the missing
                        // target's stale neighbours instead of being skipped with it.
                        failed_effects.insert(p.effect_index);
                        GpuStep::Pass(None)
                    }
                    Some(fmt) => {
                        let mut bindings = BTreeMap::new();
                        for (slot, b) in &p.textures {
                            bindings.insert(
                                *slot,
                                match b {
                                    TextureBinding::Target(id) => self.target_binding(
                                        id,
                                        &targets,
                                        plan.all_fbos().find(|f| &f.id == id).and_then(|f| f.uvs),
                                    ),
                                    TextureBinding::Asset(path) => self.asset_binding(path),
                                },
                            );
                        }
                        let tex0_format = match p.textures.get(&0) {
                            Some(TextureBinding::Asset(path)) => {
                                self.textures.get(path).and_then(|t| t.tex_format)
                            }
                            _ => None,
                        };
                        match self.build_we_pass(
                            device,
                            vfs,
                            &p.shader,
                            &p.combos,
                            &p.constants,
                            &bindings,
                            tex0_format,
                            p.target.clone(),
                            fmt,
                            p.blending,
                        ) {
                            Ok(mut pass) => {
                                pass.effect_index = p.effect_index;
                                pass.pass_index = p.pass_index;
                                if let (Some(d), Some(t)) = (
                                    plan.all_fbos().find(|f| f.id == p.target),
                                    targets.get(&p.target),
                                ) {
                                    pass.texel_scale =
                                        shrink_ratio((d.width, d.height), (t.width, t.height));
                                }
                                GpuStep::Pass(Some(Box::new(pass)))
                            }
                            Err(e) => {
                                let msg = format!(
                                    "layer '{}' effect {} pass {}: {e}; pass skipped",
                                    layer.key(),
                                    p.effect_file,
                                    p.pass_index
                                );
                                tracing::warn!("{msg}");
                                warnings.push(msg);
                                failed_effects.insert(p.effect_index);
                                local_diag.push(format!(
                                    "Effect {} skipped: shader {} failed to compile",
                                    short_name(&p.effect_file),
                                    short_name(&p.shader)
                                ));
                                if p.swaps {
                                    let source = if p.target == RenderTargetId::FboA {
                                        RenderTargetId::FboB
                                    } else {
                                        RenderTargetId::FboA
                                    };
                                    GpuStep::Copy {
                                        draw: self.make_simple_draw(
                                            device,
                                            self.target_binding(&source, &targets, None).view,
                                        ),
                                        source,
                                        target: p.target.clone(),
                                    }
                                } else {
                                    GpuStep::Pass(None)
                                }
                            }
                        }
                    }
                },
                EffectStep::Copy { source, target, .. } => {
                    // A copy from a target that was never allocated (budget) would
                    // white-fill from `target_binding`'s fallback; the draw step
                    // checks `source` at render time and skips, and the miss is
                    // diagnosed here at build time.
                    let source_available = match source {
                        RenderTargetId::Scene | RenderTargetId::FullFrame => true,
                        RenderTargetId::LayerOutput(id) => self.layer_outputs.contains_key(id),
                        other => targets.contains_key(other),
                    };
                    if !source_available {
                        local_diag.push(format!(
                            "Layer '{}' copy from {:?} skipped: source not allocated",
                            layer.key(),
                            source
                        ));
                    }
                    GpuStep::Copy {
                        draw: self.make_simple_draw(
                            device,
                            self.target_binding(source, &targets, None).view,
                        ),
                        source: source.clone(),
                        target: target.clone(),
                    }
                }
                EffectStep::Composite { source, blending } => GpuStep::Composite {
                    draw: self
                        .make_simple_draw(device, self.target_binding(source, &targets, None).view),
                    blending: *blending,
                    source: source.clone(),
                },
            });
        }

        // A multi-pass effect with one broken pass would feed its later passes empty or
        // wrongly sized intermediates (tiled, shrunken copies of the layer). Skip it as a whole.
        if !failed_effects.is_empty() {
            // Pre-effect ping-pong buffer per effect, tracked through the
            // plan's steps: bare `swap` command passes produce no step
            // (they only toggle the planner's `current`), so the
            // simulated current is resynced at each pass from its slot-0
            // binding (the planner's current when the pass was built).
            // The buffer holding a failed effect's input is the current
            // at its first step *before* any of its own swaps — with an
            // odd number of bare swaps before the failed pass, that is
            // the pass's target itself (already holding the input), not
            // the other buffer the old static `other(target)` picked.
            let mut pre_effect: HashMap<usize, RenderTargetId> = HashMap::new();
            {
                let mut current_pp = RenderTargetId::FboA;
                for step in &plan.steps {
                    match step {
                        EffectStep::DrawBase { into } => {
                            current_pp = into.clone();
                        }
                        EffectStep::Pass(p) => {
                            // Resync the simulated current from the
                            // pass's slot-0 binding BEFORE recording
                            // the pre-effect buffer: for a failed
                            // effect's first step the input buffer is
                            // `planner_before` (the planner's current
                            // when the pass was built), not the stale
                            // simulated `current_pp` — recording first
                            // picked the wrong ping-pong buffer
                            // whenever the slot-0 binding disagreed
                            // with the simulation.
                            let planner_before = match p.textures.get(&0) {
                                Some(TextureBinding::Target(t))
                                    if matches!(t, RenderTargetId::FboA | RenderTargetId::FboB) =>
                                {
                                    t.clone()
                                }
                                // Non-ping-pong slot 0 (a bind overrode
                                // it): a swapping pass drew into
                                // `other(current)`, so the planner's
                                // current before it is `other(target)`
                                // — recoverable even when bare swaps
                                // left the simulation stale. The other()
                                // recovery is unconditional for a
                                // swapping step (the planner's
                                // `other_ping_pong`: FboA -> FboB, every
                                // other target -> FboA), never a stale
                                // simulated-current fallback.
                                _ if p.swaps => match p.target {
                                    RenderTargetId::FboA => RenderTargetId::FboB,
                                    _ => RenderTargetId::FboA,
                                },
                                _ => current_pp.clone(),
                            };
                            // Unconditional resync before recording (see
                            // above): later steps' non-ping-pong
                            // fallbacks read the resynced current.
                            current_pp = planner_before.clone();
                            pre_effect
                                .entry(p.effect_index)
                                .or_insert_with(|| planner_before.clone());
                            current_pp = if p.swaps {
                                p.target.clone()
                            } else {
                                planner_before
                            };
                        }
                        EffectStep::Copy {
                            source,
                            target,
                            swap,
                            effect_index,
                        } => {
                            // Resync the simulated current from the
                            // copy's SOURCE before recording the
                            // pre-effect buffer (mirrors the Pass arm's
                            // slot-0 resync): bare swaps before the copy
                            // left the simulation on the wrong ping-pong
                            // buffer, so a failed effect whose first step
                            // was a copy passthrough-sourced from the
                            // stale buffer instead of its real input.
                            let planner_before = match source {
                                RenderTargetId::FboA | RenderTargetId::FboB => source.clone(),
                                // Non-ping-pong source: a swapping copy
                                // wrote `other(current)`, so the
                                // planner's current before it is
                                // `other(target)` even when bare swaps
                                // left the simulation stale. The other()
                                // recovery is unconditional for a
                                // swapping step (the planner's
                                // `other_ping_pong`: FboA -> FboB, every
                                // other target -> FboA), never a stale
                                // simulated-current fallback.
                                _ if *swap => match target {
                                    RenderTargetId::FboA => RenderTargetId::FboB,
                                    _ => RenderTargetId::FboA,
                                },
                                _ => current_pp.clone(),
                            };
                            // Unconditional resync before recording,
                            // mirroring the Pass arm: a later step whose
                            // slot-0/source is non-ping-pong falls back
                            // to this current, so it must already hold
                            // the planner's buffer here.
                            current_pp = planner_before.clone();
                            pre_effect
                                .entry(*effect_index)
                                .or_insert_with(|| planner_before.clone());
                            current_pp = if *swap {
                                target.clone()
                            } else {
                                planner_before
                            };
                        }
                        EffectStep::Composite { .. } => {}
                    }
                }
            }
            // Passthrough source for a failed swapping step: the
            // pre-effect buffer, unless it already *is* the target
            // (then the step is a no-op — copying the other buffer over
            // it would replace the input with stale contents).
            let passthrough_source =
                |effect_index: usize, target: &RenderTargetId| -> Option<RenderTargetId> {
                    let source = pre_effect.get(&effect_index)?;
                    if source == target
                        || !matches!(source, RenderTargetId::FboA | RenderTargetId::FboB)
                    {
                        None
                    } else {
                        Some(source.clone())
                    }
                };
            for (step, gpu) in plan.steps.iter().zip(steps.iter_mut()) {
                // Copy steps belonging to a failed effect degrade to
                // passthrough copies instead of running verbatim (they
                // would otherwise copy the failed effect's stale
                // buffers between its (rewritten) passes) — swapping
                // or not: clearing a non-swapping copy left its target
                // (a named FBO, or `previous`) holding previous
                // contents, so a later step (or the next effect) read
                // stale data. Degrading every copy to a passthrough
                // copy of the pre-effect buffer into the copy's target
                // keeps the failed effect identity-transparent for
                // later readers; when the pre-effect buffer already
                // is the target the passthrough is a no-op
                // (`passthrough_source` -> None).
                if let EffectStep::Copy {
                    effect_index,
                    target,
                    ..
                } = step
                {
                    if failed_effects.contains(effect_index) {
                        *gpu = match passthrough_source(*effect_index, target) {
                            Some(source) => GpuStep::Copy {
                                draw: self.make_simple_draw(
                                    device,
                                    self.target_binding(&source, &targets, None).view,
                                ),
                                source,
                                target: target.clone(),
                            },
                            None => GpuStep::Pass(None),
                        };
                    }
                    continue;
                }
                let EffectStep::Pass(p) = step else { continue };
                if !failed_effects.contains(&p.effect_index) {
                    continue;
                }
                *gpu = match passthrough_source(p.effect_index, &p.target).filter(|_| p.swaps) {
                    Some(source) => GpuStep::Copy {
                        draw: self.make_simple_draw(
                            device,
                            self.target_binding(&source, &targets, None).view,
                        ),
                        source,
                        target: p.target.clone(),
                    },
                    None => GpuStep::Pass(None),
                };
            }
        }

        let base_quad_vertices =
            fallback_sprite_quad.unwrap_or_else(|| layer_quad_vertices(layer_size, base_uv));
        let base_quad = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("scene_layer_base_quad"),
            contents: bytemuck::cast_slice(&base_quad_vertices),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let effect_quad = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("scene_layer_effect_quad"),
            contents: bytemuck::cast_slice(&layer_quad_vertices(layer_size, [1.0, 1.0])),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let puppet = match &layer.kind {
            SceneLayerKind::Image {
                puppet_path: Some(path),
                ..
            } => match self.load_puppet(device, vfs, path) {
                Ok(p) => Some(p),
                Err(e) => {
                    let msg = format!(
                        "layer '{}' puppet {path}: {e}; drawing a flat quad",
                        layer.key()
                    );
                    tracing::warn!("{msg}");
                    warnings.push(msg);
                    local_diag.push(format!(
                        "Layer '{}' puppet animation unavailable; drawn as a flat image",
                        layer.key()
                    ));
                    None
                }
            },
            _ => None,
        };
        self.diagnostics.extend(local_diag);

        Some(GpuEffectLayer {
            baked_size: (plan.width, plan.height),
            plan,
            targets,
            base,
            base_copy,
            steps,
            base_quad,
            effect_quad,
            puppet,
            is_composition,
            samples_scene,
            base_uses_full_frame,
            base_default_slots,
            fullscreen,
            direct,
            direct_base_pending: false,
            group: None,
            members_need_full_frame: false,
            output_desired: false,
            targets_retried: false,
        })
    }

    fn new_gpu_text(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        font: Arc<FontVec>,
    ) -> GpuText {
        let (texture, view) = upload_rgba(device, queue, "scene_text", 1, 1, &[255, 255, 255, 0]);
        GpuText {
            font,
            cache: TextCache::default(),
            draw: self.make_simple_draw(device, &view),
            quad: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("scene_text_quad"),
                size: (4 * std::mem::size_of::<LayerVertex>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            quad_size: Vec2::ONE,
            quad_offset: Vec2::ZERO,
            last_input: None,
            tex_w: 1,
            tex_h: 1,
            _texture: texture,
        }
    }

    /// Re-rasterizes a text layer when its string, style or size changed.
    /// `other_text_bytes` is the aggregate CPU+GPU text charge of every
    /// other text layer in the scene; rasterize+upload are skipped
    /// (fail-soft: previous bitmap/placeholder stays) when this update
    /// would push the scene aggregate over [`MAX_SCENE_TEXT_BYTES`].
    #[allow(clippy::too_many_arguments)]
    fn update_text(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        simple_layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        t: &mut GpuText,
        layer_size: Vec2,
        text: &str,
        style: &TextStyle,
        other_text_bytes: u64,
    ) {
        if t.last_input
            .as_ref()
            .is_some_and(|(s, st, sz)| s == text && st == style && *sz == layer_size)
        {
            return;
        }
        // `last_input` is recorded only after the budget gate below
        // passes and the bitmap uploads (see `processed`): recording an
        // over-cap rejection here cached it as processed, so identical
        // later inputs early-returned the placeholder forever even
        // after other layers' charges dropped.
        let (w, h) = bitmap_size(&t.font, text, style, (layer_size.x, layer_size.y));
        // Pass the native (pre-cap) box into `rasterize` (which caps the
        // bitmap itself): capping here first made the rasterizer lay out
        // from the already-shrunk box and shrink the text a second time.
        let (nw, nh) = native_bitmap_size(&t.font, text, style, (layer_size.x, layer_size.y));
        let key = TextKey {
            text: text.to_string(),
            style: style.clone(),
            width: nw,
            height: nh,
        };
        let font = t.font.clone();
        // Aggregate scene text budget: this layer's retained cache
        // plus the new entry (0 when already cached) plus the new GPU
        // texture, on top of every other text layer's charge.
        let gpu_bytes = u64::from(w).saturating_mul(u64::from(h)).saturating_mul(4);
        let new_entry_bytes = if t.cache.contains(&key) {
            0
        } else {
            gpu_bytes
                .saturating_add(key.text.len() as u64)
                .saturating_add(256)
        };
        let over_text_budget = other_text_bytes
            .saturating_add(t.cache.total_bytes())
            .saturating_add(new_entry_bytes)
            .saturating_add(gpu_bytes)
            > MAX_SCENE_TEXT_BYTES;
        let mut processed = false;
        if !over_text_budget {
            if t.cache.ensure(key, |k| {
                rasterize(&font, &k.text, k.width, k.height, &k.style)
            }) {
                if let Some(bmp) = t.cache.bitmap() {
                    let (texture, view) = upload_rgba(
                        device,
                        queue,
                        "scene_text",
                        bmp.width,
                        bmp.height,
                        &bmp.rgba,
                    );
                    t.tex_w = bmp.width;
                    t.tex_h = bmp.height;
                    t.draw = Self::make_simple_draw_raw(
                        device,
                        simple_layout,
                        &view,
                        sampler,
                        SimpleUniforms::new(Mat4::IDENTITY, Vec4::ONE),
                    );
                    t._texture = texture;
                    processed = true;
                }
            } else {
                // `ensure` reported no switch: this exact key is already
                // the cache's last ensured entry, whose upload happened
                // when it became last — the input is processed too.
                processed = t.cache.bitmap().is_some();
            }
        }
        if processed {
            t.last_input = Some((text.to_string(), style.clone(), layer_size));
            // Only a processed rasterize may replace the quad layout:
            // on an over-budget rejection the previous bitmap stays on
            // screen, and recomputing quad_size/offset for the NEW
            // text stretched that old bitmap to the new box.
            let valid = |v: f32| v.is_finite() && v >= 1.0;
            (t.quad_size, t.quad_offset) = if valid(layer_size.x) && valid(layer_size.y) {
                let ((gw, gh), (dx, dy)) = grow_text_box(
                    &FontMetrics::new(&t.font, style.pointsize),
                    text,
                    style,
                    (layer_size.x, layer_size.y),
                );
                (Vec2::new(gw, gh), Vec2::new(dx, dy))
            } else {
                (Vec2::new(w as f32, h as f32), Vec2::ZERO)
            };
        }
    }

    fn load_puppet(
        &mut self,
        device: &wgpu::Device,
        vfs: &WeVirtualFileSystem,
        path: &str,
    ) -> Result<GpuPuppet, String> {
        let make_vertex_buffer = |device: &wgpu::Device, n: usize| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("scene_puppet_vertices"),
                size: (n.max(1) * std::mem::size_of::<LayerVertex>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        // Deduped path: share skeleton/rest vertices/index buffer; only the posed
        // vertex buffer is per-instance (charged against the buffer budget).
        if let Some(cached) = self.puppet_cache.get(path).cloned() {
            let vbytes = (cached.vertices.len() * std::mem::size_of::<LayerVertex>()) as u64;
            if self.particle_buffer_bytes_left < vbytes {
                return Err(format!(
                    "puppet vertex buffer needs {vbytes} bytes, budget has {}",
                    self.particle_buffer_bytes_left
                ));
            }
            self.particle_buffer_bytes_left -= vbytes;
            return Ok(GpuPuppet {
                vertex_buffer: make_vertex_buffer(device, cached.vertices.len()),
                skeleton: cached.skeleton.clone(),
                vertices: cached.vertices.clone(),
                index_buffer: cached.index_buffer.clone(),
                index_count: cached.index_count,
                pose_hash: None,
                scratch: Vec::new(),
            });
        }
        let bytes = vfs.read_bytes(path).map_err(|e| e.to_string())?;
        // Layer size 0 keeps file coordinates (x, -y); flip y back to model space (y up).
        let mesh = parse_mdl(&bytes, [0.0, 0.0]).map_err(|e| e.to_string())?;
        let skeleton = parse_mdl_skeleton_or_rest(&bytes, &mesh).map_err(|e| e.to_string())?;
        let vertices: Vec<MdlPuppetVertex> = mesh
            .vertices
            .iter()
            .map(|v| MdlPuppetVertex {
                position: [v.position[0], -v.position[1], v.position[2]],
                ..*v
            })
            .collect();
        let mut indices = mesh.indices.clone();
        if indices.len() % 2 == 1 {
            indices.push(0);
        }
        // Charge both buffers against the buffer budget before allocating them.
        let charge = (vertices.len() * std::mem::size_of::<LayerVertex>()
            + indices.len() * std::mem::size_of::<u32>()) as u64;
        if self.particle_buffer_bytes_left < charge {
            return Err(format!(
                "puppet buffers need {charge} bytes, budget has {}",
                self.particle_buffer_bytes_left
            ));
        }
        self.particle_buffer_bytes_left -= charge;
        let vertex_buffer = make_vertex_buffer(device, vertices.len());
        let index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("scene_puppet_indices"),
            contents: bytemuck::cast_slice(&indices),
            usage: wgpu::BufferUsages::INDEX,
        });
        let index_count = mesh.indices.len() as u32;
        let index_buffer = std::sync::Arc::new(index_buffer);
        let cached = std::sync::Arc::new(CachedPuppet {
            skeleton: std::sync::Arc::new(skeleton),
            vertices: std::sync::Arc::new(vertices),
            index_buffer: index_buffer.clone(),
            index_count,
        });
        self.puppet_cache.insert(path.to_string(), cached.clone());
        Ok(GpuPuppet {
            skeleton: cached.skeleton.clone(),
            vertices: cached.vertices.clone(),
            vertex_buffer,
            index_buffer,
            index_count,
            pose_hash: None,
            scratch: Vec::new(),
        })
    }

    fn build_bloom(&mut self, device: &wgpu::Device, plan: BloomPlan) -> GpuBloom {
        let mut targets = HashMap::new();
        for p in &plan.passes {
            if p.target != RT_SCENE && !targets.contains_key(p.target) {
                // Bloom targets count against the render-target budget like every other
                // target (they were ~200 MB of unbudgeted HDR at 4K before this).
                if let Some((w, h)) = self.budget_fbo(device, p.width, p.height, HDR_FORMAT) {
                    targets.insert(p.target, create_target(device, p.target, w, h, HDR_FORMAT));
                }
            }
        }
        // Bloom bind-group layout: the simple layout plus binding 3, the
        // pre-bloom scene snapshot `fs_combine` samples for its headroom
        // clamp (see shaders/bloom.wgsl). Other stages ignore it.
        let bloom_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene_bloom_bgl"),
            entries: &bloom_bind_group_layout_entries(),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("scene_bloom_layout"),
            bind_group_layouts: &[&bloom_layout],
            push_constant_ranges: &[],
        });
        let mut pipelines = HashMap::new();
        let mut passes = Vec::new();
        for p in &plan.passes {
            pipelines.entry(p.stage).or_insert_with(|| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(p.stage.fragment_entry_point()),
                    layout: Some(&layout),
                    vertex: wgpu::VertexState {
                        module: &self.bloom_module,
                        entry_point: Some(BLOOM_VERTEX_ENTRY_POINT),
                        buffers: &[],
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &self.bloom_module,
                        entry_point: Some(p.stage.fragment_entry_point()),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: HDR_FORMAT,
                            blend: p.blending.to_wgpu_blend(),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview: None,
                    cache: None,
                })
            });
            let Some(source) = (if p.source == RT_SCENE {
                Some(&self.scene)
            } else {
                targets.get(p.source)
            }) else {
                continue;
            };
            let uniforms = BloomUniforms {
                texel_size: [1.0 / source.width as f32, 1.0 / source.height as f32],
                // Finite-only at plan build is not enough (a hand-built plan, or a
                // huge finite strength): strength multiplies the bloom colour
                // into the HDR half-float scene, so clamp to the sane range the
                // plan builder enforces.
                strength: if plan.strength.is_finite() {
                    plan.strength.clamp(0.0, 16.0)
                } else {
                    0.0
                },
                threshold: if plan.threshold.is_finite() {
                    plan.threshold.clamp(0.0, 65504.0)
                } else {
                    0.0
                },
            };
            let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("scene_bloom_uniforms"),
                contents: bytemuck::bytes_of(&uniforms),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("scene_bloom_bg"),
                layout: &bloom_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&source.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.clamp_sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(&self.full_frame.view),
                    },
                ],
            });
            passes.push((p.clone(), buffer, bind_group));
        }
        GpuBloom {
            targets,
            passes,
            pipelines,
        }
    }

    /// Marks `scene` as changed when `dest` is the scene, so the next `full_frame` copy runs.
    fn mark_drawn(&self, dest: &GpuTarget) {
        if std::ptr::eq(dest, &self.scene) {
            self.full_frame_stale
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Copies a non-scene destination (a composition group's target,
    /// already holding the group backdrop plus any members drawn so
    /// far) into the `full_frame` scratch the refract bind group
    /// samples, so refracting sets inside a group execute against the
    /// group backdrop instead of being skipped. The copy marks
    /// `full_frame` stale: the next scene copy refreshes it.
    fn copy_target_to_full_frame(&self, encoder: &mut wgpu::CommandEncoder, dest: &GpuTarget) {
        let (w, h) = (
            dest.width.min(self.full_frame.width),
            dest.height.min(self.full_frame.height),
        );
        if w == 0 || h == 0 {
            return;
        }
        encoder.copy_texture_to_texture(
            dest.texture.as_image_copy(),
            self.full_frame.texture.as_image_copy(),
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.full_frame_stale
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Restores the scene snapshot into `full_frame` unconditionally
    /// (scene contents, cleared stale flag): used after a group
    /// refract transiently copied the group target over `full_frame`
    /// for its backdrop, so later scene-sampling members (whose
    /// refresh gate requires `into_scene`) still read the snapshot
    /// taken at group entry instead of the partial group contents.
    fn restore_scene_to_full_frame(&self, encoder: &mut wgpu::CommandEncoder) {
        encoder.copy_texture_to_texture(
            self.scene.texture.as_image_copy(),
            self.full_frame.texture.as_image_copy(),
            wgpu::Extent3d {
                width: self.scene.width,
                height: self.scene.height,
                depth_or_array_layers: 1,
            },
        );
        self.full_frame_stale
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Copies the scene into `full_frame` unless it already holds the current scene.
    fn copy_scene_to_full_frame(&self, encoder: &mut wgpu::CommandEncoder) {
        if !self
            .full_frame_stale
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        encoder.copy_texture_to_texture(
            self.scene.texture.as_image_copy(),
            self.full_frame.texture.as_image_copy(),
            wgpu::Extent3d {
                width: self.scene.width,
                height: self.scene.height,
                depth_or_array_layers: 1,
            },
        );
    }

    fn write_we_uniforms(
        queue: &wgpu::Queue,
        pass: &GpuPass,
        base: &UniformValues,
        live: Option<&HashMap<String, Value>>,
    ) {
        let mut values = base.clone();
        values.texture_resolutions = pass.resolutions;
        if let Some(sheet) = &pass.sprite {
            let (rot, tr) = sheet.uniforms(base.time);
            values.texture0_rotation = rot;
            values.texture0_translation = tr;
        }
        let mut up = pass.upload.lock().unwrap_or_else(|e| e.into_inner());
        let UniformUpload {
            last,
            bytes,
            floats,
            live_src,
            live_mapped,
        } = &mut *up;
        let constants = match live {
            // Script-driven `constantshadervalues` replace the baked value; remap only when
            // the script's values changed since the last frame.
            Some(live) if !live.is_empty() => {
                refresh_live_constants(
                    live_src,
                    live_mapped,
                    &pass.raw_constants,
                    &pass.metadata,
                    live,
                );
                &*live_mapped
            }
            _ => &pass.constants,
        };
        pack_uniform_block_into(
            &pass.uniform_fields,
            pass.uniform_size,
            &values,
            constants,
            bytes,
            floats,
        );
        // Static constants and an unchanged matrix leave the block identical to last frame.
        if *bytes != *last {
            queue.write_buffer(&pass.uniform_buffer, 0, bytes);
            std::mem::swap(last, bytes);
        }
    }

    /// Draws `graph` into `target_view`: clears to `clearcolor`, runs every visible layer through
    /// its effect chain (copying the scene into `_rt_FullFrameBuffer` first when a pass binds
    /// it), draws particles, applies bloom and blits the scene target into `target_view`.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        graph: &SceneGraph,
        camera: &CameraState,
        frame: &FrameUniformInputs,
    ) {
        // The scene is cleared below, so `full_frame` is out of date at the start of a frame.
        self.full_frame_stale
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.direct_draw_count
            .store(0, std::sync::atomic::Ordering::Relaxed);
        // A non-finite frame input must not poison `last_pointer` (or the puppet pose
        // hash / clock) for every following frame.
        let finite_or = |v: f32, default: f32| if v.is_finite() { v } else { default };
        let frame_time = finite_or(frame.time, 0.0);
        let pointer = Vec2::new(
            finite_or(frame.pointer.x, 0.5),
            finite_or(frame.pointer.y, 0.5),
        );
        let pointer_last = Vec2::new(
            finite_or(self.last_pointer.x, 0.5),
            finite_or(self.last_pointer.y, 0.5),
        );
        self.last_pointer = pointer;
        // `g_Daytime` is the LOCAL fraction of day: the host's offset
        // when supplied (`frame.local_offset_secs`), else the system
        // local timezone — not UTC, which put the fraction hours out
        // on every non-UTC host.
        let daytime = match frame.local_offset_secs.filter(|v| v.is_finite()) {
            Some(offset) => {
                ((chrono::Utc::now().timestamp() as f64 + offset as f64).rem_euclid(86_400.0)
                    / 86_400.0) as f32
            }
            None => {
                use chrono::Timelike;
                let now = chrono::Local::now();
                ((now.hour() * 3600 + now.minute() * 60 + now.second()) as f32
                    + now.nanosecond() as f32 / 1e9)
                    / 86_400.0
            }
        };
        let general = &graph.scene.general;
        let base_values = UniformValues {
            time: frame_time,
            daytime,
            pointer,
            pointer_last,
            parallax_position: {
                let cam = &graph.camera;
                if cam.parallax_enabled {
                    let p = Vec2::splat(0.5)
                        + (pointer - Vec2::splat(0.5))
                            * finite_or(cam.parallax_mouse_influence, 0.0);
                    Vec2::new(finite_or(p.x, 0.5), finite_or(p.y, 0.5))
                } else {
                    Vec2::splat(0.5)
                }
            },
            texel_size: Vec2::new(
                1.0 / self.scene.width as f32,
                1.0 / self.scene.height as f32,
            ),
            // Raw parsed values saturated like every other HDR-bound uniform:
            // a huge/NaN ambient term uploaded verbatim overflowed the f16
            // half-float range (or poisoned every lit shader with NaN).
            ambient_color: {
                let c = general
                    .ambientcolor
                    .as_deref()
                    .map(|s| truongpaper_we_formats::parse_vec3_or(s, Vec3::splat(0.3)))
                    .unwrap_or(Vec3::splat(0.3));
                Vec3::new(hdr_scalar(c.x), hdr_scalar(c.y), hdr_scalar(c.z))
            },
            skylight_color: {
                let c = general
                    .skylightcolor
                    .as_deref()
                    .map(|s| truongpaper_we_formats::parse_vec3_or(s, Vec3::splat(0.3)))
                    .unwrap_or(Vec3::splat(0.3));
                Vec3::new(hdr_scalar(c.x), hdr_scalar(c.y), hdr_scalar(c.z))
            },
            audio_left: frame.audio_64[0].map(|v| finite_or(v, 0.0)),
            audio_right: frame.audio_64[1].map(|v| finite_or(v, 0.0)),
            ..UniformValues::default()
        };

        let clear = if graph.clear_enabled {
            // Clamped to ±32752 (half the f16 range), not just the f16
            // range: a finite-but-huge clear colour became infinity on
            // store, and even a legal 65504 clear left the destination
            // above the additive invariant's half-range headroom — a
            // following additive draw (src ≤32752) summed past 65504 in
            // the blend unit. The clear is the first write of the frame,
            // so it must satisfy the same ≤32752 destination invariant
            // every other internal write keeps (`blend_bounded_wgsl`).
            let clear_ch = |v: f32| hdr_scalar(v).clamp(-32752.0, 32752.0) as f64;
            wgpu::Color {
                r: clear_ch(graph.clear_color.x),
                g: clear_ch(graph.clear_color.y),
                b: clear_ch(graph.clear_color.z),
                a: 1.0,
            }
        } else {
            wgpu::Color::TRANSPARENT
        };
        run_pass(
            encoder,
            "scene_clear",
            &self.scene.view,
            Some(clear),
            |_| {},
        );

        if let Some(m) = &self.model3d {
            m.begin_frame();
        }
        let layer_count = graph.layers.len().min(self.layers.len());
        // Live size refresh (cheap per-frame check): image/composition
        // layers bake plan FBO sizes and quads at load, so a
        // keyframe/script/user-bound `transform.size` change was ignored
        // until reload (solid/text layers already honour it live).
        // Rebuild when the effective size differs from the baked size;
        // if a referenced layer's output was replaced, rebind every
        // layer sampling it.
        let mut outputs_replaced = false;
        for li in 0..layer_count {
            let layer = &graph.layers[li];
            let effective = (
                layer_baked_size_px(layer.transform.size.x),
                layer_baked_size_px(layer.transform.size.y),
            );
            let stale = matches!(
                &layer.kind,
                SceneLayerKind::Image { .. } | SceneLayerKind::Composition { .. }
            ) && matches!(
                self.layers[li].as_ref(),
                Some(GpuLayer::Effects(fx)) if fx.baked_size != effective
            );
            if stale {
                outputs_replaced |= self.refresh_effect_layer_size(device, li, layer, effective);
            }
        }
        if outputs_replaced {
            for li in 0..layer_count {
                // Effects, models and particles can all bind a replaced
                // layer output (model diffuse/mask composites, particle
                // `_rt_` colour/normal slots): rebind every kind against
                // the fresh targets, not just effect layers.
                match self.layers[li].take() {
                    Some(GpuLayer::Effects(mut fx)) => {
                        self.rebind_effect_layer(device, &graph.layers[li], &mut fx);
                        self.layers[li] = Some(GpuLayer::Effects(fx));
                    }
                    Some(GpuLayer::Model(mut model)) => {
                        self.rebind_model_layer(device, &mut model);
                        self.layers[li] = Some(GpuLayer::Model(model));
                    }
                    Some(GpuLayer::Particles(mut ps)) => {
                        self.rebind_particles(device, &mut ps);
                        self.layers[li] = Some(GpuLayer::Particles(ps));
                    }
                    other => {
                        self.layers[li] = other;
                    }
                }
            }
        }
        // Total text bytes once per frame: each text layer's charge is
        // the total minus its own (the per-layer rescan was O(n²) in
        // text layers). The snapshot is adjusted incrementally as
        // `update_text` mutates each layer below (delta = new own bytes
        // − old own bytes): a stale pre-loop total let layers updated
        // later in the frame compute their charge against the bytes
        // earlier layers occupied BEFORE this frame's growth, so the
        // aggregate budget overshot within a single frame.
        let mut total_text_bytes: u64 = self
            .layers
            .iter()
            .filter_map(|l| l.as_ref())
            .filter_map(|l| match l {
                GpuLayer::Text(t) => Some(text_layer_bytes(t)),
                _ => None,
            })
            .fold(0u64, u64::saturating_add);
        for li in 0..layer_count {
            let layer = &graph.layers[li];
            if !graph.effective_visible(li)
                && layer
                    .id
                    .is_none_or(|id| !self.layer_outputs.contains_key(&id))
            {
                continue;
            }
            if let SceneLayerKind::Text { text, style } = &layer.kind {
                // Aggregate text charge of every other text layer
                // (computed before the mutable borrow of this layer).
                let own_text_bytes = match &self.layers[li] {
                    Some(GpuLayer::Text(t)) => text_layer_bytes(t),
                    _ => 0,
                };
                let other_text_bytes = total_text_bytes.saturating_sub(own_text_bytes);
                if let Some(GpuLayer::Text(t)) = self.layers[li].as_mut() {
                    Self::update_text(
                        device,
                        queue,
                        &self.simple_layout,
                        &self.clamp_sampler,
                        t,
                        layer.transform.size,
                        text,
                        style,
                        other_text_bytes,
                    );
                }
                // Fold this layer's post-update charge into the running
                // total so later layers in the same frame charge
                // against current bytes, not the pre-loop snapshot.
                let updated_own_text_bytes = match &self.layers[li] {
                    Some(GpuLayer::Text(t)) => text_layer_bytes(t),
                    _ => 0,
                };
                total_text_bytes = total_text_bytes
                    .saturating_sub(own_text_bytes)
                    .saturating_add(updated_own_text_bytes);
            }
            match self.layers[li].as_mut() {
                Some(GpuLayer::Effects(fx)) => {
                    // Puppet deformation (CPU skinning).
                    if let Some(p) = fx.puppet.as_mut() {
                        let configured = graph
                            .scene
                            .objects
                            .get(layer.object_index)
                            .map(|o| o.animation_layers.as_slice())
                            .unwrap_or_default();
                        let mut clips: Vec<_> = configured
                            .iter()
                            .filter(|clip| resolve_bound_bool(&clip.visible, &graph.user_props))
                            .map(|clip| PuppetLayer {
                                animation: clip.animation,
                                blend: resolve_bound_value(&clip.blend, &graph.user_props),
                                rate: resolve_bound_value(&clip.rate, &graph.user_props),
                                additive: clip.additive,
                            })
                            .collect();
                        if configured.is_empty() {
                            if let Some(clip) = p.skeleton.animations.first() {
                                clips.push(PuppetLayer {
                                    animation: clip.id,
                                    blend: 1.0,
                                    rate: 1.0,
                                    additive: false,
                                });
                            }
                        }
                        let pose_hash = {
                            use std::hash::{Hash, Hasher};
                            let mut h = std::collections::hash_map::DefaultHasher::new();
                            frame_time.to_bits().hash(&mut h);
                            for c in &clips {
                                c.animation.hash(&mut h);
                                c.blend.to_bits().hash(&mut h);
                                c.rate.to_bits().hash(&mut h);
                                c.additive.hash(&mut h);
                            }
                            h.finish()
                        };
                        // A paused scene (same time, same clips) keeps the uploaded pose.
                        if p.pose_hash != Some(pose_hash) {
                            p.pose_hash = Some(pose_hash);
                            let bones = layered_bone_matrices(&p.skeleton, &clips, frame_time);
                            let positions = PuppetDeformer::deform(&p.vertices, &bones, &[]);
                            p.scratch.clear();
                            p.scratch
                                .extend(positions.iter().zip(p.vertices.iter()).map(|(pos, v)| {
                                    LayerVertex {
                                        position: *pos,
                                        // Base and effect passes already crop the source padding.
                                        texcoord: v.uv,
                                    }
                                }));
                            if !p.scratch.is_empty() {
                                queue.write_buffer(
                                    &p.vertex_buffer,
                                    0,
                                    bytemuck::cast_slice(&p.scratch),
                                );
                            }
                        }
                    }
                }
                Some(GpuLayer::Particles(ps)) => {
                    if let Some(sys) = graph.particle_system(li) {
                        let geo = &mut ps.geo;
                        for g in geo.iter_mut() {
                            g.vertices.clear();
                            g.indices.clear();
                        }
                        sys.gather_geometry(&ps.plan, &ps.sheets, geo);
                        for (set, &pi) in ps.sets.iter_mut().zip(&ps.set_plan) {
                            let g = &mut geo[pi];
                            g.fit(set.capacity);
                            // Sprite indices are the fixed pattern already in the buffer.
                            set.index_count = if set.rope {
                                g.indices.len()
                            } else {
                                g.vertices.len() / 4 * 6
                            } as u32;
                            if !g.vertices.is_empty() {
                                queue.write_buffer(
                                    &set.vertex_buffer,
                                    0,
                                    bytemuck::cast_slice(&g.vertices),
                                );
                                if set.rope {
                                    queue.write_buffer(
                                        &set.index_buffer,
                                        0,
                                        bytemuck::cast_slice(&g.indices),
                                    );
                                }
                            }
                        }
                    } else {
                        // The system is gone: do not redraw last frame's quads.
                        for set in ps.sets.iter_mut() {
                            set.index_count = 0;
                        }
                    }
                }
                _ => {}
            }
        }

        for li in 0..layer_count {
            if self.group_owner.get(li).copied().flatten().is_none() {
                self.draw_layer(
                    device,
                    queue,
                    encoder,
                    graph,
                    camera,
                    &base_values,
                    li,
                    &self.scene,
                    Mat4::IDENTITY,
                    0,
                );
            }
        }

        if let Some(bloom) = &self.bloom {
            // Refresh the pre-bloom scene snapshot `fs_combine` clamps
            // against (a copy when the scene changed since the last one).
            if bloom
                .passes
                .iter()
                .any(|(p, _, _)| p.stage == BloomStage::Combine)
            {
                self.copy_scene_to_full_frame(encoder);
            }
            for (p, _buffer, bind_group) in &bloom.passes {
                let Some(view) = (if p.target == RT_SCENE {
                    Some(&self.scene.view)
                } else {
                    bloom.targets.get(p.target).map(|t| &t.view)
                }) else {
                    continue;
                };
                let clear = (p.target != RT_SCENE).then_some(wgpu::Color::BLACK);
                let Some(pipeline) = bloom.pipelines.get(&p.stage) else {
                    continue;
                };
                run_pass(encoder, p.stage.fragment_entry_point(), view, clear, |rp| {
                    rp.set_pipeline(pipeline);
                    rp.set_bind_group(0, bind_group, &[]);
                    rp.draw(0..3, 0..1);
                });
            }
        }

        let pipeline = &self.composite_pipelines[&(self.target_format, BlendMode::Normal)];
        run_pass(
            encoder,
            "scene_blit",
            target_view,
            Some(wgpu::Color::BLACK),
            |rp| {
                rp.set_pipeline(pipeline);
                rp.set_bind_group(0, &self.blit.bind_group, &[]);
                rp.set_vertex_buffer(0, self.fullscreen_quad.slice(..));
                rp.set_index_buffer(self.quad_indices.slice(..), wgpu::IndexFormat::Uint16);
                rp.draw_indexed(0..6, 0, 0..1);
            },
        );
    }

    /// Draws layer `li` into `dest` (the scene, or a composition group target). `pre` maps the
    /// scene's clip space into `dest` (identity for the scene).
    #[allow(clippy::too_many_arguments)]
    fn draw_layer(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        graph: &SceneGraph,
        camera: &CameraState,
        base_values: &UniformValues,
        li: usize,
        dest: &GpuTarget,
        pre: Mat4,
        depth: usize,
    ) {
        // Group nesting recurses draw_layer -> render_effect_layer ->
        // draw_layer: ~10^3 nested copybackground:false/color groups
        // overflowed the stack on the first frame (the FBO budget
        // shrinks targets, never the nesting count). Cap the depth and
        // skip beyond it (logged once).
        const MAX_GROUP_DEPTH: usize = 32;
        if depth > MAX_GROUP_DEPTH {
            static DEPTH_LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !DEPTH_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::warn!(
                    "composition group nesting exceeds {MAX_GROUP_DEPTH} levels; deeper groups skipped"
                );
            }
            return;
        }
        let layer = &graph.layers[li];
        if !graph.effective_visible(li)
            && layer
                .id
                .is_none_or(|id| !self.layer_outputs.contains_key(&id))
        {
            // An invisible group whose own output is unreferenced may
            // still hold a descendant whose composite output *is*
            // referenced: returning here would skip `render_effect_layer`'s
            // descendant-clear path and leave that output stale. Route
            // such groups through the clearing path below.
            let has_referenced_descendant = match self.layers.get(li) {
                Some(Some(GpuLayer::Effects(fx))) if fx.group.is_some() => {
                    let mut stack: Vec<usize> = fx
                        .group
                        .as_ref()
                        .map(|g| g.members.clone())
                        .unwrap_or_default();
                    let mut seen: std::collections::HashSet<usize> =
                        std::collections::HashSet::new();
                    let mut found = false;
                    while let Some(mi) = stack.pop() {
                        if !seen.insert(mi) {
                            continue;
                        }
                        if graph
                            .layers
                            .get(mi)
                            .and_then(|l| l.id)
                            .is_some_and(|id| self.layer_outputs.contains_key(&id))
                        {
                            found = true;
                            break;
                        }
                        if let Some(Some(GpuLayer::Effects(mfx))) = self.layers.get(mi) {
                            if let Some(mg) = &mfx.group {
                                stack.extend(mg.members.iter().copied());
                            }
                        }
                    }
                    found
                }
                _ => false,
            };
            if !has_referenced_descendant {
                return;
            }
        }
        let mut matrices = graph.layer_pass_matrices(li, camera);
        // The un-premultiplied scene-clip MVP: composition captures sample the full-frame
        // scene texture (scene clip space), so at nesting depth >= 2 the group-premultiplied
        // MVP below would map the backdrop through the outer group's space instead.
        let scene_mvp = matrices.model_view_projection;
        if pre != Mat4::IDENTITY {
            matrices.model_view_projection = mat4_mul_sane(pre, matrices.model_view_projection);
            matrices.model_view_projection_inverse =
                finite_inverse(&matrices.model_view_projection);
            matrices.view_projection = mat4_mul_sane(pre, matrices.view_projection);
            // Record the premultiply itself: model draws key their
            // front-face flip to det(model)*det(view)*det(capture), and
            // folding `pre` into the MVP alone flipped winding under a
            // mirrored group capture without flipping the cull.
            matrices.capture = pre;
        }
        let Some(gpu) = self.layers[li].as_ref() else {
            return;
        };
        match gpu {
            GpuLayer::Effects(fx) => {
                self.render_effect_layer(
                    device,
                    queue,
                    encoder,
                    graph,
                    camera,
                    base_values,
                    li,
                    fx,
                    &matrices,
                    scene_mvp,
                    dest,
                    depth,
                );
            }
            GpuLayer::Text(t) => {
                if !graph.effective_visible(li) {
                    return;
                }
                queue.write_buffer(
                    &t.draw.uniform,
                    0,
                    bytemuck::bytes_of(&SimpleUniforms::new(
                        mat4_mul_sane(
                            matrices.model_view_projection,
                            Mat4::from_translation(t.quad_offset.extend(0.0)),
                        ),
                        hdr_tint(layer.color, layer.brightness, layer.alpha),
                    )),
                );
                queue.write_buffer(
                    &t.quad,
                    0,
                    bytemuck::cast_slice(&layer_quad_vertices(t.quad_size, [1.0, 1.0])),
                );
                let pipeline = &self.composite_pipelines[&(HDR_FORMAT, BlendMode::Translucent)];
                self.mark_drawn(dest);
                run_pass(encoder, "scene_text", &dest.view, None, |rp| {
                    rp.set_pipeline(pipeline);
                    rp.set_bind_group(0, &t.draw.bind_group, &[]);
                    rp.set_vertex_buffer(0, t.quad.slice(..));
                    rp.set_index_buffer(self.quad_indices.slice(..), wgpu::IndexFormat::Uint16);
                    rp.draw_indexed(0..6, 0, 0..1);
                });
            }
            GpuLayer::Model(model) => {
                let Some(res) = &self.model3d else { return };
                if !graph.effective_visible(li) || layer.alpha <= 0.0 {
                    return;
                }
                // Top-level `_rt_FullFrameBuffer` refresh (mirrors the
                // `into_scene` gate in `render_effect_layer`): a model
                // slot bound to the full-frame copy samples the scene
                // so far, so copy it fresh before the draw when this
                // layer draws straight into the scene. Nested (group
                // target) draws keep the load-bound view refreshing via
                // the group-entry gate.
                if std::ptr::eq(dest, &self.scene)
                    && model
                        .texture_sources()
                        .iter()
                        .any(|s| matches!(s, Some(ModelTextureSource::FullFrame)))
                {
                    self.copy_scene_to_full_frame(encoder);
                }
                self.mark_drawn(dest);
                res.draw_sized_with_color_identity(
                    device,
                    queue,
                    encoder,
                    &dest.view,
                    (dest.width, dest.height),
                    dest.depth_identity,
                    model,
                    &ModelFrame {
                        mvp: matrices.model_view_projection,
                        model: matrices.model,
                        view: matrices.view,
                        capture: matrices.capture,
                        tint: hdr_tint(layer.color, layer.brightness, layer.alpha),
                        ambient: saturating_add3(
                            base_values.ambient_color,
                            base_values.skylight_color,
                        ),
                        light_dir: DEFAULT_LIGHT_DIR,
                        light_color: Vec3::splat(0.6),
                    },
                );
            }
            GpuLayer::Solid(solid) => {
                if !graph.effective_visible(li) {
                    return;
                }
                let draw = &solid.draw;
                queue.write_buffer(
                    &draw.uniform,
                    0,
                    bytemuck::bytes_of(&SimpleUniforms::new(
                        matrices.model_view_projection,
                        hdr_tint(layer.color, layer.brightness, layer.alpha),
                    )),
                );
                {
                    let mut size = solid.size.lock().unwrap_or_else(|e| e.into_inner());
                    if *size != layer.transform.size {
                        *size = layer.transform.size;
                        queue.write_buffer(
                            &solid.quad,
                            0,
                            bytemuck::cast_slice(&layer_quad_vertices(*size, [1.0, 1.0])),
                        );
                    }
                }
                let pipeline = &self.composite_pipelines[&(HDR_FORMAT, BlendMode::Translucent)];
                self.mark_drawn(dest);
                run_pass(encoder, "scene_solid", &dest.view, None, |rp| {
                    rp.set_pipeline(pipeline);
                    rp.set_bind_group(0, &draw.bind_group, &[]);
                    rp.set_vertex_buffer(0, solid.quad.slice(..));
                    rp.set_index_buffer(self.quad_indices.slice(..), wgpu::IndexFormat::Uint16);
                    rp.draw_indexed(0..6, 0, 0..1);
                });
            }
            GpuLayer::Particles(ps) => {
                if !graph.effective_visible(li) {
                    return;
                }
                let uniforms = SimpleUniforms::new(
                    matrices.model_view_projection,
                    hdr_tint(layer.color, layer.brightness, layer.alpha),
                );
                for set in &ps.sets {
                    if set.index_count != 0 {
                        queue.write_buffer(&set.draw.uniform, 0, bytemuck::bytes_of(&uniforms));
                    }
                }
                let sets = &ps.sets;
                let mut idx = 0;
                while idx < sets.len() {
                    let set = &sets[idx];
                    if set.index_count == 0 {
                        idx += 1;
                        continue;
                    }
                    if let Some(refract) = &set.refract {
                        idx += 1;
                        let Some((_, pipeline)) = &self.particle_refract else {
                            continue;
                        };
                        // No normal map means no bend, so there is nothing to draw.
                        let Some(group) = &refract.group else {
                            continue;
                        };
                        // Backdrop refresh: the scene copy for the scene
                        // target, or the destination's own current contents
                        // (group backdrop + members drawn so far) copied
                        // into the same scratch for a composition group —
                        // refracting sets in a group execute against the
                        // group backdrop instead of being skipped.
                        let into_scene = std::ptr::eq(dest, &self.scene);
                        if into_scene {
                            self.copy_scene_to_full_frame(encoder);
                        } else {
                            self.copy_target_to_full_frame(encoder, dest);
                        }
                        self.mark_drawn(dest);
                        // Per-draw destination dims: the refraction
                        // offset converts UV→destination pixels (not
                        // backdrop pixels) so smaller group targets do
                        // not over-bend by the backdrop/dest ratio.
                        if let Some(params) = &refract.params {
                            queue.write_buffer(
                                params,
                                0,
                                bytemuck::cast_slice(&[
                                    refract.amount,
                                    0.0f32,
                                    0.0,
                                    0.0,
                                    dest.width as f32,
                                    dest.height as f32,
                                    0.0,
                                    0.0,
                                ]),
                            );
                        }
                        run_pass(encoder, "scene_particles_refract", &dest.view, None, |rp| {
                            rp.set_pipeline(pipeline);
                            rp.set_bind_group(0, &set.draw.bind_group, &[]);
                            rp.set_bind_group(1, group, &[]);
                            rp.set_vertex_buffer(0, set.vertex_buffer.slice(..));
                            rp.set_index_buffer(
                                set.index_buffer.slice(..),
                                wgpu::IndexFormat::Uint16,
                            );
                            rp.draw_indexed(0..set.index_count, 0, 0..1);
                        });
                        if !into_scene {
                            // The group-so-far copy above transiently
                            // replaced the scene snapshot in
                            // `full_frame`; restore it so later
                            // scene-sampling members (and the parent
                            // group's `_rt_FullFrameBuffer` reads) see
                            // the snapshot, not the partial group.
                            self.restore_scene_to_full_frame(encoder);
                        }
                        continue;
                    }
                    // Consecutive plain sets draw into the same target: one pass for the run.
                    let mut end = idx + 1;
                    while end < sets.len() && sets[end].refract.is_none() {
                        end += 1;
                    }
                    // Plain sets binding `_rt_FullFrameBuffer` sample the
                    // full-frame copy bound at load: refresh it first
                    // (scene-so-far for the scene target, the group's
                    // own contents otherwise — mirroring refract), or
                    // they sample a blank/stale frame.
                    let run_binds_full_frame = sets[idx..end]
                        .iter()
                        .any(|s| s.binds_full_frame && s.index_count != 0);
                    let into_scene_plain = std::ptr::eq(dest, &self.scene);
                    if run_binds_full_frame {
                        if into_scene_plain {
                            self.copy_scene_to_full_frame(encoder);
                        } else {
                            self.copy_target_to_full_frame(encoder, dest);
                        }
                    }
                    self.mark_drawn(dest);
                    run_pass(encoder, "scene_particles", &dest.view, None, |rp| {
                        for set in sets[idx..end].iter().filter(|s| s.index_count != 0) {
                            rp.set_pipeline(&self.particle_pipelines[&set.blending]);
                            rp.set_bind_group(0, &set.draw.bind_group, &[]);
                            rp.set_vertex_buffer(0, set.vertex_buffer.slice(..));
                            rp.set_index_buffer(
                                set.index_buffer.slice(..),
                                wgpu::IndexFormat::Uint16,
                            );
                            rp.draw_indexed(0..set.index_count, 0, 0..1);
                        }
                    });
                    if run_binds_full_frame && !into_scene_plain {
                        // The dest-so-far copy transiently replaced the
                        // scene snapshot in `full_frame` (see refract).
                        self.restore_scene_to_full_frame(encoder);
                    }
                    idx = end;
                }
            }
        }
    }

    /// Draws a plain image layer straight into `dest` (see [`GpuEffectLayer::direct`]).
    #[allow(clippy::too_many_arguments)]
    fn draw_direct(
        &self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        fx: &GpuEffectLayer,
        layer: &SceneLayer,
        base_values: &UniformValues,
        matrices: &PassMatrices,
        blend: BlendMode,
        dest: &GpuTarget,
    ) {
        self.direct_draw_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.mark_drawn(dest);
        let vb = &fx.base_quad;
        if let Some(base) = &fx.base {
            let local =
                layer_local_projection(Vec2::new(fx.plan.width as f32, fx.plan.height as f32));
            // The base shader sees the scene projection where the FBO path gave it the layer's
            // own; everything else it reads is what the FBO path passed.
            // Clamp the *product* colour*brightness (like `direct_tint`): clamping
            // each factor to [0,1] first changes the result (colour 2 x brightness
            // 0.25 is 0.5, not 1 x 0.25). Alpha clamps separately.
            let tint = direct_tint(layer.color, layer.brightness, layer.alpha);
            let values = UniformValues {
                matrices: PassMatrices {
                    model_view_projection: matrices.model_view_projection,
                    model_view_projection_inverse: matrices.model_view_projection_inverse,
                    model: Mat4::IDENTITY,
                    model_inverse: Mat4::IDENTITY,
                    view_projection: local,
                    view: matrices.view,
                    capture: matrices.capture,
                },
                alpha: tint.w,
                color: tint.truncate(),
                brightness: 1.0,
                ..base_values.clone()
            };
            Self::write_we_uniforms(queue, base, &values, None);
            run_pass(encoder, "scene_layer_direct", &dest.view, None, |rp| {
                rp.set_pipeline(&base.pipeline);
                rp.set_bind_group(0, &base.uniform_bind_group, &[]);
                rp.set_bind_group(1, &base.texture_bind_group, &[]);
                rp.set_vertex_buffer(0, vb.slice(..));
                rp.set_index_buffer(self.quad_indices.slice(..), wgpu::IndexFormat::Uint16);
                rp.draw_indexed(0..6, 0, 0..1);
            });
        } else if let Some(draw) = &fx.base_copy {
            queue.write_buffer(
                &draw.uniform,
                0,
                bytemuck::bytes_of(&SimpleUniforms::new(
                    matrices.model_view_projection,
                    direct_tint(layer.color, layer.brightness, layer.alpha),
                )),
            );
            let pipeline = &self.composite_pipelines[&(HDR_FORMAT, blend)];
            run_pass(encoder, "scene_layer_direct_copy", &dest.view, None, |rp| {
                rp.set_pipeline(pipeline);
                rp.set_bind_group(0, &draw.bind_group, &[]);
                rp.set_vertex_buffer(0, vb.slice(..));
                rp.set_index_buffer(self.quad_indices.slice(..), wgpu::IndexFormat::Uint16);
                rp.draw_indexed(0..6, 0, 0..1);
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_effect_layer(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        graph: &SceneGraph,
        camera: &CameraState,
        base_values: &UniformValues,
        li: usize,
        fx: &GpuEffectLayer,
        matrices: &PassMatrices,
        scene_mvp: Mat4,
        dest: &GpuTarget,
        depth: usize,
    ) {
        let layer = &graph.layers[li];
        if let Some(blend) = fx.direct {
            if graph.effective_visible(li) {
                self.draw_direct(
                    queue,
                    encoder,
                    fx,
                    layer,
                    base_values,
                    matrices,
                    blend,
                    dest,
                );
            }
            return;
        }
        let into_scene = std::ptr::eq(dest, &self.scene);
        let color_blend = is_color_blend_mode(layer.color_blend_mode)
            && graph.effective_visible(li)
            && into_scene;
        let backdrop = fx.group.as_ref().is_some_and(|g| g.backdrop.is_some());
        // A group layer's own flags say nothing about its children: a member
        // (or nested-group descendant) that binds `_rt_FullFrameBuffer` or
        // samples the scene still needs the copy before it draws into the
        // group target, and its own gate never fires there (`into_scene` is
        // false against the group target). Aggregate the members' flags (OR
        // over the whole descendant tree) into this layer's gating.
        // Precomputed at load over the whole descendant tree (member
        // flags are load-fixed); see `build_groups`.
        let members_need_full_frame = fx.members_need_full_frame;
        // The entry copy also fires for a nested group's backdrop at any
        // destination: a copybackground group inside a parent target
        // still needs a fresh scene snapshot behind it (its backdrop
        // draw below is not gated on `into_scene` either).
        if backdrop
            || (into_scene
                && (fx.plan.uses_full_frame_buffer
                    || fx.base_uses_full_frame
                    || fx.samples_scene
                    || members_need_full_frame
                    || color_blend))
        {
            self.copy_scene_to_full_frame(encoder);
        }
        let layer_size = Vec2::new(fx.plan.width as f32, fx.plan.height as f32);
        let local = layer_local_projection(layer_size);
        let local_inverse = local.inverse();
        if let Some(group) = &fx.group {
            if graph.effective_visible(li) {
                let capture = composition_capture_matrix(fx.fullscreen, local, scene_mvp);
                run_pass(
                    encoder,
                    "scene_group_clear",
                    &group.target.view,
                    Some(wgpu::Color::TRANSPARENT),
                    |_| {},
                );
                // Backdrop copy for ANY destination (not only into the
                // scene): a nested copybackground group's backdrop was
                // never drawn when its parent target was the dest.
                if let Some(draw) = &group.backdrop {
                    queue.write_buffer(
                        &draw.uniform,
                        0,
                        bytemuck::bytes_of(&SimpleUniforms::new(capture, Vec4::ONE)),
                    );
                    let pipeline = &self.composite_pipelines[&(HDR_FORMAT, BlendMode::Normal)];
                    run_pass(
                        encoder,
                        "scene_group_backdrop",
                        &group.target.view,
                        None,
                        |rp| {
                            rp.set_pipeline(pipeline);
                            rp.set_bind_group(0, &draw.bind_group, &[]);
                            rp.set_vertex_buffer(0, self.fullscreen_quad.slice(..));
                            rp.set_index_buffer(
                                self.quad_indices.slice(..),
                                wgpu::IndexFormat::Uint16,
                            );
                            rp.draw_indexed(0..6, 0, 0..1);
                        },
                    );
                }
                for &child in &group.members {
                    self.draw_layer(
                        device,
                        queue,
                        encoder,
                        graph,
                        camera,
                        base_values,
                        child,
                        &group.target,
                        capture,
                        depth + 1,
                    );
                }
            } else {
                // Invisible group: its members are not drawn, but this
                // layer still runs its steps below (a referenced group's
                // `_rt_imageLayerComposite_` is copied into its output
                // before the visibility skip), which would copy the
                // target's stale contents from an earlier frame. Clear
                // it so the copy sees this frame's empty group.
                run_pass(
                    encoder,
                    "scene_group_clear",
                    &group.target.view,
                    Some(wgpu::Color::TRANSPARENT),
                    |_| {},
                );
                // Recurse into descendants: a referenced descendant's
                // composite output (`_rt_imageLayerComposite_<id>`) is
                // never cleared or copied this frame (its layer is not
                // drawn), so it would retain its last visible image.
                // Clear every descendant's group target and composite
                // output too.
                let mut descendants: Vec<usize> = Vec::new();
                let mut seen: std::collections::HashSet<usize> = std::collections::HashSet::new();
                let mut stack: Vec<usize> = group.members.clone();
                while let Some(mi) = stack.pop() {
                    if !seen.insert(mi) {
                        continue;
                    }
                    descendants.push(mi);
                    if let Some(Some(GpuLayer::Effects(mfx))) = self.layers.get(mi) {
                        if let Some(mg) = &mfx.group {
                            stack.extend(mg.members.iter().copied());
                        }
                    }
                }
                for &mi in &descendants {
                    if let Some(Some(GpuLayer::Effects(mfx))) = self.layers.get(mi) {
                        if let Some(mg) = &mfx.group {
                            run_pass(
                                encoder,
                                "scene_group_clear_descendant",
                                &mg.target.view,
                                Some(wgpu::Color::TRANSPARENT),
                                |_| {},
                            );
                        }
                    }
                    if let Some(id) = graph.layers.get(mi).and_then(|l| l.id) {
                        if let Some(out) = self.layer_outputs.get(&id) {
                            run_pass(
                                encoder,
                                "scene_layer_output_clear_descendant",
                                &out.view,
                                Some(wgpu::Color::TRANSPARENT),
                                |_| {},
                            );
                        }
                    }
                }
            }
        }
        // Builtin uniforms carry the *raw* layer values (sanitised only against
        // NaN/overflow via `hdr_scalar`): custom shaders read `g_Brightness` and
        // `g_Alpha` on their own — folding brightness into colour and clamping alpha
        // broke them. The folded, clamped tint is still what the plain base-copy and
        // composite draws use (they multiply the sampled image directly).
        let local_values = UniformValues {
            matrices: PassMatrices {
                model_view_projection: local,
                model_view_projection_inverse: local_inverse,
                model: Mat4::IDENTITY,
                model_inverse: Mat4::IDENTITY,
                view_projection: local,
                view: matrices.view,
                capture: matrices.capture,
            },
            alpha: hdr_scalar(layer.alpha),
            color: Vec3::new(
                hdr_scalar(layer.color.x),
                hdr_scalar(layer.color.y),
                hdr_scalar(layer.color.z),
            ),
            brightness: hdr_scalar(layer.brightness),
            ..base_values.clone()
        };
        // Effect passes draw a clip-space quad (`a_Position` in -1..1) with an identity
        // model-view-projection, as in Wallpaper Engine: stock passes such as the horizontal
        // precise blur and the godrays caster write `gl_Position = vec4(a_Position, 1.0)`
        // directly, while others still multiply by `g_ModelViewProjectionMatrix`.
        let effect_values = UniformValues {
            matrices: PassMatrices {
                model_view_projection: Mat4::IDENTITY,
                model_view_projection_inverse: Mat4::IDENTITY,
                model: Mat4::IDENTITY,
                model_inverse: Mat4::IDENTITY,
                view_projection: Mat4::IDENTITY,
                view: Mat4::IDENTITY,
                capture: Mat4::IDENTITY,
            },
            ..local_values.clone()
        };
        let target_view = |id: &RenderTargetId| -> Option<&wgpu::TextureView> {
            match id {
                RenderTargetId::Scene => Some(&dest.view),
                RenderTargetId::FullFrame => None,
                other => fx.targets.get(other).map(|t| &t.view),
            }
        };
        let target_format = |id: &RenderTargetId| match id {
            RenderTargetId::Scene | RenderTargetId::FullFrame => HDR_FORMAT,
            other => fx
                .targets
                .get(other)
                .map(|t| t.format)
                .unwrap_or(HDR_FORMAT),
        };
        let transparent = Some(wgpu::Color::TRANSPARENT);

        for step in &fx.steps {
            match step {
                GpuStep::DrawBase => {
                    let Some(view) = target_view(&RenderTargetId::FboA) else {
                        continue;
                    };
                    if let Some(base) = &fx.base {
                        // Shrunk FboA: coarser texels, like effect passes.
                        let shrunk = (base.texel_scale != Vec2::ONE).then(|| {
                            let mut v = local_values.clone();
                            v.texel_size *= base.texel_scale;
                            v
                        });
                        Self::write_we_uniforms(
                            queue,
                            base,
                            shrunk.as_ref().unwrap_or(&local_values),
                            None,
                        );
                        run_pass(encoder, "scene_layer_base", view, transparent, |rp| {
                            rp.set_pipeline(&base.pipeline);
                            rp.set_bind_group(0, &base.uniform_bind_group, &[]);
                            rp.set_bind_group(1, &base.texture_bind_group, &[]);
                            rp.set_vertex_buffer(0, fx.base_quad.slice(..));
                            rp.set_index_buffer(
                                self.quad_indices.slice(..),
                                wgpu::IndexFormat::Uint16,
                            );
                            rp.draw_indexed(0..6, 0, 0..1);
                        });
                    } else if let Some(group) = &fx.group {
                        let draw = &group.base;
                        // The group's own tint (colour × brightness,
                        // alpha) multiplies HERE, at the group base copy
                        // into FboA — the same position an image layer's
                        // base tint takes, so the group's effect passes
                        // process the tinted composite and the final
                        // composite draw stays untinted (once only).
                        queue.write_buffer(
                            &draw.uniform,
                            0,
                            bytemuck::bytes_of(&SimpleUniforms::new(
                                Mat4::IDENTITY,
                                direct_tint(layer.color, layer.brightness, layer.alpha),
                            )),
                        );
                        let pipeline = &self.composite_pipelines[&(FBO_FORMAT, BlendMode::Normal)];
                        run_pass(encoder, "scene_layer_group_base", view, transparent, |rp| {
                            rp.set_pipeline(pipeline);
                            rp.set_bind_group(0, &draw.bind_group, &[]);
                            rp.set_vertex_buffer(0, self.fullscreen_quad.slice(..));
                            rp.set_index_buffer(
                                self.quad_indices.slice(..),
                                wgpu::IndexFormat::Uint16,
                            );
                            rp.draw_indexed(0..6, 0, 0..1);
                        });
                    } else if let Some(draw) = &fx.base_copy {
                        let (mvp, vb, color) = if fx.is_composition {
                            (
                                composition_capture_matrix(fx.fullscreen, local, scene_mvp),
                                &self.fullscreen_quad,
                                Vec4::ONE,
                            )
                        } else {
                            (
                                local,
                                &fx.base_quad,
                                direct_tint(layer.color, layer.brightness, layer.alpha),
                            )
                        };
                        queue.write_buffer(
                            &draw.uniform,
                            0,
                            bytemuck::bytes_of(&SimpleUniforms::new(mvp, color)),
                        );
                        let pipeline = &self.composite_pipelines[&(FBO_FORMAT, BlendMode::Normal)];
                        run_pass(encoder, "scene_layer_base_copy", view, transparent, |rp| {
                            rp.set_pipeline(pipeline);
                            rp.set_bind_group(0, &draw.bind_group, &[]);
                            rp.set_vertex_buffer(0, vb.slice(..));
                            rp.set_index_buffer(
                                self.quad_indices.slice(..),
                                wgpu::IndexFormat::Uint16,
                            );
                            rp.draw_indexed(0..6, 0, 0..1);
                        });
                    } else {
                        run_pass(
                            encoder,
                            "scene_layer_clear",
                            view,
                            Some(wgpu::Color::BLACK),
                            |_| {},
                        );
                    }
                }
                GpuStep::Pass(Some(pass)) => {
                    let Some(view) = target_view(&pass.target) else {
                        continue;
                    };
                    let pixel_values = pass.pixel_space.then(|| UniformValues {
                        matrices: PassMatrices {
                            model_view_projection: local,
                            model_view_projection_inverse: local_inverse,
                            view_projection: local,
                            ..effect_values.matrices
                        },
                        ..effect_values.clone()
                    });
                    // A shrunk FBO has coarser texels than its logical size says.
                    let shrunk = (pass.texel_scale != Vec2::ONE).then(|| {
                        let mut v = pixel_values
                            .clone()
                            .unwrap_or_else(|| effect_values.clone());
                        v.texel_size *= pass.texel_scale;
                        v
                    });
                    Self::write_we_uniforms(
                        queue,
                        pass,
                        shrunk
                            .as_ref()
                            .or(pixel_values.as_ref())
                            .unwrap_or(&effect_values),
                        graph.effect_constant_overrides(li, pass.effect_index, pass.pass_index),
                    );
                    if matches!(pass.target, RenderTargetId::Scene) {
                        self.mark_drawn(dest);
                    }
                    // Declared FBO `clear: false` preserves the target's
                    // previous contents (accumulation buffers); every other
                    // write clears transparent as before.
                    let pass_clear = fx
                        .plan
                        .all_fbos()
                        .find(|f| f.id == pass.target)
                        .map(|f| f.clear)
                        .unwrap_or(true);
                    let clear_color = pass_clear.then_some(wgpu::Color::TRANSPARENT);
                    run_pass(encoder, "scene_effect_pass", view, clear_color, |rp| {
                        rp.set_pipeline(&pass.pipeline);
                        rp.set_bind_group(0, &pass.uniform_bind_group, &[]);
                        rp.set_bind_group(1, &pass.texture_bind_group, &[]);
                        let quad = if pass.pixel_space {
                            &fx.effect_quad
                        } else {
                            &self.fullscreen_quad
                        };
                        rp.set_vertex_buffer(0, quad.slice(..));
                        rp.set_index_buffer(self.quad_indices.slice(..), wgpu::IndexFormat::Uint16);
                        rp.draw_indexed(0..6, 0, 0..1);
                    });
                }
                GpuStep::Pass(None) => {}
                GpuStep::Copy {
                    draw,
                    source,
                    target,
                } => {
                    // No allocated source (budget): the draw's bind group fell back
                    // to the white texture at build time — skip the copy instead of
                    // white-filling the target (diagnosed at build time).
                    let source_available = match source {
                        RenderTargetId::Scene | RenderTargetId::FullFrame => true,
                        RenderTargetId::LayerOutput(id) => self.layer_outputs.contains_key(id),
                        other => fx.targets.contains_key(other),
                    };
                    if !source_available {
                        continue;
                    }
                    let Some(view) = target_view(target) else {
                        continue;
                    };
                    let Some(pipeline) = self
                        .composite_pipelines
                        .get(&(target_format(target), BlendMode::Normal))
                    else {
                        continue;
                    };
                    queue.write_buffer(
                        &draw.uniform,
                        0,
                        bytemuck::bytes_of(&SimpleUniforms::new(Mat4::IDENTITY, Vec4::ONE)),
                    );
                    if matches!(target, RenderTargetId::Scene) {
                        self.mark_drawn(dest);
                    }
                    run_pass(encoder, "scene_effect_copy", view, transparent, |rp| {
                        rp.set_pipeline(pipeline);
                        rp.set_bind_group(0, &draw.bind_group, &[]);
                        rp.set_vertex_buffer(0, self.fullscreen_quad.slice(..));
                        rp.set_index_buffer(self.quad_indices.slice(..), wgpu::IndexFormat::Uint16);
                        rp.draw_indexed(0..6, 0, 0..1);
                    });
                }
                GpuStep::Composite {
                    draw,
                    blending,
                    source,
                } => {
                    // No allocated source FBO (budget): the draw's bind group fell back
                    // to the white texture — drawing it would composite a white quad.
                    // Skip like DrawBase does for a missing FBO A.
                    let source_available = match source {
                        RenderTargetId::Scene | RenderTargetId::FullFrame => true,
                        RenderTargetId::LayerOutput(id) => self.layer_outputs.contains_key(id),
                        _ => fx.targets.contains_key(source),
                    };
                    if !source_available {
                        continue;
                    }
                    if let Some(output) = layer.id.and_then(|id| self.layer_outputs.get(&id)) {
                        let source_id = source.clone();
                        if let Some(source) = fx.targets.get(source) {
                            if source.texture.size() == output.texture.size() {
                                encoder.copy_texture_to_texture(
                                    source.texture.as_image_copy(),
                                    output.texture.as_image_copy(),
                                    copy_extent(source.texture.size(), output.texture.size()),
                                );
                            } else if let Some(pipeline) = self
                                .composite_pipelines
                                .get(&(FBO_FORMAT, BlendMode::Normal))
                            {
                                // Sizes differ (a budget-shrunk layer output):
                                // a raw texture copy at the min extent crops
                                // the image to the output's top-left region.
                                // Copy scaled instead — a fullscreen quad
                                // sampling the whole source into the whole
                                // output extent (the same draw the Copy step
                                // uses for texture-to-target copies).
                                let copy_draw = self.scaled_copy_draw(
                                    device,
                                    (
                                        li,
                                        source_id,
                                        (source.texture.size().width, source.texture.size().height),
                                        (output.texture.size().width, output.texture.size().height),
                                    ),
                                    &source.view,
                                );
                                run_pass(
                                    encoder,
                                    "scene_layer_output_copy_scaled",
                                    &output.view,
                                    transparent,
                                    |rp| {
                                        rp.set_pipeline(pipeline);
                                        rp.set_bind_group(0, &copy_draw.bind_group, &[]);
                                        rp.set_vertex_buffer(0, self.fullscreen_quad.slice(..));
                                        rp.set_index_buffer(
                                            self.quad_indices.slice(..),
                                            wgpu::IndexFormat::Uint16,
                                        );
                                        rp.draw_indexed(0..6, 0, 0..1);
                                    },
                                );
                            } else {
                                encoder.copy_texture_to_texture(
                                    source.texture.as_image_copy(),
                                    output.texture.as_image_copy(),
                                    copy_extent(source.texture.size(), output.texture.size()),
                                );
                            }
                        }
                    }
                    if !graph.effective_visible(li) {
                        continue;
                    }
                    let (uniform_color, uniform_tint) = if color_blend {
                        // `fs_layer_color` reads the mode from `color.x`
                        // only; the tint rides the `tint` uniform so a
                        // non-group composition's tint applies under
                        // color blending too (it was dropped entirely
                        // when the mode splat replaced the whole color).
                        // Group compositions already tinted at the
                        // group base above keep the identity tint.
                        let tint = if fx.is_composition && fx.group.is_none() {
                            direct_tint(layer.color, layer.brightness, layer.alpha)
                        } else {
                            Vec4::ONE
                        };
                        (Vec4::splat(layer.color_blend_mode as f32), tint)
                    } else if fx.is_composition && fx.group.is_none() {
                        // Non-group composition (samples-scene copy at
                        // DrawBase): that copy stays untinted (it is the
                        // scene snapshot the effects sample), so the
                        // layer tint multiplies once HERE at the final
                        // composite. Group compositions already tinted
                        // at the group base above.
                        (
                            direct_tint(layer.color, layer.brightness, layer.alpha),
                            Vec4::ONE,
                        )
                    } else {
                        (Vec4::ONE, Vec4::ONE)
                    };
                    queue.write_buffer(
                        &draw.uniform,
                        0,
                        bytemuck::bytes_of(&SimpleUniforms::new_with_tint(
                            if fx.fullscreen {
                                Mat4::IDENTITY
                            } else {
                                matrices.model_view_projection
                            },
                            uniform_color,
                            uniform_tint,
                        )),
                    );
                    // A passthrough composition's output is the scene behind it plus its effects;
                    // an effect that lowers alpha (an opacity mask) must reveal the scene, so it
                    // is always alpha-blended, never written over the scene.
                    let blend = if fx.is_composition {
                        BlendMode::Translucent
                    } else {
                        *blending
                    };
                    let pipeline = if color_blend {
                        &self.color_blend_pipeline
                    } else {
                        &self.composite_pipelines[&(HDR_FORMAT, blend)]
                    };
                    self.mark_drawn(dest);
                    run_pass(encoder, "scene_layer_composite", &dest.view, None, |rp| {
                        rp.set_pipeline(pipeline);
                        rp.set_bind_group(0, &draw.bind_group, &[]);
                        if color_blend {
                            rp.set_bind_group(1, &self.color_blend_backdrop, &[]);
                        }
                        // Effects operate on the source image. Warp the finished image
                        // when drawing into the scene, where bones can move past the quad.
                        let (vb, ib, count, index_format) = match &fx.puppet {
                            Some(p) if p.index_count > 0 => (
                                &p.vertex_buffer,
                                &*p.index_buffer,
                                p.index_count,
                                wgpu::IndexFormat::Uint32,
                            ),
                            _ if fx.fullscreen => (
                                &self.fullscreen_quad,
                                &self.quad_indices,
                                6,
                                wgpu::IndexFormat::Uint16,
                            ),
                            _ => (
                                &fx.effect_quad,
                                &self.quad_indices,
                                6,
                                wgpu::IndexFormat::Uint16,
                            ),
                        };
                        rp.set_vertex_buffer(0, vb.slice(..));
                        rp.set_index_buffer(ib.slice(..), index_format);
                        rp.draw_indexed(0..count, 0, 0..1);
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod perf_tests {
    use super::*;
    use crate::effect_chain::FboDesc;

    fn plan(steps: Vec<EffectStep>) -> EffectChainPlan {
        let fbo = |id| FboDesc {
            id,
            width: 8,
            height: 8,
            format: FBO_FORMAT,
            clear: true,
            uvs: None,
            unique: false,
            spec: None,
        };
        EffectChainPlan {
            width: 8,
            height: 8,
            ping_pong: [fbo(RenderTargetId::FboA), fbo(RenderTargetId::FboB)],
            fbos: Vec::new(),
            steps,
            uses_full_frame_buffer: false,
            warnings: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    fn plain_steps(blending: BlendMode) -> Vec<EffectStep> {
        vec![
            EffectStep::DrawBase {
                into: RenderTargetId::FboA,
            },
            EffectStep::Composite {
                source: RenderTargetId::FboA,
                blending,
            },
        ]
    }

    #[test]
    fn plain_image_plans_draw_directly_with_their_blend() {
        assert_eq!(
            plain_image_blend(&plan(plain_steps(BlendMode::Additive))),
            Some(BlendMode::Additive)
        );
        let mut full_frame = plan(plain_steps(BlendMode::Normal));
        full_frame.uses_full_frame_buffer = true;
        assert_eq!(plain_image_blend(&full_frame), None);
        // Anything between the base draw and the composite needs the FBO.
        let mut steps = plain_steps(BlendMode::Normal);
        steps.insert(
            1,
            EffectStep::Copy {
                source: RenderTargetId::FboA,
                target: RenderTargetId::FboB,
                effect_index: 0,
                swap: false,
            },
        );
        assert_eq!(plain_image_blend(&plan(steps)), None);
        // Compositing FBO B, or no composite at all, is not a plain draw.
        let mut steps = plain_steps(BlendMode::Normal);
        steps[1] = EffectStep::Composite {
            source: RenderTargetId::FboB,
            blending: BlendMode::Normal,
        };
        assert_eq!(plain_image_blend(&plan(steps)), None);
        assert_eq!(plain_image_blend(&plan(Vec::new())), None);
    }

    #[test]
    fn only_bundled_generic_image_shaders_draw_directly() {
        let ours = "// TruongPaper clean-room base shader for image layers (\"genericimage\").\nvoid main() {}";
        assert!(is_stock_tint_shader(ours));
        assert!(!is_stock_tint_shader(
            "uniform sampler2D g_Texture1;\nvoid main() {}"
        ));
        assert!(!is_stock_tint_shader(""));
    }

    #[test]
    fn unused_ping_pong_targets_are_not_allocated() {
        let p = plan(plain_steps(BlendMode::Normal));
        assert!(plan_uses_target(&p, &RenderTargetId::FboA));
        assert!(!plan_uses_target(&p, &RenderTargetId::FboB));
        let mut steps = plain_steps(BlendMode::Normal);
        steps.insert(
            1,
            EffectStep::Copy {
                source: RenderTargetId::FboA,
                target: RenderTargetId::FboB,
                effect_index: 0,
                swap: false,
            },
        );
        assert!(plan_uses_target(&plan(steps), &RenderTargetId::FboB));
    }

    #[test]
    fn sprite_indices_follow_the_quad_pattern() {
        assert!(sprite_quad_indices(0).is_empty());
        assert_eq!(
            sprite_quad_indices(2),
            vec![0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7]
        );
        let max = sprite_quad_indices(16_000);
        assert_eq!(max.len(), 96_000);
        assert_eq!(*max.last().unwrap(), 63_999);
    }

    #[test]
    fn builtin_into_matches_builtin_floats_and_reuses_the_buffer() {
        let v = UniformValues {
            time: 2.5,
            alpha: 0.5,
            ..UniformValues::default()
        };
        let mut buf = vec![9.0; 40];
        for name in [
            "g_Time",
            "g_Color4",
            "g_ModelViewProjectionMatrix",
            "g_AudioSpectrum16Left",
            "g_Texture1Resolution",
        ] {
            assert!(builtin_uniform_into(name, &v, &mut buf));
            assert_eq!(
                Some(buf.clone()),
                builtin_uniform_floats(name, &v),
                "{name}"
            );
        }
        assert!(!builtin_uniform_into("g_Nope", &v, &mut buf));
        assert_eq!(builtin_uniform_floats("g_Nope", &v), None);
    }

    #[test]
    fn pack_into_reuses_buffers_and_matches_pack() {
        let fields = vec![ReflectedUniformField {
            name: "g_Time".into(),
            glsl_type: "float".into(),
            byte_offset: 4,
            byte_size: 4,
        }];
        let v = UniformValues {
            time: 3.0,
            ..UniformValues::default()
        };
        let want = pack_uniform_block(&fields, 32, &v);
        let (mut buf, mut floats) = (vec![7u8; 100], Vec::new());
        pack_uniform_block_into(&fields, 32, &v, &v.constants, &mut buf, &mut floats);
        assert_eq!(buf, want);
        assert_eq!(&buf[4..8], &3.0f32.to_ne_bytes());
    }

    #[test]
    fn round30_int_matrix_spellings_pack_as_integers() {
        // `imat*`/`umat*`/`bmat*` columns pack as rounded integers, not
        // f32 bits (they were classified Float by `scalar_kind_of`).
        let values = |name: &str, vals: Vec<f32>| {
            let mut v = UniformValues::default();
            v.constants.insert(name.to_string(), vals);
            v
        };
        let field = |ty: &str, size: usize| ReflectedUniformField {
            name: "g_M".into(),
            glsl_type: ty.into(),
            byte_offset: 0,
            byte_size: size,
        };
        let buf = pack_uniform_block(
            &[field("imat4", 64)],
            64,
            &values(
                "g_M",
                vec![
                    1.6, 2.4, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0,
                    15.0, 16.0,
                ],
            ),
        );
        assert_eq!(&buf[0..4], &2i32.to_le_bytes(), "1.6 rounds to int 2");
        assert_eq!(&buf[4..8], &2i32.to_le_bytes(), "2.4 rounds to int 2");
        assert_eq!(
            &buf[16..20],
            &5i32.to_le_bytes(),
            "column 1 at 16-byte stride"
        );
        let buf = pack_uniform_block(
            &[field("umat2x3", 32)],
            32,
            &values("g_M", vec![1.6, 2.0, 3.0, 4.4, 5.0, 6.0]),
        );
        assert_eq!(&buf[0..4], &2u32.to_le_bytes());
        assert_eq!(&buf[16..20], &4u32.to_le_bytes());
        let buf = pack_uniform_block(
            &[field("bmat2", 32)],
            32,
            &values("g_M", vec![1.0, 0.0, 0.0, 1.0]),
        );
        assert_eq!(&buf[0..4], &1i32.to_le_bytes());
        assert_eq!(&buf[20..24], &1i32.to_le_bytes());
    }
}

#[cfg(test)]
mod refract_tests {
    use super::*;

    #[test]
    fn refract_shader_is_valid_wgsl() {
        let module = naga::front::wgsl::parse_str(SCENE_PARTICLE_REFRACT_WGSL).expect("parse");
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("validate");
    }

    #[test]
    fn round12_lz4_block_head_decodes_prefix_past_probe_bound() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let compressed = lz4_flex::block::compress(&data);
        let head = lz4_block_head(&compressed, 1000).expect("head decodes");
        assert_eq!(head, data[..1000]);
        // A corrupt tail after a valid prefix still yields the prefix.
        let mut truncated = compressed.clone();
        truncated.truncate(compressed.len() / 2);
        if let Some(head) = lz4_block_head(&truncated, 1000) {
            assert_eq!(head, data[..head.len()]);
        }
        assert!(lz4_block_head(&[], 16).is_none());
        assert!(lz4_block_head(&compressed, 0).is_none());
    }

    #[test]
    fn round22_sprite_frame_quad_bakes_frame_rect_for_plain_copy() {
        // (36) The plain-copy fallback quad samples frame 0's rect
        // (the top-left quadrant of a 64x64 sheet), not the whole
        // atlas squeezed into [0,1]^2.
        let frame = |x: f32, y: f32| truongpaper_we_formats::TexFrameInfo {
            image_id: 0,
            frametime: 0.1,
            x,
            y,
            width: 32.0,
            width_y: 0.0,
            height_x: 0.0,
            height: 32.0,
        };
        let sheet = crate::sprite::SpriteSheet::new(&[frame(0.0, 0.0), frame(32.0, 0.0)], 64, 64)
            .expect("sheet");
        let quad = sprite_frame_quad(Vec2::new(100.0, 50.0), &sheet, 0);
        // Order: bottom-left, bottom-right, top-left, top-right.
        assert_eq!(quad[0].texcoord, [0.0, 0.5]);
        assert_eq!(quad[1].texcoord, [0.5, 0.5]);
        assert_eq!(quad[2].texcoord, [0.0, 0.0]);
        assert_eq!(quad[3].texcoord, [0.5, 0.0]);
        assert_eq!(quad[0].position, [-50.0, -25.0, 0.0]);
        assert_eq!(quad[3].position, [50.0, 25.0, 0.0]);
    }

    #[test]
    fn refract_amount_reads_constant_or_defaults() {
        let mut c: HashMap<String, Value> = HashMap::new();
        assert!((refract_amount(&c) - 0.05).abs() < 1e-6);
        c.insert(
            "ui_editor_properties_refract_amount".into(),
            Value::parse("0.5").unwrap(),
        );
        assert!((refract_amount(&c) - 0.5).abs() < 1e-6);
    }
}

#[cfg(test)]
mod hostile_size_tests {
    use super::*;

    #[test]
    fn live_constants_remap_only_when_changed() {
        let base = HashMap::new();
        let mut src = HashMap::new();
        let mut mapped = HashMap::new();
        let mut live = HashMap::new();
        live.insert("a".to_string(), Value::Number(1.0));
        assert!(refresh_live_constants(
            &mut src,
            &mut mapped,
            &base,
            &[],
            &live
        ));
        assert!(!refresh_live_constants(
            &mut src,
            &mut mapped,
            &base,
            &[],
            &live
        ));
        live.insert("a".to_string(), Value::Number(2.0));
        assert!(refresh_live_constants(
            &mut src,
            &mut mapped,
            &base,
            &[],
            &live
        ));
    }

    #[test]
    fn shrink_ratio_is_one_for_unshrunk_targets() {
        assert_eq!(shrink_ratio((640, 360), (640, 360)), Vec2::ONE);
        assert_eq!(shrink_ratio((800, 400), (400, 200)), Vec2::new(2.0, 2.0));
        assert_eq!(shrink_ratio((0, 0), (1, 1)), Vec2::ONE);
    }

    #[test]
    fn scene_targets_are_two_hdr_buffers() {
        assert_eq!(scene_target_bpp(), 8);
    }

    #[test]
    fn fit_extent_keeps_small_sizes() {
        assert_eq!(
            fit_extent(1920, 1080, 8192, MAX_TARGET_PIXELS),
            (1920, 1080)
        );
        assert_eq!(fit_extent(0, 0, 8192, MAX_TARGET_PIXELS), (1, 1));
    }

    #[test]
    fn fit_extent_clamps_huge_sizes_to_limit_and_budget() {
        let (w, h) = fit_extent(1_000_000, 1_000_000, 8192, MAX_TARGET_PIXELS);
        assert!(w <= 8192 && h <= 8192 && u64::from(w) * u64::from(h) <= MAX_TARGET_PIXELS);
        // Aspect ratio survives.
        let (w, h) = fit_extent(100_000, 50_000, 8192, MAX_TARGET_PIXELS);
        assert!(w >= 2 * h - 2 && w <= 2 * h + 2, "{w}x{h}");
        let (w, h) = fit_extent(u32::MAX, 1, 8192, MAX_TARGET_PIXELS);
        assert_eq!((w, h), (8192, 1));
    }

    #[test]
    fn fit_extent_honours_a_pixel_budget_alone() {
        let (w, h) = fit_extent(4000, 4000, u32::MAX, 1_000_000);
        assert!(u64::from(w) * u64::from(h) <= 1_000_000);
    }

    #[test]
    fn container_image_decode_rejects_oversized_png() {
        // A PNG header declaring 60000x60000 pixels is refused by the limits.
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend(13u32.to_be_bytes());
        png.extend(b"IHDR");
        png.extend(60000u32.to_be_bytes());
        png.extend(60000u32.to_be_bytes());
        png.extend([8, 6, 0, 0, 0]);
        png.extend([0, 0, 0, 0]);
        assert!(decode_container_image(&png).is_err());
    }

    #[test]
    fn mp4_dims_prefer_moov_tkhd_over_mdat_bytes() {
        let bx = |ty: &[u8; 4], payload: &[u8]| -> Vec<u8> {
            let mut v = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
            v.extend(ty.iter().copied());
            v.extend(payload.iter().copied());
            v
        };
        let tkhd = |w: u32, h: u32| -> Vec<u8> {
            let mut payload = vec![0u8; 84];
            payload[76..80].copy_from_slice(&((w << 16) as u32).to_be_bytes());
            payload[80..84].copy_from_slice(&((h << 16) as u32).to_be_bytes());
            // payload is 84 bytes; trailing dims are its last 8 bytes.
            bx(b"tkhd", &payload)
        };
        let ftyp = bx(b"ftyp", b"isom\0\0\0\0");
        // A fabricated tkhd pattern inside mdat data must not win.
        let mut data = ftyp.clone();
        data.extend(bx(b"mdat", &tkhd(16000, 16000)));
        let trak = bx(b"trak", &tkhd(1920, 1080));
        data.extend(bx(b"moov", &trak));
        assert_eq!(mp4_track_dims(&data), (1920, 1080));
        // Without a moov, the fallback returns the first plausible tkhd,
        // not the largest-area fabrication later in the data.
        let mut data = ftyp;
        data.extend(tkhd(640, 480));
        data.extend(tkhd(16000, 16000));
        assert_eq!(mp4_track_dims(&data), (640, 480));
    }

    #[test]
    fn round19_mp4_track_dims_caps_top_level_box_walk() {
        // >100k minimum-size top-level boxes: the head walk must stop
        // at the shared cap (worst-case dims) instead of marching
        // every 8-byte box over the whole scan window.
        let mut data = Vec::with_capacity(8 * 100_001);
        for _ in 0..100_001 {
            data.extend_from_slice(&8u32.to_be_bytes());
            data.extend_from_slice(b"free");
        }
        assert_eq!(mp4_track_dims(&data), (16384, 16384));
    }

    #[test]
    fn round21_mp4_inner_walk_cap_returns_worst_case_dims() {
        // A linked tkhd is found first, but >10k filler boxes inside
        // the same moov hit the inner visit cap: the unseen remainder
        // could hold any track size, so worst-case dims are charged
        // instead of the partial (640, 480) best.
        let bx = |ty: &[u8; 4], payload: &[u8]| -> Vec<u8> {
            let mut v = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
            v.extend(ty.iter().copied());
            v.extend(payload.iter().copied());
            v
        };
        let tkhd = |w: u32, h: u32| -> Vec<u8> {
            let mut payload = vec![0u8; 84];
            payload[76..80].copy_from_slice(&((w << 16) as u32).to_be_bytes());
            payload[80..84].copy_from_slice(&((h << 16) as u32).to_be_bytes());
            bx(b"tkhd", &payload)
        };
        let mut moov_payload = bx(b"trak", &tkhd(640, 480));
        for _ in 0..10_001 {
            moov_payload.extend_from_slice(&8u32.to_be_bytes());
            moov_payload.extend_from_slice(b"free");
        }
        let mut data = bx(b"ftyp", b"isom\0\0\0\0");
        data.extend(bx(b"moov", &moov_payload));
        assert_eq!(mp4_track_dims(&data), (16384, 16384));
    }

    #[test]
    fn round22_mp4_overflow_and_fallback_occurrence_caps_charge_worst_case() {
        // (33) More top-level moov boxes than the collection cap:
        // worst-case dims, not a partial/fallback result.
        let bx = |ty: &[u8; 4], payload: &[u8]| -> Vec<u8> {
            let mut v = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
            v.extend(ty.iter().copied());
            v.extend(payload.iter().copied());
            v
        };
        let mut data = Vec::new();
        for _ in 0..40 {
            data.extend(bx(b"moov", &[]));
        }
        assert_eq!(mp4_track_dims(&data), (16384, 16384));
        assert_eq!(mp4_structural_dims(&data), Some((16384, 16384)));
        // (34) Fallback byte scan: `tkhd` repeating every 4 bytes with
        // implausible sizes hits the occurrence cap and charges
        // worst-case dims instead of iterating unboundedly.
        let mut data = Vec::with_capacity(8 * 100_002);
        for _ in 0..100_002 {
            data.extend_from_slice(&0u32.to_be_bytes());
            data.extend_from_slice(b"tkhd");
        }
        assert_eq!(mp4_track_dims(&data), (16384, 16384));
    }

    #[test]
    fn round14_mp4_tail_linked_moov_and_webp_retained_estimate() {
        let bx = |ty: &[u8; 4], payload: &[u8]| -> Vec<u8> {
            let mut v = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
            v.extend(ty.iter().copied());
            v.extend(payload.iter().copied());
            v
        };
        let tkhd = |w: u32, h: u32| -> Vec<u8> {
            let mut payload = vec![0u8; 84];
            payload[76..80].copy_from_slice(&((w << 16) as u32).to_be_bytes());
            payload[80..84].copy_from_slice(&((h << 16) as u32).to_be_bytes());
            bx(b"tkhd", &payload)
        };
        // Tail window: fabricated tkhd bytes in `mdat` come first, but the
        // structurally linked EOF `moov` wins — and the LAST linked moov
        // wins over an earlier linked one.
        let mut tail = bx(b"mdat", &tkhd(16000, 16000));
        tail.extend(bx(b"moov", &bx(b"trak", &tkhd(320, 240))));
        tail.extend(bx(b"moov", &bx(b"trak", &tkhd(1920, 1080))));
        assert_eq!(mp4_tail_linked_dims(&tail), Some((1920, 1080)));
        // WebP estimator charges the shared retained-peak allowance
        // (animated retention = 2x RGBA canvas) per image at header dims.
        let mut webp = Vec::new();
        webp.extend(b"RIFF");
        webp.extend(0u32.to_le_bytes());
        webp.extend(b"WEBP");
        webp.extend(b"VP8X");
        webp.extend(10u32.to_le_bytes());
        webp.extend([0x02, 0, 0, 0]);
        webp.extend(&99u32.to_le_bytes()[..3]);
        webp.extend(&99u32.to_le_bytes()[..3]);
        let px = 100u64 * 100;
        let est = tex_payload_native_estimate(&webp, 100, 100);
        assert!(est >= px * 4 + px * 4 * 2, "{est}");
    }

    #[test]
    fn round16_mp4_tail_occurrence_cap_and_refract_amount_forms() {
        // A tail window of repeated plausible `moov` boxes hits the
        // occurrence cap and charges worst-case dims instead of
        // walking child boxes per occurrence.
        let mut tail = Vec::new();
        for _ in 0..2000 {
            tail.extend(8u32.to_be_bytes());
            tail.extend(b"moov");
        }
        assert_eq!(mp4_tail_linked_dims(&tail), Some((16384, 16384)));
        // Refract amount reads string and bound-object forms, not only
        // plain numbers.
        let mut c: HashMap<String, Value> = HashMap::new();
        c.insert(
            "ui_editor_properties_refract_amount".into(),
            Value::String("0.25".into()),
        );
        assert!((refract_amount(&c) - 0.25).abs() < 1e-6);
        c.insert(
            "ui_editor_properties_refract_amount".into(),
            Value::parse(r#"{"value": 0.75}"#).unwrap(),
        );
        assert!((refract_amount(&c) - 0.75).abs() < 1e-6);
        c.insert(
            "ui_editor_properties_refract_amount".into(),
            Value::String("not-a-number".into()),
        );
        assert!((refract_amount(&c) - 0.05).abs() < 1e-6);
    }
}

#[cfg(test)]
mod round13_tests {
    use super::*;

    #[test]
    fn copy_extent_takes_the_smaller_size() {
        let a = wgpu::Extent3d {
            width: 100,
            height: 20,
            depth_or_array_layers: 1,
        };
        let b = wgpu::Extent3d {
            width: 50,
            height: 40,
            depth_or_array_layers: 1,
        };
        let e = copy_extent(a, b);
        assert_eq!((e.width, e.height, e.depth_or_array_layers), (50, 20, 1));
    }

    #[test]
    fn direct_tint_clamps_scripted_values() {
        let t = direct_tint(Vec3::new(2.0, 0.5, -1.0), 2.0, 3.0);
        assert_eq!(t, Vec4::new(1.0, 1.0, 0.0, 1.0));
        let t = direct_tint(Vec3::new(0.5, 0.25, 1.0), 0.5, 0.5);
        assert_eq!(t, Vec4::new(0.25, 0.125, 0.5, 0.5));
        let t = direct_tint(Vec3::splat(f32::NAN), f32::INFINITY, f32::NAN);
        assert_eq!(t, Vec4::ZERO);
    }

    #[test]
    fn non_finite_helpers_fall_back() {
        assert_eq!(
            composition_capture_matrix(
                false,
                Mat4::IDENTITY,
                Mat4::from_scale(Vec3::splat(f32::NAN))
            ),
            Mat4::IDENTITY
        );
        assert!(layer_local_projection(Vec2::splat(f32::INFINITY)).is_finite());
        assert_eq!(json_value_floats(&Value::Number(1e300)), None);
        assert_eq!(
            json_value_floats(&Value::Array(vec![
                Value::Number(1.0),
                Value::Number(1e300)
            ])),
            None
        );
        let mut c: HashMap<String, Value> = HashMap::new();
        c.insert(
            "ui_editor_properties_refract_amount".into(),
            Value::Number(f64::INFINITY),
        );
        assert!((refract_amount(&c) - 0.05).abs() < 1e-6);
    }

    #[test]
    fn tint_driven_by_script_or_user_property() {
        use truongpaper_we_formats::UserBoundValue;
        let plain: UserBoundValue<f32> = serde_json::from_str("1.0").unwrap();
        let user: UserBoundValue<f32> =
            serde_json::from_str(r#"{ "user": "bright", "value": 1.0 }"#).unwrap();
        let script: UserBoundValue<f32> = serde_json::from_str(
            r#"{ "script": "export function update(v){return v;}", "value": 1.0 }"#,
        )
        .unwrap();
        assert!(!tint_is_driven(&plain));
        assert!(tint_is_driven(&user));
        assert!(tint_is_driven(&script));
    }

    #[test]
    fn retain_used_drops_untouched_entries() {
        let mut map: HashMap<String, u32> = [("a".into(), 1), ("b".into(), 2)].into();
        let used: std::collections::HashSet<String> = ["b".to_string()].into();
        retain_used(&mut map, &used);
        assert_eq!(map.len(), 1);
        assert!(map.contains_key("b"));
    }

    #[test]
    fn round29_riff_payload_is_not_mp4() {
        // A WebP RIFF whose size bytes read `ftyp` at offset 4 must
        // not route to the MP4 track-dims probe (0,0 bypass); a real
        // MP4 box header still does.
        assert!(!tex_payload_is_mp4(b"RIFFftypWEBP"));
        assert!(tex_payload_is_mp4(b"\x00\x00\x00\x18ftypisom"));
    }

    #[test]
    fn round49_texb0004_conditional_layout_march() {
        // WE 2.6+ conditional TEXB0004: the second word is a condition
        // COUNT (not a video bool): option records sit before the
        // first image and patch groups follow each mip payload. The
        // estimator must skip both to stay aligned.
        fn texb0004(second: i32, with_patch_groups: bool) -> Vec<u8> {
            let mut b: Vec<u8> = Vec::new();
            let mut cstr = |b: &mut Vec<u8>, s: &str| {
                b.extend_from_slice(s.as_bytes());
                b.push(0);
            };
            let mut i32s = |b: &mut Vec<u8>, v: i32| b.extend_from_slice(&v.to_le_bytes());
            cstr(&mut b, "TEXV0005");
            cstr(&mut b, "TEXI0001");
            for v in [0, 0, 64, 64, 64, 64, 0] {
                i32s(&mut b, v);
            }
            cstr(&mut b, "TEXB0004");
            i32s(&mut b, 1); // image count
            i32s(&mut b, 25); // fmt
            i32s(&mut b, second);
            if second > 0 {
                for _ in 0..second {
                    i32s(&mut b, 1);
                    i32s(&mut b, 2);
                    i32s(&mut b, 0);
                    cstr(&mut b, "{}");
                }
            }
            i32s(&mut b, 2); // mip count
                             // mip 0: 64x64, uncompressed, 4 payload bytes + patch groups
            for v in [64, 64, 0, 0, 4] {
                i32s(&mut b, v);
            }
            b.extend_from_slice(&[9, 9, 9, 9]);
            if with_patch_groups {
                i32s(&mut b, 1); // groups
                i32s(&mut b, 1); // patches
                for _ in 0..7 {
                    i32s(&mut b, 0);
                }
                i32s(&mut b, 3); // stored size
                b.extend_from_slice(&[7, 7, 7]);
            }
            // mip 1: 32x32, uncompressed, 2 payload bytes + patch groups
            for v in [32, 32, 0, 0, 2] {
                i32s(&mut b, v);
            }
            b.extend_from_slice(&[5, 5]);
            if with_patch_groups {
                i32s(&mut b, 0); // groups
            }
            b
        }
        let dims = parse_tex_header_dims_with_probe(&texb0004(2, true), false)
            .expect("conditional TEXB0004 header marches");
        assert_eq!(dims.mip_width, 64);
        assert_eq!(dims.mip_total_bytes, 64 * 64 * 4 + 32 * 32 * 4);
        assert_eq!(dims.payload_total_bytes, 6);
        assert!(!dims.is_mp4);
        // A negative condition count is not a readable container.
        assert!(parse_tex_header_dims_with_probe(&texb0004(-1, false), false).is_none());
    }
}
