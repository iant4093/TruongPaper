//! CPU particle simulation & vertex builders.
//!
//! Deviations from the doc listing:
//! - `serde`/`serde_json` are not dependencies of this crate, so the `#[derive(Serialize,
//!   Deserialize)]` + `#[serde(default = ...)]` attributes are replaced by hand-written
//!   `from_json` constructors that apply the same defaults (`rate = 10`, `directions = "1 1 1"`,
//!   `length = 1`, `maxlength = 10`, everything else `Default`), and `serde_json::Value` is
//!   replaced by `crate::json::Value`.
//! - Unused `Vec2`/`Vec4` imports were dropped.

use bytemuck::{Pod, Zeroable};
use glam::Vec3;

use crate::json::Value;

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
    /// Emitters, initializers, operators and renderer compiled into typed structs on first use
    /// (shared by every instance of this file). Edit the spec before the first step; the cache
    /// is not invalidated.
    compiled: std::sync::OnceLock<std::sync::Arc<CompiledFile>>,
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
        let kind = match json_string(v, "type", "static")
            .to_ascii_lowercase()
            .as_str()
        {
            "eventfollow" => ParticleChildKind::EventFollow,
            "eventspawn" => ParticleChildKind::EventSpawn,
            "eventdeath" => ParticleChildKind::EventDeath,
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
}

#[derive(Debug, Clone)]
pub struct ParticleRendererSpec {
    pub name: String,
    pub length: f32,
    pub maxlength: f32,
    pub subdivision: u32,
    /// `spritetrail`: shortest stretch at low speed.
    pub minlength: f32,
    /// `ropetrail`: points along each particle's trail.
    pub segments: u32,
}

#[derive(Debug, Clone, Default)]
pub struct ParticleControlPointSpec {
    pub id: usize,
    pub offset: String,
    pub flags: u32, // bit 0 (1) = link to mouse cursor
    pub locktopointer: bool,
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
    v.get(key)
        .and_then(Value::as_f64)
        .map(|n| n as f32)
        .unwrap_or(default)
}

fn json_u32(v: &Value, key: &str, default: u32) -> u32 {
    v.get(key)
        .and_then(Value::as_f64)
        .map(|n| n.max(0.0) as u32)
        .unwrap_or(default)
}

fn json_string(v: &Value, key: &str, default: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or(default)
        .to_string()
}

fn json_array<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key).and_then(Value::as_array).unwrap_or(&[])
}

impl Default for ParticleEmitterSpec {
    /// Mirrors the doc's `#[serde(default = ...)]` values (`rate = 10`, `directions = "1 1 1"`).
    fn default() -> Self {
        Self {
            name: String::new(),
            rate: 10.0,
            instantaneous: 0,
            directions: "1 1 1".into(),
            distancemin: Value::Null,
            distancemax: Value::Null,
            origin: String::new(),
            controlpoint: 0,
        }
    }
}

