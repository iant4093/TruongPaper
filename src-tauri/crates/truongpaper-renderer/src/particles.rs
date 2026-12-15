//! CPU particle simulation & vertex builders.
//!
//! Deviations from the doc listing:
//! - `serde`/`serde_json` are not dependencies of this crate, so the `#[derive(Serialize,
//!   Deserialize)]` + `#[serde(default = ...)]` attributes are replaced by hand-written
//!   `from_json` constructors that apply the same defaults (`rate = 10`, `directions = "1 1 0"`,
//!   `length = 1`, `maxlength = 10`, everything else `Default`), and `serde_json::Value` is
//!   replaced by `crate::json::Value`.
//! - Unused `Vec2`/`Vec4` imports were dropped.

use bytemuck::{Pod, Zeroable};
use glam::Vec3;

use crate::json::Value;

/// Most live particles across one whole particle tree (all instances, all
/// depths, prewarmed included). The per-instance `maxcount` cap (10k) times
/// the 2048-instance tree budget otherwise admitted ~20M live particles
/// (~GBs) on the first frames of a crafted tree.
pub(crate) const MAX_TREE_PARTICLES: usize = 262_144;
/// Most compiled operators one particle file may apply per particle step.
/// Real presets declare a handful; an unbounded list applied to every
/// particle every step froze the frame before any count cap fired.
pub(crate) const MAX_PARTICLE_OPERATORS: usize = 128;
/// Most initializers one particle file may apply per spawn (same bound
/// rationale as [`MAX_PARTICLE_OPERATORS`]).
pub(crate) const MAX_PARTICLE_INITIALIZERS: usize = 128;
/// Most `children` entries one particle file may carry (mirrors the parser
/// caps elsewhere): a 10k-entry child file built per instance retained
/// cloned spec strings by the gigabyte.
pub(crate) const MAX_PARTICLE_CHILDREN: usize = 64;
/// Most `emitter` entries one particle file may carry. Real WE presets
/// declare a single emitter (rarely a few); entries past this cap are
/// dropped at parse — an uncapped list was iterated per step and per
/// instance creation, freezing on a crafted file.
pub(crate) const MAX_PARTICLE_EMITTERS: usize = 256;
/// Most `controlpoint` entries one particle file may carry. Real WE
/// presets declare at most the 8 addressable points (ids 0..7); the
/// list is iterated per step (cursor-bound points) and per instance
/// creation, so it gets the same parse-time cap as emitters.
pub(crate) const MAX_PARTICLE_CONTROL_POINTS: usize = 256;
/// Most periodic-emission phase transitions ONE tree step may walk,
/// shared across every emitter of every instance in the tree (the
/// counter is threaded through `step` → `step_self`/`step_children`).
/// The old per-emitter 8192 cap multiplied by emitters × instances a
/// crafted tree could carry, so a zero-length-period forest still
/// burned seconds per frame inside the transition walk.
pub(crate) const MAX_PERIODIC_TRANSITIONS_PER_STEP: usize = 8192;

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct SpriteParticleVertex {
    pub position: [f32; 3],          // offset 0..12
    pub texcoord_rot_size: [f32; 4], // offset 12..28: (u, v, rotation.z, size)
    pub color: [f32; 4],             // offset 28..44: (r, g, b, a)
    pub velocity_life: [f32; 4],     // offset 44..60: (vx, vy, vz, normalized_age)
    pub rotation_xy: [f32; 2],       // offset 60..68: sampling uv (after sprite-sheet remap)
}
const _: () = assert!(std::mem::size_of::<SpriteParticleVertex>() == 68);

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct RopeParticleVertex {
    pub pos_start_size: [f32; 4], // offset 0..16:  (start.xyz, size_start)
    pub pos_end_len: [f32; 4],    // offset 16..32: (end.xyz, trail_length)
    pub pos_prev_tpos: [f32; 4],  // offset 32..48: (prev.xyz, trail_position)
    pub pos_after_size_end: [f32; 4], // offset 48..64: (after.xyz, size_end)
    pub color_end: [f32; 4],      // offset 64..80: (r, g, b, a)
    pub uv: [f32; 2],             // offset 80..88: (uv_x, uv_y)
    pub color_start: [f32; 4],    // offset 88..104: (r, g, b, a)
}
const _: () = assert!(std::mem::size_of::<RopeParticleVertex>() == 104);

#[derive(Debug, Clone, Default)]
pub struct ParticleFile {
    pub maxcount: u32,
    pub starttime: f32,
    pub material: String,
    pub emitter: Vec<ParticleEmitterSpec>,
    pub initializer: Vec<Value>,
    pub operator: Vec<Value>,
    pub renderer: Vec<ParticleRendererSpec>,
    pub controlpoint: Vec<ParticleControlPointSpec>,
    /// Particle `flags` (bit 0: world space, particles stay put when the system moves).
    pub flags: u32,
    /// Sprite-sheet animation cycles per particle lifetime (`sequencemultiplier`).
    pub sequence_multiplier: f32,
    /// `animationmode: "randomframe"`: each particle shows one random sheet frame for its whole
    /// life instead of playing the sequence.
    pub random_frame: bool,
    /// Child systems that follow this system's particles.
    pub children: Vec<ParticleChildSpec>,
    /// The parsed file of each entry of `children` (`None` when it could not be loaded); filled
    /// by [`ParticleFile::resolve_children`].
    pub child_files: Vec<Option<std::sync::Arc<ParticleFile>>>,
    /// `operator` compiled into typed structs on first use (shared by every instance of this
    /// file). Edit `operator` before the first step; the cache is not invalidated.
    compiled_operators: std::sync::OnceLock<std::sync::Arc<[Operator]>>,
    /// `initializer` compiled into typed structs on first use (shared
    /// by every instance, like the operators): initializers run per
    /// spawn, and their vec3 fields re-parsed from the JSON values on
    /// every spawn before this.
    compiled_initializers: std::sync::OnceLock<std::sync::Arc<[CompiledInitializer]>>,
    /// `children` as shared `Arc`s, built once per file: every instance of
    /// this file clones these `Arc`s into its child groups instead of
    /// re-cloning each spec's strings per instance.
    shared_child_specs: std::sync::OnceLock<std::sync::Arc<[std::sync::Arc<ParticleChildSpec>]>>,
}

/// How a child system is spawned from its parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParticleChildKind {
    /// One instance at a fixed offset from the parent system.
    Static,
    /// One instance per live parent particle, following it.
    EventFollow,
    /// A short burst at each parent particle's spawn position.
    EventSpawn,
    /// A short burst where each parent particle dies.
    EventDeath,
}

/// One entry of a particle file's `children` array.
#[derive(Debug, Clone)]
pub struct ParticleChildSpec {
    pub name: String,
    pub kind: ParticleChildKind,
    pub origin: Vec3,
    pub scale: Vec3,
    pub angles: Vec3,
    pub maxcount: u32,
    pub probability: f32,
}

