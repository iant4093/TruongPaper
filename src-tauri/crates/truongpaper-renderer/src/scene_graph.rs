//! `scene.json` scene-graph loader.
//!
//! [`SceneGraph::load`] reads `scene.json` through the 4-layer VFS (pitfall #6), parses it with
//! `truongpaper_we_formats::parse_scene_json`, resolves every user-bound value against the
//! `project.json` user properties and builds one [`SceneLayer`] per drawable/audible object in
//! `objects` order. Everything here is device-free.
//!
//! Notes on behavior the docs do not pin down:
//! - `general.orthogonalprojection` absent or `null` selects a perspective camera
//!   (`fov` 50, `nearz` 0.01, `farz` 10000 by default). These fields are read from the raw JSON
//!   because the we-formats schema has no slot for them.
//! - Camera parallax: the doc formula `(pointer - 0.5) * amount * influence` is treated as a
//!   fraction of the scene size, so the eye offset in scene units is
//!   `offset * layer.parallax_depth * scene_size`. `parallaxDepth` defaults to `"0 0"` (the layer
//!   does not move), as in linux-wallpaperengine.
//! - Camera shake: Wallpaper Engine does not document its shake curve. [`camera_shake_offset`]
//!   is a deterministic sum-of-sines approximation in scene units; the default amplitude,
//!   roughness and speed (0.5, 1.0, 3.0) are assumptions.
//! - `general.zoom` scales the orthographic view around the scene center; it is ignored for the
//!   perspective camera.
//! - Objects without an image/particle/sound/text payload are kept as transform-only nodes so
//!   they still work as parents, but they are not exposed as layers.

use std::collections::{HashMap, HashSet};

use glam::{Mat4, Vec2, Vec3};
use truongpaper_we_formats::{
    parse_scene_json, parse_tex_header, parse_user_properties, parse_vec2_or, parse_vec3_or,
    parse_vec_components, resolve_bound_bool, resolve_bound_value, resolve_json_binding,
    FlexibleVecString, SceneEffectRef, SceneFile, SceneObject, UserBoundValue, UserConditionSpec,
    UserPropertyMap, WeVirtualFileSystem, TEX_HEADER_BYTES,
};

use crate::diagnostics::DiagnosticsLog;
use crate::json::Value;
use crate::particles::{ParticleFile, ParticleOverrides, ParticleSystemInstance};
use crate::scene_assets::{material_texture_path, MaterialFile, ModelJsonFile};
use crate::scene_camera::{active_camera, collect_camera_objects, CameraObjectRef};
use crate::scene_math::{
    alignment_offset, build_pass_matrices, layer_pivot_matrix, parallax_eye_offset,
    scene_orthographic_projection, LayerTransform, PassMatrices, DEFAULT_SCENE_SIZE,
};
use crate::text::{HAlign, TextStyle, VAlign, DEFAULT_POINT_SIZE};
use crate::timeline::{Timeline, TimelineMode, TimelineState};

pub const DEFAULT_PERSPECTIVE_FOV_DEGREES: f32 = 50.0;
pub const DEFAULT_PERSPECTIVE_NEARZ: f32 = 0.01;
pub const DEFAULT_PERSPECTIVE_FARZ: f32 = 10000.0;
pub const DEFAULT_PARALLAX_AMOUNT: f32 = 0.5;
pub const DEFAULT_PARALLAX_DELAY: f32 = 0.1;
pub const DEFAULT_PARALLAX_MOUSE_INFLUENCE: f32 = 0.5;
pub const DEFAULT_SHAKE_AMPLITUDE: f32 = 0.5;
pub const DEFAULT_SHAKE_ROUGHNESS: f32 = 1.0;
pub const DEFAULT_SHAKE_SPEED: f32 = 3.0;

/// Model paths that always denote a composition layer.
const COMPOSITION_MODEL_PATHS: [&str; 3] = [
    "models/util/composelayer.json",
    "models/util/fullscreenlayer.json",
    "models/util/projectlayer.json",
];
const SOLID_MODEL_PATH: &str = "models/util/solidlayer.json";
/// Solid layer with depth testing enabled; rendered like a plain solid colour layer.
const SOLID_DEPTHTEST_MODEL_PATH: &str = "models/util/solidlayer_depthtest.json";

#[derive(Debug, thiserror::Error)]
pub enum SceneLoadError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid scene.json {path}: {message}")]
    Scene { path: String, message: String },
    #[error("invalid user properties JSON: {0}")]
    UserProperties(String),
}

/// Camera projection selected from `scene.general`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SceneProjection {
    Orthographic {
        width: f32,
        height: f32,
    },
    Perspective {
        fov_degrees: f32,
        aspect: f32,
        nearz: f32,
        farz: f32,
        eye: Vec3,
        center: Vec3,
        up: Vec3,
    },
}

impl SceneProjection {
    pub fn is_perspective(&self) -> bool {
        matches!(self, SceneProjection::Perspective { .. })
    }

    /// Projection matrix (perspective includes the `look_at_rh` view).
    pub fn matrix(&self) -> Mat4 {
        match *self {
            SceneProjection::Orthographic { width, height } => {
                scene_orthographic_projection(width, height)
            }
            SceneProjection::Perspective {
                fov_degrees,
                aspect,
                nearz,
                farz,
                eye,
                center,
                up,
            } => {
                Mat4::perspective_rh(fov_degrees.to_radians(), aspect, nearz, farz)
                    * Mat4::look_at_rh(eye, center, up)
            }
        }
    }
}

/// Camera settings resolved from `scene.general` and `scene.camera`.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraRuntime {
    pub projection: SceneProjection,
    pub zoom: f32,
    pub parallax_enabled: bool,
    pub parallax_amount: f32,
    pub parallax_delay: f32,
    pub parallax_mouse_influence: f32,
    pub shake_enabled: bool,
    pub shake_amplitude: f32,
    pub shake_roughness: f32,
    pub shake_speed: f32,
}

impl Default for CameraRuntime {
    fn default() -> Self {
        Self {
            projection: SceneProjection::Orthographic {
                width: DEFAULT_SCENE_SIZE.x,
                height: DEFAULT_SCENE_SIZE.y,
            },
            zoom: 1.0,
            parallax_enabled: false,
            parallax_amount: DEFAULT_PARALLAX_AMOUNT,
            parallax_delay: DEFAULT_PARALLAX_DELAY,
            parallax_mouse_influence: DEFAULT_PARALLAX_MOUSE_INFLUENCE,
            shake_enabled: false,
            shake_amplitude: DEFAULT_SHAKE_AMPLITUDE,
            shake_roughness: DEFAULT_SHAKE_ROUGHNESS,
            shake_speed: DEFAULT_SHAKE_SPEED,
        }
    }
}

/// Per-frame camera motion (parallax smoothing and shake).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraState {
    /// Seconds accumulated by [`CameraState::step`] (f64: shake stays smooth after days).
    pub time: f64,
    /// Last pointer position, `[0,1]` on the monitor.
    pub pointer: Vec2,
    /// Unsmoothed parallax offset (fraction of the scene size).
    pub parallax_target: Vec2,
    /// Smoothed parallax offset (fraction of the scene size).
    pub parallax_offset: Vec2,
    /// Shake offset in scene units.
    pub shake_offset: Vec2,
}

impl Default for CameraState {
    fn default() -> Self {
        Self::new()
    }
}

impl CameraState {
    pub fn new() -> Self {
        Self {
            time: 0.0,
            pointer: Vec2::splat(0.5),
            parallax_target: Vec2::ZERO,
            parallax_offset: Vec2::ZERO,
            shake_offset: Vec2::ZERO,
        }
    }

    /// Advances the camera by `dt` seconds. `pointer` is the cursor in `[0,1]` on the monitor.
    ///
    /// Parallax: the target is
    /// `parallax_eye_offset(pointer, amount, influence)` and the smoothed offset approaches it
    /// exponentially with time constant `cameraparallaxdelay` (`<= 0` jumps immediately).
    pub fn step(&mut self, dt: f32, pointer: Vec2, runtime: &CameraRuntime) {
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        self.time += f64::from(dt);
        if pointer.is_finite() {
            self.pointer = pointer;
        }
        self.parallax_target = if runtime.parallax_enabled {
            parallax_eye_offset(
                self.pointer,
                runtime.parallax_amount,
                runtime.parallax_mouse_influence,
            )
        } else {
            Vec2::ZERO
        };
        if runtime.parallax_delay <= 0.0 || !runtime.parallax_delay.is_finite() {
            self.parallax_offset = self.parallax_target;
        } else {
            let k = 1.0 - (-dt / runtime.parallax_delay).exp();
            self.parallax_offset += (self.parallax_target - self.parallax_offset) * k;
        }
        self.shake_offset = if runtime.shake_enabled {
            camera_shake_offset(
                self.time,
                runtime.shake_amplitude,
                runtime.shake_roughness,
                runtime.shake_speed,
            )
        } else {
            Vec2::ZERO
        };
    }

    /// Eye offset in scene units for a layer with `parallax_depth`.
    pub fn eye_offset(&self, parallax_depth: Vec2, scene_size: Vec2) -> Vec2 {
        self.parallax_offset * parallax_depth * scene_size + self.shake_offset
    }
}

/// Deterministic camera shake approximation (scene units):
/// `amplitude * mix((sin(t*s*1.0), cos(t*s*1.3)), (sin(t*s*3.7), cos(t*s*4.3)), roughness)`.
/// `roughness` is clamped to `[0,1]` and blends in the higher-frequency term.
pub fn camera_shake_offset(time: f64, amplitude: f32, roughness: f32, speed: f32) -> Vec2 {
    let ts = time * f64::from(speed);
    let wave = |k: f64, f: fn(f64) -> f64| f(ts * k) as f32;
    let base = Vec2::new(wave(1.0, f64::sin), wave(1.3, f64::cos));
    let high = Vec2::new(wave(3.7, f64::sin), wave(4.3, f64::cos));
    let r = roughness.clamp(0.0, 1.0);
    (base * (1.0 - r) + high * r) * amplitude
}

