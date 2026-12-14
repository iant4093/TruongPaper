//! 3D `model` scene objects: static `.mdl` meshes drawn with a perspective camera, a depth
//! buffer and a basic lit material (`texture * (ambient + lambert)` plus a masked emissive term).
//!
//! The scene projection/view and each layer's parent chain come from the scene graph
//! (`layer_pass_matrices`); this module only owns the GPU side: mesh buffers, pipelines (keyed by
//! blend/cull/depth state), the shared scene-sized depth target and the shader.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Vec3, Vec4};
use truongpaper_we_formats::StaticMdl;

use crate::json::Value;
use crate::scene_assets::MaterialPassSpec;
use wgpu::util::DeviceExt;

pub const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelBlend {
    Opaque,
    Alpha,
    Additive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelCull {
    None,
    Back,
    Front,
}

/// Material state of a model draw (first pass of the mesh's material).
#[derive(Debug, Clone, PartialEq)]
pub struct ModelMaterial {
    pub lit: bool,
    pub color: Vec3,
    pub brightness: f32,
    pub alpha: f32,
    /// `emissivecolor * emissivebrightness` (scaled by the mask texture's red channel).
    pub emissive: Vec3,
    pub blend: ModelBlend,
    pub cull: ModelCull,
    pub depth_test: bool,
    pub depth_write: bool,
}

/// Half-float maximum: the HDR target these uniforms feed is f16, so saturating at the
/// f32 range still uploaded values that overflowed to infinity on store.
const HDR_MAX: f64 = 65504.0;

/// `a * b` computed in f64 and saturated to the finite half-float range (two large
/// finite material constants must not multiply to an infinite emissive/tint uniform).
/// Non-finite -> 0, otherwise clamped to ±HDR_MAX (in f64).
fn saturated_finite(v: f32) -> f32 {
    if v.is_nan() {
        0.0
    } else {
        (v as f64).clamp(-HDR_MAX, HDR_MAX) as f32
    }
}

fn saturated_mul(a: f32, b: f32) -> f32 {
    let v = a as f64 * b as f64;
    if v.is_nan() {
        0.0
    } else {
        v.clamp(-HDR_MAX, HDR_MAX) as f32
    }
}

/// Triple product in f64, clamped once at the end: pairwise
/// `saturated_mul` clamped the intermediate product to ±HDR_MAX first,
/// so `(1e30 · 1e30) · 1e-30` collapsed to ~6.5e-26 instead of the true
/// (saturated) value.
fn saturated_mul3(a: f32, b: f32, c: f32) -> f32 {
    let v = a as f64 * b as f64 * c as f64;
    if v.is_nan() {
        0.0
    } else {
        v.clamp(-HDR_MAX, HDR_MAX) as f32
    }
}

/// Sanitised light direction for upload: normalised (the shader normalises
/// again, but a zero/non-finite direction uploads as-is and `normalize(0)`
/// is NaN in WGSL). Zero or non-finite directions fall back to
/// [`DEFAULT_LIGHT_DIR`]; length is computed in f64 so huge finite
/// components do not overflow the normalisation to infinity/zero.
fn sane_light_dir(dir: Vec3) -> Vec3 {
    if !dir.is_finite() {
        return DEFAULT_LIGHT_DIR;
    }
    let len = ((dir.x as f64).powi(2) + (dir.y as f64).powi(2) + (dir.z as f64).powi(2)).sqrt();
    if !(len > 0.0) || !len.is_finite() {
        return DEFAULT_LIGHT_DIR;
    }
    let normalized = Vec3::new(
        (dir.x as f64 / len) as f32,
        (dir.y as f64 / len) as f32,
        (dir.z as f64 / len) as f32,
    );
    if normalized.is_finite() && normalized.length_squared() > 0.0 {
        normalized
    } else {
        DEFAULT_LIGHT_DIR
    }
}

/// Inverse-transpose of `model`'s upper 3×3, as a `Mat4` with a zero
/// translation column (the shader's `u.model` slot feeds only normals,
/// transformed with `w = 0`). A plain model matrix is wrong for normals
/// under non-uniform scale; the cofactor form (`C / det`) is computed in
/// f64, and a singular/non-finite result falls back to `model` unchanged.
fn normal_matrix(model: Mat4) -> Mat4 {
    let a = model.x_axis.x as f64;
    let b = model.y_axis.x as f64;
    let c = model.z_axis.x as f64;
    let d = model.x_axis.y as f64;
    let e = model.y_axis.y as f64;
    let f = model.z_axis.y as f64;
    let g = model.x_axis.z as f64;
    let h = model.y_axis.z as f64;
    let i = model.z_axis.z as f64;
    let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    if !det.is_finite() || det == 0.0 {
        return model;
    }
    let cof = [
        e * i - f * h,
        -(d * i - f * g),
        d * h - e * g,
        -(b * i - c * h),
        a * i - c * g,
        -(a * h - b * g),
        b * f - c * e,
        -(a * f - c * d),
        a * e - b * d,
    ];
    // Exact inverse-transpose first (`cof / det`); if any entry overflows
    // f32 (tiny/huge determinants from extreme scales), fall back to the
    // positively rescaled cofactor matrix — `cof` normalised by its max
    // abs entry, signed by `det` — instead of the plain model matrix. The
    // shader normalises normals, so a positive rescale preserves every
    // direction (and the det sign flip for mirrored models) while keeping
    // all entries finite in [-1, 1].
    let exact_f64: Vec<f64> = cof.iter().map(|&c| c / det).collect();
    let exact: Vec<f32> = exact_f64.iter().map(|&c| c as f32).collect::<Vec<_>>();
    // Matrix-level bounds, not entrywise: the shader normalises `M*n`
    // for unit normals `n` with an f32 `length()`, whose squares
    // overflow around 1e19 and underflow toward denormals near 1e-12.
    // What matters is the transformed length of basis vectors (matrix
    // columns) and the range of each output component over the unit
    // sphere (matrix rows): a 1e-13 entry inside a unit-norm column is
    // harmless (the entrywise check needlessly rescaled it), while
    // three 1e19 entries in one column overflow `length()` even though
    // every entry passes. Either bound failing takes the rescaled
    // cofactor path below (a positive uniform rescale preserving every
    // direction at magnitudes the shader handles).
    // Smallest-singular-value / conditioning check (f64 singular
    // approx): row/col norms of the exact matrix alone miss a
    // near-singular model whose rows are nearly dependent (every
    // row/col norm moderate, one singular direction squashed below
    // the shader's normalisation floor). Two estimates gate the exact
    // path: the adjugate condition `|det| / ∏ row norms` of the model
    // (Hadamard ratio — 1 for orthogonal rows, ~0 for dependent rows)
    // must not be tiny, and the inverse-norm condition product
    // `max row norm(model) * max row norm(exact)` (an upper estimate
    // of `σmax/σmin`) must stay within the 1e12 anisotropy budget the
    // per-axis rescale below already uses. Either failing takes the
    // rescaled cofactor path, whose entries are bounded and centred.
    let a_rows: [[f64; 3]; 3] = [[a, b, c], [d, e, f], [g, h, i]];
    let row_norm = |r: &[f64]| r[0].hypot(r[1]).hypot(r[2]);
    let a_row_norms: [f64; 3] = a_rows
        .iter()
        .map(|r| row_norm(r))
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let a_row_prod = a_row_norms[0] * a_row_norms[1] * a_row_norms[2];
    let det_ratio = if a_row_prod > 0.0 && a_row_prod.is_finite() {
        det.abs() / a_row_prod
    } else {
        0.0
    };
    let a_max_row = a_row_norms.iter().copied().fold(0.0f64, f64::max);
    let exact_max_row = (0..3)
        .map(|row| row_norm(&exact_f64[row * 3..row * 3 + 3]))
        .fold(0.0f64, f64::max);
    let well_conditioned = det_ratio >= 1e-12 && a_max_row * exact_max_row <= 1e12;
    let exact_ok = well_conditioned
        && exact.iter().all(|v| v.is_finite())
        && (0..3).all(|col| {
            let norm = ((0..3)
                .map(|row| exact_f64[row * 3 + col].powi(2))
                .sum::<f64>())
            .sqrt();
            norm.is_finite() && norm >= 1e-12 && norm <= 1e19
        })
        && (0..3).all(|row| {
            let norm = ((0..3)
                .map(|col| exact_f64[row * 3 + col].powi(2))
                .sum::<f64>())
            .sqrt();
            norm.is_finite() && norm >= 1e-12 && norm <= 1e19
        });
    let entries: [f32; 9] = if exact_ok {
        exact.try_into().unwrap()
    } else {
        let scale = cof.iter().fold(0.0f64, |m, &c| m.max(c.abs()));
        if !(scale > 0.0) || !scale.is_finite() {
            return model;
        }
        let sign = det.signum();
        // Per-axis rescale at extreme anisotropy: a uniform rescale by
        // the largest cofactor entry leaves the smallest axis' entries
        // below the shader normalisation floor (their squares underflow
        // in `length()`, losing that axis entirely) once the axis ratio
        // passes ~1e12. Normalising each axis column by its own largest
        // entry keeps every axis representable; within-axis directions
        // (and the det sign) are preserved, at the cost of the
        // cross-axis magnitude ratio that no f32 matrix could carry
        // through the shader's normalisation anyway.
        let col_scale =
            [0usize, 1, 2].map(|col| (0..3).fold(0.0f64, |m, row| m.max(cof[row * 3 + col].abs())));
        let (max_col, min_col) = col_scale
            .iter()
            .fold((0.0f64, f64::INFINITY), |(mx, mn), &s| {
                if s > 0.0 {
                    (mx.max(s), mn.min(s))
                } else {
                    (mx, mn)
                }
            });
        let extreme_anisotropy = min_col.is_finite() && min_col > 0.0 && max_col / min_col > 1e12;
        let mut scaled = [0f32; 9];
        for (i, &c) in cof.iter().enumerate() {
            let col = i % 3;
            let divisor = if extreme_anisotropy && col_scale[col] > 0.0 {
                col_scale[col]
            } else {
                scale
            };
            let v = ((c / divisor) * sign) as f32;
            if !v.is_finite() {
                return model;
            }
            scaled[i] = v;
        }
        scaled
    };
    let mut cols: [[f32; 3]; 3] = [[0.0; 3]; 3];
    for col in 0..3 {
        for row in 0..3 {
            cols[col][row] = entries[row * 3 + col];
        }
    }
    Mat4::from_cols(
        Vec4::new(cols[0][0], cols[0][1], cols[0][2], 0.0),
        Vec4::new(cols[1][0], cols[1][1], cols[1][2], 0.0),
        Vec4::new(cols[2][0], cols[2][1], cols[2][2], 0.0),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    )
}

/// Whether the matrix's upper 3×3 has a negative determinant (a mirrored
/// transform), which flips triangle winding: the pipeline front face must
/// swap or the material's cull mode culls the visible faces. Computed in
/// f64 from the axis columns so huge/tiny scales keep their sign. The draw
/// combines this for the model and capture/view matrices (projection
/// excluded — see `draw_inner`).
fn model_is_mirrored(model: &Mat4) -> bool {
    let x = (
        model.x_axis.x as f64,
        model.x_axis.y as f64,
        model.x_axis.z as f64,
    );
    let y = (
        model.y_axis.x as f64,
        model.y_axis.y as f64,
        model.y_axis.z as f64,
    );
    let z = (
        model.z_axis.x as f64,
        model.z_axis.y as f64,
        model.z_axis.z as f64,
    );
    let cross = (
        y.1 * z.2 - y.2 * z.1,
        y.2 * z.0 - y.0 * z.2,
        y.0 * z.1 - y.1 * z.0,
    );
    let det = x.0 * cross.0 + x.1 * cross.1 + x.2 * cross.2;
    det < 0.0
}

/// Whether a *capture* matrix mirrors the xy plane, by its 2D affine
/// determinant sign. Composition captures zero the third row (flat layers,
/// output depth flattened to 0 — see `composition_capture_matrix`), so
/// their 3D determinant is always 0 and `model_is_mirrored` reads them as
/// never mirrored: a mirrored model inside a mirrored composition group
/// kept the wrong front face. The capture only ever premultiplies xy, so
/// the 2D determinant is the winding term it contributes.
fn capture_is_mirrored(capture: &Mat4) -> bool {
    let det = capture.x_axis.x as f64 * capture.y_axis.y as f64
        - capture.y_axis.x as f64 * capture.x_axis.y as f64;
    det < 0.0
}

fn floats(v: &Value) -> Option<Vec<f32>> {
    // Delegate to the canonical parser (`scene_renderer::json_value_floats`):
    // a non-finite component (an `"inf"` string token, or a huge JSON number
    // that overflows f32) rejects the whole value so the caller falls back
    // to its default instead of uploading inf/NaN material constants. The
    // canonical semantics also accept numeric arrays, booleans (1.0/0.0)
    // and comma-separated string components — the previous local copy
    // rejected all three spellings the layer path accepts.
    crate::scene_renderer::json_value_floats(v)
}

impl ModelMaterial {
    pub fn from_pass(pass: &MaterialPassSpec) -> Self {
        let c = &pass.constantshadervalues;
        let get = |keys: &[&str], min_len: usize| {
            // Deterministic resolution over the HashMap's case-duplicate
            // names: exact-case match first, then case-insensitive
            // candidates in sorted name order (never HashMap iteration
            // order). An unparseable match does not shadow a valid later
            // candidate — every candidate is scanned, first parseable wins.
            // An empty/short parse (`""` → `Some([])`, `"1 2"` for a
            // colour) is unusable for the consuming shape, so it does
            // not shadow either: scanning continues past it.
            for k in keys {
                if let Some(f) = c.get(*k).and_then(floats).filter(|v| v.len() >= min_len) {
                    return Some(f);
                }
                let mut candidates: Vec<&String> = c
                    .keys()
                    .filter(|n| n.eq_ignore_ascii_case(k) && n.as_str() != *k)
                    .collect();
                candidates.sort();
                for name in candidates {
                    if let Some(f) = c
                        .get(name.as_str())
                        .and_then(floats)
                        .filter(|v| v.len() >= min_len)
                    {
                        return Some(f);
                    }
                }
            }
            None
        };
        let scalar = |k: &str, d: f32| get(&[k], 1).and_then(|v| v.first().copied()).unwrap_or(d);
        let vec3 = |k: &str, d: Vec3| {
            get(&[k], 3)
                .filter(|v| v.len() >= 3)
                .map(|v| Vec3::new(v[0], v[1], v[2]))
                .unwrap_or(d)
        };
        let emissive_brightness = scalar("emissivebrightness", 0.0);
        Self {
            lit: pass.combos.get("LIGHTING").copied().unwrap_or(0) != 0,
            color: vec3("color", Vec3::ONE),
            brightness: scalar("brightness", 1.0),
            alpha: scalar("alpha", 1.0),
            emissive: {
                let e = vec3("emissivecolor", Vec3::ONE);
                Vec3::new(
                    saturated_mul(e.x, emissive_brightness),
                    saturated_mul(e.y, emissive_brightness),
                    saturated_mul(e.z, emissive_brightness),
                )
            },
            // Trimmed + case-folded like `BlendMode::try_parse`: material
            // files in the wild carry `" Additive "` / `"Enabled"` spellings
            // the exact matches silently misread as the defaults.
            blend: match pass.blending.trim().to_ascii_lowercase().as_str() {
                // `normal` is plain alpha blending in Wallpaper Engine (opaque only when the
                // texture is); `none`/`opaque` disable blending.
                "none" | "opaque" => ModelBlend::Opaque,
                "additive" => ModelBlend::Additive,
                _ => ModelBlend::Alpha,
            },
            cull: match pass.cullmode.trim().to_ascii_lowercase().as_str() {
                "normal" | "back" => ModelCull::Back,
                "front" => ModelCull::Front,
                _ => ModelCull::None,
            },
            depth_test: pass.depthtest.trim().eq_ignore_ascii_case("enabled"),
            depth_write: pass.depthwrite.trim().eq_ignore_ascii_case("enabled"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PipelineKey {
    blend: ModelBlend,
    cull: ModelCull,
    depth_test: bool,
    depth_write: bool,
    /// Front face swapped for mirrored (negative-determinant) model matrices.
    flip_front_face: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ModelVertex {
    position: [f32; 3],
    normal: [f32; 3],
    uv: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ModelUniforms {
    mvp: [[f32; 4]; 4],
    model: [[f32; 4]; 4],
    tint: [f32; 4],
    /// rgb = emissive, w = 1 when lit.
    emissive: [f32; 4],
    ambient: [f32; 4],
    light_dir: [f32; 4],
    light_color: [f32; 4],
}

/// Per-frame inputs for one model draw.
#[derive(Debug, Clone, Copy)]
pub struct ModelFrame {
    pub mvp: Mat4,
    pub model: Mat4,
    /// Capture/view matrix alone (no projection): cull flipping keys to
    /// det(model) × det(view), excluding the projection.
    pub view: Mat4,
    /// Group/capture premultiply folded into `mvp` (identity for a direct
    /// scene draw): cull flipping also keys to det(capture) — see
    /// `draw_inner`.
    pub capture: Mat4,
    /// Layer `color * brightness` (rgb) and `alpha` (w).
    pub tint: Vec4,
    pub ambient: Vec3,
    /// Direction the light travels (from the light towards the scene).
    pub light_dir: Vec3,
    pub light_color: Vec3,
}

/// A directional light used when a scene defines none (down and slightly toward the camera).
pub const DEFAULT_LIGHT_DIR: Vec3 = Vec3::new(-0.35, -0.6, -0.72);

/// Texture source of one model material slot (diffuse slot 0 / mask
/// slot 2), recorded by the scene renderer at load so the model's bind
/// group can be rebuilt when a referenced layer output is replaced on a
/// live resize (the views captured at load would otherwise go stale).
#[derive(Clone, Debug)]
pub enum ModelTextureSource {
    /// Another layer's finished composite output (`_rt_imageLayerComposite_<id>`).
    LayerOutput(i32),
    /// The scene-wide full-frame copy (`_rt_FullFrameBuffer`).
    FullFrame,
    /// A `.tex` asset path.
    Asset(String),
}

pub struct GpuModel {
    // Arc-shared so repeated layers of one mesh can share the static buffers.
    vertex_buffer: std::sync::Arc<wgpu::Buffer>,
    index_buffer: std::sync::Arc<wgpu::Buffer>,
    index_count: u32,
    uniform: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    pub material: ModelMaterial,
    /// Per-slot texture sources (diffuse, mask); `None` for slots the
    /// owner never recorded (the bind group then keeps its load views).
    texture_sources: [Option<ModelTextureSource>; 2],
}

impl GpuModel {
    /// Records the per-slot texture sources its bind group was built
    /// from, so a later output replacement can rebind against fresh views.
    pub(crate) fn set_texture_sources(&mut self, sources: [Option<ModelTextureSource>; 2]) {
        self.texture_sources = sources;
    }

    /// The recorded per-slot texture sources (diffuse, mask).
    pub(crate) fn texture_sources(&self) -> &[Option<ModelTextureSource>; 2] {
        &self.texture_sources
    }
}

struct DepthTarget {
    // The texture (not a view): `TextureView` is not `Clone` in this wgpu, and a
    // fresh view is created per draw from the retained texture.
    texture: wgpu::Texture,
    width: u32,
    height: u32,
    /// Whether this target's bytes are charged in `depth_live_charges`
    /// (the total the renderer syncs into its aggregate FBO budget).
    /// The pre-created scene-size target is charged from creation (in
    /// the external accounting `depth_live_charges` represents), so
    /// adoption under a real colour key keeps the charge and eviction
    /// refunds it through the sync delta — previously the adopted
    /// target kept `charged = false`, its external charge was stranded
    /// on eviction, and the replacement target charged the same bytes
    /// again.
    charged: bool,
}

/// Most depth targets retained at once (the initial scene size plus a
/// few group-target sizes); older sizes are evicted FIFO.
const MAX_DEPTH_TARGETS: usize = 8;

/// Depth-cache key: the colour *texture's* identity (see
/// [`ModelResources::draw_sized_with_color_identity`]) plus its size.
/// Keying by size alone shared one depth buffer — cleared once per frame — across
/// different same-sized colour targets, so the second target depth-tested against the
/// first target's stale depth.
type DepthKey = (u128, u32, u32);

/// Cache key for a caller-supplied colour identity: offset by one so key
/// 0 stays reserved for the pre-created initial depth target and caller
/// identities 0 and 1 map to distinct keys (1 and 2) instead of
/// colliding through a `max(1)` clamp. The `u128` head keeps the offset
/// collision-free at the top of the range: `saturating_add(1)` on a
/// `usize` head mapped both `MAX-1` and `MAX` caller identities to the
/// same key, sharing one depth buffer across two colour targets.
fn depth_cache_key(color_identity: usize, size: (u32, u32)) -> DepthKey {
    (color_identity as u128 + 1, size.0.max(1), size.1.max(1))
}

/// Per-target depth buffers plus which targets have been cleared this frame.
#[derive(Default)]
struct DepthCache {
    targets: HashMap<DepthKey, DepthTarget>,
    order: Vec<DepthKey>,
    cleared: HashSet<DepthKey>,
}

/// Shared 3D state: bind-group layout, pipelines and the depth buffers
/// (one per colour-target size the models are drawn into).
pub struct ModelResources {
    bgl: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    color_format: wgpu::TextureFormat,
    initial_depth_size: (u32, u32),
    depth_cache: RefCell<DepthCache>,
    /// Bytes still available for *extra* depth targets beyond the pre-created scene-size
    /// one (set from the renderer's remaining FBO budget at load end; checked before
    /// every lazy depth allocation in `depth_for`).
    depth_budget: RefCell<u64>,
    /// Bytes currently charged against `depth_budget` by retained extra
    /// depth targets. `set_depth_budget` subtracts this live charge from
    /// the caller's external remainder so a refresh never forgives
    /// spending that is still retained, and the renderer syncs the same
    /// live total into its aggregate FBO budget.
    depth_live_charges: RefCell<u64>,
    /// Vertex/index buffers by mesh cache key (model path): repeated layers of the same
    /// `.mdl` share the static buffers; each instance keeps its own uniform/bind group.
    mesh_cache: RefCell<
        HashMap<
            String,
            (
                std::sync::Arc<wgpu::Buffer>,
                std::sync::Arc<wgpu::Buffer>,
                u32,
            ),
        >,
    >,
}

pub const SHADER: &str = r#"
struct U {
    mvp: mat4x4<f32>,
    model: mat4x4<f32>,
    tint: vec4<f32>,
    emissive: vec4<f32>,
    ambient: vec4<f32>,
    light_dir: vec4<f32>,
    light_color: vec4<f32>,
};
@group(0) @binding(0) var<uniform> u: U;
@group(0) @binding(1) var diffuse_tex: texture_2d<f32>;
@group(0) @binding(2) var mask_tex: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;
// Source-clamp bounds for `fs_main`, halved for the additive pipeline
// variant in `ensure_pipeline` (see `scene_renderer::blend_bounded_wgsl`
// for the rationale: the blend unit's `src*alpha + dst` sum saturates
// nowhere, so the additive source keeps half-range headroom).
const TP_BLEND_SRC_MIN: f32 = -65504.0;
const TP_BLEND_SRC_MAX: f32 = 65504.0;

struct VsIn {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) normal: vec3<f32>,
    @location(1) uv: vec2<f32>,
};

@vertex
fn vs_main(v: VsIn) -> VsOut {
    var o: VsOut;
    o.clip = u.mvp * vec4<f32>(v.position, 1.0);
    o.normal = (u.model * vec4<f32>(v.normal, 0.0)).xyz;
    o.uv = v.uv;
    return o;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let tex = textureSample(diffuse_tex, samp, in.uv);
    var rgb = tex.rgb * u.tint.rgb;
    if (u.emissive.w > 0.5) {
        // Normalising a zero vector yields NaN normals (a degenerate model
        // normal would poison the lighting term): fall back to +Z for a
        // zero normal and to straight-down for a zero light direction, by
        // scaling with the (clamped-away-from-zero) length instead.
        let n_len = length(in.normal);
        // Finite-length guard: an infinite length (overflowing vertex
        // transform) passes `> 1e-12` but normalises to a zero vector;
        // fall back like the zero case instead.
        let n = select(
            vec3<f32>(0.0, 0.0, 1.0),
            in.normal / max(n_len, 1e-12),
            n_len > 1e-12 && n_len <= 3.4028235e38,
        );
        let l_len = length(u.light_dir.xyz);
        let light_dir = select(
            vec3<f32>(0.0, 1.0, 0.0),
            u.light_dir.xyz / max(l_len, 1e-12),
            l_len > 1e-12 && l_len <= 3.4028235e38,
        );
        let lambert = max(dot(n, -light_dir), 0.0);
        let mask = textureSample(mask_tex, samp, in.uv).r;
        rgb = rgb * (u.ambient.rgb + lambert * u.light_color.rgb) + u.emissive.rgb * mask;
    }
    let a_raw = tex.a * u.tint.a;
    // Alpha is a coverage factor in both blend modes this shader feeds
    // (ALPHA_BLENDING and additive SrcAlpha): its meaningful range is
    // [0, 1]. A saturated material alpha constant (tint.a can saturate at
    // 65504) used to pass through as the fragment alpha, so SrcAlpha
    // multiplied RGB by ~65504 into infinity. Clamping to [0, 1] preserves
    // the blend semantics and keeps rgb*alpha finite; NaN alpha is treated
    // as fully transparent (discarded below) rather than blending NaN.
    let a = select(clamp(a_raw, 0.0, 1.0), 0.0, a_raw != a_raw);
    if (a < 0.004) {
        discard;
    }
    // Clamp in-shader: even with saturated uniforms, rgb*(ambient+lambert) can
    // still exceed the f16 range and store infinity into the HDR target;
    // a NaN result (clamp propagates it) selects to 0 like the other shaders.
    let rgb_clamped = clamp(rgb, vec3<f32>(TP_BLEND_SRC_MIN), vec3<f32>(TP_BLEND_SRC_MAX));
    let rgb_safe = select(vec3<f32>(0.0), rgb_clamped, rgb == rgb);
    return vec4<f32>(rgb_safe, a);
}
"#;

impl ModelResources {
    pub fn new(
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) -> Self {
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
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("model3d_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                tex_entry(1),
                tex_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("model3d_sampler"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let initial_depth_size = (width.max(1), height.max(1));
        let mut depth_cache = DepthCache::default();
        // Key 0 = the pre-created scene-size target, adopted by the first real colour
        // target of that size in `depth_for`.
        let initial_key: DepthKey = (0, initial_depth_size.0, initial_depth_size.1);
        depth_cache
            .targets
            .insert(initial_key, Self::create_depth(device, width, height, true));
        depth_cache.order.push(initial_key);
        // The pre-created target's bytes are live charges from the
        // start: the renderer folds them into its aggregate budget via
        // `sync_model_depth_charges` (instead of a separate manual
        // deduction at creation), and eviction of the adopted target
        // refunds through the same delta.
        let initial_depth_bytes = u64::from(initial_depth_size.0)
            .saturating_mul(u64::from(initial_depth_size.1))
            .saturating_mul(4);
        Self {
            bgl,
            sampler,
            pipelines: HashMap::new(),
            color_format,
            initial_depth_size,
            depth_cache: RefCell::new(depth_cache),
            depth_budget: RefCell::new(u64::MAX),
            depth_live_charges: RefCell::new(initial_depth_bytes),
            mesh_cache: RefCell::new(HashMap::new()),
        }
    }

    fn create_depth(device: &wgpu::Device, width: u32, height: u32, charged: bool) -> DepthTarget {
        let (width, height) = (width.max(1), height.max(1));
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("model3d_depth"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        DepthTarget {
            texture: tex,
            width,
            height,
            charged,
        }
    }

    /// Depth buffer extent for [`Self::draw`]; it must match the color target it
    /// is drawn with. Prefer [`Self::draw_sized`] for non-scene-sized targets.
    pub fn depth_size(&self) -> (u32, u32) {
        self.initial_depth_size
    }

    /// Call once per frame before the first model draw: the next draw of each
    /// size clears its depth target.
    pub fn begin_frame(&self) {
        if let Ok(mut cache) = self.depth_cache.try_borrow_mut() {
            cache.cleared.clear();
        }
    }

    /// Bytes currently charged by retained extra depth targets.
    pub fn depth_charged_live(&self) -> u64 {
        self.depth_live_charges
            .try_borrow()
            .map(|c| *c)
            .unwrap_or(0)
    }

    /// Sets the byte budget for extra (non-scene-size / non-first-target) depth
    /// allocations from the caller's external remainder (the renderer's
    /// remaining FBO budget at load end / on a live-resize refresh).
    ///
    /// Additive-aware: `bytes` is the external remainder *before* the
    /// live internal charges are subtracted, so the remaining allowance
    /// becomes `bytes - live_charged` (saturating). Overwriting the
    /// allowance with the bare external figure forgave every retained
    /// extra target's charge on each refresh, letting retained depth
    /// memory accumulate outside the aggregate cap.
    pub fn set_depth_budget(&self, bytes: u64) {
        let live = self.depth_charged_live();
        if let Ok(mut b) = self.depth_budget.try_borrow_mut() {
            *b = bytes.saturating_sub(live);
        }
    }

    /// Vertex+index bytes `create_model` would upload for `mesh` (for budget charging
    /// by the caller; charged once per cache key by the renderer).
    pub fn mesh_buffer_bytes(mesh: &StaticMdl) -> u64 {
        (mesh.vertices.len() * std::mem::size_of::<ModelVertex>()
            + mesh.indices.len() * std::mem::size_of::<u32>()) as u64
    }

    /// Whether static vertex/index buffers for `key` are already cached.
    pub fn mesh_cached(&self, key: &str) -> bool {
        self.mesh_cache
            .try_borrow()
            .is_ok_and(|c| c.contains_key(key))
    }

    /// Returns the depth view for the colour target `color` at `size` and whether this
    /// frame's first draw to that target must clear it. Creates the target when a
    /// device is given and the depth budget (see [`Self::set_depth_budget`]) allows.
    fn depth_for(
        &self,
        device: Option<&wgpu::Device>,
        color: &wgpu::TextureView,
        color_identity: usize,
        size: (u32, u32),
    ) -> Option<(wgpu::TextureView, bool)> {
        let size = (size.0.max(1), size.1.max(1));
        // Keyed by the colour *texture's* identity (supplied by the texture
        // owner — see `draw_sized_with_color_identity`), not by the
        // `TextureView` wrapper: wgpu 23 views of one texture are distinct
        // allocations, so keying by the view wrapper missed the cache (and
        // reallocated depth) whenever a caller recreated views per draw.
        let key: DepthKey = depth_cache_key(color_identity, size);
        let _ = color;
        let mut cache = self.depth_cache.try_borrow_mut().ok()?;
        let created = if cache.targets.contains_key(&key) {
            // LRU: a hit promotes the target to most-recently-used so the
            // eviction below takes genuinely stale targets first, not the
            // one being drawn with every frame.
            if let Some(at) = cache.order.iter().position(|k| *k == key) {
                let hit = cache.order.remove(at);
                cache.order.push(hit);
            }
            false
        } else if size == self.initial_depth_size
            && cache.targets.contains_key(&(0, size.0, size.1))
        {
            // First real target at the scene size adopts the pre-created initial
            // depth buffer (already charged by the renderer at load).
            let mut target = cache.targets.remove(&(0, size.0, size.1))?;
            if !target.charged {
                // Adoption marks the target charged in the external
                // sync accounting: the pre-created target's bytes are
                // in `depth_live_charges` from creation, so a target
                // carrying `charged = false` here would refund 0 when
                // the adopted (renamed) target is later evicted and
                // strand its charge. Mark it (and count it live) so
                // eviction refunds through the sync delta.
                target.charged = true;
                let bytes = u64::from(target.width)
                    .saturating_mul(u64::from(target.height))
                    .saturating_mul(4);
                if let Ok(mut live) = self.depth_live_charges.try_borrow_mut() {
                    *live = live.saturating_add(bytes);
                }
            }
            cache.cleared.remove(&(0, size.0, size.1));
            if let Some(at) = cache.order.iter().position(|k| *k == (0, size.0, size.1)) {
                cache.order.remove(at);
            }
            cache.order.push(key);
            cache.targets.insert(key, target);
            false
        } else {
            let device = device?;
            // Evict *before* charging: an evicted target's refund may be
            // exactly what covers this allocation, and charging first
            // rejected draws the budget could have afforded after eviction.
            // FIFO/LRU to bound retained memory. Exempt only the
            // pre-created initial target under its adopted `(0, …)` key —
            // testing the *size* instead kept the adopted scene-size target
            // (renamed to a real colour key at the same size) exempt
            // forever — and skip targets already cleared (drawn with) this
            // frame, whose depth contents this frame still needs. Refund
            // each evicted target's bytes to the depth budget: the charge
            // at allocation was never returned, so the budget drained
            // monotonically even though settled memory was bounded.
            // Evict LRU until *both* the count bound and this charge fit
            // (or nothing evictable remains): bounding eviction by count
            // alone left a budget-tight cache holding stale targets whose
            // refunds would have covered the allocation, and the draw
            // skipped instead of allocating.
            let bytes = u64::from(size.0)
                .saturating_mul(u64::from(size.1))
                .saturating_mul(4);
            loop {
                let needs_count = cache.order.len() >= MAX_DEPTH_TARGETS;
                let needs_budget = self.depth_budget.try_borrow().is_ok_and(|b| *b < bytes);
                if !needs_count && !needs_budget {
                    break;
                }
                // Count-bound eviction never takes a target cleared this
                // frame: its depth contents are live for the rest of the
                // frame (evicting it would force a re-clear mid-frame and
                // lose the depth other draws already wrote). When every
                // other target was cleared this frame (or is exempt), stop
                // evicting and exceed MAX_DEPTH_TARGETS temporarily — the
                // count bound reasserts itself on a later allocation once
                // this frame's cleared set is stale. Budget pressure below
                // is unaffected (it already only evicts uncleared targets;
                // if none remain the charge check skips the draw).
                let exempt = |k: &DepthKey| {
                    *k == (0, self.initial_depth_size.0, self.initial_depth_size.1) || *k == key
                };
                let at = cache
                    .order
                    .iter()
                    .position(|k| !exempt(k) && !cache.cleared.contains(k));
                let Some(at) = at else {
                    break;
                };
                let evicted = cache.order.remove(at);
                let was_charged = cache.targets.remove(&evicted).is_some_and(|t| t.charged);
                cache.cleared.remove(&evicted);
                // Charged targets refund the budget and the live-charge
                // total — including the adopted pre-created target,
                // charged in the external accounting from creation, so
                // its eviction credits the renderer's FBO budget via
                // the `sync_model_depth_charges` delta instead of
                // stranding the charge while a replacement re-charges.
                let refund = if was_charged {
                    u64::from(evicted.1)
                        .saturating_mul(u64::from(evicted.2))
                        .saturating_mul(4)
                } else {
                    0
                };
                if let Ok(mut budget) = self.depth_budget.try_borrow_mut() {
                    *budget = budget.saturating_add(refund);
                }
                if let Ok(mut live) = self.depth_live_charges.try_borrow_mut() {
                    *live = live.saturating_sub(refund);
                }
            }
            // Charge before allocating: an extra depth target the budget
            // still cannot cover after eviction makes this draw skip
            // instead of allocating past the cap every frame.
            {
                let mut budget = self.depth_budget.try_borrow_mut().ok()?;
                if *budget < bytes {
                    return None;
                }
                *budget -= bytes;
            }
            if let Ok(mut live) = self.depth_live_charges.try_borrow_mut() {
                *live = live.saturating_add(bytes);
            }
            cache
                .targets
                .insert(key, Self::create_depth(device, size.0, size.1, true));
            cache.order.push(key);
            true
        };
        let first_this_frame = cache.cleared.insert(key);
        let view = cache.targets.get(&key).map(|t| {
            t.texture
                .create_view(&wgpu::TextureViewDescriptor::default())
        })?;
        Some((view, created || first_this_frame))
    }

    fn ensure_pipeline(&mut self, device: &wgpu::Device, key: PipelineKey) {
        if self.pipelines.contains_key(&key) {
            return;
        }
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("model3d_layout"),
            bind_group_layouts: &[&self.bgl],
            push_constant_ranges: &[],
        });
        let blend = match key.blend {
            ModelBlend::Opaque => None,
            ModelBlend::Alpha => Some(wgpu::BlendState::ALPHA_BLENDING),
            ModelBlend::Additive => Some(wgpu::BlendState {
                color: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::SrcAlpha,
                    dst_factor: wgpu::BlendFactor::One,
                    operation: wgpu::BlendOperation::Add,
                },
                alpha: wgpu::BlendComponent::OVER,
            }),
        };
        let attrs = [
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x3,
                offset: 0,
                shader_location: 0,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x3,
                offset: 12,
                shader_location: 1,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x2,
                offset: 24,
                shader_location: 2,
            },
        ];
        // The additive blend (`src*alpha + dst`) saturates nowhere in the
        // blend unit. *Every* model pipeline (opaque/alpha/additive) uses
        // the half-range (±32752) source-clamped variant, so every model
        // pre-blend contribution is ≤32752: replace writes store ≤32752
        // truly, and an additive draw over a ≤32752 destination sums to
        // ≤65504. The hardware additive RESULT is not fs-clamped (it is
        // computed after the fragment stage), so repeated additive model
        // draws accumulate past 32752 exactly like particle/composite
        // additive (see `scene_renderer::blend_bounded_wgsl`).
        // Tradeoff: HDR highlights above 32752 from model draws are
        // clipped at write time; a model additive over a destination
        // written by other pipelines can still saturate (residual risk).
        let variant = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("model3d_bounded"),
            source: wgpu::ShaderSource::Wgsl(
                SHADER
                    .replace(
                        "const TP_BLEND_SRC_MIN: f32 = -65504.0;",
                        "const TP_BLEND_SRC_MIN: f32 = -32752.0;",
                    )
                    .replace(
                        "const TP_BLEND_SRC_MAX: f32 = 65504.0;",
                        "const TP_BLEND_SRC_MAX: f32 = 32752.0;",
                    )
                    .into(),
            ),
        });
        let module = &variant;
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("model3d_pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<ModelVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &attrs,
                }],
            },
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: self.color_format,
                    blend,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                // Baseline (unmirrored model × capture): RH view space puts
                // front faces CCW in NDC (y-up), which the y-down framebuffer
                // reads as CW — so the unflipped pipeline is CW and a
                // mirrored transform flips it to CCW. (Previously the flip
                // keyed off the full MVP determinant, whose projection z-flip
                // made the baseline come out CW only by accident.)
                front_face: if key.flip_front_face {
                    wgpu::FrontFace::Ccw
                } else {
                    wgpu::FrontFace::Cw
                },
                cull_mode: match key.cull {
                    ModelCull::None => None,
                    ModelCull::Back => Some(wgpu::Face::Back),
                    ModelCull::Front => Some(wgpu::Face::Front),
                },
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: key.depth_write,
                depth_compare: if key.depth_test {
                    wgpu::CompareFunction::LessEqual
                } else {
                    wgpu::CompareFunction::Always
                },
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        self.pipelines.insert(key, pipeline);
    }

    /// Uploads `mesh` and builds the bind group. `diffuse`/`mask` are sampled in the shader.
    pub fn create_model(
        &mut self,
        device: &wgpu::Device,
        mesh: &StaticMdl,
        material: ModelMaterial,
        diffuse: &wgpu::TextureView,
        mask: &wgpu::TextureView,
    ) -> GpuModel {
        self.create_model_inner(device, None, mesh, material, diffuse, mask)
    }

    /// Like [`Self::create_model`], but the static vertex/index buffers are cached by
    /// `key` (the model path) and shared between layers of the same mesh — the caller
    /// charges `mesh_buffer_bytes` once per key. Each instance still gets its own
    /// uniform buffer and bind group (frames differ per layer).
    pub fn create_model_cached(
        &mut self,
        device: &wgpu::Device,
        key: &str,
        mesh: &StaticMdl,
        material: ModelMaterial,
        diffuse: &wgpu::TextureView,
        mask: &wgpu::TextureView,
    ) -> GpuModel {
        self.create_model_inner(device, Some(key), mesh, material, diffuse, mask)
    }

    /// Rebuilds `model`'s bind group against fresh diffuse/mask views
    /// (same layout, uniform buffer and sampler as at creation), used
    /// when a referenced layer output target was replaced on a live
    /// resize and the load-time views went stale.
    pub fn rebind_model(
        &self,
        device: &wgpu::Device,
        model: &mut GpuModel,
        diffuse: &wgpu::TextureView,
        mask: &wgpu::TextureView,
    ) {
        model.bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("model3d_bind_group_rebind"),
            layout: &self.bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: model.uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(diffuse),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(mask),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
    }

    fn create_model_inner(
        &mut self,
        device: &wgpu::Device,
        cache_key: Option<&str>,
        mesh: &StaticMdl,
        material: ModelMaterial,
        diffuse: &wgpu::TextureView,
        mask: &wgpu::TextureView,
    ) -> GpuModel {
        // Cache lookup FIRST (by model-path key): on a hit the
        // normalized vertex vector is never built — building it (one
        // allocation plus an f64 normalisation per vertex) before the
        // lookup charged that work to every repeated layer of an
        // already-cached mesh.
        let cached = cache_key.and_then(|k| {
            self.mesh_cache
                .try_borrow()
                .ok()
                .and_then(|c| c.get(k).cloned())
        });
        let (vertex_buffer, index_buffer, index_count) = match cached {
            Some((vb, ib, n)) => (vb, ib, n),
            None => {
                // Build (and f64-normalize) the vertex vector only on
                // a cache miss — see the lookup above.
                let finite3 = |a: [f32; 3], fallback: [f32; 3]| {
                    if a.iter().all(|x| x.is_finite()) {
                        a
                    } else {
                        fallback
                    }
                };
                let vertices: Vec<ModelVertex> = mesh
                    .vertices
                    .iter()
                    .map(|v| ModelVertex {
                        position: finite3(v.position, [0.0; 3]),
                        // Zero (or overflowing-length) normals normalise to NaN in the shader;
                        // replace them with the fallback, and unit-normalise the rest in f64.
                        normal: {
                            let n = finite3(v.normal, [0.0, 1.0, 0.0]);
                            let len = ((n[0] as f64).powi(2)
                                + (n[1] as f64).powi(2)
                                + (n[2] as f64).powi(2))
                            .sqrt();
                            if len > 0.0 && len.is_finite() {
                                [
                                    (n[0] as f64 / len) as f32,
                                    (n[1] as f64 / len) as f32,
                                    (n[2] as f64 / len) as f32,
                                ]
                            } else {
                                [0.0, 1.0, 0.0]
                            }
                        },
                        uv: if v.uv.iter().all(|x| x.is_finite()) {
                            v.uv
                        } else {
                            [0.0; 2]
                        },
                    })
                    .collect();
                let vb = std::sync::Arc::new(device.create_buffer_init(
                    &wgpu::util::BufferInitDescriptor {
                        label: Some("model3d_vertices"),
                        contents: bytemuck::cast_slice(&vertices),
                        usage: wgpu::BufferUsages::VERTEX,
                    },
                ));
                let ib = std::sync::Arc::new(device.create_buffer_init(
                    &wgpu::util::BufferInitDescriptor {
                        label: Some("model3d_indices"),
                        contents: bytemuck::cast_slice(&mesh.indices),
                        usage: wgpu::BufferUsages::INDEX,
                    },
                ));
                let n = mesh.indices.len() as u32;
                if let Some(k) = cache_key {
                    if let Ok(mut c) = self.mesh_cache.try_borrow_mut() {
                        c.insert(k.to_string(), (vb.clone(), ib.clone(), n));
                    }
                }
                (vb, ib, n)
            }
        };
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("model3d_uniform"),
            size: std::mem::size_of::<ModelUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("model3d_bind_group"),
            layout: &self.bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(diffuse),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(mask),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        self.ensure_pipeline(device, Self::key(&material));
        // Mirrored instances draw with the flipped front face (see
        // `draw_inner`); pipelines are created here because drawing borrows
        // `&self` and cannot create them.
        self.ensure_pipeline(device, Self::key_for(&material, true));
        GpuModel {
            vertex_buffer,
            index_buffer,
            index_count,
            uniform,
            bind_group,
            material,
            texture_sources: [None, None],
        }
    }

    fn key(m: &ModelMaterial) -> PipelineKey {
        Self::key_for(m, false)
    }

    fn key_for(m: &ModelMaterial, flip_front_face: bool) -> PipelineKey {
        PipelineKey {
            blend: m.blend,
            cull: m.cull,
            depth_test: m.depth_test,
            depth_write: m.depth_write,
            flip_front_face,
        }
    }

    /// Draws `model` into `color` (sized `color_size`, e.g. a group target),
    /// depth-testing against that size's cached depth buffer. This is the
    /// size-aware entry point; a single shared depth buffer for every colour
    /// view mismatches the attachment size whenever the view is not scene-sized.
    ///
    /// Deprecated: like [`Self::draw`], the depth cache is keyed by the view
    /// *wrapper's* address here, which is not the texture's identity. The
    /// scene renderer (the in-crate caller) routes through
    /// [`Self::draw_sized_with_color_identity`] with a stable per-texture
    /// identity; external callers must supply one there too.
    #[deprecated(
        note = "depth cache keyed by view-wrapper address; use draw_sized_with_color_identity with a stable per-texture identity"
    )]
    pub fn draw_sized(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        color: &wgpu::TextureView,
        color_size: (u32, u32),
        model: &GpuModel,
        frame: &ModelFrame,
    ) {
        // Legacy identity: the view wrapper's address. Callers recreating
        // views per draw should use `draw_sized_with_color_identity`.
        self.draw_sized_with_color_identity(
            device,
            queue,
            encoder,
            color,
            color_size,
            color as *const wgpu::TextureView as usize,
            model,
            frame,
        );
    }

    /// Like [`Self::draw_sized`], but the depth cache is keyed by
    /// `color_identity` — an identity for the colour *texture* (wgpu 23 has
    /// no `TextureView -> Texture` accessor, so the texture owner supplies
    /// a stable creation-time identity it stores beside the texture; the
    /// scene renderer assigns one per target at creation).
    /// Keying by the view wrapper instead missed on every recreated view of
    /// the same texture and reallocated its depth target each frame.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_sized_with_color_identity(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        color: &wgpu::TextureView,
        color_size: (u32, u32),
        color_identity: usize,
        model: &GpuModel,
        frame: &ModelFrame,
    ) {
        self.draw_inner(
            Some(device),
            queue,
            encoder,
            color,
            (color_size.0.max(1), color_size.1.max(1)),
            color_identity,
            model,
            frame,
        );
    }

    /// Draws `model` into `color` (the scene target), depth-testing against the
    /// shared buffer of [`Self::depth_size`]. For differently-sized targets use
    /// [`Self::draw_sized`].
    ///
    /// Deprecated: the depth cache is keyed by the view *wrapper's* address
    /// (wgpu 23 exposes no `TextureView -> Texture` accessor), which is not
    /// the texture's identity — recreated views of one texture miss the
    /// cache and reallocate depth every frame. Route through
    /// [`Self::draw_sized_with_color_identity`] with a stable per-texture
    /// identity supplied by the texture owner instead.
    #[deprecated(
        note = "depth cache keyed by view-wrapper address; use draw_sized_with_color_identity with a stable per-texture identity"
    )]
    pub fn draw(
        &self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        color: &wgpu::TextureView,
        model: &GpuModel,
        frame: &ModelFrame,
    ) {
        self.draw_inner(
            None,
            queue,
            encoder,
            color,
            self.initial_depth_size,
            color as *const wgpu::TextureView as usize,
            model,
            frame,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_inner(
        &self,
        device: Option<&wgpu::Device>,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        color: &wgpu::TextureView,
        color_size: (u32, u32),
        color_identity: usize,
        model: &GpuModel,
        frame: &ModelFrame,
    ) {
        let m = &model.material;
        let tint = Vec4::new(
            saturated_mul3(frame.tint.x, m.color.x, m.brightness),
            saturated_mul3(frame.tint.y, m.color.y, m.brightness),
            saturated_mul3(frame.tint.z, m.color.z, m.brightness),
            saturated_mul(frame.tint.w, m.alpha),
        );
        let uniforms = ModelUniforms {
            mvp: frame.mvp.to_cols_array_2d(),
            // The shader's `u.model` slot feeds only normals: upload the
            // inverse-transpose (correct under non-uniform scale).
            model: normal_matrix(frame.model).to_cols_array_2d(),
            tint: tint.to_array(),
            // Every HDR-bound vector saturated at upload (the emissive/light
            // fields were only saturated where their producers happened to
            // saturate; a hand-built material/frame could still push f32::MAX
            // products into the half-float target).
            emissive: [
                saturated_finite(m.emissive.x),
                saturated_finite(m.emissive.y),
                saturated_finite(m.emissive.z),
                f32::from(m.lit),
            ],
            // Saturated: an ambient sum that overflowed f32 at the caller (or was
            // handed in inf/NaN directly) must not upload a non-finite uniform.
            ambient: [
                saturated_finite(frame.ambient.x),
                saturated_finite(frame.ambient.y),
                saturated_finite(frame.ambient.z),
                0.0,
            ],
            light_dir: sane_light_dir(frame.light_dir).extend(0.0).to_array(),
            light_color: [
                saturated_finite(frame.light_color.x),
                saturated_finite(frame.light_color.y),
                saturated_finite(frame.light_color.z),
                0.0,
            ],
        };
        queue.write_buffer(&model.uniform, 0, bytemuck::bytes_of(&uniforms));
        // Mirroring is keyed to det(model) × det(view) × det2d(capture),
        // excluding the projection: the projection's upper-3×3 determinant
        // sign (the RH z-flip, or a far/near swap) says nothing about
        // framebuffer winding, while a mirrored model, view, or group
        // capture premultiply (folded into the MVP by the caller, carried
        // here as `frame.capture`) flips every face. The capture term is
        // the xy-affine 2D determinant (`capture_is_mirrored`): captures
        // zero their third row, so their 3D determinant is always zero.
        // Draw with the matching front-face pipeline variant (created in
        // `create_model_inner`).
        let mirrored = model_is_mirrored(&frame.model)
            ^ model_is_mirrored(&frame.view)
            ^ capture_is_mirrored(&frame.capture);
        let Some(pipeline) = self.pipelines.get(&Self::key_for(m, mirrored)) else {
            return;
        };
        // A model without indices has an empty index buffer, and slicing it panics.
        if model.index_count == 0 {
            return;
        }
        let Some((depth_view, clear_depth)) =
            self.depth_for(device, color, color_identity, color_size)
        else {
            return;
        };
        let depth_load = if clear_depth {
            wgpu::LoadOp::Clear(1.0)
        } else {
            wgpu::LoadOp::Load
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("scene_model3d"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: color,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: depth_load,
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &model.bind_group, &[]);
        pass.set_vertex_buffer(0, model.vertex_buffer.slice(..));
        pass.set_index_buffer(model.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..model.index_count, 0, 0..1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(src: &str) -> MaterialPassSpec {
        crate::scene_assets::MaterialFile::from_json_str(&format!(r#"{{"passes":[{src}]}}"#))
            .unwrap()
            .passes
            .remove(0)
    }

    #[test]
    fn material_from_pass_reads_constants_and_state() {
        let m = ModelMaterial::from_pass(&pass(
            r#"{
            "shader": "generic4", "blending": "translucent", "cullmode": "normal",
            "depthtest": "enabled", "depthwrite": "enabled", "combos": { "LIGHTING": 1 },
            "constantshadervalues": {
                "brightness": { "user": "b", "value": 3 },
                "color": "0.5 0.25 1.0",
                "emissivebrightness": 2,
                "emissivecolor": { "script": "x", "value": "1 0 0" }
            } }"#,
        ));
        assert!(m.lit && m.depth_test && m.depth_write);
        assert_eq!((m.blend, m.cull), (ModelBlend::Alpha, ModelCull::Back));
        assert_eq!(m.brightness, 3.0);
        assert_eq!(m.color, Vec3::new(0.5, 0.25, 1.0));
        assert_eq!(m.emissive, Vec3::new(2.0, 0.0, 0.0));
        let d = ModelMaterial::from_pass(&pass(r#"{ "shader": "generic4" }"#));
        assert!(!d.lit && !d.depth_test);
        assert_eq!(d.cull, ModelCull::None);
        assert_eq!(d.blend, ModelBlend::Alpha);
    }

    #[test]
    fn round40_material_floats_accept_array_bool_and_comma_spellings() {
        // (26) `floats()` delegates to the canonical
        // `scene_renderer::json_value_floats`: numeric arrays, booleans
        // and comma-separated strings all parse like the layer path.
        let m = ModelMaterial::from_pass(&pass(
            r#"{
            "shader": "generic4",
            "constantshadervalues": {
                "brightness": true,
                "color": [0.5, 0.25, 1.0],
                "emissivecolor": "1, 0, 0",
                "emissivebrightness": [2]
            } }"#,
        ));
        assert_eq!(m.brightness, 1.0);
        assert_eq!(m.color, Vec3::new(0.5, 0.25, 1.0));
        assert_eq!(m.emissive, Vec3::new(2.0, 0.0, 0.0));
        let m = ModelMaterial::from_pass(&pass(
            r#"{
            "shader": "generic4",
            "constantshadervalues": { "brightness": false, "color": "0.5,0.25,1.0" } }"#,
        ));
        assert_eq!(m.brightness, 0.0);
        assert_eq!(m.color, Vec3::new(0.5, 0.25, 1.0));
    }

    #[test]
    fn non_finite_material_constants_fall_back_to_defaults() {
        let m = ModelMaterial::from_pass(&pass(
            r#"{
            "shader": "generic4",
            "constantshadervalues": {
                "brightness": "inf",
                "color": "nan 0.25 1.0",
                "emissivebrightness": 2,
                "emissivecolor": "1 inf 0"
            } }"#,
        ));
        assert_eq!(m.brightness, 1.0);
        assert_eq!(m.color, Vec3::ONE);
        // The bad emissive colour falls back to white, scaled by the (finite) brightness.
        assert_eq!(m.emissive, Vec3::splat(2.0));
    }

    #[test]
    fn emissive_product_saturates_instead_of_overflowing() {
        let m = ModelMaterial::from_pass(&pass(
            r#"{
            "shader": "generic4",
            "constantshadervalues": {
                "emissivebrightness": 3e38,
                "emissivecolor": "3e38 1 -2"
            } }"#,
        ));
        assert!(m.emissive.is_finite(), "{}", m.emissive);
        assert_eq!(m.emissive.x, 65504.0);
    }

    #[test]
    fn material_state_strings_are_trimmed_and_case_folded() {
        let m = ModelMaterial::from_pass(&pass(
            r#"{
            "shader": "generic4", "blending": " Additive ", "cullmode": "FRONT",
            "depthtest": " Enabled ", "depthwrite": "ENABLED" }"#,
        ));
        assert_eq!((m.blend, m.cull), (ModelBlend::Additive, ModelCull::Front));
        assert!(m.depth_test && m.depth_write);
    }

    #[test]
    fn light_dir_is_normalized_with_a_default_fallback() {
        assert_eq!(sane_light_dir(Vec3::ZERO), DEFAULT_LIGHT_DIR);
        assert_eq!(
            sane_light_dir(Vec3::new(f32::NAN, 0.0, 0.0)),
            DEFAULT_LIGHT_DIR
        );
        assert_eq!(
            sane_light_dir(Vec3::new(f32::INFINITY, 1.0, 1.0)),
            DEFAULT_LIGHT_DIR
        );
        let n = sane_light_dir(Vec3::new(0.0, 3.0, 4.0));
        assert!((n.length() - 1.0).abs() < 1e-6, "{n}");
        assert_eq!(n, Vec3::new(0.0, 0.6, 0.8));
        // Huge finite components normalise in f64 without overflowing.
        let huge = sane_light_dir(Vec3::new(3e38, 0.0, 0.0));
        assert!(huge.is_finite() && (huge.x - 1.0).abs() < 1e-6, "{huge}");
    }

    #[test]
    fn perspective_projection_orders_depth_and_centres_target() {
        let proj = Mat4::perspective_rh(50f32.to_radians(), 16.0 / 9.0, 0.01, 10000.0);
        let view = Mat4::look_at_rh(Vec3::new(0.0, 0.0, 10.0), Vec3::ZERO, Vec3::Y);
        let vp = proj * view;
        let near = vp.project_point3(Vec3::new(0.0, 0.0, 5.0));
        let far = vp.project_point3(Vec3::new(0.0, 0.0, -5.0));
        assert!(near.x.abs() < 1e-5 && near.y.abs() < 1e-5);
        assert!((0.0..1.0).contains(&near.z) && near.z < far.z && far.z < 1.0);
        // Model scale/rotation/translation compose as T * R * S.
        let model = Mat4::from_scale_rotation_translation(
            Vec3::splat(2.0),
            glam::Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
            Vec3::new(1.0, 0.0, 0.0),
        );
        let p = model.transform_point3(Vec3::new(0.0, 0.0, 1.0));
        assert!((p - Vec3::new(3.0, 0.0, 0.0)).length() < 1e-5);
    }

    #[test]
    fn normal_matrix_is_inverse_transpose_and_mirror_detects() {
        // Non-uniform scale: the normal matrix inverts the scale per axis
        // (the plain model matrix would scale normals by (2, 1, 1)).
        let model = Mat4::from_scale(Vec3::new(2.0, 1.0, 4.0));
        let n = normal_matrix(model);
        assert_eq!(n.x_axis, Vec4::new(0.5, 0.0, 0.0, 0.0));
        assert_eq!(n.y_axis, Vec4::new(0.0, 1.0, 0.0, 0.0));
        assert_eq!(n.z_axis, Vec4::new(0.0, 0.0, 0.25, 0.0));
        assert_eq!(n.w_axis, Vec4::new(0.0, 0.0, 0.0, 1.0));
        assert!(!model_is_mirrored(&model));
        assert!(model_is_mirrored(&Mat4::from_scale(Vec3::new(
            -1.0, 1.0, 1.0
        ))));
        assert!(!model_is_mirrored(&Mat4::from_scale(Vec3::new(
            -1.0, -1.0, 1.0
        ))));
    }

    #[test]
    fn round14_normal_matrix_tiny_entries_rescale_and_depth_keys_distinct() {
        // Huge model scale: exact inverse-transpose entries are 1e-13,
        // below the shader-normalisation floor — the rescaled cofactor
        // path scales them back to unit magnitude (directions kept).
        let n = normal_matrix(Mat4::from_scale(Vec3::splat(1e13)));
        assert_eq!(n.x_axis, Vec4::new(1.0, 0.0, 0.0, 0.0));
        assert_eq!(n.y_axis, Vec4::new(0.0, 1.0, 0.0, 0.0));
        assert_eq!(n.z_axis, Vec4::new(0.0, 0.0, 1.0, 0.0));
        // Caller identities 0 and 1 are distinct keys, and neither is the
        // reserved initial-target key 0.
        let k0 = depth_cache_key(0, (64, 32));
        let k1 = depth_cache_key(1, (64, 32));
        assert_ne!(k0, k1);
        assert_ne!(k0, (0, 64, 32));
        assert_ne!(k1, (0, 64, 32));
        // Saturation corner: MAX-1 and MAX stay distinct (u128 head).
        assert_ne!(
            depth_cache_key(usize::MAX - 1, (64, 32)),
            depth_cache_key(usize::MAX, (64, 32))
        );
        assert_ne!(depth_cache_key(usize::MAX, (64, 32)), (0, 64, 32));
    }

    #[test]
    fn round15_normal_matrix_extreme_anisotropy_per_axis_rescale() {
        // Ratio 1e13 > 1e12: per-axis normalisation keeps each axis at
        // unit magnitude instead of leaving the x axis at 1e-13 under a
        // uniform rescale.
        let n = normal_matrix(Mat4::from_scale(Vec3::new(1e13, 1.0, 1.0)));
        assert_eq!(n.x_axis, Vec4::new(1.0, 0.0, 0.0, 0.0));
        assert_eq!(n.y_axis, Vec4::new(0.0, 1.0, 0.0, 0.0));
        assert_eq!(n.z_axis, Vec4::new(0.0, 0.0, 1.0, 0.0));
        // Moderate anisotropy stays exact (no rescale path): the inverse
        // axis scales are preserved as-is.
        let n = normal_matrix(Mat4::from_scale(Vec3::new(1e6, 1.0, 1.0)));
        assert!((n.x_axis.x - 1e-6).abs() < 1e-12, "{n:?}");
        assert_eq!(n.y_axis.y, 1.0);
    }

    #[test]
    fn round12_capture_mirroring_uses_xy_determinant() {
        // Composition captures zero the third row, so their 3D determinant
        // is always 0; the xy affine determinant carries the winding term.
        let capture =
            |x: Vec4, y: Vec4| Mat4::from_cols(x, y, Vec4::ZERO, Vec4::new(0.0, 0.0, 0.0, 1.0));
        assert!(capture_is_mirrored(&capture(
            Vec4::new(-1.0, 0.0, 0.0, 0.0),
            Vec4::new(0.0, 1.0, 0.0, 0.0),
        )));
        assert!(!capture_is_mirrored(&capture(
            Vec4::new(-1.0, 0.0, 0.0, 0.0),
            Vec4::new(0.0, -1.0, 0.0, 0.0),
        )));
        assert!(!capture_is_mirrored(&Mat4::IDENTITY));
        assert!(!capture_is_mirrored(&Mat4::from_scale(Vec3::new(
            2.0, 3.0, 1.0
        ))));
    }

    #[test]
    fn round35_material_const_lookup_is_deterministic_across_case_duplicates() {
        // Exact-case match wins over case variants.
        let m = ModelMaterial::from_pass(&pass(
            r#"{"shader":"s","constantshadervalues":{"COLOR":"not-a-number","Color":"0.5 0.25 1.0","color":"1 0 0"}}"#,
        ));
        assert_eq!(m.color, Vec3::new(1.0, 0.0, 0.0));
        // Without an exact match, candidates scan in sorted order and
        // an unparseable one does not shadow a valid later candidate.
        for _ in 0..8 {
            let m = ModelMaterial::from_pass(&pass(
                r#"{"shader":"s","constantshadervalues":{"COLOR":"not-a-number","Color":"0.5 0.25 1.0"}}"#,
            ));
            assert_eq!(m.color, Vec3::new(0.5, 0.25, 1.0));
        }
        // No parseable candidate: the default stands.
        let m = ModelMaterial::from_pass(&pass(
            r#"{"shader":"s","constantshadervalues":{"COLOR":"not-a-number"}}"#,
        ));
        assert_eq!(m.color, Vec3::ONE);
    }
}