impl ParticleChildSpec {
    pub fn from_json(v: &Value) -> Self {
        // Legacy children omit `type` and carry `flags` bit 1 (`2`) for
        // event-follow (per-parent-particle follow instances): with no
        // type key, that bit selects EventFollow instead of the Static
        // default. An explicit type always wins.
        // Only an ABSENT type (or an empty/whitespace string spelling
        // of it) counts as missing for the flags rescue below: a
        // present NON-STRING type is an explicit (unknown) type and
        // wins over the rescue, falling through to Static.
        // Wrapped spellings count by their scalar payload: a
        // `{"value": ""}` (or multi-key variant) type is missing like
        // the bare empty string, while a wrapped non-string is an
        // explicit (unknown) type and still wins over the rescue.
        let type_missing = match v.get("type") {
            None => true,
            Some(x) => matches!(
                crate::scene_assets::scalar_unwrapped(x),
                Value::String(s) if s.trim().is_empty()
            ),
        };
        let kind = match json_string(v, "type", "static")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "eventfollow" => ParticleChildKind::EventFollow,
            "eventspawn" => ParticleChildKind::EventSpawn,
            "eventdeath" => ParticleChildKind::EventDeath,
            _ if type_missing && json_u32(v, "flags", 0) & 2 != 0 => ParticleChildKind::EventFollow,
            // WE omits the key for its default kind, a single fixed instance.
            _ => ParticleChildKind::Static,
        };
        Self {
            name: json_string(v, "name", ""),
            kind,
            origin: parse_vec3_json(v.get("origin"), Vec3::ZERO),
            scale: parse_vec3_json(v.get("scale"), Vec3::ONE),
            angles: parse_vec3_json(v.get("angles"), Vec3::ZERO),
            maxcount: json_u32(v, "maxcount", 10),
            probability: json_f32(v, "probability", 1.0),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParticleEmitterSpec {
    pub name: String,
    pub rate: f32,
    pub instantaneous: u32,
    pub directions: String,
    pub distancemin: Value,
    pub distancemax: Value,
    pub origin: String,
    pub controlpoint: usize,
    /// Seconds before this emitter starts (instantaneous bursts wait
    /// too; `duration` only starts counting once the delay is over).
    pub delay: f32,
    /// Emitter lifetime in seconds once emission starts: `0` (default)
    /// means it never stops; otherwise emission stops after `duration`
    /// and already-spawned particles drain naturally.
    pub duration: f32,
    /// Emitter behaviour flags (WE): bit 1 (`2`) = limit to one particle
    /// per frame, bit 2 (`4`) = random periodic emission.
    pub flags: u32,
    /// Random-periodic-emission timing ranges in seconds (used when
    /// `flags & 4`): emission on-periods between the duration bounds,
    /// off-periods between the delay bounds.
    pub minperiodicdelay: f32,
    pub maxperiodicdelay: f32,
    pub minperiodicduration: f32,
    pub maxperiodicduration: f32,
    /// Maximum particles emitted per random-periodic on-period
    /// (`maxtoemitperperiod`, used when `flags & 4`): `0` (default)
    /// disables the cap.
    pub maxtoemitperperiod: u32,
    /// Per-axis sphere-spawn sign restriction (WE `sign`, an ivec3):
    /// component `1` forces that axis of the spawn offset positive,
    /// `-1` forces it negative, `0` leaves both sides open. Parsed from
    /// a `"x y z"` string, a scalar (all axes), or a 3-array.
    pub sign: Vec3,
    /// Sphere-spawn cone shape `0..1` (WE `cone`): `0` = whole sphere,
    /// `1` = the +X point (spawn directions restricted to a spherical
    /// cap around +X whose half-angle shrinks as the value grows).
    /// Applied to sphere spawn positions, not to emitter velocity.
    pub cone: f32,
    /// Emitter-velocity speed range (`0..0` = no emitter velocity;
    /// initializers may still set velocity).
    pub speedmin: f32,
    pub speedmax: f32,
    /// Memoised `origin`/`directions` parses (compiled once per spec,
    /// shared by every instance): `parse_vec3_str` ran per spawn on
    /// strings that never change for a given spec.
    origin_vec3_cache: std::sync::OnceLock<Vec3>,
    directions_vec3_cache: std::sync::OnceLock<Vec3>,
    /// Memoised `distancemin`/`distancemax` parses, like the origin/
    /// directions caches above: the boxrandom spawn path re-parsed the
    /// raw JSON values on every spawn before this.
    distancemin_vec3_cache: std::sync::OnceLock<Vec3>,
    distancemax_vec3_cache: std::sync::OnceLock<Vec3>,
    /// Memoised vec3-shaped classification of the distance bounds
    /// (string with >1 token / array with >1 element): the sphererandom
    /// spawn path classified them per spawn, scanning the whole
    /// bound string on every particle.
    distancemin_vec3_shaped_cache: std::sync::OnceLock<bool>,
    distancemax_vec3_shaped_cache: std::sync::OnceLock<bool>,
}

impl ParticleEmitterSpec {
    fn origin_vec3(&self) -> Vec3 {
        *self
            .origin_vec3_cache
            .get_or_init(|| parse_vec3_str(&self.origin, Vec3::ZERO))
    }

    fn directions_vec3(&self) -> Vec3 {
        *self
            .directions_vec3_cache
            .get_or_init(|| parse_vec3_str(&self.directions, Vec3::new(1.0, 1.0, 0.0)))
    }

    fn distancemin_vec3(&self) -> Vec3 {
        *self
            .distancemin_vec3_cache
            .get_or_init(|| parse_vec3_json_saturating(Some(&self.distancemin), Vec3::ZERO))
    }

    fn distancemax_vec3(&self) -> Vec3 {
        *self
            .distancemax_vec3_cache
            // WE filler default: an absent `distancemax` is the
            // planar (256, 256, 0) box, not a 100-unit cube.
            .get_or_init(|| {
                parse_vec3_json_saturating(Some(&self.distancemax), Vec3::new(256.0, 256.0, 0.0))
            })
    }

    fn distancemin_vec3_shaped(&self) -> bool {
        *self
            .distancemin_vec3_shaped_cache
            .get_or_init(|| vec3_shaped_bound(&self.distancemin))
    }

    fn distancemax_vec3_shaped(&self) -> bool {
        *self
            .distancemax_vec3_shaped_cache
            .get_or_init(|| vec3_shaped_bound(&self.distancemax))
    }
}

/// Whether a distance bound carries a vec3 spelling (string with more
/// than one token, array with more than one element). Bounded: a
/// string reads only up to its SECOND token (`nth(1)`), never a
/// full-scan token count — and callers memoise the result per spec.
fn vec3_shaped_bound(v: &Value) -> bool {
    match crate::scene_assets::scalar_unwrapped(v) {
        Value::String(s) => s.split_whitespace().nth(1).is_some(),
        Value::Array(items) => items.len() > 1,
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct ParticleRendererSpec {
    pub name: String,
    pub length: f32,
    pub maxlength: f32,
    pub subdivision: u32,
}

#[derive(Debug, Clone, Default)]
pub struct ParticleControlPointSpec {
    pub id: usize,
    pub offset: String,
    pub flags: u32, // bit 0 (1) = link to mouse cursor
    pub locktopointer: bool,
    /// Memoised `offset` parse (see `ParticleEmitterSpec`): the
    /// cursor-bound control points re-parsed their offset string on
    /// every step before this.
    offset_vec3_cache: std::sync::OnceLock<Vec3>,
}

impl ParticleControlPointSpec {
    fn offset_vec3(&self) -> Vec3 {
        *self
            .offset_vec3_cache
            .get_or_init(|| parse_vec3_str(&self.offset, Vec3::ZERO))
    }
}

/// Error returned when a particle JSON document cannot be decoded.
#[derive(Debug, thiserror::Error)]
pub enum ParticleSpecError {
    #[error("particle JSON parse error: {0}")]
    Json(#[from] crate::json::JsonError),
    #[error("particle JSON root must be an object")]
    NotAnObject,
    #[error("particle {0} entry is missing required string field `name`")]
    MissingName(&'static str),
}

fn json_f32(v: &Value, key: &str, default: f32) -> f32 {
    // Saturate overflow to the signed f32 bound (`1e300` -> `f32::MAX`)
    // instead of rejecting to the default: the value was authored, and a
    // huge rate/lifetime is that value clamped, not the preset default.
    // `{value}` wrappers unwrap first (sole, binding-shaped, and
    // multi-key failure wrappers via `scalar_unwrapped`).
    v.get(key)
        .map(crate::scene_assets::scalar_unwrapped)
        .and_then(Value::as_f64)
        .and_then(|n| (!n.is_nan()).then_some(clamp_f64_to_f32(n)))
        .unwrap_or(default)
}

fn json_u32(v: &Value, key: &str, default: u32) -> u32 {
    v.get(key)
        .map(crate::scene_assets::scalar_unwrapped)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .map(|n| n.max(0.0) as u32)
        .unwrap_or(default)
}

fn json_string(v: &Value, key: &str, default: &str) -> String {
    v.get(key)
        .map(crate::scene_assets::scalar_unwrapped)
        .and_then(Value::as_str)
        .unwrap_or(default)
        .to_string()
}

fn json_array<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    // Whole-field `{value}` / multi-key failure unwrap: a list held
    // behind `{"value": […], "extra": …}` is the authored list. This
    // is a LIST position, so it must not use `scalar_unwrapped`'s
    // sole-element-array step — a genuine one-element list (one
    // emitter, one initializer) collapsed to its element and the
    // whole list read as empty.
    let raw = v.get(key).map(crate::scene_assets::unwrap_value);
    let raw = match raw {
        Some(u @ Value::Object(_)) => Some(crate::scene_assets::failure_value_member_unwrap(u)),
        other => other,
    };
    match raw {
        Some(Value::Array(items)) => items,
        _ => &[],
    }
}

/// WE emitter `sign` (ivec3): parsed from a `"x y z"` string, a scalar
/// (applied to every axis), or a numeric array; each component is
/// normalised to its signum (`-1`/`0`/`1`), the only values the
/// per-axis spawn restriction reads. Absent = `(0, 0, 0)` (both sides
/// of every axis open).
fn parse_sign_json(v: Option<&Value>) -> Vec3 {
    let norm = |x: f64| {
        if x > 0.0 {
            1.0
        } else if x < 0.0 {
            -1.0
        } else {
            0.0
        }
    };
    let from_parts = |parts: [f64; 3]| {
        Vec3::new(
            norm(parts[0]) as f32,
            norm(parts[1]) as f32,
            norm(parts[2]) as f32,
        )
    };
    match v {
        Some(Value::String(s)) => {
            let mut parts = [0.0f64; 3];
            let mut n = 0usize;
            for tok in s.split_whitespace().take(3) {
                if let Ok(x) = tok.parse::<f64>() {
                    parts[n] = x;
                    n += 1;
                }
            }
            from_parts(parts)
        }
        Some(Value::Number(n) | Value::BigNumber(n, _)) => {
            let f = if n.is_finite() { *n } else { 0.0 };
            from_parts([f, f, f])
        }
        Some(Value::Array(items)) => {
            let mut parts = [0.0f64; 3];
            for (slot, item) in parts.iter_mut().zip(items.iter()) {
                // Elements unwrap like every other scalar field
                // (`{"value": -1}` or a numeric string reads as -1).
                let x = match crate::scene_assets::scalar_unwrapped(item) {
                    Value::Number(n) | Value::BigNumber(n, _) => Some(*n),
                    Value::String(s) => s.trim().parse::<f64>().ok(),
                    _ => None,
                };
                if let Some(x) = x.filter(|x| x.is_finite()) {
                    *slot = x;
                }
            }
            from_parts(parts)
        }
        Some(other) => {
            // Wrapped spellings (`{"value": …}`) unwrap like other fields.
            let inner = other.get("value").unwrap_or(other);
            if std::ptr::eq(inner, other) {
                Vec3::ZERO
            } else {
                parse_sign_json(Some(inner))
            }
        }
        None => Vec3::ZERO,
    }
}

impl Default for ParticleEmitterSpec {
    /// Mirrors the doc's `#[serde(default = ...)]` values (`rate = 10`, `directions = "1 1 0"`).
    fn default() -> Self {
        Self {
            name: String::new(),
            rate: 10.0,
            instantaneous: 0,
            // WE filler default is planar (1, 1, 0): absent
            // `directions` zeroes the z spawn offset.
            directions: "1 1 0".into(),
            distancemin: Value::Null,
            distancemax: Value::Null,
            origin: String::new(),
            controlpoint: 0,
            delay: 0.0,
            duration: 0.0,
            flags: 0,
            minperiodicdelay: 1.0,
            maxperiodicdelay: 2.0,
            minperiodicduration: 2.0,
            maxperiodicduration: 3.0,
            maxtoemitperperiod: 0,
            sign: Vec3::ZERO,
            cone: 0.0,
            speedmin: 0.0,
            speedmax: 0.0,
            origin_vec3_cache: std::sync::OnceLock::new(),
            directions_vec3_cache: std::sync::OnceLock::new(),
            distancemin_vec3_cache: std::sync::OnceLock::new(),
            distancemax_vec3_cache: std::sync::OnceLock::new(),
            distancemin_vec3_shaped_cache: std::sync::OnceLock::new(),
            distancemax_vec3_shaped_cache: std::sync::OnceLock::new(),
        }
    }
}

impl ParticleEmitterSpec {
    pub fn from_json(v: &Value) -> Result<Self, ParticleSpecError> {
        let d = Self::default();
        Ok(Self {
            name: v
                .get("name")
                .map(crate::scene_assets::scalar_unwrapped)
                .and_then(Value::as_str)
                .ok_or(ParticleSpecError::MissingName("emitter"))?
                .to_string(),
            rate: json_f32(v, "rate", d.rate),
            instantaneous: json_u32(v, "instantaneous", d.instantaneous),
            directions: json_string(v, "directions", &d.directions),
            distancemin: v.get("distancemin").cloned().unwrap_or_default(),
            distancemax: v.get("distancemax").cloned().unwrap_or_default(),
            origin: json_string(v, "origin", ""),
            controlpoint: json_u32(v, "controlpoint", 0) as usize,
            delay: json_f32(v, "delay", d.delay),
            duration: json_f32(v, "duration", d.duration),
            flags: json_u32(v, "flags", d.flags),
            minperiodicdelay: json_f32(v, "minperiodicdelay", d.minperiodicdelay),
            maxperiodicdelay: json_f32(v, "maxperiodicdelay", d.maxperiodicdelay),
            minperiodicduration: json_f32(v, "minperiodicduration", d.minperiodicduration),
            maxperiodicduration: json_f32(v, "maxperiodicduration", d.maxperiodicduration),
            maxtoemitperperiod: json_u32(v, "maxtoemitperperiod", d.maxtoemitperperiod),
            sign: parse_sign_json(v.get("sign")),
            cone: json_f32(v, "cone", d.cone),
            speedmin: json_f32(v, "speedmin", d.speedmin),
            speedmax: json_f32(v, "speedmax", d.speedmax),
            origin_vec3_cache: std::sync::OnceLock::new(),
            directions_vec3_cache: std::sync::OnceLock::new(),
            distancemin_vec3_cache: std::sync::OnceLock::new(),
            distancemax_vec3_cache: std::sync::OnceLock::new(),
            distancemin_vec3_shaped_cache: std::sync::OnceLock::new(),
            distancemax_vec3_shaped_cache: std::sync::OnceLock::new(),
        })
    }
}

impl Default for ParticleRendererSpec {
    /// Mirrors the doc's `#[serde(default = ...)]` values (`length = 1`, `maxlength = 10`).
    fn default() -> Self {
        Self {
            name: String::new(),
            length: 1.0,
            maxlength: 10.0,
            subdivision: 0,
        }
    }
}

impl ParticleRendererSpec {
    pub fn from_json(v: &Value) -> Result<Self, ParticleSpecError> {
        let d = Self::default();
        Ok(Self {
            name: v
                .get("name")
                .map(crate::scene_assets::scalar_unwrapped)
                .and_then(Value::as_str)
                .ok_or(ParticleSpecError::MissingName("renderer"))?
                .to_string(),
            length: json_f32(v, "length", d.length),
            maxlength: json_f32(v, "maxlength", d.maxlength),
            subdivision: json_u32(v, "subdivision", d.subdivision),
        })
    }
}

impl ParticleControlPointSpec {
    pub fn from_json(v: &Value) -> Self {
        Self {
            id: json_u32(v, "id", 0) as usize,
            offset: json_string(v, "offset", ""),
            flags: json_u32(v, "flags", 0),
            locktopointer: v
                .get("locktopointer")
                .map(crate::scene_assets::scalar_unwrapped)
                .and_then(Value::as_bool)
                .unwrap_or(false),
            offset_vec3_cache: std::sync::OnceLock::new(),
        }
    }
}

impl ParticleFile {
    /// The compiled operator list, built once per file. Capped at
    /// [`MAX_PARTICLE_OPERATORS`]: excess operators are dropped at compile
    /// (they would otherwise be applied to every particle every step).
    pub(crate) fn operators(&self) -> std::sync::Arc<[Operator]> {
        self.compiled_operators
            .get_or_init(|| {
                self.operator
                    .iter()
                    .take(MAX_PARTICLE_OPERATORS)
                    .map(Operator::compile)
                    .collect()
            })
            .clone()
    }

    /// The compiled initializer list, built once per file (capped at
    /// [`MAX_PARTICLE_INITIALIZERS`]): per-spawn vec3/number parses of
    /// the raw JSON values happened on every spawn before this.
    pub(crate) fn compiled_initializers(&self) -> std::sync::Arc<[CompiledInitializer]> {
        self.compiled_initializers
            .get_or_init(|| {
                self.initializer
                    .iter()
                    .take(MAX_PARTICLE_INITIALIZERS)
                    .map(CompiledInitializer::compile)
                    .collect()
            })
            .clone()
    }

    /// The file's child specs as shared `Arc`s (built once per file, capped
    /// at [`MAX_PARTICLE_CHILDREN`]), so per-instance child groups clone
    /// `Arc`s rather than each spec's strings.
    pub(crate) fn shared_child_specs(&self) -> std::sync::Arc<[std::sync::Arc<ParticleChildSpec>]> {
        self.shared_child_specs
            .get_or_init(|| {
                self.children
                    .iter()
                    .take(MAX_PARTICLE_CHILDREN)
                    .map(|c| std::sync::Arc::new(c.clone()))
                    .collect()
            })
            .clone()
    }

    /// Decodes a Wallpaper Engine `particles/*.json` document.
    pub fn from_json_str(src: &str) -> Result<Self, ParticleSpecError> {
        Self::from_json(&Value::parse(src)?)
    }

    pub fn from_json(v: &Value) -> Result<Self, ParticleSpecError> {
        if !matches!(v, Value::Object(_)) {
            return Err(ParticleSpecError::NotAnObject);
        }
        Ok(Self {
            maxcount: json_u32(v, "maxcount", 0),
            starttime: json_f32(v, "starttime", 0.0),
            material: json_string(v, "material", ""),
            emitter: json_array(v, "emitter")
                .iter()
                .take(MAX_PARTICLE_EMITTERS)
                .map(ParticleEmitterSpec::from_json)
                .collect::<Result<_, _>>()?,
            initializer: json_array(v, "initializer")
                .iter()
                .take(MAX_PARTICLE_INITIALIZERS)
                .cloned()
                .collect(),
            operator: json_array(v, "operator")
                .iter()
                .take(MAX_PARTICLE_OPERATORS)
                .cloned()
                .collect(),
            // Only the first renderer is ever used (`particle_tree`
            // reads `renderer.first()`); parsing/retaining the whole
            // array let a huge crafted list sit cloned in every spec.
            renderer: json_array(v, "renderer")
                .iter()
                .take(1)
                .map(ParticleRendererSpec::from_json)
                .collect::<Result<_, _>>()?,
            controlpoint: json_array(v, "controlpoint")
                .iter()
                .take(MAX_PARTICLE_CONTROL_POINTS)
                .map(ParticleControlPointSpec::from_json)
                .collect(),
            flags: json_u32(v, "flags", 0),
            sequence_multiplier: json_f32(v, "sequencemultiplier", 1.0),
            random_frame: v
                .get("animationmode")
                .map(crate::scene_assets::scalar_unwrapped)
                .and_then(Value::as_str)
                .is_some_and(|m| m.trim().eq_ignore_ascii_case("randomframe")),
            children: json_array(v, "children")
                .iter()
                .take(MAX_PARTICLE_CHILDREN)
                .map(ParticleChildSpec::from_json)
                .collect(),
            child_files: Vec::new(),
            compiled_operators: std::sync::OnceLock::new(),
            compiled_initializers: std::sync::OnceLock::new(),
            shared_child_specs: std::sync::OnceLock::new(),
        })
    }

    /// Loads and parses the file of every child system through `read` (a path -> text lookup),
    /// recursively up to a small depth. Each distinct file is parsed once.
    pub fn resolve_children(&mut self, read: &dyn Fn(&str) -> Option<String>) {
        let mut cache = std::collections::HashMap::new();
        self.resolve_children_cached(read, &mut cache, 0);
    }

    fn resolve_children_cached(
        &mut self,
        read: &dyn Fn(&str) -> Option<String>,
        // Keyed by (name, depth): the same file first met at the depth cap resolves with
        // truncated children, and reusing that Arc for a shallow reference would silently
        // drop grandchildren the shallow reference could have resolved.
        cache: &mut std::collections::HashMap<(String, u32), Option<std::sync::Arc<ParticleFile>>>,
        depth: u32,
    ) {
        self.child_files.clear();
        if depth >= 4 {
            self.child_files = vec![None; self.children.len()];
            return;
        }
        for child in &self.children {
            let key = (child.name.clone(), depth);
            let loaded = match cache.get(&key) {
                Some(hit) => hit.clone(),
                None => {
                    let parsed = read(&child.name)
                        .and_then(|t| ParticleFile::from_json_str(&t).ok())
                        .map(|mut f| {
                            f.resolve_children_cached(read, cache, depth + 1);
                            std::sync::Arc::new(f)
                        });
                    cache.insert(key, parsed.clone());
                    parsed
                }
            };
            self.child_files.push(loaded);
        }
    }
}

#[derive(Debug, Clone)]
pub struct SingleParticle {
    pub position: Vec3,
    pub initial_position: Vec3,
    pub velocity: Vec3,
    pub rotation: Vec3,
    pub angular_velocity: Vec3,
    pub color: Vec3,
    pub initial_color: Vec3,
    pub alpha: f32,
    pub initial_alpha: f32,
    pub size: f32,
    pub initial_size: f32,
    /// Pre-oscillation alpha/size bases (captured at spawn, refreshed by
    /// alphafade/alphachange/sizechange): oscillate operators SET
    /// `base * multiplier` each step instead of multiplying the current
    /// (already oscillating) value, so repeated steps do not compound.
    pub oscillate_base_alpha: f32,
    pub oscillate_base_size: f32,
    /// Age accumulated in f64: an f32 accumulator stalls (`age += dt` is a
    /// no-op once `dt` is below the ulp of a large age — e.g. a huge
    /// authored lifetime), leaving the particle immortal and its life
    /// fraction frozen. Ratios are computed in f64 and cast at emission.
    pub age: f64,
    pub lifetime: f32,
    pub noise_seed: f32,
    pub alive: bool,
    /// Unique within the system; child instances use it to find the particle they follow.
    pub id: u64,
}

/// Scene-object `instanceoverride` multipliers applied on top of the particle preset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleOverrides {
    pub count: f32,
    pub rate: f32,
    pub size: f32,
    pub alpha: f32,
    pub lifetime: f32,
    pub speed: f32,
    pub brightness: f32,
    /// Tint multiplied into the particle color (`colorn`).
    pub color: Vec3,
}

impl Default for ParticleOverrides {
    fn default() -> Self {
        Self {
            count: 1.0,
            rate: 1.0,
            size: 1.0,
            alpha: 1.0,
            lifetime: 1.0,
            speed: 1.0,
            brightness: 1.0,
            color: Vec3::ONE,
        }
    }
}

/// Per-emitter random-periodic-emission state (`flags & 4`): whether
/// the emitter is currently in an on-period, and the elapsed /
/// threshold times of the current phase.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct EmitterPeriodicState {
    emitting: bool,
    timer: f64,
    duration: f64,
    delay: f64,
    /// Particles emitted so far in the current on-period, for the
    /// `maxtoemitperperiod` cap (reset at every on-period start).
    emitted_this_period: u32,
    /// Whether any on-period has ever started: distinguishes the
    /// constructor's initial instantaneous remainder (the FIRST
    /// period's burst, armed by the first on-transition) from a
    /// leftover remainder of a finished period (banked at the next
    /// re-arm instead of being overwritten and lost).
    period_started: bool,
}

pub struct ParticleSystemInstance {
    pub overrides: ParticleOverrides,
    pub spec: std::sync::Arc<ParticleFile>,
    pub particles: Vec<SingleParticle>,
    /// Per-emitter spawn debt, stored in f64: the f32 field lost small
    /// residuals (and clamped huge rates to f32::MAX debt) across frames.
    pub emit_accumulators: Vec<f64>,
    pub control_points: [Vec3; 8],
    /// Per-control-point velocity (units/sec) over the last step:
    /// `(now - previous) / dt` for cursor/script-moved points, zero
    /// for static ones. Read by `inheritcontrolpointvelocity`
    /// spawns.
    pub(crate) control_point_velocities: [Vec3; 8],
    /// Control points as of the PREVIOUS step's exit, captured at the
    /// end of `step_self_with_budget` (and at construction / spec
    /// swap): the velocity baseline for the next step. Capturing at
    /// step START instead read any between-step mutation (spec swap,
    /// external writes to the pub field) as part of this step's
    /// displacement.
    pub(crate) prev_control_points: [Vec3; 8],
    /// Set at construction and on spec swap: the velocity baseline
    /// has not yet seen a cursor update, so the first step re-baselines
    /// `prev_control_points` to the cursor-updated points (zero
    /// velocity) instead of reading the whole cursor displacement
    /// from the spec offsets as one step's motion.
    pub(crate) cp_velocity_rebaseline_pending: bool,
    /// The parent particle this (child) instance follows or was
    /// spawned by, for `inherit(value|initialvalue)fromevent`
    /// copies. Set by the tree at creation and refreshed per step
    /// for follow children; bursts keep their birth snapshot.
    pub(crate) event_parent: Option<Box<SingleParticle>>,
    pub rng_state: u64,
    pub elapsed_time: f32,
    /// Authoritative clock (the f32 field above is its mirror for API compatibility;
    /// accumulating in f32 quantises `dt` away after long sessions).
    pub(crate) elapsed_time_f64: f64,
    /// Aggregate legacy flag: every emitter's instantaneous burst has been spent.
    pub spawned_instantaneous: bool,
    /// Per-emitter instantaneous bursts not yet spawned (a global flag let one
    /// emitter's periodic spawns burn a later emitter's burst).
    pub(crate) instantaneous_remaining: Vec<usize>,
    /// Per-emitter random-periodic state (see [`EmitterPeriodicState`]),
    /// indexed like `instantaneous_remaining`.
    pub(crate) emitter_periodic: Vec<EmitterPeriodicState>,
    /// Per-compiled-initializer map-sequence counters (index = position
    /// in the compiled initializer list): each mapsequence spawn
    /// consumes one step of its counter. Grown on demand at spawn.
    pub(crate) map_sequence_counters: Vec<u64>,
    /// Offset of this system's origin from the layer origin (non-zero for child systems).
    pub anchor: Vec3,
    /// World-space systems keep particles where they were emitted when `anchor` moves.
    pub worldspace: bool,
    /// Scale applied to particle sizes when drawn (a child's `scale`).
    pub draw_scale: f32,
    /// `false` stops spawning (the system drains and can then be dropped).
    pub emitting: bool,
    /// Elapsed time after which emission stops (burst children).
    pub emit_until: Option<f32>,
    pub(crate) next_id: u64,
    /// Distinguishes instances of one particle file (mixed into `randomframe`).
    pub(crate) instance_seed: u64,
    /// Layer-space positions of particles spawned / dead during the last step.
    pub(crate) spawn_events: Vec<Vec3>,
    pub(crate) death_events: Vec<Vec3>,
    /// Parent-particle snapshots parallel to `spawn_events` /
    /// `death_events` (same order, pushed in the same places), for
    /// event children inheriting values from the particle that
    /// spawned or died at each event.
    pub(crate) spawn_event_parents: Vec<SingleParticle>,
    pub(crate) death_event_parents: Vec<SingleParticle>,
    pub(crate) groups: Vec<crate::particle_tree::ChildGroup>,
    /// Free child-instance slots shared by the whole particle tree.
    pub(crate) budget: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Free live-particle slots shared by the whole particle tree
    /// ([`MAX_TREE_PARTICLES`]): charged at spawn admission (prewarmed
    /// spawns included, since prewarm steps through the same spawn path),
    /// refunded as particles die or the instance drops.
    pub(crate) particle_budget: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Live particles of this instance currently charged against
    /// `particle_budget` (sole record of the slots this instance holds;
    /// every refund decrements it, `Drop` refunds the remainder).
    pub(crate) charged_particles: usize,
    /// Charged-particle identity counts (id -> charged occurrences),
    /// by identity (not position): external edits to the public
    /// `particles` list (reorder, remove, push) used to make the
    /// first-`charged_particles` positional guess refund the wrong
    /// particle's death (and leak the real charged slot). Spawns
    /// increment their fresh id's count, deaths decrement it, and
    /// `reconcile_particle_charge` prunes/backfills the counts
    /// against the live list. Duplicate ids (an externally cloned
    /// particle) refcount: each charged occurrence holds its own
    /// count, so one duplicate's death cannot drop the identity of
    /// the survivor still holding a slot. The counts sum to
    /// `charged_particles` whenever the identity record is reconciled.
    pub(crate) charged_ids: std::collections::HashMap<u64, usize>,
    /// Remaining prewarm particle-steps shared by the whole tree: each instance
    /// used to budget its own 50k independently, so a deep tree prewarmed
    /// 50k-steps *per child* (and re-entered through every parent's step).
    pub(crate) prewarm_budget: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// `true` while this instance's own [`Self::prewarm`] loop is stepping it:
    /// child steps taken from here are prewarm work and charge the budget.
    pub(crate) prewarming: bool,
    /// `true` while an ancestor's prewarm is stepping this instance (set by
    /// the parent around the step, cleared right after): its own child steps
    /// are then prewarm work too.
    pub(crate) prewarm_driven: bool,
    /// The spec generation the spec-derived state (`worldspace`,
    /// `control_points`, child `groups`, instantaneous bursts) was last
    /// reconciled against. Holding the `Arc` itself (not just its
    /// address) keeps the allocation alive, so a swapped-in spec can
    /// never reuse the address and alias the generation.
    pub(crate) spec_generation: std::sync::Arc<ParticleFile>,
}

impl Drop for ParticleSystemInstance {
    fn drop(&mut self) {
        // Return any live-particle slots still charged to this instance
        // (particles that never died through `step_self`'s retain).
        if self.charged_particles > 0 {
            self.particle_budget
                .fetch_add(self.charged_particles, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

impl ParticleSystemInstance {
    pub fn new(spec: ParticleFile) -> Self {
        let mut inst = Self::new_unwarmed(std::sync::Arc::new(spec));
        inst.prewarm();
        inst
    }

    /// Runs the `starttime` warm-up (at most 10 s).
    pub fn prewarm(&mut self) {
        self.prewarm_with_cursor(Vec3::ZERO);
    }

    /// Prewarm stepping with `cursor` in layer space (the caller frame):
    /// child instances created mid-prewarm pass the live cursor through
    /// instead of the old `ZERO`, which born-originated cursor-linked
    /// points at the child anchor rather than the mouse.
    pub(crate) fn prewarm_with_cursor(&mut self, cursor: Vec3) {
        // Standalone prewarm entry: one fresh transition budget for
        // the whole warm-up (shared by every chunk below — minting
        // one per chunk in `step` let chunked/nested prewarms spend
        // the per-step transition cap over and over).
        let mut transition_budget = MAX_PERIODIC_TRANSITIONS_PER_STEP;
        self.prewarm_with_budget(cursor, &mut transition_budget);
    }

    /// [`Self::prewarm_with_cursor`] charging every chunk (and every
    /// nested child prewarm reached through its steps) to the
    /// CALLER's transition budget: a child created mid-step by
    /// `make_child` spends the live step's budget instead of a
    /// fresh one per chunk/nesting level.
    pub(crate) fn prewarm_with_budget(&mut self, cursor: Vec3, transition_budget: &mut usize) {
        let prewarm = self.spec.starttime.min(10.0);
        if prewarm > 0.0 {
            // Budget total particle-steps (~50k): 200 fixed steps at a 10k maxcount
            // stepped millions of particles (and every prewarmed child repeated it).
            // When the budget cuts the step count, each step's dt grows in chunks so
            // the warm-up duration is still covered.
            const MAX_PARTICLE_STEPS: usize = 50_000;
            let maxcount = self.max_count().max(1);
            let by_budget = (MAX_PARTICLE_STEPS / maxcount).max(1);
            let by_time = (prewarm / 0.05).ceil() as usize;
            let steps = by_budget.min(by_time.max(1));
            // Claim this prewarm's particle-steps from the tree-shared budget:
            // instances deeper in the tree (and later siblings) share the same
            // 50k total instead of re-spending it per instance.
            let charge = steps.saturating_mul(maxcount);
            let granted = match self.prewarm_budget.fetch_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |cur| {
                    if cur >= charge {
                        Some(cur - charge)
                    } else {
                        Some(0)
                    }
                },
            ) {
                Ok(prev) => prev.min(charge),
                Err(prev) => prev,
            };
            let steps = (granted / maxcount).min(steps);
            // Refund the unusable remainder: a partial grant drains the
            // budget to 0 above, but floor-granting to whole steps can
            // leave `granted % maxcount` unspent — losing it starved
            // every later (smaller) tree prewarm for the tree's life.
            let unused = granted - steps.saturating_mul(maxcount);
            if unused > 0 {
                self.prewarm_budget
                    .fetch_add(unused, std::sync::atomic::Ordering::AcqRel);
            }
            if steps == 0 {
                return;
            }
            let dt = (prewarm / steps as f32).max(0.05);
            self.prewarming = true;
            // Remainder step: `steps` equal `dt` chunks overshoot the
            // warm-up whenever `prewarm / steps < 0.05` (the 0.05 floor
            // rounds the total up by up to a full step) and drift under
            // it by f32 rounding otherwise. Run `steps - 1` full chunks
            // plus one final remainder step so the simulated warm-up
            // covers exactly `prewarm`.
            for _ in 0..steps.saturating_sub(1) {
                self.step_inner(dt, cursor, transition_budget);
            }
            let remainder = prewarm as f64 - dt as f64 * steps.saturating_sub(1) as f64;
            if remainder > 0.0 {
                self.step_inner(remainder as f32, cursor, transition_budget);
            }
            self.prewarming = false;
        }
    }

    /// Charges one spawn against the tree-wide live-particle budget;
    /// `false` when the budget is exhausted (the spawn is refused, like
    /// the per-instance `maxcount` cap).
    fn try_charge_particle(&mut self) -> bool {
        match self.particle_budget.fetch_update(
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
            |cur| cur.checked_sub(1),
        ) {
            Ok(_) => {
                self.charged_particles = self.charged_particles.saturating_add(1);
                true
            }
            Err(_) => false,
        }
    }

    /// Returns `n` charged slots to the tree budget (clamped to the slots
    /// this instance actually holds).
    fn refund_particles(&mut self, n: usize) {
        let refund = n.min(self.charged_particles);
        if refund > 0 {
            self.charged_particles -= refund;
            self.particle_budget
                .fetch_add(refund, std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Reconciles the charge with the live list after external edits
    /// (`particles` is a public field): particles removed behind our back
    /// refund their slots instead of leaking budget for the tree's life.
    fn reconcile_particle_charge(&mut self) {
        // Identity sync first: prune charged ids no longer present
        // (external removal), then backfill the set to the charged
        // count from still-present uncharged particles (an external
        // swap that kept the length — remove charged A, push
        // uncharged B — transfers the slot to B instead of leaving
        // the count pointing at a phantom identity).
        {
            // Occurrence counts per id in the live list: a charged id
            // keeps at most as many occurrences as are present
            // (duplicate ids refcount — a count above the live
            // occurrence count is capped, an absent id is pruned),
            // then slots beyond the represented occurrences backfill
            // onto the next unrepresented occurrences in list order.
            let mut present_counts: std::collections::HashMap<u64, usize> =
                std::collections::HashMap::new();
            for p in &self.particles {
                *present_counts.entry(p.id).or_insert(0) += 1;
            }
            self.charged_ids.retain(|id, count| {
                let present = present_counts.get(id).copied().unwrap_or(0);
                if present == 0 {
                    return false;
                }
                *count = (*count).min(present);
                true
            });
            let represented: usize = self.charged_ids.values().sum();
            let mut need = self.charged_particles.saturating_sub(represented);
            if need > 0 {
                let mut seen: std::collections::HashMap<u64, usize> =
                    std::collections::HashMap::new();
                for p in &self.particles {
                    if need == 0 {
                        break;
                    }
                    let occurrence = {
                        let e = seen.entry(p.id).or_insert(0);
                        *e += 1;
                        *e
                    };
                    let charged_for_id = self.charged_ids.get(&p.id).copied().unwrap_or(0);
                    if occurrence > charged_for_id {
                        *self.charged_ids.entry(p.id).or_insert(0) += 1;
                        need -= 1;
                    }
                }
            }
        }
        if self.particles.len() < self.charged_particles {
            let excess = self.charged_particles - self.particles.len();
            self.refund_particles(excess);
        } else if self.particles.len() > self.charged_particles {
            // External pushes (`particles` is a public field) arrived
            // uncharged: charge the delta against the tree budget
            // (as much of it as the budget still holds — the rest
            // stays uncharged and is retried next reconcile, rather
            // than letting the alive count drift past the budget and
            // refunding somebody else's slot when they die).
            let external = self.particles.len() - self.charged_particles;
            let granted = match self.particle_budget.fetch_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |cur| Some(cur.saturating_sub(external)),
            ) {
                Ok(prev) => prev.min(external),
                Err(prev) => prev.min(external),
            };
            // Record the granted identities (in list order, by
            // occurrence — a granted duplicate id increments the
            // refcount): the ungranted remainder stays uncharged by
            // identity, so its later death cannot refund a granted
            // slot.
            let mut left = granted;
            let mut seen: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
            for p in &self.particles {
                if left == 0 {
                    break;
                }
                let occurrence = {
                    let e = seen.entry(p.id).or_insert(0);
                    *e += 1;
                    *e
                };
                if occurrence > self.charged_ids.get(&p.id).copied().unwrap_or(0) {
                    *self.charged_ids.entry(p.id).or_insert(0) += 1;
                    left -= 1;
                }
            }
            self.charged_particles = self.charged_particles.saturating_add(granted);
        }
    }

    /// Claims one prewarm step's worth of this instance's particles from the
    /// tree-shared prewarm budget. Ancestor-driven prewarm stepping (a parent
    /// stepping this child during the parent's own prewarm) goes through
    /// here: those steps used to run entirely uncharged on top of the
    /// child's own prewarm claim.
    pub(crate) fn try_charge_prewarm_step(&self) -> bool {
        let charge = self.max_count().max(1);
        match self.prewarm_budget.fetch_update(
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
            |cur| cur.checked_sub(charge),
        ) {
            Ok(_) => true,
            Err(_) => false,
        }
    }

    pub fn new_unwarmed(spec: std::sync::Arc<ParticleFile>) -> Self {
        let max_count = spec.maxcount.clamp(1, 10_000) as usize;
        let mut control_points = [Vec3::ZERO; 8];
        for cp in &spec.controlpoint {
            if cp.id < 8 {
                control_points[cp.id] = cp.offset_vec3();
            }
        }
        // Root instances draw a distinct per-instance seed too (as
        // children do in `make_child`): a shared constant `rng_state`
        // made every root instance of a file spawn identically.
        let instance_seed = crate::particle_tree::next_instance_seed();
        let rng_state = crate::particle_tree::seeded_rng_state(instance_seed);
        let inst = Self {
            worldspace: spec.flags & 1 != 0,
            anchor: Vec3::ZERO,
            draw_scale: 1.0,
            emitting: true,
            emit_until: None,
            next_id: 0,
            instance_seed,
            spawn_events: Vec::new(),
            death_events: Vec::new(),
            spawn_event_parents: Vec::new(),
            death_event_parents: Vec::new(),
            groups: Vec::new(),
            budget: crate::particle_tree::new_budget(),
            particle_budget: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(
                MAX_TREE_PARTICLES,
            )),
            charged_particles: 0,
            charged_ids: std::collections::HashMap::new(),
            prewarm_budget: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(50_000)),
            prewarming: false,
            prewarm_driven: false,
            emit_accumulators: vec![0.0; spec.emitter.len()],
            // Small initial reservation only: the live-particle budget
            // already caps admission, so preallocating up to the tree
            // instance cap per instance reserved ~0.5 GiB of virtual
            // slots (2048 instances × 2048 slots) before anything
            // spawned. The vec grows amortized to `max_count` as
            // particles actually spawn.
            particles: Vec::with_capacity(max_count.min(64)),
            control_points,
            control_point_velocities: [Vec3::ZERO; 8],
            prev_control_points: control_points,
            cp_velocity_rebaseline_pending: true,
            event_parent: None,
            rng_state,
            elapsed_time: 0.0,
            elapsed_time_f64: 0.0,
            spawned_instantaneous: false,
            instantaneous_remaining: spec
                .emitter
                .iter()
                .map(|e| e.instantaneous as usize)
                .collect(),
            emitter_periodic: vec![EmitterPeriodicState::default(); spec.emitter.len()],
            map_sequence_counters: Vec::new(),
            overrides: ParticleOverrides::default(),
            spec_generation: spec.clone(),
            spec,
        };
        let mut inst = inst;
        inst.groups = crate::particle_tree::ChildGroup::build(&inst.spec);
        inst
    }

    /// Replaces the instance overrides. Particles already alive keep their values; new ones use
    /// the new multipliers (so a property change shows as the old particles die off).
    pub fn set_overrides(&mut self, overrides: ParticleOverrides) {
        // A non-finite multiplier would poison every particle spawned from now on
        // (and the retain check only kills the ones it can see in scalar fields).
        let sane = |v: f32| if v.is_finite() { v } else { 1.0 };
        let color = Vec3::new(
            sane(overrides.color.x),
            sane(overrides.color.y),
            sane(overrides.color.z),
        );
        self.overrides = ParticleOverrides {
            count: sane(overrides.count),
            rate: sane(overrides.rate),
            size: sane(overrides.size),
            alpha: sane(overrides.alpha),
            lifetime: sane(overrides.lifetime),
            speed: sane(overrides.speed),
            brightness: sane(overrides.brightness),
            color,
        };
    }

    /// Particle cap after the `count` override.
    fn max_count(&self) -> usize {
        let base = self.spec.maxcount.clamp(1, 10_000) as f32;
        // Never above the GPU buffer capacity sized from the preset's own `maxcount`.
        (base * self.overrides.count.max(0.0))
            .round()
            .clamp(0.0, base) as usize
    }

    #[inline]
    fn rand01(&mut self) -> f32 {
        let old = self.rng_state;
        self.rng_state = old
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let xorshifted = (((old >> 18) ^ old) >> 27) as u32;
        let rot = (old >> 59) as u32;
        let r = xorshifted.rotate_right(rot);
        (r as f32) / (u32::MAX as f32)
    }

    /// Next map-sequence step for compiled initializer `idx` (0-based,
    /// wrapping): the spawn-sequence counter each mapsequence
    /// initializer consumes per spawned particle.
    fn next_map_sequence(&mut self, idx: usize) -> u64 {
        if self.map_sequence_counters.len() <= idx {
            self.map_sequence_counters.resize(idx + 1, 0);
        }
        let v = self.map_sequence_counters[idx];
        self.map_sequence_counters[idx] = v.wrapping_add(1);
        v
    }

    /// Random in `[min, max]` with the bounds kept in f64: casting a >f32::MAX f64
    /// JSON bound to f32 first collapses it to infinity (or the wrong endpoint).
    /// The result is clamped to the finite f32 range.
    #[inline]
    fn rand_range_f64(&mut self, min: f64, max: f64) -> f32 {
        let min = if min.is_finite() { min } else { 0.0 };
        let max = if max.is_finite() { max } else { min };
        let t = self.rand01() as f64;
        // `max - min` overflows f64 for opposite-huge bounds (±1e308): the weighted
        // form stays finite (each term is bounded by the larger endpoint).
        let v = if (max - min).is_finite() {
            min + (max - min) * t
        } else {
            min * (1.0 - t) + max * t
        };
        if v.is_nan() {
            clamp_f64_to_f32(min)
        } else {
            clamp_f64_to_f32(v)
        }
    }

    /// `rand_range_f64` with the WE `exponent` skew: the uniform draw
    /// `u` maps through `u^exponent` before lerping into the range, so
    /// `exponent > 1` clusters draws toward `min` (and `< 1` toward
    /// `max`). An absent/invalid exponent is the plain uniform draw.
    #[inline]
    fn rand_range_f64_exp(&mut self, min: f64, max: f64, exponent: f64) -> f32 {
        let min = if min.is_finite() { min } else { 0.0 };
        let max = if max.is_finite() { max } else { min };
        let u = self.rand01() as f64;
        let e = if exponent.is_finite() && exponent > 0.0 {
            exponent
        } else {
            1.0
        };
        let t = if e == 1.0 { u } else { u.powf(e) };
        let v = if (max - min).is_finite() {
            min + (max - min) * t
        } else {
            min * (1.0 - t) + max * t
        };
        if v.is_nan() {
            clamp_f64_to_f32(min)
        } else {
            clamp_f64_to_f32(v)
        }
    }

    /// f32-bounds twin of [`Self::rand_range_f64_exp`].
    #[inline]
    fn rand_range_exp(&mut self, min: f32, max: f32, exponent: f64) -> f32 {
        let min = if min.is_finite() { min as f64 } else { 0.0 };
        let max = if max.is_finite() { max as f64 } else { min };
        let u = self.rand01() as f64;
        let e = if exponent.is_finite() && exponent > 0.0 {
            exponent
        } else {
            1.0
        };
        let t = if e == 1.0 { u } else { u.powf(e) };
        let v = min + (max - min) * t;
        if v.is_finite() {
            v.clamp(f32::MIN as f64, f32::MAX as f64) as f32
        } else {
            min as f32
        }
    }

    #[inline]
    fn rand_range(&mut self, min: f32, max: f32) -> f32 {
        // In f64 with finite fallbacks: a range cast from a huge f64 JSON number arrives
        // as ±inf/asymmetric f32 bounds, and `min + (max - min) * t` in f32 overflows to
        // inf/NaN for legitimately large finite bounds (sphere radius, lifetime, rotation).
        let min = if min.is_finite() { min as f64 } else { 0.0 };
        let max = if max.is_finite() { max as f64 } else { min };
        let v = min + (max - min) * self.rand01() as f64;
        if v.is_finite() {
            v.clamp(f32::MIN as f64, f32::MAX as f64) as f32
        } else {
            min as f32
        }
    }

    /// Reconciles spec-derived state after `spec` was swapped (the
    /// field is public, so a reload can assign a new `Arc` directly):
    /// worldspace flag, control points and child groups are built from
    /// the spec at construction and otherwise went stale across a swap
    /// (only the emitter vectors were resized in `step_self`). Child
    /// groups diff by child file (live instances of unchanged files
    /// survive); instantaneous bursts restart from the new spec.
    pub(crate) fn reconcile_spec(&mut self) {
        if std::sync::Arc::ptr_eq(&self.spec, &self.spec_generation) {
            return;
        }
        let spec = self.spec.clone();
        self.spec_generation = spec.clone();
        // Spec-local clock reset: emitter `delay`/`duration` windows are
        // measured from the spec they were authored in, so a swapped-in
        // spec's delay would otherwise already be long past (its
        // duration window never opening) on the absolute elapsed clock.
        self.elapsed_time_f64 = 0.0;
        self.elapsed_time = 0.0;
        self.worldspace = spec.flags & 1 != 0;
        let mut control_points = [Vec3::ZERO; 8];
        for cp in &spec.controlpoint {
            if cp.id < 8 {
                control_points[cp.id] = cp.offset_vec3();
            }
        }
        self.control_points = control_points;
        // Swap frame: baseline resets to the new spec's points so the
        // swap itself reads as zero displacement, not a velocity spike.
        // The pending flag makes the first step re-baseline AFTER its
        // cursor update (cursor-bound points move off the spec offsets
        // in that same step) so the swap still reads zero.
        self.prev_control_points = control_points;
        self.cp_velocity_rebaseline_pending = true;
        // Map-sequence counters index the OLD spec's compiled
        // initializer list: carrying them across a swap offset every
        // sequence in the new spec by the old spec's spawn counts.
        self.map_sequence_counters.clear();
        self.groups = crate::particle_tree::ChildGroup::reconcile(
            std::mem::take(&mut self.groups),
            &spec,
            self.draw_scale,
        );
        self.instantaneous_remaining = spec
            .emitter
            .iter()
            .map(|e| e.instantaneous as usize)
            .collect();
        self.emitter_periodic = vec![EmitterPeriodicState::default(); spec.emitter.len()];
        self.spawned_instantaneous = spec.emitter.iter().any(|e| e.instantaneous > 0)
            && spec
                .emitter
                .iter()
                .zip(self.instantaneous_remaining.iter())
                .all(|(e, r)| e.instantaneous == 0 || *r == 0);
    }

    /// Steps this system, then its child systems.
    pub fn step(&mut self, dt: f32, cursor_layer_pos: Vec3) {
        // One shared periodic-transition budget for the whole tree
        // step (see `MAX_PERIODIC_TRANSITIONS_PER_STEP`).
        let mut transition_budget = MAX_PERIODIC_TRANSITIONS_PER_STEP;
        self.step_inner(dt, cursor_layer_pos, &mut transition_budget);
    }

    /// [`Self::step`] with a caller-shared transition budget: child
    /// instances step through this so the per-step cap covers the
    /// whole tree, not each instance/emitter separately.
    pub(crate) fn step_inner(
        &mut self,
        dt: f32,
        cursor_layer_pos: Vec3,
        transition_budget: &mut usize,
    ) {
        // A NaN dt slips past `dt <= 0` and would poison the clock, the emit
        // accumulators and every control point permanently.
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        let cursor_layer_pos = if cursor_layer_pos.is_finite() {
            cursor_layer_pos
        } else {
            Vec3::ZERO
        };
        if !self.elapsed_time_f64.is_finite() {
            self.elapsed_time_f64 = 0.0;
            self.elapsed_time = 0.0;
        }
        self.reconcile_spec();
        self.step_self_with_budget(dt, cursor_layer_pos, transition_budget);
        self.step_children_with_budget(dt, cursor_layer_pos, transition_budget);
    }

    #[allow(dead_code)] // direct single-system step used by in-file tests
    fn step_self(&mut self, dt: f32, cursor_layer_pos: Vec3) {
        // Direct single-system step (tests): fresh shared budget.
        let mut transition_budget = MAX_PERIODIC_TRANSITIONS_PER_STEP;
        self.step_self_with_budget(dt, cursor_layer_pos, &mut transition_budget);
    }

    fn step_self_with_budget(
        &mut self,
        dt: f32,
        cursor_layer_pos: Vec3,
        transition_budget: &mut usize,
    ) {
        let elapsed_before = self.elapsed_time_f64;
        self.elapsed_time_f64 += dt as f64;
        self.elapsed_time = self
            .elapsed_time_f64
            .clamp(f32::MIN as f64, f32::MAX as f64) as f32;
        // Emission runs for the part of this step up to `emit_until`; a step that
        // crosses the deadline still spawns (pro-rated by the partial dt) instead
        // of discarding the whole step. Emission stops after this step.
        let emit_dt: f32 = if !self.emitting {
            0.0
        } else if let Some(until) = self.emit_until {
            ((until as f64 - elapsed_before).clamp(0.0, dt as f64)) as f32
        } else {
            dt
        };
        let crosses_emit_until = self
            .emit_until
            .is_some_and(|t| self.elapsed_time_f64 > t as f64);

        // 1. Update cursor-bound control points. The cursor arrives in
        // layer (absolute) space; this instance's particles live in
        // anchor-relative space, so convert per instance (child anchors
        // are absolute, accumulated from the root): without the
        // subtraction, cursor-linked points of every descendant landed
        // offset by its anchor instead of at the mouse.
        self.reconcile_particle_charge();
        let sub = |c: f32, a: f32| -> f32 {
            if c.is_finite() && a.is_finite() {
                clamp_f64_to_f32(c as f64 - a as f64)
            } else if c.is_finite() {
                c
            } else {
                0.0
            }
        };
        let cursor_local = Vec3::new(
            sub(cursor_layer_pos.x, self.anchor.x),
            sub(cursor_layer_pos.y, self.anchor.y),
            sub(cursor_layer_pos.z, self.anchor.z),
        );
        // Velocity baseline is the previous step's EXIT state (field),
        // not a capture here: points mutated between steps (spec swap
        // reconcile above already re-baselined the field; external
        // writes to the pub `control_points`) must not count as this
        // step's displacement.
        let mut prev_control_points = self.prev_control_points;
        for cp in &self.spec.controlpoint {
            if cp.id < 8 && (cp.locktopointer || (cp.flags & 1) != 0) {
                // Cursor + offset in f64, clamped: the f32 sum overflowed
                // to infinity for huge finite cursor/offset values.
                let off = cp.offset_vec3();
                self.control_points[cp.id] = Vec3::new(
                    clamp_f64_to_f32(cursor_local.x as f64 + off.x as f64),
                    clamp_f64_to_f32(cursor_local.y as f64 + off.y as f64),
                    clamp_f64_to_f32(cursor_local.z as f64 + off.z as f64),
                );
            }
        }
        // First step after construction/spec swap: capture the
        // baseline AFTER the cursor update above, so the cursor's
        // absolute position reads as zero displacement this step
        // instead of a one-step velocity spike from the spec offsets.
        if self.cp_velocity_rebaseline_pending {
            self.cp_velocity_rebaseline_pending = false;
            prev_control_points = self.control_points;
            self.prev_control_points = self.control_points;
        }
        // Control-point velocities for this step (`inheritcontrolpointvelocity`
        // spawns below read them): displacement over the step in f64,
        // clamped; a non-positive/non-finite dt zeroes them.
        if dt.is_finite() && dt > 0.0 {
            for i in 0..8 {
                let cur = self.control_points[i];
                let prev = prev_control_points[i];
                self.control_point_velocities[i] = Vec3::new(
                    clamp_f64_to_f32((cur.x as f64 - prev.x as f64) / dt as f64),
                    clamp_f64_to_f32((cur.y as f64 - prev.y as f64) / dt as f64),
                    clamp_f64_to_f32((cur.z as f64 - prev.z as f64) / dt as f64),
                );
            }
        } else {
            self.control_point_velocities = [Vec3::ZERO; 8];
        }

        // 2. Spawn new particles from emitters
        let max_count = self.max_count();
        let spec = self.spec.clone();
        // Bounds-safe accumulators: `spec`/`emit_accumulators` are pub
        // fields, so a spec swap (or external truncation) must not make
        // the per-emitter indexing below panic — resize to the current
        // emitter count (existing debt kept by index, new emitters 0).
        self.emit_accumulators.resize(spec.emitter.len(), 0.0);
        // Same for the instantaneous bursts: an emitter added by a spec
        // swap starts with its full burst remaining (mirroring the
        // constructor), not the `unwrap_or(0)` miss that silently
        // dropped it — and the aggregate-flag zip below then covers
        // every emitter instead of stopping at the old length and
        // setting `spawned_instantaneous` while a burst is unspent.
        if self.instantaneous_remaining.len() < spec.emitter.len() {
            let old_len = self.instantaneous_remaining.len();
            self.instantaneous_remaining.resize(spec.emitter.len(), 0);
            for e_idx in old_len..spec.emitter.len() {
                self.instantaneous_remaining[e_idx] = spec.emitter[e_idx].instantaneous as usize;
            }
        }
        self.instantaneous_remaining.truncate(spec.emitter.len());
        self.emitter_periodic
            .resize(spec.emitter.len(), EmitterPeriodicState::default());
        for (e_idx, emitter) in spec.emitter.iter().enumerate() {
            // This emitter's active window inside the (already
            // emit-until-pro-rated) step: emission starts only after
            // `delay` (instantaneous bursts wait too) and stops after
            // `duration` counted from the delay end (`0` = never
            // stops; spawned particles then drain by lifetime). A step
            // crossing a boundary emits pro-rated for the active part.
            let mut active_dt: f32 = if emit_dt <= 0.0 {
                0.0
            } else {
                let delay = if emitter.delay.is_nan() {
                    0.0f64
                } else {
                    (emitter.delay as f64).max(0.0)
                };
                let active_end = if emitter.duration.is_finite() && emitter.duration > 0.0 {
                    delay + emitter.duration as f64
                } else {
                    f64::INFINITY
                };
                let lo = elapsed_before.max(delay);
                let hi = (elapsed_before + emit_dt as f64).min(active_end);
                (hi - lo).clamp(0.0, dt as f64) as f32
            };
            // Random periodic emission (`flags & 4`): advance the
            // on/off phase by the active portion, SUBSTEPPING through
            // phase transitions within this step instead of discarding
            // the overshoot at the first boundary: the remainder of the
            // step after an off->on transition counts toward the new
            // on-period (and vice versa), multiple periods can elapse
            // in one step, and each on-period re-arms the instantaneous
            // burst. `active_dt` becomes the total on-time in the step.
            // Cumulative banked instantaneous remainder: EVERY
            // off->on re-arm below banks the still-unspent stored
            // remainder it is about to overwrite (the initial remainder
            // at the first re-arm, each fresh burst at later re-arms in
            // the same step) before overwriting it. The due selection
            // below then spends banked + the final stored burst — the
            // previous first-off-only banking (whose guard could never
            // fire after the transition counter incremented) dropped
            // every remainder except the first period's.
            let mut banked_instantaneous_due = 0usize;
            let mut period_transitions = 0usize;
            let mut completed_allowance: u64 = 0;
            let mut current_allowance: u64 = 0;
            if emitter.flags & 4 != 0 && active_dt > 0.0 {
                let per_cap = emitter.maxtoemitperperiod as u64;
                let mut st = self.emitter_periodic[e_idx];
                if st.emitting && per_cap > 0 {
                    current_allowance = per_cap.saturating_sub(st.emitted_this_period as u64);
                }
                let mut remaining = active_dt as f64;
                let mut on_time = 0.0f64;
                let mut transitions = 0usize;
                // Restart-initializer indices, computed at most once per
                // step (lazily on the first on-transition) instead of
                // rescanning the compiled initializer list at every
                // periodic transition.
                let mut restart_cache: Option<Vec<usize>> = None;
                // Zero-length period (both phase ranges empty): the
                // transition walk ping-pongs between phases without
                // consuming time and burns the 8192-transition cap
                // every step. Treat it as continuous-on instead: the
                // whole active step is on-time in the (single,
                // continuing) period, with no transitions at all.
                // Zero only when BOTH endpoints of EACH phase range are
                // <= 0: testing the max endpoints alone forced
                // continuous-on for reversed authored ranges
                // (`minperiodicdelay: 5, maxperiodicdelay: -1`) whose
                // draws (via `rand_range`, which interpolates a
                // reversed range with the same endpoint set, then the
                // transition clamps at 0) are plainly non-degenerate.
                let zero_period = emitter.minperiodicdelay <= 0.0
                    && emitter.maxperiodicdelay <= 0.0
                    && emitter.minperiodicduration <= 0.0
                    && emitter.maxperiodicduration <= 0.0;
                if zero_period {
                    if !st.emitting {
                        st.emitted_this_period = 0;
                        if per_cap > 0 {
                            current_allowance = per_cap;
                        }
                    }
                    st.emitting = true;
                    st.period_started = true;
                    st.timer = 0.0;
                    on_time = remaining;
                    remaining = 0.0;
                }
                loop {
                    if remaining <= 0.0 {
                        break;
                    }
                    // Zero-length phases ping-pong without consuming
                    // time; cap the transitions (crediting any remainder
                    // to the current phase) instead of looping forever.
                    // Tree/step-wide budget: the shared counter covers
                    // every emitter/instance stepped this frame, so
                    // the walk is capped in total iterations (each
                    // iteration either consumes time or spends one
                    // transition from the shared budget).
                    if transitions > MAX_PERIODIC_TRANSITIONS_PER_STEP || *transition_budget == 0 {
                        if st.emitting {
                            on_time += remaining;
                        }
                        break;
                    }
                    if !st.emitting {
                        let need = (st.delay - st.timer).max(0.0);
                        if need > 0.0 {
                            let consume = need.min(remaining);
                            st.timer += consume;
                            remaining -= consume;
                            if st.timer < st.delay {
                                break;
                            }
                        }
                        st.emitting = true;
                        st.timer = 0.0;
                        transitions += 1;
                        *transition_budget = transition_budget.saturating_sub(1);
                        period_transitions += 1;
                        st.duration = self
                            .rand_range(emitter.minperiodicduration, emitter.maxperiodicduration)
                            as f64;
                        if st.duration < 0.0 {
                            st.duration = 0.0;
                        }
                        st.emitted_this_period = 0;
                        if per_cap > 0 {
                            current_allowance = per_cap;
                        }
                        // Re-arm this emitter's instantaneous burst for
                        // the new on-period: without it the burst fired
                        // only in the first on-period and later periods
                        // never re-spawned it.
                        let burst = emitter.instantaneous as usize;
                        match self.instantaneous_remaining.get_mut(e_idx) {
                            Some(r) => {
                                // Bank the overwritten remainder —
                                // except at the FIRST ever on-transition,
                                // where the stored value is the
                                // constructor's initial burst and this
                                // re-arm is that same burst being armed
                                // (banking it too would double-count).
                                if st.period_started {
                                    banked_instantaneous_due =
                                        banked_instantaneous_due.saturating_add(*r);
                                }
                                *r = burst;
                            }
                            None => {
                                if st.period_started {
                                    banked_instantaneous_due =
                                        banked_instantaneous_due.saturating_add(burst);
                                }
                            }
                        }
                        st.period_started = true;
                        // Map-sequence initializers authored to restart
                        // with periodic emission restart their sequence
                        // at each new on-period.
                        {
                            let indices = restart_cache.get_or_insert_with(|| {
                                self.spec
                                    .compiled_initializers()
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(idx, init)| {
                                        let restart = match init {
                                            CompiledInitializer::MapSequenceAround {
                                                restart_with_periodic,
                                                ..
                                            }
                                            | CompiledInitializer::MapSequenceBetween {
                                                restart_with_periodic,
                                                ..
                                            } => *restart_with_periodic,
                                            _ => false,
                                        };
                                        restart.then_some(idx)
                                    })
                                    .collect::<Vec<usize>>()
                            });
                            for &idx in indices.iter() {
                                if let Some(c) = self.map_sequence_counters.get_mut(idx) {
                                    *c = 0;
                                }
                            }
                        }
                    } else {
                        let need = (st.duration - st.timer).max(0.0);
                        if need > 0.0 {
                            let consume = need.min(remaining);
                            st.timer += consume;
                            remaining -= consume;
                            on_time += consume;
                            if st.timer < st.duration {
                                break;
                            }
                        }
                        st.emitting = false;
                        st.timer = 0.0;
                        transitions += 1;
                        *transition_budget = transition_budget.saturating_sub(1);
                        // No banking at the off-transition itself: the
                        // still-unspent remainder stays in
                        // `instantaneous_remaining` and is banked by
                        // the NEXT off->on re-arm (above) at the moment
                        // it would be overwritten — cumulative across
                        // every transition of this step. If the step
                        // ends in the off-period, the due selection
                        // reads the stored remainder directly.
                        if per_cap > 0 {
                            completed_allowance += current_allowance;
                            current_allowance = 0;
                        }
                        st.emitted_this_period = 0;
                        st.delay = self
                            .rand_range(emitter.minperiodicdelay, emitter.maxperiodicdelay)
                            as f64;
                        if st.delay < 0.0 {
                            st.delay = 0.0;
                        }
                    }
                }
                if st.duration < 0.0 {
                    st.duration = 0.0;
                }
                if st.delay < 0.0 {
                    st.delay = 0.0;
                }
                self.emitter_periodic[e_idx] = st;
                active_dt = on_time as f32;
            }
            let mut to_spawn = 0usize;
            // This emitter's own unspent instantaneous burst (per-emitter tracking: a
            // global flag let one emitter's periodic spawns burn a later emitter's).
            let mut instantaneous_due = 0usize;
            if active_dt > 0.0 {
                // Total due across the step's transitions: every
                // overwritten remainder banked at its re-arm, plus the
                // final stored burst (the last re-arm's, or the stored
                // remainder when the last transition was off->on-free).
                // With no transition, the stored remainder alone is due.
                instantaneous_due = if period_transitions > 0 {
                    banked_instantaneous_due
                        .saturating_add(
                            self.instantaneous_remaining
                                .get(e_idx)
                                .copied()
                                .unwrap_or(0),
                        )
                        .min(max_count.max(1))
                } else {
                    self.instantaneous_remaining
                        .get(e_idx)
                        .copied()
                        .unwrap_or(0)
                        .min(max_count.max(1))
                };
                to_spawn += instantaneous_due;
            }
            // Product in f64, clamped to the particle cap before it becomes
            // accumulator debt: in f32 a huge-but-finite rate product
            // overflowed to infinity and was dropped (zero spawns at maximal
            // rate), and unclamped debt floors to a saturating count that
            // spawns for thousands of later frames.
            let add = emitter.rate as f64 * self.overrides.rate.max(0.0) as f64 * active_dt as f64;
            if add > 0.0 {
                let capped = add.min(max_count.max(1) as f64);
                self.emit_accumulators[e_idx] += capped;
            }
            if !self.emit_accumulators[e_idx].is_finite() {
                self.emit_accumulators[e_idx] = 0.0;
            }
            // Cap the debt: an uncapped accumulator (huge rate x long frame) floors to a
            // saturating `usize` and stays enormous for thousands of later frames.
            let cap = max_count.max(1) as f64;
            let acc = self.emit_accumulators[e_idx];
            let periodic = if acc > 0.0 {
                acc.floor().min(cap) as usize
            } else {
                0
            };
            self.emit_accumulators[e_idx] = (acc - periodic as f64).clamp(0.0, cap);
            // `flags & 2`: limit to one (rate) particle per frame; the
            // instantaneous burst above is not capped.
            let periodic = if emitter.flags & 2 != 0 {
                periodic.min(1)
            } else {
                periodic
            };
            to_spawn += periodic;
            // Per-period cap (`maxtoemitperperiod`, 0 = uncapped): this
            // step's spawns may not exceed the allowances of the
            // on-periods it touched (the continuing period's remainder
            // plus each completed/fresh period's full cap).
            if emitter.flags & 4 != 0 && emitter.maxtoemitperperiod > 0 && active_dt > 0.0 {
                let allowance = completed_allowance + current_allowance;
                to_spawn = (to_spawn as u64).min(allowance) as usize;
            }

            if active_dt <= 0.0 {
                // No spawn this step (the transitions consumed only
                // off-time): the banked remainder from this step's
                // re-arms is entirely unspent — persist it back into
                // the stored remainder instead of dropping it.
                if period_transitions > 0 && banked_instantaneous_due > 0 {
                    if let Some(remaining) = self.instantaneous_remaining.get_mut(e_idx) {
                        *remaining = remaining.saturating_add(banked_instantaneous_due);
                    }
                }
                continue;
            }
            let mut spawned_this = 0usize;
            for _ in 0..to_spawn {
                if self.particles.len() >= max_count {
                    break;
                }
                // Tree-wide live-particle budget: the per-instance cap
                // alone admitted instances × maxcount live particles.
                // Refused spawns leave the instantaneous burst unspent
                // (below), so it can still fire after particles die.
                if !self.try_charge_particle() {
                    break;
                }
                spawned_this += 1;
                let mut p = self.spawn_one_particle(emitter);
                // Anchor addition in f64, clamped: the f32 adds overflowed
                // to infinity for huge finite anchor/position values.
                let anchored = |v: Vec3| {
                    Vec3::new(
                        clamp_f64_to_f32(v.x as f64 + self.anchor.x as f64),
                        clamp_f64_to_f32(v.y as f64 + self.anchor.y as f64),
                        clamp_f64_to_f32(v.z as f64 + self.anchor.z as f64),
                    )
                };
                if self.worldspace {
                    p.position = anchored(p.position);
                    p.initial_position = anchored(p.initial_position);
                }
                self.next_id += 1;
                p.id = self.next_id;
                // Charged at admission above (`try_charge_particle`):
                // record the identity now that the id exists.
                *self.charged_ids.entry(p.id).or_insert(0) += 1;
                self.spawn_events.push(if self.worldspace {
                    p.position
                } else {
                    anchored(p.position)
                });
                self.spawn_event_parents.push(p.clone());
                self.particles.push(p);
            }
            // Spend only the instantaneous spawns this emitter actually produced: a
            // step capped at max_count (or at 0) must not burn the rest of its burst,
            // so it can still fire after older particles die.
            let spent = spawned_this.min(instantaneous_due);
            // Spawns spend the banked pre-transition remainder first:
            // after an off->on re-arm the stored remainder holds only
            // the fresh burst, so the banked portion of this step's
            // spawns must not be subtracted from it again.
            let spent_from_stored = if period_transitions > 0 {
                spent.saturating_sub(banked_instantaneous_due.min(spent))
            } else {
                spent
            };
            if spent_from_stored > 0 {
                if let Some(remaining) = self.instantaneous_remaining.get_mut(e_idx) {
                    *remaining = remaining.saturating_sub(spent_from_stored);
                }
            }
            // Multi-transition steps: spawns spend the banked remainder
            // first, so any of it left unspent (capped spawns) persists
            // back into the stored remainder — the local bank must not
            // evaporate at step end while the stored burst was already
            // overwritten by the last re-arm.
            let unspent_banked =
                banked_instantaneous_due.saturating_sub(spent.min(banked_instantaneous_due));
            if unspent_banked > 0 {
                if let Some(remaining) = self.instantaneous_remaining.get_mut(e_idx) {
                    *remaining = remaining.saturating_add(unspent_banked);
                }
            }
            // Per-period accounting: spawns fill completed periods'
            // allowances first; whatever remains belongs to the current
            // on-period (reset when the next period starts).
            if emitter.flags & 4 != 0 && emitter.maxtoemitperperiod > 0 {
                if let Some(st) = self.emitter_periodic.get_mut(e_idx) {
                    // Accumulate onto the continuing period's existing
                    // count (reset to 0 by the transition walk when a
                    // new period started this step): overwriting with
                    // just this step's spawns re-earned the allowance
                    // every step a period spanned.
                    st.emitted_this_period = if st.emitting {
                        (st.emitted_this_period as u64)
                            .saturating_add(
                                (spawned_this as u64).saturating_sub(completed_allowance),
                            )
                            .min(emitter.maxtoemitperperiod as u64) as u32
                    } else {
                        0
                    };
                }
            }
        }
        // Aggregate legacy flag: recomputed (not only set) every step,
        // so a spec swap that adds/re-arms a burst clears a previously
        // spent flag instead of leaving it set over unspent bursts.
        self.spawned_instantaneous = spec.emitter.iter().any(|e| e.instantaneous > 0)
            && spec
                .emitter
                .iter()
                .zip(self.instantaneous_remaining.iter())
                .all(|(e, r)| e.instantaneous == 0 || *r == 0);
        if crosses_emit_until {
            self.emitting = false;
        }

        // 3. Run operators and integrate active particles
        let operators = self.spec.operators();
        let cps = self.control_points;
        // The authoritative f64 clock, not its f32 mirror (which stops advancing
        // against large elapsed times in long sessions).
        let time = self.elapsed_time_f64;

        let (anchor, worldspace) = (self.anchor, self.worldspace);
        // Vortex/attract centers are anchor-relative (like the
        // control points they read); worldspace particles are
        // absolute, so their centers gain the anchor (see
        // `apply_with_center_offset`).
        let center_offset = if worldspace { anchor } else { Vec3::ZERO };
        let mut deaths = Vec::new();
        let mut death_parents: Vec<SingleParticle> = Vec::new();
        // Charged identity is by particle id (`charged_ids`), not by
        // position: external edits to the public list (reorder /
        // insert / remove) made the first-`charged_particles`
        // positional guess refund an uncharged particle's death
        // (and leak the real charged slot). Only a charged id's
        // removal refunds a slot; an uncharged external particle
        // dying here must not refund somebody else's budget.
        let mut charged_removed = 0usize;
        let mut charged_removed_ids: Vec<u64> = Vec::new();
        // Per-id occurrence counter for this pass: with duplicate ids
        // refcounted in `charged_ids`, only the first `count`
        // occurrences of an id are charged — a second duplicate dying
        // in the same pass beyond the refcount must not refund a
        // slot it never held.
        let mut charged_occurrences: std::collections::HashMap<u64, usize> =
            std::collections::HashMap::new();
        self.particles.retain_mut(|p| {
            let occurrence = {
                let e = charged_occurrences.entry(p.id).or_insert(0);
                *e += 1;
                *e
            };
            let charged = occurrence <= self.charged_ids.get(&p.id).copied().unwrap_or(0);
            p.age += dt as f64;
            let death_pos = if worldspace {
                p.position
            } else {
                // Anchor + position in f64, clamped (like the spawn
                // anchor above): the f32 add overflowed to infinity for
                // huge finite anchor/position pairs.
                Vec3::new(
                    clamp_f64_to_f32(anchor.x as f64 + p.position.x as f64),
                    clamp_f64_to_f32(anchor.y as f64 + p.position.y as f64),
                    clamp_f64_to_f32(anchor.z as f64 + p.position.z as f64),
                )
            };
            // A particle externally marked `alive = false` dies here
            // like an aged-out one (death event included): skipping
            // the flag kept dead particles simulating and drawing.
            if !p.alive || p.age >= p.lifetime as f64 {
                deaths.push(death_pos);
                death_parents.push(p.clone());
                if charged {
                    charged_removed += 1;
                    charged_removed_ids.push(p.id);
                }
                return false;
            }
            let life_frac = ((p.age / p.lifetime.max(0.0001) as f64).clamp(0.0, 1.0)) as f32;

            for op in operators.iter() {
                op.apply_with_parent(
                    p,
                    dt,
                    life_frac,
                    time,
                    &cps,
                    center_offset,
                    self.event_parent.as_deref(),
                );
            }
            // A NaN / inf from a bad expression would corrupt the vertex buffer.
            // Age/lifetime ride along: a NaN lifetime never satisfies
            // `age >= lifetime` (immortal particle feeding NaN life
            // fractions into every operator and vertex), so the
            // post-step filter is the only place it can die.
            let finite = p.position.is_finite()
                && p.velocity.is_finite()
                && p.size.is_finite()
                && p.alpha.is_finite()
                && p.rotation.is_finite()
                && p.angular_velocity.is_finite()
                && p.color.is_finite()
                && p.age.is_finite()
                && p.lifetime.is_finite();
            // Post-operator alive/lifetime recheck: an operator may
            // have killed the particle (`alive = false`), aged it past
            // its lifetime, or shrunk the lifetime under its age this
            // step — the pre-operator check above cannot see any of
            // those, and the particle otherwise drew one extra frame
            // (and its death event fired a frame late).
            let exhausted = !p.alive || p.age >= p.lifetime as f64;
            if !finite || exhausted {
                // Non-finite removal is a death like any other: emit the
                // death event (position sanitised per component, since
                // the raw position is exactly what went non-finite).
                let pos = if worldspace {
                    p.position
                } else {
                    Vec3::new(
                        clamp_f64_to_f32(anchor.x as f64 + p.position.x as f64),
                        clamp_f64_to_f32(anchor.y as f64 + p.position.y as f64),
                        clamp_f64_to_f32(anchor.z as f64 + p.position.z as f64),
                    )
                };
                deaths.push(Vec3::new(
                    if pos.x.is_finite() { pos.x } else { 0.0 },
                    if pos.y.is_finite() { pos.y } else { 0.0 },
                    if pos.z.is_finite() { pos.z } else { 0.0 },
                ));
                death_parents.push(p.clone());
                if charged {
                    charged_removed += 1;
                    charged_removed_ids.push(p.id);
                }
                return false;
            }
            true
        });
        // Drop the dead charged occurrences (a stale id must not
        // re-charge a later externally cloned particle on reconcile):
        // decrement the refcount per charged death, removing the
        // identity only when its last charged occurrence died — a
        // surviving duplicate keeps its charged identity.
        for id in charged_removed_ids {
            if let Some(count) = self.charged_ids.get_mut(&id) {
                *count -= 1;
                if *count == 0 {
                    self.charged_ids.remove(&id);
                }
            }
        }
        // Refund the tree budget only for charged removals, clamped to
        // this instance's remaining charge.
        if charged_removed > 0 {
            self.refund_particles(charged_removed);
        }
        self.death_events = deaths;
        self.death_event_parents = death_parents;
        // Previous-step-exit capture: the next step's control-point
        // velocities measure displacement from here.
        self.prev_control_points = self.control_points;
    }

    fn spawn_one_particle(&mut self, emitter: &ParticleEmitterSpec) -> SingleParticle {
        let cp_pos = self
            .control_points
            .get(emitter.controlpoint)
            .copied()
            .unwrap_or(Vec3::ZERO);
        // Spawn positioning in f64 clamped: the f32 origin sum and the
        // random-offset products overflowed to infinity for huge (finite)
        // emitter/control-point/direction values.
        let origin_offset = emitter.origin_vec3();
        let origin64 = [
            cp_pos.x as f64 + origin_offset.x as f64,
            cp_pos.y as f64 + origin_offset.y as f64,
            cp_pos.z as f64 + origin_offset.z as f64,
        ];
        let dirs = emitter.directions_vec3();

        let pos = if emitter.name.trim().eq_ignore_ascii_case("boxrandom") {
            // Saturating parsers like the sphere path below (`as_f64` +
            // `rand_range_f64`): a huge finite distancemax (1e308) saturates
            // to the f32 range instead of falling back to the 100 default
            // through the f32 casts in `parse_vec3_json`.
            let dmax = emitter.distancemax_vec3();
            let dmin = emitter.distancemin_vec3();
            let (mx, my, mz) = (
                (dmin.x as f64).abs(),
                (dmin.y as f64).abs(),
                (dmin.z as f64).abs(),
            );
            let axis_abs = [
                (dmax.x as f64).abs(),
                (dmax.y as f64).abs(),
                (dmax.z as f64).abs(),
            ];
            // Per-axis `distancemin`: each component's magnitude is
            // drawn in `[min, max]` for that axis independently (sign
            // random), so every participating axis stays outside its
            // inner face — the whole-point inner-box rejection below
            // alone left components inside their per-axis minimum
            // whenever another axis was outside. Degenerate axes
            // (min > max, non-finite) keep the signed uniform draw.
            let draw_axis = |me: &mut Self, hi: f64, lo: f64| -> f64 {
                if lo > 0.0 && lo <= hi && lo.is_finite() && hi.is_finite() {
                    let mag = me.rand_range_f64(lo, hi) as f64;
                    if me.rand01() < 0.5 {
                        -mag
                    } else {
                        mag
                    }
                } else {
                    me.rand_range_f64(-hi, hi) as f64
                }
            };
            let (mut rx, mut ry, mut rz) = (
                draw_axis(self, axis_abs[0], mx) as f32,
                draw_axis(self, axis_abs[1], my) as f32,
                draw_axis(self, axis_abs[2], mz) as f32,
            );
            // `distancemin` exclusion backstop: the inner box stays
            // empty (the sphere path's radial minimum, in box form).
            // Rejection sampling with a bounded attempt count; a
            // sample still inside after the attempts is pushed out
            // to the inner boundary along its thinnest axis instead
            // of looping (the degenerate `min >= max` case keeps the
            // outer sample).
            // Zero-range axes are automatically satisfied: a 2D emitter
            // (`distancemax "100 100 0"`, `distancemin` z = 0) has an
            // empty interval on z, so requiring `|z| < 0` there made
            // `inside` false for every sample and the exclusion dead.
            // An axis participates only when it has both a positive
            // inner half-extent and a positive outer range; with no
            // participating axis the inner box is empty.
            let inside = |x: f32, y: f32, z: f32| {
                let mut any = false;
                let mut all = true;
                for (c, m, ax) in [
                    (x, mx, axis_abs[0]),
                    (y, my, axis_abs[1]),
                    (z, mz, axis_abs[2]),
                ] {
                    if m > 0.0 && ax > 0.0 {
                        any = true;
                        if !((c as f64).abs() < m) {
                            all = false;
                        }
                    }
                }
                any && all
            };
            if inside(rx, ry, rz) {
                for _ in 0..16 {
                    rx = draw_axis(self, axis_abs[0], mx) as f32;
                    ry = draw_axis(self, axis_abs[1], my) as f32;
                    rz = draw_axis(self, axis_abs[2], mz) as f32;
                    if !inside(rx, ry, rz) {
                        break;
                    }
                }
                // Push-out only on axes with range: a positive inner
                // half-extent strictly inside the outer range. Other
                // axes (zero-range) keep their sample and are treated
                // as infinitely far from their inner face below.
                let eligible = |m: f64, ax: f64| m > 0.0 && m < ax;
                if inside(rx, ry, rz)
                    && (eligible(mx, axis_abs[0])
                        || eligible(my, axis_abs[1])
                        || eligible(mz, axis_abs[2]))
                {
                    // Push the component closest to its inner face (as a
                    // fraction of the inner half-extent) out to that face:
                    // the LARGEST fraction is closest to (or past) its
                    // face — the previous smallest-fraction choice pushed
                    // the component nearest the centre instead. Only
                    // eligible axes compete (ineligible axes read as
                    // −infinity, never the largest).
                    let frac = |c: f32, m: f64, ax: f64| {
                        if eligible(m, ax) {
                            (c as f64).abs() / m
                        } else {
                            f64::NEG_INFINITY
                        }
                    };
                    let (fx, fy, fz) = (
                        frac(rx, mx, axis_abs[0]),
                        frac(ry, my, axis_abs[1]),
                        frac(rz, mz, axis_abs[2]),
                    );
                    if fx >= fy && fx >= fz {
                        rx = if rx < 0.0 { -mx as f32 } else { mx as f32 };
                    } else if fy >= fz {
                        ry = if ry < 0.0 { -my as f32 } else { my as f32 };
                    } else {
                        rz = if rz < 0.0 { -mz as f32 } else { mz as f32 };
                    }
                }
            }
            Vec3::new(
                clamp_f64_to_f32(origin64[0] + rx as f64 * dirs.x as f64),
                clamp_f64_to_f32(origin64[1] + ry as f64 * dirs.y as f64),
                clamp_f64_to_f32(origin64[2] + rz as f64 * dirs.z as f64),
            )
        } else if emitter.name.trim().eq_ignore_ascii_case("sphererandom") {
            // Distance bounds may be scalars, single-token strings, or
            // vec3 spellings (string `"10 20 30"` / array `[10, 20, 30]`):
            // scalars read through `as_f64` (full f64 precision), the
            // string/array forms through the memoised vec3 parsers —
            // single-component forms splat to the scalar bound, genuine
            // vec3 bounds apply per axis below. `as_f64` alone dropped
            // every string/array spelling to the 0/100 defaults.
            let min_val = crate::scene_assets::scalar_unwrapped(&emitter.distancemin);
            let max_val = crate::scene_assets::scalar_unwrapped(&emitter.distancemax);
            // Memoised per spec (bounded classification): no per-spawn
            // string scans, however long the authored bound string is.
            let min_vec3_shaped = emitter.distancemin_vec3_shaped();
            let max_vec3_shaped = emitter.distancemax_vec3_shaped();
            let use_vec3 = min_vec3_shaped || max_vec3_shaped;
            let r_min = min_val
                .as_f64()
                .unwrap_or_else(|| emitter.distancemin_vec3().x as f64);
            let r_max = max_val
                .as_f64()
                .unwrap_or_else(|| emitter.distancemax_vec3().x as f64);
            // Distribution dimension from the particle-file flags:
            // bit 2 is `perspective` — set = 3D volume distribution
            // (radius^(1/3), whole sphere), clear (ortho) = planar
            // 2D distribution (radius^(1/2), disk in the XY plane).
            // The radius draw is uniform in the dim-volume between
            // the bounds: `u^(1/dim)` mapped over `[min^dim, max^dim]`
            // (a plain uniform radius over-densifies the centre).
            let dim: f64 = if self.spec.flags & 4 != 0 { 3.0 } else { 2.0 };
            let planar = dim == 2.0;
            let radius3: [f64; 3] = if use_vec3 {
                // Per-axis bounds from the memoised vec3 parsers, drawn
                // with the same volume-uniform `u` per component. A
                // scalar-shaped bound (the other bound carried the
                // vec3 spelling) splats as the scalar radius through
                // the full-precision `as_f64` reads above, not the
                // f32 vec3 parser — a >f32::MAX scalar bound saturated
                // to f32::MAX in the parser while the scalar path
                // kept the f64 value.
                let mn = emitter.distancemin_vec3();
                let mx = emitter.distancemax_vec3();
                let mins = if min_vec3_shaped {
                    [mn.x as f64, mn.y as f64, mn.z as f64]
                } else {
                    [r_min; 3]
                };
                let maxs = if max_vec3_shaped {
                    [mx.x as f64, mx.y as f64, mx.z as f64]
                } else {
                    [r_max; 3]
                };
                let u = self.rand01() as f64;
                std::array::from_fn(|axis| {
                    let (lo, hi) = (mins[axis], maxs[axis]);
                    if lo >= 0.0 && hi >= lo && lo.is_finite() && hi.is_finite() {
                        let lo_pow = lo.powf(dim);
                        let hi_pow = hi.powf(dim);
                        if hi_pow.is_finite() && lo_pow.is_finite() {
                            (lo_pow + (hi_pow - lo_pow) * u).max(0.0).powf(1.0 / dim)
                        } else {
                            self.rand_range_f64(lo, hi) as f64
                        }
                    } else {
                        self.rand_range_f64(lo, hi) as f64
                    }
                })
            } else {
                let radius =
                    if r_min >= 0.0 && r_max >= r_min && r_min.is_finite() && r_max.is_finite() {
                        let u = self.rand01() as f64;
                        let lo_pow = r_min.powf(dim);
                        let hi_pow = r_max.powf(dim);
                        if hi_pow.is_finite() && lo_pow.is_finite() {
                            clamp_f64_to_f32(
                                (lo_pow + (hi_pow - lo_pow) * u).max(0.0).powf(1.0 / dim),
                            )
                        } else {
                            self.rand_range_f64(r_min, r_max)
                        }
                    } else {
                        self.rand_range_f64(r_min, r_max)
                    };
                [radius as f64; 3]
            };
            let theta = self.rand_range(0.0, std::f32::consts::TAU);
            // WE sphere `cone` (0..1, applied to spawn positions, not
            // velocity): `0` = whole sphere (the legacy uniform-sphere
            // draw below), `1` = the +X point. In between, directions
            // are uniform in a spherical cap around +X whose half-angle
            // is `(1 - cone) * π`.
            let cone = if emitter.cone.is_finite() {
                emitter.cone.clamp(0.0, 1.0) as f64
            } else {
                0.0
            };
            let unit = if planar {
                // Ortho/planar distribution: direction in the XY plane
                // only. The sphere `cone` applies here too, as a planar
                // wedge around +X with half-angle `(1 - cone) * π`
                // (`cone = 1` is the +X point): remap the uniform theta
                // draw into the wedge instead of drawing again. The
                // `sign` forcing after still applies per axis.
                let ang = if cone <= 0.0 {
                    theta as f64
                } else {
                    let half = (1.0 - cone) * std::f64::consts::PI;
                    (theta as f64 / std::f64::consts::TAU) * (2.0 * half) - half
                };
                [ang.cos(), ang.sin(), 0.0]
            } else if cone <= 0.0 {
                let phi = self.rand_range(-1.0, 1.0).acos();
                [
                    phi.sin() as f64 * theta.cos() as f64,
                    phi.sin() as f64 * theta.sin() as f64,
                    phi.cos() as f64,
                ]
            } else {
                let cos_min = ((1.0 - cone) * std::f64::consts::PI).cos();
                let cos_x = self.rand_range_f64(cos_min, 1.0) as f64;
                let sin_x = (1.0 - cos_x * cos_x).max(0.0).sqrt();
                [
                    cos_x,
                    sin_x * theta.cos() as f64,
                    sin_x * theta.sin() as f64,
                ]
            };
            let mut off64 = [
                unit[0] * dirs.x as f64 * radius3[0],
                unit[1] * dirs.y as f64 * radius3[1],
                unit[2] * dirs.z as f64 * radius3[2],
            ];
            // WE sphere `sign` (ivec3): force each spawn-offset axis to
            // its signed side (component > 0 positive, < 0 negative,
            // 0 unrestricted).
            let sign = [emitter.sign.x, emitter.sign.y, emitter.sign.z];
            for axis in 0..3 {
                if sign[axis] > 0.0 {
                    off64[axis] = off64[axis].abs();
                } else if sign[axis] < 0.0 {
                    off64[axis] = -off64[axis].abs();
                }
            }
            Vec3::new(
                clamp_f64_to_f32(origin64[0] + off64[0]),
                clamp_f64_to_f32(origin64[1] + off64[1]),
                clamp_f64_to_f32(origin64[2] + off64[2]),
            )
        } else {
            // Unknown emitter name: no distribution — spawn at the
            // emitter origin instead of falling through to the sphere
            // draw above (every unrecognized spelling used to scatter
            // particles through the sphere volume).
            Vec3::new(
                clamp_f64_to_f32(origin64[0]),
                clamp_f64_to_f32(origin64[1]),
                clamp_f64_to_f32(origin64[2]),
            )
        };

        let mut p = SingleParticle {
            position: pos,
            initial_position: pos,
            velocity: Vec3::ZERO,
            rotation: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            color: Vec3::ONE,
            initial_color: Vec3::ONE,
            alpha: 1.0,
            initial_alpha: 1.0,
            size: 20.0,
            initial_size: 20.0,
            oscillate_base_alpha: 1.0,
            oscillate_base_size: 20.0,
            age: 0.0,
            lifetime: 5.0,
            noise_seed: self.rand01(),
            alive: true,
            id: 0,
        };

        // Emitter velocity (WE `speedmin`/`speedmax`, kept separate from
        // the sphere-spawn `cone`/`sign` above): along the spawn offset
        // direction (falling back to the `directions` forward axis for a
        // zero offset), at a random speed in the authored range.
        // Initializers below may still override or add to this velocity.
        if emitter.speedmin.is_finite()
            && emitter.speedmax.is_finite()
            && (emitter.speedmin > 0.0 || emitter.speedmax > 0.0)
        {
            let unit64 = |v: [f64; 3]| -> Option<[f64; 3]> {
                let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
                (len > 1e-12 && len.is_finite()).then_some([v[0] / len, v[1] / len, v[2] / len])
            };
            let offset = [
                p.position.x as f64 - origin64[0],
                p.position.y as f64 - origin64[1],
                p.position.z as f64 - origin64[2],
            ];
            let fwd = unit64([dirs.x as f64, dirs.y as f64, dirs.z as f64]);
            let dir = unit64(offset).or(fwd).unwrap_or([0.0, 0.0, 1.0]);
            let speed =
                self.rand_range_f64(emitter.speedmin as f64, emitter.speedmax as f64) as f64;
            p.velocity = Vec3::new(
                clamp_f64_to_f32(dir[0] * speed),
                clamp_f64_to_f32(dir[1] * speed),
                clamp_f64_to_f32(dir[2] * speed),
            );
        }

        let spec = self.spec.clone();
        // Compiled once per file (capped like the operator list):
        // initializers run per spawn, so an unbounded list is
        // per-spawn freeze work, and their vec3 fields re-parsed the
        // JSON on every spawn.
        for (init_idx, init) in spec.compiled_initializers().iter().enumerate() {
            match init {
                CompiledInitializer::Lifetime { min, max, exponent } => {
                    p.lifetime = self.rand_range_f64_exp(*min, *max, *exponent).max(0.05);
                }
                CompiledInitializer::Size { min, max, exponent } => {
                    p.size = self.rand_range_f64_exp(*min, *max, *exponent);
                    p.initial_size = p.size;
                }
                CompiledInitializer::Alpha { min, max, exponent } => {
                    p.alpha = self.rand_range_f64_exp(*min, *max, *exponent);
                    p.initial_alpha = p.alpha;
                }
                CompiledInitializer::Color { min, max, exponent } => {
                    let u = self.rand01() as f64;
                    let e = if exponent.is_finite() && *exponent > 0.0 {
                        *exponent
                    } else {
                        1.0
                    };
                    let t = (if e == 1.0 { u } else { u.powf(e) }) as f32;
                    p.color = min.lerp(*max, t);
                    p.initial_color = p.color;
                }
                CompiledInitializer::Velocity { min, max, exponent } => {
                    p.velocity = Vec3::new(
                        self.rand_range_exp(min.x, max.x, *exponent),
                        self.rand_range_exp(min.y, max.y, *exponent),
                        self.rand_range_exp(min.z, max.z, *exponent),
                    );
                }
                CompiledInitializer::Rotation { min, max, exponent } => {
                    p.rotation = Vec3::new(
                        self.rand_range_exp(min.x, max.x, *exponent),
                        self.rand_range_exp(min.y, max.y, *exponent),
                        self.rand_range_exp(min.z, max.z, *exponent),
                    );
                }
                CompiledInitializer::AngularVelocity { min, max, exponent } => {
                    p.angular_velocity = Vec3::new(
                        self.rand_range_exp(min.x, max.x, *exponent),
                        self.rand_range_exp(min.y, max.y, *exponent),
                        self.rand_range_exp(min.z, max.z, *exponent),
                    );
                }
                CompiledInitializer::TurbulentVelocity {
                    speed_min,
                    speed_max,
                    scale,
                    offset,
                    forward,
                    time_scale,
                    phase_min,
                    phase_max,
                    right,
                    exponent,
                } => {
                    // Turbulent velocity: a noise-sampled direction
                    // (per-particle phase + time-shifted spawn position)
                    // limited to a cone around `forward` by `scale`
                    // (0 = straight forward, 1 = all directions, 2 =
                    // can wind over itself), tilted by `offset` around
                    // `right`, at a random speed in the authored range.
                    fn rotate_axis(v: [f64; 3], axis: [f64; 3], angle: f64) -> [f64; 3] {
                        let (sin_a, cos_a) = angle.sin_cos();
                        let cross = [
                            axis[1] * v[2] - axis[2] * v[1],
                            axis[2] * v[0] - axis[0] * v[2],
                            axis[0] * v[1] - axis[1] * v[0],
                        ];
                        let dot = axis[0] * v[0] + axis[1] * v[1] + axis[2] * v[2];
                        [
                            v[0] * cos_a + cross[0] * sin_a + axis[0] * dot * (1.0 - cos_a),
                            v[1] * cos_a + cross[1] * sin_a + axis[1] * dot * (1.0 - cos_a),
                            v[2] * cos_a + cross[2] * sin_a + axis[2] * dot * (1.0 - cos_a),
                        ]
                    }
                    fn unit64(v: [f64; 3]) -> Option<[f64; 3]> {
                        let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
                        (len > 1e-4 && len.is_finite()).then_some([
                            v[0] / len,
                            v[1] / len,
                            v[2] / len,
                        ])
                    }
                    let forward_unit = normalize_vec3_f64(*forward);
                    let forward = if forward_unit == Vec3::ZERO {
                        Vec3::Y
                    } else {
                        forward_unit
                    };
                    let right_unit = normalize_vec3_f64(*right);
                    let speed = self.rand_range_f64_exp(*speed_min, *speed_max, *exponent) as f64;
                    let phase = self.rand_range_exp(*phase_min, *phase_max, *exponent) as f64;
                    let t = wrap_turbulence_time(*time_scale, self.elapsed_time_f64) as f64;
                    let sx = p.position.x as f64 * 0.1 + t + phase;
                    let sy = p.position.y as f64 * 0.1 + t + phase * 0.7;
                    let sz = p.position.z as f64 * 0.1 + t + phase * 1.3;
                    let noise = [(sy + sz).sin(), (sz + sx).cos(), (sx + sy).sin()];
                    let fwd = [forward.x as f64, forward.y as f64, forward.z as f64];
                    let right = if right_unit == Vec3::ZERO {
                        Vec3::Z
                    } else {
                        right_unit
                    };
                    let right_axis = [right.x as f64, right.y as f64, right.z as f64];
                    let mut dir = unit64(noise).unwrap_or(fwd);
                    if *scale <= 0.0 {
                        dir = fwd;
                    } else if *scale < 2.0 {
                        let dot =
                            (dir[0] * fwd[0] + dir[1] * fwd[1] + dir[2] * fwd[2]).clamp(-1.0, 1.0);
                        let angle_norm = dot.acos() / std::f64::consts::PI;
                        let max_angle_norm = (*scale as f64) * 0.5;
                        if angle_norm > max_angle_norm {
                            let excess = (angle_norm - max_angle_norm) * std::f64::consts::PI;
                            let cross = [
                                dir[1] * fwd[2] - dir[2] * fwd[1],
                                dir[2] * fwd[0] - dir[0] * fwd[2],
                                dir[0] * fwd[1] - dir[1] * fwd[0],
                            ];
                            let axis = unit64(cross).unwrap_or_else(|| {
                                let alt = [
                                    fwd[1] * right_axis[2] - fwd[2] * right_axis[1],
                                    fwd[2] * right_axis[0] - fwd[0] * right_axis[2],
                                    fwd[0] * right_axis[1] - fwd[1] * right_axis[0],
                                ];
                                unit64(alt).unwrap_or([1.0, 0.0, 0.0])
                            });
                            dir = rotate_axis(dir, axis, excess);
                        }
                    }
                    if offset.abs() > 1e-4 {
                        dir = rotate_axis(dir, right_axis, -(*offset as f64));
                    }
                    p.velocity = Vec3::new(
                        clamp_f64_to_f32(p.velocity.x as f64 + dir[0] * speed),
                        clamp_f64_to_f32(p.velocity.y as f64 + dir[1] * speed),
                        clamp_f64_to_f32(p.velocity.z as f64 + dir[2] * speed),
                    );
                }
                CompiledInitializer::MapSequenceAround {
                    control_point,
                    count,
                    mirror,
                    bounds_min,
                    bounds_max,
                    restart_with_periodic: _,
                    axis,
                    speed_min,
                    speed_max,
                } => {
                    let seq = self.next_map_sequence(init_idx);
                    let center = self
                        .control_points
                        .get(*control_point)
                        .copied()
                        .unwrap_or(Vec3::ZERO);
                    let count_u = (*count).max(1) as u64;
                    let step = if *mirror && count_u > 1 {
                        // Endpoint-inclusive ping-pong (like Between):
                        // period 2*count-2, endpoints visited once per
                        // cycle instead of doubled (2*count repeated
                        // the first/last steps).
                        let last = count_u - 1;
                        let period = 2 * last;
                        let phase = seq % period;
                        if phase <= last {
                            phase
                        } else {
                            2 * last - phase
                        }
                    } else {
                        seq % count_u
                    };
                    // Weighted lerp form: `(max - min)` overflows to
                    // inf for opposite-huge bounds (and inf * 0 = NaN
                    // at f=0); `a*(1-f) + b*f` with f clamped to [0,1]
                    // stays finite for finite huge endpoints.
                    let frac_t = (step as f64 / count_u as f64).clamp(0.0, 1.0);
                    let frac = bounds_min * (1.0 - frac_t) + bounds_max * frac_t;
                    let angle = frac * std::f64::consts::TAU;
                    let axis_n = normalize_vec3_f64(*axis);
                    let axis_u = if axis_n == Vec3::ZERO {
                        Vec3::Z
                    } else {
                        axis_n
                    };
                    let axis64 = [axis_u.x as f64, axis_u.y as f64, axis_u.z as f64];
                    let rel = [
                        p.position.x as f64 - center.x as f64,
                        p.position.y as f64 - center.y as f64,
                        p.position.z as f64 - center.z as f64,
                    ];
                    let axial = rel[0] * axis64[0] + rel[1] * axis64[1] + rel[2] * axis64[2];
                    let radial0 = [
                        rel[0] - axis64[0] * axial,
                        rel[1] - axis64[1] * axial,
                        rel[2] - axis64[2] * axial,
                    ];
                    let rlen =
                        (radial0[0].powi(2) + radial0[1].powi(2) + radial0[2].powi(2)).sqrt();
                    let unit3 = |v: [f64; 3]| -> [f64; 3] {
                        let l = (v[0].powi(2) + v[1].powi(2) + v[2].powi(2)).sqrt();
                        if l > 0.0 && l.is_finite() {
                            [v[0] / l, v[1] / l, v[2] / l]
                        } else {
                            [0.0, 0.0, 0.0]
                        }
                    };
                    // Circle basis: the spawn radial direction (radius is
                    // the emitter spawn distance from the control point,
                    // so binding the emitter to the same point fixes the
                    // circle size), or any perpendicular when spawning
                    // exactly at the center.
                    let u0 = if rlen > 0.0 && rlen.is_finite() {
                        [radial0[0] / rlen, radial0[1] / rlen, radial0[2] / rlen]
                    } else if axis64[2].abs() < 0.9 {
                        unit3([
                            axis64[1] * 1.0 - axis64[2] * 0.0,
                            axis64[2] * 0.0 - axis64[0] * 1.0,
                            axis64[0] * 0.0 - axis64[1] * 0.0,
                        ])
                    } else {
                        unit3([
                            axis64[1] * 0.0 - axis64[2] * 1.0,
                            axis64[2] * 0.0 - axis64[0] * 0.0,
                            axis64[0] * 1.0 - axis64[1] * 0.0,
                        ])
                    };
                    let w0 = [
                        axis64[1] * u0[2] - axis64[2] * u0[1],
                        axis64[2] * u0[0] - axis64[0] * u0[2],
                        axis64[0] * u0[1] - axis64[1] * u0[0],
                    ];
                    let (sin_a, cos_a) = angle.sin_cos();
                    let radial_dir = [
                        u0[0] * cos_a + w0[0] * sin_a,
                        u0[1] * cos_a + w0[1] * sin_a,
                        u0[2] * cos_a + w0[2] * sin_a,
                    ];
                    let tangent_dir = [
                        axis64[1] * radial_dir[2] - axis64[2] * radial_dir[1],
                        axis64[2] * radial_dir[0] - axis64[0] * radial_dir[2],
                        axis64[0] * radial_dir[1] - axis64[1] * radial_dir[0],
                    ];
                    let pos = Vec3::new(
                        clamp_f64_to_f32(
                            center.x as f64 + radial_dir[0] * rlen + axis64[0] * axial,
                        ),
                        clamp_f64_to_f32(
                            center.y as f64 + radial_dir[1] * rlen + axis64[1] * axial,
                        ),
                        clamp_f64_to_f32(
                            center.z as f64 + radial_dir[2] * rlen + axis64[2] * axial,
                        ),
                    );
                    p.position = pos;
                    p.initial_position = pos;
                    // Velocity in the local frame: x along the circle
                    // (tangential), y outward radial, z along the axis,
                    // each drawn from its authored speed range.
                    let vt = self.rand_range(speed_min.x, speed_max.x) as f64;
                    let vr = self.rand_range(speed_min.y, speed_max.y) as f64;
                    let va = self.rand_range(speed_min.z, speed_max.z) as f64;
                    // += (not replace): velocity from earlier
                    // initializers (velocityrandom, inherit, …) is
                    // preserved and the circle-frame speed adds on
                    // top, matching how the other velocity
                    // initializers compose in sequence order.
                    p.velocity = Vec3::new(
                        clamp_f64_to_f32(
                            p.velocity.x as f64
                                + tangent_dir[0] * vt
                                + radial_dir[0] * vr
                                + axis64[0] * va,
                        ),
                        clamp_f64_to_f32(
                            p.velocity.y as f64
                                + tangent_dir[1] * vt
                                + radial_dir[1] * vr
                                + axis64[1] * va,
                        ),
                        clamp_f64_to_f32(
                            p.velocity.z as f64
                                + tangent_dir[2] * vt
                                + radial_dir[2] * vr
                                + axis64[2] * va,
                        ),
                    );
                }
                CompiledInitializer::MapSequenceBetween {
                    start,
                    end,
                    count,
                    mirror,
                    bounds_min,
                    bounds_max,
                    restart_with_periodic: _,
                    arc_amount,
                    arc_direction,
                    size_reduction_amount,
                    speed_min,
                    speed_max,
                    offset,
                } => {
                    let seq = self.next_map_sequence(init_idx);
                    let start_cp = self
                        .control_points
                        .get(*start)
                        .copied()
                        .unwrap_or(Vec3::ZERO);
                    let end_cp = self.control_points.get(*end).copied().unwrap_or(Vec3::ZERO);
                    let count_u = (*count).max(1) as u64;
                    let step_frac = if count_u <= 1 {
                        0.0
                    } else {
                        let last = count_u - 1;
                        let step = if *mirror {
                            let period = 2 * last;
                            let phase = seq % period;
                            if phase <= last {
                                phase
                            } else {
                                2 * last - phase
                            }
                        } else {
                            seq % count_u
                        };
                        step as f64 / last as f64
                    };
                    // Weighted lerp form (see MapSequenceAround): the
                    // difference form overflows for opposite-huge bounds.
                    let t = bounds_min * (1.0 - step_frac.clamp(0.0, 1.0))
                        + bounds_max * step_frac.clamp(0.0, 1.0);
                    let line = [
                        end_cp.x as f64 - start_cp.x as f64,
                        end_cp.y as f64 - start_cp.y as f64,
                        end_cp.z as f64 - start_cp.z as f64,
                    ];
                    let line_len = (line[0].powi(2) + line[1].powi(2) + line[2].powi(2)).sqrt();
                    let mut pos64 = [
                        start_cp.x as f64 + line[0] * t,
                        start_cp.y as f64 + line[1] * t,
                        start_cp.z as f64 + line[2] * t,
                    ];
                    if *arc_amount != 0.0 && arc_amount.is_finite() {
                        // Parabolic arc bulge: amount * 4t(1-t) of the
                        // chord length along the arc direction (the
                        // screen-plane perpendicular when none authored).
                        let mut arc_dir = normalize_vec3_f64(*arc_direction);
                        if arc_dir == Vec3::ZERO {
                            arc_dir = normalize_vec3_f64(Vec3::new(
                                clamp_f64_to_f32(-line[1]),
                                clamp_f64_to_f32(line[0]),
                                0.0,
                            ));
                            if arc_dir == Vec3::ZERO {
                                // Chord parallel to Z: Vec3::Z would bulge
                                // along the chord itself. Use a cross
                                // product perpendicular instead
                                // (cross(chord, X) = (0, chord.z, -chord.y)).
                                arc_dir = normalize_vec3_f64(Vec3::new(
                                    0.0,
                                    clamp_f64_to_f32(line[2]),
                                    clamp_f64_to_f32(-line[1]),
                                ));
                                if arc_dir == Vec3::ZERO {
                                    arc_dir = Vec3::X;
                                }
                            }
                        }
                        let bulge = *arc_amount as f64 * 4.0 * t * (1.0 - t) * line_len;
                        pos64[0] += arc_dir.x as f64 * bulge;
                        pos64[1] += arc_dir.y as f64 * bulge;
                        pos64[2] += arc_dir.z as f64 * bulge;
                    }
                    // Authored `offset` translation shifts every
                    // placed position (after the arc bulge).
                    pos64[0] += offset.x as f64;
                    pos64[1] += offset.y as f64;
                    pos64[2] += offset.z as f64;
                    p.position = Vec3::new(
                        clamp_f64_to_f32(pos64[0]),
                        clamp_f64_to_f32(pos64[1]),
                        clamp_f64_to_f32(pos64[2]),
                    );
                    p.initial_position = p.position;
                    // Velocity in the line-local frame (x along the
                    // line, y/z perpendicular), ADDED to any velocity
                    // from earlier initializers: authored
                    // `speedmin`/`speedmax` ranges move the placed
                    // particle, absent keys (zero defaults) preserve
                    // the prior velocity instead of zeroing it —
                    // placed particles without authored speeds still
                    // do not move on their own.
                    {
                        let unit3 = |v: [f64; 3]| -> [f64; 3] {
                            let l = (v[0].powi(2) + v[1].powi(2) + v[2].powi(2)).sqrt();
                            if l > 0.0 && l.is_finite() {
                                [v[0] / l, v[1] / l, v[2] / l]
                            } else {
                                [0.0, 0.0, 0.0]
                            }
                        };
                        let dir = unit3(line);
                        let u0 = if dir[2].abs() < 0.9 {
                            unit3([
                                dir[1] * 1.0 - dir[2] * 0.0,
                                dir[2] * 0.0 - dir[0] * 1.0,
                                dir[0] * 0.0 - dir[1] * 0.0,
                            ])
                        } else {
                            unit3([
                                dir[1] * 0.0 - dir[2] * 1.0,
                                dir[2] * 0.0 - dir[0] * 0.0,
                                dir[0] * 1.0 - dir[1] * 0.0,
                            ])
                        };
                        let w0 = [
                            dir[1] * u0[2] - dir[2] * u0[1],
                            dir[2] * u0[0] - dir[0] * u0[2],
                            dir[0] * u0[1] - dir[1] * u0[0],
                        ];
                        let sx = self.rand_range(speed_min.x, speed_max.x) as f64;
                        let sy = self.rand_range(speed_min.y, speed_max.y) as f64;
                        let sz = self.rand_range(speed_min.z, speed_max.z) as f64;
                        p.velocity = Vec3::new(
                            clamp_f64_to_f32(
                                p.velocity.x as f64 + dir[0] * sx + u0[0] * sy + w0[0] * sz,
                            ),
                            clamp_f64_to_f32(
                                p.velocity.y as f64 + dir[1] * sx + u0[1] * sy + w0[1] * sz,
                            ),
                            clamp_f64_to_f32(
                                p.velocity.z as f64 + dir[2] * sx + u0[2] * sy + w0[2] * sz,
                            ),
                        );
                    }
                    if size_reduction_amount.is_finite() && *size_reduction_amount > 0.0 {
                        // Taper toward both ends: full size mid-line,
                        // `(1 - amount)` at the control points.
                        let amount = (*size_reduction_amount).clamp(0.0, 1.0) as f64;
                        let tt = t.clamp(0.0, 1.0);
                        let factor = (1.0 - amount * (1.0 - (std::f64::consts::PI * tt).sin()))
                            .clamp(0.0, 1.0);
                        p.size = clamp_f64_to_f32(p.size as f64 * factor);
                        p.initial_size = clamp_f64_to_f32(p.initial_size as f64 * factor);
                    }
                }
                CompiledInitializer::HsvColorRandom {
                    hue_min,
                    hue_max,
                    hue_steps,
                    saturation_min,
                    saturation_max,
                    value_min,
                    value_max,
                } => {
                    let hue = if *hue_steps > 1 {
                        let range = hue_max - hue_min;
                        let turns = range.round();
                        let whole = turns != 0.0 && (range - turns).abs() <= 1.0 / 360.0;
                        let step = if whole {
                            range / *hue_steps as f64
                        } else {
                            range / (*hue_steps as f64 - 1.0)
                        };
                        let idx = ((self.rand01() as f64 * *hue_steps as f64) as i32)
                            .min(hue_steps.saturating_sub(1));
                        hue_min + step * idx.max(0) as f64
                    } else {
                        // `huesteps <= 1` is still discrete: the single
                        // step lands on `huemin` (a continuous draw over
                        // the range invented hues the step count forbids).
                        *hue_min
                    };
                    let sat = self.rand_range_f64(*saturation_min, *saturation_max) as f64;
                    let val = self.rand_range_f64(*value_min, *value_max) as f64;
                    let rgb = hsv_to_rgb(hue, sat, val);
                    p.color = mul_vec3(p.color, rgb);
                    p.initial_color = mul_vec3(p.initial_color, rgb);
                }
                CompiledInitializer::ColorList {
                    colors,
                    hue_noise,
                    saturation_noise,
                    value_noise,
                } => {
                    if !colors.is_empty() {
                        let idx = ((self.rand01() as f64 * colors.len() as f64) as usize)
                            .min(colors.len() - 1);
                        let entry = colors[idx];
                        let hsv = rgb_to_hsv(entry);
                        let noisy = |centre: f64, noise: f64, rng: &mut Self| -> f64 {
                            let lo = (centre - noise).max(0.0);
                            let hi = (centre + noise).min(1.0);
                            if hi > lo {
                                lo + (hi - lo) * rng.rand01() as f64
                            } else {
                                lo
                            }
                        };
                        let h = noisy(hsv[0], *hue_noise, self);
                        let s = noisy(hsv[1], *saturation_noise, self);
                        let v = noisy(hsv[2], *value_noise, self);
                        let rgb = hsv_to_rgb(h, s, v);
                        p.color = mul_vec3(p.color, rgb);
                        p.initial_color = mul_vec3(p.initial_color, rgb);
                    }
                }
                CompiledInitializer::InheritControlPointVelocity {
                    control_point,
                    min,
                    max,
                } => {
                    let cp_vel = self
                        .control_point_velocities
                        .get(*control_point)
                        .copied()
                        .unwrap_or(Vec3::ZERO);
                    if cp_vel.x != 0.0 || cp_vel.y != 0.0 || cp_vel.z != 0.0 {
                        let share = self.rand_range_f64(*min, *max) as f64;
                        p.velocity = Vec3::new(
                            clamp_f64_to_f32(p.velocity.x as f64 + cp_vel.x as f64 * share),
                            clamp_f64_to_f32(p.velocity.y as f64 + cp_vel.y as f64 * share),
                            clamp_f64_to_f32(p.velocity.z as f64 + cp_vel.z as f64 * share),
                        );
                    }
                }
                CompiledInitializer::PositionOffsetRandom {
                    distance,
                    scale,
                    time_scale,
                    octaves,
                    directions,
                    sign,
                } => {
                    let time = self.elapsed_time_f64 * time_scale;
                    let pos = p.position;
                    let mut shift = [
                        fbm2(pos.x as f64 * scale, time, *octaves),
                        fbm2(time, pos.y as f64 * scale, *octaves),
                        fbm2(pos.z as f64 * scale, -time, *octaves),
                    ];
                    let dirs = [
                        directions.x as f64,
                        directions.y as f64,
                        directions.z as f64,
                    ];
                    let signs = [sign.x, sign.y, sign.z];
                    for axis in 0..3 {
                        shift[axis] *= dirs[axis] * distance;
                        if signs[axis] > 0.0 {
                            shift[axis] = shift[axis].abs();
                        } else if signs[axis] < 0.0 {
                            shift[axis] = -shift[axis].abs();
                        }
                    }
                    p.position = Vec3::new(
                        clamp_f64_to_f32(pos.x as f64 + shift[0]),
                        clamp_f64_to_f32(pos.y as f64 + shift[1]),
                        clamp_f64_to_f32(pos.z as f64 + shift[2]),
                    );
                    p.initial_position = p.position;
                }
                CompiledInitializer::RemapInitialValue { config } => {
                    let cps = self.control_points;
                    remap_apply(
                        config,
                        &mut p,
                        0.0,
                        self.elapsed_time_f64,
                        &cps,
                        Vec3::ZERO,
                        true,
                    );
                }
                CompiledInitializer::InheritInitialValueFromEvent { quantity, mode } => {
                    if let Some(parent) = &self.event_parent {
                        let parent = (**parent).clone();
                        apply_inherit(&mut p, &parent, *quantity, *mode, true);
                    }
                }
                CompiledInitializer::Other => {}
            }
        }

        let ov = self.overrides;
        // Override scaling in f64, saturating to the f32 range: a huge-but-
        // finite f32 product overflowed to infinity in f32 and reset the
        // whole field to its default; in f64 it saturates instead. Only a
        // NaN product (inf × 0 inputs) keeps the old defaults.
        let prod = |v: f32, f: f32| v as f64 * f as f64;
        p.lifetime = clamp_f64_to_f32(prod(p.lifetime, ov.lifetime)).max(0.05);
        let (size64, initial_size64) = (prod(p.size, ov.size), prod(p.initial_size, ov.size));
        if size64.is_nan() || initial_size64.is_nan() {
            p.size = 20.0;
            p.initial_size = 20.0;
        } else {
            p.size = clamp_f64_to_f32(size64);
            p.initial_size = clamp_f64_to_f32(initial_size64);
        }
        let (alpha64, initial_alpha64) = (prod(p.alpha, ov.alpha), prod(p.initial_alpha, ov.alpha));
        if alpha64.is_nan() || initial_alpha64.is_nan() {
            p.alpha = 1.0;
            p.initial_alpha = 1.0;
        } else {
            p.alpha = clamp_f64_to_f32(alpha64);
            p.initial_alpha = clamp_f64_to_f32(initial_alpha64);
        }
        let vel64 = [
            prod(p.velocity.x, ov.speed),
            prod(p.velocity.y, ov.speed),
            prod(p.velocity.z, ov.speed),
        ];
        if vel64.iter().any(|v| v.is_nan()) {
            p.velocity = Vec3::ZERO;
        } else {
            p.velocity = Vec3::new(
                clamp_f64_to_f32(vel64[0]),
                clamp_f64_to_f32(vel64[1]),
                clamp_f64_to_f32(vel64[2]),
            );
        }
        // The `speed` override scales angular velocity with the
        // linear velocity (WE `instanceoverride.speed` scales the
        // particle's speed as a whole): spinning particles kept
        // their authored spin under a slowed/speeded override.
        let ang64 = [
            prod(p.angular_velocity.x, ov.speed),
            prod(p.angular_velocity.y, ov.speed),
            prod(p.angular_velocity.z, ov.speed),
        ];
        if ang64.iter().any(|v| v.is_nan()) {
            p.angular_velocity = Vec3::ZERO;
        } else {
            p.angular_velocity = Vec3::new(
                clamp_f64_to_f32(ang64[0]),
                clamp_f64_to_f32(ang64[1]),
                clamp_f64_to_f32(ang64[2]),
            );
        }
        let color64 = |c: Vec3| {
            [
                c.x as f64 * ov.color.x as f64 * ov.brightness as f64,
                c.y as f64 * ov.color.y as f64 * ov.brightness as f64,
                c.z as f64 * ov.color.z as f64 * ov.brightness as f64,
            ]
        };
        let (col64, initial_col64) = (color64(p.color), color64(p.initial_color));
        if col64.iter().chain(&initial_col64).any(|v| v.is_nan()) {
            p.color = Vec3::ONE;
            p.initial_color = Vec3::ONE;
        } else {
            p.color = Vec3::new(
                clamp_f64_to_f32(col64[0]),
                clamp_f64_to_f32(col64[1]),
                clamp_f64_to_f32(col64[2]),
            );
            p.initial_color = Vec3::new(
                clamp_f64_to_f32(initial_col64[0]),
                clamp_f64_to_f32(initial_col64[1]),
                clamp_f64_to_f32(initial_col64[2]),
            );
        }
        // Capture the pre-oscillation bases at spawn (post-initializer,
        // post-override values): oscillate operators set
        // `base * multiplier` from these instead of compounding the
        // current alpha/size step over step.
        p.oscillate_base_alpha = p.alpha;
        p.oscillate_base_size = p.size;
        p
    }

    /// Emits 4 vertices (68 bytes each) and 6 indices per alive particle for `genericparticle.vert`.
    pub fn build_sprite_vertices(&self) -> (Vec<SpriteParticleVertex>, Vec<u16>) {
        let count = self.particles.len().min((u16::MAX as usize) / 4);
        let mut verts = Vec::with_capacity(count * 4);
        let mut indices = Vec::with_capacity(count * 6);

        let uvs = [[0.0f32, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]];

        let mut emitted = 0usize;
        // Non-finite particles (externally mutated public fields) are
        // skipped: a NaN/inf vertex component poisons the whole quad
        // (and any downstream blend) instead of drawing one bad sprite.
        for p in self
            .particles
            .iter()
            .filter(|p| {
                p.alive
                    && p.position.is_finite()
                    && p.velocity.is_finite()
                    && p.rotation.is_finite()
                    && p.color.is_finite()
                    && p.alpha.is_finite()
                    && p.size.is_finite()
                    && p.age.is_finite()
            })
            .take(count)
        {
            let base = (emitted * 4) as u16;
            emitted += 1;
            let norm_age = ((p.age / p.lifetime.max(0.0001) as f64).clamp(0.0, 1.0)) as f32;
            for uv in uvs {
                verts.push(SpriteParticleVertex {
                    position: p.position.to_array(),
                    texcoord_rot_size: [uv[0], uv[1], p.rotation.z, p.size * 0.5],
                    color: [p.color.x, p.color.y, p.color.z, p.alpha],
                    velocity_life: [p.velocity.x, p.velocity.y, p.velocity.z, norm_age],
                    rotation_xy: uv,
                });
            }
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }

        (verts, indices)
    }

    /// Emits 4 vertices (104 bytes each) and 6 indices per segment for `genericropeparticle.vert`.
    pub fn build_rope_vertices(&self) -> (Vec<RopeParticleVertex>, Vec<u16>) {
        if self.particles.len() < 2 {
            return (Vec::new(), Vec::new());
        }
        let seg_count = (self.particles.len() - 1).min((u16::MAX as usize) / 4);
        let mut verts = Vec::with_capacity(seg_count * 4);
        let mut indices = Vec::with_capacity(seg_count * 6);
        let total = seg_count as f32;

        let mut emitted = 0usize;
        for i in 0..seg_count {
            let p_start = &self.particles[i];
            let p_end = &self.particles[i + 1];
            // Segments touching a dead particle (externally marked
            // `alive = false`, pending the next retain) draw nothing.
            if !p_start.alive || !p_end.alive {
                continue;
            }
            let p_prev = if i > 0 {
                &self.particles[i - 1]
            } else {
                p_start
            };
            let p_after = if i + 2 < self.particles.len() {
                &self.particles[i + 2]
            } else {
                p_end
            };
            // Segments touching a non-finite particle (any of the four
            // emitted positions/sizes/colors) draw nothing.
            if ![p_start, p_end, p_prev, p_after].iter().all(|p| {
                p.position.is_finite()
                    && p.color.is_finite()
                    && p.size.is_finite()
                    && p.alpha.is_finite()
            }) {
                continue;
            }

            let base = (emitted * 4) as u16;
            emitted += 1;
            let t0 = (i as f32) / total;
            let t1 = ((i + 1) as f32) / total;
            let corner_uvs = [[0.0f32, t0], [1.0, t0], [1.0, t1], [0.0, t1]];

            for (c_idx, uv) in corner_uvs.into_iter().enumerate() {
                let trail_pos = if c_idx < 2 { t0 } else { t1 };
                verts.push(RopeParticleVertex {
                    pos_start_size: [
                        p_start.position.x,
                        p_start.position.y,
                        p_start.position.z,
                        p_start.size * 0.5,
                    ],
                    pos_end_len: [p_end.position.x, p_end.position.y, p_end.position.z, total],
                    pos_prev_tpos: [
                        p_prev.position.x,
                        p_prev.position.y,
                        p_prev.position.z,
                        trail_pos,
                    ],
                    pos_after_size_end: [
                        p_after.position.x,
                        p_after.position.y,
                        p_after.position.z,
                        p_end.size * 0.5,
                    ],
                    color_end: [p_end.color.x, p_end.color.y, p_end.color.z, p_end.alpha],
                    uv,
                    color_start: [
                        p_start.color.x,
                        p_start.color.y,
                        p_start.color.z,
                        p_start.alpha,
                    ],
                });
            }
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }

        (verts, indices)
    }
}

/// Quantity a `remapvalue`/`remapinitialvalue` record reads or writes
/// (the loader's quantity table, in order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemapQuantity {
    LifetimeFraction,
    MaxLifetime,
    Size,
    Opacity,
    Speed,
    Rotation,
    AngularSpeed,
    DistanceToControlPoint,
    PositionBetweenTwoControlPoints,
    Runtime,
    TimeOfDay,
    ParticleSystemTime,
    LayerTime,
    Color,
    Position,
    Velocity,
    ControlPoint,
    DeltaToControlPoint,
    DirectionToControlPoint,
    LayerOrigin,
    Unknown,
}

fn remap_quantity(name: &str) -> RemapQuantity {
    match name.trim().to_ascii_lowercase().as_str() {
        "lifetimefraction" => RemapQuantity::LifetimeFraction,
        "maxlifetime" => RemapQuantity::MaxLifetime,
        "size" => RemapQuantity::Size,
        "opacity" => RemapQuantity::Opacity,
        "speed" => RemapQuantity::Speed,
        "rotation" => RemapQuantity::Rotation,
        "angularspeed" => RemapQuantity::AngularSpeed,
        "distancetocontrolpoint" => RemapQuantity::DistanceToControlPoint,
        "positionbetweentwocontrolpoints" => RemapQuantity::PositionBetweenTwoControlPoints,
        "runtime" => RemapQuantity::Runtime,
        "timeofday" => RemapQuantity::TimeOfDay,
        "particlesystemtime" => RemapQuantity::ParticleSystemTime,
        "layertime" => RemapQuantity::LayerTime,
        "color" => RemapQuantity::Color,
        "position" => RemapQuantity::Position,
        "velocity" => RemapQuantity::Velocity,
        "controlpoint" => RemapQuantity::ControlPoint,
        "deltatocontrolpoint" => RemapQuantity::DeltaToControlPoint,
        "directiontocontrolpoint" => RemapQuantity::DirectionToControlPoint,
        "layerorigin" => RemapQuantity::LayerOrigin,
        _ => RemapQuantity::Unknown,
    }
}

/// Parsed `remapvalue` (operator) / `remapinitialvalue` (initializer)
/// record shared by both paths. `operation`: 0 remap/assign,
/// 1 multiply, 2 add, 3 subtract (other writes nothing). Components:
/// 0 all, 1 x, 2 y, 3 z, 4 sum, 5 average, 6 max, 7 min (9 = other).
/// Transform: 0 none, 1 sine, 2 square, 3 saw, 4 triangle,
/// 5 simplex noise, 6 fbm noise. Flags: bit 0 (1) clamps the
/// normalised input, bit 1 (2) limits the output to 0..1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RemapConfig {
    operation: u8,
    input: RemapQuantity,
    output: RemapQuantity,
    input_component: u8,
    output_component: u8,
    transform: u8,
    flags: u32,
    input_min: Vec3,
    input_max: Vec3,
    output_min: Vec3,
    output_max: Vec3,
    input_point0: usize,
    input_point1: usize,
    output_point0: usize,
    output_point1: usize,
    input_scale: f64,
    octaves: u32,
}

fn remap_range(record: &Value, key: &str, fallback: f32) -> Vec3 {
    // A range key: a number fills all lanes, a string or array gives
    // up to three lane values (missing lanes 0).
    match record.get(key).map(crate::scene_assets::scalar_unwrapped) {
        Some(Value::Number(n) | Value::BigNumber(n, _)) => Vec3::splat(clamp_f64_to_f32(*n)),
        Some(Value::String(s)) => {
            let mut lanes = [0.0f64; 3];
            for (slot, tok) in lanes.iter_mut().zip(s.split_whitespace()) {
                if let Ok(v) = tok.parse::<f64>() {
                    *slot = v;
                }
            }
            Vec3::new(
                clamp_f64_to_f32(lanes[0]),
                clamp_f64_to_f32(lanes[1]),
                clamp_f64_to_f32(lanes[2]),
            )
        }
        Some(Value::Array(items)) => {
            let mut lanes = [0.0f64; 3];
            for (slot, item) in lanes.iter_mut().zip(items.iter()) {
                // Numeric-string and wrapped elements count like numbers
                // (`"1.5"`, `{"value": 2}`, sole-element-array wrapped):
                // `as_f64` alone read every non-number lane as 0.
                let mut cur = item;
                loop {
                    cur = crate::scene_assets::scalar_unwrapped(cur);
                    match cur {
                        Value::Array(inner) if inner.len() == 1 => cur = &inner[0],
                        _ => break,
                    }
                }
                if let Some(v) = cur
                    .as_f64()
                    .or_else(|| cur.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                {
                    *slot = v;
                }
            }
            Vec3::new(
                clamp_f64_to_f32(lanes[0]),
                clamp_f64_to_f32(lanes[1]),
                clamp_f64_to_f32(lanes[2]),
            )
        }
        _ => Vec3::splat(fallback),
    }
}

fn remap_config_from_json(record: &Value) -> RemapConfig {
    let text = |key: &str, fallback: &str| -> String {
        record
            .get(key)
            .map(crate::scene_assets::scalar_unwrapped)
            .and_then(Value::as_str)
            .unwrap_or(fallback)
            .trim()
            .to_ascii_lowercase()
    };
    let number = |key: &str, fallback: f64| -> f64 {
        record
            .get(key)
            .map(crate::scene_assets::scalar_unwrapped)
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .unwrap_or(fallback)
    };
    let component = |key: &str| -> u8 {
        match text(key, "all").as_str() {
            "all" => 0,
            "x" => 1,
            "y" => 2,
            "z" => 3,
            "sum" => 4,
            "average" => 5,
            "max" => 6,
            "min" => 7,
            _ => 9,
        }
    };
    let point = |keys: &[&str], fallback: f64| -> usize {
        for key in keys {
            if let Some(v) = record
                .get(key)
                .map(crate::scene_assets::scalar_unwrapped)
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite())
            {
                return v.clamp(0.0, 7.0) as usize;
            }
        }
        fallback.clamp(0.0, 7.0) as usize
    };
    let operation = match text("operation", "multiply").as_str() {
        "remap" | "assign" => 0,
        "multiply" => 1,
        "add" => 2,
        "subtract" => 3,
        _ => 4,
    };
    let transform = match text("transformfunction", "none").as_str() {
        "none" => 0,
        "sine" => 1,
        "square" => 2,
        "saw" => 3,
        "triangle" => 4,
        "simplexnoise" | "simplex" => 5,
        "fbmnoise" | "organicfbmnoise" | "organicfbm" => 6,
        _ => 8,
    };
    // Flags: the loader's bitmask when authored; otherwise the
    // boolean spellings (clamp-input defaults on, limit-output off).
    let flags = match record
        .get("flags")
        .map(crate::scene_assets::scalar_unwrapped)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
    {
        Some(v) => v.max(0.0) as u32,
        None => {
            let clamp_input = record
                .get("clampinputvalue")
                .map(crate::scene_assets::scalar_unwrapped)
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let limit_output = ["limitoutputto01", "limitoutputvalue", "limitoutput"]
                .iter()
                .any(|k| {
                    record
                        .get(*k)
                        .map(crate::scene_assets::scalar_unwrapped)
                        .and_then(Value::as_bool)
                        == Some(true)
                });
            (clamp_input as u32) | ((limit_output as u32) << 1)
        }
    };
    RemapConfig {
        operation,
        input: remap_quantity(&text("input", "lifetimefraction")),
        output: remap_quantity(&text("output", "size")),
        input_component: component("inputcomponent"),
        output_component: component("outputcomponent"),
        transform,
        flags,
        input_min: remap_range(record, "inputrangemin", 0.0),
        input_max: remap_range(record, "inputrangemax", 1.0),
        output_min: remap_range(record, "outputrangemin", 0.0),
        output_max: remap_range(record, "outputrangemax", 1.0),
        input_point0: point(&["inputcontrolpoint0", "inputcontrolpoint"], 0.0),
        input_point1: point(&["inputcontrolpoint1"], 1.0),
        output_point0: point(&["outputcontrolpoint0", "outputcontrolpoint"], 0.0),
        output_point1: point(&["outputcontrolpoint1"], 1.0),
        input_scale: number("transforminputscale", 1.0),
        octaves: number("transformoctaves", 3.0).max(0.0) as u32,
    }
}

fn remap_point_at(cps: &[Vec3], index: usize, center_offset: Vec3) -> Vec3 {
    let cp = cps.get(index).copied().unwrap_or(Vec3::ZERO);
    Vec3::new(
        clamp_f64_to_f32(cp.x as f64 + center_offset.x as f64),
        clamp_f64_to_f32(cp.y as f64 + center_offset.y as f64),
        clamp_f64_to_f32(cp.z as f64 + center_offset.z as f64),
    )
}

/// 1D value-noise in 0..1 at `x` under `seed` (fbm sums octaves):
/// deterministic stand-in for the simplex/FBM transforms.
fn remap_noise1(x: f64, seed: f32, lane: usize, octaves: u32, fbm: bool) -> f64 {
    if !x.is_finite() {
        return 0.5;
    }
    let hash = |i: f64, salt: f64| -> f64 {
        // Finite hash-input guard: a huge lattice coordinate (or a
        // non-finite seed) overflows the sin argument to inf/NaN,
        // and `NaN - NaN.floor()` poisoned every interpolated sample.
        let arg = i * 127.1 + salt * 311.7 + seed as f64 * 74.7 + lane as f64 * 19.19;
        if !arg.is_finite() {
            return 0.5;
        }
        let s = arg.sin() * 43758.5453;
        s - s.floor()
    };
    let noise_at = |xx: f64, salt: f64| -> f64 {
        if !xx.is_finite() {
            return 0.5;
        }
        let xi = xx.floor();
        let xf = xx - xi;
        let u = xf * xf * (3.0 - 2.0 * xf);
        hash(xi, salt) * (1.0 - u) + hash(xi + 1.0, salt) * u
    };
    if !fbm {
        return noise_at(x, 0.0);
    }
    let mut sum = 0.0f64;
    let mut amp = 1.0f64;
    let mut norm = 0.0f64;
    let mut freq = 1.0f64;
    for i in 0..octaves.clamp(1, 8) {
        sum += amp * noise_at(x * freq, i as f64 * 13.7);
        norm += amp;
        amp *= 0.5;
        freq *= 2.0;
    }
    if norm > 0.0 {
        (sum / norm).clamp(0.0, 1.0)
    } else {
        0.5
    }
}

fn remap_transform_value(config: &RemapConfig, n: f64, lane: usize, p: &SingleParticle) -> f64 {
    let s = config.input_scale;
    match config.transform {
        1 => 0.5 + 0.5 * (std::f64::consts::PI * s * n - std::f64::consts::PI / 2.0).sin(),
        2 => {
            let x = s * n;
            x.round_ties_even() - x.trunc().round_ties_even() + if x < 0.0 { 1.0 } else { 0.0 }
        }
        3 => {
            let x = s * n;
            // Wrap keyed on the SCALED value's sign: `n < 0` disagreed
            // whenever the input scale was negative (the trunc-based
            // fraction is negative exactly when `x` is).
            x - x.trunc() + if x < 0.0 { 1.0 } else { 0.0 }
        }
        4 => {
            let a = (s * n).abs();
            1.0 - ((a - a.trunc()) * 2.0 - 1.0).abs()
        }
        5 | 6 => {
            0.5 + 0.5
                * (2.0
                    * remap_noise1(
                        s * n,
                        p.noise_seed,
                        lane,
                        config.octaves,
                        config.transform == 6,
                    )
                    - 1.0)
        }
        _ => n,
    }
}

/// Applies one remap record to `p`: read the input quantity, normalise
/// by the input range (clamped when flags bit 0), transform, scale
/// into the output range (limited to 0..1 when flags bit 1), and
/// combine into the output quantity. `birth` (the initializer) also
/// writes the initial-value fields a restart re-reads. Control-point
/// centres are `cps` shifted by `center_offset` (the worldspace
/// anchor, ZERO in the spawn frame).
#[allow(clippy::too_many_arguments)]
fn remap_apply(
    config: &RemapConfig,
    p: &mut SingleParticle,
    life_frac: f32,
    time: f64,
    cps: &[Vec3],
    center_offset: Vec3,
    birth: bool,
) {
    if config.input == RemapQuantity::Unknown || config.output == RemapQuantity::Unknown {
        return;
    }
    let pos64 = [
        p.position.x as f64,
        p.position.y as f64,
        p.position.z as f64,
    ];
    let input_vec: [f64; 3] = match config.input {
        RemapQuantity::LifetimeFraction => [life_frac as f64; 3],
        RemapQuantity::MaxLifetime => [p.lifetime as f64; 3],
        RemapQuantity::Size => [p.size as f64; 3],
        RemapQuantity::Opacity => [p.alpha as f64; 3],
        RemapQuantity::Speed => {
            let v = velocity_len64(p.velocity);
            [v; 3]
        }
        RemapQuantity::Rotation => [p.rotation.z as f64; 3],
        RemapQuantity::AngularSpeed => [p.angular_velocity.z as f64; 3],
        RemapQuantity::DistanceToControlPoint => {
            let c = remap_point_at(cps, config.input_point0, center_offset);
            let d = dist3(pos64, [c.x as f64, c.y as f64, c.z as f64]);
            [d; 3]
        }
        RemapQuantity::PositionBetweenTwoControlPoints => {
            let a = remap_point_at(cps, config.input_point0, center_offset);
            let b = remap_point_at(cps, config.input_point1, center_offset);
            [segment_fraction(pos64, vec3_to_arr(a), vec3_to_arr(b)); 3]
        }
        RemapQuantity::Runtime | RemapQuantity::ParticleSystemTime | RemapQuantity::LayerTime => {
            [clamp_f64_to_f32(time) as f64; 3]
        }
        RemapQuantity::TimeOfDay => [0.0; 3],
        RemapQuantity::Color => vec3_to_arr(p.color),
        RemapQuantity::Position => pos64,
        RemapQuantity::Velocity => vec3_to_arr(p.velocity),
        RemapQuantity::ControlPoint => {
            vec3_to_arr(remap_point_at(cps, config.input_point0, center_offset))
        }
        RemapQuantity::DeltaToControlPoint => {
            let c = remap_point_at(cps, config.input_point0, center_offset);
            [
                c.x as f64 - pos64[0],
                c.y as f64 - pos64[1],
                c.z as f64 - pos64[2],
            ]
        }
        RemapQuantity::DirectionToControlPoint => {
            let c = remap_point_at(cps, config.input_point0, center_offset);
            let d = [
                c.x as f64 - pos64[0],
                c.y as f64 - pos64[1],
                c.z as f64 - pos64[2],
            ];
            normalize_arr(d)
        }
        RemapQuantity::LayerOrigin => [0.0; 3],
        RemapQuantity::Unknown => [0.0; 3],
    };
    let is_vector_input = matches!(
        config.input,
        RemapQuantity::Color
            | RemapQuantity::Position
            | RemapQuantity::Velocity
            | RemapQuantity::ControlPoint
            | RemapQuantity::DeltaToControlPoint
            | RemapQuantity::DirectionToControlPoint
            | RemapQuantity::LayerOrigin
    );
    let reduced: [f64; 3] = if is_vector_input {
        match config.input_component {
            1 => [input_vec[0]; 3],
            2 => [input_vec[1]; 3],
            3 => [input_vec[2]; 3],
            4 => {
                let s = input_vec[0] + input_vec[1] + input_vec[2];
                [s; 3]
            }
            5 => {
                let s = (input_vec[0] + input_vec[1] + input_vec[2]) / 3.0;
                [s; 3]
            }
            6 => [input_vec[0].max(input_vec[1]).max(input_vec[2]); 3],
            7 => [input_vec[0].min(input_vec[1]).min(input_vec[2]); 3],
            _ => input_vec,
        }
    } else {
        input_vec
    };
    let in_min = vec3_to_arr(config.input_min);
    let in_range = [
        in_range_lane(config.input_max.x, config.input_min.x),
        in_range_lane(config.input_max.y, config.input_min.y),
        in_range_lane(config.input_max.z, config.input_min.z),
    ];
    let out_min = vec3_to_arr(config.output_min);
    let out_range = [
        config.output_max.x as f64 - config.output_min.x as f64,
        config.output_max.y as f64 - config.output_min.y as f64,
        config.output_max.z as f64 - config.output_min.z as f64,
    ];
    let mut value = [0.0f64; 3];
    for lane in 0..3 {
        let mut n = (reduced[lane] - in_min[lane]) / in_range[lane];
        if config.flags & 1 != 0 {
            n = n.clamp(0.0, 1.0);
        }
        let mut v = out_min[lane] + remap_transform_value(config, n, lane, p) * out_range[lane];
        if config.flags & 2 != 0 {
            v = v.clamp(0.0, 1.0);
        }
        value[lane] = v;
    }
    if config.operation > 3 {
        return;
    }
    let combine = |current: f64, v: f64| -> f64 {
        match config.operation {
            0 => v,
            1 => current * v,
            2 => current + v,
            _ => current - v,
        }
    };
    let combine3 = |current: [f64; 3]| -> [f64; 3] {
        [
            combine(current[0], value[0]),
            combine(current[1], value[1]),
            combine(current[2], value[2]),
        ]
    };
    let lanes = |current: [f64; 3], combined: [f64; 3]| -> [f64; 3] {
        match config.output_component {
            1 => [combined[0], current[1], current[2]],
            2 => [current[0], combined[1], current[2]],
            3 => [current[0], current[1], combined[2]],
            _ => combined,
        }
    };
    let x = value[0];
    match config.output {
        RemapQuantity::MaxLifetime => {
            p.lifetime = clamp_f64_to_f32(combine(p.lifetime as f64, x).max(0.001));
        }
        RemapQuantity::Size => {
            p.size = clamp_f64_to_f32(combine(p.size as f64, x));
            if birth {
                p.initial_size = p.size;
            }
        }
        RemapQuantity::Opacity => {
            p.alpha = clamp_f64_to_f32(combine(p.alpha as f64, x));
            if birth {
                p.initial_alpha = p.alpha;
            }
        }
        RemapQuantity::Speed => {
            let speed = velocity_len64(p.velocity);
            let now = combine(speed, x);
            p.velocity = if speed > 0.0 {
                scale_vec3(p.velocity, now / speed)
            } else {
                scale_vec3(p.velocity, now)
            };
        }
        RemapQuantity::Rotation => {
            p.rotation.z = clamp_f64_to_f32(combine(p.rotation.z as f64, x));
        }
        RemapQuantity::AngularSpeed => {
            p.angular_velocity.z = clamp_f64_to_f32(combine(p.angular_velocity.z as f64, x));
        }
        RemapQuantity::DistanceToControlPoint => {
            let centre = remap_point_at(cps, config.output_point0, center_offset);
            let rel = [
                pos64[0] - centre.x as f64,
                pos64[1] - centre.y as f64,
                pos64[2] - centre.z as f64,
            ];
            let len = arr_len(rel);
            let dir = if len > 0.0 && len.is_finite() {
                [rel[0] / len, rel[1] / len, rel[2] / len]
            } else {
                [0.0; 3]
            };
            let target = combine(len, x);
            p.position = arr_to_vec3([
                centre.x as f64 + dir[0] * target,
                centre.y as f64 + dir[1] * target,
                centre.z as f64 + dir[2] * target,
            ]);
            if birth {
                p.initial_position = p.position;
            }
        }
        RemapQuantity::PositionBetweenTwoControlPoints => {
            let a = remap_point_at(cps, config.output_point0, center_offset);
            let b = remap_point_at(cps, config.output_point1, center_offset);
            let a64 = vec3_to_arr(a);
            let ab = [
                b.x as f64 - a64[0],
                b.y as f64 - a64[1],
                b.z as f64 - a64[2],
            ];
            let len = arr_len(ab);
            let dir = normalize_arr(ab);
            let rel = [pos64[0] - a64[0], pos64[1] - a64[1], pos64[2] - a64[2]];
            let along = rel[0] * dir[0] + rel[1] * dir[1] + rel[2] * dir[2];
            let perp = [
                rel[0] - dir[0] * along,
                rel[1] - dir[1] * along,
                rel[2] - dir[2] * along,
            ];
            let t = if len > 0.0 && len.is_finite() {
                along / len
            } else {
                0.0
            };
            let new_along = combine(t, x) * len;
            p.position = arr_to_vec3([
                a64[0] + perp[0] + dir[0] * new_along,
                a64[1] + perp[1] + dir[1] * new_along,
                a64[2] + perp[2] + dir[2] * new_along,
            ]);
            if birth {
                p.initial_position = p.position;
            }
        }
        RemapQuantity::Color => {
            let combined = lanes(vec3_to_arr(p.color), combine3(vec3_to_arr(p.color)));
            p.color = arr_to_vec3(combined);
            if birth {
                p.initial_color = p.color;
            }
        }
        RemapQuantity::Position => {
            let combined = lanes(pos64, combine3(pos64));
            p.position = arr_to_vec3(combined);
            if birth {
                p.initial_position = p.position;
            }
        }
        RemapQuantity::Velocity => {
            let combined = lanes(vec3_to_arr(p.velocity), combine3(vec3_to_arr(p.velocity)));
            p.velocity = arr_to_vec3(combined);
        }
        RemapQuantity::DeltaToControlPoint => {
            let centre = remap_point_at(cps, config.output_point0, center_offset);
            let delta = [
                centre.x as f64 - pos64[0],
                centre.y as f64 - pos64[1],
                centre.z as f64 - pos64[2],
            ];
            let now = lanes(delta, combine3(delta));
            p.position = arr_to_vec3([
                centre.x as f64 - now[0],
                centre.y as f64 - now[1],
                centre.z as f64 - now[2],
            ]);
            if birth {
                p.initial_position = p.position;
            }
        }
        RemapQuantity::DirectionToControlPoint => {
            let centre = remap_point_at(cps, config.output_point0, center_offset);
            let delta = [
                centre.x as f64 - pos64[0],
                centre.y as f64 - pos64[1],
                centre.z as f64 - pos64[2],
            ];
            let dist = arr_len(delta);
            let dir = normalize_arr(delta);
            let now = lanes(dir, combine3(dir));
            let len = arr_len(now);
            let scaled = if len > 0.0 && len.is_finite() {
                [
                    now[0] * (dist / len),
                    now[1] * (dist / len),
                    now[2] * (dist / len),
                ]
            } else {
                [0.0; 3]
            };
            p.position = arr_to_vec3([
                centre.x as f64 - scaled[0],
                centre.y as f64 - scaled[1],
                centre.z as f64 - scaled[2],
            ]);
            if birth {
                p.initial_position = p.position;
            }
        }
        // ControlPoint outputs need a writable destination the apply
        // signature cannot provide; the time/lifetime-fraction and
        // layer-origin quantities have no destination at all.
        RemapQuantity::ControlPoint
        | RemapQuantity::LifetimeFraction
        | RemapQuantity::Runtime
        | RemapQuantity::TimeOfDay
        | RemapQuantity::ParticleSystemTime
        | RemapQuantity::LayerTime
        | RemapQuantity::LayerOrigin
        | RemapQuantity::Unknown => {}
    }
}

fn in_range_lane(max: f32, min: f32) -> f64 {
    let r = max as f64 - min as f64;
    if r == 0.0 {
        1.1920929e-7
    } else {
        r
    }
}

fn vec3_to_arr(v: Vec3) -> [f64; 3] {
    [v.x as f64, v.y as f64, v.z as f64]
}

fn arr_to_vec3(a: [f64; 3]) -> Vec3 {
    Vec3::new(
        clamp_f64_to_f32(a[0]),
        clamp_f64_to_f32(a[1]),
        clamp_f64_to_f32(a[2]),
    )
}

fn arr_len(a: [f64; 3]) -> f64 {
    (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt()
}

fn normalize_arr(a: [f64; 3]) -> [f64; 3] {
    let len = arr_len(a);
    if len > 0.0 && len.is_finite() {
        [a[0] / len, a[1] / len, a[2] / len]
    } else {
        [0.0; 3]
    }
}

fn dist3(a: [f64; 3], b: [f64; 3]) -> f64 {
    arr_len([a[0] - b[0], a[1] - b[1], a[2] - b[2]])
}

fn velocity_len64(v: Vec3) -> f64 {
    arr_len(vec3_to_arr(v))
}

fn scale_vec3(v: Vec3, k: f64) -> Vec3 {
    Vec3::new(
        clamp_f64_to_f32(v.x as f64 * k),
        clamp_f64_to_f32(v.y as f64 * k),
        clamp_f64_to_f32(v.z as f64 * k),
    )
}

fn segment_fraction(pos: [f64; 3], a: [f64; 3], b: [f64; 3]) -> f64 {
    let ab = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let len2 = ab[0] * ab[0] + ab[1] * ab[1] + ab[2] * ab[2];
    if len2 > 0.0 && len2.is_finite() {
        ((pos[0] - a[0]) * ab[0] + (pos[1] - a[1]) * ab[1] + (pos[2] - a[2]) * ab[2]) / len2
    } else {
        0.0
    }
}

/// What an `inherit…fromevent` selector copies from the parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InheritQuantity {
    Color,
    Opacity,
    ColorOpacity,
    Velocity,
    Size,
    Rotation,
    AngularVelocity,
}

/// How the copied quantity combines: set, multiply (colour/opacity/
/// size), or add (velocity/rotation/angular velocity).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InheritMode {
    Set,
    Multiply,
    Add,
}

fn parse_inherit_selector(name: &str) -> Option<(InheritQuantity, InheritMode)> {
    use InheritMode::*;
    use InheritQuantity::*;
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "setcolor" => (Color, Set),
        "multiplycolor" => (Color, Multiply),
        "setopacity" => (Opacity, Set),
        "multiplyopacity" => (Opacity, Multiply),
        "setcoloropacity" => (ColorOpacity, Set),
        "multiplycoloropacity" => (ColorOpacity, Multiply),
        "setvelocity" => (Velocity, Set),
        "addvelocity" => (Velocity, Add),
        "setsize" => (Size, Set),
        "multiplyscale" => (Size, Multiply),
        "setrotation" => (Rotation, Set),
        "addrotation" => (Rotation, Add),
        "setangularvelocity" => (AngularVelocity, Set),
        "addangularvelocity" => (AngularVelocity, Add),
        _ => return None,
    })
}

