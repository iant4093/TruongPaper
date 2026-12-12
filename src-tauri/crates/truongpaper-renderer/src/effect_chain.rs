//! Multi-pass ping-pong FBO effect chain planner and bloom plan.
//!
//! [`EffectChainPlan::build`] turns a layer's `effects` into a device-free list of
//! [`EffectStep`]s that `scene_renderer::SceneRenderer` executes:
//! 1. `DrawBase { into: FboA }` renders the layer's base texture into ping-pong target A.
//! 2. For each visible effect and each effect pass: `command: "copy"` passes become
//!    [`EffectStep::Copy`]; material passes become [`EffectStep::Pass`]. A pass with a `target`
//!    draws into that named FBO without swapping; otherwise it draws into the other ping-pong
//!    buffer and the buffers swap.
//! 3. `Composite` draws the last ping-pong output into the scene with the layer's material
//!    blending.
//!
//! Texture slot rules: slot 0 defaults to the current ping-pong source; material textures,
//! then `ScenePassOverride.textures` (same pass index), then `pass.bind` override that.
//! `"previous"` names the current source, `_rt_FullFrameBuffer` the scene-wide full-frame copy,
//! names declared in `effect.fbos` the effect's own FBOs (scoped per effect), and anything else
//! a `materials/<name>.tex` asset. Combos: material combos overridden by the scene pass override.
//! Constants: material `constantshadervalues` overridden by the scene pass override, whose
//! user-bound values are resolved against the user properties.

use std::collections::{BTreeMap, HashMap};

use glam::Vec2;
use truongpaper_we_formats::{
    resolve_bound_bool, resolve_bound_value, SceneGeneral, ScenePassOverride, UserPropertyMap,
    WeVirtualFileSystem,
};

use crate::json::Value;
use crate::scene_assets::{
    material_texture_path, shader_stage_paths, EffectCondition, EffectFboSpec, EffectFile,
    MaterialFile, MaterialPassSpec,
};
use crate::scene_graph::SceneLayer;
use crate::shader_preprocessor::parse_uniform_comment_metadata;

/// `g_TextureN` samplers (N in 1..8) whose shader comment names a `default` texture and no
/// `combo`, read from the pass's vertex and fragment sources. Unreadable shaders yield none.
pub fn shader_default_textures(vfs: &WeVirtualFileSystem, shader: &str) -> Vec<(u32, String)> {
    let (vpath, fpath) = shader_stage_paths(shader);
    let source: String = [vpath, fpath]
        .iter()
        .filter_map(|p| vfs.read_string(p).ok())
        .collect::<Vec<_>>()
        .join("\n");
    default_textures_in_source(&source)
}

fn default_textures_in_source(source: &str) -> Vec<(u32, String)> {
    let mut out: Vec<(u32, String)> = Vec::new();
    for meta in parse_uniform_comment_metadata(source) {
        if meta.glsl_type != "sampler2D" || meta.combo.is_some() {
            continue;
        }
        let Some(slot) = meta
            .name
            .strip_prefix("g_Texture")
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|s| (1..8).contains(s))
        else {
            continue;
        };
        let Some(name) = meta
            .default
            .as_ref()
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        if !out.iter().any(|(s, _)| *s == slot) {
            out.push((slot, name.to_string()));
        }
    }
    out
}

/// Name of the scene-wide full-frame color copy.
pub const RT_FULL_FRAME_BUFFER: &str = "_rt_FullFrameBuffer";
/// Bind name for the current ping-pong source.
pub const RT_PREVIOUS: &str = "previous";
/// Bloom render targets (linux-wallpaperengine names).
pub const RT_4_FRAME_BUFFER: &str = "_rt_4FrameBuffer";
pub const RT_8_FRAME_BUFFER: &str = "_rt_8FrameBuffer";
pub const RT_BLOOM: &str = "_rt_Bloom";
/// The scene color target the layers are composited into.
pub const RT_SCENE: &str = "_rt_Scene";

pub const DEFAULT_BLOOM_STRENGTH: f32 = 2.0;
pub const DEFAULT_BLOOM_THRESHOLD: f32 = 0.65;
/// Most effects one layer may run (stock layers use a handful).
pub const MAX_EFFECTS_PER_LAYER: usize = 32;

/// Material `blending` modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BlendMode {
    #[default]
    Normal,
    Translucent,
    Additive,
    Multiply,
    Screen,
}

impl BlendMode {
    /// Parses a material `blending` string. Unknown values map to `Normal` with a warning;
    /// `""` and `"disabled"` map to `Normal` silently.
    pub fn parse(s: &str) -> Self {
        Self::try_parse(s).unwrap_or_else(|| {
            tracing::warn!("unknown material blending '{}', using normal", s.trim());
            BlendMode::Normal
        })
    }

    /// Like [`Self::parse`] but `None` for an unknown value (no fallback, no log).
    pub fn try_parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "normal" | "" | "disabled" => BlendMode::Normal,
            "translucent" => BlendMode::Translucent,
            "additive" => BlendMode::Additive,
            "multiply" => BlendMode::Multiply,
            "screen" => BlendMode::Screen,
            _ => return None,
        })
    }

    /// `None` = replace (no blending). Color and alpha use the same factors.
    pub fn to_wgpu_blend(self) -> Option<wgpu::BlendState> {
        use wgpu::BlendFactor as F;
        let comp = |src, dst| wgpu::BlendComponent {
            src_factor: src,
            dst_factor: dst,
            operation: wgpu::BlendOperation::Add,
        };
        let c = match self {
            BlendMode::Normal => return None,
            BlendMode::Translucent => comp(F::SrcAlpha, F::OneMinusSrcAlpha),
            BlendMode::Additive => comp(F::SrcAlpha, F::One),
            BlendMode::Multiply => comp(F::Dst, F::Zero),
            BlendMode::Screen => comp(F::One, F::OneMinusSrc),
        };
        Some(wgpu::BlendState { color: c, alpha: c })
    }
}

/// A render target referenced by the plan.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RenderTargetId {
    FboA,
    FboB,
    /// An FBO declared in `effects[effect].fbos`.
    Named {
        effect: usize,
        name: String,
    },
    /// `_rt_FullFrameBuffer`.
    FullFrame,
    /// Output of another image layer, sampled by composition effects.
    LayerOutput(i32),
    /// The scene color target.
    Scene,
}

impl RenderTargetId {
    fn other_ping_pong(&self) -> RenderTargetId {
        match self {
            RenderTargetId::FboA => RenderTargetId::FboB,
            _ => RenderTargetId::FboA,
        }
    }
}

/// What a texture slot samples.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextureBinding {
    Target(RenderTargetId),
    /// A `.tex` asset VFS path.
    Asset(String),
}