/// What a layer draws or plays.
#[derive(Debug, Clone)]
pub enum SceneLayerKind {
    Image {
        model_path: String,
        model: ModelJsonFile,
        material: Option<MaterialFile>,
        /// VFS paths per material texture slot (`"bg"` -> `"materials/bg.tex"`; `_rt_*`
        /// render-target names are kept verbatim; `None` for empty slots).
        texture_paths: Vec<Option<String>>,
        puppet_path: Option<String>,
    },
    Composition {
        model_path: String,
        model: ModelJsonFile,
        material: Option<MaterialFile>,
    },
    Solid {
        color: Vec3,
    },
    /// Transform-only node whose properties carry SceneScripts (e.g. a physics script on a
    /// group's `visible`, or a script rotating a group). Drawn as nothing; it exists so its
    /// scripts run and its script-driven transform reaches its children.
    Group,
    /// Static 3D mesh (`model` object pointing at an `.mdl`), drawn with depth testing.
    Model {
        mdl_path: String,
    },
    Particle {
        path: String,
        spec: ParticleFile,
    },
    Sound {
        paths: Vec<String>,
        playbackmode: String,
        volume: f32,
        mintime: f32,
        maxtime: f32,
    },
    /// Rasterized by the renderer; the string may be rewritten by SceneScript every frame.
    Text {
        text: String,
        style: TextStyle,
    },
}

impl SceneLayerKind {
    pub fn name(&self) -> &'static str {
        match self {
            SceneLayerKind::Image { .. } => "image",
            SceneLayerKind::Composition { .. } => "composition",
            SceneLayerKind::Solid { .. } => "solid",
            SceneLayerKind::Model { .. } => "model",
            SceneLayerKind::Group => "group",
            SceneLayerKind::Particle { .. } => "particle",
            SceneLayerKind::Sound { .. } => "sound",
            SceneLayerKind::Text { .. } => "text",
        }
    }

    /// `material.passes[0]` of image and composition layers.
    pub fn material(&self) -> Option<&MaterialFile> {
        match self {
            SceneLayerKind::Image { material, .. }
            | SceneLayerKind::Composition { material, .. } => material.as_ref(),
            _ => None,
        }
    }
}

/// One resolved scene layer.
#[derive(Debug, Clone)]
pub struct SceneLayer {
    /// Index into `scene.objects`.
    pub object_index: usize,
    pub id: Option<i32>,
    pub name: String,
    pub kind: SceneLayerKind,
    pub visible: bool,
    pub alpha: f32,
    pub brightness: f32,
    pub color: Vec3,
    /// Local transform (relative to the parent).
    pub transform: LayerTransform,
    /// `parent_world * local`.
    pub world_matrix: Mat4,
    /// `scene.objects` index of the resolved parent (cycles and missing parents -> `None`).
    pub parent_object: Option<usize>,
    pub parallax_depth: Vec2,
    pub color_blend_mode: i32,
    pub effects: Vec<SceneEffectRef>,
    /// Size used when the object has no `size` (model width/height or texture size).
    pub fallback_size: Vec2,
    /// Unique script key for a layer whose name an earlier layer of the same class (text or
    /// not) already uses; `name` stays the scene name so `getLayer(name)` finds the first.
    pub dup_key: Option<String>,
    /// Effect visibility set by a script (`getEffect(..).visible`), per effect; `None` keeps the
    /// scene's (user-bound) value.
    pub effect_visible: Vec<Option<bool>>,
    /// Sprite-sheet playback set by a script (`getTextureAnimation()`); `None` follows the
    /// scene clock.
    pub texture_anim: Option<TextureAnimState>,
    /// "Enable click events": the layer takes cursor events (and blocks those below it).
    pub solid: bool,
    /// Removed by `thisScene.destroyLayer()`: never drawn again.
    pub removed: bool,
}

/// Sprite-sheet clock set by a script: the sheet time is `s0 + (t - t0) * rate` while playing,
/// `s0` while paused (`t` is scene seconds).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextureAnimState {
    pub s0: f64,
    pub t0: f64,
    pub playing: bool,
    pub rate: f64,
}

impl TextureAnimState {
    /// Sheet time at scene time `t`.
    pub fn time_at(&self, t: f64) -> f64 {
        if self.playing {
            self.s0 + (t - self.t0) * self.rate
        } else {
            self.s0
        }
    }
}

impl SceneLayer {
    /// Whether effect `index` is on: the script's choice, else the scene's value.
    pub fn effect_on(&self, index: usize, user_props: &UserPropertyMap) -> bool {
        match self.effect_visible.get(index).copied().flatten() {
            Some(on) => on,
            None => self
                .effects
                .get(index)
                .is_some_and(|e| resolve_bound_bool(&e.visible, user_props)),
        }
    }
}

/// A keyframe animation as SceneScript sees it (`getAnimation`).
#[derive(Debug, Clone, PartialEq)]
pub struct AnimationInfo {
    /// Script key of the layer ([`SceneLayer::key`]).
    pub layer: String,
    pub property: String,
    pub name: String,
    pub fps: f32,
    pub length: f32,
    /// 0 loop, 1 mirror, 2 single.
    pub mode: u8,
    pub playing: bool,
}

impl SceneLayer {
    /// `"<name>"`, or the id when the name is empty, or `"#<object index>"`.
    pub fn key(&self) -> String {
        if let Some(k) = &self.dup_key {
            k.clone()
        } else if !self.name.is_empty() {
            self.name.clone()
        } else if let Some(id) = self.id {
            id.to_string()
        } else {
            format!("#{}", self.object_index)
        }
    }
}

/// Layer properties a SceneScript can drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScriptProperty {
    Origin,
    Scale,
    Angles,
    Alpha,
    Visible,
    Color,
    Size,
    Brightness,
    /// Text layers only.
    Text,
}

impl ScriptProperty {
    pub const ALL: [ScriptProperty; 9] = [
        ScriptProperty::Origin,
        ScriptProperty::Scale,
        ScriptProperty::Angles,
        ScriptProperty::Alpha,
        ScriptProperty::Visible,
        ScriptProperty::Color,
        ScriptProperty::Size,
        ScriptProperty::Brightness,
        ScriptProperty::Text,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ScriptProperty::Origin => "origin",
            ScriptProperty::Scale => "scale",
            ScriptProperty::Angles => "angles",
            ScriptProperty::Alpha => "alpha",
            ScriptProperty::Visible => "visible",
            ScriptProperty::Color => "color",
            ScriptProperty::Size => "size",
            ScriptProperty::Brightness => "brightness",
            ScriptProperty::Text => "text",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == name)
    }
}

/// A scripted property (Form D) for the SceneScript engine.
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyScriptSlot {
    /// `"<layer name or id>/<property>"`.
    pub slot_key: String,
    pub layer_name: String,
    pub property: String,
    pub script: String,
    /// The scene's `value` as a string (`"960 540 0"`, `"1"`, `"true"`).
    pub initial_value: String,
    /// Instance-level `scriptproperties` (user bindings resolved) as a JSON object.
    pub script_properties_json: String,
}

#[derive(Debug, Clone)]
struct SceneNode {
    transform: LayerTransform,
    parent: Option<usize>,
    world: Mat4,
    layer: Option<usize>,
    fallback_size: Vec2,
    /// Parent puppet attachment point this node's origin is measured from (parent-local).
    attachment: Vec3,
}

/// Loaded scene graph.
pub struct SceneGraph {
    pub scene_path: String,
    pub scene: SceneFile,
    /// Raw `scene.general` (fields the we-formats schema lacks).
    pub general_raw: Value,
    pub user_props: UserPropertyMap,
    pub monitor_size: Vec2,
    /// Scene units (orthographic width/height, or the monitor size for `auto`/perspective).
    pub scene_size: Vec2,
    pub camera: CameraRuntime,
    pub clear_color: Vec3,
    pub clear_enabled: bool,
    pub layers: Vec<SceneLayer>,
    /// Draw indices remain stable even when SceneScript reorders the scene.
    draw_order: Vec<usize>,
    /// Non-fatal problems found while loading (missing assets, bad parents, ...).
    pub warnings: Vec<String>,
    /// Short user-facing notes about content that is skipped or approximated.
    pub diagnostics: DiagnosticsLog,
    nodes: Vec<SceneNode>,
    particles: Vec<(usize, ParticleSystemInstance)>,
    /// User properties referenced by bindings that the renderer bakes into GPU plans (effect
    /// visibility / shader constants, bloom).
    render_bound_keys: HashSet<String>,
    render_epoch: u64,
    /// Keyframe animations on layer properties (`"animation"` next to a `"value"`).
    animations: Vec<(usize, ScriptProperty, Timeline)>,
    /// Keyframe animation on `general.zoom`.
    zoom_timeline: Option<Timeline>,
    /// Live values of script-driven effect constants, keyed by `(layer, effect, pass)`.
    effect_overrides: HashMap<(usize, usize, usize), HashMap<String, Value>>,
    /// Camera assets (perspective scenes); the bottom-most visible one sets the view.
    camera_objects: Vec<CameraObjectRef>,
    /// A layer transform changed since world matrices were last computed ([`Self::update_world`]).
    world_dirty: bool,
    /// Reused per-frame buffers: sampled animation channels and node pivot matrices.
    anim_scratch: Vec<f32>,
    pivot_scratch: Vec<Option<Mat4>>,
}

impl std::fmt::Debug for SceneGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SceneGraph")
            .field("scene_path", &self.scene_path)
            .field("scene_size", &self.scene_size)
            .field("camera", &self.camera)
            .field("layers", &self.layers)
            .field("particle_systems", &self.particles.len())
            .finish_non_exhaustive()
    }
}

fn raw_number(v: &Value, key: &str) -> Option<f32> {
    match v.get(key)? {
        Value::Number(n) => Some(*n as f32),
        Value::String(s) => s.trim().parse().ok(),
        Value::Object(_) => raw_number(v.get(key)?, "value"),
        _ => None,
    }
}

fn value_to_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => Some(*n != 0.0),
        _ => None,
    }
}