impl ParticleEmitterSpec {
    pub fn from_json(v: &Value) -> Result<Self, ParticleSpecError> {
        let d = Self::default();
        Ok(Self {
            name: v
                .get("name")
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
            minlength: 0.0,
            segments: 4,
        }
    }
}

impl ParticleRendererSpec {
    pub fn from_json(v: &Value) -> Result<Self, ParticleSpecError> {
        let d = Self::default();
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .ok_or(ParticleSpecError::MissingName("renderer"))?
            .to_string();
        // Wallpaper Engine's sprite trail stretches by `speed * 0.05` unless told otherwise.
        let length = if name.eq_ignore_ascii_case("spritetrail") {
            0.05
        } else {
            d.length
        };
        Ok(Self {
            name,
            length: json_f32(v, "length", length),
            maxlength: json_f32(v, "maxlength", d.maxlength),
            subdivision: json_u32(v, "subdivision", d.subdivision),
            minlength: json_f32(v, "minlength", d.minlength),
            segments: json_u32(v, "segments", d.segments),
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
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }
}

impl ParticleFile {
    /// The compiled operator list, built once per file.
    #[cfg(test)]
    pub(crate) fn operators(&self) -> std::sync::Arc<[Operator]> {
        self.compiled().operators.clone()
    }

    /// Everything parsed from JSON that the simulation needs, built once per file.
    pub(crate) fn compiled(&self) -> std::sync::Arc<CompiledFile> {
        self.compiled
            .get_or_init(|| std::sync::Arc::new(CompiledFile::new(self)))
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
                .map(ParticleEmitterSpec::from_json)
                .collect::<Result<_, _>>()?,
            initializer: json_array(v, "initializer").to_vec(),
            operator: json_array(v, "operator").to_vec(),
            renderer: json_array(v, "renderer")
                .iter()
                .map(ParticleRendererSpec::from_json)
                .collect::<Result<_, _>>()?,
            controlpoint: json_array(v, "controlpoint")
                .iter()
                .map(ParticleControlPointSpec::from_json)
                .collect(),
            flags: json_u32(v, "flags", 0),
            sequence_multiplier: json_f32(v, "sequencemultiplier", 1.0),
            random_frame: v
                .get("animationmode")
                .and_then(Value::as_str)
                .is_some_and(|m| m.trim().eq_ignore_ascii_case("randomframe")),
            children: json_array(v, "children")
                .iter()
                .map(ParticleChildSpec::from_json)
                .collect(),
            child_files: Vec::new(),
            compiled: std::sync::OnceLock::new(),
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
        cache: &mut std::collections::HashMap<String, Option<std::sync::Arc<ParticleFile>>>,
        depth: u32,
    ) {
        self.child_files.clear();
        if depth >= 4 {
            self.child_files = vec![None; self.children.len()];
            return;
        }
        for child in &self.children {
            let loaded = match cache.get(&child.name) {
                Some(hit) => hit.clone(),
                None => {
                    let parsed = read(&child.name)
                        .and_then(|t| ParticleFile::from_json_str(&t).ok())
                        .map(|mut f| {
                            f.resolve_children_cached(read, cache, depth + 1);
                            std::sync::Arc::new(f)
                        });
                    cache.insert(child.name.clone(), parsed.clone());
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
    pub age: f32,
    pub lifetime: f32,
    pub noise_seed: f32,
    pub alive: bool,
    /// Unique within the system; child instances use it to find the particle they follow.
    pub id: u64,
    /// Recent positions, newest first (`ropetrail` systems only).
    pub trail: Option<Box<TrailPoints>>,
}

/// Most points kept per particle for a `ropetrail`.
pub const MAX_TRAIL_POINTS: usize = 8;

/// A particle's recent path, sampled every `length / segments` seconds.
#[derive(Debug, Clone)]
pub struct TrailPoints {
    pub points: [Vec3; MAX_TRAIL_POINTS],
    pub len: usize,
    timer: f32,
}

impl TrailPoints {
    fn new() -> Self {
        Self {
            points: [Vec3::ZERO; MAX_TRAIL_POINTS],
            len: 0,
            timer: 0.0,
        }
    }

    fn advance(&mut self, position: Vec3, dt: f32, interval: f32, max_points: usize) {
        self.timer += dt;
        if self.timer < interval {
            return;
        }
        self.timer = (self.timer - interval).min(interval);
        let n = max_points.clamp(1, MAX_TRAIL_POINTS);
        self.len = (self.len + 1).min(n);
        self.points.copy_within(0..n - 1, 1);
        self.points[0] = position;
    }

    pub(crate) fn offset(&mut self, by: Vec3) {
        for p in &mut self.points[..self.len] {
            *p += by;
        }
    }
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

pub struct ParticleSystemInstance {
    pub overrides: ParticleOverrides,
    pub spec: std::sync::Arc<ParticleFile>,
    pub particles: Vec<SingleParticle>,
    pub emit_accumulators: Vec<f32>,
    pub control_points: [Vec3; 8],
    pub rng_state: u64,
    /// f64 so it keeps advancing on long-running wallpapers (f32 stalls after days).
    pub elapsed_time: f64,
    pub spawned_instantaneous: bool,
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
    /// Rotation of the system (a child's `angles`), applied to particles as they spawn.
    pub(crate) rotation: glam::Quat,
    /// Control-point velocities over the last step (`inheritcontrolpointvelocity`).
    cp_velocity: [Vec3; 8],
    cps_started: bool,
    /// Next index of each sequence initializer (`mapsequence*`), by initializer index.
    pub(crate) sequence: Vec<u32>,
    /// Layer-space positions of particles spawned / dead during the last step.
    pub(crate) spawn_events: Vec<Vec3>,
    pub(crate) death_events: Vec<Vec3>,
    pub(crate) groups: Vec<crate::particle_tree::ChildGroup>,
    /// Free child-instance slots shared by the whole particle tree.
    pub(crate) budget: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl ParticleSystemInstance {
    pub fn new(spec: ParticleFile) -> Self {
        let mut inst = Self::new_unwarmed(std::sync::Arc::new(spec));
        inst.prewarm();
        inst
    }

    /// Runs the `starttime` warm-up (at most 10 s).
    pub fn prewarm(&mut self) {
        let prewarm = self.spec.starttime.min(10.0);
        if prewarm > 0.0 {
            let steps = (prewarm / 0.05).ceil() as usize;
            for _ in 0..steps {
                self.step(0.05, Vec3::ZERO);
            }
        }
    }

    pub fn new_unwarmed(spec: std::sync::Arc<ParticleFile>) -> Self {
        let max_count = spec.maxcount.clamp(1, 10_000) as usize;
        let compiled = spec.compiled();
        let mut control_points = [Vec3::ZERO; 8];
        for (cp, offset) in spec.controlpoint.iter().zip(compiled.cp_offsets.iter()) {
            if cp.id < 8 {
                control_points[cp.id] = *offset;
            }
        }
        let inst = Self {
            worldspace: spec.flags & 1 != 0,
            anchor: Vec3::ZERO,
            draw_scale: 1.0,
            emitting: true,
            emit_until: None,
            next_id: 0,
            instance_seed: 0,
            rotation: glam::Quat::IDENTITY,
            cp_velocity: [Vec3::ZERO; 8],
            cps_started: false,
            sequence: Vec::new(),
            spawn_events: Vec::new(),
            death_events: Vec::new(),
            groups: Vec::new(),
            budget: crate::particle_tree::new_budget(),
            emit_accumulators: vec![0.0; spec.emitter.len()],
            particles: Vec::with_capacity(max_count),
            control_points,
            rng_state: 0x853C_49E6_748F_EA9B,
            elapsed_time: 0.0,
            spawned_instantaneous: false,
            overrides: ParticleOverrides::default(),
            spec,
        };
        let mut inst = inst;
        inst.sequence = vec![0; compiled.initializers.len()];
        inst.groups = crate::particle_tree::ChildGroup::build(&inst.spec);
        inst
    }

    /// Replaces the instance overrides. Particles already alive keep their values; new ones use
    /// the new multipliers (so a property change shows as the old particles die off).
    pub fn set_overrides(&mut self, overrides: ParticleOverrides) {
        self.overrides = overrides;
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

    #[inline]
    fn rand_range(&mut self, min: f32, max: f32) -> f32 {
        min + (max - min) * self.rand01()
    }

    /// Steps this system, then its child systems.
    pub fn step(&mut self, dt: f32, cursor_layer_pos: Vec3) {
        if dt <= 0.0 {
            return;
        }
        self.step_self(dt, cursor_layer_pos);
        self.step_children(dt, cursor_layer_pos);
    }

    fn step_self(&mut self, dt: f32, cursor_layer_pos: Vec3) {
        self.elapsed_time += f64::from(dt);
        if self
            .emit_until
            .is_some_and(|t| self.elapsed_time > f64::from(t))
        {
            self.emitting = false;
        }
        let compiled = self.spec.compiled();

        // 1. Update cursor-bound control points
        let previous_cps = self.control_points;
        for (cp, offset) in self
            .spec
            .controlpoint
            .iter()
            .zip(compiled.cp_offsets.iter())
        {
            if cp.id < 8 && (cp.locktopointer || (cp.flags & 1) != 0) {
                self.control_points[cp.id] = cursor_layer_pos + *offset;
            }
        }
        // The first step only places the points; it is not movement.
        if self.cps_started {
            for (v, (now, before)) in self
                .cp_velocity
                .iter_mut()
                .zip(self.control_points.iter().zip(previous_cps.iter()))
            {
                *v = (*now - *before) / dt;
            }
        }
        self.cps_started = true;

        // 2. Spawn new particles from emitters
        let max_count = self.max_count();
        let spec = self.spec.clone();
        let trail = compiled.trail_interval();
        for (e_idx, emitter) in spec.emitter.iter().enumerate() {
            let mut to_spawn = 0usize;
            if !self.spawned_instantaneous && emitter.instantaneous > 0 {
                to_spawn += emitter.instantaneous as usize;
            }
            self.emit_accumulators[e_idx] += emitter.rate * self.overrides.rate.max(0.0) * dt;
            let periodic = self.emit_accumulators[e_idx].floor() as usize;
            self.emit_accumulators[e_idx] -= periodic as f32;
            to_spawn += periodic;

            if !self.emitting {
                continue;
            }
            for _ in 0..to_spawn {
                if self.particles.len() >= max_count {
                    break;
                }
                let mut p = self.spawn_one_particle(emitter, &compiled.emitters[e_idx], &compiled);
                if self.rotation != glam::Quat::IDENTITY {
                    p.position = self.rotation * p.position;
                    p.initial_position = p.position;
                    p.velocity = self.rotation * p.velocity;
                }
                if self.worldspace {
                    p.position += self.anchor;
                    p.initial_position += self.anchor;
                }
                if trail.is_some() {
                    p.trail = Some(Box::new(TrailPoints::new()));
                }
                self.next_id += 1;
                p.id = self.next_id;
                self.spawn_events.push(if self.worldspace {
                    p.position
                } else {
                    self.anchor + p.position
                });
                self.particles.push(p);
            }
        }
        self.spawned_instantaneous = true;

        // 3. Run operators and integrate active particles
        let operators = &compiled.operators;
        let cps = self.control_points;
        let time = self.elapsed_time as f32;

        let (anchor, worldspace) = (self.anchor, self.worldspace);
        let mut deaths = Vec::new();
        self.particles.retain_mut(|p| {
            p.age += dt;
            if p.age >= p.lifetime {
                deaths.push(if worldspace {
                    p.position
                } else {
                    anchor + p.position
                });
                return false;
            }
            let life_frac = (p.age / p.lifetime.max(0.0001)).clamp(0.0, 1.0);

            // Fades, size and colour changes all scale the spawn values each step, so several
            // of them (and the oscillators) combine instead of overwriting each other.
            p.alpha = p.initial_alpha;
            p.size = p.initial_size;
            p.color = p.initial_color;
            let ctx = OpContext {
                dt,
                life_frac,
                time,
                cps: &cps,
                frame_start: p.position,
            };
            for op in operators.iter() {
                op.apply(p, &ctx);
            }
            if let (Some((interval, points)), Some(t)) = (trail, p.trail.as_deref_mut()) {
                t.advance(p.position, dt, interval, points);
            }
            // A NaN / inf from a bad expression would corrupt the vertex buffer.
            p.position.is_finite()
                && p.velocity.is_finite()
                && p.size.is_finite()
                && p.alpha.is_finite()
                && p.rotation.is_finite()
        });
        self.death_events = deaths;
    }

    fn spawn_one_particle(
        &mut self,
        emitter: &ParticleEmitterSpec,
        shape: &EmitterShape,
        compiled: &CompiledFile,
    ) -> SingleParticle {
        let cp_pos = self
            .control_points
            .get(emitter.controlpoint)
            .copied()
            .unwrap_or(Vec3::ZERO);
        let origin = cp_pos + shape.origin;
        let dirs = shape.directions;

        let pos = match shape.kind {
            EmitterKind::Box(dmax) => {
                let rx = self.rand_range(-dmax.x, dmax.x);
                let ry = self.rand_range(-dmax.y, dmax.y);
                let rz = self.rand_range(-dmax.z, dmax.z);
                origin + Vec3::new(rx * dirs.x, ry * dirs.y, rz * dirs.z)
            }
            EmitterKind::Sphere { min, max } => {
                let radius = self.rand_range(min, max);
                let theta = self.rand_range(0.0, std::f32::consts::TAU);
                let phi = self.rand_range(-1.0, 1.0).acos();
                let dir = Vec3::new(
                    phi.sin() * theta.cos() * dirs.x,
                    phi.sin() * theta.sin() * dirs.y,
                    phi.cos() * dirs.z,
                );
                origin + dir * radius
            }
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
            age: 0.0,
            lifetime: 5.0,
            noise_seed: self.rand01(),
            alive: true,
            id: 0,
            trail: None,
        };

        for (i, init) in compiled.initializers.iter().enumerate() {
            self.apply_initializer(init, i, &mut p, origin, compiled.flat);
        }

        let ov = self.overrides;
        p.lifetime = (p.lifetime * ov.lifetime).max(0.05);
        p.size *= ov.size;
        p.initial_size *= ov.size;
        p.alpha *= ov.alpha;
        p.initial_alpha *= ov.alpha;
        p.velocity *= ov.speed;
        p.color *= ov.color * ov.brightness;
        p.initial_color *= ov.color * ov.brightness;
        p
    }

    /// Applies one initializer to a particle being spawned at `p.position` by an emitter centred
    /// on `origin`. `flat` keeps generated directions in the XY plane (2D systems).
    fn apply_initializer(
        &mut self,
        init: &Initializer,
        index: usize,
        p: &mut SingleParticle,
        origin: Vec3,
        flat: bool,
    ) {
        match *init {
            Initializer::Lifetime { min, max } => {
                p.lifetime = self.rand_range(min, max).max(0.05);
            }
            Initializer::Size { min, max } => {
                p.size = self.rand_range(min, max);
                p.initial_size = p.size;
            }
            Initializer::Alpha { min, max } => {
                p.alpha = self.rand_range(min, max);
                p.initial_alpha = p.alpha;
            }
            Initializer::Color { min, max } => {
                let t = self.rand01();
                p.color = min.lerp(max, t);
                p.initial_color = p.color;
            }
            Initializer::Velocity { min, max } => {
                p.velocity = self.rand_vec3(min, max);
            }
            Initializer::Rotation { min, max } => {
                p.rotation = self.rand_vec3(min, max);
            }
            Initializer::AngularVelocity { min, max } => {
                p.angular_velocity = self.rand_vec3(min, max);
            }
            Initializer::TurbulentVelocity {
                speed,
                scale,
                offset,
                forward,
                right,
                time_scale,
                phase,
            } => {
                let speed = self.rand_range(speed.0, speed.1);
                let phase = self.rand_range(phase.0, phase.1);
                let time = self.elapsed_time as f32;
                let dir = turbulent_direction(
                    p.position, time, time_scale, phase, scale, offset, forward, right, flat,
                );
                p.velocity += dir * speed;
            }
            Initializer::SequenceBetween {
                count,
                start,
                end,
                bounds,
                mirror,
                arc,
                size_reduction,
            } => {
                let k = self.next_in_sequence(index);
                let t = lerp(
                    bounds.0,
                    bounds.1,
                    sequence_fraction(k, count, mirror, true),
                );
                let a = self.control_points[start];
                let b = self.control_points[end];
                let mut point = a.lerp(b, t);
                if let Some((amount, dir)) = arc {
                    let line = b - a;
                    // No direction given: bend sideways in the XY plane.
                    let side = dir
                        .or_else(|| Some(Vec3::new(-line.y, line.x, 0.0)))
                        .map(Vec3::normalize_or_zero)
                        .unwrap_or(Vec3::ZERO);
                    point += side * (amount * line.length() * 0.5 * 4.0 * t * (1.0 - t));
                }
                p.position = point + (p.position - origin);
                p.initial_position = p.position;
                if size_reduction > 0.0 {
                    let edge = (2.0 * t - 1.0).abs();
                    p.size *= (1.0 - size_reduction * edge).max(0.0);
                    p.initial_size = p.size;
                }
            }
            Initializer::SequenceAround {
                control_point,
                count,
                bounds,
                mirror,
                axis,
                speed_min,
                speed_max,
            } => {
                let k = self.next_in_sequence(index);
                let t = lerp(
                    bounds.0,
                    bounds.1,
                    sequence_fraction(k, count, mirror, false),
                );
                let angle = t * std::f32::consts::TAU;
                let (u, v) = axis.any_orthonormal_pair();
                let radial = u * angle.cos() + v * angle.sin();
                let tangent = v * angle.cos() - u * angle.sin();
                // The emitter's spawn distance becomes the circle's radius.
                let radius = (p.position - origin).length();
                p.position = self.control_points[control_point] + radial * radius;
                p.initial_position = p.position;
                let s = self.rand_vec3(speed_min, speed_max);
                p.velocity = tangent * s.x + radial * s.y + axis * s.z;
            }
            Initializer::InheritControlPointVelocity {
                control_point,
                min,
                max,
            } => {
                let share = self.rand_range(min, max);
                p.velocity += self.cp_velocity[control_point] * share;
            }
            Initializer::Remap(ref remap) => {
                let time = self.elapsed_time as f32;
                remap.apply(p, time, &self.control_points, true);
            }
            Initializer::Other => {}
        }
    }

    fn rand_vec3(&mut self, min: Vec3, max: Vec3) -> Vec3 {
        Vec3::new(
            self.rand_range(min.x, max.x),
            self.rand_range(min.y, max.y),
            self.rand_range(min.z, max.z),
        )
    }

    fn next_in_sequence(&mut self, index: usize) -> u32 {
        match self.sequence.get_mut(index) {
            Some(k) => {
                let now = *k;
                *k = k.wrapping_add(1);
                now
            }
            None => 0,
        }
    }

    /// Emits 4 vertices (68 bytes each) and 6 indices per alive particle for `genericparticle.vert`.
    pub fn build_sprite_vertices(&self) -> (Vec<SpriteParticleVertex>, Vec<u16>) {
        let count = self.particles.len().min((u16::MAX as usize) / 4);
        let mut verts = Vec::with_capacity(count * 4);
        let mut indices = Vec::with_capacity(count * 6);

        let uvs = [[0.0f32, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]];

        for (i, p) in self.particles.iter().take(count).enumerate() {
            let base = (i * 4) as u16;
            let norm_age = (p.age / p.lifetime.max(0.0001)).clamp(0.0, 1.0);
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

        for i in 0..seg_count {
            let p_start = &self.particles[i];
            let p_end = &self.particles[i + 1];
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

            let base = (i * 4) as u16;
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

/// Emitter placement parsed once from its JSON.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EmitterShape {
    origin: Vec3,
    directions: Vec3,
    kind: EmitterKind,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum EmitterKind {
    /// `boxrandom`: half extents.
    Box(Vec3),
    /// Any other emitter: a random point on a shell between the two radii.
    Sphere { min: f32, max: f32 },
}

impl EmitterShape {
    fn compile(e: &ParticleEmitterSpec) -> Self {
        let kind = if e.name == "boxrandom" {
            EmitterKind::Box(parse_vec3_json(Some(&e.distancemax), Vec3::splat(100.0)))
        } else {
            EmitterKind::Sphere {
                min: e.distancemin.as_f64().unwrap_or(0.0) as f32,
                max: e.distancemax.as_f64().unwrap_or(100.0) as f32,
            }
        };
        Self {
            origin: parse_vec3_str(&e.origin, Vec3::ZERO),
            directions: parse_vec3_str(&e.directions, Vec3::ONE),
            kind,
        }
    }
}

/// How a system draws its own particles.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum DrawStyle {
    Sprite,
    /// Quads stretched along the velocity by `speed * length`, clamped to `min..max` sizes.
    SpriteTrail {
        length: f32,
        min: f32,
        max: f32,
    },
    Rope,
    /// A ribbon along each particle's last `length` seconds of path, `points` samples long.
    RopeTrail {
        length: f32,
        points: usize,
    },
}

/// A particle file's JSON definitions in typed form, built once per file.
#[derive(Debug)]
pub(crate) struct CompiledFile {
    pub(crate) operators: std::sync::Arc<[Operator]>,
    pub(crate) initializers: Box<[Initializer]>,
    pub(crate) emitters: Box<[EmitterShape]>,
    /// Parsed `offset` of each `controlpoint` entry.
    pub(crate) cp_offsets: Box<[Vec3]>,
    pub(crate) draw: DrawStyle,
    /// 2D system (`flags` bit 2 clear): generated directions stay in the XY plane.
    pub(crate) flat: bool,
}

impl CompiledFile {
    fn new(file: &ParticleFile) -> Self {
        let draw = match file.renderer.first() {
            Some(r) => match r.name.to_ascii_lowercase().as_str() {
                "rope" => DrawStyle::Rope,
                "ropetrail" => DrawStyle::RopeTrail {
                    length: r.length,
                    points: (r.segments as usize).clamp(1, MAX_TRAIL_POINTS),
                },
                "spritetrail" => DrawStyle::SpriteTrail {
                    length: r.length,
                    min: r.minlength,
                    max: r.maxlength,
                },
                _ => DrawStyle::Sprite,
            },
            None => DrawStyle::Sprite,
        };
        Self {
            operators: file.operator.iter().map(Operator::compile).collect(),
            initializers: file.initializer.iter().map(Initializer::compile).collect(),
            emitters: file.emitter.iter().map(EmitterShape::compile).collect(),
            cp_offsets: file
                .controlpoint
                .iter()
                .map(|cp| parse_vec3_str(&cp.offset, Vec3::ZERO))
                .collect(),
            draw,
            flat: file.flags & 4 == 0,
        }
    }

    /// Sampling interval and point count of a `ropetrail`.
    pub(crate) fn trail_interval(&self) -> Option<(f32, usize)> {
        match self.draw {
            DrawStyle::RopeTrail { length, points } if length > 0.0 => {
                Some((length / points as f32, points))
            }
            _ => None,
        }
    }
}

/// A particle initializer parsed once from its JSON object (defaults match Wallpaper
/// Engine's where known).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Initializer {
    Lifetime {
        min: f32,
        max: f32,
    },
    Size {
        min: f32,
        max: f32,
    },
    Alpha {
        min: f32,
        max: f32,
    },
    /// Colours in 0..1.
    Color {
        min: Vec3,
        max: Vec3,
    },
    Velocity {
        min: Vec3,
        max: Vec3,
    },
    Rotation {
        min: Vec3,
        max: Vec3,
    },
    AngularVelocity {
        min: Vec3,
        max: Vec3,
    },
    /// A random speed along a noise direction whose angle from `forward` is scaled by `scale`
    /// (`scale >= 1` allows any direction), turned by `offset` radians around `right`.
    TurbulentVelocity {
        speed: (f32, f32),
        scale: f32,
        offset: f32,
        forward: Vec3,
        right: Vec3,
        time_scale: f32,
        phase: (f32, f32),
    },
    /// Spawns in sequence along the line between two control points.
    SequenceBetween {
        count: u32,
        start: usize,
        end: usize,
        bounds: (f32, f32),
        mirror: bool,
        /// Bulge relative to the line length, and its direction (`None`: sideways).
        arc: Option<(f32, Option<Vec3>)>,
        size_reduction: f32,
    },
    /// Spawns in sequence around a circle on a control point. Speed `x` runs along the
    /// circle, `y` outwards and `z` along `axis`.
    SequenceAround {
        control_point: usize,
        count: u32,
        bounds: (f32, f32),
        mirror: bool,
        axis: Vec3,
        speed_min: Vec3,
        speed_max: Vec3,
    },
    InheritControlPointVelocity {
        control_point: usize,
        min: f32,
        max: f32,
    },
    Remap(Box<Remap>),
    /// Unknown initializer: ignored.
    Other,
}

impl Initializer {
    pub(crate) fn compile(init: &Value) -> Self {
        let num = |key: &str, default: f32| json_f32(init, key, default);
        let vec3 = |key: &str, default: Vec3| parse_vec3_json(init.get(key), default);
        let cp = |key: &str, default: usize| (json_u32(init, key, default as u32) as usize).min(7);
        match init.get("name").and_then(Value::as_str).unwrap_or("") {
            "lifetimerandom" => Self::Lifetime {
                min: num("min", 1.0),
                max: num("max", 5.0),
            },
            "sizerandom" => Self::Size {
                min: num("min", 10.0),
                max: num("max", 30.0),
            },
            "alpharandom" => Self::Alpha {
                min: num("min", 0.5),
                max: num("max", 1.0),
            },
            "colorrandom" => Self::Color {
                min: vec3("min", Vec3::ZERO) / 255.0,
                max: vec3("max", Vec3::splat(255.0)) / 255.0,
            },
            "velocityrandom" => Self::Velocity {
                min: vec3("min", Vec3::splat(-20.0)),
                max: vec3("max", Vec3::splat(20.0)),
            },
            "rotationrandom" => Self::Rotation {
                min: vec3("min", Vec3::ZERO),
                max: vec3("max", Vec3::new(0.0, 0.0, std::f32::consts::TAU)),
            },
            "angularvelocityrandom" => Self::AngularVelocity {
                min: vec3("min", Vec3::ZERO),
                max: vec3("max", Vec3::new(0.0, 0.0, 1.0)),
            },
            "turbulentvelocityrandom" => Self::TurbulentVelocity {
                speed: (num("speedmin", 100.0), num("speedmax", 250.0)),
                scale: num("scale", 1.0),
                offset: num("offset", 0.0),
                forward: vec3("forward", Vec3::Y).normalize_or(Vec3::Y),
                right: vec3("right", Vec3::Z).normalize_or(Vec3::Z),
                time_scale: num("timescale", 1.0),
                phase: (num("phasemin", 0.0), num("phasemax", 0.1)),
            },
            "mapsequencebetweencontrolpoints" => {
                let arc_amount = num("arcamount", 0.0);
                let arc_dir = init
                    .get("arcdirection")
                    .map(|v| parse_vec3_json(Some(v), Vec3::ZERO))
                    .filter(|d| *d != Vec3::ZERO);
                Self::SequenceBetween {
                    count: json_u32(init, "count", 1).max(1),
                    start: cp("controlpointstart", 0),
                    end: cp("controlpointend", 1),
                    bounds: bounds(init),
                    mirror: mirror(init),
                    arc: (arc_amount != 0.0).then_some((arc_amount, arc_dir)),
                    size_reduction: num("sizereductionamount", 0.0).clamp(0.0, 1.0),
                }
            }
            "mapsequencearoundcontrolpoint" => Self::SequenceAround {
                control_point: cp("controlpoint", 0),
                count: json_u32(init, "count", 1).max(1),
                bounds: bounds(init),
                mirror: mirror(init),
                axis: vec3("axis", Vec3::Z).normalize_or(Vec3::Z),
                speed_min: vec3("speedmin", Vec3::ZERO),
                speed_max: vec3("speedmax", Vec3::splat(100.0)),
            },
            "inheritcontrolpointvelocity" => Self::InheritControlPointVelocity {
                control_point: cp("controlpoint", 0),
                min: num("min", num("speedmin", 1.0)),
                max: num("max", num("speedmax", 1.0)),
            },
            "remapinitialvalue" => Remap::compile(init)
                .map(|r| Self::Remap(Box::new(r)))
                .unwrap_or(Self::Other),
            _ => Self::Other,
        }
    }
}

/// `bounds` of a sequence initializer: the used part of the line or circle, 0..1.
fn bounds(v: &Value) -> (f32, f32) {
    let b = parse_vec3_json(v.get("bounds"), Vec3::new(0.0, 1.0, 0.0));
    (b.x, b.y)
}

/// Sequence initializers run back and forth instead of restarting.
fn mirror(v: &Value) -> bool {
    v.get("mirror").and_then(Value::as_bool).unwrap_or(false)
        || ["limitbehavior", "behavior"].iter().any(|k| {
            v.get(k)
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("mirror"))
        })
}

/// Position `k` of a sequence of `count` steps as 0..1. A `closed` sequence (a line) reaches
/// both ends; an open one (a circle) stops one step short of where it started.
fn sequence_fraction(k: u32, count: u32, mirror: bool, closed: bool) -> f32 {
    if count <= 1 {
        return 0.0;
    }
    if mirror {
        let period = 2 * (count - 1);
        let i = k % period;
        let j = if i < count { i } else { period - i };
        return j as f32 / (count - 1) as f32;
    }
    let i = k % count;
    if closed {
        i as f32 / (count - 1) as f32
    } else {
        i as f32 / count as f32
    }
}

/// Direction for `turbulentvelocityrandom`: a smooth noise field sampled at the spawn point.
#[allow(clippy::too_many_arguments)]
fn turbulent_direction(
    position: Vec3,
    time: f32,
    time_scale: f32,
    phase: f32,
    scale: f32,
    offset: f32,
    forward: Vec3,
    right: Vec3,
    flat: bool,
) -> Vec3 {
    let t = wrap_turbulence_time(time_scale, time) + phase;
    let q = position * 0.01 + Vec3::new(t, t * 0.7, t * 1.3);
    let mut dir = noise_field(q);
    if flat {
        dir.z = 0.0;
    }
    dir = dir.normalize_or(forward);
    // `scale` 0 keeps to `forward`, 1 and above allow every direction; in between the angle
    // from `forward` shrinks (a cone of `scale * pi`, still spread across it).
    if scale < 1.0 {
        let angle = dir.dot(forward).clamp(-1.0, 1.0).acos() * scale.max(0.0);
        let side = (dir - forward * dir.dot(forward)).normalize_or_zero();
        dir = forward * angle.cos() + side * angle.sin();
    }
    if offset != 0.0 {
        dir = glam::Quat::from_axis_angle(right, offset) * dir;
    }
    if flat {
        dir.z = 0.0;
    }
    dir.normalize_or(forward)
}

/// A cheap smooth vector field (not divergence free, which a spawn direction does not need).
fn noise_field(q: Vec3) -> Vec3 {
    Vec3::new(
        (q.y * 1.31 + (q.z * 0.73).sin() * 2.0).sin() + (q.z * 1.7 + 1.3).cos(),
        (q.z * 1.13 + (q.x * 0.91).sin() * 2.0).sin() + (q.x * 1.5 + 2.1).cos(),
        (q.x * 1.27 + (q.y * 0.67).sin() * 2.0).sin() + (q.y * 1.9 + 0.7).cos(),
    )
}

/// What `remapvalue` / `remapinitialvalue` read.
#[derive(Debug, Clone, Copy, PartialEq)]
enum RemapInput {
    /// Seconds since the system started.
    SystemTime,
    /// Particle age as a fraction of its lifetime.
    LifetimeFraction,
    /// Particle lifetime in seconds.
    Lifetime,
    /// Particle age in seconds.
    Age,
    DistanceToControlPoint,
    Speed,
    Velocity,
    Position,
    Size,
    Alpha,
    /// A stable random value per particle.
    Random,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum RemapOutput {
    Size,
    Alpha,
    Lifetime,
    Velocity,
    Color,
    Rotation,
    AngularVelocity,
    Position,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum RemapOp {
    Assign,
    Multiply,
    Add,
    Subtract,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum RemapTransform {
    None,
    Sine,
    Square,
    Saw,
    Triangle,
    Noise,
    Fbm,
}

/// Maps a particle or system value from an input range onto a particle property.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Remap {
    input: RemapInput,
    /// How a vector input becomes one number: 0..=2 an axis, 3 sum, 4 average, 5 max, 6 min.
    input_component: u8,
    output: RemapOutput,
    /// Axis written of a vector output (`None`: all).
    output_component: Option<usize>,
    input_range: (f32, f32),
    output_range: (f32, f32),
    clamp_input: bool,
    clamp_output: bool,
    op: RemapOp,
    transform: RemapTransform,
    transform_scale: f32,
    octaves: u32,
    control_point: usize,
}

impl Remap {
    /// `None` when the input or output is not one this renderer knows.
    fn compile(v: &Value) -> Option<Self> {
        let key = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .map(|s| s.to_ascii_lowercase().replace(['_', ' '], ""))
        };
        let flag = |k: &str| match v.get(k) {
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => *n != 0.0,
            _ => false,
        };
        let input = match key("input")?.as_str() {
            "particlesystemtime" | "systemtime" | "time" | "runtime" => RemapInput::SystemTime,
            "particlelifetime" | "lifetimefraction" | "normalizedlifetime" | "lifetimepos" => {
                RemapInput::LifetimeFraction
            }
            "lifetime" => RemapInput::Lifetime,
            "age" | "particleage" => RemapInput::Age,
            "distancetocontrolpoint" | "controlpointdistance" => RemapInput::DistanceToControlPoint,
            "speed" => RemapInput::Speed,
            "velocity" => RemapInput::Velocity,
            "position" => RemapInput::Position,
            "size" => RemapInput::Size,
            "alpha" | "opacity" => RemapInput::Alpha,
            "random" => RemapInput::Random,
            _ => return None,
        };
        let output = match key("output")?.as_str() {
            "size" => RemapOutput::Size,
            "alpha" | "opacity" => RemapOutput::Alpha,
            "lifetime" => RemapOutput::Lifetime,
            "velocity" => RemapOutput::Velocity,
            "color" | "colour" => RemapOutput::Color,
            "rotation" => RemapOutput::Rotation,
            "angularvelocity" => RemapOutput::AngularVelocity,
            "position" => RemapOutput::Position,
            _ => return None,
        };
        let input_component = match key("inputcomponent").as_deref() {
            Some("y") => 1,
            Some("z") => 2,
            Some("sum") => 3,
            Some("average") => 4,
            Some("max") => 5,
            Some("min") => 6,
            _ => 0,
        };
        let output_component = match key("outputcomponent").as_deref() {
            Some("x") => Some(0),
            Some("y") => Some(1),
            Some("z") => Some(2),
            _ => None,
        };
        let op = match v.get("operation") {
            Some(Value::Number(n)) => match *n as i64 {
                1 => RemapOp::Multiply,
                2 => RemapOp::Add,
                3 => RemapOp::Subtract,
                _ => RemapOp::Assign,
            },
            _ => match key("operation").as_deref() {
                Some("multiply" | "mul") => RemapOp::Multiply,
                Some("add") => RemapOp::Add,
                Some("subtract" | "sub") => RemapOp::Subtract,
                _ => RemapOp::Assign,
            },
        };
        const TRANSFORMS: [RemapTransform; 7] = [
            RemapTransform::None,
            RemapTransform::Sine,
            RemapTransform::Square,
            RemapTransform::Saw,
            RemapTransform::Triangle,
            RemapTransform::Noise,
            RemapTransform::Fbm,
        ];
        let transform = match v.get("transformfunction") {
            Some(Value::Number(n)) => TRANSFORMS
                .get(*n as usize)
                .copied()
                .unwrap_or(RemapTransform::None),
            _ => match key("transformfunction") {
                Some(s) if s.contains("fbm") || s.contains("organic") => RemapTransform::Fbm,
                Some(s) if s.contains("noise") || s.contains("simplex") => RemapTransform::Noise,
                Some(s) if s.contains("sin") => RemapTransform::Sine,
                Some(s) if s.contains("square") => RemapTransform::Square,
                Some(s) if s.contains("saw") => RemapTransform::Saw,
                Some(s) if s.contains("triangle") => RemapTransform::Triangle,
                _ => RemapTransform::None,
            },
        };
        Some(Self {
            input,
            input_component,
            output,
            output_component,
            input_range: (
                json_f32(v, "inputrangemin", 0.0),
                json_f32(v, "inputrangemax", 1.0),
            ),
            output_range: (
                json_f32(v, "outputrangemin", 0.0),
                json_f32(v, "outputrangemax", 1.0),
            ),
            clamp_input: flag("clampinput"),
            clamp_output: flag("clampoutput"),
            op,
            transform,
            transform_scale: json_f32(v, "transforminputscale", 1.0),
            octaves: json_u32(v, "transformoctaves", 3).clamp(1, 8),
            control_point: (json_u32(v, "controlpoint", 0) as usize).min(7),
        })
    }

    fn read(&self, p: &SingleParticle, time: f32, cps: &[Vec3; 8]) -> f32 {
        let vector = |v: Vec3| match self.input_component {
            0 => v.x,
            1 => v.y,
            2 => v.z,
            3 => v.x + v.y + v.z,
            4 => (v.x + v.y + v.z) / 3.0,
            5 => v.max_element(),
            _ => v.min_element(),
        };
        match self.input {
            RemapInput::SystemTime => time,
            RemapInput::LifetimeFraction => p.age / p.lifetime.max(0.0001),
            RemapInput::Lifetime => p.lifetime,
            RemapInput::Age => p.age,
            RemapInput::DistanceToControlPoint => p.position.distance(cps[self.control_point]),
            RemapInput::Speed => p.velocity.length(),
            RemapInput::Velocity => vector(p.velocity),
            RemapInput::Position => vector(p.position),
            RemapInput::Size => p.size,
            RemapInput::Alpha => p.alpha,
            RemapInput::Random => seeded(p.noise_seed, 31.0),
        }
    }

    /// The output-range value for a particle.
    fn value(&self, p: &SingleParticle, time: f32, cps: &[Vec3; 8]) -> f32 {
        let (lo, hi) = self.input_range;
        let span = hi - lo;
        let mut x = if span.abs() > 1e-6 {
            (self.read(p, time, cps) - lo) / span
        } else {
            0.0
        };
        if self.clamp_input {
            x = x.clamp(0.0, 1.0);
        }
        let k = x * self.transform_scale;
        let y = match self.transform {
            RemapTransform::None => x,
            // `transforminputscale` 2 fits one whole wave into the input range.
            RemapTransform::Sine => 0.5 - 0.5 * (k * std::f32::consts::PI).cos(),
            RemapTransform::Square => {
                if (k * 0.5).rem_euclid(1.0) < 0.5 {
                    0.0
                } else {
                    1.0
                }
            }
            RemapTransform::Saw => (k * 0.5).rem_euclid(1.0),
            RemapTransform::Triangle => 1.0 - (1.0 - 2.0 * (k * 0.5).rem_euclid(1.0)).abs(),
            RemapTransform::Noise => value_noise(k * 4.0),
            RemapTransform::Fbm => {
                let (mut sum, mut amp, mut freq, mut norm) = (0.0, 1.0, 4.0, 0.0);
                for _ in 0..self.octaves {
                    sum += value_noise(k * freq) * amp;
                    norm += amp;
                    amp *= 0.5;
                    freq *= 2.0;
                }
                sum / norm
            }
        };
        let (a, b) = self.output_range;
        lerp(a, b, y)
    }

    /// Writes the remapped value into the particle. `initial` also sets the spawn values that
    /// the per-step operators start from.
    fn apply(&self, p: &mut SingleParticle, time: f32, cps: &[Vec3; 8], initial: bool) {
        let v = self.value(p, time, cps);
        let (a, b) = self.output_range;
        let op = self.op;
        let clamp = |x: f32| {
            if self.clamp_output {
                x.clamp(a.min(b), a.max(b))
            } else {
                x
            }
        };
        let combine = |cur: f32| {
            clamp(match op {
                RemapOp::Assign => v,
                RemapOp::Multiply => cur * v,
                RemapOp::Add => cur + v,
                RemapOp::Subtract => cur - v,
            })
        };
        let combine3 = |cur: Vec3| match self.output_component {
            Some(i) => {
                let mut out = cur;
                out[i] = combine(cur[i]);
                out
            }
            None => Vec3::new(combine(cur.x), combine(cur.y), combine(cur.z)),
        };
        match self.output {
            RemapOutput::Size => {
                p.size = combine(p.size);
                if initial {
                    p.initial_size = p.size;
                }
            }
            RemapOutput::Alpha => {
                p.alpha = combine(p.alpha);
                if initial {
                    p.initial_alpha = p.alpha;
                }
            }
            RemapOutput::Color => {
                p.color = combine3(p.color);
                if initial {
                    p.initial_color = p.color;
                }
            }
            RemapOutput::Lifetime => p.lifetime = combine(p.lifetime).max(0.05),
            RemapOutput::Velocity => p.velocity = combine3(p.velocity),
            RemapOutput::Rotation => p.rotation = combine3(p.rotation),
            RemapOutput::AngularVelocity => p.angular_velocity = combine3(p.angular_velocity),
            RemapOutput::Position => p.position = combine3(p.position),
        }
    }
}

/// Smooth 1D value noise in 0..1.
fn value_noise(x: f32) -> f32 {
    let hash = |i: f32| ((i * 127.1).sin() * 43_758.547).fract().abs();
    let i = x.floor();
    let f = x - i;
    let s = f * f * (3.0 - 2.0 * f);
    lerp(hash(i), hash(i + 1.0), s)
}

/// What an operator sees besides the particle.
pub(crate) struct OpContext<'a> {
    pub dt: f32,
    /// Normalized particle age.
    pub life_frac: f32,
    /// System clock.
    pub time: f32,
    pub cps: &'a [Vec3; 8],
    /// Particle position before this step's operators ran.
    pub frame_start: Vec3,
}

/// Per-particle oscillation ranges (each particle picks its own values inside them).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Oscillation {
    frequency: (f32, f32),
    scale: (f32, f32),
    phase: (f32, f32),
}

impl Oscillation {
    fn compile(op: &Value, frequency_max: f32, scale: (f32, f32)) -> Self {
        let num = |key: &str, default: f32| json_f32(op, key, default);
        Self {
            frequency: (num("frequencymin", 0.0), num("frequencymax", frequency_max)),
            scale: (num("scalemin", scale.0), num("scalemax", scale.1)),
            phase: (num("phasemin", 0.0), num("phasemax", std::f32::consts::TAU)),
        }
    }

    /// `scalemin..scalemax` swept by a cosine of the particle's own frequency and phase.
    fn multiplier(&self, p: &SingleParticle, key: f32) -> f32 {
        let w = lerp(
            self.frequency.0,
            self.frequency.1,
            seeded(p.noise_seed, key),
        );
        let ph = lerp(self.phase.0, self.phase.1, seeded(p.noise_seed, key + 1.0));
        let wave = ((w * p.age + ph).cos() + 1.0) * 0.5;
        lerp(self.scale.0, self.scale.1, wave)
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
    AlphaChange {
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
    /// Each particle and axis gets its own frequency, scale and phase inside the min..max
    /// ranges (linux-wallpaperengine `createOscillatePositionOperator`).
    OscillatePosition {
        frequency: (f32, f32),
        scale: (f32, f32),
        phase: (f32, f32),
        mask: Vec3,
    },
    OscillateAlpha(Oscillation),
    OscillateSize(Oscillation),
    /// Noise force of strength `speed` (the middle of `speedmin..speedmax`).
    Turbulence {
        speed: f32,
        scale: f32,
        time_scale: f32,
        phase: f32,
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
    },
    ControlPointAttract {
        control_point: usize,
        origin: Vec3,
        scale: f32,
        threshold: f32,
    },
    CapVelocity {
        max_speed: f32,
    },
    /// Pulls particles onto a sphere of radius `distance` around a control point; `strength`
    /// 1 holds them on it exactly.
    MaintainDistance {
        control_point: usize,
        distance: f32,
        strength: f32,
    },
    /// Scales each step's movement by `1 - reduction`, `reduction` going from the inner value
    /// at `inner` to the outer value at `outer`; no effect beyond `outer`.
    ReduceMovement {
        control_point: usize,
        inner: f32,
        outer: f32,
        reduction_inner: f32,
        reduction_outer: f32,
    },
    Remap(Box<Remap>),
    /// Unknown operator: ignored.
    Other,
}

impl Operator {
    pub(crate) fn compile(op: &Value) -> Self {
        let num = |key: &str, default: f32| json_f32(op, key, default);
        let vec3 = |key: &str, default: Vec3| parse_vec3_json(op.get(key), default);
        let index = |key: &str| (op.get(key).and_then(|v| v.as_u64()).unwrap_or(0) as usize).min(7);
        match op.get("name").and_then(|v| v.as_str()).unwrap_or("") {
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
            "alphachange" => Self::AlphaChange {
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
            "oscillateposition" => Self::OscillatePosition {
                frequency: (num("frequencymin", 0.0), num("frequencymax", 5.0)),
                scale: (num("scalemin", 0.0), num("scalemax", 10.0)),
                phase: (num("phasemin", 0.0), num("phasemax", std::f32::consts::TAU)),
                mask: vec3("mask", Vec3::new(1.0, 1.0, 0.0)),
            },
            "oscillatealpha" => Self::OscillateAlpha(Oscillation::compile(op, 10.0, (0.0, 1.0))),
            "oscillatesize" => Self::OscillateSize(Oscillation::compile(op, 10.0, (0.8, 1.2))),
            "turbulence" => {
                let max = num("speedmax", 50.0);
                let min = num("speedmin", max);
                Self::Turbulence {
                    speed: (min + max) * 0.5,
                    scale: num("scale", 0.01),
                    time_scale: num("timescale", 1.0),
                    phase: (num("phasemin", 0.0) + num("phasemax", 0.0)) * 0.5,
                    mask: vec3("mask", Vec3::new(1.0, 1.0, 0.0)),
                }
            }
            "vortex" => Self::Vortex {
                control_point: index("controlpoint"),
                offset: vec3("offset", Vec3::ZERO),
                axis: vec3("axis", Vec3::Z).normalize_or_zero(),
                inner: num("distanceinner", 0.0),
                outer: num("distanceouter", 250.0),
                speed_inner: num("speedinner", 100.0),
                speed_outer: num("speedouter", 0.0),
            },
            "controlpointattract" => Self::ControlPointAttract {
                control_point: index("controlpoint"),
                origin: vec3("origin", Vec3::ZERO),
                scale: num("scale", 200.0),
                threshold: num("threshold", 512.0),
            },
            "capvelocity" => Self::CapVelocity {
                max_speed: num("maxspeed", 100.0).max(0.0),
            },
            "maintaindistancetocontrolpoint" => Self::MaintainDistance {
                control_point: index("controlpoint"),
                distance: num("distance", 100.0),
                strength: num("variablestrength", 1.0).clamp(0.0, 1.0),
            },
            "reducemovementnearcontrolpoint" => Self::ReduceMovement {
                control_point: index("controlpoint"),
                inner: num("distanceinner", 100.0),
                outer: num("distanceouter", 500.0),
                reduction_inner: num("reductioninner", 1.0),
                reduction_outer: num("reductionouter", 0.0),
            },
            "remapvalue" => Remap::compile(op)
                .map(|r| Self::Remap(Box::new(r)))
                .unwrap_or(Self::Other),
            _ => Self::Other,
        }
    }

    /// Advances one particle by one step.
    fn apply(&self, p: &mut SingleParticle, ctx: &OpContext) {
        let (dt, life_frac, time, cps) = (ctx.dt, ctx.life_frac, ctx.time, ctx.cps);
        match self {
            Self::Movement { gravity, drag } => {
                p.velocity += *gravity * dt;
                p.velocity *= (1.0 - drag * dt).max(0.0);
                p.position += p.velocity * dt;
            }
            Self::AngularMovement { drag, force } => {
                p.angular_velocity += *force * dt;
                p.angular_velocity *= (1.0 - drag * dt).max(0.0);
                p.rotation += p.angular_velocity * dt;
            }
            &Self::AlphaFade { fade_in, fade_out } => {
                let factor = if life_frac < fade_in && fade_in > 0.0 {
                    life_frac / fade_in
                } else if life_frac > fade_out && fade_out < 1.0 {
                    1.0 - (life_frac - fade_out) / (1.0 - fade_out)
                } else {
                    1.0
                };
                p.alpha *= factor.clamp(0.0, 1.0);
            }
            &Self::SizeChange {
                start,
                end,
                start_value,
                end_value,
            } => {
                p.size *= fade_value(life_frac, start, end, start_value, end_value);
            }
            &Self::AlphaChange {
                start,
                end,
                start_value,
                end_value,
            } => {
                p.alpha *= fade_value(life_frac, start, end, start_value, end_value);
            }
            &Self::ColorChange {
                start,
                end,
                start_value,
                end_value,
            } => {
                let t = ((life_frac - start) / (end - start).max(0.0001)).clamp(0.0, 1.0);
                p.color *= start_value.lerp(end_value, t);
            }
            &Self::OscillatePosition {
                frequency,
                scale,
                phase,
                mask,
            } => {
                // Velocity form of `scale * cos(freq * age + phase)`, per axis.
                let mut delta = Vec3::ZERO;
                for axis in 0..3 {
                    let k = axis as f32;
                    let w = lerp(frequency.0, frequency.1, seeded(p.noise_seed, 1.0 + k));
                    let s = lerp(scale.0, scale.1, seeded(p.noise_seed, 4.0 + k));
                    let ph = lerp(phase.0, phase.1, seeded(p.noise_seed, 7.0 + k));
                    delta[axis] = -s * w * (w * p.age + ph).sin() * dt;
                }
                p.position += delta * mask;
            }
            Self::OscillateAlpha(o) => p.alpha *= o.multiplier(p, 11.0),
            Self::OscillateSize(o) => p.size *= o.multiplier(p, 13.0),
            &Self::Turbulence {
                speed,
                scale,
                time_scale,
                phase,
                mask,
            } => {
                let t = phase + wrap_turbulence_time(time_scale, time);
                let q = p.position * scale * 2.0;
                let nx = ((q.y + t + p.noise_seed).sin() + (q.x * 0.7 - t).cos()) * 0.5;
                let ny = ((q.x + t * 1.3 + p.noise_seed).cos() - (q.y * 0.7 + t).sin()) * 0.5;
                let dir = Vec3::new(nx, ny, 0.0).normalize_or_zero();
                p.velocity += dir * mask * speed * dt;
            }
            &Self::Vortex {
                control_point,
                offset,
                axis,
                inner,
                outer,
                speed_inner,
                speed_outer,
            } => {
                let center = cps[control_point] + offset;
                let r_vec = p.position - center;
                let dist = r_vec.length().max(0.001);
                let t = ((dist - inner) / (outer - inner).max(0.001)).clamp(0.0, 1.0);
                let speed = speed_inner + (speed_outer - speed_inner) * t;
                let tangent = axis.cross(r_vec / dist).normalize_or_zero();
                p.velocity += tangent * speed * dt;
            }
            &Self::ControlPointAttract {
                control_point,
                origin,
                scale,
                threshold,
            } => {
                let center = cps[control_point] + origin;
                let to_cp = center - p.position;
                let dist = to_cp.length();
                if dist > 0.001 && dist < threshold {
                    let falloff = 1.0 - (dist / threshold);
                    p.velocity += (to_cp / dist) * scale * falloff * dt;
                }
            }
            &Self::CapVelocity { max_speed } => {
                p.velocity = p.velocity.clamp_length_max(max_speed);
            }
            &Self::MaintainDistance {
                control_point,
                distance,
                strength,
            } => {
                let center = cps[control_point];
                let dir = (p.position - center).normalize_or(Vec3::X);
                // Frame-rate independent pull: `strength` of the gap per 1/60 s.
                let k = 1.0 - (1.0 - strength).powf(dt * 60.0);
                p.position = p.position.lerp(center + dir * distance, k);
            }
            &Self::ReduceMovement {
                control_point,
                inner,
                outer,
                reduction_inner,
                reduction_outer,
            } => {
                let dist = p.position.distance(cps[control_point]);
                if dist < outer {
                    let t = ((dist - inner) / (outer - inner).max(0.001)).clamp(0.0, 1.0);
                    let keep = (1.0 - lerp(reduction_inner, reduction_outer, t)).max(0.0);
                    p.position = ctx.frame_start + (p.position - ctx.frame_start) * keep;
                }
            }
            Self::Remap(r) => r.apply(p, time, cps, false),
            Self::Other => {}
        }
    }
}

/// `start_value` before `start`, `end_value` after `end`, linear in between.
fn fade_value(life: f32, start: f32, end: f32, start_value: f32, end_value: f32) -> f32 {
    let t = ((life - start) / (end - start).max(0.0001)).clamp(0.0, 1.0);
    lerp(start_value, end_value, t)
}

pub fn parse_vec3_str(s: &str, default: Vec3) -> Vec3 {
    let mut it = s.split_whitespace().filter_map(|p| p.parse::<f32>().ok());
    match (it.next(), it.next(), it.next()) {
        (Some(x), Some(y), Some(z)) => Vec3::new(x, y, z),
        (Some(x), Some(y), None) => Vec3::new(x, y, 0.0),
        (Some(x), None, None) => Vec3::splat(x),
        _ => default,
    }
}

fn parse_vec3_json(val: Option<&Value>, default: Vec3) -> Vec3 {
    match val {
        Some(Value::String(s)) => parse_vec3_str(s, default),
        Some(Value::Number(n)) => Vec3::splat(*n as f32),
        _ => default,
    }
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// A stable value in 0..1 from a particle's `noise_seed` and a per-use key.
/// `time_scale * time` reduced by a whole number of periods of every trig term it feeds
/// (`t` and `1.3 t` are both periodic in `20 pi`), so the noise keeps its precision after days.
fn wrap_turbulence_time(time_scale: f32, time: f32) -> f32 {
    const PERIOD: f32 = 20.0 * std::f32::consts::PI;
    let v = time_scale * time;
    if !v.is_finite() {
        return 0.0;
    }
    // Short runs keep the exact original value.
    if v.abs() < PERIOD {
        return v;
    }
    (time.rem_euclid(PERIOD / time_scale.abs()) * time_scale).rem_euclid(PERIOD)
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
            age: 0.0,
            lifetime: 1.0,
            noise_seed: 0.0,
            alive: true,
            id: 1,
            trail: None,
        }
    }

    /// Runs one operator step the way `step` does: spawn values first, then the operator.
    fn run(op: &Operator, p: &mut SingleParticle, dt: f32, life_frac: f32) {
        p.alpha = p.initial_alpha;
        p.size = p.initial_size;
        p.color = p.initial_color;
        let cps = [Vec3::ZERO; 8];
        let ctx = OpContext {
            dt,
            life_frac,
            time: 0.0,
            cps: &cps,
            frame_start: p.position,
        };
        op.apply(p, &ctx);
    }

    fn compile(json: &str) -> Operator {
        Operator::compile(&Value::parse(json).unwrap())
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
    fn compiled_operators_move_and_fade_a_particle() {
        let mut p = particle();
        let gravity = compile(r#"{"name":"movement","gravity":"0 -10 0"}"#);
        run(&gravity, &mut p, 0.5, 0.0);
        assert_eq!(p.velocity, Vec3::new(0.0, -5.0, 0.0));
        assert_eq!(p.position, Vec3::new(0.0, -2.5, 0.0));

        let fade = compile(r#"{"name":"alphafade","fadeintime":0.5,"fadeouttime":0.5}"#);
        run(&fade, &mut p, 0.0, 0.25);
        assert!((p.alpha - 0.5).abs() < 1e-6);
        run(&fade, &mut p, 0.0, 0.75);
        assert!((p.alpha - 0.5).abs() < 1e-6);

        let size = compile(r#"{"name":"sizechange","startvalue":1,"endvalue":0}"#);
        run(&size, &mut p, 0.0, 0.5);
        assert!((p.size - 5.0).abs() < 1e-6);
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
    use super::wrap_turbulence_time;

    #[test]
    fn turbulence_time_wraps_without_changing_the_phase() {
        let period = 20.0 * std::f32::consts::PI;
        let small = wrap_turbulence_time(1.5, 3.0);
        assert!((small - 4.5).abs() < 1e-4);
        let big = wrap_turbulence_time(1.5, 1.0e6);
        assert!((0.0..period).contains(&big));
        assert_eq!(wrap_turbulence_time(0.0, 5.0), 0.0);
        assert_eq!(wrap_turbulence_time(-1.5, 3.0), -4.5);
        assert_eq!(wrap_turbulence_time(1.0, f32::NAN), 0.0);
    }
}

#[cfg(test)]
mod initializer_operator_tests {
    use super::*;

    fn system(json: &str) -> ParticleSystemInstance {
        ParticleSystemInstance::new(ParticleFile::from_json_str(json).unwrap())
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
            age: 0.0,
            lifetime: 1.0,
            noise_seed: 0.3,
            alive: true,
            id: 1,
            trail: None,
        }
    }

    fn ops(json: &str) -> Vec<Operator> {
        let v = Value::parse(json).unwrap();
        v.as_array()
            .unwrap()
            .iter()
            .map(Operator::compile)
            .collect()
    }

    /// One step of `ops` the way the system runs them.
    fn run(ops: &[Operator], p: &mut SingleParticle, dt: f32, life_frac: f32, cps: &[Vec3; 8]) {
        p.alpha = p.initial_alpha;
        p.size = p.initial_size;
        p.color = p.initial_color;
        let ctx = OpContext {
            dt,
            life_frac,
            time: 0.0,
            cps,
            frame_start: p.position,
        };
        for op in ops {
            op.apply(p, &ctx);
        }
    }

    const NO_CPS: [Vec3; 8] = [Vec3::ZERO; 8];

    fn close(a: Vec3, b: Vec3) -> bool {
        (a - b).length() < 1e-3
    }

    #[test]
    fn sequences_walk_their_steps() {
        let line: Vec<f32> = (0..6)
            .map(|k| sequence_fraction(k, 5, false, true))
            .collect();
        assert_eq!(line, [0.0, 0.25, 0.5, 0.75, 1.0, 0.0]);
        let mirrored: Vec<f32> = (0..7)
            .map(|k| sequence_fraction(k, 3, true, true))
            .collect();
        assert_eq!(mirrored, [0.0, 0.5, 1.0, 0.5, 0.0, 0.5, 1.0]);
        let circle: Vec<f32> = (0..5)
            .map(|k| sequence_fraction(k, 4, false, false))
            .collect();
        assert_eq!(circle, [0.0, 0.25, 0.5, 0.75, 0.0]);
        assert_eq!(sequence_fraction(9, 1, false, true), 0.0);
    }

    #[test]
    fn map_sequence_between_control_points_lines_particles_up() {
        let mut sys = system(
            r#"{"maxcount":3,"controlpoint":[{"id":0,"offset":"0 0 0"},{"id":1,"offset":"100 20 0"}],
                "emitter":[{"name":"sphererandom","rate":0,"instantaneous":3,"distancemin":0,"distancemax":0}],
                "initializer":[{"name":"mapsequencebetweencontrolpoints","count":3,
                                "sizereductionamount":1},
                               {"name":"lifetimerandom","min":9,"max":9}]}"#,
        );
        sys.step(0.01, Vec3::ZERO);
        let xs: Vec<Vec3> = sys.particles.iter().map(|p| p.position).collect();
        assert!(close(xs[0], Vec3::ZERO));
        assert!(close(xs[1], Vec3::new(50.0, 10.0, 0.0)));
        assert!(close(xs[2], Vec3::new(100.0, 20.0, 0.0)));
        // Full size in the middle, none at the control points.
        assert!(sys.particles[0].size.abs() < 1e-4);
        assert!(sys.particles[1].size > 9.0);
    }

    #[test]
    fn map_sequence_arc_bends_the_middle_sideways() {
        let mut sys = system(
            r#"{"maxcount":3,"controlpoint":[{"id":1,"offset":"100 0 0"}],
                "emitter":[{"name":"sphererandom","rate":0,"instantaneous":3,"distancemin":0,"distancemax":0}],
                "initializer":[{"name":"mapsequencebetweencontrolpoints","count":3,"arcamount":0.5}]}"#,
        );
        sys.step(0.01, Vec3::ZERO);
        let mid = sys.particles[1].position;
        assert!(close(mid, Vec3::new(50.0, 25.0, 0.0)), "{mid}");
        assert!(close(sys.particles[2].position, Vec3::new(100.0, 0.0, 0.0)));
    }

    #[test]
    fn map_sequence_around_control_point_sends_particles_outwards() {
        let mut sys = system(
            r#"{"maxcount":4,"emitter":[{"name":"sphererandom","rate":0,"instantaneous":4,"distancemin":10,"distancemax":10}],
                "initializer":[{"name":"mapsequencearoundcontrolpoint","count":4,
                                "speedmin":"0 10 0","speedmax":"0 10 0"}]}"#,
        );
        sys.step(0.01, Vec3::ZERO);
        let expected = [Vec3::X, Vec3::Y, -Vec3::X, -Vec3::Y];
        for (p, dir) in sys.particles.iter().zip(expected) {
            assert!(close(p.velocity, dir * 10.0), "{}", p.velocity);
            // The emitter distance is the circle's radius.
            assert!(close(p.position, dir * 10.0), "{}", p.position);
        }
    }

    #[test]
    fn turbulent_velocity_stays_on_forward_at_scale_zero_and_in_plane() {
        let mut sys = system(
            r#"{"maxcount":50,"emitter":[{"name":"sphererandom","rate":0,"instantaneous":50,"distancemin":0,"distancemax":300}],
                "initializer":[{"name":"turbulentvelocityrandom","scale":0,"speedmin":40,"speedmax":40}]}"#,
        );
        sys.step(0.01, Vec3::ZERO);
        assert_eq!(sys.particles.len(), 50);
        for p in &sys.particles {
            assert!(
                close(p.velocity, Vec3::new(0.0, 40.0, 0.0)),
                "{}",
                p.velocity
            );
        }
        let mut wide = system(
            r#"{"maxcount":50,"emitter":[{"name":"sphererandom","rate":0,"instantaneous":50,"distancemin":0,"distancemax":300}],
                "initializer":[{"name":"turbulentvelocityrandom","phasemax":6}]}"#,
        );
        wide.step(0.01, Vec3::ZERO);
        let mut spread = false;
        for p in &wide.particles {
            let speed = p.velocity.length();
            assert!((100.0 - 1e-3..=250.0 + 1e-3).contains(&speed), "{speed}");
            assert_eq!(p.velocity.z, 0.0);
            spread |= p.velocity.y < 0.0;
        }
        assert!(spread, "scale 1 allows directions away from forward");
    }

    #[test]
    fn inherit_control_point_velocity_follows_the_cursor() {
        let mut sys = system(
            r#"{"maxcount":10,"controlpoint":[{"id":1,"locktopointer":true}],
                "emitter":[{"name":"sphererandom","rate":10,"distancemin":0,"distancemax":0}],
                "initializer":[{"name":"inheritcontrolpointvelocity","controlpoint":1,"min":0.5,"max":0.5}]}"#,
        );
        sys.step(0.1, Vec3::new(500.0, 0.0, 0.0));
        // The first step only places the control point.
        assert!(close(sys.particles[0].velocity, Vec3::ZERO));
        sys.step(0.1, Vec3::new(510.0, 0.0, 0.0));
        assert!(close(sys.particles[1].velocity, Vec3::new(50.0, 0.0, 0.0)));
    }

    #[test]
    fn remap_initial_value_maps_distance_to_size() {
        let mut sys = system(
            r#"{"maxcount":5,"emitter":[{"name":"sphererandom","rate":0,"instantaneous":5,"distancemin":50,"distancemax":50}],
                "initializer":[{"name":"remapinitialvalue","input":"distancetocontrolpoint","output":"size",
                                "inputrangemin":0,"inputrangemax":100,"outputrangemin":0,"outputrangemax":10}]}"#,
        );
        sys.step(0.01, Vec3::ZERO);
        for p in &sys.particles {
            assert!((p.size - 5.0).abs() < 1e-3 && (p.initial_size - 5.0).abs() < 1e-3);
        }
        let r = Remap::compile(
            &Value::parse(
                r#"{"input":"lifetime","output":"alpha","operation":"multiply",
                              "outputrangemin":0,"outputrangemax":1,"transformfunction":"sine",
                              "transforminputscale":2}"#,
            )
            .unwrap(),
        )
        .unwrap();
        let mut p = particle();
        p.lifetime = 0.5;
        // Half way through one whole sine wave: the top.
        assert!((r.value(&p, 0.0, &NO_CPS) - 1.0).abs() < 1e-5);
        assert!(
            Remap::compile(&Value::parse(r#"{"input":"nope","output":"size"}"#).unwrap()).is_none()
        );
    }

    #[test]
    fn new_operators_compile_with_wallpaper_engine_defaults() {
        let o = ops(
            r#"[{"name":"alphachange"},{"name":"oscillatealpha"},{"name":"oscillatesize"},
                {"name":"capvelocity","maxspeed":5}]"#,
        );
        assert_eq!(
            o[0],
            Operator::AlphaChange {
                start: 0.0,
                end: 1.0,
                start_value: 1.0,
                end_value: 0.0
            }
        );
        let tau = std::f32::consts::TAU;
        assert_eq!(
            o[1],
            Operator::OscillateAlpha(Oscillation {
                frequency: (0.0, 10.0),
                scale: (0.0, 1.0),
                phase: (0.0, tau)
            })
        );
        assert_eq!(
            o[2],
            Operator::OscillateSize(Oscillation {
                frequency: (0.0, 10.0),
                scale: (0.8, 1.2),
                phase: (0.0, tau)
            })
        );
        assert_eq!(o[3], Operator::CapVelocity { max_speed: 5.0 });
    }

    #[test]
    fn fades_and_oscillators_combine_without_compounding() {
        let o = ops(r#"[{"name":"alphafade","fadeintime":0.5,"fadeouttime":0.5},
                {"name":"oscillatealpha","frequencymin":0,"frequencymax":0,"phasemin":0,"phasemax":0,
                 "scalemin":0.2,"scalemax":0.4},
                {"name":"alphachange","startvalue":1,"endvalue":0},
                {"name":"oscillatesize","frequencymin":0,"frequencymax":0,"phasemin":3.14159265,"phasemax":3.14159265}]"#);
        let mut p = particle();
        // Run many steps: a value that multiplied itself would shrink each time.
        for _ in 0..5 {
            run(&o, &mut p, 0.01, 0.25, &NO_CPS);
        }
        // fade 0.5 * oscillate 0.4 (cos 0 is the top of the wave) * change 0.75
        assert!((p.alpha - 0.5 * 0.4 * 0.75).abs() < 1e-5, "{}", p.alpha);
        // cos(pi) is the bottom of the wave: scalemin 0.8.
        assert!((p.size - 8.0).abs() < 1e-3, "{}", p.size);
    }

    #[test]
    fn cap_maintain_and_reduce_shape_movement() {
        let mut p = particle();
        p.velocity = Vec3::new(300.0, 400.0, 0.0);
        run(
            &ops(r#"[{"name":"capvelocity","maxspeed":50}]"#),
            &mut p,
            0.1,
            0.0,
            &NO_CPS,
        );
        assert!((p.velocity.length() - 50.0).abs() < 1e-3);

        let mut p = particle();
        p.position = Vec3::new(10.0, 0.0, 0.0);
        let keep = ops(r#"[{"name":"maintaindistancetocontrolpoint","distance":80}]"#);
        run(&keep, &mut p, 0.016, 0.0, &NO_CPS);
        assert!(close(p.position, Vec3::new(80.0, 0.0, 0.0)));

        let reduce = ops(
            r#"[{"name":"movement"},{"name":"reducemovementnearcontrolpoint","controlpoint":2,
                 "distanceinner":50,"distanceouter":150,"reductioninner":1,"reductionouter":0.5}]"#,
        );
        let mut cps = NO_CPS;
        cps[2] = Vec3::new(1000.0, 0.0, 0.0);
        let mut far = particle();
        far.velocity = Vec3::new(100.0, 0.0, 0.0);
        run(&reduce, &mut far, 0.1, 0.0, &cps);
        assert!(close(far.position, Vec3::new(10.0, 0.0, 0.0)));
        let mut near = particle();
        near.position = cps[2];
        near.velocity = Vec3::new(100.0, 0.0, 0.0);
        run(&reduce, &mut near, 0.1, 0.0, &cps);
        assert!(
            close(near.position, cps[2]),
            "inside the inner circle movement stops"
        );
        let mut mid = particle();
        mid.position = cps[2] - Vec3::new(100.0, 0.0, 0.0);
        mid.velocity = Vec3::new(0.0, 100.0, 0.0);
        run(&reduce, &mut mid, 0.1, 0.0, &cps);
        // About half way between the circles: reduction about 0.75, so a quarter of the step.
        assert!(
            close(mid.position, cps[2] + Vec3::new(-100.0, 2.525, 0.0)),
            "{}",
            mid.position
        );
    }

    #[test]
    fn remap_value_operator_updates_every_step() {
        let o = ops(
            r#"[{"name":"remapvalue","input":"particlelifetime","output":"size","operation":"multiply",
                 "outputrangemin":1,"outputrangemax":3}]"#,
        );
        let mut p = particle();
        p.age = 0.5;
        run(&o, &mut p, 0.01, 0.5, &NO_CPS);
        run(&o, &mut p, 0.01, 0.5, &NO_CPS);
        assert!((p.size - 20.0).abs() < 1e-4);
    }

    #[test]
    fn initializers_are_parsed_once_per_file() {
        let file = ParticleFile::from_json_str(
            r#"{"maxcount":1,"initializer":[{"name":"sizerandom","min":3,"max":3},{"name":"nope"}]}"#,
        )
        .unwrap();
        let a = file.compiled();
        assert!(std::sync::Arc::ptr_eq(&a, &file.compiled()));
        assert_eq!(a.initializers[0], Initializer::Size { min: 3.0, max: 3.0 });
        assert_eq!(a.initializers[1], Initializer::Other);
    }
}