/// An FBO to allocate.
#[derive(Debug, Clone, PartialEq)]
pub struct FboDesc {
    pub id: RenderTargetId,
    pub width: u32,
    pub height: u32,
    pub format: wgpu::TextureFormat,
    /// Clear the target before a pass writes it (declared `clear`, default
    /// true); `false` preserves previous contents (accumulation buffers).
    pub clear: bool,
    /// Declared `[u0, v0, u1, v1]` sub-rectangle this target is sampled
    /// through, when declared.
    pub uvs: Option<[f32; 4]>,
    /// Declared `unique`: a per-layer-instance accumulation buffer, not a
    /// shared scratch target (plumbed from [`EffectFboSpec::unique`]).
    pub unique: bool,
    /// The declaring effect FBO spec for named FBOs (`None` for the
    /// ping-pong buffers, whose size is the layer size): retained so a
    /// live layer-size change can recompute this FBO's size exactly
    /// (`scale`/`fit`/explicit dims) instead of guessing from the
    /// baked size.
    pub spec: Option<EffectFboSpec>,
}

/// One material pass of an effect.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectPassPlan {
    pub effect_index: usize,
    pub pass_index: usize,
    pub effect_file: String,
    pub material_path: String,
    /// `material.passes[0]`.
    pub material: MaterialPassSpec,
    pub shader: String,
    pub blending: BlendMode,
    pub combos: HashMap<String, i32>,
    pub constants: HashMap<String, Value>,
    /// Texture slot -> binding.
    pub textures: BTreeMap<u32, TextureBinding>,
    pub target: RenderTargetId,
    /// `true` when the pass drew into the other ping-pong buffer and the buffers swapped.
    pub swaps: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EffectStep {
    DrawBase {
        into: RenderTargetId,
    },
    Pass(Box<EffectPassPlan>),
    Copy {
        source: RenderTargetId,
        target: RenderTargetId,
        /// Index of the effect this copy belongs to, so the renderer's
        /// failed-effect rewrite can clear it with the rest of that
        /// effect's steps instead of copying stale buffers.
        effect_index: usize,
        /// Whether this copy swaps the ping-pong current to `target`
        /// (the other ping-pong buffer): a failed effect's swapping
        /// copy must degrade to a passthrough copy into `target`, not
        /// to a no-op that leaves the new current buffer unwritten.
        swap: bool,
    },
    Composite {
        source: RenderTargetId,
        blending: BlendMode,
    },
}

/// Device-free effect chain for one layer.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectChainPlan {
    pub width: u32,
    pub height: u32,
    /// `FboA`, `FboB` (layer size, `Rgba8Unorm`).
    pub ping_pong: [FboDesc; 2],
    /// Named effect FBOs.
    pub fbos: Vec<FboDesc>,
    pub steps: Vec<EffectStep>,
    /// Any pass binds `_rt_FullFrameBuffer`.
    pub uses_full_frame_buffer: bool,
    pub warnings: Vec<String>,
    /// Short user-facing notes about skipped or guessed content (effect names, reasons).
    pub diagnostics: Vec<String>,
}

/// `'rgba8888'`/`'rgba_backbuffer'`/`''` -> `Rgba8Unorm`, `'r8'` -> `R8Unorm`,
/// `'rg88'` -> `Rg8Unorm`; unknown -> `Rgba8Unorm` with a warning.
pub fn fbo_texture_format(format: &str) -> wgpu::TextureFormat {
    match format.trim().to_ascii_lowercase().as_str() {
        "" | "rgba8888" | "rgba_backbuffer" => wgpu::TextureFormat::Rgba8Unorm,
        "rgba16161616f" => wgpu::TextureFormat::Rgba16Float,
        "r16f" => wgpu::TextureFormat::R16Float,
        "rg1616f" => wgpu::TextureFormat::Rg16Float,
        "r8" => wgpu::TextureFormat::R8Unorm,
        "rg88" => wgpu::TextureFormat::Rg8Unorm,
        other => {
            tracing::warn!("unknown fbo format '{other}', using rgba8888");
            wgpu::TextureFormat::Rgba8Unorm
        }
    }
}

/// `(size / scale).max(1)` per axis; `scale` 0 is treated as 1.
pub fn fbo_size(layer_w: u32, layer_h: u32, scale: u32) -> (u32, u32) {
    let s = scale.max(1);
    ((layer_w / s).max(1), (layer_h / s).max(1))
}

/// Size of one declared effect FBO: an explicit `width`/`height` wins per
/// axis, else a `fit` longest-side cap scales the layer size, else the
/// `scale` divisor applies.
pub fn fbo_size_for_spec(layer_w: u32, layer_h: u32, spec: &EffectFboSpec) -> (u32, u32) {
    let (mut w, mut h) = if spec.fit > 0 {
        let max_dim = layer_w.max(layer_h).max(1) as f64;
        // `fit` is a longest-side *cap*: scale down only when the layer
        // exceeds it, never upscale a smaller layer to reach it.
        let k = (spec.fit as f64 / max_dim).min(1.0);
        (
            ((layer_w as f64 * k).round() as u32).max(1),
            ((layer_h as f64 * k).round() as u32).max(1),
        )
    } else {
        fbo_size(layer_w, layer_h, spec.scale)
    };
    if let Some(ew) = spec.width {
        w = ew;
    }
    if let Some(eh) = spec.height {
        h = eh;
    }
    (w.max(1), h.max(1))
}

/// Numeric value of a condition variable: the combo map first, then the
/// user properties (number/bool/numeric-string, a `{"value": …}` wrapper
/// unwrapped); a missing variable reads as combo 0.
fn condition_actual(
    name: &str,
    combos: &HashMap<String, i32>,
    user_props: &UserPropertyMap,
) -> f64 {
    if let Some(v) = combos.get(name) {
        return f64::from(*v);
    }
    let Some(raw) = user_props.get(name) else {
        return 0.0;
    };
    fn num(v: &serde_json::Value) -> Option<f64> {
        match v {
            serde_json::Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
            serde_json::Value::Bool(b) => Some(f64::from(*b)),
            serde_json::Value::String(s) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()),
            serde_json::Value::Object(o) => o.get("value").and_then(num),
            _ => None,
        }
    }
    num(raw).unwrap_or(0.0)
}

/// Whether every condition holds against `combos` (then user properties).
/// An empty condition list always holds.
pub fn conditions_met(
    conditions: &[EffectCondition],
    combos: &HashMap<String, i32>,
    user_props: &UserPropertyMap,
) -> bool {
    conditions
        .iter()
        .all(|c| c.matches(condition_actual(&c.name, combos, user_props)))
}

/// Layer id of a `_rt_imageLayerComposite_<id>_a`/`_b` name, when it parses.
fn composite_layer_id(name: &str) -> Option<i32> {
    name.strip_prefix("_rt_imageLayerComposite_")
        .and_then(|n| n.strip_suffix("_a").or_else(|| n.strip_suffix("_b")))
        .and_then(|id| id.parse().ok())
}

fn size_px(v: f32) -> u32 {
    if v.is_finite() && v >= 1.0 {
        v.round().min(16384.0) as u32
    } else {
        1
    }
}

/// Converts a resolved user-bound value (we-formats `serde_json::Value`) into [`Value`] through
/// its JSON text.
fn to_local_value(json_text: &str) -> Value {
    Value::parse(json_text).unwrap_or(Value::String(json_text.to_string()))
}