fn value_to_f32(v: &Value) -> Option<f32> {
    match v {
        Value::Number(n) => Some(*n as f32),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Builds a we-formats `UserBoundValue` from raw JSON (Form A/B/C) for fields the schema lacks.
fn raw_bound<T>(v: Option<&Value>, conv: fn(&Value) -> Option<T>) -> Option<UserBoundValue<T>> {
    let v = v?;
    if let Some(plain) = conv(v) {
        return Some(UserBoundValue::Plain(plain));
    }
    let value = conv(v.get("value")?)?;
    let user = match v.get("user") {
        Some(Value::String(name)) => Some(UserConditionSpec::PropertyName(name.clone())),
        Some(obj @ Value::Object(_)) => {
            obj.get("name")
                .and_then(Value::as_str)
                .map(|name| UserConditionSpec::Conditional {
                    name: name.to_string(),
                    condition: obj.get("condition").map(|c| match c {
                        Value::String(s) => s.clone(),
                        other => other.to_json_string(),
                    }),
                })
        }
        _ => None,
    };
    Some(UserBoundValue::Bound {
        user,
        script: None,
        scriptproperties: None,
        value,
    })
}

fn opt_bool(b: &Option<UserBoundValue<bool>>, props: &UserPropertyMap, default: bool) -> bool {
    b.as_ref()
        .map(|b| resolve_bound_bool(b, props))
        .unwrap_or(default)
}

fn opt_f32(b: &Option<UserBoundValue<f32>>, props: &UserPropertyMap, default: f32) -> f32 {
    b.as_ref()
        .map(|b| resolve_bound_value(b, props))
        .unwrap_or(default)
}

/// Resolves a vec2-shaped bound value (`"x y"` or a bare scalar, like `padding`) to its x
/// component.
fn opt_vec2_x(
    b: &Option<UserBoundValue<FlexibleVecString>>,
    props: &UserPropertyMap,
    default: f32,
) -> f32 {
    b.as_ref()
        .map(|b| {
            let raw: FlexibleVecString = resolve_bound_value(b, props);
            parse_vec2_or(&raw.0, Vec2::splat(default)).x
        })
        .unwrap_or(default)
}

/// Text-layer style from the scene object (bound values resolved).
fn text_style(obj: &SceneObject, props: &UserPropertyMap) -> TextStyle {
    let pointsize = opt_f32(&obj.pointsize, props, DEFAULT_POINT_SIZE);
    TextStyle {
        pointsize: if pointsize.is_finite() && pointsize > 0.0 {
            pointsize
        } else {
            DEFAULT_POINT_SIZE
        },
        font: obj.font.clone().filter(|f| !f.trim().is_empty()),
        halign: HAlign::parse(obj.horizontalalign.as_deref()),
        valign: VAlign::parse(obj.verticalalign.as_deref()),
        padding: opt_vec2_x(&obj.padding, props, 0.0).max(0.0),
        // A box hung from its origin by the text alignment (`anchor` none) keeps the text edge
        // on the origin (2134765860's bottom-right date sits just under its clock); only a box
        // anchored explicitly (`anchor: center`, its clock) insets its text by the padding.
        inset_padding: !text_anchored_by_alignment(obj),
    }
}

fn text_anchored_by_alignment(obj: &SceneObject) -> bool {
    obj.alignment.is_none()
        && obj
            .anchor
            .as_deref()
            .map(|a| a.trim().to_ascii_lowercase())
            .is_none_or(|a| a.is_empty() || a == "none")
}

fn normalize_path(p: &str) -> String {
    p.trim()
        .trim_start_matches(['/', '\\'])
        .replace('\\', "/")
        .to_ascii_lowercase()
}

fn fmt_vec3(v: Vec3) -> String {
    format!("{} {} {}", v.x, v.y, v.z)
}

fn fmt_vec2(v: Vec2) -> String {
    format!("{} {}", v.x, v.y)
}

/// Parses a stringified JS value into vector components: `"x y z"`, `"x,y,z"`, a JSON array, or
/// a JSON object with `x`/`y`/`z` keys (what `JSON.stringify(Vec3)` produces).
/// A SceneScript return value as a shader-constant JSON value: numbers, `"x y z"` strings,
/// arrays and `{x,y,z,w}` / `{r,g,b}` objects become numbers / component arrays.
fn script_value_to_json(value: &str) -> Option<Value> {
    let t = value.trim();
    let parsed = Value::parse(t).unwrap_or_else(|_| Value::String(t.to_string()));
    match parsed {
        Value::Object(_) => {
            let comps: Vec<Value> = [["x", "r"], ["y", "g"], ["z", "b"], ["w", "a"]]
                .iter()
                .map_while(|keys| keys.iter().find_map(|k| parsed.get(k)).cloned())
                .collect();
            (!comps.is_empty()).then_some(Value::Array(comps))
        }
        Value::Null => None,
        other => Some(other),
    }
}

fn parse_script_components(raw: &str) -> Vec<f32> {
    let t = raw.trim();
    if t.starts_with('{') || t.starts_with('[') {
        if let Ok(v) = Value::parse(t) {
            if let Some(arr) = v.as_array() {
                return arr
                    .iter()
                    .filter_map(Value::as_f64)
                    .map(|n| n as f32)
                    .collect();
            }
            let mut out = Vec::new();
            for key in ["x", "y", "z", "w"] {
                match v.get(key).and_then(Value::as_f64) {
                    Some(n) => out.push(n as f32),
                    None => break,
                }
            }
            return out;
        }
    }
    parse_vec_components(t.trim_matches('"'))
}

fn apply_components3(current: Vec3, comps: &[f32]) -> Vec3 {
    let mut out = current.to_array();
    for (slot, c) in out.iter_mut().zip(comps) {
        *slot = *c;
    }
    Vec3::from_array(out)
}

fn apply_components2(current: Vec2, comps: &[f32]) -> Vec2 {
    let mut out = current.to_array();
    for (slot, c) in out.iter_mut().zip(comps) {
        *slot = *c;
    }
    Vec2::from_array(out)
}

fn resolve_transform(
    obj: &SceneObject,
    props: &UserPropertyMap,
    fallback_size: Vec2,
) -> LayerTransform {
    LayerTransform {
        origin: parse_vec3_or(&resolve_bound_value(&obj.origin, props), Vec3::ZERO),
        scale: parse_vec3_or(&resolve_bound_value(&obj.scale, props), Vec3::ONE),
        angles: parse_vec3_or(&resolve_bound_value(&obj.angles, props), Vec3::ZERO),
        size: obj
            .size
            .as_ref()
            .map(|s| parse_vec2_or(&resolve_bound_value(s, props), fallback_size))
            .unwrap_or(fallback_size),
        alignment: obj
            .alignment
            .clone()
            .or_else(|| obj.text.as_ref().map(|_| text_box_alignment(obj)))
            .unwrap_or_else(|| "center".into()),
    }
}

/// Where a text layer's box hangs from its `origin`. With `anchor` `none` (or absent) the box
/// follows the text alignment, so left-aligned text starts at the origin and top-aligned text
/// hangs below it (3122339805's window headers sit just right of their `origin`); any other
/// `anchor` value names the anchor directly.
fn text_box_alignment(obj: &SceneObject) -> String {
    let norm = |s: &Option<String>| s.as_deref().map(|v| v.trim().to_ascii_lowercase());
    if let Some(anchor) = norm(&obj.anchor).filter(|a| !a.is_empty() && a != "none") {
        return anchor;
    }
    let v = match norm(&obj.verticalalign).as_deref() {
        Some("top") => "top",
        Some("bottom") => "bottom",
        _ => "",
    };
    let h = match norm(&obj.horizontalalign).as_deref() {
        Some("left") => "left",
        Some("right") => "right",
        _ => "",
    };
    match (v, h) {
        ("", "") => "center".into(),
        (v, h) => format!("{v}{h}"),
    }
}

/// Output of [`load_layer_kind`]: the kind plus the size fallback for objects without `size`.
type LoadedKind = (SceneLayerKind, Vec2);

/// Stock white texture solid layers are drawn from when they carry effects.
pub const SOLID_EFFECT_TEXTURE: &str = "materials/util/white.tex";

/// An image layer equivalent to a solid layer: `genericimage2` over the stock white texture.
fn solid_as_image(model_path: &str) -> SceneLayerKind {
    let material = MaterialFile::from_json_str(
        r#"{ "passes": [ { "shader": "genericimage2", "blending": "translucent",
             "textures": [ "util/white" ] } ] }"#,
    )
    .ok();
    SceneLayerKind::Image {
        model_path: model_path.to_string(),
        model: ModelJsonFile::default(),
        material,
        texture_paths: vec![Some(SOLID_EFFECT_TEXTURE.to_string())],
        puppet_path: None,
    }
}