fn mul_vec3(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(
        clamp_f64_to_f32(a.x as f64 * b.x as f64),
        clamp_f64_to_f32(a.y as f64 * b.y as f64),
        clamp_f64_to_f32(a.z as f64 * b.z as f64),
    )
}

fn add_vec3(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(
        clamp_f64_to_f32(a.x as f64 + b.x as f64),
        clamp_f64_to_f32(a.y as f64 + b.y as f64),
        clamp_f64_to_f32(a.z as f64 + b.z as f64),
    )
}

/// Takes `quantity` of `parent` into `child`. At birth the initial
/// values change too; the operator form only writes running values.
fn apply_inherit(
    child: &mut SingleParticle,
    parent: &SingleParticle,
    quantity: InheritQuantity,
    mode: InheritMode,
    birth: bool,
) {
    let assign = mode == InheritMode::Set;
    match quantity {
        InheritQuantity::Color => {
            if birth {
                if assign {
                    child.color = parent.color;
                    child.initial_color = parent.color;
                } else {
                    child.color = mul_vec3(child.color, parent.color);
                    child.initial_color = mul_vec3(child.initial_color, parent.color);
                }
            } else if assign {
                child.color = parent.color;
            } else {
                child.color = mul_vec3(child.color, parent.color);
            }
        }
        InheritQuantity::Opacity => {
            if birth {
                if assign {
                    child.alpha = parent.alpha;
                    child.initial_alpha = parent.alpha;
                } else {
                    child.alpha = clamp_f64_to_f32(child.alpha as f64 * parent.alpha as f64);
                    child.initial_alpha =
                        clamp_f64_to_f32(child.initial_alpha as f64 * parent.alpha as f64);
                }
            } else if assign {
                child.alpha = parent.alpha;
            } else {
                child.alpha = clamp_f64_to_f32(child.alpha as f64 * parent.alpha as f64);
            }
        }
        InheritQuantity::ColorOpacity => {
            apply_inherit(child, parent, InheritQuantity::Color, mode, birth);
            apply_inherit(child, parent, InheritQuantity::Opacity, mode, birth);
        }
        InheritQuantity::Velocity => {
            if assign {
                child.velocity = parent.velocity;
            } else {
                child.velocity = add_vec3(child.velocity, parent.velocity);
            }
        }
        InheritQuantity::Size => {
            if birth {
                if assign {
                    child.size = parent.size;
                    child.initial_size = parent.size;
                } else {
                    child.size = clamp_f64_to_f32(child.size as f64 * parent.size as f64);
                    child.initial_size =
                        clamp_f64_to_f32(child.initial_size as f64 * parent.size as f64);
                }
            } else if assign {
                child.size = parent.size;
            } else {
                child.size = clamp_f64_to_f32(child.size as f64 * parent.size as f64);
            }
        }
        InheritQuantity::Rotation => {
            if assign {
                child.rotation = parent.rotation;
            } else {
                child.rotation = add_vec3(child.rotation, parent.rotation);
            }
        }
        InheritQuantity::AngularVelocity => {
            if assign {
                child.angular_velocity = parent.angular_velocity;
            } else {
                child.angular_velocity = add_vec3(child.angular_velocity, parent.angular_velocity);
            }
        }
    }
}