struct Resolver<'a> {
    /// Id of the layer being planned; its own `_rt_imageLayerComposite_<id>_*` is the chain's
    /// current source, not an earlier layer's finished image.
    own_layer: Option<i32>,
    effect_index: usize,
    fbos: &'a [EffectFboSpec],
    /// Every FBO the effect *declares*, including combo-gated-out ones the
    /// resolver must not resolve to: an exact declared-name match wins over
    /// the unique-spelling mapping (see `unique_fbo_name`), and naming a
    /// gated-out FBO in a texture slot rolls the effect back instead of
    /// falling through to an asset load.
    declared_fbos: &'a [EffectFboSpec],
    /// Unknown `_rt_*` names by texture slot (guessing them would corrupt the chain).
    /// Keyed by slot so a later overwrite of the same slot with a known texture clears
    /// the stale unknown entry instead of rolling back the whole effect.
    unknown_targets: std::cell::RefCell<std::collections::HashMap<u32, String>>,
}

impl Resolver<'_> {
    /// Resolves a target/source/bind name. `None` for unknown names.
    fn target(&self, name: &str, current: &RenderTargetId) -> Option<RenderTargetId> {
        let n = name.trim();
        if n.is_empty() || n.eq_ignore_ascii_case(RT_PREVIOUS) {
            return Some(current.clone());
        }
        // Composite and unique-FBO spellings resolve exactly like in
        // `texture()`: a copy/explicit pass target written as
        // `_rt_imageLayerComposite_<id>_a` or `<fbo>_<kind>_<id>` must not
        // read as an unknown target and roll back the whole effect.
        if let Some(id) = composite_layer_id(n) {
            return Some(if self.own_layer == Some(id) {
                current.clone()
            } else {
                RenderTargetId::LayerOutput(id)
            });
        }
        let mapped = self.unique_fbo_name(n).unwrap_or(n);
        if n == RT_FULL_FRAME_BUFFER {
            Some(RenderTargetId::FullFrame)
        } else if self.fbos.iter().any(|f| f.name.trim() == mapped) {
            Some(RenderTargetId::Named {
                effect: self.effect_index,
                name: mapped.to_string(),
            })
        } else {
            None
        }
    }

    /// Resolves a *write* target (explicit pass/copy `target`), with the
    /// read/write asymmetry `target` alone cannot express: a write to
    /// another layer's composite output (`_rt_imageLayerComposite_<id>_*`
    /// for a different layer) or to the scene-wide `_rt_FullFrameBuffer`
    /// must never land there — it would corrupt the other layer's finished
    /// image (or the shared full-frame copy every later pass samples).
    /// Reads (`texture()`, copy sources) resolve those names normally.
    ///
    /// `Some(Some(id))` = write to `id`; `Some(None)` = ping-pong fallback
    /// (the caller draws into the other ping-pong buffer and swaps, as for
    /// an omitted target); `None` = unknown name (caller rolls back).
    fn target_for_write(
        &self,
        name: &str,
        current: &RenderTargetId,
    ) -> Option<Option<RenderTargetId>> {
        let n = name.trim();
        if n.is_empty() || n.eq_ignore_ascii_case(RT_PREVIOUS) {
            return Some(Some(current.clone()));
        }
        if composite_layer_id(n).is_some() || n == RT_FULL_FRAME_BUFFER {
            return Some(None);
        }
        self.target(n, current).map(Some)
    }

    /// The editor writes a `unique` effect FBO bound in a pass override as
    /// `<fbo>_<layer kind>_<id>` (`_rt_FullCompoBuffer1_fullscreen_90` for motionblur's
    /// persistent accumulation buffer); map it back to the effect's own FBO.
    ///
    /// Exact match wins first: a declared FBO literally named
    /// `<base>_<kind>_<id>` must resolve to itself, never to `<base>`. And
    /// the mapping only applies when the base FBO actually declares
    /// `unique` — a non-unique FBO spelled `<base>_<kind>_<id>` is an
    /// unknown target (or an exact name), not an alias of `<base>`.
    fn unique_fbo_name<'n>(&self, name: &'n str) -> Option<&'n str> {
        let trimmed = name.trim();
        // Exact-match consults *declared* FBOs, not only the active subset:
        // a gated-out FBO literally named `<base>_<kind>_<id>` must resolve
        // to itself (and then fail as gated/unknown), never alias to an
        // active `<base>` unique FBO.
        if self.declared_fbos.iter().any(|f| f.name.trim() == trimmed)
            || self.fbos.iter().any(|f| f.name.trim() == trimmed)
        {
            return None;
        }
        let (rest, id) = trimmed.rsplit_once('_')?;
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (fbo, _kind) = rest.rsplit_once('_')?;
        self.fbos
            .iter()
            .any(|f| f.unique && f.name.trim() == fbo)
            .then_some(fbo)
    }

    /// Whether `name` spells an FBO this effect declares but combo-gated
    /// out (exact declared name, or the unique `<base>_<kind>_<id>`
    /// spelling of a declared `unique` FBO). Such a name reaching
    /// `texture()` unresolved is a gated target, not an asset: the caller
    /// rolls the effect back like any unknown `_rt_` target. (An *active*
    /// declared FBO never reaches here — `target()` resolves it first.)
    fn is_gated_declared_fbo(&self, name: &str) -> bool {
        let n = name.trim();
        if self.declared_fbos.iter().any(|f| f.name.trim() == n) {
            return true;
        }
        if let Some((rest, id)) = n.rsplit_once('_') {
            if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                if let Some((base, _kind)) = rest.rsplit_once('_') {
                    return self
                        .declared_fbos
                        .iter()
                        .any(|f| f.unique && f.name.trim() == base.trim());
                }
            }
        }
        false
    }

    fn texture(&self, name: &str, current: &RenderTargetId, slot: u32) -> TextureBinding {
        // `target()` trims internally, but the `_rt_` checks below read the raw
        // name: a spaced `" _rt_Foo "` fell through to the asset path instead of
        // the unknown-target rollback. Trim once up front.
        let name = name.trim();
        // Another layer's composite: WE ping-pongs `_a`/`_b`; both mean its finished image.
        if let Some(id) = composite_layer_id(name) {
            self.unknown_targets.borrow_mut().remove(&slot);
            if self.own_layer == Some(id) {
                return TextureBinding::Target(current.clone());
            }
            return TextureBinding::Target(RenderTargetId::LayerOutput(id));
        }
        let name = self.unique_fbo_name(name).unwrap_or(name);
        match self.target(name, current) {
            Some(t) => {
                self.unknown_targets.borrow_mut().remove(&slot);
                TextureBinding::Target(t)
            }
            None if name.starts_with("_rt_") || self.is_gated_declared_fbo(name) => {
                tracing::warn!("unknown render target '{name}', binding the current source");
                self.unknown_targets
                    .borrow_mut()
                    .insert(slot, name.to_string());
                TextureBinding::Target(current.clone())
            }
            None => {
                self.unknown_targets.borrow_mut().remove(&slot);
                TextureBinding::Asset(material_texture_path(name))
            }
        }
    }
}

