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
    decode_tex_mipmap_to_rgba8, parse_mdl, parse_tex, parse_vec_components, resolve_bound_bool,
    resolve_bound_value, MdlPuppetVertex, TexFormat, WeVirtualFileSystem, FIF_UNKNOWN,
};
use wgpu::util::DeviceExt;

use crate::diagnostics::DiagnosticsLog;
use crate::effect_chain::{
    short_name, BlendMode, BloomPassPlan, BloomPlan, BloomStage, EffectChainPlan, EffectStep,
    RenderTargetId, TextureBinding, BLOOM_VERTEX_ENTRY_POINT, RT_FULL_FRAME_BUFFER, RT_SCENE,
};
use crate::json::Value;
use crate::model3d::{
    GpuModel, ModelFrame, ModelMaterial, ModelPart, ModelResources, DEFAULT_LIGHT_DIR,
};
use crate::particle_tree::{plan_draw_sets, DrawSetPlan, SetGeometry};
use crate::particles::SpriteParticleVertex;
use crate::puppet::{
    layered_bone_matrices, parse_mdl_skeleton_or_rest, PuppetDeformer, PuppetLayer, PuppetSkeleton,
};
use crate::scene_assets::{material_texture_path, shader_stage_paths, MaterialFile};
use crate::scene_graph::{CameraState, SceneGraph, SceneLayer, SceneLayerKind};
use crate::scene_math::PassMatrices;
use crate::shader_preprocessor::{
    compile_we_shader_pair, parse_uniform_comment_metadata, preprocess_we_shader_pair,
    ReflectedUniformField, UniformCommentMetadata, WE_SAMPLER_BINDING_OFFSET,
};
use crate::sprite::{sprite_atlas_count, AtlasPacker, SpriteSheet};
use crate::text::{
    bitmap_size, grow_text_box, load_font, rasterize, FontMetrics, TextCache, TextKey, TextStyle,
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

/// Whether a translated vertex shader copies `a_Position` into a varying and also transforms it by
/// `g_ModelViewProjectionMatrix` (custom effects such as the editor's "my first shader").
pub fn vertex_wants_pixel_positions(vert: &str) -> bool {
    static COPY: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let copy = COPY.get_or_init(|| {
        regex::Regex::new(r"\bv_\w+(?:\.\w+)?\s*=\s*a_Position\b").expect("valid regex")
    });
    vert.contains("g_ModelViewProjectionMatrix") && copy.is_match(vert)
}

/// Orthographic projection mapping a layer-local quad of `size` onto a whole FBO.
pub fn layer_local_projection(size: Vec2) -> Mat4 {
    let (hw, hh) = (size.x.max(1.0) * 0.5, size.y.max(1.0) * 0.5);
    Mat4::orthographic_rh(-hw, hw, -hh, hh, -1.0, 1.0)
}

/// `colorBlendMode` values composited with the backdrop-reading blend shader (Wallpaper
/// Engine's blend list: 1 darken, 2 multiply, 3 colour burn, 4 linear burn, 5 darker colour,
/// 6 lighten, 7 screen, 8 colour dodge, 9 linear dodge / add, 10 lighter colour, 11 overlay,
/// 12 soft light, 13 hard light, 18 difference, 19 exclusion, 20 subtract, 31 additive light).
/// 0 is normal.
pub fn is_color_blend_mode(mode: i32) -> bool {
    matches!(mode, 1..=13 | 18..=20 | 31)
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
    // Layers are flat (input z = 0) and may have a zero z scale, so invert the xy/w part only.
    let mut flat = layer_mvp;
    flat.z_axis = glam::Vec4::Z;
    let mut rows = flat.transpose();
    rows.z_axis = glam::Vec4::Z;
    let flat = rows.transpose();
    if flat.determinant().abs() <= f32::EPSILON * f32::EPSILON {
        return Mat4::IDENTITY;
    }
    let mut rows = (local * flat.inverse()).transpose();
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

/// Texture slots `N` of every `uniform sampler2D g_TextureN` declared in `sources`, sorted.
pub fn reflect_texture_slots(sources: &[&str]) -> Vec<u32> {
    let mut slots = Vec::new();
    for src in sources {
        for line in src.lines() {
            let Some(rest) = line.trim().strip_prefix("uniform sampler2D ") else {
                continue;
            };
            let name = rest.split(['/', ';']).next().unwrap_or("").trim();
            if let Some(n) = name
                .strip_prefix("g_Texture")
                .and_then(|d| d.parse::<u32>().ok())
                .filter(|n| *n < 8)
            {
                if !slots.contains(&n) {
                    slots.push(n);
                }
            }
        }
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
pub fn vertex_attribute_locations(vertex_src: &str) -> Vec<VertexAttributeDecl> {
    let mut out = Vec::new();
    for line in vertex_src.lines() {
        let Some(rest) = line.trim().strip_prefix("attribute ") else {
            continue;
        };
        let decl = rest
            .split("//")
            .next()
            .unwrap_or(rest)
            .trim()
            .trim_end_matches(';');
        let mut parts = decl.split_whitespace();
        let (Some(ty), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        out.push(VertexAttributeDecl {
            location: out.len() as u32,
            glsl_type: ty.to_string(),
            name: name.to_string(),
        });
    }
    out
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

/// `g_Time` wraps after this many seconds (4 hours). f32 keeps about 1 ms of precision up to
/// it, so effects stay smooth after days of uptime; the wrap itself is a single jump.
pub const SHADER_TIME_PERIOD: f64 = 4.0 * 3600.0;

/// Scene time as the f32 `g_Time` shaders get (see [`SHADER_TIME_PERIOD`]).
pub fn shader_time(scene_time: f64) -> f32 {
    if scene_time.is_finite() {
        scene_time.rem_euclid(SHADER_TIME_PERIOD) as f32
    } else {
        0.0
    }
}

/// Inputs for [`pack_uniform_block`].
#[derive(Debug, Clone)]
pub struct UniformValues {
    pub matrices: PassMatrices,
    /// `g_Time`: the scene time wrapped by [`shader_time`].
    pub time: f32,
    /// Unwrapped scene time in seconds (sprite sheets).
    pub scene_time: f64,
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
    /// Sprite-sheet time set by a script (`getTextureAnimation()`); `None` uses `time`.
    pub sprite_time: Option<f64>,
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
            },
            time: 0.0,
            scene_time: 0.0,
            daytime: 0.5,
            pointer: Vec2::splat(0.5),
            pointer_last: Vec2::splat(0.5),
            parallax_position: Vec2::splat(0.5),
            texel_size: Vec2::new(1.0 / 1920.0, 1.0 / 1080.0),
            texture_resolutions: [Vec4::ONE; 8],
            texture0_rotation: Vec4::new(1.0, 0.0, 0.0, 1.0),
            texture0_translation: Vec2::ZERO,
            sprite_time: None,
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
pub fn downsample_spectrum(src: &[f32; 64], bands: usize) -> Vec<f32> {
    let bands = bands.clamp(1, 64);
    let group = 64 / bands;
    (0..bands)
        .map(|i| src[i * group..(i + 1) * group].iter().sum::<f32>() / group as f32)
        .collect()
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
pub fn json_value_floats(v: &Value) -> Option<Vec<f32>> {
    match v {
        Value::Number(n) => Some(vec![*n as f32]),
        Value::Bool(b) => Some(vec![if *b { 1.0 } else { 0.0 }]),
        Value::String(s) => {
            let c = parse_vec_components(s);
            (!c.is_empty()).then_some(c)
        }
        Value::Array(a) => {
            let c: Vec<f32> = a
                .iter()
                .filter_map(Value::as_f64)
                .map(|n| n as f32)
                .collect();
            (!c.is_empty()).then_some(c)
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

/// Diffuse and mask slots used by load_model3d, including composite layer references.
fn model_texture_names(vfs: &WeVirtualFileSystem, mdl_path: &str) -> Vec<String> {
    let Ok(bytes) = vfs.read_bytes(mdl_path) else {
        return Vec::new();
    };
    let Ok(mesh) = truongpaper_we_formats::parse_static_mdl(&bytes) else {
        return Vec::new();
    };
    let mut materials: Vec<&str> = mesh.submeshes.iter().map(|m| m.material.as_str()).collect();
    if materials.is_empty() {
        materials.push(&mesh.material);
    }
    materials
        .into_iter()
        .filter_map(|path| {
            vfs.read_string(path)
                .ok()
                .and_then(|t| MaterialFile::from_json_str(&t).ok())
        })
        .flat_map(|material| {
            material
                .passes
                .first()
                .map(|p| {
                    p.textures
                        .iter()
                        .step_by(2)
                        .take(2)
                        .flatten()
                        .filter(|n| !n.is_empty())
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .collect()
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
        let value = meta
            .material
            .as_deref()
            .and_then(|k| constants.get(k))
            .or_else(|| constants.get(&meta.name))
            .or(meta.default.as_ref());
        if let Some(mut f) = value.and_then(json_value_floats) {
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
    out
}

fn put_bytes(buf: &mut [u8], at: usize, bytes: [u8; 4]) {
    if let Some(dst) = at.checked_add(4).and_then(|end| buf.get_mut(at..end)) {
        dst.copy_from_slice(&bytes);
    }
}

fn put_scalar(buf: &mut [u8], at: usize, v: f32, is_int: bool) {
    let bytes = if is_int {
        (v.round() as i32).to_le_bytes()
    } else {
        v.to_le_bytes()
    };
    put_bytes(buf, at, bytes);
}

fn type_components(ty: &str) -> usize {
    match ty {
        "float" | "int" | "uint" | "bool" => 1,
        "vec2" | "ivec2" | "float2" | "int2" => 2,
        "vec3" | "ivec3" | "float3" | "int3" => 3,
        "vec4" | "ivec4" | "float4" | "int4" => 4,
        "mat3" => 9,
        "mat4" => 16,
        _ => 4,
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
    buf.resize(size.max(16), 0);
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
        let is_int = matches!(ty, "int" | "uint" | "bool") || ty.starts_with("ivec");
        let off = field.byte_offset;
        if let Some(n) = array_len {
            let per = comps.min(4);
            for i in 0..n {
                let Some(elem) = data.get(i * per..) else {
                    break;
                };
                for (c, v) in elem.iter().take(per).enumerate() {
                    put_scalar(buf, off + 16 * i + 4 * c, *v, is_int);
                }
            }
        } else if ty == "mat3" {
            let src_stride = if data.len() >= 16 { 4 } else { 3 };
            for col in 0..3 {
                for row in 0..3 {
                    if let Some(v) = data.get(col * src_stride + row) {
                        put_scalar(buf, off + 16 * col + 4 * row, *v, false);
                    }
                }
            }
        } else {
            for (c, v) in data.iter().take(comps).enumerate() {
                put_scalar(buf, off + 4 * c, *v, is_int);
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
};
@group(0) @binding(0) var<uniform> u: SimpleUniforms;
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var src_sampler: sampler;
@group(1) @binding(0) var scene_backdrop: texture_2d<f32>;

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
    return textureSample(src_tex, src_sampler, in.uv) * u.color;
}

@fragment
fn fs_layer_color(in: VsOut) -> @location(0) vec4<f32> {
    let src = textureSample(src_tex, src_sampler, in.uv);
    let dst = textureLoad(scene_backdrop, vec2<i32>(in.position.xy), 0);
    let alpha = clamp(src.a, 0.0, 1.0);
    let b = dst.rgb;
    let l = src.rgb;
    let mode = i32(u.color.x + 0.5);
    var rgb = l;
    switch mode {
        case 1, 5: { rgb = min(b, l); }
        case 2: { rgb = b * l; }
        case 3: { rgb = 1.0 - min(vec3(1.0), (1.0 - b) / max(l, vec3(1e-4))); }
        case 4, 20: { rgb = max(b + l - 1.0, vec3(0.0)); }
        case 6, 10: { rgb = max(b, l); }
        case 7: { rgb = b + l - b * l; }
        case 8: { rgb = min(vec3(1.0), b / max(1.0 - l, vec3(1e-4))); }
        case 9: { rgb = b + l; }
        case 11: { rgb = mix(2.0 * b * l, 1.0 - 2.0 * (1.0 - b) * (1.0 - l), step(vec3(0.5), b)); }
        case 12: {
            let low = b - (1.0 - 2.0 * l) * b * (1.0 - b);
            let high = b + (2.0 * l - 1.0) * (sqrt(max(b, vec3(0.0))) - b);
            rgb = mix(low, high, step(vec3(0.5), l));
        }
        case 13: { rgb = mix(2.0 * b * l, 1.0 - 2.0 * (1.0 - b) * (1.0 - l), step(vec3(0.5), l)); }
        case 18: { rgb = abs(b - l); }
        case 19: { rgb = b + l - 2.0 * b * l; }
        case 31: { rgb = b + l; }
        default: {}
    }
    return vec4(mix(b, rgb, alpha), dst.a);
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
    out.color = v.color * u.color;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_sampler, in.uv) * in.color;
}

// RG88 sprite: luminance in R, alpha in G.
@fragment
fn fs_main_rg88(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_sampler, in.uv).rrrg * in.color;
}
"#;

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct SimpleUniforms {
    mvp: [f32; 16],
    color: [f32; 4],
}

impl SimpleUniforms {
    fn new(mvp: Mat4, color: Vec4) -> Self {
        Self {
            mvp: mvp.to_cols_array(),
            color: color.to_array(),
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
    /// Scene time in seconds.
    pub time: f64,
    /// `[0,1]` on the monitor.
    pub pointer: Vec2,
    /// `[left, right]` 64-band spectrum.
    pub audio_64: [[f32; 64]; 2],
}

impl Default for FrameUniformInputs {
    fn default() -> Self {
        Self {
            time: 0.0,
            pointer: Vec2::splat(0.5),
            audio_64: [[0.0; 64]; 2],
        }
    }
}

/// Format of uploaded assets and per-layer effect FBOs.
const FBO_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
/// Format of the scene accumulation target, `_rt_FullFrameBuffer` and bloom targets. Half-float
/// so bright (HDR) values survive until bloom; the final blit converts to the output format.
pub const HDR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

struct GpuTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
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
}

enum GpuStep {
    DrawBase,
    Pass(Option<Box<GpuPass>>),
    Copy {
        draw: SimpleDraw,
        target: RenderTargetId,
    },
    Composite {
        draw: SimpleDraw,
        blending: BlendMode,
        source: RenderTargetId,
    },
}

struct GpuPuppet {
    skeleton: PuppetSkeleton,
    /// Model-space vertices (layer-local, y up).
    vertices: Vec<MdlPuppetVertex>,
    vertex_buffer: wgpu::Buffer,
    index_buffer: wgpu::Buffer,
    index_count: u32,
    /// Hash of the pose inputs (clips, blend, rate, time) last skinned and uploaded.
    pose_hash: Option<u64>,
    /// Reused CPU vertex scratch (no per-frame allocation).
    scratch: Vec<LayerVertex>,
}

/// Whether a base shader stage is one of the bundled `genericimage*` shaders, which sample
/// `g_Texture0` once and multiply it by the layer tint (linear, so the draw size does not change
/// the result).
fn is_stock_tint_shader(src: &str) -> bool {
    src.trim_start()
        .starts_with("// TruongPaper clean-room base shader for image layers")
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
        EffectStep::Copy { source, target } => source == id || target == id,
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
    fullscreen: bool,
    /// A plain image layer (no effect passes) drawn straight into the destination with this
    /// blend, instead of through FBO A and a composite pass. No FBO is allocated for it.
    direct: Option<BlendMode>,
    /// Composition layers with child layers: the children render into this group target
    /// (layer-local space) instead of the scene, and it is the layer's base image.
    group: Option<GpuGroup>,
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
    /// The sprite texture is RG88 (luminance + alpha).
    rg88: bool,
    /// Indices written by the last `update`.
    index_count: u32,
    /// Sprite sets use the fixed quad pattern, written once at load; only ropes upload indices.
    rope: bool,
    /// Set for `REFRACT` materials: the sprite shows the scene behind it.
    refract: Option<GpuRefract>,
}

/// Normal map and strength of a refracting particle material.
struct GpuRefract {
    /// Normal map, scene copy and strength; built once at load. `None` when the normal map is
    /// missing (nothing to draw).
    group: Option<wgpu::BindGroup>,
}

/// A solid layer: the quad is built at load and rewritten only if the layer size changes.
struct GpuSolid {
    draw: SimpleDraw,
    quad: wgpu::Buffer,
    size: std::sync::Mutex<Vec2>,
}

/// Index pattern `[0,1,2,0,2,3] + 4i` of `quads` sprite quads (`quads * 4` must fit in `u16`).
fn sprite_quad_indices(quads: usize) -> Vec<u16> {
    let mut out = Vec::with_capacity(quads * 6);
    for q in 0..quads {
        let b = (q * 4) as u16;
        out.extend_from_slice(&[b, b + 1, b + 2, b, b + 2, b + 3]);
    }
    out
}

/// `ui_editor_properties_refract_amount` of a material pass (the stock default is 0.05).
fn refract_amount(constants: &HashMap<String, Value>) -> f32 {
    constants
        .get("ui_editor_properties_refract_amount")
        .and_then(Value::as_f64)
        .map_or(0.05, |v| v as f32)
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

/// A rasterized text layer: the bitmap is rebuilt only when the string or style changes.
struct GpuText {
    font: Arc<FontVec>,
    cache: TextCache,
    draw: SimpleDraw,
    quad: wgpu::Buffer,
    /// Size of the quad in layer units (the layer size, or the bitmap size for auto-sized text).
    quad_size: Vec2,
    /// Offset of the quad center from the layer center (a box grown for long text).
    quad_offset: Vec2,
    /// Inputs of the last `update_text`; an identical call is a no-op (no allocation).
    last_input: Option<(String, TextStyle, Vec2)>,
    /// Bitmap texture bound by `draw`; rewritten in place while its size stays the same.
    texture: wgpu::Texture,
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
/// What a compiled WE material pass depends on: preprocessed sources (defines included),
/// target format and blending.
#[derive(PartialEq, Eq, Hash)]
struct WePipelineKey {
    vert: String,
    frag: String,
    format: wgpu::TextureFormat,
    blending: BlendMode,
}

/// Compiled WE material pass, shared by every layer and reload that uses the same key.
struct WePipeline {
    pipeline: Arc<wgpu::RenderPipeline>,
    tex_layout: wgpu::BindGroupLayout,
    slots: Vec<u32>,
    uniform_fields: Vec<ReflectedUniformField>,
    uniform_buffer_size: usize,
    metadata: Vec<UniformCommentMetadata>,
}

/// Load generation that last used an entry, and the compile result (errors are kept too, so a
/// broken shader is not retranslated on every property change).
type WePipelineCache = HashMap<WePipelineKey, (u64, Result<Arc<WePipeline>, String>)>;

pub struct SceneRenderer {
    target_format: wgpu::TextureFormat,
    scene: GpuTarget,
    full_frame: GpuTarget,
    /// True when `scene` has changed since the last copy into `full_frame` this frame.
    full_frame_stale: std::sync::atomic::AtomicBool,
    simple_layout: wgpu::BindGroupLayout,
    ubo_layout: wgpu::BindGroupLayout,
    composite_module: wgpu::ShaderModule,
    color_blend_layout: wgpu::BindGroupLayout,
    color_blend_pipeline: wgpu::RenderPipeline,
    color_blend_backdrop: wgpu::BindGroup,
    particle_module: wgpu::ShaderModule,
    bloom_module: wgpu::ShaderModule,
    composite_pipelines: HashMap<(wgpu::TextureFormat, BlendMode), wgpu::RenderPipeline>,
    particle_pipelines: HashMap<(BlendMode, bool), wgpu::RenderPipeline>,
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
    /// Layers sharing each video, including users of it in effect and particle passes.
    video_consumers: HashMap<String, Vec<usize>>,
    /// CPU-decoded `.tex` assets handed in by [`SceneRenderer::load_with_decoded`]; consumed by
    /// `ensure_texture`.
    predecoded: PredecodedTextures,
    /// Paths `ensure_texture` was asked for since the last load started; `reload` drops the rest.
    used_textures: std::collections::HashSet<String>,
    layers: Vec<Option<GpuLayer>>,
    /// Composition layer whose group each layer draws into (`None` = the scene).
    group_owner: Vec<Option<usize>>,
    layer_outputs: HashMap<i32, GpuTarget>,
    bloom: Option<GpuBloom>,
    blit: SimpleDraw,
    model3d: Option<ModelResources>,
    last_pointer: Vec2,
    diagnostics: DiagnosticsLog,
    /// Bytes of render targets this scene may still allocate.
    fbo_bytes_left: u64,
    /// Compiled WE passes kept across loads, so a property change does not recompile them.
    we_pipelines: parking_lot::Mutex<WePipelineCache>,
    load_generation: u64,
    /// Target pixels per scene unit (see [`SceneRenderer::new_scaled`]).
    render_scale: f32,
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

/// `(w, h)` scene units in target pixels at `scale` (at least 1 px).
fn scale_extent(w: u32, h: u32, scale: f32) -> (u32, u32) {
    let px = |v: u32| ((v as f32 * scale).round() as u32).max(1);
    (px(w), px(h))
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
    GpuTarget {
        texture,
        view,
        width,
        height,
        format,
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

fn upload_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    label: &str,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    rgba: &[u8],
) -> (wgpu::Texture, wgpu::TextureView) {
    let (bw, bh) = format.block_dimensions();
    let block_bytes = format.block_copy_size(None).unwrap_or(4);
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
            bytes_per_row: Some(width.div_ceil(bw) * block_bytes),
            rows_per_image: Some(height.div_ceil(bh)),
        },
        size,
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

/// GPU bytes of a `width x height` texture of `format`.
fn texture_bytes(width: u32, height: u32, format: wgpu::TextureFormat) -> u64 {
    let (bw, bh) = format.block_dimensions();
    let block_bytes = format.block_copy_size(None).unwrap_or(4);
    u64::from(width.div_ceil(bw)) * u64::from(height.div_ceil(bh)) * u64::from(block_bytes)
}

/// `images[0][0]` of a `.tex`: RGBA8 pixels, or the BC blocks of a DXT texture.
struct DecodedTex {
    /// Pixels in `gpu_format`.
    rgba: Vec<u8>,
    gpu_format: wgpu::TextureFormat,
    /// Texture size; a BC texture is padded to whole 4x4 blocks.
    width: u32,
    height: u32,
    resolution: Vec4,
    uv_scale: [f32; 2],
    format: TexFormat,
    sprite: Option<std::sync::Arc<SpriteSheet>>,
    clamp_uvs: bool,
}

/// Result of decoding a `.tex` asset.
enum TexDecode {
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
    model_textures: HashMap<String, Vec<String>>,
}

impl PredecodedTextures {
    /// Desktop scene worker entry point. Cache MP4 files from the buffers already read
    /// here, leaving the shared render thread only decoder creation and texture upload.
    pub fn for_wallpaper(
        vfs: &WeVirtualFileSystem,
        graph: &SceneGraph,
        should_continue: &(dyn Fn() -> bool + Sync),
        bc_textures: bool,
        directory: &std::path::Path,
    ) -> (Self, HashMap<String, std::path::PathBuf>) {
        predecode_assets(vfs, graph, should_continue, bc_textures, Some(directory))
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Include model materials so embedded clips there also get decoder files on the worker.
fn scene_texture_paths(
    vfs: &WeVirtualFileSystem,
    graph: &SceneGraph,
    models: &mut HashMap<String, Vec<String>>,
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut add = |p: &str| {
        if !p.is_empty() && !p.starts_with("_rt_") && seen.insert(p.to_string()) {
            out.push(p.to_string());
        }
    };
    for layer in &graph.layers {
        match &layer.kind {
            SceneLayerKind::Image { texture_paths, .. } => {
                for p in texture_paths.iter().flatten() {
                    add(p);
                }
            }
            SceneLayerKind::Model { mdl_path } => {
                let names = models
                    .entry(mdl_path.clone())
                    .or_insert_with(|| model_texture_names(vfs, mdl_path));
                for name in names {
                    if parse_layer_composite(name).is_none() {
                        add(&material_texture_path(name));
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
                            add(&material_texture_path(t));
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

/// Decodes the scene's `.tex` assets into CPU RGBA buffers. Needs no GPU, so it can run on a
/// loader thread; pass the result to [`SceneRenderer::load_with_decoded`]. Decoding fans out
/// over a few threads. `should_continue` is polled between textures so a stale load stops early.
/// `bc_textures`: the device has `TEXTURE_COMPRESSION_BC`, so DXT blocks are kept as they are.
pub fn predecode_textures(
    vfs: &WeVirtualFileSystem,
    graph: &SceneGraph,
    should_continue: &(dyn Fn() -> bool + Sync),
    bc_textures: bool,
) -> PredecodedTextures {
    predecode_assets(vfs, graph, should_continue, bc_textures, None).0
}

fn predecode_assets(
    vfs: &WeVirtualFileSystem,
    graph: &SceneGraph,
    should_continue: &(dyn Fn() -> bool + Sync),
    bc_textures: bool,
    directory: Option<&std::path::Path>,
) -> (PredecodedTextures, HashMap<String, std::path::PathBuf>) {
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    let mut model_textures = HashMap::new();
    let paths = scene_texture_paths(vfs, graph, &mut model_textures);
    let next = AtomicUsize::new(0);
    let bytes = AtomicU64::new(0);
    let big = AtomicBool::new(false);
    let results = std::sync::Mutex::new(HashMap::with_capacity(paths.len()));
    let videos = std::sync::Mutex::new(HashMap::new());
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
            // Only MP4 descriptors are needed past the image budget. They do not retain
            // the video payload, and must still be prepared before touching the GPU.
            let videos_only = bytes.load(Ordering::Relaxed) >= PREDECODE_BUDGET_BYTES;
            if videos_only && directory.is_none() {
                break;
            }
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(path) = paths.get(i) else { break };
            let decoded = match vfs.read_bytes(path) {
                Err(err) => Err(err.to_string()),
                Ok(buffer) => {
                    if videos_only && !parse_tex(&buffer).is_ok_and(|tex| tex.is_mp4()) {
                        continue;
                    }
                    let decoded = decode_tex_file(&buffer, bc_textures);
                    if let (Some(dir), Ok(TexDecode::EmbeddedVideo { .. })) = (directory, &decoded)
                    {
                        if !should_continue() {
                            break;
                        }
                        if let Ok(tex) = parse_tex(&buffer) {
                            match crate::video_runtime::extract_embedded_tex_mp4(&tex, dir, path) {
                                Ok(Some(file)) => {
                                    if let Ok(mut files) = videos.lock() {
                                        files.insert(path.clone(), file);
                                    }
                                }
                                Ok(None) => {}
                                Err(err) => tracing::warn!("embedded video {path}: {err}"),
                            }
                        }
                    }
                    decoded
                }
            };
            if let Ok(TexDecode::Image(d)) = &decoded {
                bytes.fetch_add(d.rgba.len() as u64, Ordering::Relaxed);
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
    let textures = PredecodedTextures {
        map: results.into_inner().unwrap_or_default(),
        model_textures,
    };
    (textures, videos.into_inner().unwrap_or_default())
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
    (color * brightness)
        .clamp(Vec3::ZERO, Vec3::ONE)
        .extend(alpha.clamp(0.0, 1.0))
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

/// Decodes a container image with size limits, so a tiny file cannot expand into gigabytes.
pub fn decode_container_image(bytes: &[u8]) -> Result<image::RgbaImage, String> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC);
    reader.limits(limits);
    Ok(reader.decode().map_err(|e| e.to_string())?.to_rgba8())
}

/// BC format and block size the GPU can sample a DXT texture as directly.
fn bc_format(format: TexFormat) -> Option<(wgpu::TextureFormat, u32)> {
    match format {
        TexFormat::DXT1 => Some((wgpu::TextureFormat::Bc1RgbaUnorm, 8)),
        TexFormat::DXT3 => Some((wgpu::TextureFormat::Bc2RgbaUnorm, 16)),
        TexFormat::DXT5 => Some((wgpu::TextureFormat::Bc3RgbaUnorm, 16)),
        _ => None,
    }
}

/// `bc`: keep DXT blocks for a device with `TEXTURE_COMPRESSION_BC` instead of decoding to RGBA.
fn decode_tex_file(bytes: &[u8], bc: bool) -> Result<TexDecode, String> {
    let tex = parse_tex(bytes).map_err(|e| e.to_string())?;
    if tex.is_mp4() {
        let h_ = &tex.header;
        let pick = |image: u32, texture: u32| {
            let v = if image > 0 { image } else { texture };
            v.clamp(1, MAX_EMBEDDED_VIDEO_DIMENSION)
        };
        let width = pick(h_.image_width as u32, h_.texture_width as u32);
        let height = pick(h_.image_height as u32, h_.texture_height as u32);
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
        if tex.free_image_format != FIF_UNKNOWN {
            let img = decode_container_image(&mip.raw_bytes)?;
            let (w, h) = img.dimensions();
            Ok((img.into_raw(), w, h))
        } else {
            let rgba = decode_tex_mipmap_to_rgba8(tex.header.format, tex.free_image_format, mip)
                .map_err(|e| e.to_string())?;
            Ok((rgba, mip.width.max(1) as u32, mip.height.max(1) as u32))
        }
    };
    let mut sheet_frames = tex.sprite_frames.as_ref().map(|(_, _, f)| f.clone());
    let stacks = sheet_frames
        .as_ref()
        .is_some_and(|f| sprite_atlas_count(f).min(tex.images.len()) > 1);
    // Raw blocks for the GPU. Sheets spread over several images are packed on the CPU instead.
    let blocks = bc_format(tex.header.format)
        .filter(|_| bc && !stacks && tex.free_image_format == FIF_UNKNOWN)
        .and_then(|(fmt, block_bytes)| {
            let mip = tex.images.first()?.first()?;
            let (w, h) = (mip.width.max(1) as u32, mip.height.max(1) as u32);
            let (bx, by) = (w.div_ceil(4), h.div_ceil(4));
            let need = (bx * by) as usize * block_bytes as usize;
            // A truncated mip takes the CPU path, which reports it.
            let data = mip.raw_bytes.get(..need)?.to_vec();
            Some((data, fmt, w, h, bx * 4, by * 4))
        });
    if let Some((data, gpu_format, content_w, content_h, w, h)) = blocks {
        return Ok(TexDecode::Image(finish_decoded(
            &tex,
            data,
            gpu_format,
            (w, h),
            (content_w, content_h),
            sheet_frames.as_deref(),
            false,
        )));
    }
    let (mut rgba, mut w, mut h) = decode_image(0)?;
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
                    let (part, pw, ph) = decode_image(i)?;
                    ok = packer.add(i, &part, pw, ph);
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
    }
    if rgba.len() < (w as usize) * (h as usize) * 4 {
        return Err("decoded texture is smaller than its dimensions".into());
    }
    Ok(TexDecode::Image(finish_decoded(
        &tex,
        rgba,
        FBO_FORMAT,
        (w, h),
        (w, h),
        sheet_frames.as_deref(),
        stacked,
    )))
}

/// `size` is the texture's, `content` the part of it the decoded mip fills.
fn finish_decoded(
    tex: &truongpaper_we_formats::ParsedTex<'_>,
    rgba: Vec<u8>,
    gpu_format: wgpu::TextureFormat,
    (w, h): (u32, u32),
    (content_w, content_h): (u32, u32),
    sheet_frames: Option<&[truongpaper_we_formats::TexFrameInfo]>,
    stacked: bool,
) -> DecodedTex {
    let h_ = &tex.header;
    let sprite = sheet_frames
        .and_then(|frames| SpriteSheet::new(frames, w, h))
        .map(std::sync::Arc::new);
    // The header describes the original storage allocation. A decoded mip may already
    // be trimmed to the image dimensions, so UVs must follow the uploaded texture.
    let visible_width = u32::try_from(h_.image_width)
        .ok()
        .filter(|v| *v > 0)
        .filter(|_| !stacked)
        .unwrap_or(content_w)
        .min(content_w);
    let visible_height = u32::try_from(h_.image_height)
        .ok()
        .filter(|v| *v > 0)
        .filter(|_| !stacked)
        .unwrap_or(content_h)
        .min(content_h);
    let resolution = Vec4::new(
        w as f32,
        h as f32,
        visible_width as f32,
        visible_height as f32,
    );
    DecodedTex {
        rgba,
        gpu_format,
        width: w,
        height: h,
        resolution,
        uv_scale: [resolution.z / resolution.x, resolution.w / resolution.y],
        format: h_.format,
        sprite,
        clamp_uvs: h_.flags & truongpaper_we_formats::tex_flags::CLAMP_UVS != 0,
    }
}

fn simple_layout_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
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

fn layer_vertex_layout(attrs: &[wgpu::VertexAttribute]) -> wgpu::VertexBufferLayout<'_> {
    wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<LayerVertex>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: attrs,
    }
}

const COMPOSITE_ATTRS: [wgpu::VertexAttribute; 2] =
    wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x2];
const PARTICLE_ATTRS: [wgpu::VertexAttribute; 5] = wgpu::vertex_attr_array![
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
        Self::new_scaled(device, queue, target_format, scene_size, 1.0)
    }

    /// Like [`Self::new`], but the scene, full-frame, layer and bloom targets get `render_scale`
    /// pixels per scene unit (the display's size instead of the authored one). Shaders still see
    /// the authored texel size, so effects keep their look at any scale.
    pub fn new_scaled(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target_format: wgpu::TextureFormat,
        scene_size: Vec2,
        render_scale: f32,
    ) -> Self {
        let render_scale = if render_scale.is_finite() && render_scale > 0.0 {
            render_scale
        } else {
            1.0
        };
        let (w, h) = clamp_scene_size(device, scene_size * render_scale);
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
        let composite_module = module("scene_composite", SCENE_COMPOSITE_WGSL);
        let particle_module = module("scene_particles", SCENE_PARTICLE_WGSL);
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
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                }],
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
            composite_module,
            color_blend_layout,
            color_blend_pipeline,
            color_blend_backdrop,
            particle_module,
            bloom_module,
            composite_pipelines: HashMap::new(),
            particle_pipelines: HashMap::new(),
            particle_refract: None,
            full_frame_stale: std::sync::atomic::AtomicBool::new(true),
            clamp_sampler,
            repeat_sampler,
            white,
            transparent,
            soft_particle,
            fullscreen_quad,
            quad_indices,
            textures: HashMap::new(),
            video_textures: HashMap::new(),
            video_consumers: HashMap::new(),
            predecoded: PredecodedTextures::default(),
            used_textures: std::collections::HashSet::new(),
            layers: Vec::new(),
            group_owner: Vec::new(),
            layer_outputs: HashMap::new(),
            bloom: None,
            model3d: None,
            last_pointer: Vec2::splat(0.5),
            diagnostics: DiagnosticsLog::default(),
            fbo_bytes_left: MAX_FBO_BYTES,
            we_pipelines: parking_lot::Mutex::new(HashMap::new()),
            load_generation: 0,
            render_scale,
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

    fn ensure_composite_pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        blend: BlendMode,
    ) {
        if self.composite_pipelines.contains_key(&(format, blend)) {
            return;
        }
        let pipeline = Self::build_composite_pipeline(
            device,
            &self.composite_module,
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
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let group1 = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene_particle_refract_bgl"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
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
            ],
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

    fn ensure_particle_pipeline(&mut self, device: &wgpu::Device, blend: BlendMode, rg88: bool) {
        if self.particle_pipelines.contains_key(&(blend, rg88)) {
            return;
        }
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("scene_particle_layout"),
            bind_group_layouts: &[&self.simple_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("scene_particles"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &self.particle_module,
                entry_point: Some("vs_main"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<SpriteParticleVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &PARTICLE_ATTRS,
                }],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &self.particle_module,
                entry_point: Some(if rg88 { "fs_main_rg88" } else { "fs_main" }),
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
        self.particle_pipelines.insert((blend, rg88), pipeline);
    }

    /// Takes `w x h` of `format` from the scene's render-target byte budget, scaling it down
    /// when the budget runs short. Returns the size to allocate.
    fn budget_fbo(
        &mut self,
        device: &wgpu::Device,
        w: u32,
        h: u32,
        format: wgpu::TextureFormat,
    ) -> (u32, u32) {
        let bpp = u64::from(format.block_copy_size(None).unwrap_or(8));
        let (mut w, mut h) = fit_extent(
            w,
            h,
            device.limits().max_texture_dimension_2d,
            MAX_TARGET_PIXELS,
        );
        let left_px = (self.fbo_bytes_left / bpp).max(1);
        if u64::from(w) * u64::from(h) > left_px {
            (w, h) = fit_extent(w, h, u32::MAX, left_px);
        }
        self.fbo_bytes_left = self
            .fbo_bytes_left
            .saturating_sub(u64::from(w) * u64::from(h) * bpp);
        (w, h)
    }

    /// Loads a `.tex` asset into the cache. Returns `false` (and caches nothing) on failure.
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
            if self.video_textures.contains_key(path) {
                self.video_consumers
                    .entry(path.to_owned())
                    .or_default()
                    .push(self.layers.len());
            }
            return true;
        }
        let bc = device
            .features()
            .contains(wgpu::Features::TEXTURE_COMPRESSION_BC);
        // BC blocks predecoded for another device are decoded again for this one.
        let predecoded = self.predecoded.map.remove(path).filter(|d| {
            bc || !matches!(d, Ok(TexDecode::Image(t)) if t.gpu_format.is_compressed())
        });
        let decoded = match predecoded {
            Some(done) => done,
            None => {
                if !self.predecoded.is_empty() {
                    tracing::debug!("texture {path} was not predecoded; decoding on this thread");
                }
                vfs.read_bytes(path)
                    .map_err(|e| e.to_string())
                    .and_then(|b| decode_tex_file(&b, bc))
            }
        };
        // Stock particle sprites that are not bundled draw with a similar built-in one instead of
        // a flat white square.
        let decoded = match decoded {
            Err(e) if e.contains("not found") => {
                match particle_stand_in(path).and_then(|alt| Some((alt, vfs.read_bytes(alt).ok()?)))
                {
                    Some((alt, bytes)) => decode_tex_file(&bytes, bc).inspect(|_| {
                        warnings.push(format!(
                            "texture {path}: {e}; drawn with the built-in {alt}"
                        ));
                    }),
                    None => Err(e),
                }
            }
            other => other,
        };
        let in_use: u64 = self
            .textures
            .values()
            .map(|t| texture_bytes(t.texture.width(), t.texture.height(), t.texture.format()))
            .sum();
        let wanted = match &decoded {
            Ok(TexDecode::Image(d)) => texture_bytes(d.width, d.height, d.gpu_format),
            Ok(TexDecode::EmbeddedVideo { width, height, .. }) => {
                u64::from(*width) * u64::from(*height) * 4
            }
            Err(_) => 0,
        };
        let decoded = if in_use.saturating_add(wanted) > MAX_SCENE_TEXTURE_BYTES {
            Err(format!(
                "the scene's textures would need more than {} GB of memory",
                MAX_SCENE_TEXTURE_BYTES >> 30
            ))
        } else {
            decoded
        };
        match decoded {
            Ok(TexDecode::Image(d)) => {
                let (texture, view) = upload_texture(
                    device,
                    queue,
                    path,
                    d.width,
                    d.height,
                    d.gpu_format,
                    &d.rgba,
                );
                self.textures.insert(
                    path.to_string(),
                    GpuTexture {
                        texture,
                        view,
                        resolution: d.resolution,
                        uv_scale: d.uv_scale,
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
                let (texture, view) = upload_texture(
                    device,
                    queue,
                    path,
                    width,
                    height,
                    EMBEDDED_VIDEO_FORMAT,
                    &white,
                );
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
                self.video_textures
                    .insert(path.to_string(), (width, height));
                self.video_consumers
                    .entry(path.to_owned())
                    .or_default()
                    .push(self.layers.len());
                true
            }
            Err(e) => {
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

    /// A hidden layer may still feed a composite requested by another layer. The same
    /// test used when rendering the source keeps that texture moving for its consumers.
    pub fn video_in_use(&self, graph: &SceneGraph, path: &str) -> bool {
        self.video_consumers.get(path).is_some_and(|users| {
            users.iter().any(|&i| {
                graph.layers.get(i).is_none_or(|layer| {
                    !layer.removed
                        && (graph.effective_visible(i)
                            || layer
                                .id
                                .is_some_and(|id| self.layer_outputs.contains_key(&id)))
                })
            })
        })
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

    fn target_binding<'a>(
        &'a self,
        id: &RenderTargetId,
        targets: &'a HashMap<RenderTargetId, GpuTarget>,
    ) -> SlotBinding<'a> {
        let t = match id {
            RenderTargetId::FullFrame => Some(&self.full_frame),
            RenderTargetId::Scene => Some(&self.scene),
            RenderTargetId::LayerOutput(id) => self.layer_outputs.get(id),
            other => targets.get(other),
        };
        match t {
            Some(t) => {
                // Authored size: shaders step in authored texels at any render scale.
                let (w, h) = (
                    t.width as f32 / self.render_scale,
                    t.height as f32 / self.render_scale,
                );
                SlotBinding {
                    view: &t.view,
                    resolution: Vec4::new(w, h, w, h),
                    repeat: false,
                }
            }
            None => self.white_binding(),
        }
    }

    /// Compiles one WE pass pipeline, or returns the cached one built from the same sources.
    fn we_pipeline(
        &self,
        device: &wgpu::Device,
        shader: &str,
        vert: String,
        frag: String,
        format: wgpu::TextureFormat,
        blending: BlendMode,
    ) -> Result<Arc<WePipeline>, String> {
        let key = WePipelineKey {
            vert,
            frag,
            format,
            blending,
        };
        if let Some((generation, cached)) = self.we_pipelines.lock().get_mut(&key) {
            *generation = self.load_generation;
            return cached.clone();
        }
        let built = Self::build_we_pipeline(device, &self.ubo_layout, shader, &key).map(Arc::new);
        self.we_pipelines
            .lock()
            .insert(key, (self.load_generation, built.clone()));
        built
    }

    fn build_we_pipeline(
        device: &wgpu::Device,
        ubo_layout: &wgpu::BindGroupLayout,
        shader: &str,
        key: &WePipelineKey,
    ) -> Result<WePipeline, String> {
        let (vert, frag) = (&key.vert, &key.frag);
        let compiled = with_validation(device, || {
            compile_we_shader_pair(device, shader, vert, frag)
        })??;
        let slots = reflect_texture_slots(&[vert, frag]);
        let metadata = parse_uniform_comment_metadata(&format!("{vert}\n{frag}"));
        let attrs = layer_vertex_attributes(&vertex_attribute_locations(vert));

        let tex_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene_we_textures_bgl"),
            entries: &texture_bind_group_layout_entries(&slots),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("scene_we_layout"),
            bind_group_layouts: &[ubo_layout, &tex_layout],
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
                        format: key.format,
                        blend: key.blending.to_wgpu_blend(),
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
        Ok(WePipeline {
            pipeline: Arc::new(pipeline),
            tex_layout,
            slots,
            uniform_fields: compiled.uniform_fields,
            uniform_buffer_size: compiled.uniform_buffer_size,
            metadata,
        })
    }

    /// Preprocesses, compiles and builds the pipeline + bind groups for one WE material pass.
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
        let mut bound = [false; 8];
        for slot in bindings.keys() {
            if let Some(b) = bound.get_mut(*slot as usize) {
                *b = true;
            }
        }
        let (vpath, fpath) = shader_stage_paths(shader);
        let (vert, frag) =
            preprocess_we_shader_pair(vfs, &vpath, &fpath, combos, tex0_format, &bound)
                .map_err(|e| format!("{vpath}, {fpath}: {e}"))?;
        let pixel_space = vertex_wants_pixel_positions(&vert);
        let compiled = self.we_pipeline(device, shader, vert, frag, target_format, blending)?;
        let raw_constants = constants.clone();
        let constants = map_material_constants(&compiled.metadata, constants);
        let slots = &compiled.slots;

        let uniform_size = (compiled.uniform_buffer_size.max(16) + 15) & !15;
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
        for &slot in slots {
            let b = bindings.get(&slot).unwrap_or(&white);
            resolutions[slot as usize] = b.resolution;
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
            layout: &compiled.tex_layout,
            entries: &entries,
        });
        Ok(GpuPass {
            pixel_space,
            texel_scale: Vec2::ONE,
            pipeline: compiled.pipeline.clone(),
            uniform_buffer,
            upload: std::sync::Mutex::new(UniformUpload::default()),
            uniform_bind_group,
            texture_bind_group,
            uniform_fields: compiled.uniform_fields.clone(),
            uniform_size,
            constants,
            metadata: compiled.metadata.clone(),
            raw_constants,
            resolutions,
            sprite: None,
            target,
            effect_index: 0,
            pass_index: 0,
        })
    }

    /// Short human-readable notes about content skipped or approximated by the last
    /// [`Self::load`] (skipped effect passes, shaders that fell back to a copy, missing
    /// textures or fonts). Deduplicated, at most 50 entries.
    pub fn diagnostics(&self) -> Vec<String> {
        self.diagnostics.to_vec()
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
        self.predecoded = decoded;
        let warnings = self.load(device, queue, vfs, graph);
        // Free whatever the scene never asked for.
        self.predecoded = PredecodedTextures::default();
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
        let (w, h) = clamp_scene_size(device, graph.scene_size * self.render_scale);
        self.load_generation += 1;
        // Free what the previous scene left behind; this scene reloads what it needs.
        self.used_textures.clear();
        self.video_consumers.clear();
        if !keep_textures {
            self.textures.clear();
            self.video_textures.clear();
        }
        self.fbo_bytes_left = MAX_FBO_BYTES;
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
        self.bloom = None;
        self.model3d = None;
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
        // 3D model materials may also sample another layer's composite (a skybox painted by a
        // hidden image layer).
        for layer in &graph.layers {
            if let SceneLayerKind::Model { mdl_path } = &layer.kind {
                let names = self
                    .predecoded
                    .model_textures
                    .entry(mdl_path.clone())
                    .or_insert_with(|| model_texture_names(vfs, mdl_path));
                referenced.extend(names.iter().filter_map(|name| parse_layer_composite(name)));
            }
        }
        for (layer, plan) in graph.layers.iter().zip(&plans) {
            if let (Some(id), Some(plan)) = (layer.id, plan) {
                if referenced.contains(&id) {
                    let (lw, lh) = scale_extent(plan.width, plan.height, self.render_scale);
                    let (lw, lh) = self.budget_fbo(device, lw, lh, FBO_FORMAT);
                    self.layer_outputs.insert(
                        id,
                        create_target(device, "scene_layer_output", lw, lh, FBO_FORMAT),
                    );
                }
            }
        }
        let mut fonts: HashMap<Option<String>, Option<Arc<FontVec>>> = HashMap::new();
        for (layer, plan) in graph.layers.iter().zip(plans.drain(..)) {
            // A composition (passthrough) layer with no visible effect just redraws what is
            // behind it; Wallpaper Engine draws nothing for it (linux-wallpaperengine skips it
            // too). Skipping avoids resampling the scene through a small FBO.
            if matches!(layer.kind, SceneLayerKind::Composition { .. })
                && plan.as_ref().is_some_and(|p| p.passes().next().is_none())
                && layer.id.is_none_or(|id| !referenced.contains(&id))
            {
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
                SceneLayerKind::Image { .. } | SceneLayerKind::Composition { .. } => self
                    .load_effect_layer(
                        device,
                        queue,
                        vfs,
                        layer,
                        plan.expect("image effect plan"),
                        graph
                            .scene
                            .objects
                            .get(layer.object_index)
                            .is_some_and(|o| {
                                tint_is_driven(&o.alpha)
                                    || tint_is_driven(&o.brightness)
                                    || tint_is_driven(&o.color)
                            }),
                        &mut warnings,
                    )
                    .map(|l| GpuLayer::Effects(Box::new(l))),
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
                                (
                                    p.textures
                                        .get(1)
                                        .cloned()
                                        .flatten()
                                        .map(|t| material_texture_path(&t)),
                                    refract_amount(&p.constantshadervalues),
                                )
                            });
                        let tex_path = first_pass.map(|p| {
                            (
                                p.textures
                                    .first()
                                    .cloned()
                                    .flatten()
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
                        let refract = refract_info.map(|(normal_path, amount)| {
                            if let Some(p) = &normal_path {
                                self.ensure_texture(device, queue, vfs, p, &mut warnings);
                            }
                            self.ensure_refract_pipeline(device);
                            let params =
                                device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                                    label: Some("scene_particle_refract_params"),
                                    contents: bytemuck::cast_slice(&[amount, 0.0f32, 0.0, 0.0]),
                                    usage: wgpu::BufferUsages::UNIFORM,
                                });
                            let normal_view = normal_path
                                .as_ref()
                                .and_then(|p| self.textures.get(p))
                                .map(|t| &t.view);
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
                            GpuRefract { group }
                        });
                        let rg88 = tex_path
                            .as_deref()
                            .and_then(|p| self.textures.get(p))
                            .is_some_and(|t| t.tex_format == Some(TexFormat::RG88));
                        self.ensure_particle_pipeline(device, blending, rg88);
                        if let Some(p) = &tex_path {
                            sheets[pi] = self.textures.get(p).and_then(|t| t.sprite.clone());
                        }
                        // Missing sprite texture -> nothing drawn; no texture named -> soft dot.
                        let view = match tex_path.as_deref() {
                            Some(p) => self
                                .textures
                                .get(p)
                                .map(|t| &t.view)
                                .unwrap_or(&self.transparent.view),
                            None => &self.soft_particle,
                        };
                        let draw = Self::make_simple_draw_raw(
                            device,
                            &self.simple_layout,
                            view,
                            &self.clamp_sampler,
                            SimpleUniforms::new(Mat4::IDENTITY, Vec4::ONE),
                        );
                        let capacity = entry.capacity.max(1);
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
                            rg88,
                            index_count: 0,
                            refract,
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

        let bloom = BloomPlan::from_general(
            &graph.scene.general,
            &graph.user_props,
            graph.scene_size * self.render_scale,
        );
        if bloom.enabled {
            self.bloom = Some(self.build_bloom(device, bloom));
        }
        // Keep only the passes this scene uses; a different scene starts mostly fresh.
        let generation = self.load_generation;
        self.we_pipelines
            .get_mut()
            .retain(|_, (used, _)| *used == generation);
        if self.we_pipelines.get_mut().keys().any(|key| {
            key.vert.contains("TP_HAS_LIGHTING_V1") || key.frag.contains("TP_HAS_LIGHTING_V1")
        }) {
            self.diagnostics.push("LightingV1 uses scene ambient and sky colors. Individual lights and shadows are not rendered.");
        }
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
        // Each mesh draws with its own material; a mesh whose material fails is left out.
        let submeshes = if mesh.submeshes.is_empty() {
            vec![truongpaper_we_formats::StaticSubmesh {
                material: mesh.material.clone(),
                first_index: 0,
                index_count: mesh.indices.len() as u32,
            }]
        } else {
            mesh.submeshes.clone()
        };
        type Slots = ([Option<String>; 2], [Option<i32>; 2]);
        let mut loaded: Vec<(ModelMaterial, Slots, std::ops::Range<u32>)> = Vec::new();
        let mut errors = Vec::new();
        for sub in &submeshes {
            let material_file = vfs
                .read_string(&sub.material)
                .map_err(|e| e.to_string())
                .and_then(|t| MaterialFile::from_json_str(&t).map_err(|e| e.to_string()));
            let pass = match material_file {
                Ok(m) if !m.passes.is_empty() => m.passes[0].clone(),
                Ok(_) => {
                    errors.push(format!("model material {} has no passes", sub.material));
                    continue;
                }
                Err(e) => {
                    errors.push(format!("cannot load model material {}: {e}", sub.material));
                    continue;
                }
            };
            let mut slot_paths = [None, None];
            let mut slot_outputs: [Option<i32>; 2] = [None, None];
            for (i, slot) in [0usize, 2].into_iter().enumerate() {
                if let Some(name) = pass
                    .textures
                    .get(slot)
                    .and_then(|t| t.as_deref())
                    .filter(|s| !s.is_empty())
                {
                    if let Some(id) = parse_layer_composite(name) {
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
            let start = sub.first_index;
            let range = start..start.saturating_add(sub.index_count);
            loaded.push((
                ModelMaterial::from_pass(&pass),
                (slot_paths, slot_outputs),
                range,
            ));
        }
        if loaded.is_empty() {
            let msg = errors
                .into_iter()
                .next()
                .unwrap_or_else(|| format!("model {mdl_path} has no meshes"));
            fail(self, msg);
            return None;
        }
        for e in errors {
            tracing::warn!("{e}");
            warnings.push(e);
        }
        let view = |paths: &[Option<String>; 2], outputs: &[Option<i32>; 2], i: usize| {
            outputs[i]
                .and_then(|id| self.layer_outputs.get(&id))
                .map(|t| &t.view)
                .or_else(|| {
                    paths[i]
                        .as_ref()
                        .and_then(|p| self.textures.get(p))
                        .map(|t| &t.view)
                })
        };
        let parts: Vec<ModelPart<'_>> = loaded
            .iter()
            .map(|(material, (paths, outputs), range)| ModelPart {
                indices: range.clone(),
                material: material.clone(),
                diffuse: view(paths, outputs, 0).unwrap_or(&self.white.view),
                mask: view(paths, outputs, 1).unwrap_or(&self.transparent.view),
            })
            .collect();
        let (w, h) = (self.scene.width, self.scene.height);
        let res = self
            .model3d
            .get_or_insert_with(|| ModelResources::new(device, HDR_FORMAT, w, h));
        Some(res.create_model_parts(device, &mesh, parts))
    }

    /// Assigns every layer to the nearest ancestor composition layer that is drawn, and gives
    /// those compositions a group target.
    fn build_groups(&mut self, device: &wgpu::Device, graph: &SceneGraph) {
        let n = graph.layers.len().min(self.layers.len());
        let by_object: HashMap<usize, usize> = graph.layers[..n]
            .iter()
            .enumerate()
            .map(|(li, l)| (l.object_index, li))
            .collect();
        let is_group = |li: usize| {
            matches!(graph.layers[li].kind, SceneLayerKind::Composition { .. })
                && matches!(self.layers[li], Some(GpuLayer::Effects(_)))
        };
        let mut owner = vec![None; n];
        for (li, slot) in owner.iter_mut().enumerate() {
            let mut cur = graph.layers[li].parent_object;
            let mut hops = 0;
            while let (Some(obj), true) = (cur, hops <= n) {
                hops += 1;
                match by_object.get(&obj) {
                    Some(&pi) if is_group(pi) => {
                        *slot = Some(pi);
                        break;
                    }
                    Some(&pi) => cur = graph.layers[pi].parent_object,
                    // Transform-only parent node: keep walking through the scene objects.
                    None => cur = graph.object_parent(obj),
                }
            }
        }
        for gi in 0..n {
            let members: Vec<usize> = (0..n).filter(|&li| owner[li] == Some(gi)).collect();
            if members.is_empty() {
                continue;
            }
            let copy_bg = graph.scene.objects[graph.layers[gi].object_index]
                .copybackground
                .unwrap_or(true);
            let Some(GpuLayer::Effects(fx)) = self.layers[gi].as_ref() else {
                continue;
            };
            let (gw, gh) = scale_extent(fx.plan.width, fx.plan.height, self.render_scale);
            let (gw, gh) = self.budget_fbo(device, gw, gh, HDR_FORMAT);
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
            let stock = |path: &str| {
                vfs.read_bytes(path)
                    .is_ok_and(|b| is_stock_tint_shader(&String::from_utf8_lossy(&b)))
            };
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
        {
            return None;
        }
        let tint = layer.color * layer.brightness;
        if !(tint.max_element() <= 1.0 && tint.min_element() >= 0.0 && layer.alpha <= 1.0) {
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
        let samples_scene = is_composition
            && !plan.passes().any(|pass| {
                pass.textures.values().any(|binding| {
                    matches!(
                        binding,
                        TextureBinding::Target(RenderTargetId::LayerOutput(_))
                    )
                })
            });

        // Phase 1 (mutable): textures and pipelines.
        let mut asset_paths: Vec<String> = Vec::new();
        if let SceneLayerKind::Image { texture_paths, .. } = &layer.kind {
            asset_paths.extend(
                texture_paths
                    .iter()
                    .flatten()
                    .filter(|p| !p.starts_with("_rt_"))
                    .cloned(),
            );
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
            targets.insert(fbo.id.clone(), {
                let (fw, fh) = scale_extent(fbo.width, fbo.height, self.render_scale);
                let (fw, fh) = self.budget_fbo(device, fw, fh, fbo.format);
                create_target(device, &label, fw, fh, fbo.format)
            });
        }
        let target_format = |id: &RenderTargetId| match id {
            RenderTargetId::FullFrame | RenderTargetId::Scene => Some(HDR_FORMAT),
            other => targets.get(other).map(|t: &GpuTarget| t.format),
        };
        let layer_size = Vec2::new(plan.width as f32, plan.height as f32);

        let mut local_diag: Vec<String> = Vec::new();
        local_diag.extend(plan.diagnostics.iter().cloned());
        let (mut base, mut base_copy, mut base_uv) = (None, None, [1.0f32, 1.0]);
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
                        self.target_binding(&RenderTargetId::FullFrame, &targets)
                    } else if p.starts_with("_rt_") {
                        self.white_binding()
                    } else {
                        self.asset_binding(p)
                    };
                    bindings.insert(slot as u32, b);
                }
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
            let named = texture_paths
                .first()
                .is_some_and(|p| p.as_deref().is_some_and(|p| !p.starts_with("_rt_")));
            let fallback = if named {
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
                        GpuStep::Pass(None)
                    }
                    Some(fmt) => {
                        let mut bindings = BTreeMap::new();
                        for (slot, b) in &p.textures {
                            bindings.insert(
                                *slot,
                                match b {
                                    TextureBinding::Target(id) => self.target_binding(id, &targets),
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
                                    let scaled = scale_extent(d.width, d.height, self.render_scale);
                                    pass.texel_scale = shrink_ratio(scaled, (t.width, t.height));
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
                                            self.target_binding(&source, &targets).view,
                                        ),
                                        target: p.target.clone(),
                                    }
                                } else {
                                    GpuStep::Pass(None)
                                }
                            }
                        }
                    }
                },
                EffectStep::Copy { source, target } => GpuStep::Copy {
                    draw: self.make_simple_draw(device, self.target_binding(source, &targets).view),
                    target: target.clone(),
                },
                EffectStep::Composite { source, blending } => GpuStep::Composite {
                    draw: self.make_simple_draw(device, self.target_binding(source, &targets).view),
                    blending: *blending,
                    source: source.clone(),
                },
            });
        }

        // A multi-pass effect with one broken pass would feed its later passes empty or
        // wrongly sized intermediates (tiled, shrunken copies of the layer). Skip it as a whole.
        if !failed_effects.is_empty() {
            for (step, gpu) in plan.steps.iter().zip(steps.iter_mut()) {
                let EffectStep::Pass(p) = step else { continue };
                if !failed_effects.contains(&p.effect_index) {
                    continue;
                }
                *gpu = if p.swaps {
                    let source = if p.target == RenderTargetId::FboA {
                        RenderTargetId::FboB
                    } else {
                        RenderTargetId::FboA
                    };
                    GpuStep::Copy {
                        draw: self
                            .make_simple_draw(device, self.target_binding(&source, &targets).view),
                        target: p.target.clone(),
                    }
                } else {
                    GpuStep::Pass(None)
                };
            }
        }

        let base_quad = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("scene_layer_base_quad"),
            contents: bytemuck::cast_slice(&layer_quad_vertices(layer_size, base_uv)),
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
            } => match Self::load_puppet(device, vfs, path) {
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
            fullscreen,
            direct,
            group: None,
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
            texture,
        }
    }

    /// Re-rasterizes a text layer when its string, style or size changed.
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
    ) {
        if t.last_input
            .as_ref()
            .is_some_and(|(s, st, sz)| s == text && st == style && *sz == layer_size)
        {
            return;
        }
        t.last_input = Some((text.to_string(), style.clone(), layer_size));
        let (w, h) = bitmap_size(&t.font, text, style, (layer_size.x, layer_size.y));
        let key = TextKey {
            text: text.to_string(),
            style: style.clone(),
            width: w,
            height: h,
        };
        let font = t.font.clone();
        if t.cache.ensure(key, |k| {
            rasterize(&font, &k.text, k.width, k.height, &k.style)
        }) {
            if let Some(bmp) = t.cache.bitmap() {
                let size = t.texture.size();
                if (size.width, size.height) == (bmp.width, bmp.height) {
                    // Same size (a clock ticking): rewrite the pixels, keep texture and bind group.
                    queue.write_texture(
                        t.texture.as_image_copy(),
                        &bmp.rgba,
                        wgpu::ImageDataLayout {
                            offset: 0,
                            bytes_per_row: Some(4 * bmp.width),
                            rows_per_image: Some(bmp.height),
                        },
                        size,
                    );
                } else {
                    let (texture, view) = upload_rgba(
                        device,
                        queue,
                        "scene_text",
                        bmp.width,
                        bmp.height,
                        &bmp.rgba,
                    );
                    t.draw = Self::make_simple_draw_raw(
                        device,
                        simple_layout,
                        &view,
                        sampler,
                        SimpleUniforms::new(Mat4::IDENTITY, Vec4::ONE),
                    );
                    t.texture = texture;
                }
            }
        }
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

    fn load_puppet(
        device: &wgpu::Device,
        vfs: &WeVirtualFileSystem,
        path: &str,
    ) -> Result<GpuPuppet, String> {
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
        let vertex_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("scene_puppet_vertices"),
            size: (vertices.len().max(1) * std::mem::size_of::<LayerVertex>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("scene_puppet_indices"),
            contents: bytemuck::cast_slice(&indices),
            usage: wgpu::BufferUsages::INDEX,
        });
        Ok(GpuPuppet {
            skeleton,
            vertices,
            vertex_buffer,
            index_buffer,
            index_count: mesh.indices.len() as u32,
            pose_hash: None,
            scratch: Vec::new(),
        })
    }

    fn build_bloom(&self, device: &wgpu::Device, plan: BloomPlan) -> GpuBloom {
        let mut targets = HashMap::new();
        for p in &plan.passes {
            if p.target != RT_SCENE {
                targets.entry(p.target).or_insert_with(|| {
                    create_target(device, p.target, p.width, p.height, HDR_FORMAT)
                });
            }
        }
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("scene_bloom_layout"),
            bind_group_layouts: &[&self.simple_layout],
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
            let source = if p.source == RT_SCENE {
                &self.scene
            } else {
                &targets[p.source]
            };
            // Authored texel size, so the glow keeps its reach at any render scale.
            let uniforms = BloomUniforms {
                texel_size: [
                    self.render_scale / source.width as f32,
                    self.render_scale / source.height as f32,
                ],
                strength: plan.strength,
                threshold: plan.threshold,
            };
            let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("scene_bloom_uniforms"),
                contents: bytemuck::bytes_of(&uniforms),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("scene_bloom_bg"),
                layout: &self.simple_layout,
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

    /// Frame durations (seconds) of every layer whose base texture is a sprite sheet, by layer
    /// index (for `getTextureAnimation()`).
    pub fn sprite_frame_durations(&self) -> Vec<(usize, Vec<f32>)> {
        self.layers
            .iter()
            .enumerate()
            .filter_map(|(li, l)| match l {
                Some(GpuLayer::Effects(fx)) => fx
                    .base
                    .as_ref()
                    .and_then(|b| b.sprite.as_ref())
                    .map(|s| (li, s.durations())),
                _ => None,
            })
            .collect()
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
            let time = match base.sprite_time {
                Some(t) => sheet.wrap_time(t),
                None => sheet.wrap_time(base.scene_time),
            };
            let (rot, tr) = sheet.uniforms(time);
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
        let pointer_last = self.last_pointer;
        self.last_pointer = frame.pointer;
        let daytime = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_secs() % 86_400) as f32 / 86_400.0)
            .unwrap_or(0.5);
        let general = &graph.scene.general;
        let base_values = UniformValues {
            time: shader_time(frame.time),
            scene_time: frame.time,
            daytime,
            pointer: frame.pointer,
            pointer_last,
            parallax_position: {
                let cam = &graph.camera;
                if cam.parallax_enabled {
                    Vec2::splat(0.5)
                        + (frame.pointer - Vec2::splat(0.5)) * cam.parallax_mouse_influence
                } else {
                    Vec2::splat(0.5)
                }
            },
            // Texels of the authored size: effects sample the same spots at any render scale.
            texel_size: Vec2::new(
                self.render_scale / self.scene.width as f32,
                self.render_scale / self.scene.height as f32,
            ),
            ambient_color: general
                .ambientcolor
                .as_deref()
                .map(|s| truongpaper_we_formats::parse_vec3_or(s, Vec3::splat(0.3)))
                .unwrap_or(Vec3::splat(0.3)),
            skylight_color: general
                .skylightcolor
                .as_deref()
                .map(|s| truongpaper_we_formats::parse_vec3_or(s, Vec3::splat(0.3)))
                .unwrap_or(Vec3::splat(0.3)),
            audio_left: frame.audio_64[0],
            audio_right: frame.audio_64[1],
            ..UniformValues::default()
        };

        let clear = if graph.clear_enabled {
            wgpu::Color {
                r: graph.clear_color.x as f64,
                g: graph.clear_color.y as f64,
                b: graph.clear_color.z as f64,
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
        for li in 0..layer_count {
            let layer = &graph.layers[li];
            if !graph.effective_visible(li)
                && layer
                    .id
                    .is_none_or(|id| !self.layer_outputs.contains_key(&id))
            {
                continue;
            }
            if let (SceneLayerKind::Text { text, style }, Some(GpuLayer::Text(t))) =
                (&layer.kind, self.layers[li].as_mut())
            {
                Self::update_text(
                    device,
                    queue,
                    &self.simple_layout,
                    &self.clamp_sampler,
                    t,
                    layer.transform.size,
                    text,
                    style,
                );
            }
            match self.layers[li].as_mut() {
                Some(GpuLayer::Effects(fx)) => {
                    // Puppet deformation (CPU skinning).
                    if let Some(p) = fx.puppet.as_mut() {
                        let configured = &graph.scene.objects[layer.object_index].animation_layers;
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
                            frame.time.to_bits().hash(&mut h);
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
                            let bones = layered_bone_matrices(&p.skeleton, &clips, frame.time);
                            let positions = PuppetDeformer::deform(&p.vertices, &bones, &[]);
                            p.scratch.clear();
                            p.scratch
                                .extend(positions.iter().zip(&p.vertices).map(|(pos, v)| {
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

        for &li in graph.draw_order() {
            if li >= layer_count {
                continue;
            }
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
                );
            }
        }

        if let Some(bloom) = &self.bloom {
            for (p, _buffer, bind_group) in &bloom.passes {
                let view = if p.target == RT_SCENE {
                    &self.scene.view
                } else {
                    &bloom.targets[p.target].view
                };
                let clear = (p.target != RT_SCENE).then_some(wgpu::Color::BLACK);
                let pipeline = &bloom.pipelines[&p.stage];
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
    ) {
        let layer = &graph.layers[li];
        if !graph.effective_visible(li)
            && layer
                .id
                .is_none_or(|id| !self.layer_outputs.contains_key(&id))
        {
            return;
        }
        let mut matrices = graph.layer_pass_matrices(li, camera);
        if pre != Mat4::IDENTITY {
            matrices.model_view_projection = pre * matrices.model_view_projection;
            matrices.model_view_projection_inverse = matrices.model_view_projection.inverse();
            matrices.view_projection = pre * matrices.view_projection;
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
                    dest,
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
                        matrices.model_view_projection
                            * Mat4::from_translation(t.quad_offset.extend(0.0)),
                        (layer.color * layer.brightness).extend(layer.alpha),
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
                self.mark_drawn(dest);
                res.draw(
                    queue,
                    encoder,
                    &dest.view,
                    model,
                    &ModelFrame {
                        mvp: matrices.model_view_projection,
                        model: matrices.model,
                        tint: (layer.color * layer.brightness).extend(layer.alpha),
                        ambient: base_values.ambient_color + base_values.skylight_color,
                        light_dir: DEFAULT_LIGHT_DIR,
                        light_color: Vec3::splat(0.6),
                    },
                );
            }
            GpuLayer::Solid(solid) => {
                let draw = &solid.draw;
                queue.write_buffer(
                    &draw.uniform,
                    0,
                    bytemuck::bytes_of(&SimpleUniforms::new(
                        matrices.model_view_projection,
                        (layer.color * layer.brightness).extend(layer.alpha),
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
                let uniforms = SimpleUniforms::new(
                    matrices.model_view_projection,
                    (layer.color * layer.brightness).extend(layer.alpha),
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
                        // The scene copy only matches the scene target; group targets skip it.
                        if !std::ptr::eq(dest, &self.scene) {
                            continue;
                        }
                        let Some((_, pipeline)) = &self.particle_refract else {
                            continue;
                        };
                        // No normal map means no bend, so there is nothing to draw.
                        let Some(group) = &refract.group else {
                            continue;
                        };
                        self.copy_scene_to_full_frame(encoder);
                        self.mark_drawn(dest);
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
                        continue;
                    }
                    // Consecutive plain sets draw into the same target: one pass for the run.
                    let mut end = idx + 1;
                    while end < sets.len() && sets[end].refract.is_none() {
                        end += 1;
                    }
                    self.mark_drawn(dest);
                    run_pass(encoder, "scene_particles", &dest.view, None, |rp| {
                        for set in sets[idx..end].iter().filter(|s| s.index_count != 0) {
                            rp.set_pipeline(&self.particle_pipelines[&(set.blending, set.rg88)]);
                            rp.set_bind_group(0, &set.draw.bind_group, &[]);
                            rp.set_vertex_buffer(0, set.vertex_buffer.slice(..));
                            rp.set_index_buffer(
                                set.index_buffer.slice(..),
                                wgpu::IndexFormat::Uint16,
                            );
                            rp.draw_indexed(0..set.index_count, 0, 0..1);
                        }
                    });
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
        self.mark_drawn(dest);
        let vb = &fx.base_quad;
        if let Some(base) = &fx.base {
            let local =
                layer_local_projection(Vec2::new(fx.plan.width as f32, fx.plan.height as f32));
            // The base shader sees the scene projection where the FBO path gave it the layer's
            // own; everything else it reads is what the FBO path passed.
            let values = UniformValues {
                matrices: PassMatrices {
                    model_view_projection: matrices.model_view_projection,
                    model_view_projection_inverse: matrices.model_view_projection_inverse,
                    model: Mat4::IDENTITY,
                    model_inverse: Mat4::IDENTITY,
                    view_projection: local,
                },
                alpha: layer.alpha.clamp(0.0, 1.0),
                color: layer.color.clamp(Vec3::ZERO, Vec3::ONE),
                brightness: layer.brightness.clamp(0.0, 1.0),
                sprite_time: layer
                    .texture_anim
                    .map(|a| a.time_at(base_values.scene_time)),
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
        dest: &GpuTarget,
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
        if into_scene
            && (fx.plan.uses_full_frame_buffer || fx.samples_scene || color_blend || backdrop)
        {
            self.copy_scene_to_full_frame(encoder);
        }
        let layer_size = Vec2::new(fx.plan.width as f32, fx.plan.height as f32);
        let local = layer_local_projection(layer_size);
        let local_inverse = local.inverse();
        if let Some(group) = &fx.group {
            if graph.effective_visible(li) {
                let capture = composition_capture_matrix(
                    fx.fullscreen,
                    local,
                    matrices.model_view_projection,
                );
                run_pass(
                    encoder,
                    "scene_group_clear",
                    &group.target.view,
                    Some(wgpu::Color::TRANSPARENT),
                    |_| {},
                );
                if let (Some(draw), true) = (&group.backdrop, into_scene) {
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
                    );
                }
            }
        }
        let local_values = UniformValues {
            matrices: PassMatrices {
                model_view_projection: local,
                model_view_projection_inverse: local_inverse,
                model: Mat4::IDENTITY,
                model_inverse: Mat4::IDENTITY,
                view_projection: local,
            },
            alpha: layer.alpha,
            color: layer.color,
            brightness: layer.brightness,
            sprite_time: layer
                .texture_anim
                .map(|a| a.time_at(base_values.scene_time)),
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
                        Self::write_we_uniforms(queue, base, &local_values, None);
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
                        queue.write_buffer(
                            &draw.uniform,
                            0,
                            bytemuck::bytes_of(&SimpleUniforms::new(Mat4::IDENTITY, Vec4::ONE)),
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
                                composition_capture_matrix(
                                    fx.fullscreen,
                                    local,
                                    matrices.model_view_projection,
                                ),
                                &self.fullscreen_quad,
                                Vec4::ONE,
                            )
                        } else {
                            (
                                local,
                                &fx.base_quad,
                                (layer.color * layer.brightness).extend(layer.alpha),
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
                    run_pass(encoder, "scene_effect_pass", view, transparent, |rp| {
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
                GpuStep::Copy { draw, target } => {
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
                    if let Some(output) = layer.id.and_then(|id| self.layer_outputs.get(&id)) {
                        // A float effect buffer can't be copied into the 8-bit layer output.
                        if let Some(source) =
                            fx.targets.get(source).filter(|s| s.format == output.format)
                        {
                            encoder.copy_texture_to_texture(
                                source.texture.as_image_copy(),
                                output.texture.as_image_copy(),
                                copy_extent(source.texture.size(), output.texture.size()),
                            );
                        }
                    }
                    if !graph.effective_visible(li) {
                        continue;
                    }
                    queue.write_buffer(
                        &draw.uniform,
                        0,
                        bytemuck::bytes_of(&SimpleUniforms::new(
                            if fx.fullscreen {
                                Mat4::IDENTITY
                            } else {
                                matrices.model_view_projection
                            },
                            if color_blend {
                                Vec4::splat(layer.color_blend_mode as f32)
                            } else {
                                Vec4::ONE
                            },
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
                        let (vb, ib, count) = match &fx.puppet {
                            Some(p) if p.index_count > 0 => {
                                (&p.vertex_buffer, &p.index_buffer, p.index_count)
                            }
                            _ if fx.fullscreen => (&self.fullscreen_quad, &self.quad_indices, 6),
                            _ => (&fx.effect_quad, &self.quad_indices, 6),
                        };
                        rp.set_vertex_buffer(0, vb.slice(..));
                        rp.set_index_buffer(ib.slice(..), wgpu::IndexFormat::Uint16);
                        rp.draw_indexed(0..count, 0, 0..1);
                    });
                }
            }
        }
    }
}

/// A bundled texture that can stand in for a missing one: a flat normal for any missing normal
/// map (an empty one would bend everything behind it), and for a stock Wallpaper Engine particle
/// sprite this app does not ship, a similar bundled one (`misc/star_3.tex` -> the bundled star).
fn particle_stand_in(path: &str) -> Option<&'static str> {
    let file = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    if file.contains("normal") {
        return Some("materials/util/flatnormal.tex");
    }
    let rest = path.strip_prefix("materials/particle/")?;
    let name = rest.rsplit('/').next().unwrap_or(rest).to_ascii_lowercase();
    let has = |w: &str| name.contains(w);
    Some(if has("star") {
        "materials/particle/star1.tex"
    } else if has("spark") || has("glint") || has("twinkle") {
        "materials/particle/sparkle1.tex"
    } else if has("smoke") || has("cloud") || has("fog") || has("mist") {
        "materials/particle/smoke/smoke1.tex"
    } else if has("snow") {
        "materials/particle/nature/snow0.tex"
    } else if has("rain") || has("drop") {
        "materials/particle/nature/rain0.tex"
    } else if has("leaf") || has("leaves") {
        "materials/particle/nature/leaves0.tex"
    } else if has("petal") {
        "materials/particle/nature/petal1.tex"
    } else if has("ember") || has("fire") || has("flame") {
        "materials/particle/ember1.tex"
    } else if has("dust") {
        "materials/particle/dust1.tex"
    } else if has("bubble") {
        "materials/particle/bubbles/bubble1.tex"
    } else if has("halo") {
        "materials/particle/halo.tex"
    } else if has("ring") {
        "materials/particle/ring.tex"
    } else {
        "materials/particle/glow1.tex"
    })
}

#[cfg(test)]
mod particle_stand_in_tests {
    use super::particle_stand_in;

    #[test]
    fn missing_stock_particle_sprites_get_a_similar_bundled_one() {
        assert_eq!(
            particle_stand_in("materials/particle/misc/star_3.tex"),
            Some("materials/particle/star1.tex")
        );
        assert_eq!(
            particle_stand_in("materials/particle/magic/glyph_2.tex"),
            Some("materials/particle/glow1.tex")
        );
        assert_eq!(
            particle_stand_in("materials/particle/water/drop_normal.tex"),
            Some("materials/util/flatnormal.tex")
        );
        assert_eq!(
            particle_stand_in("materials/particle/sharp_halo.tex"),
            Some("materials/particle/halo.tex")
        );
        assert_eq!(particle_stand_in("materials/workshop/star.tex"), None);
        let core = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../resources/core-assets/assets");
        for p in [
            "misc/star_1",
            "spark",
            "smoke",
            "snow",
            "rain",
            "leaf",
            "petal",
            "ember",
            "dust",
            "bubble",
            "sharp_halo",
            "ring2",
            "x_normal",
            "glyph",
        ] {
            let alt = particle_stand_in(&format!("materials/particle/{p}.tex")).expect("stand-in");
            assert!(core.join(alt).is_file(), "{alt} is bundled");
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
    fn shader_time_wraps_and_stays_smooth_after_days() {
        let t = 3.0 * 86_400.0 + 1234.5;
        let step = f64::from(shader_time(t + 1.0 / 60.0) - shader_time(t));
        assert!((step - 1.0 / 60.0).abs() < 2e-3, "{step}");
        assert!((shader_time(SHADER_TIME_PERIOD + 1.0) - 1.0).abs() < 1e-6);
        assert_eq!(shader_time(f64::NAN), 0.0);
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
}

#[cfg(test)]
mod texture_format_tests {
    use super::*;

    /// One-image, one-mip `.tex` (TEXB0001) of `format` holding `data`.
    fn tex_file(format: i32, w: i32, h: i32, data: &[u8]) -> Vec<u8> {
        let mut b = b"TEXV0005\0TEXI0001\0".to_vec();
        for v in [format, 0, w, h, w, h, 0] {
            b.extend(v.to_le_bytes());
        }
        b.extend(b"TEXB0001\0");
        for v in [1, 1, w, h, data.len() as i32] {
            b.extend(v.to_le_bytes());
        }
        b.extend(data);
        b
    }

    #[test]
    fn dxt_keeps_whole_blocks_for_bc_devices() {
        // 3x5 DXT1: 1x2 blocks of 8 bytes.
        let bytes = tex_file(TexFormat::DXT1 as i32, 3, 5, &[0xAB; 16]);
        let Ok(TexDecode::Image(d)) = decode_tex_file(&bytes, true) else {
            panic!("decode failed");
        };
        assert_eq!(d.gpu_format, wgpu::TextureFormat::Bc1RgbaUnorm);
        assert_eq!((d.width, d.height), (4, 8));
        assert_eq!(d.rgba.len(), 16);
        assert_eq!(d.uv_scale, [3.0 / 4.0, 5.0 / 8.0]);
        assert_eq!(texture_bytes(d.width, d.height, d.gpu_format), 16);

        let Ok(TexDecode::Image(d)) = decode_tex_file(&bytes, false) else {
            panic!("decode failed");
        };
        assert_eq!(d.gpu_format, FBO_FORMAT);
        assert_eq!((d.width, d.height), (3, 5));
        assert_eq!(d.rgba.len(), 3 * 5 * 4);
        assert_eq!(d.uv_scale, [1.0, 1.0]);
    }

    #[test]
    fn particle_shader_is_valid_wgsl() {
        let module = naga::front::wgsl::parse_str(SCENE_PARTICLE_WGSL).expect("parse");
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("validate");
        assert!(module.entry_points.iter().any(|e| e.name == "fs_main_rg88"));
    }
}