impl SceneGraph {
    /// Loads `scene_path` (normally `"scene.json"`) through `vfs`.
    ///
    /// `user_props_json` is a JSON object of current `project.json` user-property values (plain
    /// values or full property objects). `monitor_size` is used for `orthogonalprojection.auto`
    /// and perspective scenes. Missing assets are recorded in [`SceneGraph::warnings`] and the
    /// affected layer is skipped.
    pub fn load(
        vfs: &WeVirtualFileSystem,
        scene_path: &str,
        user_props_json: Option<&str>,
        monitor_size: Vec2,
    ) -> Result<SceneGraph, SceneLoadError> {
        // GIF-scene packages (`gifscene.pkg`, e.g. 843532366) ship `gifscene.json` instead.
        let mut gif_scene = scene_path.eq_ignore_ascii_case("gifscene.json");
        let text = vfs
            .read_string(scene_path)
            .or_else(|e| match scene_path {
                "scene.json" if e.kind() == std::io::ErrorKind::NotFound => {
                    gif_scene = true;
                    vfs.read_string("gifscene.json").map_err(|_| e)
                }
                _ => Err(e),
            })
            .map_err(|source| SceneLoadError::Io {
                path: scene_path.to_string(),
                source,
            })?;
        let scene = parse_scene_json(&text).map_err(|e| SceneLoadError::Scene {
            path: scene_path.to_string(),
            message: e.to_string(),
        })?;
        let user_props = match user_props_json.map(str::trim).filter(|s| !s.is_empty()) {
            Some(json) => parse_user_properties(json)
                .map_err(|e| SceneLoadError::UserProperties(e.to_string()))?,
            None => UserPropertyMap::new(),
        };

        let mut warnings = Vec::new();
        let raw = match Value::parse(text.strip_prefix('\u{feff}').unwrap_or(&text)) {
            Ok(v) => Some(v),
            Err(e) => {
                let msg = format!("{scene_path}: raw JSON re-parse failed ({e}); using defaults");
                tracing::warn!("{msg}");
                warnings.push(msg);
                None
            }
        };
        let general_raw = raw
            .as_ref()
            .and_then(|r| r.get("general"))
            .cloned()
            .unwrap_or_default();

        let mut graph = SceneGraph {
            scene_path: scene_path.to_string(),
            scene,
            general_raw,
            user_props,
            monitor_size,
            scene_size: DEFAULT_SCENE_SIZE,
            camera: CameraRuntime::default(),
            clear_color: Vec3::ZERO,
            clear_enabled: true,
            layers: Vec::new(),
            draw_order: Vec::new(),
            warnings,
            diagnostics: DiagnosticsLog::default(),
            nodes: Vec::new(),
            particles: Vec::new(),
            render_bound_keys: HashSet::new(),
            render_epoch: 0,
            animations: Vec::new(),
            zoom_timeline: None,
            effect_overrides: HashMap::new(),
            camera_objects: raw.as_ref().map(collect_camera_objects).unwrap_or_default(),
            world_dirty: false,
            anim_scratch: Vec::new(),
            pivot_scratch: Vec::new(),
        };
        let perspective = raw.is_some()
            && graph
                .general_raw
                .get("orthogonalprojection")
                .is_none_or(Value::is_null);
        graph.resolve_general(perspective);
        graph.build_nodes(vfs);
        graph.draw_order = (0..graph.layers.len()).collect();
        if let Some(raw) = &raw {
            graph.apply_attachments(vfs, raw);
        }
        if gif_scene && !perspective && graph.scene.general.orthogonalprojection.auto {
            graph.fit_gif_scene();
        }
        graph.render_bound_keys = collect_render_bound_keys(&graph.scene);
        graph.resolve_particle_overrides();
        if let Some(raw) = &raw {
            graph.collect_animations(raw);
        }
        graph.step_animations(0.0);
        graph.update_world();
        Ok(graph)
    }

    /// GIF scenes (`gifscene.json`) are one image laid out in its own pixel space with an
    /// `auto` projection; the scene is the image's extent, scaled to the screen like any scene
    /// (843532366 is a 480x300 image centered at 240,150).
    fn fit_gif_scene(&mut self) {
        let extent = self.layers.iter().fold(Vec2::ZERO, |acc, l| {
            let half = (l.transform.size * l.transform.scale.truncate()).abs() * 0.5;
            acc.max(l.transform.origin.truncate() + half)
        });
        if extent.x >= 1.0 && extent.y >= 1.0 {
            let p = &mut self.scene.general.orthogonalprojection;
            p.auto = false;
            p.width = extent.x;
            p.height = extent.y;
            self.resolve_general(false);
            self.recompute_world();
        }
    }

    fn resolve_general(&mut self, perspective: bool) {
        let props = &self.user_props;
        let general = &self.scene.general;
        let raw = &self.general_raw;
        let monitor_ok = self.monitor_size.x > 0.0 && self.monitor_size.y > 0.0;

        self.scene_size = if perspective {
            if monitor_ok {
                self.monitor_size
            } else {
                DEFAULT_SCENE_SIZE
            }
        } else if general.orthogonalprojection.auto && monitor_ok {
            self.monitor_size
        } else {
            let p = &general.orthogonalprojection;
            if p.width > 0.0 && p.height > 0.0 {
                Vec2::new(p.width, p.height)
            } else {
                DEFAULT_SCENE_SIZE
            }
        };

        let projection = if perspective {
            let cam = &self.scene.camera;
            let asset = active_camera(&self.camera_objects, &self.scene.objects, props);
            SceneProjection::Perspective {
                fov_degrees: asset
                    .and_then(|a| a.fov_degrees)
                    .or_else(|| raw_number(raw, "fov"))
                    .unwrap_or(DEFAULT_PERSPECTIVE_FOV_DEGREES),
                aspect: self.scene_size.x / self.scene_size.y.max(1.0),
                nearz: raw_number(raw, "nearz").unwrap_or(DEFAULT_PERSPECTIVE_NEARZ),
                farz: raw_number(raw, "farz").unwrap_or(DEFAULT_PERSPECTIVE_FARZ),
                eye: asset.map_or_else(
                    || parse_vec3_or(&cam.eye, Vec3::new(0.0, 0.0, 1.0)),
                    |a| a.eye,
                ),
                center: asset.map_or_else(|| parse_vec3_or(&cam.center, Vec3::ZERO), |a| a.center),
                up: asset.map_or_else(|| parse_vec3_or(&cam.up, Vec3::Y), |a| a.up),
            }
        } else {
            SceneProjection::Orthographic {
                width: self.scene_size.x,
                height: self.scene_size.y,
            }
        };

        let shake = raw_bound(raw.get("camerashake"), value_to_bool);
        let shake_amp = raw_bound(raw.get("camerashakeamplitude"), value_to_f32);
        let shake_rough = raw_bound(raw.get("camerashakeroughness"), value_to_f32);
        let shake_speed = raw_bound(raw.get("camerashakespeed"), value_to_f32);
        let zoom = raw_bound(raw.get("zoom"), value_to_f32);

        self.camera = CameraRuntime {
            projection,
            zoom: opt_f32(&zoom, props, 1.0),
            parallax_enabled: opt_bool(&general.cameraparallax, props, false),
            parallax_amount: opt_f32(
                &general.cameraparallaxamount,
                props,
                DEFAULT_PARALLAX_AMOUNT,
            ),
            parallax_delay: opt_f32(&general.cameraparallaxdelay, props, DEFAULT_PARALLAX_DELAY),
            parallax_mouse_influence: opt_f32(
                &general.cameraparallaxmouseinfluence,
                props,
                DEFAULT_PARALLAX_MOUSE_INFLUENCE,
            ),
            shake_enabled: opt_bool(&shake, props, false),
            shake_amplitude: opt_f32(&shake_amp, props, DEFAULT_SHAKE_AMPLITUDE),
            shake_roughness: opt_f32(&shake_rough, props, DEFAULT_SHAKE_ROUGHNESS),
            shake_speed: opt_f32(&shake_speed, props, DEFAULT_SHAKE_SPEED),
        };
        self.clear_color =
            parse_vec3_or(&resolve_bound_value(&general.clearcolor, props), Vec3::ZERO);
        self.clear_enabled = general.clearenabled.unwrap_or(true);
    }

    fn warn(&mut self, msg: String) {
        tracing::warn!("{msg}");
        self.warnings.push(msg);
    }

    fn build_nodes(&mut self, vfs: &WeVirtualFileSystem) {
        let objects = self.scene.objects.clone();
        let mut id_to_index = HashMap::new();
        for (i, obj) in objects.iter().enumerate() {
            if let Some(id) = obj.id {
                id_to_index.entry(id).or_insert(i);
            }
        }

        // Parents by id; missing parents become roots.
        let mut parents: Vec<Option<usize>> = Vec::with_capacity(objects.len());
        for (i, obj) in objects.iter().enumerate() {
            let parent = match obj.parent {
                Some(pid) => match id_to_index.get(&pid) {
                    Some(&p) if p != i => Some(p),
                    Some(_) => {
                        self.warn(format!("object {i} ({}) is its own parent", obj.name));
                        None
                    }
                    None => {
                        self.warn(format!(
                            "object {i} ({}) has missing parent id {pid}; treated as root",
                            obj.name
                        ));
                        None
                    }
                },
                None => None,
            };
            parents.push(parent);
        }
        // Break cycles.
        for i in 0..parents.len() {
            let mut seen = HashSet::from([i]);
            let mut cur = parents[i];
            while let Some(p) = cur {
                if !seen.insert(p) {
                    let name = objects[i].name.clone();
                    self.warn(format!(
                        "object {i} ({name}) is part of a parent cycle; treated as root"
                    ));
                    parents[i] = None;
                    break;
                }
                cur = parents[p];
            }
        }

        for (i, obj) in objects.iter().enumerate() {
            let loaded = self.load_layer_kind(vfs, obj);
            let fallback_size = loaded.as_ref().map(|l| l.1).unwrap_or(Vec2::ZERO);
            let transform = resolve_transform(obj, &self.user_props, fallback_size);
            let mut node = SceneNode {
                transform: transform.clone(),
                parent: parents[i],
                world: Mat4::IDENTITY,
                layer: None,
                fallback_size,
                attachment: Vec3::ZERO,
            };
            if let Some((kind, _)) = loaded {
                let layer_index = self.layers.len();
                node.layer = Some(layer_index);
                if let SceneLayerKind::Particle { spec, .. } = &kind {
                    self.particles
                        .push((layer_index, ParticleSystemInstance::new(spec.clone())));
                }
                self.layers.push(SceneLayer {
                    object_index: i,
                    id: obj.id,
                    name: obj.name.clone(),
                    kind,
                    visible: true,
                    alpha: 1.0,
                    brightness: 1.0,
                    color: Vec3::ONE,
                    transform,
                    world_matrix: Mat4::IDENTITY,
                    parent_object: parents[i],
                    parallax_depth: obj
                        .parallax_depth
                        .as_deref()
                        .map(|d| parse_vec2_or(d, Vec2::ZERO))
                        .unwrap_or(Vec2::ZERO),
                    color_blend_mode: obj.color_blend_mode.unwrap_or(0),
                    effect_visible: vec![None; obj.effects.len()],
                    effects: obj.effects.clone(),
                    fallback_size,
                    dup_key: None,
                    texture_anim: None,
                    solid: obj.solid.unwrap_or(true),
                    removed: false,
                });
            }
            self.nodes.push(node);
        }
        let mut seen = HashSet::new();
        for l in &mut self.layers {
            let is_text = matches!(l.kind, SceneLayerKind::Text { .. });
            if !seen.insert((l.key(), is_text)) {
                l.dup_key = Some(format!("{}#dup{}", l.key(), l.object_index));
            }
        }
        for li in 0..self.layers.len() {
            self.resolve_layer_values(li);
        }
        self.recompute_world();
    }