impl EffectChainPlan {
    /// Plans the effect chain for `layer`. Missing effect/material files are recorded in
    /// `warnings` and skipped.
    pub fn build(
        vfs: &WeVirtualFileSystem,
        layer: &SceneLayer,
        user_props: &UserPropertyMap,
    ) -> EffectChainPlan {
        let width = size_px(layer.transform.size.x);
        let height = size_px(layer.transform.size.y);
        let rgba = wgpu::TextureFormat::Rgba8Unorm;
        let mut plan = EffectChainPlan {
            width,
            height,
            ping_pong: [
                FboDesc {
                    id: RenderTargetId::FboA,
                    width,
                    height,
                    format: rgba,
                    clear: true,
                    uvs: None,
                    unique: false,
                    spec: None,
                },
                FboDesc {
                    id: RenderTargetId::FboB,
                    width,
                    height,
                    format: rgba,
                    clear: true,
                    uvs: None,
                    unique: false,
                    spec: None,
                },
            ],
            fbos: Vec::new(),
            steps: vec![EffectStep::DrawBase {
                into: RenderTargetId::FboA,
            }],
            uses_full_frame_buffer: false,
            warnings: Vec::new(),
            diagnostics: Vec::new(),
        };
        let mut current = RenderTargetId::FboA;
        // Last ping-pong buffer actually written (DrawBase wrote FboA): a
        // bare `swap` pass toggles `current` without writing, so at the end
        // of the chain `current` can point at a buffer no pass ever wrote.
        // Restored before Composite when no later ping-pong-writing pass in
        // any successor effect overwrote it (see the Composite push below).
        let mut last_written_pingpong = RenderTargetId::FboA;
        // Only effects that are visible and actually load count against the cap:
        // an invisible or broken effect must not starve a later runnable one.
        let mut runnable_effects = 0usize;

        for (effect_index, effect_ref) in layer.effects.iter().enumerate() {
            if !resolve_bound_bool(&effect_ref.visible, user_props) {
                continue;
            }
            let effect = match vfs
                .read_string(&effect_ref.file)
                .map_err(|e| e.to_string())
                .and_then(|s| EffectFile::from_json_str(&s).map_err(|e| e.to_string()))
            {
                Ok(e) => e,
                Err(e) => {
                    plan.warn(format!("effect {} skipped: {e}", effect_ref.file));
                    plan.diagnostics.push(format!(
                        "Effect {} skipped: file missing or invalid",
                        short_name(&effect_ref.file)
                    ));
                    continue;
                }
            };
            if runnable_effects >= MAX_EFFECTS_PER_LAYER {
                plan.warn(format!(
                    "layer {}: effects past the first {MAX_EFFECTS_PER_LAYER} skipped",
                    layer.key()
                ));
                plan.diagnostics.push(format!(
                    "Layer '{}': effects past the first {MAX_EFFECTS_PER_LAYER} skipped",
                    layer.key()
                ));
                break;
            }
            runnable_effects += 1;
            // Pre-effect FBO count for the rollback below: dedupe can push
            // fewer descriptors than the effect declares, so the rollback
            // length cannot be derived from `effect.fbos.len()` any more.
            let fbos_before = plan.fbos.len();
            // FBO conditions gate allocation, evaluated against the merged
            // combos of *their own referencing pass* (material combos merged
            // with that pass's scene override, then user properties) — not
            // the union over every pass, whose last-wins flattening let a
            // later pass's override silently kill an FBO an earlier pass
            // (with different combos) needs. An FBO is allocated when any
            // referencing pass's context satisfies its conditions; with no
            // referencing pass field at all, fall back to the union context.
            // A gated-out target is not declared to the resolver either, so
            // a pass that still names it rolls back like any unknown target.
            let effect_combo_ctx: HashMap<String, i32> = effect_ref
                .passes
                .iter()
                .flat_map(|p| p.combos.iter().map(|(k, v)| (k.clone(), *v)))
                .collect();
            // Command passes without a scene override evaluate their
            // conditions against the empty combo map in execution
            // (`command_combos` below) — never material combos.
            let empty_combos: HashMap<String, i32> = HashMap::new();
            // Per-effect caches for the FBO-activity scan below: with up
            // to 32 FBOs × 64 passes, re-reading and re-parsing each
            // pass's material and both its shader stages per (FBO × pass)
            // pair cost thousands of VFS reads per effect plan. Each
            // pass's material parses once, and each shader's default
            // textures are read once, for the whole scan.
            let mut material_cache: HashMap<usize, Option<MaterialPassSpec>> = HashMap::new();
            let mut shader_defaults_cache: HashMap<String, Vec<(u32, String)>> = HashMap::new();
            let mut fbo_active = |fbo: &EffectFboSpec| -> bool {
                if fbo.conditions.is_empty() {
                    return true;
                }
                let name = fbo.name.trim();
                let references = |raw: &str| -> bool {
                    let n = raw.trim();
                    if n == name {
                        return true;
                    }
                    // `unique` spelling `<name>_<kind>_<id>` (see `Resolver`):
                    // only a declared `unique` FBO aliases this way (the
                    // resolver's `unique_fbo_name` checks the flag too);
                    // a non-unique FBO spelled alike activated in the
                    // wrong context, defeating its conditions.
                    match n.rsplit_once('_') {
                        Some((rest, id))
                            if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) =>
                        {
                            fbo.unique
                                && rest
                                    .rsplit_once('_')
                                    .is_some_and(|(base, _)| base.trim() == name)
                        }
                        _ => false,
                    }
                };
                let mut any_ref = false;
                let mut any_dead_ref = false;
                // Any raw mention (including discarded/overwritten
                // ones): suppresses the union-context fallback below,
                // which exists only for FBOs no pass field names at all.
                let mut any_mention = false;
                for (pass_index, pass) in effect.passes.iter().enumerate() {
                    let over = effect_ref.passes.get(pass_index);
                    // The pass's material (first pass) is loaded once here:
                    // its texture list and shader-default textures are
                    // `texture()` bindings just like `bind` — an FBO named
                    // only there (or only in the scene override's texture
                    // list) is referenced by this pass, and this pass's
                    // merged combo context decides its conditions. Missing
                    // any of those sources let the union-context fallback
                    // (or a gated-out allocation) judge an FBO this pass
                    // actually samples.
                    let material_first: Option<MaterialPassSpec> =
                        match material_cache.get(&pass_index) {
                            Some(cached) => cached.clone(),
                            None => {
                                let loaded: Option<MaterialPassSpec> = pass
                                    .material
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|m| !m.is_empty())
                                    .and_then(|material_path| {
                                        vfs.read_string(material_path)
                                            .map_err(|e| e.to_string())
                                            .and_then(|s| {
                                                MaterialFile::from_json_str(&s)
                                                    .map_err(|e| e.to_string())
                                            })
                                            .ok()
                                    })
                                    .and_then(|material| material.passes.into_iter().next());
                                material_cache.insert(pass_index, loaded.clone());
                                loaded
                            }
                        };
                    let is_command = pass.command.as_deref().is_some_and(|c| {
                        let c = c.trim();
                        c.eq_ignore_ascii_case("copy") || c.eq_ignore_ascii_case("swap")
                    });
                    if !is_command && material_first.is_none() {
                        // Never executes (the execution loop warns and
                        // skips a pass whose material is missing, empty
                        // or pass-less): its target/bind/override refs
                        // must not activate a gated FBO — the live pass
                        // sampling it would read a stale cleared target
                        // instead of rolling back. Command passes have no
                        // material by design and do execute.
                        let dead_ref = pass.target.as_deref().is_some_and(|s| references(s))
                            || pass.source.as_deref().is_some_and(|s| references(s))
                            || pass.bind.iter().any(|b| references(&b.name))
                            || over.is_some_and(|o| {
                                o.textures.iter().flatten().any(|s| references(s))
                            });
                        any_dead_ref |= dead_ref;
                        continue;
                    }
                    let merged = match &material_first {
                        Some(first) => merge_combos(&first.combos, over),
                        None => over.map(|o| o.combos.clone()).unwrap_or_default(),
                    };
                    // Only references from passes that actually execute
                    // count: a pass whose own conditions fail in its
                    // execution context (merged material+override combos
                    // for material passes, override combos for command
                    // passes — mirroring the execution gates below) never
                    // samples/writes this FBO, and neither do its binds
                    // whose bind conditions fail. Counting them let a
                    // gated-out pass's context activate an FBO its own
                    // conditions deny in the active pass's context,
                    // silently replacing the rollback with a stale read.
                    let pass_ctx: &HashMap<String, i32> = if is_command {
                        // Execution gates copy/swap on override combos
                        // only (empty without an override): evaluating
                        // the FBO's conditions against material-merged
                        // combos judged gated copies inactive and
                        // rolled back the whole effect.
                        over.map(|o| &o.combos).unwrap_or(&empty_combos)
                    } else {
                        &merged
                    };
                    let pass_active = conditions_met(&pass.conditions, pass_ctx, user_props);
                    let command_kind = pass.command.as_deref().map(|c| c.trim());
                    let is_copy = command_kind.is_some_and(|c| c.eq_ignore_ascii_case("copy"));
                    let is_swap = command_kind.is_some_and(|c| c.eq_ignore_ascii_case("swap"));
                    // Raw-mention suppression of the union fallback is
                    // NOT gated on this pass being active: a discarded
                    // mention (material slot 0, override slot >= 8, an
                    // overwritten slot, an occupied default) in an
                    // inactive pass must still keep the fallback from
                    // allocating the FBO in the union context. For
                    // command passes only the fields execution reads
                    // (copy target/source) count as mentions — their
                    // binds/material/defaults/override textures are
                    // discarded wholesale.
                    let mention = if is_command {
                        (!is_swap && pass.target.as_deref().is_some_and(|s| references(s)))
                            || (is_copy && pass.source.as_deref().is_some_and(|s| references(s)))
                    } else {
                        let defaults_mention = material_first.as_ref().is_some_and(|first| {
                            let defaults = shader_defaults_cache
                                .entry(first.shader.clone())
                                .or_insert_with(|| shader_default_textures(vfs, &first.shader));
                            defaults.iter().any(|(_, s)| references(s))
                        });
                        pass.target.as_deref().is_some_and(|s| references(s))
                            || pass.source.as_deref().is_some_and(|s| references(s))
                            || pass.bind.iter().any(|b| references(&b.name))
                            || over
                                .is_some_and(|o| o.textures.iter().flatten().any(|s| references(s)))
                            || material_first.as_ref().is_some_and(|first| {
                                first.textures.iter().flatten().any(|s| references(s))
                            })
                            || defaults_mention
                    };
                    if mention {
                        any_mention = true;
                    }
                    // Only *effective* slot assignments count, mirroring
                    // the execution resolver's final per-slot state
                    // (last-wins): material slot 0 is discarded for the
                    // current target, scene-override slots past 8 are
                    // capped away, binds overwrite material/override
                    // slots, and shader defaults only fill slots still
                    // empty. Counting discarded/overwritten mentions
                    // activated gated FBOs whose live pass never samples
                    // them (stale cleared target instead of rollback).
                    let mut effective_slots: std::collections::HashMap<u32, String> =
                        std::collections::HashMap::new();
                    // Command passes (copy/swap) execute without a
                    // material: their texture/bind/default slots are
                    // discarded wholesale by the execution loop, so no
                    // slot reference may activate an FBO from them.
                    if !is_command {
                        if let Some(first) = &material_first {
                            for (slot, name) in first.textures.iter().enumerate().skip(1) {
                                if let Some(name) = name.as_deref().filter(|n| !n.trim().is_empty())
                                {
                                    effective_slots.insert(slot as u32, name.to_string());
                                }
                            }
                            if let Some(over) = over {
                                for (slot, name) in over.textures.iter().enumerate().take(8) {
                                    if let Some(name) =
                                        name.as_deref().filter(|n| !n.trim().is_empty())
                                    {
                                        effective_slots.insert(slot as u32, name.to_string());
                                    }
                                }
                            }
                            for bind in &pass.bind {
                                if bind.name.trim().is_empty() {
                                    continue;
                                }
                                if !conditions_met(&bind.conditions, pass_ctx, user_props) {
                                    continue;
                                }
                                effective_slots.insert(bind.index as u32, bind.name.clone());
                            }
                            let defaults = shader_defaults_cache
                                .entry(first.shader.clone())
                                .or_insert_with(|| shader_default_textures(vfs, &first.shader))
                                .clone();
                            for (slot, name) in defaults {
                                // Slot 0 is pre-filled with the current
                                // target in execution (`textures[0] =
                                // current` before any defaults), so a
                                // shader-default slot 0 never samples:
                                // counting it here activated gated FBOs
                                // no live pass ever reads.
                                if slot == 0 {
                                    continue;
                                }
                                effective_slots.entry(slot).or_insert(name);
                            }
                        }
                    }
                    let slot_ref = !is_command && effective_slots.values().any(|s| references(s));
                    // `source` is only read by copy commands (a material
                    // pass's source field is discarded, as is a swap's
                    // target/source); `target` is the write target for
                    // material/copy passes.
                    let target_ref =
                        !is_swap && pass.target.as_deref().is_some_and(|s| references(s));
                    let source_ref =
                        is_copy && pass.source.as_deref().is_some_and(|s| references(s));
                    let referenced = pass_active && (target_ref || source_ref || slot_ref);
                    if !referenced {
                        continue;
                    }
                    any_ref = true;
                    // The FBO's own conditions evaluate in this pass's
                    // execution context (`pass_ctx`): override combos
                    // for command passes, merged combos for material
                    // passes. The merged context for a copy targeting a
                    // gated FBO let material combos deny an FBO the
                    // override context activates — the copy then hit an
                    // unallocated target and rolled back the whole effect.
                    if conditions_met(&fbo.conditions, pass_ctx, user_props) {
                        return true;
                    }
                }
                !any_ref
                    && !any_dead_ref
                    && !any_mention
                    && conditions_met(&fbo.conditions, &effect_combo_ctx, user_props)
            };
            let active_fbos: Vec<EffectFboSpec> = effect
                .fbos
                .iter()
                .filter(|f| fbo_active(f))
                .cloned()
                .collect();
            for fbo in &active_fbos {
                let (w, h) = fbo_size_for_spec(width, height, fbo);
                // Trimmed at declaration (parser) and here, so the id
                // matches the trimmed name `Resolver::target` builds.
                let id = RenderTargetId::Named {
                    effect: effect_index,
                    name: fbo.name.trim().to_string(),
                };
                // Duplicate trimmed names within one effect collapse to a
                // single descriptor (one per Named id): pushing both would
                // allocate the same target twice under one key.
                if plan.fbos.iter().any(|f| f.id == id) {
                    continue;
                }
                // Unknown formats fall back to rgba8888 in
                // `fbo_texture_format` (with only a log line there):
                // record the guess in the plan's warnings like every
                // other skipped/guessed piece of content.
                let fmt_norm = fbo.format.trim().to_ascii_lowercase();
                if !matches!(
                    fmt_norm.as_str(),
                    "" | "rgba8888"
                        | "rgba_backbuffer"
                        | "rgba16161616f"
                        | "r16f"
                        | "rg1616f"
                        | "r8"
                        | "rg88"
                ) {
                    plan.warn(format!(
                        "unknown fbo format '{}', using rgba8888",
                        fbo.format.trim()
                    ));
                }
                plan.fbos.push(FboDesc {
                    id,
                    width: w,
                    height: h,
                    format: fbo_texture_format(&fbo.format),
                    clear: fbo.clear,
                    uvs: fbo.uvs,
                    unique: fbo.unique,
                    spec: Some(fbo.clone()),
                });
            }
            let resolver = Resolver {
                own_layer: layer.id,
                effect_index,
                fbos: &active_fbos,
                declared_fbos: &effect.fbos,
                unknown_targets: Default::default(),
            };
            // Rolled back when the effect needs a render target we cannot identify.
            // Diagnostics/warnings recorded for the rolled-back effect go with it.
            let rollback = (
                plan.steps.len(),
                current.clone(),
                plan.uses_full_frame_buffer,
                fbos_before,
                plan.diagnostics.len(),
                plan.warnings.len(),
                last_written_pingpong.clone(),
            );
            let mut bad_target: Option<String> = None;