/// `colorlist` entries: numbers from a string (`"r g b r g b …"`) or
/// an array of numbers/strings, read three to an entry (at most ten
/// entries; collection stops at 30 numbers). Nothing usable is one
/// white entry. Values are 0..1, unscaled.
fn parse_color_list(val: Option<&Value>) -> Vec<Vec3> {
    const MAX_NUMBERS: usize = 30;
    let mut numbers: Vec<f64> = Vec::new();
    let take_text = |text: &str, numbers: &mut Vec<f64>| {
        for tok in text.split_whitespace() {
            if numbers.len() >= MAX_NUMBERS {
                break;
            }
            if let Ok(v) = tok.parse::<f64>() {
                if v.is_finite() {
                    numbers.push(v);
                }
            }
        }
    };
    match val.map(crate::scene_assets::scalar_unwrapped) {
        Some(Value::String(s)) => take_text(s, &mut numbers),
        Some(Value::Array(items)) => {
            for item in items {
                if numbers.len() >= MAX_NUMBERS {
                    break;
                }
                match crate::scene_assets::scalar_unwrapped(item) {
                    Value::String(s) => take_text(s, &mut numbers),
                    Value::Number(n) | Value::BigNumber(n, _) => {
                        if n.is_finite() {
                            numbers.push(*n);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let mut entries: Vec<Vec3> = Vec::new();
    let mut i = 0usize;
    while i + 2 < numbers.len() && entries.len() < 10 {
        entries.push(Vec3::new(
            clamp_f64_to_f32(numbers[i]),
            clamp_f64_to_f32(numbers[i + 1]),
            clamp_f64_to_f32(numbers[i + 2]),
        ));
        i += 3;
    }
    if entries.is_empty() {
        entries.push(Vec3::ONE);
    }
    entries
}

/// Standard HSV (hue in turns) to RGB conversion, lanes clamped.
fn hsv_to_rgb(h: f64, s: f64, v: f64) -> Vec3 {
    let h = h - h.floor();
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let c = v * s;
    let x = c * (1.0 - ((h * 6.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = if h < 1.0 / 6.0 {
        (c, x, 0.0)
    } else if h < 2.0 / 6.0 {
        (x, c, 0.0)
    } else if h < 3.0 / 6.0 {
        (0.0, c, x)
    } else if h < 4.0 / 6.0 {
        (0.0, x, c)
    } else if h < 5.0 / 6.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    Vec3::new(
        clamp_f64_to_f32(r + m),
        clamp_f64_to_f32(g + m),
        clamp_f64_to_f32(b + m),
    )
}

/// RGB to HSV (hue in turns), lanes in 0..1.
fn rgb_to_hsv(color: Vec3) -> [f64; 3] {
    let (r, g, b) = (color.x as f64, color.y as f64, color.z as f64);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let hue = if delta == 0.0 {
        0.0
    } else if max == r {
        (((g - b) / delta) % 6.0) / 6.0
    } else if max == g {
        ((b - r) / delta + 2.0) / 6.0
    } else {
        ((r - g) / delta + 4.0) / 6.0
    };
    let hue = if hue < 0.0 { hue + 1.0 } else { hue };
    let sat = if max == 0.0 { 0.0 } else { delta / max };
    [hue, sat.clamp(0.0, 1.0), max.clamp(0.0, 1.0)]
}

/// 2D value-noise fbm in -1..1 (smooth-step lattice interpolation of
/// a sin-hash), for `positionoffsetrandom`.
fn fbm2(x: f64, y: f64, octaves: u32) -> f64 {
    if !x.is_finite() || !y.is_finite() {
        return 0.0;
    }
    let hash = |i: f64, j: f64| -> f64 {
        // Finite hash-input guard (mirroring `remap_noise1`): an
        // overflowing lattice argument made the sin-hash NaN and
        // poisoned the whole fbm sum.
        let arg = i * 127.1 + j * 311.7;
        if !arg.is_finite() {
            return 0.0;
        }
        let s = arg.sin() * 43758.5453;
        (s - s.floor()) * 2.0 - 1.0
    };
    let noise_at = |xx: f64, yy: f64| -> f64 {
        if !xx.is_finite() || !yy.is_finite() {
            return 0.0;
        }
        let xi = xx.floor();
        let yi = yy.floor();
        let xf = xx - xi;
        let yf = yy - yi;
        let u = xf * xf * (3.0 - 2.0 * xf);
        let v = yf * yf * (3.0 - 2.0 * yf);
        let a = hash(xi, yi);
        let b = hash(xi + 1.0, yi);
        let c = hash(xi, yi + 1.0);
        let d = hash(xi + 1.0, yi + 1.0);
        a + (b - a) * u + (c - a) * v + (a - b - c + d) * u * v
    };
    let mut sum = 0.0f64;
    let mut amp = 1.0f64;
    let mut norm = 0.0f64;
    let mut freq = 1.0f64;
    for _ in 0..octaves.clamp(1, 16) {
        sum += amp * noise_at(x * freq, y * freq);
        norm += amp;
        amp *= 0.5;
        freq *= 2.0;
    }
    if norm > 0.0 {
        (sum / norm).clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// A particle initializer parsed once from its JSON object (defaults
/// match the per-spawn reads it replaces, `/255` color scaling included).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CompiledInitializer {
    /// `exponent` skews the uniform draw (`u^exponent`); 1.0 = uniform.
    Lifetime {
        min: f64,
        max: f64,
        exponent: f64,
    },
    Size {
        min: f64,
        max: f64,
        exponent: f64,
    },
    Alpha {
        min: f64,
        max: f64,
        exponent: f64,
    },
    Color {
        min: Vec3,
        max: Vec3,
        exponent: f64,
    },
    Velocity {
        min: Vec3,
        max: Vec3,
        exponent: f64,
    },
    Rotation {
        min: Vec3,
        max: Vec3,
        exponent: f64,
    },
    AngularVelocity {
        min: Vec3,
        max: Vec3,
        exponent: f64,
    },
    TurbulentVelocity {
        speed_min: f64,
        speed_max: f64,
        scale: f32,
        offset: f32,
        forward: Vec3,
        time_scale: f32,
        phase_min: f32,
        phase_max: f32,
        right: Vec3,
        exponent: f64,
    },
    /// `mapsequencearoundcontrolpoint`: spawn on a circle around a
    /// control point (sequence step per spawn). `axis` is the circle
    /// axis; speed components are drawn in the local frame
    /// (x = along the circle/tangential, y = outward radial,
    /// z = along the axis).
    MapSequenceAround {
        control_point: usize,
        count: u32,
        mirror: bool,
        bounds_min: f64,
        bounds_max: f64,
        restart_with_periodic: bool,
        axis: Vec3,
        speed_min: Vec3,
        speed_max: Vec3,
    },
    /// `mapsequencebetweencontrolpoints`: spawn along the line between
    /// two control points (sequence step per spawn), with an optional
    /// parabolic arc bulge and end-tapered size reduction.
    MapSequenceBetween {
        start: usize,
        end: usize,
        count: u32,
        mirror: bool,
        bounds_min: f64,
        bounds_max: f64,
        restart_with_periodic: bool,
        arc_amount: f32,
        arc_direction: Vec3,
        size_reduction_amount: f32,
        /// Authored `speedmin`/`speedmax` velocity ranges in the
        /// local frame (x along the line, y/z perpendicular): absent
        /// keys default to zero (placed particles do not move).
        speed_min: Vec3,
        speed_max: Vec3,
        /// Authored `offset` translation applied to every placed
        /// position.
        offset: Vec3,
    },
    /// `hsvcolorrandom`: hue drawn from discrete steps across the
    /// hue range, saturation/brightness uniform in their ranges;
    /// the resulting RGB multiplies the particle colour.
    HsvColorRandom {
        hue_min: f64,
        hue_max: f64,
        hue_steps: i32,
        saturation_min: f64,
        saturation_max: f64,
        value_min: f64,
        value_max: f64,
    },
    /// `colorlist`: one entry of the authored colour list, chosen
    /// at random, with per-channel HSV noise; multiplies the colour.
    ColorList {
        colors: Vec<Vec3>,
        hue_noise: f64,
        saturation_noise: f64,
        value_noise: f64,
    },
    /// `inheritcontrolpointvelocity`: the newborn particle gains a
    /// random share (`min..max`) of the control point's velocity.
    InheritControlPointVelocity {
        control_point: usize,
        min: f64,
        max: f64,
    },
    /// `positionoffsetrandom`: an fbm noise offset from the spawn
    /// position, per-axis gated by `directions` and forced by `sign`.
    PositionOffsetRandom {
        distance: f64,
        scale: f64,
        time_scale: f64,
        octaves: u32,
        directions: Vec3,
        sign: Vec3,
    },
    /// `remapinitialvalue`: the shared remap record applied once at
    /// spawn (birth semantics).
    RemapInitialValue {
        config: RemapConfig,
    },
    /// `inheritinitialvaluefromevent`: copy one quantity from the
    /// parent particle at birth (birth semantics).
    InheritInitialValueFromEvent {
        quantity: InheritQuantity,
        mode: InheritMode,
    },
    Other,
}

impl CompiledInitializer {
    fn compile(init: &Value) -> Self {
        let numkey = |key: &str, default: f64| -> f64 {
            init.get(key)
                .map(crate::scene_assets::scalar_unwrapped)
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite())
                .unwrap_or(default)
        };
        let range = |key_min: &str, key_max: &str, dmin: f64, dmax: f64| {
            (numkey(key_min, dmin), numkey(key_max, dmax))
        };
        // WE `exponent` skew for the uniform draws below (absent = 1.0).
        let exponent = numkey("exponent", 1.0);
        // Name dispatch is trim + case-folded, like the child-kind and
        // rope-renderer checks: `" LifeTimeRandom "` names the same
        // initializer as `"lifetimerandom"`.
        let name_norm = init
            .get("name")
            .map(crate::scene_assets::scalar_unwrapped)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match name_norm.as_str() {
            "lifetimerandom" => {
                // Omitted bounds take the WE defaults (0..1), not the
                // wider development guesses used before.
                let (min, max) = range("min", "max", 0.0, 1.0);
                Self::Lifetime { min, max, exponent }
            }
            "sizerandom" => {
                let (min, max) = range("min", "max", 0.0, 20.0);
                Self::Size { min, max, exponent }
            }
            "alpharandom" => {
                let (min, max) = range("min", "max", 0.05, 1.0);
                Self::Alpha { min, max, exponent }
            }
            "colorrandom" => {
                // 0-255 spellings divide by 255; dotted-float spellings
                // (`"1.0 0.5 0.0"`, `[1.0, 0.5, 0]`) are already
                // normalized 0-1 and must not be scaled down to black.
                // Detection is PER-BOUND: one bound normalized and the
                // other 0-255 (mixed spellings across `min`/`max`)
                // each scale by their own detection — the
                // per-initializer OR scaled a 255-bound down to black
                // (or blew a normalized bound past 1) whenever the
                // other bound happened to be dotted.
                let dotted = |v: Option<&Value>| -> bool {
                    fn value_dotted(v: &Value) -> bool {
                        match crate::scene_assets::scalar_unwrapped(v) {
                            Value::String(s) => s.split_whitespace().any(|t| t.contains('.')),
                            Value::Number(n) => n.fract() != 0.0,
                            Value::BigNumber(_, lexeme) => lexeme.contains('.'),
                            Value::Array(items) => items.iter().any(value_dotted),
                            _ => false,
                        }
                    }
                    v.is_some_and(value_dotted)
                };
                let min_scale = if dotted(init.get("min")) {
                    1.0f32
                } else {
                    255.0
                };
                let max_scale = if dotted(init.get("max")) {
                    1.0f32
                } else {
                    255.0
                };
                Self::Color {
                    min: parse_vec3_json(init.get("min"), Vec3::ZERO) / min_scale,
                    max: parse_vec3_json(init.get("max"), Vec3::splat(255.0)) / max_scale,
                    exponent,
                }
            }
            "velocityrandom" => Self::Velocity {
                min: parse_vec3_json(init.get("min"), Vec3::splat(-32.0)),
                max: parse_vec3_json(init.get("max"), Vec3::splat(32.0)),
                exponent,
            },
            "rotationrandom" => Self::Rotation {
                min: parse_vec3_json(init.get("min"), Vec3::ZERO),
                max: parse_vec3_json(init.get("max"), Vec3::new(0.0, 0.0, std::f32::consts::TAU)),
                exponent,
            },
            "angularvelocityrandom" => Self::AngularVelocity {
                min: parse_vec3_json(init.get("min"), Vec3::new(0.0, 0.0, -5.0)),
                max: parse_vec3_json(init.get("max"), Vec3::new(0.0, 0.0, 5.0)),
                exponent,
            },
            "turbulentvelocityrandom" => {
                let (speed_min, speed_max) = range("speedmin", "speedmax", 100.0, 250.0);
                let (phase_min, phase_max) = range("phasemin", "phasemax", 0.0, 0.1);
                let num = |key: &str, default: f32| {
                    init.get(key)
                        .map(crate::scene_assets::scalar_unwrapped)
                        .and_then(Value::as_f64)
                        .and_then(|n| (!n.is_nan()).then_some(clamp_f64_to_f32(n)))
                        .unwrap_or(default)
                };
                Self::TurbulentVelocity {
                    speed_min,
                    speed_max,
                    scale: num("scale", 1.0),
                    offset: num("offset", 0.0),
                    forward: parse_vec3_json(init.get("forward"), Vec3::new(0.0, 1.0, 0.0)),
                    time_scale: num("timescale", 1.0),
                    phase_min: clamp_f64_to_f32(phase_min),
                    phase_max: clamp_f64_to_f32(phase_max),
                    right: parse_vec3_json(
                        init.get("right").or_else(|| init.get("normal")),
                        Vec3::Z,
                    ),
                    exponent,
                }
            }
            "mapsequencearoundcontrolpoint" | "mapsequencebetweencontrolpoints" => {
                let fnum = |key: &str, default: f64| {
                    init.get(key)
                        .map(crate::scene_assets::scalar_unwrapped)
                        .and_then(Value::as_f64)
                        .filter(|n| n.is_finite())
                        .unwrap_or(default)
                };
                // WE flags bitfield: bit 1 (2) mirrors the sequence,
                // bit 0 (1) restarts it with periodic emission. The
                // `limitbehavior: "mirror"` spelling and the bool
                // restart keys below remain accepted alongside.
                let flags_bits = init
                    .get("flags")
                    .map(crate::scene_assets::scalar_unwrapped)
                    .and_then(Value::as_f64)
                    .filter(|n| n.is_finite())
                    .map(|n| n.max(0.0) as u64)
                    .unwrap_or(0);
                // Canonical trim/fold match, like the initializer
                // name dispatch above: `" Mirror "` is the mirror
                // behavior, not a distinct unknown value.
                let mirror = init
                    .get("limitbehavior")
                    .map(crate::scene_assets::scalar_unwrapped)
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("mirror"))
                    || flags_bits & 2 != 0;
                // WE bounds spellings: `boundsmin`/`boundsmax` (and
                // the `start`/`end` aliases) as scalars, or one
                // `bounds` string/array carrying both (`"0 1"`,
                // `[0, 1]`). Explicit per-bound keys win over the
                // pair spelling.
                let bounds_pair: Option<(f64, f64)> = init
                    .get("bounds")
                    .map(crate::scene_assets::scalar_unwrapped)
                    .and_then(|v| match v {
                        Value::String(s) => {
                            // Bounded parse: only the first two finite
                            // numbers are read — a hostile bound string
                            // with millions of tokens must not allocate
                            // a million-entry vector at spec parse.
                            let mut nums = s
                                .split(|c: char| c.is_whitespace() || c == ',')
                                .filter(|t| !t.is_empty())
                                .filter_map(|t| t.trim().parse::<f64>().ok())
                                .filter(|n| n.is_finite());
                            match (nums.next(), nums.next()) {
                                (Some(lo), Some(hi)) => Some((lo, hi)),
                                _ => None,
                            }
                        }
                        Value::Array(items) if items.len() >= 2 => {
                            let a = crate::scene_assets::scalar_unwrapped(&items[0])
                                .as_f64()
                                .filter(|n| n.is_finite());
                            let b = crate::scene_assets::scalar_unwrapped(&items[1])
                                .as_f64()
                                .filter(|n| n.is_finite());
                            a.zip(b).map(|(a, b)| (a, b))
                        }
                        _ => None,
                    });
                let bounds_min = init
                    .get("boundsmin")
                    .or_else(|| init.get("start"))
                    .map(crate::scene_assets::scalar_unwrapped)
                    .and_then(Value::as_f64)
                    .filter(|n| n.is_finite())
                    .or(bounds_pair.map(|(lo, _)| lo))
                    .unwrap_or(0.0);
                let bounds_max = init
                    .get("boundsmax")
                    .or_else(|| init.get("end"))
                    .map(crate::scene_assets::scalar_unwrapped)
                    .and_then(Value::as_f64)
                    .filter(|n| n.is_finite())
                    .or(bounds_pair.map(|(_, hi)| hi))
                    .unwrap_or(1.0);
                let restart_with_periodic = flags_bits & 1 != 0
                    || [
                        "restartwithperiodicemission",
                        "restartonperiodicemission",
                        "restartwithperiodic",
                        "resetwithperiodicemission",
                    ]
                    .iter()
                    .any(|k| {
                        init.get(*k)
                            .map(crate::scene_assets::scalar_unwrapped)
                            .and_then(Value::as_bool)
                            == Some(true)
                    });
                // WE editor default sequence length is 32 steps for
                // both mapsequence initializers (an absent `count`
                // used to collapse Around to a single fixed step and
                // Between to 10).
                if name_norm == "mapsequencearoundcontrolpoint" {
                    Self::MapSequenceAround {
                        control_point: fnum("controlpoint", 0.0).max(0.0) as usize,
                        count: fnum("count", 32.0).max(1.0) as u32,
                        mirror,
                        bounds_min,
                        bounds_max,
                        restart_with_periodic,
                        axis: parse_vec3_json(init.get("axis"), Vec3::Z),
                        speed_min: parse_vec3_json(init.get("speedmin"), Vec3::ZERO),
                        // Absent speeds default to zero for both
                        // mapsequence initializers: placed particles
                        // do not move on their own (the Around 100
                        // splat sent every placed particle flying).
                        speed_max: parse_vec3_json(init.get("speedmax"), Vec3::ZERO),
                    }
                } else {
                    Self::MapSequenceBetween {
                        start: fnum("controlpointstart", 0.0).max(0.0) as usize,
                        end: fnum("controlpointend", 1.0).max(0.0) as usize,
                        count: fnum("count", 32.0).max(1.0) as u32,
                        mirror,
                        bounds_min,
                        bounds_max,
                        restart_with_periodic,
                        arc_amount: clamp_f64_to_f32(fnum("arcamount", 0.0)),
                        arc_direction: parse_vec3_json(init.get("arcdirection"), Vec3::ZERO),
                        size_reduction_amount: clamp_f64_to_f32(fnum("sizereductionamount", 0.0)),
                        speed_min: parse_vec3_json(init.get("speedmin"), Vec3::ZERO),
                        speed_max: parse_vec3_json(init.get("speedmax"), Vec3::ZERO),
                        offset: parse_vec3_json(init.get("offset"), Vec3::ZERO),
                    }
                }
            }
            "hsvcolorrandom" => Self::HsvColorRandom {
                hue_min: numkey("huemin", 0.0),
                hue_max: numkey("huemax", 1.0),
                hue_steps: numkey("huesteps", 6.0) as i32,
                saturation_min: numkey("saturationmin", 0.5),
                saturation_max: numkey("saturationmax", 1.0),
                value_min: numkey("valuemin", 0.5),
                value_max: numkey("valuemax", 1.0),
            },
            "colorlist" => Self::ColorList {
                colors: parse_color_list(init.get("colors")),
                hue_noise: numkey("huenoise", 0.0),
                saturation_noise: numkey("saturationnoise", 0.0),
                value_noise: numkey("valuenoise", 0.0),
            },
            "inheritcontrolpointvelocity" => {
                let share = |keys: &[&str], default: f64| -> f64 {
                    for k in keys {
                        if let Some(v) = init
                            .get(k)
                            .map(crate::scene_assets::scalar_unwrapped)
                            .and_then(Value::as_f64)
                            .filter(|n| n.is_finite())
                        {
                            return v;
                        }
                    }
                    default
                };
                Self::InheritControlPointVelocity {
                    control_point: numkey("controlpoint", 0.0).max(0.0) as usize,
                    min: share(&["min", "speedmin"], 0.1),
                    max: share(&["max", "speedmax"], 0.2),
                }
            }
            "positionoffsetrandom" => Self::PositionOffsetRandom {
                distance: numkey("distance", 100.0),
                scale: numkey("scale", 0.001),
                time_scale: numkey("timescale", 1.0),
                octaves: numkey("octaves", 6.0).clamp(1.0, 16.0) as u32,
                directions: parse_vec3_json(init.get("directions"), Vec3::new(1.0, 1.0, 0.0)),
                sign: parse_vec3_json(init.get("sign"), Vec3::ZERO),
            },
            "remapinitialvalue" => Self::RemapInitialValue {
                config: remap_config_from_json(init),
            },
            "inheritinitialvaluefromevent" => {
                let selector = init
                    .get("input")
                    .map(crate::scene_assets::scalar_unwrapped)
                    .and_then(Value::as_str)
                    .unwrap_or("setcolor");
                match parse_inherit_selector(selector) {
                    Some((quantity, mode)) => Self::InheritInitialValueFromEvent { quantity, mode },
                    None => Self::Other,
                }
            }
            _ => Self::Other,
        }
    }
}

/// Collision response shared by the collision operators
/// (`collisionbehavior`, default bounce).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CollisionBehavior {
    Bounce,
    Slide,
    Stop,
    Delete,
}

fn collision_behavior_of(op: &Value) -> CollisionBehavior {
    let name = op
        .get("collisionbehavior")
        .map(crate::scene_assets::scalar_unwrapped)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match name.as_str() {
        "slide" => CollisionBehavior::Slide,
        "stop" => CollisionBehavior::Stop,
        "delete" => CollisionBehavior::Delete,
        _ => CollisionBehavior::Bounce,
    }
}

fn op_flags_of(op: &Value) -> u32 {
    op.get("flags")
        .map(crate::scene_assets::scalar_unwrapped)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .map(|n| n.max(0.0) as u32)
        .unwrap_or(0)
}

/// Operator blending window (`blendinstart`/`blendinend`/
/// `blendoutstart`/`blendoutend`, lifetime fractions): the operator's
/// strength fades in between the blend-in edges and back out between
/// the blend-out edges. Defaults (0, 0, 1, 1) keep full strength for
/// the whole life.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct OperatorBlend {
    blend_in_start: f32,
    blend_in_end: f32,
    blend_out_start: f32,
    blend_out_end: f32,
}

impl OperatorBlend {
    fn is_default(&self) -> bool {
        self.blend_in_start == 0.0
            && self.blend_in_end == 0.0
            && self.blend_out_start == 1.0
            && self.blend_out_end == 1.0
    }

    /// Strength weight at lifetime fraction `t` in 0..1: fade-in ramp
    /// times fade-out ramp, each clamped (a degenerate edge is a step
    /// at that edge, so the defaults weigh 1 everywhere).
    fn weight(&self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0) as f64;
        let (in_s, in_e) = (self.blend_in_start as f64, self.blend_in_end as f64);
        let (out_s, out_e) = (self.blend_out_start as f64, self.blend_out_end as f64);
        let fade_in = if in_e > in_s {
            ((t - in_s) / (in_e - in_s)).clamp(0.0, 1.0)
        } else if t >= in_e {
            1.0
        } else {
            0.0
        };
        let fade_out = if out_e > out_s {
            ((out_e - t) / (out_e - out_s)).clamp(0.0, 1.0)
        } else if t <= out_s {
            1.0
        } else {
            0.0
        };
        (fade_in * fade_out).clamp(0.0, 1.0) as f32
    }
}

/// A particle operator parsed once from its JSON object (defaults match Wallpaper Engine's).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Operator {
    Movement {
        gravity: Vec3,
        drag: f32,
    },
    AngularMovement {
        drag: f32,
        force: Vec3,
    },
    AlphaFade {
        fade_in: f32,
        fade_out: f32,
    },
    SizeChange {
        start: f32,
        end: f32,
        start_value: f32,
        end_value: f32,
    },
    ColorChange {
        start: f32,
        end: f32,
        start_value: Vec3,
        end_value: Vec3,
    },
    AlphaChange {
        start: f32,
        end: f32,
        start_value: f32,
        end_value: f32,
    },
    /// Per-particle frequency/phase inside the min..max ranges; the
    /// multiplier mixes the scale range by `(cos(w * age + phase) + 1) / 2`
    /// applied to the particle's initial alpha (WE oscillate alpha).
    OscillateAlpha {
        frequency: (f32, f32),
        scale: (f32, f32),
        phase: (f32, f32),
    },
    /// Oscillate-size counterpart of [`Self::OscillateAlpha`], applied
    /// to the particle's initial size.
    OscillateSize {
        frequency: (f32, f32),
        scale: (f32, f32),
        phase: (f32, f32),
    },
    /// Each particle and axis gets its own frequency, scale and phase inside the min..max
    /// ranges (linux-wallpaperengine `createOscillatePositionOperator`).
    OscillatePosition {
        frequency: (f32, f32),
        scale: (f32, f32),
        phase: (f32, f32),
        mask: Vec3,
    },
    /// Noise force; speed and phase are drawn per particle (from its
    /// spawn seed) inside the `speedmin..speedmax` / `phasemin..phasemax`
    /// ranges instead of one frozen midpoint shared by every particle.
    Turbulence {
        speed: (f32, f32),
        scale: f32,
        time_scale: f32,
        phase: (f32, f32),
        mask: Vec3,
    },
    Vortex {
        control_point: usize,
        offset: Vec3,
        axis: Vec3,
        inner: f32,
        outer: f32,
        speed_inner: f32,
        speed_outer: f32,
        /// `vortex_v2` flags: bit 0 = infinite axis (distance is the
        /// cylinder projection onto the plane perpendicular to `axis`),
        /// bit 1 = maintain distance (gates `center_force` below),
        /// bit 2 = ring shape (the `ring_*` fields below).
        flags: u32,
        /// Whether this operator was authored as `vortex_v2` (vs the
        /// legacy `vortex`, whose center force is ungated): for v2 the
        /// center force applies only under flags bit 1.
        vortex_v2: bool,
        /// Radial pull toward the centre (`centerforce`).
        center_force: f32,
        /// Legacy v1 `ring` radius for the band falloff (0 = plain
        /// inner..outer lerp); a boolean `ring` field centres the band
        /// between inner and outer. Ignored under the v2 ring flag,
        /// which uses the `ring_*` fields.
        ring: f32,
        /// v2 ring geometry (`ringradius`/`ringwidth`): the ring band is
        /// `[radius - width/2, radius + width/2]`.
        ring_radius: f32,
        ring_width: f32,
        /// v2 ring pull (`ringpulldistance`/`ringpullforce`): outside
        /// the band (within the pull distance) particles are pulled
        /// toward the ring with fading tangential speed.
        ring_pull_distance: f32,
        ring_pull_force: f32,
    },
    ControlPointAttract {
        control_point: usize,
        origin: Vec3,
        scale: f32,
        threshold: f32,
        /// `flags`: bit 0 deletes particles arriving within
        /// `delete_threshold` of the centre, bit 1 caps the pull at
        /// the centre distance (near-centre damp).
        flags: u32,
        delete_threshold: f32,
    },
    /// `capvelocity`: clamp each particle's speed to `max_speed`.
    CapVelocity {
        max_speed: f32,
    },
    /// `remapvalue`: the shared remap record applied every step.
    RemapValue {
        config: RemapConfig,
    },
    /// `maintaindistancetocontrolpoint`: keep particles at
    /// `distance` from the control point (`variable_strength` 0 =
    /// exact, above 0 pulls toward the shell at that rate).
    MaintainDistanceToControlPoint {
        control_point: usize,
        distance: f32,
        variable_strength: f32,
    },
    /// `maintaindistancebetweencontrolpoints`: lock particles onto
    /// the segment between the two control points.
    MaintainDistanceBetweenControlPoints {
        control_point_start: usize,
        control_point_end: usize,
    },
    /// `reducemovementnearcontrolpoint`: damp velocity by a
    /// reduction rate lerped between the inner/outer distances.
    ReduceMovementNearControlPoint {
        control_point: usize,
        distance_inner: f32,
        distance_outer: f32,
        reduction_inner: f32,
        reduction_outer: f32,
    },
    /// `collisionplane`: endless wall through `distance` along the
    /// (normalised) `plane` axis; particles stay on its front side.
    CollisionPlane {
        plane: Vec3,
        distance: f32,
        behavior: CollisionBehavior,
        bounce_factor: f32,
        flags: u32,
        control_point: usize,
    },
    /// `collisionsphere`: spherical collider at `origin`.
    CollisionSphere {
        origin: Vec3,
        radius: f32,
        behavior: CollisionBehavior,
        bounce_factor: f32,
        flags: u32,
        control_point: usize,
    },
    /// `collisionquad`: one-sided rectangle (`size` width/height in
    /// the `forward`/`right` axes) at `origin` facing `plane`.
    CollisionQuad {
        origin: Vec3,
        plane: Vec3,
        forward: Vec3,
        size: Vec3,
        behavior: CollisionBehavior,
        bounce_factor: f32,
        flags: u32,
        control_point: usize,
    },
    /// `inheritvaluefromevent`: copy one quantity from the parent
    /// particle every step (running values only).
    InheritValueFromEvent {
        quantity: InheritQuantity,
        mode: InheritMode,
    },
    /// An operator seen through its blending window: the inner
    /// operator's result is lerped from the pre-operator state by
    /// the window weight at the particle's lifetime fraction.
    Blended {
        inner: Box<Operator>,
        blend: OperatorBlend,
    },
    /// Unknown operator: ignored.
    Other,
}

impl Operator {
    pub(crate) fn compile(op: &Value) -> Self {
        let num = |key: &str, default: f32| {
            // Saturating like `json_f32`: overflow clamps to the signed
            // f32 bound rather than falling back to the operator default.
            op.get(key)
                .map(crate::scene_assets::scalar_unwrapped)
                .and_then(Value::as_f64)
                .and_then(|n| (!n.is_nan()).then_some(clamp_f64_to_f32(n)))
                .unwrap_or(default)
        };
        let vec3 = |key: &str, default: Vec3| parse_vec3_json(op.get(key), default);
        let index = |key: &str| {
            // Saturating truncating read (like `json_u32`/`op_flags_of`):
            // fractional (`1.9` -> 1) and out-of-range values saturate
            // instead of the strict `as_u64` rejection reading as CP 0.
            op.get(key)
                .map(crate::scene_assets::scalar_unwrapped)
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite())
                .map(|n| n.max(0.0) as usize)
                .unwrap_or(0)
        };
        let num_first = |keys: &[&str], default: f32| -> f32 {
            for key in keys {
                if let Some(n) = op
                    .get(key)
                    .map(crate::scene_assets::scalar_unwrapped)
                    .and_then(Value::as_f64)
                    .filter(|n| !n.is_nan())
                {
                    return clamp_f64_to_f32(n);
                }
            }
            default
        };
        // Name dispatch is trim + case-folded (see the initializer
        // compile): `" Vortex_V2 "` selects the v2 vortex variant.
        let name_norm = op
            .get("name")
            .map(crate::scene_assets::scalar_unwrapped)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let compiled = match name_norm.as_str() {
            "movement" => Self::Movement {
                gravity: vec3("gravity", Vec3::ZERO),
                drag: num("drag", 0.0),
            },
            "angularmovement" => Self::AngularMovement {
                drag: num("drag", 0.0),
                force: vec3("force", Vec3::ZERO),
            },
            // Wallpaper Engine's defaults are 0.5 / 0.5 (linux-wallpaperengine's ObjectParser
            // agrees): fade in over the first half, out over the second.
            "alphafade" => Self::AlphaFade {
                fade_in: num("fadeintime", 0.5),
                fade_out: num("fadeouttime", 0.5),
            },
            "sizechange" => Self::SizeChange {
                start: num("starttime", 0.0),
                end: num("endtime", 1.0),
                start_value: num("startvalue", 1.0),
                end_value: num("endvalue", 0.0),
            },
            "colorchange" => Self::ColorChange {
                start: num("starttime", 0.0),
                end: num("endtime", 1.0),
                start_value: vec3("startvalue", Vec3::ONE),
                end_value: vec3("endvalue", Vec3::ONE),
            },
            "alphachange" => Self::AlphaChange {
                start: num("starttime", 0.0),
                end: num("endtime", 1.0),
                start_value: num("startvalue", 1.0),
                end_value: num("endvalue", 0.0),
            },
            "oscillatealpha" => Self::OscillateAlpha {
                frequency: (num("frequencymin", 0.0), num("frequencymax", 10.0)),
                scale: (num("scalemin", 0.0), num("scalemax", 1.0)),
                phase: (num("phasemin", 0.0), num("phasemax", std::f32::consts::TAU)),
            },
            "oscillatesize" => Self::OscillateSize {
                frequency: (num("frequencymin", 0.0), num("frequencymax", 10.0)),
                scale: (num("scalemin", 0.8), num("scalemax", 1.2)),
                phase: (num("phasemin", 0.0), num("phasemax", std::f32::consts::TAU)),
            },
            "oscillateposition" => Self::OscillatePosition {
                frequency: (num("frequencymin", 0.0), num("frequencymax", 5.0)),
                scale: (num("scalemin", 0.0), num("scalemax", 10.0)),
                phase: (num("phasemin", 0.0), num("phasemax", std::f32::consts::TAU)),
                mask: vec3("mask", Vec3::new(1.0, 1.0, 0.0)),
            },
            "turbulence" => {
                let max = num("speedmax", 50.0);
                let min = num("speedmin", max);
                Self::Turbulence {
                    speed: (min, max),
                    scale: num("scale", 0.01),
                    time_scale: num("timescale", 1.0),
                    phase: (num("phasemin", 0.0), num("phasemax", 0.0)),
                    mask: vec3("mask", Vec3::new(1.0, 1.0, 0.0)),
                }
            }
            "vortex" | "vortex_v2" => {
                let inner = num("distanceinner", 0.0);
                let outer = num("distanceouter", 250.0);
                let flags = op_flags_of(op);
                // `ring` is a radius when numeric, a centred band when
                // boolean true / set by the ring flag, and off otherwise.
                // Scalar-unwrapped first: a wrapped bool (`{"value":
                // true}`) is still the boolean ring spelling, not a
                // numeric radius that reads as 0 through `as_f64`.
                let ring_numeric = match op.get("ring").map(crate::scene_assets::scalar_unwrapped) {
                    Some(Value::Bool(true)) => lerp(inner, outer, 0.5),
                    Some(Value::Bool(false)) => 0.0,
                    Some(_) => num("ring", 0.0),
                    None => 0.0,
                };
                let ring = if ring_numeric > 0.0 {
                    ring_numeric
                } else if flags & 4 != 0 {
                    lerp(inner, outer, 0.5)
                } else {
                    0.0
                };
                Self::Vortex {
                    control_point: index("controlpoint"),
                    offset: vec3("offset", Vec3::ZERO),
                    axis: normalize_vec3_f64(vec3("axis", Vec3::Z)),
                    inner,
                    outer,
                    speed_inner: num("speedinner", 100.0),
                    speed_outer: num("speedouter", 0.0),
                    flags,
                    vortex_v2: name_norm == "vortex_v2",
                    center_force: num("centerforce", 0.0),
                    ring,
                    // WE v2 ring fields (linux-wallpaperengine defaults).
                    ring_radius: num("ringradius", 300.0),
                    ring_width: num("ringwidth", 50.0),
                    ring_pull_distance: num("ringpulldistance", 50.0),
                    ring_pull_force: num("ringpullforce", 10.0),
                }
            }
            "controlpointattract" => Self::ControlPointAttract {
                control_point: index("controlpoint"),
                origin: vec3("origin", Vec3::ZERO),
                scale: num("scale", 200.0),
                // The misspelled `threadhold` spelling occurs in the wild.
                threshold: if op.get("threshold").is_some() {
                    num("threshold", 512.0)
                } else {
                    num("threadhold", 512.0)
                },
                flags: op_flags_of(op),
                delete_threshold: num("deletethreshold", 15.0),
            },
            "capvelocity" => Self::CapVelocity {
                max_speed: num_first(
                    &["maxspeed", "maximumspeed", "maxvelocity", "speedmax"],
                    100.0,
                ),
            },
            "remapvalue" => Self::RemapValue {
                config: remap_config_from_json(op),
            },
            "maintaindistancetocontrolpoint" => Self::MaintainDistanceToControlPoint {
                control_point: index("controlpoint"),
                distance: num("distance", 200.0),
                variable_strength: num("variablestrength", 0.0),
            },
            "maintaindistancebetweencontrolpoints" => Self::MaintainDistanceBetweenControlPoints {
                control_point_start: index("controlpointstart"),
                control_point_end: if op.get("controlpointend").is_some() {
                    index("controlpointend")
                } else {
                    1
                },
            },
            // Both the canonical spelling and the common misspelling
            // (`reducemevement…`) select this operator.
            "reducemovementnearcontrolpoint" | "reducemevementnearcontrolpoint" => {
                Self::ReduceMovementNearControlPoint {
                    control_point: index("controlpoint"),
                    distance_inner: num("distanceinner", 100.0),
                    distance_outer: num("distanceouter", 350.0),
                    reduction_inner: num("reductioninner", 100.0),
                    reduction_outer: num("reductionouter", 0.0),
                }
            }
            "collisionplane" => Self::CollisionPlane {
                plane: normalize_vec3_f64(vec3("plane", Vec3::Y)),
                distance: num("distance", -150.0),
                behavior: collision_behavior_of(op),
                bounce_factor: num("bouncefactor", 0.5),
                flags: op_flags_of(op),
                control_point: index("controlpoint"),
            },
            "collisionsphere" => Self::CollisionSphere {
                origin: vec3("origin", Vec3::new(0.0, -200.0, 0.0)),
                radius: num("radius", 50.0),
                behavior: collision_behavior_of(op),
                bounce_factor: num("bouncefactor", 0.5),
                flags: op_flags_of(op),
                control_point: index("controlpoint"),
            },
            "collisionquad" => Self::CollisionQuad {
                origin: vec3("origin", Vec3::new(0.0, -150.0, 0.0)),
                plane: normalize_vec3_f64(vec3("plane", Vec3::Y)),
                forward: normalize_vec3_f64(vec3("forward", Vec3::Z)),
                size: vec3("size", Vec3::new(200.0, 200.0, 0.0)),
                behavior: collision_behavior_of(op),
                bounce_factor: num("bouncefactor", 0.5),
                flags: op_flags_of(op),
                control_point: index("controlpoint"),
            },
            "inheritvaluefromevent" => {
                let selector = op
                    .get("input")
                    .map(crate::scene_assets::scalar_unwrapped)
                    .and_then(Value::as_str)
                    .unwrap_or("setcoloropacity");
                match parse_inherit_selector(selector) {
                    Some((quantity, mode)) => Self::InheritValueFromEvent { quantity, mode },
                    None => Self::Other,
                }
            }
            _ => Self::Other,
        };
        // Operator blending window: a non-default window wraps the
        // compiled operator so its strength fades by lifetime
        // fraction at apply time (see `OperatorBlend`).
        let blend = OperatorBlend {
            blend_in_start: num("blendinstart", 0.0),
            blend_in_end: num("blendinend", 0.0),
            blend_out_start: num("blendoutstart", 1.0),
            blend_out_end: num("blendoutend", 1.0),
        };
        if blend.is_default() || matches!(compiled, Self::Other) {
            compiled
        } else {
            Self::Blended {
                inner: Box::new(compiled),
                blend,
            }
        }
    }

    /// Advances one particle by `dt` (`life_frac` is its normalized age, `time` the system clock).
    fn apply(&self, p: &mut SingleParticle, dt: f32, life_frac: f32, time: f64, cps: &[Vec3; 8]) {
        self.apply_with_center_offset(p, dt, life_frac, time, cps, Vec3::ZERO);
    }

    /// [`Self::apply`] with control-point centers converted into the
    /// particle's space: control points are stored anchor-relative,
    /// while a worldspace instance's particles live in absolute
    /// layer space (anchored at spawn), so their centers must gain
    /// the instance anchor — comparing absolute positions against
    /// anchor-relative centers offset every vortex/attract center by
    /// −anchor for worldspace children with a non-zero anchor. The
    /// caller passes the anchor for worldspace instances, ZERO else.
    fn apply_with_center_offset(
        &self,
        p: &mut SingleParticle,
        dt: f32,
        life_frac: f32,
        time: f64,
        cps: &[Vec3; 8],
        center_offset: Vec3,
    ) {
        self.apply_inner(p, dt, life_frac, time, cps, center_offset, None);
    }

    /// [`Self::apply_with_center_offset`] with the event parent
    /// particle (for `inheritvaluefromevent`): `None` outside an
    /// event-child instance, where that operator is inert.
    #[allow(clippy::too_many_arguments)]
    fn apply_with_parent(
        &self,
        p: &mut SingleParticle,
        dt: f32,
        life_frac: f32,
        time: f64,
        cps: &[Vec3; 8],
        center_offset: Vec3,
        parent: Option<&SingleParticle>,
    ) {
        self.apply_inner(p, dt, life_frac, time, cps, center_offset, parent);
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_inner(
        &self,
        p: &mut SingleParticle,
        dt: f32,
        life_frac: f32,
        time: f64,
        cps: &[Vec3; 8],
        center_offset: Vec3,
        parent: Option<&SingleParticle>,
    ) {
        // Blending window first (the boxed inner cannot be matched
        // by value): run the inner operator, then lerp the particle
        // state back toward its pre-operator snapshot by the window
        // weight at this lifetime fraction.
        if let Self::Blended { inner, blend } = self {
            let w = blend.weight(life_frac);
            if w >= 1.0 {
                inner.apply_inner(p, dt, life_frac, time, cps, center_offset, parent);
            } else if w > 0.0 {
                let before = p.clone();
                inner.apply_inner(p, dt, life_frac, time, cps, center_offset, parent);
                blend_particle_into(p, &before, w);
            }
            return;
        }
        match *self {
            Self::Movement { gravity, drag } => {
                // f64 accumulation clamped to f32: in f32 a huge gravity*dt
                // overflowed the velocity to infinity (dropping the
                // particle) even when the clamped result is representable.
                let dt64 = dt as f64;
                let drag_factor = (1.0 - drag as f64 * dt64).max(0.0);
                let vel = Vec3::new(
                    clamp_f64_to_f32((p.velocity.x as f64 + gravity.x as f64 * dt64) * drag_factor),
                    clamp_f64_to_f32((p.velocity.y as f64 + gravity.y as f64 * dt64) * drag_factor),
                    clamp_f64_to_f32((p.velocity.z as f64 + gravity.z as f64 * dt64) * drag_factor),
                );
                p.velocity = vel;
                p.position = Vec3::new(
                    clamp_f64_to_f32(p.position.x as f64 + vel.x as f64 * dt64),
                    clamp_f64_to_f32(p.position.y as f64 + vel.y as f64 * dt64),
                    clamp_f64_to_f32(p.position.z as f64 + vel.z as f64 * dt64),
                );
            }
            Self::AngularMovement { drag, force } => {
                let dt64 = dt as f64;
                let drag_factor = (1.0 - drag as f64 * dt64).max(0.0);
                let ang = Vec3::new(
                    clamp_f64_to_f32(
                        (p.angular_velocity.x as f64 + force.x as f64 * dt64) * drag_factor,
                    ),
                    clamp_f64_to_f32(
                        (p.angular_velocity.y as f64 + force.y as f64 * dt64) * drag_factor,
                    ),
                    clamp_f64_to_f32(
                        (p.angular_velocity.z as f64 + force.z as f64 * dt64) * drag_factor,
                    ),
                );
                p.angular_velocity = ang;
                p.rotation = Vec3::new(
                    clamp_f64_to_f32(p.rotation.x as f64 + ang.x as f64 * dt64),
                    clamp_f64_to_f32(p.rotation.y as f64 + ang.y as f64 * dt64),
                    clamp_f64_to_f32(p.rotation.z as f64 + ang.z as f64 * dt64),
                );
            }
            Self::AlphaFade { fade_in, fade_out } => {
                let factor = if life_frac < fade_in && fade_in > 0.0 {
                    life_frac / fade_in
                } else if life_frac > fade_out && fade_out < 1.0 {
                    1.0 - (life_frac - fade_out) / (1.0 - fade_out)
                } else {
                    1.0
                };
                p.alpha = p.initial_alpha * factor.clamp(0.0, 1.0);
                p.oscillate_base_alpha = p.alpha;
            }
            Self::SizeChange {
                start,
                end,
                start_value,
                end_value,
            } => {
                // t in f64 too: `(end - start)` in f32 overflowed to infinity for
                // opposite-huge times, pinning t at 0 for the whole life.
                let t = ((life_frac as f64 - start as f64)
                    / (end as f64 - start as f64).max(0.0001))
                .clamp(0.0, 1.0) as f32;
                // f64 interpolation clamped to the endpoint range: in f32 the
                // difference of opposite-huge endpoints overflows.
                let factor = lerp(start_value, end_value, t);
                p.size = clamp_f64_to_f32(p.initial_size as f64 * factor as f64);
                p.oscillate_base_size = p.size;
            }
            Self::ColorChange {
                start,
                end,
                start_value,
                end_value,
            } => {
                let t = ((life_frac as f64 - start as f64)
                    / (end as f64 - start as f64).max(0.0001))
                .clamp(0.0, 1.0) as f32;
                let factor = Vec3::new(
                    lerp(start_value.x, end_value.x, t),
                    lerp(start_value.y, end_value.y, t),
                    lerp(start_value.z, end_value.z, t),
                );
                p.color = Vec3::new(
                    clamp_f64_to_f32(p.initial_color.x as f64 * factor.x as f64),
                    clamp_f64_to_f32(p.initial_color.y as f64 * factor.y as f64),
                    clamp_f64_to_f32(p.initial_color.z as f64 * factor.z as f64),
                );
            }
            Self::AlphaChange {
                start,
                end,
                start_value,
                end_value,
            } => {
                let t = ((life_frac as f64 - start as f64)
                    / (end as f64 - start as f64).max(0.0001))
                .clamp(0.0, 1.0) as f32;
                let factor = lerp(start_value, end_value, t);
                p.alpha = clamp_f64_to_f32(p.initial_alpha as f64 * factor as f64);
                p.oscillate_base_alpha = p.alpha;
            }
            Self::OscillateAlpha {
                frequency,
                scale,
                phase,
            } => {
                // Set from the captured base (spawn value, refreshed by
                // alphafade/alphachange when they run), not the current
                // alpha: multiplying the current value compounded the
                // oscillation step over step, while recomputing from
                // initial discarded a paired fade/change factor.
                let multiplier =
                    oscillate_multiplier(p.noise_seed, p.age, frequency, scale, phase, 1.0);
                p.alpha = clamp_f64_to_f32(p.oscillate_base_alpha as f64 * multiplier);
            }
            Self::OscillateSize {
                frequency,
                scale,
                phase,
            } => {
                // Set from the captured base (see OscillateAlpha):
                // idempotent across steps, refreshed by sizechange.
                let multiplier =
                    oscillate_multiplier(p.noise_seed, p.age, frequency, scale, phase, 11.0);
                p.size = clamp_f64_to_f32(p.oscillate_base_size as f64 * multiplier);
            }
            Self::OscillatePosition {
                frequency,
                scale,
                phase,
                mask,
            } => {
                // Velocity form of `scale * cos(freq * age + phase)`, per axis.
                // The raw delta stays unclamped in f64 and the mask is
                // multiplied *before* clamping: clamping the delta to f32
                // first (then × a tiny mask) still moved the particle by a
                // huge amount, and `position += delta*mask` in f32
                // overflowed for a position near the f32 maximum.
                let mut delta64 = [0.0f64; 3];
                for axis in 0..3 {
                    let k = axis as f32;
                    let w = lerp(frequency.0, frequency.1, seeded(p.noise_seed, 1.0 + k));
                    let s = lerp(scale.0, scale.1, seeded(p.noise_seed, 4.0 + k));
                    let ph = lerp(phase.0, phase.1, seeded(p.noise_seed, 7.0 + k));
                    delta64[axis] =
                        -(s as f64) * (w as f64) * (w as f64 * p.age + ph as f64).sin() * dt as f64;
                }
                // Add in f64, clamp once: clamping the masked delta to f32
                // first destroys opposite-sign cancellation against a huge
                // position (MAX + (-huge) clamped-delta landed near 0
                // instead of the true clamped sum).
                p.position = Vec3::new(
                    clamp_f64_to_f32(p.position.x as f64 + delta64[0] * mask.x as f64),
                    clamp_f64_to_f32(p.position.y as f64 + delta64[1] * mask.y as f64),
                    clamp_f64_to_f32(p.position.z as f64 + delta64[2] * mask.z as f64),
                );
            }
            Self::Turbulence {
                speed,
                scale,
                time_scale,
                phase,
                mask,
            } => {
                // Per-particle speed/phase drawn from the spawn seed
                // inside the authored ranges (stored implicitly in
                // `noise_seed`, assigned at spawn): the frozen midpoints
                // gave every particle the same strength and phase.
                let speed_p = lerp(speed.0, speed.1, seeded(p.noise_seed, 21.0));
                let phase_p = lerp(phase.0, phase.1, seeded(p.noise_seed, 22.0));
                // t and the noise arguments in f64: `phase + wrapped` in f32
                // overflowed to infinity for a huge phase (sin(inf) = NaN
                // poisoned the velocity), and `q + t` in f32 lost the small
                // time term entirely beside a huge clamped q.
                let t = phase_p as f64 + wrap_turbulence_time(time_scale, time) as f64;
                // q in f64 (not clamped through f32): `position * scale` in
                // f32 overflowed to infinity for huge scales/positions, and
                // sin(inf) = NaN poisoned the velocity permanently. Keeping
                // q in f64 also preserves the `+ t` terms beside large q
                // values that an f32 saturation would have flattened.
                let qx = p.position.x as f64 * scale as f64 * 2.0;
                let qy = p.position.y as f64 * scale as f64 * 2.0;
                let nx = ((qy + t + p.noise_seed as f64).sin() + (qx * 0.7 - t).cos()) * 0.5;
                let ny = ((qx + t * 1.3 + p.noise_seed as f64).cos() - (qy * 0.7 + t).sin()) * 0.5;
                let (nx, ny) = (nx as f32, ny as f32);
                // f64 normalisation: f32 `length_squared` underflows a tiny
                // (denormal-scale) direction to zero and drops it.
                let dir = normalize_vec3_f64(Vec3::new(nx, ny, 0.0));
                // Accumulate in f64 clamped: dir*speed*dt in f32 overflowed the
                // velocity to infinity for huge finite speeds.
                p.velocity = Vec3::new(
                    clamp_f64_to_f32(
                        p.velocity.x as f64
                            + dir.x as f64 * mask.x as f64 * speed_p as f64 * dt as f64,
                    ),
                    clamp_f64_to_f32(
                        p.velocity.y as f64
                            + dir.y as f64 * mask.y as f64 * speed_p as f64 * dt as f64,
                    ),
                    clamp_f64_to_f32(
                        p.velocity.z as f64
                            + dir.z as f64 * mask.z as f64 * speed_p as f64 * dt as f64,
                    ),
                );
            }
            Self::Vortex {
                control_point,
                offset,
                axis,
                inner,
                outer,
                speed_inner,
                speed_outer,
                flags,
                vortex_v2,
                center_force,
                ring,
                ring_radius,
                ring_width,
                ring_pull_distance,
                ring_pull_force,
            } => {
                // Center and r_vec in f64 *before* widening: the f32 sums
                // overflowed to infinity for huge control-point/offset
                // pairs, losing the direction entirely downstream.
                let cp = cps.get(control_point).copied().unwrap_or(Vec3::ZERO);
                let center64 = [
                    cp.x as f64 + offset.x as f64 + center_offset.x as f64,
                    cp.y as f64 + offset.y as f64 + center_offset.y as f64,
                    cp.z as f64 + offset.z as f64 + center_offset.z as f64,
                ];
                let r64 = [
                    p.position.x as f64 - center64[0],
                    p.position.y as f64 - center64[1],
                    p.position.z as f64 - center64[2],
                ];
                // Unit axis in f64 (compilation already normalises, but a
                // directly constructed operator may not).
                let alen =
                    ((axis.x as f64).powi(2) + (axis.y as f64).powi(2) + (axis.z as f64).powi(2))
                        .sqrt();
                let axis64 = if alen > 0.0 && alen.is_finite() {
                    [
                        axis.x as f64 / alen,
                        axis.y as f64 / alen,
                        axis.z as f64 / alen,
                    ]
                } else {
                    [0.0, 0.0, 1.0]
                };
                // `vortex_v2` bit 0 (infinite axis): distance and spin are
                // measured on the cylinder projection — the radial vector
                // with its axis component projected out — instead of the
                // full 3D offset.
                let radial64 = if flags & 1 != 0 {
                    let axial = r64[0] * axis64[0] + r64[1] * axis64[1] + r64[2] * axis64[2];
                    [
                        r64[0] - axis64[0] * axial,
                        r64[1] - axis64[1] * axial,
                        r64[2] - axis64[2] * axial,
                    ]
                } else {
                    r64
                };
                // Distance in f64: `length()` overflowed to infinity for
                // huge offsets (pinning t at the outer speed and zeroing
                // the tangent via r_vec/inf), and `(outer - inner)`
                // overflowed for opposite-huge radii.
                let dist_raw =
                    (radial64[0].powi(2) + radial64[1].powi(2) + radial64[2].powi(2)).sqrt();
                let radial_unit = if dist_raw > 0.001 && dist_raw.is_finite() {
                    [
                        radial64[0] / dist_raw,
                        radial64[1] / dist_raw,
                        radial64[2] / dist_raw,
                    ]
                } else {
                    [0.0, 0.0, 0.0]
                };
                let mut radial_force64 = [0.0f64; 3];
                let mut speed: f32;
                if flags & 4 != 0 {
                    // `vortex_v2` ring shape (bit 2): a hollow-centred
                    // band `[ringradius - ringwidth/2, ringradius +
                    // ringwidth/2]` with speed lerped inner->outer
                    // across it; outside the band but within
                    // `ringpulldistance`, tangential speed fades from
                    // the outer speed and a radial pull toward the ring
                    // (`ringpullforce`, growing with distance into the
                    // pull zone) applies; beyond that, no effect.
                    let ring_inner = ring_radius as f64 - ring_width as f64 * 0.5;
                    let ring_outer = ring_radius as f64 + ring_width as f64 * 0.5;
                    if dist_raw < ring_inner {
                        speed = 0.0;
                    } else if dist_raw <= ring_outer {
                        let t = if ring_width > 0.0 {
                            ((dist_raw - ring_inner) / ring_width as f64).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        speed = lerp(speed_inner, speed_outer, t as f32);
                    } else if dist_raw <= ring_outer + ring_pull_distance as f64 {
                        let pull_t = if ring_pull_distance > 0.0 {
                            ((dist_raw - ring_outer) / ring_pull_distance as f64).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        speed = clamp_f64_to_f32(speed_outer as f64 * (1.0 - pull_t));
                        let pull = ring_pull_force as f64 * pull_t;
                        radial_force64 = [
                            -radial_unit[0] * pull,
                            -radial_unit[1] * pull,
                            -radial_unit[2] * pull,
                        ];
                    } else {
                        speed = 0.0;
                    }
                } else {
                    // Standard vortex: full speed inside the inner
                    // radius, none (outer speed) past the outer radius,
                    // lerped between. The legacy v1 numeric `ring` band
                    // (no ring flag) still fades the speed around it.
                    let t = ((dist_raw - inner as f64) / (outer as f64 - inner as f64).max(0.001))
                        .clamp(0.0, 1.0) as f32;
                    speed = lerp(speed_inner, speed_outer, t);
                    if ring > 0.0 {
                        let band = ((outer as f64 - inner as f64) * 0.5).max(1.0);
                        let factor = (1.0 - (dist_raw - ring as f64).abs() / band).clamp(0.0, 1.0);
                        speed = clamp_f64_to_f32(speed as f64 * factor);
                    }
                }
                // Tangent in f64: axis x radial_unit, normalised without
                // the f32 casts (a degenerate axis or a near-parallel
                // radial must normalise exactly here rather than
                // underflow through `normalize_or_zero`).
                let cross64 = [
                    axis64[1] * radial_unit[2] - axis64[2] * radial_unit[1],
                    axis64[2] * radial_unit[0] - axis64[0] * radial_unit[2],
                    axis64[0] * radial_unit[1] - axis64[1] * radial_unit[0],
                ];
                let clen = (cross64[0].powi(2) + cross64[1].powi(2) + cross64[2].powi(2)).sqrt();
                let tangent = if clen > 0.0 && clen.is_finite() {
                    [cross64[0] / clen, cross64[1] / clen, cross64[2] / clen]
                } else {
                    [0.0, 0.0, 0.0]
                };
                // Centre force (radial pull along -radial_unit; a
                // negative force pushes out): for `vortex_v2` it is
                // gated by bit 1 (maintain distance); the legacy
                // `vortex` operator applies it ungated.
                if (!vortex_v2 || flags & 2 != 0) && dist_raw > 0.001 {
                    for axis_i in 0..3 {
                        radial_force64[axis_i] -= radial_unit[axis_i] * center_force as f64;
                    }
                }
                let dt64 = dt as f64;
                p.velocity = Vec3::new(
                    clamp_f64_to_f32(
                        p.velocity.x as f64
                            + tangent[0] * speed as f64 * dt64
                            + radial_force64[0] * dt64,
                    ),
                    clamp_f64_to_f32(
                        p.velocity.y as f64
                            + tangent[1] * speed as f64 * dt64
                            + radial_force64[1] * dt64,
                    ),
                    clamp_f64_to_f32(
                        p.velocity.z as f64
                            + tangent[2] * speed as f64 * dt64
                            + radial_force64[2] * dt64,
                    ),
                );
            }
            Self::ControlPointAttract {
                control_point,
                origin,
                scale,
                threshold,
                flags,
                delete_threshold,
            } => {
                // Separation in f64 end to end: the f32 subtraction overflowed
                // to infinity for opposite-huge centre/particle positions
                // (then `to_cp / dist` was NaN/0), pinning the attract force.
                let cp = cps.get(control_point).copied().unwrap_or(Vec3::ZERO);
                let dx =
                    cp.x as f64 + origin.x as f64 + center_offset.x as f64 - p.position.x as f64;
                let dy =
                    cp.y as f64 + origin.y as f64 + center_offset.y as f64 - p.position.y as f64;
                let dz =
                    cp.z as f64 + origin.z as f64 + center_offset.z as f64 - p.position.z as f64;
                let dist = (dx * dx + dy * dy + dz * dz).sqrt();
                if dist > 0.001 && dist < threshold as f64 {
                    let falloff = 1.0 - dist / threshold as f64;
                    let mut k = scale as f64 * falloff * dt as f64 / dist;
                    // Flags bit 1 (near-centre damp): cap the pull's
                    // velocity change at the centre distance (the
                    // delta magnitude is `dist * k`, so `k <= 1`).
                    if flags & 2 != 0 && k > 0.0 {
                        k = k.min(1.0);
                    }
                    p.velocity = Vec3::new(
                        clamp_f64_to_f32(p.velocity.x as f64 + dx * k),
                        clamp_f64_to_f32(p.velocity.y as f64 + dy * k),
                        clamp_f64_to_f32(p.velocity.z as f64 + dz * k),
                    );
                }
                // Flags bit 0 (delete in centre): arriving within
                // `delete_threshold` of the centre kills the particle.
                if flags & 1 != 0 && delete_threshold > 0.0 && dist < delete_threshold as f64 {
                    p.alive = false;
                }
            }
            Self::CapVelocity { max_speed } => {
                let speed = velocity_len64(p.velocity);
                let cap = (max_speed as f64).max(0.0);
                if speed > cap && speed > 0.0 && speed.is_finite() {
                    let k = cap / speed;
                    p.velocity = Vec3::new(
                        clamp_f64_to_f32(p.velocity.x as f64 * k),
                        clamp_f64_to_f32(p.velocity.y as f64 * k),
                        clamp_f64_to_f32(p.velocity.z as f64 * k),
                    );
                }
            }
            Self::RemapValue { config } => {
                remap_apply(&config, p, life_frac, time, cps, center_offset, false);
            }
            Self::MaintainDistanceToControlPoint {
                control_point,
                distance,
                variable_strength,
            } => {
                let centre = remap_point_at(cps, control_point, center_offset);
                let rel = [
                    p.position.x as f64 - centre.x as f64,
                    p.position.y as f64 - centre.y as f64,
                    p.position.z as f64 - centre.z as f64,
                ];
                let len = arr_len(rel);
                if len > 0.0 && len.is_finite() {
                    let amount = if variable_strength == 0.0 {
                        1.0
                    } else {
                        (variable_strength as f64 * dt as f64).clamp(0.0, 1.0)
                    };
                    if amount > 0.0 {
                        let k = distance as f64 / len;
                        p.position = Vec3::new(
                            clamp_f64_to_f32(p.position.x as f64 + (rel[0] * k - rel[0]) * amount),
                            clamp_f64_to_f32(p.position.y as f64 + (rel[1] * k - rel[1]) * amount),
                            clamp_f64_to_f32(p.position.z as f64 + (rel[2] * k - rel[2]) * amount),
                        );
                    }
                }
            }
            Self::MaintainDistanceBetweenControlPoints {
                control_point_start,
                control_point_end,
            } => {
                let a = remap_point_at(cps, control_point_start, center_offset);
                let b = remap_point_at(cps, control_point_end, center_offset);
                let pos = vec3_to_arr(p.position);
                let t = segment_fraction(pos, vec3_to_arr(a), vec3_to_arr(b)).clamp(0.0, 1.0);
                p.position = Vec3::new(
                    clamp_f64_to_f32(a.x as f64 + (b.x as f64 - a.x as f64) * t),
                    clamp_f64_to_f32(a.y as f64 + (b.y as f64 - a.y as f64) * t),
                    clamp_f64_to_f32(a.z as f64 + (b.z as f64 - a.z as f64) * t),
                );
            }
            Self::ReduceMovementNearControlPoint {
                control_point,
                distance_inner,
                distance_outer,
                reduction_inner,
                reduction_outer,
            } => {
                let centre = remap_point_at(cps, control_point, center_offset);
                let dist = arr_len([
                    p.position.x as f64 - centre.x as f64,
                    p.position.y as f64 - centre.y as f64,
                    p.position.z as f64 - centre.z as f64,
                ]);
                let inner = distance_inner as f64;
                let outer = distance_outer as f64;
                let s = if outer > inner {
                    ((dist - inner) / (outer - inner)).clamp(0.0, 1.0)
                } else if dist > inner {
                    1.0
                } else {
                    0.0
                };
                let span = reduction_outer as f64 - reduction_inner as f64;
                let reduction = ((reduction_inner as f64 + s * span) * dt as f64).clamp(0.0, 1.0);
                if reduction > 0.0 {
                    let keep = 1.0 - reduction;
                    p.velocity = Vec3::new(
                        clamp_f64_to_f32(p.velocity.x as f64 * keep),
                        clamp_f64_to_f32(p.velocity.y as f64 * keep),
                        clamp_f64_to_f32(p.velocity.z as f64 * keep),
                    );
                }
            }
            Self::CollisionPlane {
                plane,
                distance,
                behavior,
                bounce_factor,
                flags,
                control_point,
            } => {
                let normal = normalize_vec3_f64(plane);
                if normal != Vec3::ZERO {
                    let n = vec3_to_arr(normal);
                    let offset = if flags & 1 != 0 {
                        let centre = remap_point_at(cps, control_point, center_offset);
                        n[0] * centre.x as f64 + n[1] * centre.y as f64 + n[2] * centre.z as f64
                    } else {
                        // Authored distance in the local frame the
                        // particle positions live in: shift it by the
                        // frame offset along the normal, or a
                        // worldspace system collides against a plane
                        // displaced by exactly the anchor.
                        distance as f64
                            + n[0] * center_offset.x as f64
                            + n[1] * center_offset.y as f64
                            + n[2] * center_offset.z as f64
                    };
                    let pos = vec3_to_arr(p.position);
                    let depth = pos[0] * n[0] + pos[1] * n[1] + pos[2] * n[2] - offset;
                    if depth < 0.0 && depth.is_finite() {
                        p.position = arr_to_vec3([
                            pos[0] - n[0] * depth,
                            pos[1] - n[1] * depth,
                            pos[2] - n[2] * depth,
                        ]);
                        collision_respond(p, n, behavior, bounce_factor, flags);
                    }
                }
            }
            Self::CollisionSphere {
                origin,
                radius,
                behavior,
                bounce_factor,
                flags,
                control_point,
            } => {
                let centre = if flags & 1 != 0 {
                    remap_point_at(cps, control_point, center_offset)
                } else {
                    // Authored origin in the particles' local frame:
                    // shift by the frame offset like the plane arm.
                    remap_point_at(&[origin], 0, center_offset)
                };
                let rel = [
                    p.position.x as f64 - centre.x as f64,
                    p.position.y as f64 - centre.y as f64,
                    p.position.z as f64 - centre.z as f64,
                ];
                let len = arr_len(rel);
                if len > 0.0 && len.is_finite() && len < radius as f64 {
                    let n = [rel[0] / len, rel[1] / len, rel[2] / len];
                    p.position = arr_to_vec3([
                        centre.x as f64 + n[0] * radius as f64,
                        centre.y as f64 + n[1] * radius as f64,
                        centre.z as f64 + n[2] * radius as f64,
                    ]);
                    collision_respond(p, n, behavior, bounce_factor, flags);
                }
            }
            Self::CollisionQuad {
                origin,
                plane,
                forward,
                size,
                behavior,
                bounce_factor,
                flags,
                control_point,
            } => {
                let normal_v = normalize_vec3_f64(plane);
                if normal_v != Vec3::ZERO {
                    let centre = if flags & 1 != 0 {
                        remap_point_at(cps, control_point, center_offset)
                    } else {
                        // Authored origin in the particles' local
                        // frame: shift by the frame offset (sphere arm).
                        remap_point_at(&[origin], 0, center_offset)
                    };
                    let n = vec3_to_arr(normal_v);
                    let f = vec3_to_arr(normalize_vec3_f64(forward));
                    let r = normalize_arr([
                        n[1] * f[2] - n[2] * f[1],
                        n[2] * f[0] - n[0] * f[2],
                        n[0] * f[1] - n[1] * f[0],
                    ]);
                    let up = normalize_arr([
                        r[1] * n[2] - r[2] * n[1],
                        r[2] * n[0] - r[0] * n[2],
                        r[0] * n[1] - r[1] * n[0],
                    ]);
                    let pos = vec3_to_arr(p.position);
                    let rel = [
                        pos[0] - centre.x as f64,
                        pos[1] - centre.y as f64,
                        pos[2] - centre.z as f64,
                    ];
                    let d = rel[0] * n[0] + rel[1] * n[1] + rel[2] * n[2];
                    // One-sided: only a particle that was in front of
                    // the quad (its spawn side — the tracked previous
                    // position proxy available here) and is now on or
                    // behind it collides.
                    let init = vec3_to_arr(p.initial_position);
                    let was = (init[0] - centre.x as f64) * n[0]
                        + (init[1] - centre.y as f64) * n[1]
                        + (init[2] - centre.z as f64) * n[2];
                    let along_r = rel[0] * r[0] + rel[1] * r[1] + rel[2] * r[2];
                    let along_up = rel[0] * up[0] + rel[1] * up[1] + rel[2] * up[2];
                    // Degenerate basis guard: a forward parallel to the
                    // normal (or a zero forward) makes the cross
                    // products vanish, and the zero axes read every
                    // particle as inside the quad strip. No basis, no
                    // collision.
                    if arr_len(r) > 0.0
                        && arr_len(up) > 0.0
                        && was > 0.0
                        && d <= 0.0
                        && along_r.abs() < size.x as f64 * 0.5
                        && along_up.abs() < size.y as f64 * 0.5
                    {
                        p.position = arr_to_vec3([
                            pos[0] - n[0] * 1.05 * d,
                            pos[1] - n[1] * 1.05 * d,
                            pos[2] - n[2] * 1.05 * d,
                        ]);
                        collision_respond(p, n, behavior, bounce_factor, flags);
                    }
                }
            }
            Self::InheritValueFromEvent { quantity, mode } => {
                if let Some(parent) = parent {
                    apply_inherit(p, parent, quantity, mode, false);
                }
            }
            // Handled by the early return in `apply_inner`.
            Self::Blended { .. } => unreachable!("blended operators return above"),
            Self::Other => {}
        }
    }
}

/// Shared collision response after a particle was put back outside
/// its collider along `normal` (unit, f64 lanes): bounce reflects the
/// normal velocity scaled by `bounce_factor`, slide removes it,
/// stop zeroes the velocity, delete kills the particle; flags bit 1
/// also zeroes angular velocity.
fn collision_respond(
    p: &mut SingleParticle,
    normal: [f64; 3],
    behavior: CollisionBehavior,
    bounce_factor: f32,
    flags: u32,
) {
    let vel = vec3_to_arr(p.velocity);
    let along = vel[0] * normal[0] + vel[1] * normal[1] + vel[2] * normal[2];
    match behavior {
        CollisionBehavior::Bounce => {
            // Reflect only when moving INTO the surface (along <= 0):
            // a particle already departing (position restored to the
            // surface from inside, velocity outward) reflected back
            // inward and trapped itself against the collider.
            if along <= 0.0 {
                let k = (1.0 + bounce_factor as f64) * along;
                p.velocity = arr_to_vec3([
                    vel[0] - normal[0] * k,
                    vel[1] - normal[1] * k,
                    vel[2] - normal[2] * k,
                ]);
            }
        }
        CollisionBehavior::Slide => {
            p.velocity = arr_to_vec3([
                vel[0] - normal[0] * along,
                vel[1] - normal[1] * along,
                vel[2] - normal[2] * along,
            ]);
        }
        CollisionBehavior::Stop => {
            p.velocity = Vec3::ZERO;
        }
        CollisionBehavior::Delete => {
            p.alive = false;
        }
    }
    if flags & 2 != 0 {
        p.angular_velocity = Vec3::ZERO;
    }
}

/// Lerps `p` back toward its pre-operator snapshot `before` by weight
/// `w` (the blending window): numeric fields mix in f64 and clamp
/// once; identity/lifetime fields and `alive` keep the snapshot's
/// values (a partial-strength operator does not kill yet).
fn blend_particle_into(p: &mut SingleParticle, before: &SingleParticle, w: f32) {
    let w = w.clamp(0.0, 1.0) as f64;
    let mix3 = |a: Vec3, b: Vec3| -> Vec3 {
        Vec3::new(
            clamp_f64_to_f32(a.x as f64 + (b.x as f64 - a.x as f64) * w),
            clamp_f64_to_f32(a.y as f64 + (b.y as f64 - a.y as f64) * w),
            clamp_f64_to_f32(a.z as f64 + (b.z as f64 - a.z as f64) * w),
        )
    };
    let mix = |a: f32, b: f32| clamp_f64_to_f32(a as f64 + (b as f64 - a as f64) * w);
    p.position = mix3(before.position, p.position);
    p.initial_position = mix3(before.initial_position, p.initial_position);
    p.velocity = mix3(before.velocity, p.velocity);
    p.rotation = mix3(before.rotation, p.rotation);
    p.angular_velocity = mix3(before.angular_velocity, p.angular_velocity);
    p.color = mix3(before.color, p.color);
    p.initial_color = mix3(before.initial_color, p.initial_color);
    p.alpha = mix(before.alpha, p.alpha);
    p.initial_alpha = mix(before.initial_alpha, p.initial_alpha);
    p.size = mix(before.size, p.size);
    p.initial_size = mix(before.initial_size, p.initial_size);
    p.oscillate_base_alpha = mix(before.oscillate_base_alpha, p.oscillate_base_alpha);
    p.oscillate_base_size = mix(before.oscillate_base_size, p.oscillate_base_size);
    // Lifetime is an identity field like `alive`: a partial-strength
    // operator must not shorten/lengthen (or kill via) it — restore
    // the snapshot's lifetime (the doc'd contract above).
    p.lifetime = before.lifetime;
    p.alive = before.alive;
}

pub fn parse_vec3_str(s: &str, default: Vec3) -> Vec3 {
    // Parse in f64 and saturate to the f32 range (like
    // `parse_vec3_json_saturating`): a huge-but-finite token (`1e300`)
    // parsed as f32 becomes infinity and was *dropped*, shifting every
    // later component into the wrong axis.
    // Overflow tokens (`1e999`, a digit string past f64 range) parse to
    // ±inf in f64: saturate them to ±f32::MAX instead of discarding the
    // token (which shifted every later component into the wrong axis).
    // Literal `inf`/`nan` tokens are not numeric overflow: they keep the
    // old drop behaviour.
    //
    // The scan is bounded: authored vec3 strings carry three numeric
    // tokens, so at most 64 tokens are examined (and oversized tokens
    // are skipped unparsed) — a crafted string of arbitrarily many
    // non-numeric tokens previously rescanned in full on every step /
    // spawn that reached this parse.
    const MAX_TOKENS_SCANNED: usize = 64;
    const MAX_TOKEN_LEN: usize = 128;
    let mut found: [Option<f32>; 3] = [None; 3];
    let mut nfound = 0usize;
    for (scanned, p) in s.split_whitespace().enumerate() {
        if nfound == 3 || scanned >= MAX_TOKENS_SCANNED {
            break;
        }
        if p.len() > MAX_TOKEN_LEN {
            continue;
        }
        let Ok(v) = p.parse::<f64>() else {
            continue;
        };
        if v.is_nan() {
            continue;
        }
        if v.is_infinite() {
            let t = p.trim_start_matches(['+', '-']);
            let numeric = t
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit() || c == '.');
            if !numeric {
                continue;
            }
        }
        found[nfound] = Some(clamp_f64_to_f32(v));
        nfound += 1;
    }
    match found {
        [Some(x), Some(y), Some(z)] => Vec3::new(x, y, z),
        [Some(x), Some(y), None] => Vec3::new(x, y, 0.0),
        [Some(x), None, None] => Vec3::splat(x),
        _ => default,
    }
}

fn parse_vec3_json(val: Option<&Value>, default: Vec3) -> Vec3 {
    // Top-level wrapped spelling (`{"value": "1 2 3"}` /
    // `{"value": [1, 2, 3]}`): unwrap before matching, like the
    // array-element path below — including the multi-key failure
    // unwrap (`{"value": [1,2,3], "extra": …}`), since a vec3 field
    // position cannot be satisfied by the raw wrapper object.
    let val = val.map(crate::scene_assets::scalar_unwrapped);
    match val {
        Some(Value::String(s)) => parse_vec3_str(s, default),
        Some(Value::Array(items)) => parse_vec3_json_array(items, default),
        Some(Value::Number(n) | Value::BigNumber(n, _)) => {
            // Saturate like the `*_saturating` arm below: a huge numeric
            // component clamps to the signed f32 bound instead of dropping
            // the whole vector to the default.
            Vec3::splat(clamp_f64_to_f32(*n))
        }
        _ => default,
    }
}

/// Array spelling (`[1, 2, 3]`, numeric-string elements, `{value}`
/// elements) of a vec3 field: tokens are rendered in order and fed
/// through [`parse_vec3_str`], so component handling (saturating
/// overflow, dropped non-numeric tokens shifting later components,
/// 1-token splat, 2-token zero-fill) matches the string spelling
/// exactly. BigNumber values exponent-render like `Number` (their
/// lexemes can be hundreds of digits — past the string parser's
/// token-length cap, they were skipped unparsed and shifted every
/// later component); the f64 value is always finite (the JSON
/// parser rejects overflow), so the token saturates identically.
fn parse_vec3_json_array(items: &[Value], default: Vec3) -> Vec3 {
    // Bounded collection: `parse_vec3_str` examines at most its first
    // 64 scanned tokens (and skips tokens over 128 chars unparsed), so
    // collecting past that window — or joining an unbounded crafted
    // array/string into one giant token string — can never change the
    // result. `scanned` counts every token encountered (pushed or
    // skipped-oversized) so the 64-token window matches the string
    // parser's exactly; collection stops the moment it fills.
    const MAX_SCANNED_TOKENS: usize = 64;
    const MAX_TOKEN_LEN: usize = 128;
    fn collect(v: &Value, depth: usize, out: &mut Vec<String>, scanned: &mut usize) {
        if depth > 4 || *scanned >= MAX_SCANNED_TOKENS {
            return;
        }
        match crate::scene_assets::scalar_unwrapped(v) {
            // Exponent rendering: the plain `Display` form of a large
            // magnitude (`1e200`) is a 200-digit token that the string
            // parser's token-length cap then skips unparsed, shifting
            // every later component into the wrong axis. `{:e}` keeps
            // the token short (and saturates exactly like the string
            // spelling) at every magnitude.
            Value::Number(n) => {
                *scanned += 1;
                out.push(format!("{n:e}"));
            }
            Value::BigNumber(n, _) => {
                *scanned += 1;
                out.push(format!("{n:e}"));
            }
            Value::String(s) => {
                for tok in s.split_whitespace() {
                    if *scanned >= MAX_SCANNED_TOKENS {
                        break;
                    }
                    *scanned += 1;
                    if tok.len() <= MAX_TOKEN_LEN {
                        out.push(tok.to_string());
                    }
                }
            }
            Value::Array(inner) => {
                for item in inner {
                    if *scanned >= MAX_SCANNED_TOKENS {
                        break;
                    }
                    collect(item, depth + 1, out, scanned);
                }
            }
            _ => {}
        }
    }
    let mut tokens = Vec::new();
    let mut scanned = 0usize;
    for item in items {
        if scanned >= MAX_SCANNED_TOKENS {
            break;
        }
        collect(item, 0, &mut tokens, &mut scanned);
    }
    parse_vec3_str(&tokens.join(" "), default)
}

/// Like [`parse_vec3_json`], but components saturate to the f32 range
/// (parsed in f64, then clamped) instead of rejecting out-of-f32-range
/// values to the default — the boxrandom counterpart of the sphere path's
/// `as_f64` distances.
fn parse_vec3_json_saturating(val: Option<&Value>, default: Vec3) -> Vec3 {
    // Top-level wrapped spelling, like `parse_vec3_json` (multi-key
    // failure unwrap included).
    let val = val.map(crate::scene_assets::scalar_unwrapped);
    match val {
        // Delegate to the string parser so literal `inf`/`nan` tokens
        // drop (shifting later components) exactly as there, while
        // numeric overflow tokens saturate — the inline copy kept
        // literal-inf components as ±f32::MAX and NaN as 0 in-slot.
        Some(Value::String(s)) => parse_vec3_str(s, default),
        Some(Value::Array(items)) => parse_vec3_json_array(items, default),
        Some(Value::Number(n) | Value::BigNumber(n, _)) => Vec3::splat(clamp_f64_to_f32(*n)),
        _ => default,
    }
}

/// Unit-normalises `v` in f64 (zero/non-finite length -> zero vector):
/// f32 `normalize_or_zero` underflows tiny axes (length² = 0) and
/// overflows huge ones (length = inf), silently dropping the direction.
fn normalize_vec3_f64(v: Vec3) -> Vec3 {
    let len = ((v.x as f64).powi(2) + (v.y as f64).powi(2) + (v.z as f64).powi(2)).sqrt();
    if len > 0.0 && len.is_finite() {
        Vec3::new(
            (v.x as f64 / len) as f32,
            (v.y as f64 / len) as f32,
            (v.z as f64 / len) as f32,
        )
    } else {
        Vec3::ZERO
    }
}

/// Saturating f64 -> f32 conversion (NaN -> 0).
fn clamp_f64_to_f32(v: f64) -> f32 {
    if v.is_nan() {
        0.0
    } else {
        v.clamp(f32::MIN as f64, f32::MAX as f64) as f32
    }
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    // Computed in f64: `(b - a) * t` in f32 overflows for opposite-huge endpoints
    // even when the interpolated result is perfectly representable. The result is
    // clamped between the endpoints (for finite inputs).
    let v = a as f64 + (b as f64 - a as f64) * t as f64;
    if a.is_finite() && b.is_finite() && t.is_finite() {
        let (lo, hi) = if a <= b {
            (a as f64, b as f64)
        } else {
            (b as f64, a as f64)
        };
        clamp_f64_to_f32(v.clamp(lo, hi))
    } else {
        clamp_f64_to_f32(v)
    }
}

/// A stable value in 0..1 from a particle's `noise_seed` and a per-use key.
/// `time_scale * time` reduced by a whole number of periods of every trig term it feeds
/// (`t` and `1.3 t` are both periodic in `20 pi`), so the noise keeps its precision after days.
fn wrap_turbulence_time(time_scale: f32, time: f64) -> f32 {
    const PERIOD: f64 = 20.0 * std::f64::consts::PI;
    let v = time_scale as f64 * time;
    if !v.is_finite() {
        return 0.0;
    }
    // Short runs keep the exact original value.
    if v.abs() < PERIOD {
        return v as f32;
    }
    v.rem_euclid(PERIOD) as f32
}

/// Oscillate-alpha/size multiplier at `age`: per-particle frequency
/// and phase drawn (deterministically from the particle seed, like
/// [`Operator::OscillatePosition`]) inside the configured ranges, the
/// cosine mapped to `0..=1` and mixed between the scale bounds — the
/// WE curve (a frequency of `6.28` is one full cycle per second, the
/// argument is the angular frequency). The argument is reduced modulo
/// `2π` in f64 so huge frequencies/ages stay finite.
fn oscillate_multiplier(
    noise_seed: f32,
    age: f64,
    frequency: (f32, f32),
    scale: (f32, f32),
    phase: (f32, f32),
    key: f32,
) -> f64 {
    let w = lerp(frequency.0, frequency.1, seeded(noise_seed, key)) as f64;
    let ph = lerp(phase.0, phase.1, seeded(noise_seed, key + 3.0)) as f64;
    let arg = w * age + ph;
    let cos_val = if arg.is_finite() {
        (arg.rem_euclid(2.0 * std::f64::consts::PI).cos() + 1.0) * 0.5
    } else {
        0.5
    };
    lerp(scale.0, scale.1, cos_val as f32) as f64
}

fn seeded(seed: f32, key: f32) -> f32 {
    ((seed * 12.9898 + key * 78.233).sin() * 43_758.547)
        .fract()
        .abs()
}

#[cfg(test)]
mod override_tests {
    use super::*;

    fn system() -> ParticleSystemInstance {
        let spec = ParticleFile::from_json_str(
            r#"{ "maxcount": 100, "emitter": [ { "name": "boxrandom", "rate": 100,
                 "distancemax": "10 10 0" } ],
                 "initializer": [ { "name": "sizerandom", "min": 10, "max": 10 },
                                  { "name": "alpharandom", "min": 1, "max": 1 } ] }"#,
        )
        .unwrap();
        ParticleSystemInstance::new(spec)
    }

    #[test]
    fn operator_and_initializer_lists_are_capped() {
        let ops: Vec<String> = (0..300)
            .map(|_| r#"{"name":"movement"}"#.to_string())
            .collect();
        let inits: Vec<String> = (0..300)
            .map(|_| r#"{"name":"sizerandom","min":10,"max":10}"#.to_string())
            .collect();
        let spec = ParticleFile::from_json_str(&format!(
            r#"{{"maxcount":10,"operator":[{}],"initializer":[{}]}}"#,
            ops.join(","),
            inits.join(",")
        ))
        .unwrap();
        assert_eq!(spec.operator.len(), MAX_PARTICLE_OPERATORS);
        assert_eq!(spec.initializer.len(), MAX_PARTICLE_INITIALIZERS);
        assert_eq!(spec.operators().len(), MAX_PARTICLE_OPERATORS);
    }

    #[test]
    fn instance_overrides_scale_count_size_alpha_and_color() {
        let mut base = system();
        base.step(1.0, Vec3::ZERO);
        assert_eq!(base.particles.len(), 100);

        let mut ov = system();
        ov.set_overrides(ParticleOverrides {
            count: 0.5,
            size: 2.0,
            alpha: 0.5,
            color: Vec3::new(1.0, 0.0, 0.0),
            ..ParticleOverrides::default()
        });
        ov.step(1.0, Vec3::ZERO);
        assert_eq!(ov.particles.len(), 50);
        let p = &ov.particles[0];
        assert_eq!((p.size, p.alpha), (20.0, 0.5));
        assert_eq!(p.color, Vec3::new(1.0, 0.0, 0.0));

        let mut slow = system();
        slow.set_overrides(ParticleOverrides {
            rate: 0.1,
            ..ParticleOverrides::default()
        });
        slow.step(1.0, Vec3::ZERO);
        assert_eq!(slow.particles.len(), 10);
    }
    #[test]
    fn nan_dt_and_cursor_do_not_poison_the_system() {
        let mut sys = system();
        sys.step(f32::NAN, Vec3::splat(f32::INFINITY));
        assert_eq!(sys.elapsed_time, 0.0);
        assert!(sys.particles.is_empty());
        sys.step(0.1, Vec3::splat(f32::NAN));
        assert!(!sys.particles.is_empty(), "system still works afterwards");
        assert!(sys
            .particles
            .iter()
            .all(|p| p.position.is_finite() && p.color.is_finite()));
        assert_eq!(
            parse_vec3_str("inf 1 2", Vec3::ZERO),
            Vec3::new(1.0, 2.0, 0.0)
        );
    }

    #[test]
    fn non_finite_overrides_fall_back_to_one() {
        let mut sys = system();
        sys.set_overrides(ParticleOverrides {
            size: f32::NAN,
            alpha: f32::INFINITY,
            color: Vec3::new(f32::NAN, 0.0, 1.0),
            ..ParticleOverrides::default()
        });
        assert_eq!(sys.overrides.size, 1.0);
        assert_eq!(sys.overrides.alpha, 1.0);
        assert_eq!(sys.overrides.color, Vec3::new(1.0, 0.0, 1.0));
        sys.step(0.1, Vec3::ZERO);
        assert!(sys
            .particles
            .iter()
            .all(|p| p.size.is_finite() && p.color.is_finite()));
    }

    fn particle() -> SingleParticle {
        SingleParticle {
            position: Vec3::ZERO,
            initial_position: Vec3::ZERO,
            velocity: Vec3::ZERO,
            rotation: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            color: Vec3::ONE,
            initial_color: Vec3::ONE,
            alpha: 1.0,
            initial_alpha: 1.0,
            size: 10.0,
            initial_size: 10.0,
            oscillate_base_alpha: 1.0,
            oscillate_base_size: 10.0,
            age: 0.0,
            lifetime: 1.0,
            noise_seed: 0.0,
            alive: true,
            id: 1,
        }
    }

    fn compile(json: &str) -> Operator {
        Operator::compile(&Value::parse(json).unwrap())
    }

    #[test]
    fn death_events_anchor_add_saturates_in_f64() {
        let mut sys = system();
        sys.worldspace = false;
        sys.anchor = Vec3::new(3e38, 0.0, 0.0);
        sys.particles.clear();
        let mut p = particle();
        p.position = Vec3::new(3e38, 0.0, 0.0);
        p.lifetime = 0.05;
        sys.particles.push(p);
        // `step_self` directly: `step` would clear `death_events` in
        // `step_children` (no child groups consume them in this system).
        sys.step_self(0.1, Vec3::ZERO);
        assert_eq!(sys.death_events.len(), 1);
        assert!(
            sys.death_events[0].is_finite() && sys.death_events[0].x == f32::MAX,
            "{:?}",
            sys.death_events[0]
        );
    }

    #[test]
    fn operators_compile_with_wallpaper_engine_defaults() {
        assert_eq!(
            compile(r#"{"name":"alphafade"}"#),
            Operator::AlphaFade {
                fade_in: 0.5,
                fade_out: 0.5
            }
        );
        assert_eq!(
            compile(r#"{"name":"movement","gravity":"0 -100 0","drag":2}"#),
            Operator::Movement {
                gravity: Vec3::new(0.0, -100.0, 0.0),
                drag: 2.0
            }
        );
        assert_eq!(compile(r#"{"name":"nope"}"#), Operator::Other);
        assert_eq!(compile(r#"{}"#), Operator::Other);
    }

    #[test]
    fn round49_cap_velocity_blend_and_remap() {
        let cps = [Vec3::ZERO; 8];
        let mut p = particle();
        p.velocity = Vec3::new(100.0, 0.0, 0.0);
        let cap = compile(r#"{"name":"capvelocity","maxspeed":10}"#);
        cap.apply(&mut p, 0.1, 0.5, 0.0, &cps);
        assert!((p.velocity.x - 10.0).abs() < 1e-5, "{:?}", p.velocity);
        // Blending window: at life_frac 0.25 of a 0..0.5 fade-in the
        // capped result (10) is lerped halfway from the uncapped
        // velocity (100) -> 55.
        let mut p = particle();
        p.velocity = Vec3::new(100.0, 0.0, 0.0);
        let blended =
            compile(r#"{"name":"capvelocity","maxspeed":10,"blendinstart":0,"blendinend":0.5}"#);
        blended.apply(&mut p, 0.1, 0.25, 0.0, &cps);
        assert!((p.velocity.x - 55.0).abs() < 1e-4, "{:?}", p.velocity);
        // Past the fade-in the cap is at full strength; before it, inert.
        let mut p = particle();
        p.velocity = Vec3::new(100.0, 0.0, 0.0);
        blended.apply(&mut p, 0.1, 0.0, 0.0, &cps);
        assert!((p.velocity.x - 100.0).abs() < 1e-5, "{:?}", p.velocity);
        // Remap: lifetimefraction 0.5 mapped 0..1 -> 10..20 assigns size 15.
        let mut p = particle();
        let remap = compile(
            r#"{"name":"remapvalue","input":"lifetimefraction","output":"size","operation":"remap","inputrangemin":0,"inputrangemax":1,"outputrangemin":10,"outputrangemax":20,"flags":1}"#,
        );
        remap.apply(&mut p, 0.0, 0.5, 0.0, &cps);
        assert!((p.size - 15.0).abs() < 1e-5, "{:?}", p.size);
    }

    #[test]
    fn round49_maintain_reduce_and_collision_operators() {
        let cps = [Vec3::ZERO; 8];
        // Maintain distance: pulled exactly onto the 10-unit shell.
        let mut p = particle();
        p.position = Vec3::new(100.0, 0.0, 0.0);
        let maintain =
            compile(r#"{"name":"maintaindistancetocontrolpoint","controlpoint":0,"distance":10}"#);
        maintain.apply(&mut p, 0.1, 0.5, 0.0, &cps);
        assert!(
            (p.position.length() - 10.0).abs() < 1e-4,
            "{:?}",
            p.position
        );
        // Between points: projected onto the segment.
        let mut cps2 = [Vec3::ZERO; 8];
        cps2[1] = Vec3::new(100.0, 0.0, 0.0);
        let mut p = particle();
        p.position = Vec3::new(40.0, 30.0, 0.0);
        let between = compile(
            r#"{"name":"maintaindistancebetweencontrolpoints","controlpointstart":0,"controlpointend":1}"#,
        );
        between.apply(&mut p, 0.1, 0.5, 0.0, &cps2);
        assert!(
            (p.position - Vec3::new(40.0, 0.0, 0.0)).length() < 1e-4,
            "{:?}",
            p.position
        );
        // Reduce movement near the centre: full inward reduction at dt.
        let mut p = particle();
        p.position = Vec3::new(10.0, 0.0, 0.0);
        p.velocity = Vec3::new(100.0, 0.0, 0.0);
        let reduce = compile(
            r#"{"name":"reducemovementnearcontrolpoint","controlpoint":0,"distanceinner":100,"distanceouter":350,"reductioninner":100,"reductionouter":0}"#,
        );
        reduce.apply(&mut p, 0.005, 0.5, 0.0, &cps);
        assert!((p.velocity.x - 50.0).abs() < 1e-4, "{:?}", p.velocity);
        // Collision plane bounce: pushed to y=0, vy reflected scaled.
        let mut p = particle();
        p.position = Vec3::new(0.0, -10.0, 0.0);
        p.velocity = Vec3::new(3.0, -4.0, 0.0);
        let plane = compile(
            r#"{"name":"collisionplane","plane":"0 1 0","distance":0,"collisionbehavior":"bounce","bouncefactor":0.5}"#,
        );
        plane.apply(&mut p, 0.1, 0.5, 0.0, &cps);
        assert!((p.position.y - 0.0).abs() < 1e-5, "{:?}", p.position);
        assert!((p.velocity.y - 2.0).abs() < 1e-5, "{:?}", p.velocity);
        assert!((p.velocity.x - 3.0).abs() < 1e-5, "{:?}", p.velocity);
        // Collision quad: crossed from the front, pushed out by 1.05*depth.
        let mut p = particle();
        p.initial_position = Vec3::new(0.0, 10.0, 0.0);
        p.position = Vec3::new(0.0, -5.0, 0.0);
        p.velocity = Vec3::new(0.0, -4.0, 0.0);
        let quad = compile(
            r#"{"name":"collisionquad","origin":"0 0 0","plane":"0 1 0","forward":"0 0 1","size":"200 200 0","collisionbehavior":"slide"}"#,
        );
        quad.apply(&mut p, 0.1, 0.5, 0.0, &cps);
        assert!((p.position.y - 0.25).abs() < 1e-4, "{:?}", p.position);
        assert!((p.velocity.y - 0.0).abs() < 1e-5, "{:?}", p.velocity);
    }

    #[test]
    fn round49_hsv_and_colorlist_initializers() {
        let mk = |init: &str| -> ParticleSystemInstance {
            let spec = ParticleFile::from_json_str(&format!(
                r#"{{"maxcount":10,"emitter":[{{"name":"sphererandom","rate":0,"instantaneous":1,"distancemax":0}}],"initializer":[{init}]}}"#
            ))
            .unwrap();
            let mut sys = ParticleSystemInstance::new_unwarmed(std::sync::Arc::new(spec));
            sys.step(0.01, Vec3::ZERO);
            sys
        };
        let hsv = mk(
            r#"{"name":"hsvcolorrandom","huemin":0,"huemax":0,"huesteps":1,"saturationmin":1,"saturationmax":1,"valuemin":1,"valuemax":1}"#,
        );
        assert_eq!(hsv.particles.len(), 1);
        let c = hsv.particles[0].color;
        assert!((c - Vec3::new(1.0, 0.0, 0.0)).length() < 1e-4, "{c:?}");
        let list = mk(r#"{"name":"colorlist","colors":"0 1 0"}"#);
        assert_eq!(list.particles.len(), 1);
        let c = list.particles[0].color;
        assert!((c - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-4, "{c:?}");
    }

    #[test]
    fn compiled_operators_move_and_fade_a_particle() {
        let cps = [Vec3::ZERO; 8];
        let mut p = particle();
        let gravity = compile(r#"{"name":"movement","gravity":"0 -10 0"}"#);
        gravity.apply(&mut p, 0.5, 0.0, 0.0, &cps);
        assert_eq!(p.velocity, Vec3::new(0.0, -5.0, 0.0));
        assert_eq!(p.position, Vec3::new(0.0, -2.5, 0.0));

        let fade = compile(r#"{"name":"alphafade","fadeintime":0.5,"fadeouttime":0.5}"#);
        fade.apply(&mut p, 0.0, 0.25, 0.0, &cps);
        assert!((p.alpha - 0.5).abs() < 1e-6);
        fade.apply(&mut p, 0.0, 0.75, 0.0, &cps);
        assert!((p.alpha - 0.5).abs() < 1e-6);

        let size = compile(r#"{"name":"sizechange","startvalue":1,"endvalue":0}"#);
        size.apply(&mut p, 0.0, 0.5, 0.0, &cps);
        assert!((p.size - 5.0).abs() < 1e-6);
    }

    #[test]
    fn round8_operator_overflow_cases_stay_finite() {
        let cps = [Vec3::ZERO; 8];
        // Vortex axis: huge and tiny axes normalise in f64 (f32 length
        // overflowed/underflowed to a zero axis).
        for (axis_json, expected) in [
            (
                r#"{"name":"vortex","axis":"3e38 3e38 0"}"#,
                Vec3::new(
                    std::f32::consts::FRAC_1_SQRT_2,
                    std::f32::consts::FRAC_1_SQRT_2,
                    0.0,
                ),
            ),
            (r#"{"name":"vortex","axis":"1e-30 0 0"}"#, Vec3::X),
        ] {
            let Operator::Vortex { axis, .. } = compile(axis_json) else {
                panic!("vortex expected");
            };
            assert!(
                axis.is_finite() && (axis - expected).length() < 1e-5,
                "{axis:?}"
            );
        }
        // Oscillate: scale*freq overflow must saturate, not NaN the position.
        let mut p = particle();
        let osc = compile(
            r#"{"name":"oscillateposition","frequencymin":3e38,"frequencymax":3e38,"scalemin":3e38,"scalemax":3e38,"phasemin":0,"phasemax":0}"#,
        );
        osc.apply(&mut p, 0.001, 0.0, 0.0, &cps);
        assert!(p.position.is_finite(), "{:?}", p.position);
        // Attract across opposite-huge positions: f64 separation keeps the
        // direction (f32 subtraction overflowed to inf, dist inf, NaN force).
        let mut p = particle();
        p.position = Vec3::new(-3e38, 0.0, 0.0);
        let mut cps = [Vec3::ZERO; 8];
        cps[0] = Vec3::new(3e38, 0.0, 0.0);
        let attract = Operator::ControlPointAttract {
            control_point: 0,
            origin: Vec3::ZERO,
            scale: 100.0,
            threshold: f32::INFINITY,
            flags: 0,
            delete_threshold: 15.0,
        };
        attract.apply(&mut p, 0.01, 0.0, 0.0, &cps);
        assert!(
            p.velocity.is_finite() && p.velocity.x > 0.0,
            "{:?}",
            p.velocity
        );
    }

    #[test]
    fn operators_are_compiled_once_per_file() {
        let file = ParticleFile::from_json_str(
            r#"{"maxcount":1,"operator":[{"name":"movement"},{"name":"alphafade"}]}"#,
        )
        .unwrap();
        let a = file.operators();
        let b = file.operators();
        assert_eq!(a.len(), 2);
        assert!(std::sync::Arc::ptr_eq(&a, &b));
    }
}

#[cfg(test)]
mod round13_tests {
    use super::*;

    fn system(json: &str) -> ParticleSystemInstance {
        ParticleSystemInstance::new_unwarmed(std::sync::Arc::new(
            ParticleFile::from_json_str(json).unwrap(),
        ))
    }

    #[test]
    fn emit_debt_is_clamped_and_instantaneous_survives_a_late_first_step() {
        let mut sys = system(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":1000000000,"instantaneous":5}]}"#,
        );
        sys.step(10.0, Vec3::ZERO);
        assert!(sys.particles.len() <= 10);
        assert!(
            sys.emit_accumulators[0] <= 10.0,
            "accumulator debt must stay clamped: {}",
            sys.emit_accumulators[0]
        );

        let mut late = system(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":5}]}"#,
        );
        late.emit_until = Some(0.001);
        late.step(1.0, Vec3::ZERO);
        assert!(!late.emitting);
        // The step crosses `emit_until`: emission runs up to the deadline within
        // the step (partial dt), so the instantaneous burst fires now instead of
        // being discarded with the crossing step.
        assert!(
            late.spawned_instantaneous,
            "crossing step must spend the burst, not discard it"
        );
        assert_eq!(late.particles.len(), 5);
        late.emit_until = None;
        late.emitting = true;
        late.step(0.016, Vec3::ZERO);
        assert_eq!(late.particles.len(), 5);
    }

    #[test]
    fn round15_added_emitter_instantaneous_burst_is_resized_and_gates_flag() {
        // Spec swap adds a second emitter with an instantaneous burst:
        // its remaining burst is initialised from the new emitter (not
        // dropped as 0), and the aggregate flag must not be set while
        // that burst is still unspent (maxcount caps the spend here).
        let mut sys =
            system(r#"{"maxcount":3,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":0}]}"#);
        sys.step(0.016, Vec3::ZERO);
        assert!(!sys.spawned_instantaneous);
        sys.spec = std::sync::Arc::new(
            ParticleFile::from_json_str(
                r#"{"maxcount":3,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":0},{"name":"boxrandom","rate":0,"instantaneous":5}]}"#,
            )
            .unwrap(),
        );
        sys.step(0.016, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 3);
        assert!(
            !sys.spawned_instantaneous,
            "added emitter still has unspent burst"
        );
        assert_eq!(sys.instantaneous_remaining, vec![0, 2]);
    }

    #[test]
    fn f64_clock_does_not_quantise_small_steps_and_ranges_stay_finite() {
        let mut sys = system(r#"{"maxcount":10,"emitter":[]}"#);
        sys.elapsed_time_f64 = 16_777_216.0; // 2^24: f32 spacing here is 2
        for _ in 0..4 {
            sys.step(0.5, Vec3::ZERO);
        }
        assert_eq!(sys.elapsed_time_f64, 16_777_218.0);
        assert!(sys.rand_range(f32::INFINITY, f32::INFINITY).is_finite());
        assert!(sys.rand_range(-1e38, 1e38).is_finite());
        assert!(sys.rand_range(0.0, f32::INFINITY).is_finite());
        assert!(sys.rand_range(f32::NAN, f32::NAN).is_finite());
    }

    #[test]
    fn turbulence_time_wraps_without_changing_the_phase() {
        let period = 20.0 * std::f32::consts::PI;
        let small = wrap_turbulence_time(1.5, 3.0);
        assert!((small - 4.5).abs() < 1e-4);
        let big = wrap_turbulence_time(1.5, 1.0e6);
        assert!((0.0..period).contains(&big));
        assert_eq!(wrap_turbulence_time(0.0, 5.0), 0.0);
        assert_eq!(wrap_turbulence_time(-1.5, 3.0), -4.5);
        assert_eq!(wrap_turbulence_time(1.0, f64::NAN), 0.0);
    }

    #[test]
    fn vec3_str_parser_saturates_huge_finite_tokens_without_shifting() {
        // `1e300` parsed as f32 is infinity and used to be dropped, shifting
        // `2`/`3` into the x/y axes; it saturates to the f32 max instead.
        assert_eq!(
            parse_vec3_str("1e300 2 3", Vec3::ZERO),
            Vec3::new(f32::MAX, 2.0, 3.0)
        );
        assert_eq!(
            parse_vec3_str("-1e300 2 3", Vec3::ZERO),
            Vec3::new(f32::MIN, 2.0, 3.0)
        );
    }

    #[test]
    fn emission_product_overflowing_f32_still_spawns_to_cap() {
        // rate * override in f32 overflows to infinity (dropped: zero
        // spawns); in f64 it saturates at the particle cap.
        let mut sys = system(r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":3e38}]}"#);
        sys.overrides.rate = 3e38;
        sys.step(0.016, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 10);
        assert!(sys.emit_accumulators[0].is_finite() && sys.emit_accumulators[0] <= 10.0);
    }

    #[test]
    fn round12_json_numbers_saturate_and_age_accumulates_in_f64() {
        // Overflow saturates to the signed f32 bound instead of the default.
        let spec =
            ParticleEmitterSpec::from_json(&Value::parse(r#"{"name":"e","rate":1e300}"#).unwrap())
                .unwrap();
        assert_eq!(spec.rate, f32::MAX);
        let spec =
            ParticleEmitterSpec::from_json(&Value::parse(r#"{"name":"e","rate":-1e300}"#).unwrap())
                .unwrap();
        assert_eq!(spec.rate, f32::MIN);
        let op = Operator::compile(&Value::parse(r#"{"name":"movement","drag":1e300}"#).unwrap());
        assert!(matches!(op, Operator::Movement { drag, .. } if drag == f32::MAX));
        assert_eq!(
            parse_vec3_json(Some(&Value::parse("1e300").unwrap()), Vec3::ZERO),
            Vec3::splat(f32::MAX)
        );
        assert_eq!(
            parse_vec3_json(Some(&Value::parse("-1e300").unwrap()), Vec3::ZERO),
            Vec3::splat(f32::MIN)
        );
        // f64 direction normalisation keeps tiny axes (f32 length² underflows).
        assert_eq!(
            normalize_vec3_f64(Vec3::new(1e-30, 0.0, 0.0)),
            Vec3::new(1.0, 0.0, 0.0)
        );
        // Age accumulates in f64 past the f32 stall point (2^24, spacing 2):
        // small dt steps still advance and the particle stays alive under a
        // huge lifetime.
        let mut sys = system(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":1}]}"#,
        );
        sys.step(0.016, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 1);
        sys.particles[0].age = 16_777_216.0;
        sys.particles[0].lifetime = 1e8;
        for _ in 0..4 {
            sys.step(0.5, Vec3::ZERO);
        }
        assert_eq!(sys.particles.len(), 1);
        assert_eq!(sys.particles[0].age, 16_777_218.0);
    }

    #[test]
    fn round47_vec3_array_exponent_render_and_limitbehavior_canonical() {
        // Array numbers render in exponent form: `1e200` stays a short
        // token that saturates in-slot instead of a 200-digit token
        // the string parser's length cap skips (shifting components).
        assert_eq!(
            parse_vec3_json(Some(&Value::parse("[1e200, 2, 3]").unwrap()), Vec3::ZERO),
            Vec3::new(f32::MAX, 2.0, 3.0)
        );
        assert_eq!(
            parse_vec3_json(Some(&Value::parse("[1e-200, 2, 3]").unwrap()), Vec3::ZERO),
            Vec3::new(0.0, 2.0, 3.0)
        );
        // `limitbehavior` matches canonically (trim + case fold).
        for value in [r#""mirror""#, r#"" Mirror ""#, r#""MIRROR""#] {
            let init = Value::parse(&format!(
                r#"{{"name":"mapsequencearoundcontrolpoint","limitbehavior":{value}}}"#
            ))
            .unwrap();
            assert!(
                matches!(
                    CompiledInitializer::compile(&init),
                    CompiledInitializer::MapSequenceAround { mirror: true, .. }
                ),
                "{value}"
            );
        }
        let init =
            Value::parse(r#"{"name":"mapsequencearoundcontrolpoint","limitbehavior":"loop"}"#)
                .unwrap();
        assert!(
            matches!(
                CompiledInitializer::compile(&init),
                CompiledInitializer::MapSequenceAround { mirror: false, .. }
            ),
            "non-mirror behavior stays non-mirror"
        );
        // Round-48: a BigNumber lexeme (200-digit integer) exponent-
        // renders like Number instead of exceeding the token cap.
        let big = format!("[{}, 2, 3]", "1".to_string() + &"0".repeat(200));
        assert_eq!(
            parse_vec3_json(Some(&Value::parse(&big).unwrap()), Vec3::ZERO),
            Vec3::new(f32::MAX, 2.0, 3.0)
        );
        // Round-48: top-level wrapped vec3 unwraps its `value`.
        assert_eq!(
            parse_vec3_json(
                Some(&Value::parse(r#"{"value": "1 2 3"}"#).unwrap()),
                Vec3::ZERO
            ),
            Vec3::new(1.0, 2.0, 3.0)
        );
        assert_eq!(
            parse_vec3_json(
                Some(&Value::parse(r#"{"value": [4, 5, 6]}"#).unwrap()),
                Vec3::ZERO
            ),
            Vec3::new(4.0, 5.0, 6.0)
        );
        assert_eq!(
            parse_vec3_json_saturating(
                Some(&Value::parse(r#"{"value": "7 8 9"}"#).unwrap()),
                Vec3::ZERO
            ),
            Vec3::new(7.0, 8.0, 9.0)
        );
    }

    #[test]
    fn round14_json_saturating_drops_literal_inf_nan_and_resize_recovers() {
        // Literal inf/nan tokens drop exactly like the string parser
        // (later components shift left); numeric overflow saturates.
        let v = Value::parse(r#""inf 2 3""#).unwrap();
        assert_eq!(
            parse_vec3_json_saturating(Some(&v), Vec3::ZERO),
            Vec3::new(2.0, 3.0, 0.0)
        );
        let v = Value::parse(r#""NaN 2 3""#).unwrap();
        assert_eq!(
            parse_vec3_json_saturating(Some(&v), Vec3::ZERO),
            Vec3::new(2.0, 3.0, 0.0)
        );
        let v = Value::parse(r#""1e999 2 3""#).unwrap();
        assert_eq!(
            parse_vec3_json_saturating(Some(&v), Vec3::ZERO),
            Vec3::new(f32::MAX, 2.0, 3.0)
        );
        // A truncated emit_accumulators vec (spec swap / external edit)
        // resizes back to the emitter count instead of panicking.
        let mut sys = system(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":1000,"instantaneous":0}]}"#,
        );
        sys.emit_accumulators.clear();
        sys.step(0.016, Vec3::ZERO);
        assert_eq!(sys.emit_accumulators.len(), 1);
        assert!(sys.emit_accumulators[0].is_finite());
    }

    #[test]
    fn round16_boxrandom_distancemin_exclusion_and_prewarm_remainder() {
        let mut sys = system(
            r#"{"maxcount":200,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":200,"distancemin":"50 50 50","distancemax":"100 100 100"}]}"#,
        );
        sys.step(0.016, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 200);
        assert!(
            sys.particles.iter().all(|p| {
                !(p.position.x.abs() < 50.0
                    && p.position.y.abs() < 50.0
                    && p.position.z.abs() < 50.0)
            }),
            "inner box must stay empty"
        );
        // Remainder step: 0.09s warm-up at the 0.05 floor simulates
        // exactly 0.09 (one full chunk + a 0.04 remainder), not 0.10.
        let sys = ParticleSystemInstance::new(
            ParticleFile::from_json_str(
                r#"{"maxcount":10,"starttime":0.09,"emitter":[{"name":"boxrandom","rate":1000}]}"#,
            )
            .unwrap(),
        );
        assert!(
            (sys.elapsed_time_f64 - 0.09).abs() < 1e-4,
            "elapsed {}",
            sys.elapsed_time_f64
        );
    }

    #[test]
    fn round16_spec_swap_reconciles_derived_state() {
        let mut sys = system(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":1}]}"#,
        );
        sys.step(0.016, Vec3::ZERO);
        assert!(sys.spawned_instantaneous);
        assert!(!sys.worldspace);
        sys.spec = std::sync::Arc::new(
            ParticleFile::from_json_str(
                r#"{"maxcount":10,"flags":1,"controlpoint":[{"id":0,"offset":"7 8 9"}],
                    "emitter":[{"name":"boxrandom","rate":0,"instantaneous":5}],
                    "children":[{"name":"c/x.json","type":"static"}]}"#,
            )
            .unwrap(),
        );
        sys.step(0.016, Vec3::ZERO);
        assert!(sys.worldspace, "flags bit 0 reconciled from swapped spec");
        assert_eq!(sys.control_points[0], Vec3::new(7.0, 8.0, 9.0));
        assert_eq!(sys.groups.len(), 1, "children reconciled from swapped spec");
        assert_eq!(sys.particles.len(), 6, "swapped-in burst fired");
        assert!(sys.spawned_instantaneous);
        assert_eq!(sys.instantaneous_remaining, vec![0]);
    }

    #[test]
    fn round21_particle_list_caps_vec3_bound_and_worldspace_centers() {
        // (9) Emitter/controlpoint lists are capped at parse.
        let emitters = (0..300)
            .map(|_| r#"{"name":"boxrandom"}"#)
            .collect::<Vec<_>>()
            .join(",");
        let cps = (0..300)
            .map(|i| format!(r#"{{"id":{},"offset":"1 2 3"}}"#, i % 8))
            .collect::<Vec<_>>()
            .join(",");
        let file = ParticleFile::from_json_str(&format!(
            r#"{{"maxcount":10,"emitter":[{emitters}],"controlpoint":[{cps}]}}"#
        ))
        .unwrap();
        assert_eq!(file.emitter.len(), MAX_PARTICLE_EMITTERS);
        assert_eq!(file.controlpoint.len(), MAX_PARTICLE_CONTROL_POINTS);
        // (10) The vec3 scan stops after a bounded number of tokens:
        // numbers behind hundreds of junk tokens are not found, and a
        // single oversized token is skipped unparsed.
        let junk = format!("{} 1 2 3", "junk ".repeat(500));
        assert_eq!(parse_vec3_str(&junk, Vec3::ZERO), Vec3::ZERO);
        let huge = format!("{} 1 2 3", "x".repeat(4096));
        assert_eq!(parse_vec3_str(&huge, Vec3::ZERO), Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(
            parse_vec3_str("1 2 3", Vec3::ZERO),
            Vec3::new(1.0, 2.0, 3.0)
        );
        // Memoised emitter parses serve the compiled values.
        let file = ParticleFile::from_json_str(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","origin":"1 2 3","directions":"0 1 0"}]}"#,
        )
        .unwrap();
        assert_eq!(file.emitter[0].origin_vec3(), Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(file.emitter[0].directions_vec3(), Vec3::new(0.0, 1.0, 0.0));
        // (11) Worldspace centers gain the anchor: a vortex centered
        // at anchor-relative (10,0,0) with anchor (100,0,0) acts on a
        // particle at absolute (110,10,0) as if at relative (10,10,0).
        let particle = |position: Vec3| SingleParticle {
            position,
            initial_position: position,
            velocity: Vec3::ZERO,
            rotation: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            color: Vec3::ONE,
            initial_color: Vec3::ONE,
            alpha: 1.0,
            initial_alpha: 1.0,
            size: 1.0,
            initial_size: 1.0,
            oscillate_base_alpha: 1.0,
            oscillate_base_size: 1.0,
            age: 0.0,
            lifetime: 10.0,
            noise_seed: 0.0,
            alive: true,
            id: 1,
        };
        let mut cps = [Vec3::ZERO; 8];
        cps[0] = Vec3::new(10.0, 0.0, 0.0);
        let vortex = Operator::Vortex {
            control_point: 0,
            offset: Vec3::ZERO,
            axis: Vec3::Z,
            inner: 0.0,
            outer: 250.0,
            speed_inner: 100.0,
            speed_outer: 0.0,
            flags: 0,
            vortex_v2: false,
            center_force: 0.0,
            ring: 0.0,
            ring_radius: 300.0,
            ring_width: 50.0,
            ring_pull_distance: 50.0,
            ring_pull_force: 10.0,
        };
        let mut p = particle(Vec3::new(110.0, 10.0, 0.0));
        vortex.apply_with_center_offset(&mut p, 0.01, 0.0, 0.0, &cps, Vec3::new(100.0, 0.0, 0.0));
        assert!(
            p.velocity.x < -0.5,
            "worldspace vortex tangent: {:?}",
            p.velocity
        );
        let attract = Operator::ControlPointAttract {
            control_point: 0,
            origin: Vec3::ZERO,
            scale: 200.0,
            threshold: 512.0,
            flags: 0,
            delete_threshold: 15.0,
        };
        let mut p = particle(Vec3::new(110.0, 0.0, 0.0));
        cps[0] = Vec3::ZERO;
        attract.apply_with_center_offset(&mut p, 0.01, 0.0, 0.0, &cps, Vec3::ZERO);
        let wrong = p.velocity.x;
        let mut p = particle(Vec3::new(110.0, 0.0, 0.0));
        attract.apply_with_center_offset(&mut p, 0.01, 0.0, 0.0, &cps, Vec3::new(100.0, 0.0, 0.0));
        assert!(
            p.velocity.x < -1.8,
            "worldspace attract: {:?} (wrong-space {wrong})",
            p.velocity
        );
        assert!(wrong > p.velocity.x, "anchor must close the distance");
    }

    #[test]
    fn round22_particle_reservation_renderer_cap_and_distance_memo() {
        // (3) Initial reservation stays small regardless of maxcount.
        let file = ParticleFile::from_json_str(r#"{"maxcount":10000}"#).unwrap();
        let inst = ParticleSystemInstance::new_unwarmed(std::sync::Arc::new(file));
        assert!(
            inst.particles.capacity() <= 64,
            "prealloc must stay lazy: {}",
            inst.particles.capacity()
        );
        // (4) Only the first renderer is retained/parsed.
        let renderers = (0..500)
            .map(|_| r#"{"name":"r"}"#)
            .collect::<Vec<_>>()
            .join(",");
        let file =
            ParticleFile::from_json_str(&format!(r#"{{"maxcount":1,"renderer":[{renderers}]}}"#))
                .unwrap();
        assert_eq!(file.renderer.len(), 1);
        // (5) Boxrandom distance values are memoised on the spec.
        let file = ParticleFile::from_json_str(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","distancemin":"5 6 7","distancemax":"50 60 70"}]}"#,
        )
        .unwrap();
        assert_eq!(file.emitter[0].distancemin_vec3(), Vec3::new(5.0, 6.0, 7.0));
        assert_eq!(
            file.emitter[0].distancemax_vec3(),
            Vec3::new(50.0, 60.0, 70.0)
        );
        // (6) Root instances draw distinct seeds/RNG states (no shared
        // constant `rng_state` across roots of the same file).
        let shared =
            std::sync::Arc::new(ParticleFile::from_json_str(r#"{"maxcount":10}"#).unwrap());
        let a = ParticleSystemInstance::new_unwarmed(shared.clone());
        let b = ParticleSystemInstance::new_unwarmed(shared);
        assert_ne!(a.instance_seed, b.instance_seed);
        assert_ne!(a.rng_state, b.rng_state);
    }

    #[test]
    fn round24_partial_prewarm_grant_refunds_remainder() {
        // maxcount 10, starttime 1.0: the prewarm wants 20 steps
        // (charge 200). A 105 budget grants 10 whole steps and the
        // 5-unit remainder must return to the shared budget instead
        // of draining it to 0 for every later tree prewarm.
        let mut sys =
            system(r#"{"maxcount":10,"starttime":1.0,"emitter":[{"name":"boxrandom","rate":1}]}"#);
        sys.prewarm_budget
            .store(105, std::sync::atomic::Ordering::Relaxed);
        sys.prewarm();
        assert_eq!(
            sys.prewarm_budget
                .load(std::sync::atomic::Ordering::Relaxed),
            5,
            "unused grant remainder must be refunded"
        );
        // A grant below one whole step refunds in full (steps == 0
        // early return must not keep the drained budget).
        let mut sys =
            system(r#"{"maxcount":10,"starttime":1.0,"emitter":[{"name":"boxrandom","rate":1}]}"#);
        sys.prewarm_budget
            .store(7, std::sync::atomic::Ordering::Relaxed);
        sys.prewarm();
        assert_eq!(
            sys.prewarm_budget
                .load(std::sync::atomic::Ordering::Relaxed),
            7
        );
    }

    #[test]
    fn round35_new_operators_turbulent_initializer_and_emitter_timing() {
        let cps = [Vec3::ZERO; 8];
        let compile = |json: &str| Operator::compile(&Value::parse(json).unwrap());
        let particle = || SingleParticle {
            position: Vec3::ZERO,
            initial_position: Vec3::ZERO,
            velocity: Vec3::ZERO,
            rotation: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            color: Vec3::ONE,
            initial_color: Vec3::ONE,
            alpha: 1.0,
            initial_alpha: 1.0,
            size: 10.0,
            initial_size: 10.0,
            oscillate_base_alpha: 1.0,
            oscillate_base_size: 10.0,
            age: 0.0,
            lifetime: 1.0,
            noise_seed: 0.0,
            alive: true,
            id: 1,
        };
        // (20) alphachange over the lifetime curve.
        assert_eq!(
            compile(r#"{"name":"alphachange"}"#),
            Operator::AlphaChange {
                start: 0.0,
                end: 1.0,
                start_value: 1.0,
                end_value: 0.0
            }
        );
        let mut p = particle();
        compile(r#"{"name":"alphachange","starttime":0,"endtime":1,"startvalue":1,"endvalue":0}"#)
            .apply(&mut p, 0.0, 0.5, 0.0, &cps);
        assert!((p.alpha - 0.5).abs() < 1e-6, "{}", p.alpha);
        // Oscillate alpha/size: full period endpoints of the cosine mix.
        let osc_a = Operator::OscillateAlpha {
            frequency: (6.2831855, 6.2831855),
            scale: (0.0, 1.0),
            phase: (0.0, 0.0),
        };
        let mut p = particle();
        p.age = 0.0;
        osc_a.apply(&mut p, 0.0, 0.0, 0.0, &cps);
        assert!(p.alpha > 0.99, "{}", p.alpha);
        p.age = 0.5;
        p.alpha = 1.0;
        osc_a.apply(&mut p, 0.0, 0.5, 0.0, &cps);
        assert!(p.alpha < 0.01, "{}", p.alpha);
        let osc_s = Operator::OscillateSize {
            frequency: (6.2831855, 6.2831855),
            scale: (0.5, 1.5),
            phase: (0.0, 0.0),
        };
        let mut p = particle();
        p.age = 0.0;
        osc_s.apply(&mut p, 0.0, 0.0, 0.0, &cps);
        assert!((p.size - 15.0).abs() < 0.01, "{}", p.size);
        p.age = 0.5;
        p.size = 10.0;
        osc_s.apply(&mut p, 0.0, 0.5, 0.0, &cps);
        assert!((p.size - 5.0).abs() < 0.01, "{}", p.size);
        // Defaults compile (not Other).
        assert!(!matches!(
            compile(r#"{"name":"oscillatealpha"}"#),
            Operator::Other
        ));
        assert!(!matches!(
            compile(r#"{"name":"oscillatesize"}"#),
            Operator::Other
        ));
        // (21) Turbulent velocity: scale 0 flies exactly along forward.
        let spec = ParticleFile::from_json_str(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":1}],
                "initializer":[{"name":"turbulentvelocityrandom","speedmin":10,"speedmax":10,"scale":0,"forward":"0 1 0","phasemin":0,"phasemax":0}]}"#,
        )
        .unwrap();
        let mut sys = ParticleSystemInstance::new_unwarmed(std::sync::Arc::new(spec));
        sys.step(0.01, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 1);
        let v = sys.particles[0].velocity;
        assert!(
            v.x.abs() < 1e-4 && (v.y - 10.0).abs() < 1e-3 && v.z.abs() < 1e-4,
            "{v:?}"
        );
        // (22) Emitter delay/duration/flags parse and are honored.
        let spec = ParticleFile::from_json_str(
            r#"{"maxcount":100,"emitter":[{"name":"boxrandom","rate":10,"delay":1.0,"duration":2.0,"flags":2}]}"#,
        )
        .unwrap();
        let e = &spec.emitter[0];
        assert_eq!((e.delay, e.duration, e.flags), (1.0, 2.0, 2));
        let mut sys = ParticleSystemInstance::new_unwarmed(std::sync::Arc::new(spec));
        sys.step(0.5, Vec3::ZERO);
        assert!(sys.particles.is_empty(), "nothing spawns during the delay");
        sys.step(0.6, Vec3::ZERO);
        assert_eq!(
            sys.particles.len(),
            1,
            "crossing the delay spawns pro-rated"
        );
        // Limit-one-per-frame (:flags & 2) caps a huge rate step at one.
        let spec = ParticleFile::from_json_str(
            r#"{"maxcount":100,"emitter":[{"name":"boxrandom","rate":1000,"flags":2}]}"#,
        )
        .unwrap();
        let mut sys = ParticleSystemInstance::new_unwarmed(std::sync::Arc::new(spec));
        sys.step(1.0, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 1);
        // Duration stops emission; spawned particles drain by lifetime.
        let spec = ParticleFile::from_json_str(
            r#"{"maxcount":100,"emitter":[{"name":"boxrandom","rate":10,"duration":0.5}]}"#,
        )
        .unwrap();
        let mut sys = ParticleSystemInstance::new_unwarmed(std::sync::Arc::new(spec));
        sys.step(1.0, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 5);
        sys.step(1.0, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 5, "no spawns after the duration");
    }

    #[test]
    fn round41_child_type_trim_and_nonstring_explicit_wins() {
        let kind = |json: &str| ParticleChildSpec::from_json(&Value::parse(json).unwrap()).kind;
        assert_eq!(
            kind(r#"{"type":" EventFollow "}"#),
            ParticleChildKind::EventFollow
        );
        // Non-string explicit type: explicit wins over the flags rescue.
        assert_eq!(kind(r#"{"type":3,"flags":2}"#), ParticleChildKind::Static);
        assert_eq!(
            kind(r#"{"type":{"x":1},"flags":2}"#),
            ParticleChildKind::Static
        );
        // Absent/empty type still rescues via flags bit 1.
        assert_eq!(kind(r#"{"flags":2}"#), ParticleChildKind::EventFollow);
        assert_eq!(
            kind(r#"{"type":"  ","flags":2}"#),
            ParticleChildKind::EventFollow
        );
        assert_eq!(
            kind(r#"{"type":"eventspawn"}"#),
            ParticleChildKind::EventSpawn
        );
    }

    #[test]
    fn round41_alive_flag_kills_and_hides_particles() {
        let mut sys = system(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":2}],
                "initializer":[{"name":"lifetimerandom","min":10,"max":10}]}"#,
        );
        sys.step(0.01, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 2);
        sys.particles[0].alive = false;
        let (verts, indices) = sys.build_sprite_vertices();
        assert_eq!(verts.len(), 4, "one alive particle draws one quad");
        assert_eq!(indices.len(), 6);
        sys.step(0.01, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 1, "!alive particle is retained out");
    }

    #[test]
    fn round41_reconcile_charges_external_pushes() {
        let mut sys = system(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":2}]}"#,
        );
        sys.step(0.01, Vec3::ZERO);
        assert_eq!(sys.charged_particles, 2);
        let extra = sys.particles[0].clone();
        sys.particles.push(extra);
        sys.reconcile_particle_charge();
        assert_eq!(sys.charged_particles, 3, "external push is charged");
        sys.particles.pop();
        sys.reconcile_particle_charge();
        assert_eq!(sys.charged_particles, 2, "external removal refunds");
    }

    #[test]
    fn round48_charged_identity_by_id_not_position() {
        let mut sys = system(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":2}],
                "initializer":[{"name":"lifetimerandom","min":10,"max":10}]}"#,
        );
        sys.step(0.01, Vec3::ZERO);
        assert_eq!(sys.charged_particles, 2);
        assert_eq!(sys.charged_ids.len(), 2);
        // An uncharged external particle inserted at the FRONT (the
        // budget is drained so reconcile cannot charge it): the old
        // positional guess read it as charged (index 0 < 2) and
        // refunded its death. By id it must not refund.
        sys.particle_budget
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let mut extra = sys.particles[0].clone();
        extra.id = 999;
        extra.alive = false;
        sys.particles.insert(0, extra);
        sys.step(0.01, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 2, "uncharged front particle dies");
        assert_eq!(
            sys.charged_particles, 2,
            "uncharged death must not refund a charged slot"
        );
        assert!(!sys.charged_ids.contains_key(&999));
        // A charged particle dying refunds by id regardless of order.
        sys.particles.reverse();
        let dead_id = sys.particles[0].id;
        sys.particles[0].alive = false;
        sys.step(0.01, Vec3::ZERO);
        assert_eq!(sys.charged_particles, 1, "charged death refunds");
        assert!(!sys.charged_ids.contains_key(&dead_id));
    }

    #[test]
    fn round41_periodic_burst_banks_across_multiple_transitions() {
        let spec = r#"{"maxcount":100,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":5,
            "flags":4,"minperiodicdelay":0.1,"maxperiodicdelay":0.1,
            "minperiodicduration":0.1,"maxperiodicduration":0.1}],
            "initializer":[{"name":"lifetimerandom","min":10,"max":10}]}"#;
        // First-ever step: the constructor burst arms the first period
        // exactly once (no double-count).
        let mut fresh = system(spec);
        fresh.step(0.05, Vec3::ZERO);
        assert_eq!(fresh.particles.len(), 5, "first period burst spawns once");
        // Cap-spent remainder: count override caps the first step at 3
        // spawns, leaving 2 of the burst unspent in the stored remainder.
        let mut sys = system(spec);
        sys.overrides.count = 0.03;
        sys.step(0.05, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 3);
        sys.particles.clear();
        sys.reconcile_particle_charge();
        sys.overrides.count = 1.0;
        // A 1s step spans five further onsets (0.2/0.4/0.6/0.8/1.0):
        // due = banked remainder 2 + 5 bursts × 5 = 27. The old
        // first-off-only (unreachable) banking spawned bursts alone (25).
        sys.step(1.0, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 27);
    }
}

#[cfg(test)]
mod round52_tests {
    use super::*;

    #[test]
    fn round52_vortex_ring_wrapped_bool_remap_lanes_and_truncating_cp() {
        // Wrapped bool ring (`{"value": true}`) is the boolean
        // centred-band spelling (midpoint of inner/outer).
        let op = Operator::compile(
            &Value::parse(
                r#"{"name":"vortex","ring":{"value":true},"distanceinner":10,"distanceouter":110,"controlpoint":1.9}"#,
            )
            .unwrap(),
        );
        match op {
            Operator::Vortex {
                ring,
                control_point,
                ..
            } => {
                assert_eq!(ring, 60.0);
                // Fractional CP indices truncate (saturating read).
                assert_eq!(control_point, 1);
            }
            other => panic!("expected vortex, got {other:?}"),
        }
        // Remap range lanes: numeric strings and wrapped elements.
        let rec = Value::parse(r#"{"inputmin":["1.5", {"value": 2}, ["3"]]}"#).unwrap();
        let v = remap_range(&rec, "inputmin", 0.0);
        assert_eq!(v, Vec3::new(1.5, 2.0, 3.0));
    }
}

#[cfg(test)]
mod round54_tests {
    use super::*;

    fn system(json: &str) -> ParticleSystemInstance {
        ParticleSystemInstance::new_unwarmed(std::sync::Arc::new(
            ParticleFile::from_json_str(json).unwrap(),
        ))
    }

    #[test]
    fn round54_boxrandom_per_axis_distancemin() {
        // Every component stays outside its OWN per-axis minimum
        // (not just outside the inner box as a whole point).
        let mut sys = system(
            r#"{"maxcount":200,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":200,"directions":"1 1 1","distancemin":"50 60 70","distancemax":"100 110 120"}]}"#,
        );
        sys.step(0.016, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 200);
        assert!(
            sys.particles.iter().all(|p| {
                let q = p.initial_position;
                q.x.abs() >= 49.9 && q.y.abs() >= 59.9 && q.z.abs() >= 69.9
            }),
            "each axis must clear its per-axis distancemin"
        );
    }

    #[test]
    fn round54_colorrandom_per_bound_dotted() {
        // Mixed spellings: dotted min is normalized, integer max is
        // 0-255 — each bound scales by its own detection.
        let init = Value::parse(r#"{"name":"colorrandom","min":"0.5 0.25 0.0","max":[255,128,0]}"#)
            .unwrap();
        match CompiledInitializer::compile(&init) {
            CompiledInitializer::Color { min, max, .. } => {
                assert_eq!(min, Vec3::new(0.5, 0.25, 0.0));
                assert!((max.x - 1.0).abs() < 1e-6, "{max:?}");
                assert!((max.y - 128.0 / 255.0).abs() < 1e-6, "{max:?}");
                assert_eq!(max.z, 0.0);
            }
            other => panic!("expected Color, got {other:?}"),
        }
        // And the reverse mix.
        let init =
            Value::parse(r#"{"name":"colorrandom","min":[255,0,0],"max":"1.0 0.5 0.25"}"#).unwrap();
        match CompiledInitializer::compile(&init) {
            CompiledInitializer::Color { min, max, .. } => {
                assert!((min.x - 1.0).abs() < 1e-6, "{min:?}");
                assert_eq!(max, Vec3::new(1.0, 0.5, 0.25));
            }
            other => panic!("expected Color, got {other:?}"),
        }
    }

    #[test]
    fn round54_speed_override_scales_angular() {
        let mut sys = system(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":10,"distancemax":"0 0 0"}],"initializer":[{"name":"angularvelocityrandom","min":[0,0,3],"max":[0,0,3]}]}"#,
        );
        sys.set_overrides(ParticleOverrides {
            speed: 2.0,
            ..ParticleOverrides::default()
        });
        sys.step(0.016, Vec3::ZERO);
        assert!(!sys.particles.is_empty());
        assert!(
            sys.particles
                .iter()
                .all(|p| (p.angular_velocity.z - 6.0).abs() < 1e-5),
            "angular velocity must scale with the speed override: {:?}",
            sys.particles[0].angular_velocity
        );
    }

    #[test]
    fn round54_mapsequence_we_keys_and_between_spawn() {
        // Bounds string pair, flags bits (mirror | restart), and the
        // WE default count of 32.
        let init = Value::parse(
            r#"{"name":"mapsequencearoundcontrolpoint","bounds":"0.25 0.75","flags":3}"#,
        )
        .unwrap();
        match CompiledInitializer::compile(&init) {
            CompiledInitializer::MapSequenceAround {
                count,
                mirror,
                bounds_min,
                bounds_max,
                restart_with_periodic,
                ..
            } => {
                assert_eq!(count, 32);
                assert!(mirror);
                assert!(restart_with_periodic);
                assert_eq!((bounds_min, bounds_max), (0.25, 0.75));
            }
            other => panic!("expected MapSequenceAround, got {other:?}"),
        }
        // Between compile carries speed/offset; spawn applies them.
        let init = Value::parse(
            r#"{"name":"mapsequencebetweencontrolpoints","speedmin":"10 0 0","speedmax":"10 0 0","offset":"0 5 0"}"#,
        )
        .unwrap();
        assert!(matches!(
            CompiledInitializer::compile(&init),
            CompiledInitializer::MapSequenceBetween {
                count: 32,
                speed_min,
                offset,
                ..
            } if speed_min == Vec3::new(10.0, 0.0, 0.0) && offset == Vec3::new(0.0, 5.0, 0.0)
        ));
        let mut sys = system(
            r#"{"maxcount":4,"controlpoint":[{"id":0,"offset":"0 0 0"},{"id":1,"offset":"100 0 0"}],"emitter":[{"name":"boxrandom","rate":0,"instantaneous":4,"distancemax":"0 0 0"}],"initializer":[{"name":"mapsequencebetweencontrolpoints","controlpointstart":0,"controlpointend":1,"count":4,"bounds":"0 1","speedmin":"10 0 0","speedmax":"10 0 0","offset":"0 5 0"}]}"#,
        );
        sys.step(0.016, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 4);
        assert!(
            sys.particles
                .iter()
                .all(|p| (p.initial_position.y - 5.0).abs() < 1e-4
                    && (0.0..=100.001).contains(&p.initial_position.x)
                    && (p.velocity.x - 10.0).abs() < 0.01),
            "offset + along-line velocity must apply: {:?}",
            sys.particles
                .iter()
                .map(|p| (p.initial_position, p.velocity))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn round55_particle_we_filler_defaults_and_sphere_scalar_radius() {
        // WE filler defaults: absent distancemax is (256, 256, 0),
        // absent directions is (1, 1, 0).
        let file = ParticleFile::from_json_str(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":1}]}"#,
        )
        .unwrap();
        assert_eq!(
            file.emitter[0].distancemax_vec3(),
            Vec3::new(256.0, 256.0, 0.0)
        );
        assert_eq!(file.emitter[0].directions_vec3(), Vec3::new(1.0, 1.0, 0.0));
        // Scalar sphere bound (string spelling) is the radius:
        // every spawn stays within it.
        let mut sys = system(
            r#"{"maxcount":200,"emitter":[{"name":"sphererandom","rate":0,"instantaneous":200,"distancemax":"10"}]}"#,
        );
        sys.step(0.016, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 200);
        assert!(
            sys.particles
                .iter()
                .all(|p| p.initial_position.length() <= 10.01),
            "scalar sphere radius must bound every spawn"
        );
        // MapSequenceAround absent speeds default to zero (placed
        // particles do not move), like Between.
        let init = Value::parse(r#"{"name":"mapsequencearoundcontrolpoint"}"#).unwrap();
        match CompiledInitializer::compile(&init) {
            CompiledInitializer::MapSequenceAround {
                speed_min,
                speed_max,
                ..
            } => {
                assert_eq!(speed_min, Vec3::ZERO);
                assert_eq!(speed_max, Vec3::ZERO);
            }
            other => panic!("expected MapSequenceAround, got {other:?}"),
        }
    }

    #[test]
    fn round56_particles_bounded_shapes_and_post_operator_recheck() {
        // Bounded vec3-shape classification: only the second token
        // matters, however long the string is.
        assert!(vec3_shaped_bound(&Value::String("10 ".repeat(100_000))));
        assert!(!vec3_shaped_bound(&Value::String("10".into())));
        assert!(!vec3_shaped_bound(&Value::String(String::new())));
        assert!(vec3_shaped_bound(&Value::parse("[1,2]").unwrap()));
        assert!(!vec3_shaped_bound(&Value::parse("[1]").unwrap()));
        // Memoised on the spec: repeated reads agree.
        let file = ParticleFile::from_json_str(
            r#"{"maxcount":10,"emitter":[{"name":"sphererandom","instantaneous":1,"distancemax":"1 2 3"}]}"#,
        )
        .unwrap();
        assert!(file.emitter[0].distancemax_vec3_shaped());
        assert!(file.emitter[0].distancemax_vec3_shaped());
        assert!(!file.emitter[0].distancemin_vec3_shaped());
        // Post-operator recheck: the attract operator kills a
        // particle at the control point (flags bit 0) during the
        // step — it must be retained out in that same step, not
        // drawn for one extra frame.
        let mut sys = system(
            r#"{"maxcount":10,"emitter":[{"name":"boxrandom","rate":0,"instantaneous":1,"distancemax":"0 0 0"}],
                "initializer":[{"name":"lifetimerandom","min":10,"max":10}],
                "operator":[{"name":"controlpointattract","flags":1,"deletethreshold":15,"threshold":512}]}"#,
        );
        sys.step(0.01, Vec3::ZERO);
        assert_eq!(
            sys.particles.len(),
            0,
            "operator-killed particle must die in the same step"
        );
        sys.step(0.01, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 0, "dead particle stays gone");
        // Bounded bounds-pair parse: extra numbers past the first
        // two are ignored, mapping stays on the 0..1 segment.
        let mut sys = system(
            r#"{"maxcount":4,"controlpoint":[{"id":0,"offset":"0 0 0"},{"id":1,"offset":"100 0 0"}],"emitter":[{"name":"boxrandom","rate":0,"instantaneous":4,"distancemax":"0 0 0"}],"initializer":[{"name":"mapsequencebetweencontrolpoints","controlpointstart":0,"controlpointend":1,"count":4,"bounds":"0 1 999 999","speedmin":"10 0 0","speedmax":"10 0 0","offset":"0 5 0"}]}"#,
        );
        sys.step(0.016, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 4);
        assert!(
            sys.particles
                .iter()
                .all(|p| (0.0..=100.001).contains(&p.initial_position.x)),
            "bounds pair must read only the first two numbers: {:?}",
            sys.particles
                .iter()
                .map(|p| p.initial_position)
                .collect::<Vec<_>>()
        );
    }
}