    /// Places objects that name a parent puppet's attachment point (`"attachment": "head"`)
    /// relative to that point's bind pose (see [`crate::scene_attachment`]).
    fn apply_attachments(&mut self, vfs: &WeVirtualFileSystem, raw: &Value) {
        let Some(objects) = raw.get("objects").and_then(Value::as_array) else {
            return;
        };
        let mut cache: HashMap<String, Option<(Vec<crate::puppet::PuppetBone>, Vec<_>)>> =
            HashMap::new();
        let mut changed = false;
        for (i, obj) in objects.iter().enumerate().take(self.nodes.len()) {
            let Some(name) = obj.get("attachment").and_then(Value::as_str) else {
                continue;
            };
            let Some(parent) = self.nodes[i].parent else {
                continue;
            };
            let Some(path) = self.nodes[parent]
                .layer
                .and_then(|li| match &self.layers[li].kind {
                    SceneLayerKind::Image {
                        puppet_path: Some(path),
                        ..
                    } => Some(path.clone()),
                    _ => None,
                })
            else {
                continue;
            };
            let rig = cache.entry(path.clone()).or_insert_with(|| {
                let bytes = vfs.read_bytes(&path).ok()?;
                let mesh = truongpaper_we_formats::parse_mdl(&bytes, [0.0, 0.0]).ok()?;
                let skeleton = crate::puppet::parse_mdl_skeleton(&bytes, &mesh).ok()?;
                Some((
                    skeleton.bones,
                    crate::scene_attachment::parse_attachments(&bytes),
                ))
            });
            let point = rig.as_ref().and_then(|(bones, attachments)| {
                crate::scene_attachment::attachment_point(bones, attachments, name)
            });
            if let Some(point) = point {
                self.nodes[i].attachment = point;
                changed = true;
            }
        }
        if changed {
            self.recompute_world();
        }
    }

    fn load_layer_kind(
        &mut self,
        vfs: &WeVirtualFileSystem,
        obj: &SceneObject,
    ) -> Option<LoadedKind> {
        let label = if obj.name.is_empty() {
            obj.id.map(|i| i.to_string()).unwrap_or_default()
        } else {
            obj.name.clone()
        };
        if let Some(model_path) = obj.image.as_deref() {
            return match self.load_model_kind(vfs, model_path) {
                // A solid layer with effects runs them on a white image (tinted by `color`,
                // like any image layer): 3122339805's audio bars are an effect on a solid.
                Ok((SceneLayerKind::Solid { .. }, size)) if !obj.effects.is_empty() => {
                    Some((solid_as_image(model_path), size))
                }
                Ok(k) => Some(k),
                Err(e) => {
                    self.warn(format!("layer '{label}' skipped: {e}"));
                    self.diagnostics
                        .push(format!("Layer '{label}' skipped: asset missing or invalid"));
                    None
                }
            };
        }
        if let Some(mdl) = obj
            .model
            .as_deref()
            .filter(|m| m.to_ascii_lowercase().ends_with(".mdl"))
        {
            return Some((
                SceneLayerKind::Model {
                    mdl_path: mdl.to_string(),
                },
                Vec2::ZERO,
            ));
        }
        if let Some(path) = obj.particle.as_deref() {
            let spec = vfs
                .read_string(path)
                .map_err(|e| format!("cannot read particle {path}: {e}"))
                .and_then(|s| {
                    ParticleFile::from_json_str(&s)
                        .map_err(|e| format!("invalid particle {path}: {e}"))
                });
            return match spec {
                Ok(mut spec) => {
                    spec.resolve_children(&|p| vfs.read_string(p).ok());
                    Some((
                        SceneLayerKind::Particle {
                            path: path.to_string(),
                            spec,
                        },
                        Vec2::ZERO,
                    ))
                }
                Err(e) => {
                    self.warn(format!("layer '{label}' skipped: {e}"));
                    self.diagnostics
                        .push(format!("Layer '{label}' skipped: asset missing or invalid"));
                    None
                }
            };
        }
        if let Some(paths) = &obj.sound {
            return Some((
                SceneLayerKind::Sound {
                    paths: paths.clone(),
                    playbackmode: obj.playbackmode.clone().unwrap_or_else(|| "loop".into()),
                    volume: opt_f32(&obj.volume, &self.user_props, 1.0),
                    mintime: obj.mintime.unwrap_or(0.0),
                    maxtime: obj.maxtime.unwrap_or(0.0),
                },
                Vec2::ZERO,
            ));
        }
        if let Some(text) = &obj.text {
            return Some((
                SceneLayerKind::Text {
                    text: resolve_bound_value(text, &self.user_props),
                    style: text_style(obj, &self.user_props),
                },
                Vec2::ZERO,
            ));
        }
        let scripted = obj.origin.script().is_some()
            || obj.scale.script().is_some()
            || obj.angles.script().is_some()
            || obj.visible.script().is_some()
            || obj.alpha.script().is_some();
        if scripted {
            return Some((SceneLayerKind::Group, Vec2::ZERO));
        }
        tracing::debug!("object '{label}' has no drawable payload; kept as a transform node");
        None
    }