            for (pass_index, pass) in effect.passes.iter().enumerate() {
                let over = effect_ref.passes.get(pass_index);
                // Command passes (copy/swap) have no material combos: their
                // conditions evaluate against the pass override combos.
                let empty_combos: HashMap<String, i32> = HashMap::new();
                let command_combos = over.map(|o| &o.combos).unwrap_or(&empty_combos);
                let pass_conditions_met =
                    conditions_met(&pass.conditions, command_combos, user_props);
                if pass
                    .command
                    .as_deref()
                    .is_some_and(|c| c.trim().eq_ignore_ascii_case("swap"))
                {
                    // `swap` exchanges the ping-pong buffers: the current
                    // source becomes the other buffer, no draw happens.
                    if pass_conditions_met
                        && matches!(current, RenderTargetId::FboA | RenderTargetId::FboB)
                    {
                        current = current.other_ping_pong();
                    }
                    continue;
                }
                if pass
                    .command
                    .as_deref()
                    .is_some_and(|c| c.trim().eq_ignore_ascii_case("copy"))
                {
                    if !pass_conditions_met {
                        continue;
                    }
                    // An unknown source is as fatal as an unknown target: silently copying
                    // the current buffer instead would corrupt the chain.
                    let source = match pass.source.as_deref().filter(|s| !s.trim().is_empty()) {
                        Some(s) => match resolver.target(s, &current) {
                            Some(id) => id,
                            None => {
                                bad_target = Some(s.to_string());
                                break;
                            }
                        },
                        None => current.clone(),
                    };
                    // An empty/whitespace copy target is an *omitted* target
                    // (the ping-pong swap below), not `resolver.target`'s
                    // empty-means-current: filter it out up front so the
                    // match falls through to the swap like a material pass.
                    let copy_target = pass.target.as_deref().filter(|t| !t.trim().is_empty());
                    // A copy onto its own source (`previous`→`previous`,
                    // `_rt_FullFrameBuffer`→itself) is a no-op in WE —
                    // checked on the *read* resolution before write
                    // fallback, so the self-copy stays a no-op instead of
                    // becoming a ping-pong copy.
                    if let Some(t) = copy_target {
                        if resolver.target(t, &current).as_ref() == Some(&source) {
                            continue;
                        }
                    }
                    // Write-resolution (`target_for_write`): a composite /
                    // full-frame copy target falls back to the ping-pong
                    // swap instead of overwriting that target; an unknown
                    // target still rolls the effect back.
                    let (target, swaps) = match copy_target {
                        Some(t) => match resolver.target_for_write(t, &current) {
                            Some(Some(id)) => (id, false),
                            Some(None) => (current.other_ping_pong(), true),
                            None => {
                                bad_target = Some(t.to_string());
                                break;
                            }
                        },
                        None => (current.other_ping_pong(), true),
                    };
                    // Copying a target onto itself is a no-op in WE; executing it would
                    // clear the target and then sample it back (feedback).
                    if target == source {
                        continue;
                    }
                    if source == RenderTargetId::FullFrame || target == RenderTargetId::FullFrame {
                        plan.uses_full_frame_buffer = true;
                    }
                    plan.steps.push(EffectStep::Copy {
                        source,
                        target: target.clone(),
                        effect_index,
                        swap: swaps,
                    });
                    if swaps {
                        current = target.clone();
                    }
                    // A non-swapping copy onto a ping-pong buffer (target
                    // `previous` resolves to `current` without swapping)
                    // still *writes* that buffer: it becomes the last
                    // written ping-pong target even though `current` does
                    // not move, or the end-of-chain restore would composite
                    // the older buffer instead of the copy's result.
                    if matches!(target, RenderTargetId::FboA | RenderTargetId::FboB) {
                        last_written_pingpong = target.clone();
                    }
                    continue;
                }

                // Trimmed before lookup: a padded material path (`" materials/x.json "`)
                // must resolve like the bare name, not fail the VFS read.
                let Some(material_path) = pass
                    .material
                    .as_deref()
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty())
                else {
                    plan.warn(format!(
                        "effect {} pass {pass_index} has neither material nor command",
                        effect_ref.file
                    ));
                    continue;
                };
                let material = match vfs
                    .read_string(&material_path)
                    .map_err(|e| e.to_string())
                    .and_then(|s| MaterialFile::from_json_str(&s).map_err(|e| e.to_string()))
                {
                    Ok(m) => m,
                    Err(e) => {
                        plan.warn(format!("material {material_path} skipped: {e}"));
                        plan.diagnostics.push(format!(
                            "Effect {} pass {pass_index} skipped: material {} unreadable",
                            short_name(&effect_ref.file),
                            short_name(&material_path)
                        ));
                        continue;
                    }
                };
                let Some(mpass) = material.passes.into_iter().next() else {
                    plan.warn(format!("material {material_path} has no passes"));
                    continue;
                };