    fn load_model_kind(
        &self,
        vfs: &WeVirtualFileSystem,
        model_path: &str,
    ) -> Result<LoadedKind, String> {
        let norm = normalize_path(model_path);
        let is_solid_model = norm == SOLID_MODEL_PATH || norm == SOLID_DEPTHTEST_MODEL_PATH;
        let stock_utility = is_solid_model || COMPOSITION_MODEL_PATHS.contains(&norm.as_str());
        let model = match vfs.read_string(model_path) {
            Ok(text) => ModelJsonFile::from_json_str(&text)
                .map_err(|e| format!("invalid model {model_path}: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && stock_utility => {
                ModelJsonFile::default()
            }
            Err(e) => return Err(format!("cannot read model {model_path}: {e}")),
        };
        let model_size = match (model.width, model.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some(Vec2::new(w as f32, h as f32)),
            _ => None,
        };

        if model.solidlayer == Some(true) || is_solid_model || norm.ends_with(SOLID_MODEL_PATH) {
            return Ok((
                SceneLayerKind::Solid { color: Vec3::ONE },
                model_size.unwrap_or(self.scene_size),
            ));
        }

        let material = if model.material.trim().is_empty() {
            None
        } else {
            let mtext = vfs
                .read_string(&model.material)
                .map_err(|e| format!("cannot read material {}: {e}", model.material))?;
            Some(
                MaterialFile::from_json_str(&mtext)
                    .map_err(|e| format!("invalid material {}: {e}", model.material))?,
            )
        };

        let is_composition = model.passthrough == Some(true)
            || model.fullscreen == Some(true)
            || COMPOSITION_MODEL_PATHS.iter().any(|p| norm.ends_with(p));
        if is_composition {
            return Ok((
                SceneLayerKind::Composition {
                    model_path: model_path.to_string(),
                    model,
                    material,
                },
                model_size.unwrap_or(self.scene_size),
            ));
        }

        let texture_paths: Vec<Option<String>> = material
            .as_ref()
            .and_then(|m| m.passes.first())
            .map(|p| {
                p.textures
                    .iter()
                    .map(|t| {
                        t.as_deref().filter(|s| !s.is_empty()).map(|name| {
                            if name.starts_with("_rt_") {
                                name.to_string()
                            } else {
                                material_texture_path(name)
                            }
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let base_tex = texture_paths
            .first()
            .cloned()
            .flatten()
            .filter(|p| !p.starts_with("_rt_"));
        let mut size = model_size;
        if let Some(tex_path) = &base_tex {
            let asset = vfs
                .open_asset(tex_path)
                .map_err(|e| format!("cannot read texture {tex_path}: {e}"))?;
            if size.is_none() {
                // Only the header: the renderer reads the whole file once, when it decodes it.
                let head = asset.size().min(TEX_HEADER_BYTES);
                match asset.read(0..head).and_then(|b| parse_tex_header(&b)) {
                    Ok(h) if h.image_width > 0 && h.image_height > 0 => {
                        size = Some(Vec2::new(h.image_width as f32, h.image_height as f32));
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("cannot parse texture header {tex_path}: {e}"),
                }
            }
        }

        let puppet_path = model.puppet.clone();
        Ok((
            SceneLayerKind::Image {
                model_path: model_path.to_string(),
                model,
                material,
                texture_paths,
                puppet_path,
            },
            size.unwrap_or(self.scene_size),
        ))
    }

    /// Re-resolves visible/alpha/brightness/color (and kind-specific bound values) for a layer.
    fn resolve_layer_values(&mut self, li: usize) {
        let props = &self.user_props;
        let layer = &mut self.layers[li];
        let obj = &self.scene.objects[layer.object_index];
        layer.visible = resolve_bound_bool(&obj.visible, props);
        layer.alpha = resolve_bound_value(&obj.alpha, props);
        layer.brightness = resolve_bound_value(&obj.brightness, props);
        layer.color = parse_vec3_or(&resolve_bound_value(&obj.color, props), Vec3::ONE);
        match &mut layer.kind {
            SceneLayerKind::Solid { color } => *color = layer.color,
            SceneLayerKind::Sound { volume, .. } => *volume = opt_f32(&obj.volume, props, 1.0),
            SceneLayerKind::Text { text, style } => {
                if let Some(t) = &obj.text {
                    *text = resolve_bound_value(t, props);
                }
                *style = text_style(obj, props);
            }
            _ => {}
        }
    }

    /// Collects every keyframe animation on a layer property and on `general.zoom`.
    fn collect_animations(&mut self, raw: &Value) {
        self.zoom_timeline = raw
            .get("general")
            .and_then(|g| g.get("zoom"))
            .and_then(|z| z.get("animation"))
            .and_then(Timeline::parse);
        let Some(objects) = raw.get("objects").and_then(Value::as_array) else {
            return;
        };
        for (li, layer) in self.layers.iter().enumerate() {
            let Some(obj) = objects.get(layer.object_index) else {
                continue;
            };
            for prop in ScriptProperty::ALL {
                if matches!(prop, ScriptProperty::Text | ScriptProperty::Visible) {
                    continue;
                }
                if let Some(tl) = obj
                    .get(prop.as_str())
                    .and_then(|v| v.get("animation"))
                    .and_then(Timeline::parse)
                {
                    self.animations.push((li, prop, tl));
                }
            }
        }
    }

    /// Whether any property is keyframe-animated.
    pub fn has_animations(&self) -> bool {
        !self.animations.is_empty() || self.zoom_timeline.is_some()
    }

    /// Every keyframe animation on a layer property, for the script runtime.
    pub fn animation_infos(&self) -> Vec<AnimationInfo> {
        self.animations
            .iter()
            .map(|(li, prop, tl)| AnimationInfo {
                layer: self.layers[*li].key(),
                property: prop.as_str().to_string(),
                name: tl.name.clone(),
                fps: tl.fps,
                length: tl.length,
                mode: match tl.mode {
                    TimelineMode::Loop => 0,
                    TimelineMode::Mirror => 1,
                    TimelineMode::Single => 2,
                },
                playing: tl.state.playing,
            })
            .collect()
    }

    /// Script playback control of the animation on `property` of layer `layer_key`. Returns
    /// `false` when there is no such animation.
    pub fn set_animation_state(
        &mut self,
        layer_key: &str,
        property: &str,
        state: TimelineState,
    ) -> bool {
        let Some(li) = self.find_layer(layer_key) else {
            return false;
        };
        let Some(prop) = ScriptProperty::parse(property) else {
            return false;
        };
        match self
            .animations
            .iter_mut()
            .find(|(l, p, _)| *l == li && *p == prop)
        {
            Some((_, _, tl)) => {
                tl.state = state;
                true
            }
            None => false,
        }
    }

    /// Script effect visibility (`getEffect(..).visible`). Bumps [`Self::render_epoch`] when the
    /// effect turns on or off, so the renderer rebuilds the layer's effect chain.
    pub fn set_effect_visible(&mut self, layer_key: &str, effect: usize, visible: bool) -> bool {
        let Some(li) = self.find_layer(layer_key) else {
            return false;
        };
        let props = &self.user_props;
        let layer = &mut self.layers[li];
        if effect >= layer.effect_visible.len() {
            return false;
        }
        let was = layer.effect_on(effect, props);
        layer.effect_visible[effect] = Some(visible);
        if was != visible {
            self.render_epoch += 1;
        }
        true
    }

    /// Script sprite-sheet playback of layer `layer_key` (`None`: back to the scene clock).
    pub fn set_texture_animation(&mut self, layer_key: &str, state: Option<TextureAnimState>) {
        if let Some(li) = self.find_layer(layer_key) {
            self.layers[li].texture_anim = state;
        }
    }

    /// `thisScene.destroyLayer()`: the layer (and what hangs below it) is never drawn again.
    pub fn remove_layer(&mut self, layer_key: &str) -> bool {
        match self.find_layer(layer_key) {
            Some(li) if !self.layers[li].removed => {
                self.layers[li].removed = true;
                true
            }
            _ => false,
        }
    }

    /// Draw order and hit order share this list. GPU plans and script slots keep
    /// referring to their original indices even after a layer moves.
    pub fn draw_order(&self) -> &[usize] {
        &self.draw_order
    }

    pub fn sort_layer(&mut self, layer: &str, anchor: &str, after: bool) {
        let (Some(li), Some(other)) = (self.find_layer(layer), self.find_layer(anchor)) else {
            return;
        };
        if li == other {
            return;
        }
        let Some(from) = self.draw_order.iter().position(|i| *i == li) else {
            return;
        };
        self.draw_order.remove(from);
        let to = self
            .draw_order
            .iter()
            .position(|i| *i == other)
            .map_or(self.draw_order.len(), |i| i + usize::from(after));
        self.draw_order.insert(to, li);
    }

    /// Whether the cursor (`[0,1]`, top-left origin) is over layer `li`'s quad as drawn, with
    /// its transform, parents, parallax and the camera. Layers without a size never hit.
    pub fn layer_hit(&self, li: usize, camera: &CameraState, cursor_norm: Vec2) -> bool {
        let Some(layer) = self.layers.get(li) else {
            return false;
        };
        let half = layer.transform.size * 0.5;
        if !half.is_finite() || half.min_element() <= 0.0 || !cursor_norm.is_finite() {
            return false;
        }
        // No determinant threshold: orthographic depth ranges make it tiny but valid.
        let mvp = self.layer_pass_matrices(li, camera).model_view_projection;
        if mvp.determinant() == 0.0 {
            return false;
        }
        let inv = mvp.inverse();
        let ndc = Vec2::new(cursor_norm.x * 2.0 - 1.0, 1.0 - cursor_norm.y * 2.0);
        // The cursor ray in layer space, cut with the quad's plane (z = 0).
        let a = inv.project_point3(ndc.extend(0.0));
        let b = inv.project_point3(ndc.extend(1.0));
        let d = b - a;
        if d.z.abs() < 1e-6 || !a.is_finite() || !b.is_finite() {
            return false;
        }
        let p = a + d * (-a.z / d.z);
        p.x.abs() <= half.x && p.y.abs() <= half.y
    }

    /// Applies every keyframe animation at `seconds` after the scene started. World matrices
    /// are refreshed by the next [`Self::update_world`].
    pub fn step_animations(&mut self, seconds: f64) {
        let mut comps = std::mem::take(&mut self.anim_scratch);
        if let Some(tl) = &self.zoom_timeline {
            tl.sample_into(seconds, &mut comps);
            if let Some(z) = comps.first().copied().filter(|z| *z > 0.0) {
                self.camera.zoom = z;
            }
        }
        let anims = std::mem::take(&mut self.animations);
        for (li, prop, tl) in &anims {
            tl.sample_into(seconds, &mut comps);
            let (ok, moved) = self.apply_property_components(*li, *prop, &comps);
            self.world_dirty |= ok && moved;
        }
        self.animations = anims;
        self.anim_scratch = comps;
    }

    /// Recomputes world matrices if a layer transform changed since the last call. Script and
    /// animation writes only mark them stale, so a frame with many writes computes each once.
    pub fn update_world(&mut self) {
        if self.world_dirty {
            self.recompute_world();
        }
    }

    /// Copies layer transforms into the nodes and recomputes every world matrix.
    fn recompute_world(&mut self) {
        self.world_dirty = false;
        for node in &mut self.nodes {
            if let Some(li) = node.layer {
                let (src, dst) = (&self.layers[li].transform, &mut node.transform);
                dst.origin = src.origin;
                dst.scale = src.scale;
                dst.angles = src.angles;
                dst.size = src.size;
                dst.alignment.clone_from(&src.alignment);
            }
        }
        let n = self.nodes.len();
        // `pivots[i]`: the space node i's children live in (ancestor pivots, attachments and
        // its own pivot, no alignment anchor). Each node is computed once, parents first.
        let mut pivots = std::mem::take(&mut self.pivot_scratch);
        pivots.clear();
        pivots.resize(n, None);
        let mut chain = Vec::new();
        for i in 0..n {
            // Walk up to the first ancestor already computed; the length bound stops cycles.
            chain.clear();
            let mut cur = Some(i);
            while let Some(c) = cur {
                if pivots[c].is_some() || chain.len() > n {
                    break;
                }
                chain.push(c);
                cur = self.nodes[c].parent;
            }
            let mut acc = cur.and_then(|c| pivots[c]).unwrap_or(Mat4::IDENTITY);
            for &c in chain.iter().rev() {
                let attachment = self.nodes[c].attachment;
                if attachment != Vec3::ZERO {
                    acc *= Mat4::from_translation(attachment);
                }
                acc *= layer_pivot_matrix(&self.nodes[c].transform);
                pivots[c].get_or_insert(acc);
            }
        }
        for (node, pivot) in self.nodes.iter_mut().zip(&pivots) {
            let anchor = alignment_offset(&node.transform.alignment, node.transform.size);
            node.world =
                pivot.unwrap_or(Mat4::IDENTITY) * Mat4::from_translation(anchor.extend(0.0));
        }
        self.pivot_scratch = pivots;
        for node in &self.nodes {
            if let Some(li) = node.layer {
                self.layers[li].world_matrix = node.world;
            }
        }
    }

    /// World matrix of any `scene.objects` entry (including transform-only parent nodes).
    pub fn object_world_matrix(&self, object_index: usize) -> Option<Mat4> {
        self.nodes.get(object_index).map(|n| n.world)
    }

    /// Whether layer `li` is drawn: its own `visible` and that of every ancestor object (a
    /// hidden parent hides its children, as in Wallpaper Engine; 3299228616 hides per-language
    /// copies of the whole scene through their parent). Transform-only ancestors use their
    /// resolved `visible` binding.
    pub fn effective_visible(&self, li: usize) -> bool {
        let Some(layer) = self.layers.get(li) else {
            return false;
        };
        if !layer.visible || layer.removed {
            return false;
        }
        let mut cur = layer.parent_object;
        let mut hops = 0;
        while let Some(obj) = cur {
            hops += 1;
            if hops > self.nodes.len() {
                break;
            }
            let Some(node) = self.nodes.get(obj) else {
                break;
            };
            let visible = match node.layer {
                Some(pl) => self.layers[pl].visible && !self.layers[pl].removed,
                None => self
                    .scene
                    .objects
                    .get(obj)
                    .is_none_or(|o| resolve_bound_bool(&o.visible, &self.user_props)),
            };
            if !visible {
                return false;
            }
            cur = node.parent;
        }
        true
    }

    /// Resolved parent (`scene.objects` index) of any `scene.objects` entry.
    pub fn object_parent(&self, object_index: usize) -> Option<usize> {
        self.nodes.get(object_index).and_then(|n| n.parent)
    }

    /// Name and local transform of any `scene.objects` entry (including transform-only groups).
    pub fn object_node(&self, object_index: usize) -> Option<(&str, &LayerTransform)> {
        let obj = self.scene.objects.get(object_index)?;
        let node = self.nodes.get(object_index)?;
        Some((obj.name.as_str(), &node.transform))
    }

    /// Index of the first layer whose name (or id string) equals `key`.
    pub fn find_layer(&self, key: &str) -> Option<usize> {
        self.layers
            .iter()
            .position(|l| l.name == key)
            .or_else(|| self.layers.iter().position(|l| l.key() == key))
            .or_else(|| {
                self.layers
                    .iter()
                    .position(|l| l.id.map(|i| i.to_string()).as_deref() == Some(key))
            })
    }

    /// Layer index a `text` script targets: the first text layer called `key`. Wallpapers often
    /// reuse one name for a picture and its clock (scene 2187171045), so a plain name lookup
    /// would hand the clock string to the picture.
    pub fn find_text_layer(&self, key: &str) -> Option<usize> {
        self.layers
            .iter()
            .position(|l| matches!(l.kind, SceneLayerKind::Text { .. }) && l.key() == key)
            .or_else(|| self.find_layer(key))
    }

    /// View-projection for an eye offset in scene units.
    pub fn view_projection(&self, eye_offset: Vec2) -> Mat4 {
        match self.camera.projection {
            SceneProjection::Orthographic { width, height } => {
                let center = Vec3::new(width * 0.5, height * 0.5, 0.0);
                let zoom = if self.camera.zoom > 0.0 && self.camera.zoom.is_finite() {
                    self.camera.zoom
                } else {
                    1.0
                };
                scene_orthographic_projection(width, height)
                    * Mat4::from_translation(center)
                    * Mat4::from_scale(Vec3::new(zoom, zoom, 1.0))
                    * Mat4::from_translation(-center)
                    * Mat4::from_translation(Vec3::new(-eye_offset.x, -eye_offset.y, 0.0))
            }
            SceneProjection::Perspective {
                fov_degrees,
                aspect,
                nearz,
                farz,
                eye,
                center,
                up,
            } => {
                let off = Vec3::new(eye_offset.x, eye_offset.y, 0.0);
                Mat4::perspective_rh(fov_degrees.to_radians(), aspect, nearz, farz)
                    * Mat4::look_at_rh(eye + off, center + off, up)
            }
        }
    }

    /// Per-pass matrices for layer `index` (`g_ModelViewProjectionMatrix` etc.), including the
    /// parent chain, parallax (scaled by the layer's `parallaxDepth`) and camera shake.
    pub fn layer_pass_matrices(&self, index: usize, camera: &CameraState) -> PassMatrices {
        let Some(layer) = self.layers.get(index) else {
            return build_pass_matrices(self.scene_size, &LayerTransform::default(), Vec2::ZERO);
        };
        let eye = camera.eye_offset(layer.parallax_depth, self.scene_size);
        let base = build_pass_matrices(self.scene_size, &layer.transform, eye);
        let simple_ortho = matches!(self.camera.projection, SceneProjection::Orthographic { width, height }
            if Vec2::new(width, height) == self.scene_size)
            && self.camera.zoom == 1.0;
        let view_projection = if simple_ortho {
            base.view_projection
        } else {
            self.view_projection(eye)
        };
        let model = layer.world_matrix;
        if view_projection == base.view_projection && model == base.model {
            return base;
        }
        let mvp = view_projection * model;
        PassMatrices {
            model_view_projection: mvp,
            model_view_projection_inverse: mvp.inverse(),
            model,
            model_inverse: model.inverse(),
            view_projection,
        }
    }

    /// Every scripted property (Form D) on every layer.
    pub fn property_scripts(&self) -> Vec<PropertyScriptSlot> {
        let mut out = Vec::new();
        for layer in &self.layers {
            let obj = &self.scene.objects[layer.object_index];
            let key = layer.key();
            let user_props = &self.user_props;
            let mut push = |prop: &str,
                            script: Option<&str>,
                            sp: Option<&HashMap<String, serde_json::Value>>,
                            initial: String| {
                if let Some(script) = script {
                    let resolved: serde_json::Map<String, serde_json::Value> = sp
                        .into_iter()
                        .flatten()
                        .map(|(k, v)| (k.clone(), resolve_json_binding(v, user_props)))
                        .collect();
                    out.push(PropertyScriptSlot {
                        slot_key: format!("{key}/{prop}"),
                        layer_name: layer.name.clone(),
                        property: prop.to_string(),
                        script: script.to_string(),
                        initial_value: initial,
                        script_properties_json: serde_json::Value::Object(resolved).to_string(),
                    });
                }
            };
            push(
                ScriptProperty::Origin.as_str(),
                obj.origin.script(),
                obj.origin.script_properties(),
                obj.origin.default_value().clone(),
            );
            push(
                ScriptProperty::Scale.as_str(),
                obj.scale.script(),
                obj.scale.script_properties(),
                obj.scale.default_value().clone(),
            );
            push(
                ScriptProperty::Angles.as_str(),
                obj.angles.script(),
                obj.angles.script_properties(),
                fmt_vec3(
                    layer
                        .transform
                        .angles
                        .to_array()
                        .map(f32::to_degrees)
                        .into(),
                ),
            );
            push(
                ScriptProperty::Alpha.as_str(),
                obj.alpha.script(),
                obj.alpha.script_properties(),
                obj.alpha.default_value().to_string(),
            );
            push(
                ScriptProperty::Visible.as_str(),
                obj.visible.script(),
                obj.visible.script_properties(),
                obj.visible.default_value().to_string(),
            );
            push(
                ScriptProperty::Color.as_str(),
                obj.color.script(),
                obj.color.script_properties(),
                obj.color.default_value().clone(),
            );
            if let Some(size) = &obj.size {
                push(
                    ScriptProperty::Size.as_str(),
                    size.script(),
                    size.script_properties(),
                    size.default_value().clone(),
                );
            }
            push(
                ScriptProperty::Brightness.as_str(),
                obj.brightness.script(),
                obj.brightness.script_properties(),
                obj.brightness.default_value().to_string(),
            );
            if let Some(text) = &obj.text {
                push(
                    ScriptProperty::Text.as_str(),
                    text.script(),
                    text.script_properties(),
                    text.default_value().clone(),
                );
            }
            // Scripted effect constants (`constantshadervalues`): run so their `init`/`update`
            // side effects (shared state) happen, as in Wallpaper Engine.
            for (ei, effect) in obj.effects.iter().enumerate() {
                // A script can both change thisLayer and return the effect's own visibility.
                push(
                    &format!("effectvisible.{ei}"),
                    effect.visible.script(),
                    effect.visible.script_properties(),
                    effect.visible.default_value().to_string(),
                );
                for (pi, pass) in effect.passes.iter().enumerate() {
                    let mut names: Vec<&String> = pass.constantshadervalues.keys().collect();
                    names.sort();
                    for name in names {
                        let bound = &pass.constantshadervalues[name];
                        let initial = match bound.default_value() {
                            serde_json::Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        push(
                            &effect_constant_property(ei, pi, name),
                            bound.script(),
                            bound.script_properties(),
                            initial,
                        );
                    }
                }
            }
        }
        out
    }

    /// Current value of a layer property as a SceneScript-style string.
    pub fn property_value_string(&self, layer: usize, prop: ScriptProperty) -> Option<String> {
        let l = self.layers.get(layer)?;
        Some(match prop {
            ScriptProperty::Origin => fmt_vec3(l.transform.origin),
            ScriptProperty::Scale => fmt_vec3(l.transform.scale),
            ScriptProperty::Angles => {
                fmt_vec3(l.transform.angles.to_array().map(f32::to_degrees).into())
            }
            ScriptProperty::Alpha => l.alpha.to_string(),
            ScriptProperty::Visible => l.visible.to_string(),
            ScriptProperty::Color => fmt_vec3(l.color),
            ScriptProperty::Size => fmt_vec2(l.transform.size),
            ScriptProperty::Brightness => l.brightness.to_string(),
            ScriptProperty::Text => match &l.kind {
                SceneLayerKind::Text { text, .. } => text.clone(),
                _ => return None,
            },
        })
    }

    /// Applies a stringified SceneScript return value to `slot_key` (`"<layer>/<property>"`).
    /// Vectors accept `"x y z"` strings, JSON arrays or `{x,y,z}` objects (missing components
    /// keep their current value), numbers parse as `f32`, and `visible` accepts
    /// `"true"`/`"false"` or a number. Returns `false` for unknown slots or unparsable values.
    pub fn apply_script_output(&mut self, slot_key: &str, value: &str) -> bool {
        let Some((layer_key, prop_name)) = slot_key.rsplit_once('/') else {
            return false;
        };
        if prop_name.starts_with("effect.") {
            return self.apply_effect_constant_output(layer_key, prop_name, value);
        }
        if let Some(index) = prop_name.strip_prefix("effectvisible.") {
            let Ok(index) = index.parse::<usize>() else {
                return false;
            };
            let visible = match value.trim() {
                "true" => true,
                "false" => false,
                raw => match raw.parse::<f32>() {
                    Ok(n) if n.is_finite() => n != 0.0,
                    _ => return false,
                },
            };
            return self.set_effect_visible(layer_key, index, visible);
        }
        let Some(prop) = ScriptProperty::parse(prop_name) else {
            return false;
        };
        let li = if prop == ScriptProperty::Text {
            self.find_text_layer(layer_key)
        } else {
            self.find_layer(layer_key)
        };
        let Some(li) = li else {
            return false;
        };
        let (ok, transform_changed) = self.apply_property_value(li, prop, value);
        self.world_dirty |= transform_changed;
        ok
    }

    /// Stores a script's value for the effect constant named by `prop_name`
    /// (`effect.<effect>.<pass>.<constant>`); the renderer reads it every frame.
    fn apply_effect_constant_output(
        &mut self,
        layer_key: &str,
        prop_name: &str,
        value: &str,
    ) -> bool {
        let mut parts = prop_name.splitn(4, '.');
        parts.next();
        let (Some(ei), Some(pi), Some(name)) = (
            parts.next().and_then(|s| s.parse::<usize>().ok()),
            parts.next().and_then(|s| s.parse::<usize>().ok()),
            parts.next(),
        ) else {
            return false;
        };
        let Some(li) = self.find_layer(layer_key) else {
            return false;
        };
        let Some(pass) = self.layers[li]
            .effects
            .get(ei)
            .and_then(|e| e.passes.get(pi))
        else {
            return false;
        };
        let Some(constant) = pass
            .constantshadervalues
            .keys()
            .find(|k| k.replace('/', "_") == name)
            .cloned()
        else {
            return false;
        };
        let Some(v) = script_value_to_json(value) else {
            return false;
        };
        self.effect_overrides
            .entry((li, ei, pi))
            .or_default()
            .insert(constant, v);
        true
    }

    /// Script-driven constants of one effect pass (`None` when no script drives it).
    pub fn effect_constant_overrides(
        &self,
        layer: usize,
        effect: usize,
        pass: usize,
    ) -> Option<&HashMap<String, Value>> {
        self.effect_overrides.get(&(layer, effect, pass))
    }

    /// Applies a stringified value to property `prop` of layer `li`. Returns
    /// `(applied, transform_changed)`; the caller recomputes world matrices.
    fn apply_property_value(
        &mut self,
        li: usize,
        prop: ScriptProperty,
        value: &str,
    ) -> (bool, bool) {
        let raw = value.trim().trim_matches('"');
        let layer = &mut self.layers[li];
        if prop == ScriptProperty::Text {
            return match &mut layer.kind {
                SceneLayerKind::Text { text, .. } => {
                    *text = value.to_string();
                    (true, false)
                }
                _ => (false, false),
            };
        }
        match prop {
            ScriptProperty::Origin
            | ScriptProperty::Scale
            | ScriptProperty::Angles
            | ScriptProperty::Size
            | ScriptProperty::Color => {
                let mut comps = parse_script_components(value);
                if prop == ScriptProperty::Angles {
                    for angle in &mut comps {
                        *angle = angle.to_radians();
                    }
                }
                self.apply_property_components(li, prop, &comps)
            }
            ScriptProperty::Alpha | ScriptProperty::Brightness => match raw.parse::<f32>() {
                Ok(n) => self.apply_property_components(li, prop, &[n]),
                Err(_) => (false, false),
            },
            ScriptProperty::Text => (false, false),
            ScriptProperty::Visible => {
                layer.visible = match raw {
                    "true" => true,
                    "false" => false,
                    other => match other.parse::<f32>() {
                        Ok(n) => n != 0.0,
                        Err(_) => return (false, false),
                    },
                };
                (true, false)
            }
        }
    }

    /// Numeric form of [`Self::apply_property_value`] (keyframe animations use it directly).
    /// Text is not numeric and is rejected.
    fn apply_property_components(
        &mut self,
        li: usize,
        prop: ScriptProperty,
        comps: &[f32],
    ) -> (bool, bool) {
        let Some(layer) = self.layers.get_mut(li) else {
            return (false, false);
        };
        let Some(&first) = comps.first() else {
            return (false, false);
        };
        let mut transform_changed = false;
        match prop {
            ScriptProperty::Origin | ScriptProperty::Scale | ScriptProperty::Angles => {
                // A script returning a bare number for `scale` scales uniformly.
                let uniform = [first; 3];
                let comps = if prop == ScriptProperty::Scale && comps.len() == 1 {
                    &uniform[..]
                } else {
                    comps
                };
                let slot = match prop {
                    ScriptProperty::Origin => &mut layer.transform.origin,
                    ScriptProperty::Scale => &mut layer.transform.scale,
                    _ => &mut layer.transform.angles,
                };
                *slot = apply_components3(*slot, comps);
                transform_changed = true;
            }
            ScriptProperty::Size => {
                layer.transform.size = apply_components2(layer.transform.size, comps);
                transform_changed = true;
            }
            ScriptProperty::Color => {
                layer.color = apply_components3(layer.color, comps);
                if let SceneLayerKind::Solid { color } = &mut layer.kind {
                    *color = layer.color;
                }
            }
            ScriptProperty::Alpha | ScriptProperty::Brightness => {
                if !first.is_finite() {
                    return (false, false);
                }
                if prop == ScriptProperty::Alpha {
                    layer.alpha = first;
                } else {
                    layer.brightness = first;
                }
            }
            ScriptProperty::Text => return (false, false),
            ScriptProperty::Visible => layer.visible = first != 0.0,
        }
        (true, transform_changed)
    }

    /// `thisLayer` write-back from SceneScript. Returns `false` when no layer matches `name`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_layer_state(
        &mut self,
        name: &str,
        origin: Vec3,
        scale: Vec3,
        angles: Vec3,
        size: Vec2,
        color: Vec3,
        alpha: f32,
        visible: bool,
    ) -> bool {
        let Some(li) = self.find_layer(name) else {
            return false;
        };
        let layer = &mut self.layers[li];
        layer.transform.origin = origin;
        layer.transform.scale = scale;
        layer.transform.angles = angles;
        layer.transform.size = size;
        layer.color = color;
        layer.alpha = alpha;
        layer.visible = visible;
        if let SceneLayerKind::Solid { color: c } = &mut layer.kind {
            *c = color;
        }
        self.world_dirty = true;
        true
    }

    /// `thisLayer.text` write-back from SceneScript. Returns `true` when the layer is a text
    /// layer and the string changed.
    pub fn apply_layer_text(&mut self, name: &str, new_text: &str) -> bool {
        let Some(li) = self.find_text_layer(name) else {
            return false;
        };
        match &mut self.layers[li].kind {
            SceneLayerKind::Text { text, .. } if text != new_text => {
                *text = new_text.to_string();
                true
            }
            _ => false,
        }
    }

    /// Merges changed user-property values (JSON object) into the current set and re-resolves
    /// every bound value (layer transforms, visibility, alpha, colors, camera, clear color).
    pub fn apply_user_properties(&mut self, json: &str) -> Result<(), SceneLoadError> {
        let changed = parse_user_properties(json)
            .map_err(|e| SceneLoadError::UserProperties(e.to_string()))?;
        if changed
            .keys()
            .any(|k| self.render_bound_keys.contains(k.as_str()))
        {
            self.render_epoch += 1;
        }
        for (key, value) in changed {
            if value.is_null() {
                self.user_props.remove(&key);
            } else {
                self.user_props.insert(key, value);
            }
        }
        self.resolve_particle_overrides();
        let perspective = self.camera.projection.is_perspective();
        self.resolve_general(perspective);
        for i in 0..self.nodes.len() {
            let fallback = self.nodes[i].fallback_size;
            let t = resolve_transform(&self.scene.objects[i], &self.user_props, fallback);
            self.nodes[i].transform = t.clone();
            if let Some(li) = self.nodes[i].layer {
                self.layers[li].transform = t;
            }
        }
        for li in 0..self.layers.len() {
            self.resolve_layer_values(li);
        }
        self.recompute_world();
        Ok(())
    }

    /// Counter bumped whenever a changed user property feeds a binding the renderer bakes into
    /// its GPU plans (effect visibility / shader constants, bloom). The host calls
    /// `SceneRenderer::load` again when this differs from the value at the last load.
    pub fn render_epoch(&self) -> u64 {
        self.render_epoch
    }

    /// Resolves every particle layer's `instanceoverride` against the current user properties.
    fn resolve_particle_overrides(&mut self) {
        for (li, inst) in &mut self.particles {
            let obj = &self.scene.objects[self.layers[*li].object_index];
            let mut ov = ParticleOverrides::default();
            for (key, raw) in obj.instanceoverride.iter().flatten() {
                let v = resolve_json_binding(raw, &self.user_props);
                let num = |v: &serde_json::Value| {
                    v.as_f64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                        .map(|n| n as f32)
                        .filter(|n| n.is_finite())
                };
                match key.as_str() {
                    "count" => ov.count = num(&v).unwrap_or(1.0),
                    "rate" => ov.rate = num(&v).unwrap_or(1.0),
                    "size" => ov.size = num(&v).unwrap_or(1.0),
                    "alpha" => ov.alpha = num(&v).unwrap_or(1.0),
                    "lifetime" => ov.lifetime = num(&v).unwrap_or(1.0),
                    "speed" => ov.speed = num(&v).unwrap_or(1.0),
                    "brightness" => ov.brightness = num(&v).unwrap_or(1.0),
                    "colorn" => {
                        if let serde_json::Value::String(s) = &v {
                            ov.color = parse_vec3_or(s, Vec3::ONE);
                        }
                    }
                    _ => {}
                }
            }
            inst.set_overrides(ov);
        }
    }

    /// Steps every particle system of a visible layer. `cursor_world` is in scene units and is
    /// converted into each layer's local space for cursor-bound control points.
    pub fn step_particles(&mut self, dt: f32, cursor_world: Vec2) {
        let mut particles = std::mem::take(&mut self.particles);
        for (li, inst) in &mut particles {
            // Also skips layers hidden through a hidden parent group.
            if !self.effective_visible(*li) {
                continue;
            }
            let inv = self.layers[*li].world_matrix.inverse();
            let local = if inv.is_finite() {
                inv.transform_point3(cursor_world.extend(0.0))
            } else {
                cursor_world.extend(0.0)
            };
            inst.step(dt, local);
        }
        self.particles = particles;
    }

    /// Particle system of a particle layer.
    pub fn particle_system(&self, layer: usize) -> Option<&ParticleSystemInstance> {
        self.particles
            .iter()
            .find(|(li, _)| *li == layer)
            .map(|(_, p)| p)
    }

    /// `(layer index, system)` for every particle layer.
    pub fn particle_systems(&self) -> impl Iterator<Item = (usize, &ParticleSystemInstance)> {
        self.particles.iter().map(|(li, p)| (*li, p))
    }
}

/// Slot property name of a scripted effect constant: `effect.<effect>.<pass>.<constant>`.
pub fn effect_constant_property(effect: usize, pass: usize, constant: &str) -> String {
    format!("effect.{effect}.{pass}.{}", constant.replace('/', "_"))
}

/// User property names used by bindings the renderer bakes into its GPU plans.
fn collect_render_bound_keys(scene: &SceneFile) -> HashSet<String> {
    let mut keys = HashSet::new();
    let mut add = |name: Option<&str>| {
        if let Some(n) = name {
            keys.insert(n.to_string());
        }
    };
    for obj in &scene.objects {
        for effect in &obj.effects {
            add(effect.visible.user_property_name());
            for pass in &effect.passes {
                for bound in pass.constantshadervalues.values() {
                    add(bound.user_property_name());
                }
            }
        }
    }
    let g = &scene.general;
    add(g.bloom.as_ref().and_then(|b| b.user_property_name()));
    add(g
        .bloomstrength
        .as_ref()
        .and_then(|b| b.user_property_name()));
    add(g
        .bloomthreshold
        .as_ref()
        .and_then(|b| b.user_property_name()));
    keys
}