                let combos = merge_combos(&mpass.combos, over);
                // Pass conditions gate execution, evaluated against the
                // merged material+override combos of this pass.
                if !conditions_met(&pass.conditions, &combos, user_props) {
                    continue;
                }
                let constants = merge_constants(&mpass.constantshadervalues, over, user_props);

                let mut textures = BTreeMap::new();
                textures.insert(0u32, TextureBinding::Target(current.clone()));
                for (slot, name) in mpass.textures.iter().enumerate().skip(1) {
                    // Whitespace-only names are no texture at all (trim+skip):
                    // `!is_empty` alone let `" "` become a bogus asset path.
                    if let Some(name) = name.as_deref().filter(|n| !n.trim().is_empty()) {
                        textures.insert(slot as u32, resolver.texture(name, &current, slot as u32));
                    }
                }
                if let Some(over) = over {
                    // Capped at the 8 texture slots like the material list
                    // (parser-truncated) and bind indexes (parser-validated
                    // < 8): scene override lists are unbounded JSON.
                    for (slot, name) in over.textures.iter().enumerate().take(8) {
                        if let Some(name) = name.as_deref().filter(|n| !n.trim().is_empty()) {
                            textures
                                .insert(slot as u32, resolver.texture(name, &current, slot as u32));
                        }
                    }
                }
                for bind in &pass.bind {
                    // Whitespace-only bind names are no binding (trim-skip,
                    // like the texture lists above): resolving one would
                    // bind the current target over the slot.
                    if bind.name.trim().is_empty() {
                        continue;
                    }
                    // A failed bind condition leaves the slot to the
                    // material's texture (nothing inserted here).
                    if !conditions_met(&bind.conditions, &combos, user_props) {
                        continue;
                    }
                    textures.insert(
                        bind.index as u32,
                        resolver.texture(&bind.name, &current, bind.index as u32),
                    );
                }
                // Slots the material leaves empty take the texture the shader names as its
                // `default` (e.g. `// {"default":"pattern/voronoi"}`), as Wallpaper Engine does.
                // Combo-gated slots (masks) stay unbound so their combo stays off.
                for (slot, name) in shader_default_textures(vfs, &mpass.shader) {
                    textures
                        .entry(slot)
                        .or_insert_with(|| resolver.texture(&name, &current, slot));
                }
                if textures
                    .values()
                    .any(|t| *t == TextureBinding::Target(RenderTargetId::FullFrame))
                {
                    plan.uses_full_frame_buffer = true;
                }

                // Final per-slot state: a slot overwritten with a known texture above has
                // already cleared its unknown entry; any survivor (lowest slot first)
                // rolls the effect back.
                if let Some(name) = resolver
                    .unknown_targets
                    .borrow()
                    .iter()
                    .min_by_key(|(slot, _)| **slot)
                    .map(|(_, name)| name.clone())
                {
                    bad_target = Some(name);
                    break;
                }
                // Write-resolution: a composite/full-frame explicit target
                // falls back to the ping-pong swap below (`None` here)
                // instead of drawing into that target; unknown names roll
                // the effect back as before.
                let explicit_target = match pass.target.as_deref().filter(|t| !t.trim().is_empty())
                {
                    Some(t) => match resolver.target_for_write(t, &current) {
                        Some(id) => id,
                        None => {
                            bad_target = Some(t.to_string());
                            break;
                        }
                    },
                    None => None,
                };
                if BlendMode::try_parse(&mpass.blending).is_none() {
                    plan.diagnostics.push(format!(
                        "Effect {}: unknown blend mode '{}' treated as normal",
                        short_name(&effect_ref.file),
                        mpass.blending.trim()
                    ));
                }
                // An explicit Named target that this same pass also binds as a texture
                // would sample and render the same buffer (feedback, like the
                // self-copy guard above): fall back to the ping-pong swap instead.
                let explicit_feedback = explicit_target.as_ref().is_some_and(|t| {
                    textures
                        .values()
                        .any(|b| matches!(b, TextureBinding::Target(bound) if bound == t))
                });
                let (target, swaps) = match explicit_target {
                    Some(t)
                        if !explicit_feedback && t != current.other_ping_pong() && t != current =>
                    {
                        (t, false)
                    }
                    _ => (current.other_ping_pong(), true),
                };

                plan.steps.push(EffectStep::Pass(Box::new(EffectPassPlan {
                    effect_index,
                    pass_index,
                    effect_file: effect_ref.file.clone(),
                    material_path,
                    shader: mpass.shader.clone(),
                    blending: BlendMode::parse(&mpass.blending),
                    material: mpass,
                    combos,
                    constants,
                    textures,
                    target: target.clone(),
                    swaps,
                })));
                if swaps {
                    current = target.clone();
                    last_written_pingpong = target;
                }
            }
            if let Some(name) = bad_target {
                // The rolled-back effect does not count against the cap either — nor do
                // the diagnostics/warnings its skipped passes recorded along the way.
                runnable_effects = runnable_effects.saturating_sub(1);
                plan.steps.truncate(rollback.0);
                current = rollback.1;
                last_written_pingpong = rollback.6;
                plan.uses_full_frame_buffer = rollback.2;
                plan.fbos.truncate(rollback.3);
                plan.diagnostics.truncate(rollback.4);
                plan.warnings.truncate(rollback.5);
                plan.warn(format!(
                    "effect {} skipped: unknown render target '{name}'",
                    effect_ref.file
                ));
                plan.diagnostics.push(format!(
                    "Effect {} skipped: unknown render target '{name}'",
                    short_name(&effect_ref.file)
                ));
            } else if plan.steps.len() == rollback.0 {
                // Every pass was skipped (unreadable materials, self-copies): the effect
                // produced nothing, so it must not burn a runnable slot either.
                // A condition-met `swap` pass may still have toggled
                // `current` (it draws nothing, so it produced no step): that
                // toggle is *kept* for successor effects, whose passes read
                // the swapped current — restoring the pre-effect current
                // here erased a swap the author explicitly gated on. The
                // composite is still protected: the end-of-chain restore
                // below returns `current` to `last_written_pingpong` when no
                // successor wrote ping-pong after the swap.
                runnable_effects = runnable_effects.saturating_sub(1);
                // Its FBO declarations were pushed before the passes ran: truncate
                // them back to the pre-effect length like the rollback above, or
                // unused named targets stay allocated for every later layer.
                plan.fbos.truncate(rollback.3);
            }
        }

        // Swap restore for the general case (not only zero-step effects):
        // a trailing bare `swap` in some effect — after that effect (or a
        // successor) already produced steps — toggled `current` to the
        // other buffer, and no later ping-pong-writing pass in any
        // successor effect wrote it. The composite must read the last
        // buffer actually written, not the swapped-to empty one. (When a
        // successor did write ping-pong afterwards, `current` already
        // equals `last_written_pingpong` and this is a no-op.)
        if matches!(current, RenderTargetId::FboA | RenderTargetId::FboB)
            && current != last_written_pingpong
        {
            current = last_written_pingpong;
        }

        let blending = layer
            .kind
            .material()
            .and_then(|m| m.passes.first())
            .map(|p| match BlendMode::try_parse(&p.blending) {
                Some(b) => b,
                None => {
                    plan.warn(format!(
                        "unknown material blending '{}', using normal",
                        p.blending.trim()
                    ));
                    BlendMode::Normal
                }
            })
            .unwrap_or_default();
        plan.steps.push(EffectStep::Composite {
            source: current,
            blending,
        });
        plan
    }

    fn warn(&mut self, msg: String) {
        tracing::warn!("{msg}");
        self.warnings.push(msg);
    }

    /// The ping-pong buffer the composite step reads.
    pub fn final_source(&self) -> &RenderTargetId {
        match self.steps.last() {
            Some(EffectStep::Composite { source, .. }) => source,
            _ => &RenderTargetId::FboA,
        }
    }

    /// The material passes in execution order.
    pub fn passes(&self) -> impl Iterator<Item = &EffectPassPlan> {
        self.steps.iter().filter_map(|s| match s {
            EffectStep::Pass(p) => Some(p.as_ref()),
            _ => None,
        })
    }

    /// Every FBO the plan uses (ping-pong first).
    pub fn all_fbos(&self) -> impl Iterator<Item = &FboDesc> {
        self.ping_pong.iter().chain(self.fbos.iter())
    }

    /// Re-bakes the plan at a new layer size (live `transform.size`
    /// changes from keyframes/scripts/user bindings): ping-pong buffers
    /// follow the layer size, named FBOs recompute through their
    /// retained spec (`scale`/`fit`/explicit dims win per axis).
    pub fn resize(&mut self, width: u32, height: u32) {
        self.width = width.max(1);
        self.height = height.max(1);
        for desc in self.ping_pong.iter_mut().chain(self.fbos.iter_mut()) {
            let (w, h) = match &desc.spec {
                Some(spec) => fbo_size_for_spec(self.width, self.height, spec),
                None => (self.width, self.height),
            };
            desc.width = w;
            desc.height = h;
        }
    }
}

/// Short display name of a VFS path: the file name, or `dir/effect.json` for the generic
/// effect file name.
pub fn short_name(path: &str) -> String {
    let parts: Vec<&str> = path.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        [] => path.to_string(),
        [.., dir, file] if file.eq_ignore_ascii_case("effect.json") => format!("{dir}/{file}"),
        [.., file] => (*file).to_string(),
    }
}

fn merge_combos(
    material: &HashMap<String, i32>,
    over: Option<&ScenePassOverride>,
) -> HashMap<String, i32> {
    let mut out = material.clone();
    if let Some(o) = over {
        for (k, v) in &o.combos {
            out.insert(k.clone(), *v);
        }
    }
    out
}

fn merge_constants(
    material: &HashMap<String, Value>,
    over: Option<&ScenePassOverride>,
    user_props: &UserPropertyMap,
) -> HashMap<String, Value> {
    let mut out = material.clone();
    if let Some(o) = over {
        for (k, bound) in &o.constantshadervalues {
            let resolved = resolve_bound_value(bound, user_props);
            out.insert(k.clone(), to_local_value(&resolved.to_string()));
        }
    }
    out
}

/// Bloom pass kinds (`shaders/bloom.wgsl` entry points).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BloomStage {
    ThresholdDownsample,
    DownsampleBlur,
    Blur,
    Combine,
}

impl BloomStage {
    pub fn fragment_entry_point(self) -> &'static str {
        match self {
            BloomStage::ThresholdDownsample => "fs_threshold_downsample",
            BloomStage::DownsampleBlur => "fs_downsample_blur",
            BloomStage::Blur => "fs_blur",
            BloomStage::Combine => "fs_combine",
        }
    }
}

/// Vertex entry point of `shaders/bloom.wgsl`.
pub const BLOOM_VERTEX_ENTRY_POINT: &str = "vs_main";

#[derive(Debug, Clone, PartialEq)]
pub struct BloomPassPlan {
    pub stage: BloomStage,
    pub source: &'static str,
    pub target: &'static str,
    /// Target size in pixels.
    pub width: u32,
    pub height: u32,
    pub blending: BlendMode,
}

/// Scene bloom (`general.bloom`, `bloomstrength`, `bloomthreshold`).
#[derive(Debug, Clone, PartialEq)]
pub struct BloomPlan {
    pub enabled: bool,
    pub strength: f32,
    pub threshold: f32,
    /// Empty when disabled.
    pub passes: Vec<BloomPassPlan>,
}

impl BloomPlan {
    /// Threshold + downsample into `_rt_4FrameBuffer` (1/4), downsample + blur into
    /// `_rt_8FrameBuffer` (1/8), blur into `_rt_Bloom` (1/8), additive combine into the scene.
    pub fn from_general(
        general: &SceneGeneral,
        user_props: &UserPropertyMap,
        scene_size: Vec2,
    ) -> BloomPlan {
        let enabled = general
            .bloom
            .as_ref()
            .map(|b| resolve_bound_bool(b, user_props))
            .unwrap_or(false);
        // Finite-only was not enough: a huge finite strength multiplied the
        // bloom colour to infinity in the HDR half-float scene. Clamp to sane
        // ranges around the defaults (strength 2.0, threshold 0.65).
        let strength = general
            .bloomstrength
            .as_ref()
            .map(|b| resolve_bound_value(b, user_props))
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 16.0))
            .unwrap_or(DEFAULT_BLOOM_STRENGTH);
        let threshold = general
            .bloomthreshold
            .as_ref()
            .map(|b| resolve_bound_value(b, user_props))
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 65504.0))
            .unwrap_or(DEFAULT_BLOOM_THRESHOLD);
        let (w, h) = (size_px(scene_size.x), size_px(scene_size.y));
        let (w4, h4) = fbo_size(w, h, 4);
        let (w8, h8) = fbo_size(w, h, 8);
        let passes = if enabled {
            vec![
                BloomPassPlan {
                    stage: BloomStage::ThresholdDownsample,
                    source: RT_SCENE,
                    target: RT_4_FRAME_BUFFER,
                    width: w4,
                    height: h4,
                    blending: BlendMode::Normal,
                },
                BloomPassPlan {
                    stage: BloomStage::DownsampleBlur,
                    source: RT_4_FRAME_BUFFER,
                    target: RT_8_FRAME_BUFFER,
                    width: w8,
                    height: h8,
                    blending: BlendMode::Normal,
                },
                BloomPassPlan {
                    stage: BloomStage::Blur,
                    source: RT_8_FRAME_BUFFER,
                    target: RT_BLOOM,
                    width: w8,
                    height: h8,
                    blending: BlendMode::Normal,
                },
                BloomPassPlan {
                    stage: BloomStage::Combine,
                    source: RT_BLOOM,
                    target: RT_SCENE,
                    width: w,
                    height: h,
                    blending: BlendMode::Additive,
                },
            ]
        } else {
            Vec::new()
        };
        BloomPlan {
            enabled,
            strength,
            threshold,
            passes,
        }
    }
}

#[cfg(test)]
mod default_texture_tests {
    use super::default_textures_in_source;

    #[test]
    fn shader_defaults_bind_unless_combo_gated() {
        let src = r#"
uniform sampler2D g_Texture0; // {"material":"framebuffer","hidden":true}
uniform sampler2D g_Texture1; // {"label":"mask","mode":"opacitymask","combo":"MASK","default":"util/white"}
uniform sampler2D g_Texture2; // {"label":"pattern","default":"pattern/voronoi_local"}
uniform sampler2D g_Texture3; // {"label":"noise","default":"util/uniform_256"}
uniform float u_speed; // {"material":"speed","default":1}
"#;
        assert_eq!(
            default_textures_in_source(src),
            vec![
                (2, "pattern/voronoi_local".to_string()),
                (3, "util/uniform_256".to_string())
            ]
        );
    }
}
