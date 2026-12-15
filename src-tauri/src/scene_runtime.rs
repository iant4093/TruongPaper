//! Per-monitor scene loop glue: `truongpaper_renderer::SceneGraph` + `truongpaper_scenescript`
//! property scripts + camera parallax/shake + particles + sound-layer plans.
//!
//! `truongpaper-renderer` and `truongpaper-scenescript` do not depend on each other, so the frame
//! step lives here. Everything is device-free; GPU drawing (`SceneRenderer::render`) and audio
//! playback (`SceneSoundPlayer::play_plans`) are driven by the caller.
//!
//! Frame order ([`SceneRuntime::step`]):
//! 1. push graph layer state into `thisLayer` objects that changed on the host side,
//! 2. `set_input_state` + `step_frame` (`update(value)` of every property script),
//! 3. pull `thisLayer` writes back into the graph (`apply_layer_state`),
//! 4. apply each slot's returned value (`apply_script_output`; slot results win),
//! 5. step the camera (parallax / shake) and particles.
//!
//! [`SceneScriptEngine`] wraps a QuickJS runtime: it is `Send`, but not safe for simultaneous
//! use from multiple threads. Ownership transfers between threads (scene-load worker → render
//! thread, and drop on the reaper thread) only at quiescent boundaries where no script is
//! running — never concurrent use.

use std::collections::{HashMap, HashSet};
use truongpaper_audio::SoundLayerPlan;
use truongpaper_renderer::{
    CameraState, DiagnosticsLog, SceneGraph, SceneLayer, SceneLayerKind, ScriptProperty,
};
use truongpaper_scenescript::{
    CursorEventKind, FrameInput, InputState, LayerState, SceneLayers, SceneScriptEngine,
    HANDLER_ERROR_STRIKES, LOAD_BUDGET,
};
use truongpaper_we_formats::WeVirtualFileSystem;

/// Scene-time with only timer-active slots left and no output from them before
/// the timer-active record is dropped (slow handler disables stop their timers
/// in the engine, so an idle record must not keep stepping forever).
const TIMER_ACTIVE_IDLE_CAP_SECS: f32 = 30.0;

/// Context a [`SceneRuntime::drop_disabled_slots`] call observed a disable in,
/// recorded per slot for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisableContext {
    /// Frame step (`update`): engine separates throwers (`failed_slots`) from
    /// frame-budget slow slots here.
    Frame,
    /// Cursor dispatch (the engine's internal handler probe rides
    /// along with the dispatch itself).
    Cursor,
    /// `scriptProperties` update handler.
    ScriptProps,
    /// `applyUserProperties` handler.
    ApplyUserProperties,
    /// Layer exchange (`changed_layers` collect / `sync_layer_states` sync)
    /// trap: the throwing slot is struck via the engine's read path (see
    /// `strike_layer_exchange`) and its timers keep running (the engine
    /// disables it without stopping timers), so it is timer-active.
    LayerExchange,
}

/// `input.cursorWorldPosition` for a cursor in `[0,1]` with a top-left origin:
/// `(x * scene_w, (1 - y) * scene_h, 0)`.
pub fn cursor_world_position(cursor_norm: [f32; 2], scene_size: [f32; 2]) -> [f32; 3] {
    let [x, y] = finite_cursor(cursor_norm);
    [x * scene_size[0], (1.0 - y) * scene_size[1], 0.0]
}

/// `input.cursorScreenPosition`: `(x * monitor_w, y * monitor_h)`.
pub fn cursor_screen_position(cursor_norm: [f32; 2], monitor_size: [f32; 2]) -> [f32; 2] {
    let [x, y] = finite_cursor(cursor_norm);
    [x * monitor_size[0], y * monitor_size[1]]
}

/// Parses a stringified vector (`"x y z"`, `"x,y,z"` or `"[x, y, z]"` — the forms
/// `property_value_string` produces) into its finite components.
fn parse_vec_components(value: &str, count: usize) -> Option<Vec<f32>> {
    let trimmed = value.trim().trim_matches('"');
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let parts: Vec<f32> = inner
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<f32>())
        .collect::<Result<_, _>>()
        .ok()?;
    (parts.len() == count && parts.iter().all(|n| n.is_finite())).then_some(parts)
}

/// Syncs a slot's engine `currentValue` with the *typed* value for its property kind,
/// via the engine's typed JSON setter (`serde_json::Value`): `visible` as a boolean,
/// alpha/brightness as a JS number, text as the raw string (never coerced), and vectors
/// as JSON arrays (`[x, y, z]` / `[x, y]`), which the engine hands to `update` as real
/// `Vec3`/`Vec2` instances — instead of inferring bool/number/string from the string
/// form, which mistyped vectors and numeric/boolean-looking text.
fn set_slot_typed(
    engine: &SceneScriptEngine,
    slot: &str,
    prop: ScriptProperty,
    value: &str,
) -> anyhow::Result<()> {
    match prop {
        ScriptProperty::Visible => engine.set_slot_bool(slot, slot_bool_value(value)),
        ScriptProperty::Alpha | ScriptProperty::Brightness => {
            let number = value
                .trim()
                .trim_matches('"')
                .parse::<f32>()
                .ok()
                .filter(|n| n.is_finite());
            match number {
                Some(n) => engine.set_slot_value(slot, serde_json::json!(f64::from(n))),
                None => engine.set_slot_value(slot, serde_json::Value::String(value.to_string())),
            }
        }
        ScriptProperty::Text => {
            engine.set_slot_value(slot, serde_json::Value::String(value.to_string()))
        }
        ScriptProperty::Origin
        | ScriptProperty::Scale
        | ScriptProperty::Angles
        | ScriptProperty::Color => match parse_vec_components(value, 3) {
            Some(c) => engine.set_slot_value(slot, serde_json::json!([c[0], c[1], c[2]])),
            None => engine.set_slot_value(slot, serde_json::Value::String(value.to_string())),
        },
        ScriptProperty::Size => match parse_vec_components(value, 2) {
            Some(c) => engine.set_slot_value(slot, serde_json::json!([c[0], c[1]])),
            None => engine.set_slot_value(slot, serde_json::Value::String(value.to_string())),
        },
    }
}

/// Boolean reading of a stringified script return (`"true"`/`"false"` or a number, the
/// forms `apply_script_output` accepts for `visible`).
fn slot_bool_value(value: &str) -> bool {
    match value.trim().trim_matches('"') {
        "true" => true,
        "false" => false,
        // NaN parses as an f32 but is not a truthy number: it must read
        // as false, not as "non-zero" (`NaN != 0.0` is true).
        other => other.parse::<f32>().is_ok_and(|n| n != 0.0 && !n.is_nan()),
    }
}

fn finite_cursor(c: [f32; 2]) -> [f32; 2] {
    let f = |v: f32| if v.is_finite() { v } else { 0.5 };
    [f(c[0]), f(c[1])]
}

/// The property kind whose initial-value typing a slot gets: an
/// `effectvisible.<n>` slot is a boolean (its result drives effect
/// visibility via [`slot_bool_value`]), so its authored `"true"`/`"false"`
/// initial must parse as a real JS boolean — as a generic constant it
/// fell through to a JS *string* (`"false"` is truthy), and scripts
/// branching on the initial value misbehaved until their first update.
fn initial_prop_for_slot(property: &str, prop: Option<ScriptProperty>) -> Option<ScriptProperty> {
    if property
        .strip_prefix("effectvisible.")
        .is_some_and(|n| n.parse::<usize>().is_ok())
    {
        Some(ScriptProperty::Visible)
    } else {
        prop
    }
}

/// Whether a slot disabled by the re-strike syncs of layer `name` is that
/// layer's wedger: the candidates are recorded per victim layer from its
/// single-layer syncs only (see `push_layers`), and the wedger is a
/// *non-owner* slot among them. The exclusion is the victim's owner slot
/// only (`owner_slot`, captured before the strikes drained anything): a
/// slot on the *same* layer but a different property can be the freezer of
/// a multi-slot layer — excluding every same-layer slot meant such a
/// freeze was never attributed and the layer bailed every frame. A
/// disable recorded for a different layer, or the victim's own owner (a
/// self-freeze, accepted via the no-enabled-owner branch), never counts.
fn wedger_disabled_for(
    candidates: &HashMap<String, Vec<String>>,
    name: &str,
    owner_slot: Option<&str>,
) -> bool {
    candidates
        .get(name)
        .is_some_and(|slots| slots.iter().any(|slot| Some(slot.as_str()) != owner_slot))
}

/// JS expression for a slot's initial value: `register_property_script` evaluates it as code.
fn initial_value_expr(prop: Option<ScriptProperty>, raw: &str) -> String {
    // Trimming is only for the numeric/boolean/vector spellings below:
    // a Text property (and any unparsable string constant) keeps its
    // authored leading/trailing whitespace as content.
    let trimmed = raw.trim();
    // String constants keep the untrimmed authored value.
    let js_string = || serde_json::to_string(raw).unwrap_or_else(|_| "\"\"".into());
    // Vector string form: the Vec constructors split the string on
    // whitespace only, so a comma-authored vector (`"960,540,0"`) read
    // as one NaN token — normalize commas to spaces (the separators
    // are equivalent spellings of the same vector) before encoding.
    let vec_js_string =
        || serde_json::to_string(&trimmed.replace(',', " ")).unwrap_or_else(|_| "\"\"".into());
    match prop {
        Some(
            ScriptProperty::Origin
            | ScriptProperty::Scale
            | ScriptProperty::Angles
            | ScriptProperty::Color,
        ) => format!("new Vec3({})", vec_js_string()),
        Some(ScriptProperty::Size) => format!("new Vec2({})", vec_js_string()),
        Some(ScriptProperty::Alpha | ScriptProperty::Brightness) => trimmed
            .trim_matches('"')
            .parse::<f32>()
            .ok()
            .filter(|n| n.is_finite())
            .map_or_else(|| "0".to_string(), |n| format!("{n}")),
        Some(ScriptProperty::Text) => js_string(),
        // Delegate to `slot_bool_value` (the same reading script
        // returns get): `NaN` parses as an f32 but is not a truthy
        // number, so it must read false here too — the previous local
        // `parse != Ok(0.0)` check called NaN visible.
        Some(ScriptProperty::Visible) => slot_bool_value(trimmed.trim_matches('"')).to_string(),
        // Effect constants: `0.3` is a number, `"1 0 0"` a `Vec2`/`Vec3`/`Vec4`
        // (comma separators are equivalent: `"1,0,0"` is the same vector).
        None => {
            let nums: Option<Vec<f32>> = trimmed
                .trim_matches('"')
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|p| !p.is_empty())
                .map(|p| p.parse::<f32>().ok().filter(|n| n.is_finite()))
                .collect();
            match nums.as_deref() {
                Some([n]) => format!("{n}"),
                Some(v @ [_, _]) => format!("new Vec2({}, {})", v[0], v[1]),
                Some(v @ [_, _, _]) => format!("new Vec3({}, {}, {})", v[0], v[1], v[2]),
                Some(v @ [_, _, _, _]) => {
                    format!("new Vec4({}, {}, {}, {})", v[0], v[1], v[2], v[3])
                }
                _ => js_string(),
            }
        }
    }
}

/// Small deterministic RNG (SplitMix64) for `playbackmode: "random"` sound selection,
/// implementing `rand::RngCore` so [`SceneRuntime::sound_plans`] can delegate to
/// `truongpaper_audio::plan_scene_sounds` directly.
#[derive(Debug, Clone)]
pub struct SoundRng(u64);

impl SoundRng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// Seeded from the clock (non-deterministic).
    pub fn from_time() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        Self(nanos)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform-ish index in `0..len` (`len > 0`).
    pub fn index(&mut self, len: usize) -> usize {
        (self.next_u64() % len.max(1) as u64) as usize
    }
}

impl rand::RngCore for SoundRng {
    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    fn next_u64(&mut self) -> u64 {
        self.next_u64()
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for chunk in dest.chunks_mut(8) {
            let bytes = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
        self.fill_bytes(dest);
        Ok(())
    }
}

// `rand::Rng` is blanket-implemented for every `RngCore` in rand 0.8.

/// Normalizes a user-property JSON object to `{ key: value }`: `project.json`-style property
/// objects (`{ "type": .., "value": v }`) are unwrapped to `v`. Invalid JSON is returned as is
/// (the caller reports the parse error).
fn plain_properties_json(json: &str) -> String {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(json) else {
        return json.to_string();
    };
    let plain: serde_json::Map<String, serde_json::Value> = map
        .into_iter()
        .map(|(k, v)| match v {
            serde_json::Value::Object(mut o) if o.contains_key("value") => {
                (k, o.remove("value").unwrap_or_default())
            }
            other => (k, other),
        })
        .collect();
    serde_json::Value::Object(plain).to_string()
}

/// Real per-frame inputs of the last [`SceneRuntime::step`] call.
#[derive(Clone, Copy)]
struct LastInputs {
    cursor_norm: [f32; 2],
    left_down: bool,
    left_64: [f32; 64],
    right_64: [f32; 64],
}

pub struct SceneRuntime {
    graph: SceneGraph,
    engine: SceneScriptEngine,
    camera: CameraState,
    /// `(layer index, SceneScript layer name = SceneLayer::key())`, unique names only.
    script_layers: Vec<(usize, String)>,
    /// Pseudo-group layer keys registered with the engine alongside
    /// `script_layers` (see `register_scene_layers`): candidate layer
    /// names for longest-prefix slot-owner resolution, mirroring the
    /// engine's host-registered layer names.
    group_layers: Vec<String>,
    /// `(scene object index, registered key)` for each pseudo-group in
    /// `group_layers`: the mapping back to the graph node whose live
    /// transform `push_layers` re-reads for group states.
    group_objects: Vec<(usize, String)>,
    /// Last pseudo-group state pushed to (or registered with) the script
    /// context, per group key: `push_layers` compares the node's current
    /// transform against this so host/user-property group transform
    /// changes are pushed instead of leaving scripts reading the
    /// registration-time origin/scale/angles forever.
    group_synced: HashMap<String, LayerState>,
    /// Indexed candidate layer names for longest-prefix slot-owner
    /// resolution (`script_layers` + `group_layers` + `synced` keys),
    /// rebuilt by `refresh_slot_candidates` only when one of those sets
    /// changes size — never rescanned per slot/slot-query. The counts are
    /// `(script_layers.len(), group_layers.len(), synced.len())` at build
    /// time (initially all `usize::MAX`, forcing the first build);
    /// `synced` only ever gains keys, so its length tracks its key set.
    slot_candidates: HashSet<String>,
    slot_candidate_counts: (usize, usize, usize),
    /// Graph layer index each `script_layers` entry resolves to (`find_layer`, fixed at load).
    layer_idx: Vec<Option<usize>>,
    /// Layer state the script context currently holds (last push or pull).
    synced: HashMap<String, LayerState>,
    /// Layers whose script-side object was frozen by *another* script (the
    /// wedger): when the re-strike syncs disabled the wedger, the victim
    /// layer's `setField` keeps being rejected for the rest of the scene
    /// (a freeze is irreversible), so its pushes are accepted as synced
    /// instead of bailing every frame and stopping all scripts behind the
    /// victim's still-enabled owner. Recorded in `push_layers` when a
    /// non-owner slot is disabled by the failed-layer re-strikes.
    wedged_layers: Vec<String>,
    /// Last value each slot produced (the script step only reports changes).
    slot_values: HashMap<String, String>,
    registered_slots: Vec<String>,
    skipped_slots: Vec<String>,
    /// Slots dropped at run time for overrunning the frame budget repeatedly.
    disabled_slots: Vec<String>,
    /// Slots dropped for throwing on every frame (subset reported separately in diagnostics).
    failed_slots: Vec<String>,
    /// Slots disabled by the engine during `applyUserProperties` whose timers keep
    /// running in the engine (handler-throw disables never stop timers): stepping must
    /// continue for their timers even when no slot remains registered. The engine
    /// exposes no slow/throw split for handler disables, so slots disabled in a
    /// handler context (apply / cursor / scriptProperties) are tracked here
    /// conservatively. Slow disables stop their timers in the engine, so tracking
    /// one would step an idle engine forever: `timer_active_idle_secs` caps that —
    /// when no registered slot remains and stepped frames produce no slot/layer
    /// output for a long stretch, the timer-active record is dropped.
    timer_active_slots: Vec<String>,
    /// Scene-time stepped with only timer-active slots left and no output from
    /// them (see `timer_active_slots`); resets on any output, caps the record.
    /// The same clock caps `failed_slots` holding the engine open (below).
    timer_active_idle_secs: f32,
    /// Why each disabled slot was dropped, recorded at drop time from the call
    /// context that observed the disable (frame update throw / frame-budget
    /// slow, cursor probe, cursor handler, `scriptProperties` handler,
    /// `applyUserProperties` handler). Diagnostics reads this instead of
    /// inferring the cause from timer-active membership, which mislabeled
    /// cursor/scriptProps disables as `applyUserProperties` throws.
    disable_reasons: HashMap<String, &'static str>,
    /// Something other than a slot result may have written graph properties since the slots
    /// were last applied (user properties, script layer writes, animations, load).
    reapply_all: bool,
    /// Layer fields a script has written through `thisLayer` (pulled): user-property
    /// re-resolution must not push those fields back over the script's accumulated state.
    script_owned_fields: HashSet<(String, &'static str)>,
    /// Last `effectvisible.*` value applied per `(layer key, effect index)`.
    effect_visibility: HashMap<(String, usize), bool>,
    /// Bumped whenever an `effectvisible.*` result changes the graph: the renderer bakes
    /// effect visibility into its plan, and the host reloads when either the graph's
    /// `render_epoch` or this counter moves (see `desktop_host`, debounced there).
    effect_epoch: u64,
    /// The most recent real inputs seen by [`Self::step`], replayed by the settle step
    /// instead of fabricated cursor/silence values.
    last_inputs: Option<LastInputs>,
    /// Discrete cursor events whose dispatch failed at the layer push
    /// (sync trap): buffered for redelivery after the sync recovers on a
    /// later dispatch/frame instead of being dropped silently.
    pending_cursor_events: std::collections::VecDeque<(CursorEventKind, [f32; 2])>,
    /// `render_epoch` seen at the last apply.
    applied_epoch: u64,
    /// Scene-clock accumulator in f64 (cast to f32 at each use): an
    /// f32 seconds-since-load counter loses sub-frame resolution
    /// after a few hours of continuous play.
    elapsed: f64,
    paused: bool,
    time_of_day: Option<f32>,
    /// Notes merged in by the host (e.g. [`truongpaper_renderer::SceneRenderer::diagnostics`]).
    extra_diagnostics: DiagnosticsLog,
    script_stats: ScriptStats,
    /// Layer-exchange sequence (one per `step_scripts` /
    /// `apply_user_properties` / `dispatch_cursor` call, and per load
    /// exchange in `load`) and the sequence `strike_layer_exchange`
    /// last struck on: a strike re-issue that re-hangs on the very layer that
    /// just overran must not add a second overrun to the same frame.
    exchange_seq: u64,
    exchange_struck_seq: u64,
}

/// Wall-clock cost of the per-frame script step. Printed on drop when the
/// `TRUONGPAPER_SCRIPT_STATS` environment variable is set (profiling aid).
#[derive(Debug, Default, Clone, Copy)]
struct ScriptStats {
    frames: u32,
    total: std::time::Duration,
    max: std::time::Duration,
}

impl Drop for SceneRuntime {
    fn drop(&mut self) {
        let st = self.script_stats;
        if st.frames > 0 && std::env::var_os("TRUONGPAPER_SCRIPT_STATS").is_some() {
            eprintln!(
                "script_stats frames={} total_ms={:.3} avg_us={:.1} max_us={:.1}",
                st.frames,
                st.total.as_secs_f64() * 1e3,
                st.total.as_secs_f64() * 1e6 / f64::from(st.frames),
                st.max.as_secs_f64() * 1e6
            );
        }
    }
}

impl std::fmt::Debug for SceneRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SceneRuntime")
            .field("scene_path", &self.graph.scene_path)
            .field("layers", &self.graph.layers.len())
            .field("registered_slots", &self.registered_slots)
            .field("skipped_slots", &self.skipped_slots)
            .field("elapsed", &self.elapsed)
            .field("paused", &self.paused)
            .finish()
    }
}

impl SceneRuntime {
    /// Loads `scene_path` through the VFS, creates the SceneScript sandbox, registers every
    /// layer and compiles every property script (running its `init`). Scripts that fail to
    /// compile or initialize are logged and skipped; the scene still loads.
    pub fn load(
        vfs: &WeVirtualFileSystem,
        scene_path: &str,
        user_props_json: Option<&str>,
        monitor_size: [f32; 2],
    ) -> anyhow::Result<Self> {
        let graph = SceneGraph::load(vfs, scene_path, user_props_json, monitor_size.into())?;
        for w in &graph.warnings {
            tracing::warn!("scene {scene_path}: {w}");
        }
        let engine = SceneScriptEngine::new(
            graph.scene_size.x,
            graph.scene_size.y,
            monitor_size[0],
            monitor_size[1],
        )?;

        let mut seen = HashSet::new();
        let script_layers: Vec<(usize, String)> = graph
            .layers
            .iter()
            .enumerate()
            .map(|(i, l)| (i, l.key()))
            .filter(|(_, key)| seen.insert(key.clone()))
            .collect();

        let mut rt = Self {
            graph,
            engine,
            camera: CameraState::new(),
            script_layers,
            group_layers: Vec::new(),
            group_objects: Vec::new(),
            group_synced: HashMap::new(),
            slot_candidates: HashSet::new(),
            slot_candidate_counts: (usize::MAX, usize::MAX, usize::MAX),
            layer_idx: Vec::new(),
            synced: HashMap::new(),
            wedged_layers: Vec::new(),
            slot_values: HashMap::new(),
            failed_slots: Vec::new(),
            timer_active_slots: Vec::new(),
            timer_active_idle_secs: 0.0,
            disable_reasons: HashMap::new(),
            reapply_all: true,
            script_owned_fields: HashSet::new(),
            effect_visibility: HashMap::new(),
            effect_epoch: 0,
            last_inputs: None,
            pending_cursor_events: std::collections::VecDeque::new(),
            applied_epoch: 0,
            registered_slots: Vec::new(),
            skipped_slots: Vec::new(),
            disabled_slots: Vec::new(),
            elapsed: 0.0,
            paused: false,
            time_of_day: None,
            extra_diagnostics: DiagnosticsLog::default(),
            script_stats: ScriptStats::default(),
            exchange_seq: 0,
            exchange_struck_seq: u64::MAX,
        };

        rt.layer_idx = rt
            .script_layers
            .iter()
            .map(|(_, key)| rt.graph.find_layer(key))
            .collect();
        // Layers (full state), groups and hierarchy go to the script context in one call.
        rt.register_scene_layers()?;
        rt.engine.begin_load(LOAD_BUDGET);

        let initial_props = user_props_json.map(plain_properties_json);
        if let Some(json) = &initial_props {
            if let Err(err) = rt.engine.apply_user_properties(json) {
                tracing::warn!("scene {scene_path}: user properties not passed to scripts: {err}");
            }
        }

        let mut init_outputs = Vec::new();
        // Graph values before any `init` runs: afterwards, a slot whose bound property was
        // written through `thisLayer` by `init` shows the pulled value here, and the init
        // output below must not overwrite it with the stale initial return value. Covered
        // for every pulled property (brightness has no `thisLayer` counterpart).
        let mut pre_pulled: HashMap<String, String> = HashMap::new();
        for slot in rt.graph.property_scripts() {
            let Some(prop) = ScriptProperty::parse(&slot.property) else {
                continue;
            };
            if prop == ScriptProperty::Brightness {
                continue;
            }
            let layer_key = slot
                .slot_key
                .rsplit_once('/')
                .map_or(slot.layer_name.as_str(), |(k, _)| k);
            let li = if prop == ScriptProperty::Text {
                rt.graph.find_text_layer(layer_key)
            } else {
                rt.graph.find_layer(layer_key)
            };
            if let Some(value) = li.and_then(|li| rt.graph.property_value_string(li, prop)) {
                pre_pulled.insert(slot.slot_key.clone(), value);
            }
        }
        for slot in rt.graph.property_scripts() {
            // The layer key is everything before the slot's own
            // `/<property>` suffix — for effect-constant slots
            // (`effect.<e>.<p>.<name>`) that yields exactly the
            // `layer.key()` the slot key was built from, slash-
            // bearing layer names included, rather than a
            // split-at-the-last-`/` approximation.
            let layer_key = slot
                .slot_key
                .strip_suffix(&format!("/{}", slot.property))
                .unwrap_or(slot.layer_name.as_str())
                .to_string();
            let prop = ScriptProperty::parse(&slot.property);
            let raw = if slot.initial_value.trim().is_empty() {
                // A `text` slot's initial value comes from its text layer, like the
                // pre-pull above: plain `find_layer` would read a same-named picture
                // layer's empty text instead of the clock's.
                let li = if prop == Some(ScriptProperty::Text) {
                    rt.graph.find_text_layer(&layer_key)
                } else {
                    rt.graph.find_layer(&layer_key)
                };
                li.zip(prop)
                    .and_then(|(li, p)| rt.graph.property_value_string(li, p))
                    .unwrap_or_default()
            } else {
                slot.initial_value.clone()
            };
            match rt.engine.register_property_script_with_props(
                &slot.slot_key,
                &layer_key,
                &slot.script,
                &initial_value_expr(initial_prop_for_slot(&slot.property, prop), &raw),
                &slot.script_properties_json,
            ) {
                Ok(value) => {
                    rt.registered_slots.push(slot.slot_key.clone());
                    init_outputs.push((slot.slot_key, value));
                }
                Err(err) => {
                    tracing::warn!(
                        "scene {scene_path}: SceneScript '{}' skipped: {err}",
                        slot.slot_key
                    );
                    rt.skipped_slots.push(slot.slot_key);
                }
            }
        }
        // `init` may also write `thisLayer`. A pull failure degrades only the
        // failing script (recorded disabled below), never the whole scene.
        // Each load exchange bumps the sequence so its strike guard is
        // independent of the step exchange's (see `strike_layer_exchange`).
        if !rt.registered_slots.is_empty() {
            rt.exchange_seq = rt.exchange_seq.wrapping_add(1);
            rt.pull_layers_best_effort("init");
        }
        for (slot, mut value) in init_outputs {
            // `init` assigning a bound property through `thisLayer` writes the property
            // itself; `update` then receives that value, so it must not be overwritten by
            // the stale initial return. Covers every pulled property, not just `visible`:
            // the pull above already applied the written values to the graph.
            if let Some((layer_key, prop_name)) = slot.rsplit_once('/') {
                if let Some(prop) = ScriptProperty::parse(prop_name) {
                    if prop != ScriptProperty::Brightness && pre_pulled.contains_key(&slot) {
                        let li = if prop == ScriptProperty::Text {
                            rt.graph.find_text_layer(layer_key)
                        } else {
                            rt.graph.find_layer(layer_key)
                        };
                        if let Some(current) =
                            li.and_then(|li| rt.graph.property_value_string(li, prop))
                        {
                            if pre_pulled.get(&slot) != Some(&current) {
                                value = current.clone();
                                // Engine `currentValue` sync for every pulled prop (not
                                // just Visible), typed per property kind, so the first
                                // `update` after load sees the pulled value instead of the
                                // stale init return. The corrected value also lands in host
                                // `slot_values` below.
                                if let Err(err) = set_slot_typed(&rt.engine, &slot, prop, &current)
                                {
                                    tracing::warn!("scene {scene_path}: {slot}: {err}");
                                }
                            }
                        }
                    }
                }
            }
            rt.slot_values.insert(slot.clone(), value.clone());
            rt.apply_slot_output(&slot, &value);
        }
        // Scripts only exist now: give each its `applyUserProperties(all values)` call, as
        // Wallpaper Engine does at load, so saved origin/scale/... settings take effect.
        // Push first: the init outputs applied above changed the graph after
        // the last sync, so the handler must see the pushed (current) layer
        // state, not the init-time snapshot — collect+push, then apply.
        if let Some(json) = &initial_props {
            if !rt.registered_slots.is_empty() && json != "{}" {
                rt.exchange_seq = rt.exchange_seq.wrapping_add(1);
                if let Err(err) = rt.push_layers() {
                    tracing::warn!(
                        "scene {scene_path}: pushing init outputs before \
                         applyUserProperties at load: {err}"
                    );
                    rt.drop_disabled_slots(DisableContext::Frame);
                }
                if let Err(err) = rt.engine.apply_user_properties(json) {
                    tracing::warn!("scene {scene_path}: applyUserProperties at load: {err}");
                }
                rt.pull_layers_best_effort("applyUserProperties at load");
            }
        }
        // Nothing plays in a wallpaper host without media integration: tell scripts so.
        if !rt.registered_slots.is_empty() {
            rt.exchange_seq = rt.exchange_seq.wrapping_add(1);
            if let Err(err) = rt.engine.dispatch_media_idle() {
                tracing::warn!("scene {scene_path}: media idle events: {err}");
            }
            rt.pull_layers_best_effort("media idle events");
        }
        rt.engine.end_load();
        rt.settle_scripts();
        Ok(rt)
    }

    /// Whether the engine should step at all: while any slot is registered, and also while
    /// only throwing-disabled slots remain — such a slot keeps its timers running in
    /// the engine, and gating on `registered_slots` alone would stop them (and the
    /// engine) for good when it was the sole slot. That covers update-throwers
    /// (`failed_slots`) and `applyUserProperties`-throwers (`timer_active_slots`, whose
    /// handler disables land in the engine's disabled list, not its failed list).
    /// Slow-disabled slots are permanently off in the engine (timers stopped, never
    /// re-enabled), so they must not hold this open: stepping the engine for them
    /// alone would spin forever doing nothing.
    fn wants_script_frames(&self) -> bool {
        !self.registered_slots.is_empty()
            || !self.failed_slots.is_empty()
            || !self.timer_active_slots.is_empty()
    }

    /// Runs one zero-length script frame so `update` outputs (text, origin, visibility) are in
    /// the graph before anything is drawn: a text layer must never show its editor placeholder.
    /// Skipped while paused (a property change must not run scripts a paused scene froze,
    /// the next real frame re-applies everything anyway) and keyed to the last real inputs
    /// seen by [`Self::step`] instead of a fabricated center cursor and silence; only before
    /// the first real frame (at load) does it fall back to those defaults.
    fn settle_scripts(&mut self) {
        if !self.wants_script_frames() || self.paused {
            return;
        }
        let (cursor, left_down, left, right) = match &self.last_inputs {
            Some(inputs) => (
                inputs.cursor_norm,
                inputs.left_down,
                inputs.left_64,
                inputs.right_64,
            ),
            None => ([0.5, 0.5], false, [0.0; 64], [0.0; 64]),
        };
        let world = cursor_world_position(cursor, self.scene_size());
        if let Err(err) = self.step_scripts(0.0, cursor, world, left_down, &left, &right) {
            tracing::warn!(
                "scene {}: SceneScript settle failed: {err}",
                self.graph.scene_path
            );
        }
    }

    pub fn graph(&self) -> &SceneGraph {
        &self.graph
    }

    /// Mutable graph access for diagnostic tools (layer isolation in `scene_probe`).
    #[doc(hidden)]
    pub fn graph_mut(&mut self) -> &mut SceneGraph {
        &mut self.graph
    }

    pub fn camera(&self) -> &CameraState {
        &self.camera
    }

    /// Seconds stepped while not paused (`engine.runtime`).
    pub fn elapsed(&self) -> f32 {
        self.elapsed as f32
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Smart Pause / user pause: while paused [`Self::step`] does nothing.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// Overrides `engine.timeOfDay` (`[0,1]`); `None` uses the script runtime's local clock.
    pub fn set_time_of_day(&mut self, time_of_day: Option<f32>) {
        self.time_of_day = time_of_day
            .filter(|t| t.is_finite())
            .map(|t| t.clamp(0.0, 1.0));
    }

    /// Short human-readable notes about content that is skipped or approximated in this scene
    /// (unsupported layers, scripts that failed to compile, plus anything added with
    /// [`Self::add_diagnostics`], such as the renderer's skipped effect passes). Deduplicated
    /// and capped at 50 entries.
    pub fn diagnostics(&self) -> Vec<String> {
        // Reserve cap room for the script notes appended below: the
        // graph log alone can already sit at the 50-entry cap, and
        // pushing the skipped/disabled notes after it silently dropped
        // them (the log's cap check). Script notes are collected first
        // and the graph part is admitted only within the remaining
        // budget, so every script note is within the cap; external
        // notes then fill whatever room is left.
        let mut script_notes: Vec<String> = Vec::new();
        for slot in &self.skipped_slots {
            script_notes.push(format!(
                "SceneScript {slot} skipped: failed to compile or start"
            ));
        }
        for slot in &self.disabled_slots {
            // Recorded cause first (see `disable_reasons`); the membership
            // inference is only a fallback for a slot dropped without one.
            let reason = self.disable_reasons.get(slot).copied().or_else(|| {
                if self.failed_slots.contains(slot) {
                    Some("its update threw on every frame")
                } else if self.timer_active_slots.contains(slot) {
                    Some("its applyUserProperties handler repeatedly exceeded its time budget or threw")
                } else {
                    Some("repeatedly exceeded its time budget")
                }
            });
            if let Some(reason) = reason {
                script_notes.push(format!("SceneScript {slot} disabled: {reason}"));
            }
        }
        // Bound the script notes themselves: the log's cap would
        // otherwise silently drop the tail when skipped/disabled
        // slots alone exceed it. Truncate to the cap minus one and
        // spend the last slot on an overflow note saying how many
        // were omitted.
        let script_total = script_notes.len();
        if script_total > truongpaper_renderer::MAX_DIAGNOSTICS {
            let keep = truongpaper_renderer::MAX_DIAGNOSTICS - 1;
            script_notes.truncate(keep);
            script_notes.push(format!(
                "… and {} more SceneScript diagnostics omitted",
                script_total - keep
            ));
        }
        // Admit the graph notes within the budget the script notes
        // leave (deduped against the script notes themselves via the
        // log), then the script notes, then external notes filling
        // any remaining room.
        let graph_budget = truongpaper_renderer::MAX_DIAGNOSTICS.saturating_sub(
            script_notes
                .len()
                .min(truongpaper_renderer::MAX_DIAGNOSTICS),
        );
        let mut log = DiagnosticsLog::default();
        log.extend(
            self.graph
                .diagnostics
                .to_vec()
                .into_iter()
                .take(graph_budget),
        );
        log.extend(script_notes);
        log.extend(self.extra_diagnostics.to_vec());
        log.to_vec()
    }

    /// Merges externally produced notes (e.g. `SceneRenderer::diagnostics()`) into
    /// [`Self::diagnostics`].
    pub fn add_diagnostics<I: IntoIterator<Item = String>>(&mut self, notes: I) {
        self.extra_diagnostics.extend(notes);
    }

    /// Replaces the externally produced notes with a fresh set (a property
    /// reload supersedes the previous renderer's notes, so stale load-time
    /// notes must not accumulate across reloads).
    pub fn replace_diagnostics<I: IntoIterator<Item = String>>(&mut self, notes: I) {
        self.extra_diagnostics = DiagnosticsLog::default();
        self.extra_diagnostics.extend(notes);
    }

    /// Slot keys whose scripts compiled and initialized.
    pub fn script_slots(&self) -> &[String] {
        &self.registered_slots
    }

    /// Slot keys whose scripts failed to compile or initialize.
    pub fn skipped_script_slots(&self) -> &[String] {
        &self.skipped_slots
    }

    /// Advances the scene by `dt` seconds. `cursor_norm` is the cursor on this monitor in
    /// `[0,1]` with a top-left origin; `left_64` / `right_64` are
    /// `AudioSpectrumFrame::{left_64, right_64}`. Returns `false` (and does nothing) while
    /// paused. Script errors (e.g. the frame budget) are logged; camera and particles still step.
    pub fn step(
        &mut self,
        dt: f32,
        cursor_norm: [f32; 2],
        left_down: bool,
        left_64: &[f32; 64],
        right_64: &[f32; 64],
    ) -> bool {
        if self.paused {
            return false;
        }
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        self.elapsed += f64::from(dt);
        self.last_inputs = Some(LastInputs {
            cursor_norm,
            left_down,
            left_64: *left_64,
            right_64: *right_64,
        });
        let world = cursor_world_position(cursor_norm, self.scene_size());
        self.graph.step_animations(self.elapsed as f32);
        if self.wants_script_frames() {
            let started = std::time::Instant::now();
            if let Err(err) =
                self.step_scripts(dt, cursor_norm, world, left_down, left_64, right_64)
            {
                tracing::warn!(
                    "scene {}: SceneScript frame failed: {err}",
                    self.graph.scene_path
                );
            }
            let took = started.elapsed();
            self.script_stats.frames += 1;
            self.script_stats.total += took;
            self.script_stats.max = self.script_stats.max.max(took);
        }
        // Parallax uses the pointer in scene orientation (y up), like cursorWorldPosition.
        let [x, y] = finite_cursor(cursor_norm);
        self.camera
            .step(dt, [x, 1.0 - y].into(), &self.graph.camera);
        self.graph.step_particles(dt, [world[0], world[1]].into());
        true
    }

    fn step_scripts(
        &mut self,
        dt: f32,
        cursor_norm: [f32; 2],
        world: [f32; 3],
        left_down: bool,
        left_64: &[f32; 64],
        right_64: &[f32; 64],
    ) -> anyhow::Result<()> {
        self.exchange_seq = self.exchange_seq.wrapping_add(1);
        // Accrue the no-output idle cap on a push failure too (like the
        // stepped-frame result below): bailing before the accrual froze the
        // clock while the push error repeated every step.
        if let Err(err) = self.push_layers() {
            self.accrue_disable_idle(dt, false);
            return Err(err);
        }
        // The sync recovered this frame: redeliver any cursor events an
        // earlier push failure buffered, before the frame step runs.
        if !self.pending_cursor_events.is_empty() {
            self.drain_pending_cursor_events();
        }
        let screen = cursor_screen_position(cursor_norm, self.graph.monitor_size.to_array());
        let step_started = std::time::Instant::now();
        let stepped = self.engine.step_frame_diff(&FrameInput {
            dt,
            runtime: self.elapsed as f32,
            cursor_world: world,
            input: Some(InputState {
                cursor_screen: screen,
                left_down,
                time_of_day: self.time_of_day,
            }),
            left_64,
            right_64,
        });
        self.drop_disabled_slots(DisableContext::Frame);
        // Idle cap for timer-active/failed-only stepping (see
        // `timer_active_slots`): output from the stepped frame proves a timer
        // fired; a long output-free stretch means the tracked disables were
        // slow ones whose timers the engine stopped, so drop the holding
        // record instead of stepping forever. Accrued on the *result* before
        // `?` propagation: an errored frame produced no output either, and
        // bailing first froze the clock while the error repeated every step.
        let produced_output = stepped
            .as_ref()
            .is_ok_and(|out| !out.slots.is_empty() || !out.layers.is_empty());
        self.accrue_disable_idle(dt, produced_output);
        // A non-hang trap out of `step_frame_diff` records no strike in the
        // engine (only its overrun path does): strike via the layer-states
        // re-issue like the pull/push paths before propagating, so a slot
        // whose update traps every frame is disabled at threshold instead
        // of aborting every step forever.
        let out = match stepped {
            Ok(out) => out,
            Err(err) => {
                // An overrun already recorded its strike inside the engine
                // (elapsed >= the frame budget): re-issuing the layer read
                // here would re-hang on the same layer and add a SECOND
                // overrun to this frame, halving the frames-to-disable.
                // Only non-hang traps (no engine strike) get the re-issue.
                if step_started.elapsed() >= truongpaper_scenescript::FRAME_BUDGET {
                    self.drop_disabled_slots(DisableContext::Frame);
                } else {
                    // Salvage this frame's `thisLayer` writes made before
                    // the trap (partial-pull, like `pull_layers`' collect
                    // trap) before striking/returning — the trap must not
                    // silently drop the whole frame's script writes.
                    // Overrun traps skip the salvage: re-reading there
                    // would re-hang on the layer that just overran.
                    self.partial_pull_layers();
                    self.strike_layer_exchange();
                }
                return Err(err);
            }
        };
        let mut changed: std::collections::HashSet<String> =
            std::collections::HashSet::with_capacity(out.slots.len());
        for (slot, value) in out.slots {
            changed.insert(slot.clone());
            self.slot_values.insert(slot, value);
        }
        // Pulled `thisLayer` writes are applied after the reported slot values and sync the
        // corresponding `slot_values` (see `apply_pulled`): a script that writes its bound
        // property through `thisLayer` and returns the old value must not have the write
        // overwritten by the re-apply below.
        self.apply_pulled(out.layers);
        // Registration order keeps multiple slots on one layer deterministic. Slot results
        // must keep winning over other writers (animations, script layer state, user
        // properties), so every slot is re-applied whenever one of those may have written the
        // graph; otherwise only the slots whose value changed are applied.
        let epoch = self.graph.render_epoch();
        let all = std::mem::take(&mut self.reapply_all)
            || self.graph.has_animations()
            || epoch != self.applied_epoch;
        self.applied_epoch = epoch;
        for slot in self.registered_slots.clone() {
            if !all && !changed.contains(&slot) {
                continue;
            }
            if let Some(value) = self.slot_values.get(&slot).cloned() {
                self.apply_slot_output(&slot, &value);
            }
        }
        Ok(())
    }

    /// Accrues one stepped frame toward the no-output cap that drops the
    /// timer-active *and* failed holding records (both keep
    /// [`Self::wants_script_frames`] open with no registered slot; neither may
    /// hold the engine stepping forever when its timers produce nothing).
    /// Any output resets the clock.
    fn accrue_disable_idle(&mut self, dt: f32, produced_output: bool) {
        if !self.registered_slots.is_empty()
            || (self.timer_active_slots.is_empty() && self.failed_slots.is_empty())
        {
            return;
        }
        if produced_output {
            self.timer_active_idle_secs = 0.0;
        } else {
            self.timer_active_idle_secs += dt;
            if self.timer_active_idle_secs >= TIMER_ACTIVE_IDLE_CAP_SECS {
                self.timer_active_slots.clear();
                self.failed_slots.clear();
                self.timer_active_idle_secs = 0.0;
            }
        }
    }

    /// Forgets slots the engine disabled (frame-budget circuit breaker).
    /// Handler contexts (`applyUserProperties`, cursor dispatch/probe,
    /// `scriptProperties` updates — handler throws keep their timers running
    /// in the engine) are recorded timer-active, so `wants_script_frames`
    /// keeps stepping for them. Frame-step disables are not (throwers are
    /// already in `failed_slots`; slow ones stop their timers in the engine).
    /// The observing context is recorded per slot for diagnostics.
    fn drop_disabled_slots(&mut self, context: DisableContext) {
        let record_timer_active = context != DisableContext::Frame;
        let failed = self.engine.take_failed_slots();
        self.failed_slots.extend(failed.iter().cloned());
        for slot in self.engine.take_disabled_slots() {
            tracing::warn!(
                "scene {}: SceneScript '{slot}' disabled after repeated frame-budget overruns",
                self.graph.scene_path
            );
            self.registered_slots.retain(|s| *s != slot);
            self.slot_values.remove(&slot);
            if record_timer_active
                && !failed.contains(&slot)
                && !self.timer_active_slots.contains(&slot)
            {
                self.timer_active_slots.push(slot.clone());
            }
            let reason = if failed.contains(&slot) {
                "its update threw on every frame"
            } else {
                match context {
                    DisableContext::Frame => "repeatedly exceeded its time budget",
                    DisableContext::Cursor => {
                        "its cursor handler repeatedly exceeded its time budget or threw"
                    }
                    DisableContext::ScriptProps => {
                        "its scriptProperties handler repeatedly exceeded its time budget or threw"
                    }
                    DisableContext::ApplyUserProperties => {
                        "its applyUserProperties handler repeatedly exceeded its time budget or threw"
                    }
                    DisableContext::LayerExchange => {
                        "its layer read/sync trapped repeatedly (collect/sync strikes)"
                    }
                }
            };
            self.disable_reasons.insert(slot.clone(), reason);
            self.disabled_slots.push(slot);
        }
    }

    /// Brings back slots the breaker disabled: a property change may be what they were waiting
    /// for, and a disabled slot otherwise stays off for the rest of the scene.
    fn reenable_disabled_slots(&mut self) {
        // Drain pending engine disables first: a slot disabled since the last
        // host drain must be recorded (unregistered, reasoned) before any
        // re-registration, or `reenable` below resurrects it over a host-side
        // record that still lists it live with its stale value.
        self.drop_disabled_slots(DisableContext::LayerExchange);
        let reenabled = self.engine.reenable_disabled_slots();
        // Only an actual re-enable resets the no-output idle clock: resetting
        // on every property change extended the cap indefinitely while no
        // slot ever came back.
        if !reenabled.is_empty() {
            self.timer_active_idle_secs = 0.0;
        }
        for (slot, value) in reenabled {
            self.disabled_slots.retain(|s| *s != slot);
            self.failed_slots.retain(|s| *s != slot);
            self.timer_active_slots.retain(|s| *s != slot);
            self.disable_reasons.remove(&slot);
            if !self.registered_slots.contains(&slot) {
                self.registered_slots.push(slot.clone());
            }
            self.slot_values.insert(slot, value);
        }
    }

    /// Applies one slot result to the graph. `effectvisible.<n>` results used to be discarded
    /// (`apply_script_output` knows only layer properties and `effect.*` constants): they now
    /// set the effect's visibility in the graph, which the renderer's plan reads on reload.
    fn apply_slot_output(&mut self, slot: &str, value: &str) -> bool {
        if let Some((layer_key, prop_name)) = slot.rsplit_once('/') {
            if let Some(effect_index) = prop_name
                .strip_prefix("effectvisible.")
                .and_then(|n| n.parse::<usize>().ok())
            {
                let visible = slot_bool_value(value);
                return self.apply_effect_visible(layer_key, effect_index, visible);
            }
        }
        self.graph.apply_script_output(slot, value)
    }

    fn apply_effect_visible(
        &mut self,
        layer_key: &str,
        effect_index: usize,
        visible: bool,
    ) -> bool {
        let Some(li) = self.graph.find_layer(layer_key) else {
            return false;
        };
        if self
            .graph
            .layers
            .get(li)
            .is_none_or(|l| effect_index >= l.effects.len())
        {
            return false;
        }
        let key = (layer_key.to_string(), effect_index);
        if self.effect_visibility.get(&key) == Some(&visible) {
            return true;
        }
        self.effect_visibility.insert(key, visible);
        self.graph.layers[li].effects[effect_index].visible =
            truongpaper_we_formats::scene_schema::UserBoundValue::Plain(visible);
        self.effect_epoch = self.effect_epoch.wrapping_add(1);
        true
    }

    /// Bumped whenever an `effectvisible.*` result changes effect visibility. The host
    /// reloads the scene renderer (debounced) when this or the graph's `render_epoch` moves.
    pub fn effect_render_epoch(&self) -> u64 {
        self.effect_epoch
    }

    /// Buffers a discrete cursor event whose layer push failed, for
    /// redelivery after the sync recovers. Bounded: the oldest event is
    /// dropped (and logged) past the cap rather than growing without limit
    /// behind a permanently trapping sync.
    fn buffer_cursor_event(&mut self, kind: CursorEventKind, cursor_norm: [f32; 2]) {
        const MAX_PENDING_CURSOR_EVENTS: usize = 32;
        if self.pending_cursor_events.len() >= MAX_PENDING_CURSOR_EVENTS {
            let dropped = self.pending_cursor_events.pop_front();
            tracing::warn!(
                "scene {}: dropping buffered cursor event {dropped:?} past the pending cap",
                self.graph.scene_path
            );
        }
        self.pending_cursor_events.push_back((kind, cursor_norm));
    }

    /// Redelivers buffered cursor events after a successful layer push.
    /// Each event is consumed by its dispatch attempt: a handler error is
    /// logged and the next event still runs, so one trapping handler
    /// cannot poison the buffer forever.
    fn drain_pending_cursor_events(&mut self) {
        while let Some((kind, cursor_norm)) = self.pending_cursor_events.pop_front() {
            let world = cursor_world_position(cursor_norm, self.scene_size());
            match self.engine.dispatch_cursor_event(kind, world[0], world[1]) {
                Ok(()) => {}
                Err(err) => {
                    tracing::warn!(
                        "scene {}: buffered cursor event redelivery failed: {err}",
                        self.graph.scene_path
                    );
                }
            }
            self.drop_disabled_slots(DisableContext::Cursor);
            self.pull_layers_best_effort("buffered cursor event");
        }
    }

    /// Forwards a desktop cursor event (`cursorMove/Down/Up/Click`) to every script.
    pub fn dispatch_cursor(
        &mut self,
        kind: CursorEventKind,
        cursor_norm: [f32; 2],
    ) -> anyhow::Result<()> {
        if self.registered_slots.is_empty() {
            return Ok(());
        }
        // One layer exchange per cursor dispatch (its push/dispatch/pull,
        // plus any buffered redelivery): bump the sequence so a strike
        // recorded by the frame step does not suppress this exchange's
        // own strike (and vice versa).
        self.exchange_seq = self.exchange_seq.wrapping_add(1);
        // Redeliver events buffered by an earlier sync failure first: the
        // push they failed on is retried here, and only a recovered sync
        // (strike already recorded inside `push_layers`) dispatches them,
        // in order, ahead of the new event.
        if !self.pending_cursor_events.is_empty() {
            match self.push_layers() {
                Ok(()) => self.drain_pending_cursor_events(),
                Err(err) => {
                    self.buffer_cursor_event(kind, cursor_norm);
                    return Err(err);
                }
            }
        }
        let world = cursor_world_position(cursor_norm, self.scene_size());
        // Single probe: `dispatch_cursor_event` probes for a handler
        // internally, so no outer `has_cursor_handler` probe here (it
        // probed twice per event and its answer could go stale between
        // the probe and the dispatch). The push/dispatch/pull below is
        // the one path for handler and handler-less events alike; the
        // engine's dispatch updates the cursor input either way.
        // A push failure (sync trap, already struck inside `push_layers`)
        // must not silently drop this discrete event: buffer it for
        // redelivery after the sync recovers and propagate the error.
        if let Err(err) = self.push_layers() {
            self.buffer_cursor_event(kind, cursor_norm);
            return Err(err);
        }
        let result = self.engine.dispatch_cursor_event(kind, world[0], world[1]);
        // A handler that overran its budget is disabled by the engine during dispatch:
        // drop it here too, not only in the frame step (timer-active, as above).
        self.drop_disabled_slots(DisableContext::Cursor);
        // Pull layers before surfacing a handler error (like the buffered
        // redelivery and `apply_user_properties` paths): the handler may have
        // written `thisLayer` fields before throwing, and propagating first
        // lost those writes — the next push would overwrite them with the
        // stale synced copies. The error still propagates afterwards.
        let pull_result = self.pull_layers();
        result?;
        pull_result?;
        Ok(())
    }

    /// Re-applies script-owned layer fields (see `script_owned_fields`) from the last synced
    /// script state after user-property re-resolution rewrote the graph layer. Fields no
    /// script wrote keep their newly resolved values, so property-bound changes still land.
    fn preserve_script_owned_layers(&mut self) {
        if self.script_owned_fields.is_empty() {
            return;
        }
        let owned: Vec<(String, &'static str)> = self
            .script_owned_fields
            .iter()
            .map(|(layer, field)| (layer.clone(), *field))
            .collect();
        let mut touched: Vec<String> = Vec::new();
        for (layer, field) in owned {
            let Some(state) = self.synced.get(&layer).cloned() else {
                continue;
            };
            match field {
                "text" => {
                    // Script-owned text only ever preserves onto a text
                    // layer (the same gate `apply_pulled` used when the
                    // field was marked owned): a same-named text layer
                    // behind a picture-first layer must not receive a
                    // non-text layer's `thisLayer.text` scratch field via
                    // the name-based `apply_layer_text` lookup.
                    let is_text = self.graph.find_layer(&layer).is_some_and(|li| {
                        matches!(self.graph.layers[li].kind, SceneLayerKind::Text { .. })
                    });
                    if is_text {
                        self.graph.apply_layer_text(&layer, &state.text);
                    }
                }
                _ => {
                    let Some(li) = self.graph.find_layer(&layer) else {
                        continue;
                    };
                    let target = &mut self.graph.layers[li];
                    // Finite fallback is the pre-write graph value:
                    // capture each field before writing, and skip the
                    // write when the synced script state is non-finite
                    // (a script `thisLayer` write of NaN/Infinity must
                    // not poison the re-resolved layer — the newly
                    // resolved graph value stands instead).
                    let finite3 = |v: [f32; 3]| v.iter().all(|n| n.is_finite());
                    let finite2 = |v: [f32; 2]| v.iter().all(|n| n.is_finite());
                    match field {
                        "origin" => {
                            let pre_write = target.transform.origin;
                            target.transform.origin = if finite3(state.origin) {
                                state.origin.into()
                            } else {
                                pre_write
                            };
                        }
                        "scale" => {
                            let pre_write = target.transform.scale;
                            target.transform.scale = if finite3(state.scale) {
                                state.scale.into()
                            } else {
                                pre_write
                            };
                        }
                        "angles" => {
                            let pre_write = target.transform.angles;
                            target.transform.angles = if finite3(state.angles) {
                                state.angles.into()
                            } else {
                                pre_write
                            };
                        }
                        "size" => {
                            let pre_write = target.transform.size;
                            target.transform.size = if finite2(state.size) {
                                state.size.into()
                            } else {
                                pre_write
                            };
                        }
                        "color" => {
                            let pre_write = target.color;
                            target.color = if finite3(state.color) {
                                state.color.into()
                            } else {
                                pre_write
                            };
                        }
                        "alpha" => {
                            let pre_write = target.alpha;
                            target.alpha = if state.alpha.is_finite() {
                                state.alpha
                            } else {
                                pre_write
                            };
                        }
                        "visible" => target.visible = state.visible,
                        _ => {}
                    }
                    if !touched.contains(&layer) {
                        touched.push(layer.clone());
                    }
                }
            }
        }
        // The direct field writes above bypass the graph's world-matrix recompute (nodes
        // copy layer transforms and recompute every world matrix only on the normal apply
        // paths): re-apply each touched layer's current fields through `apply_layer_state`,
        // which recomputes, so preserved transforms actually reach the drawn nodes.
        for name in touched {
            if let Some(li) = self.graph.find_layer(&name) {
                let layer = &self.graph.layers[li];
                let (origin, scale, angles, size, color, alpha, visible) = (
                    layer.transform.origin,
                    layer.transform.scale,
                    layer.transform.angles,
                    layer.transform.size,
                    layer.color,
                    layer.alpha,
                    layer.visible,
                );
                self.graph
                    .apply_layer_state(&name, origin, scale, angles, size, color, alpha, visible);
            }
        }
    }

    /// Applies changed user properties (JSON object of `key: value`) to the scene graph (bound
    /// values re-resolve) and calls `applyUserProperties(changedProps)` on every script.
    pub fn apply_user_properties(&mut self, changed_json: &str) -> anyhow::Result<()> {
        let changed_json = plain_properties_json(changed_json);
        // Validate before any state change: re-enabling breaker-disabled slots first would
        // resurrect them even when the payload is malformed and nothing is applied. Any
        // valid JSON is not enough — the payload must be a properties *object*.
        let parsed: serde_json::Value = serde_json::from_str(&changed_json)?;
        anyhow::ensure!(
            parsed.is_object(),
            "user properties payload is not a JSON object"
        );
        self.exchange_seq = self.exchange_seq.wrapping_add(1);
        self.reapply_all = true;
        self.reenable_disabled_slots();
        // Re-enabling re-runs the resurrected slots' init, whose
        // `thisLayer` writes must be pulled into the graph/`synced`
        // *before* the property apply + push below: pushing the
        // pre-pull graph state first overwrote those init writes with
        // the stale synced copies and lost them for good. (Best-effort:
        // a trapping init write must not abort the property change.)
        self.pull_layers_best_effort("property-change re-enable");
        self.graph.apply_user_properties(&changed_json)?;
        // The graph re-resolution above rewrites bound layer values from the scene's
        // bindings; fields a script accumulated through `thisLayer` must keep the script's
        // state, or the push below would overwrite the script context with the re-resolved
        // values and lose those writes for good.
        self.preserve_script_owned_layers();
        // Instance-level `scriptproperties` bound to the changed properties. A
        // throwing slot must not abort the remaining slots (or the apply below):
        // catch per slot, record any disable the engine struck (timer-active —
        // throwing handler disables keep their timers), and continue.
        for slot in self.graph.property_scripts() {
            if slot.script_properties_json != "{}" && self.registered_slots.contains(&slot.slot_key)
            {
                if let Err(err) = self
                    .engine
                    .update_script_properties(&slot.slot_key, &slot.script_properties_json)
                {
                    tracing::warn!(
                        "scene {}: script '{}' scriptProperties update failed: {err}",
                        self.graph.scene_path,
                        slot.slot_key
                    );
                    self.drop_disabled_slots(DisableContext::ScriptProps);
                }
            }
        }
        // Deliver the graph keys to the scripts even when the layer push
        // fails: buffer the push error (failed layers stay dirty vs
        // `synced`, so the next push retries them) and still call
        // `engine.apply_user_properties` — bailing on the push first meant
        // a trapping sync swallowed the whole property change.
        let push_result = self.push_layers();
        let applied = self.engine.apply_user_properties(&changed_json);
        // Slots the engine disabled while applying (slow/throwing `applyUserProperties`)
        // are recorded host-side here: throwing ones keep their timers running in the
        // engine (tracked timer-active), or `wants_script_frames` would drop a sole
        // such slot and stop stepping — timers included — for good.
        self.drop_disabled_slots(DisableContext::ApplyUserProperties);
        // Pull + settle before surfacing any error: the handler may have
        // written `thisLayer` fields before throwing, and the buffered
        // push error surfaces only after the pull — returning on
        // `applied?` first silently dropped both.
        let pull_result = self.pull_layers();
        self.settle_scripts();
        applied?;
        push_result?;
        pull_result?;
        Ok(())
    }

    /// Visibility/volume signature of every sound layer (object index,
    /// effective visibility, layer-volume bits), mirroring the inputs
    /// [`Self::sound_plans`] plans from. Script `thisLayer` writes during
    /// `step` move layers in/out of audibility without bumping the render
    /// epochs, so the host's sound flush compares this signature instead
    /// of keying off the epochs alone.
    pub fn sound_layer_signature(&self) -> Vec<(usize, bool, u32)> {
        let mut signature = Vec::new();
        for (index, obj) in self.graph.scene.objects.iter().enumerate() {
            if obj.sound.is_none() {
                continue;
            }
            let layer_index = self
                .graph
                .layers
                .iter()
                .position(|l| l.object_index == index);
            // Volume for a Sound-kind layer is the graph sound layer's; for any
            // other kind (or no graph layer) `sound_plans` falls back to the
            // object's bound volume resolved against user properties, so the
            // signature must track that same value — 0.0 there hid bound-volume
            // changes from the flush gate.
            let object_volume = obj.volume.as_ref().map_or(1.0, |bound| {
                truongpaper_we_formats::scene_schema::resolve_bound_value(
                    bound,
                    &self.graph.user_props,
                )
            });
            let (visible, volume) = match layer_index {
                Some(li) => {
                    let volume = match &self.graph.layers[li].kind {
                        SceneLayerKind::Sound { volume, .. } => *volume,
                        _ => object_volume,
                    };
                    (self.graph.effective_visible(li), volume)
                }
                None => (
                    truongpaper_we_formats::scene_schema::resolve_bound_bool(
                        &obj.visible,
                        &self.graph.user_props,
                    ),
                    object_volume,
                ),
            };
            signature.push((index, visible, volume.to_bits()));
        }
        signature
    }

    /// User-property keys bound to a sound layer's visibility or volume:
    /// a property change outside this set cannot change the sound plans
    /// (script writes pulled by the apply are caught by
    /// [`Self::sound_layer_signature`] instead), so the host only flags
    /// its sound flush dirty for these keys.
    pub fn sound_bound_property_keys(&self) -> HashSet<String> {
        use truongpaper_we_formats::scene_schema::{UserBoundValue, UserConditionSpec};
        fn bound_key<T>(bound: &UserBoundValue<T>) -> Option<String> {
            match bound {
                UserBoundValue::Bound {
                    user:
                        Some(
                            UserConditionSpec::PropertyName(key)
                            | UserConditionSpec::Conditional { name: key, .. },
                        ),
                    ..
                } => Some(key.clone()),
                _ => None,
            }
        }
        let mut keys = HashSet::new();
        for obj in &self.graph.scene.objects {
            if obj.sound.is_none() {
                continue;
            }
            if let Some(key) = bound_key(&obj.visible) {
                keys.insert(key);
            }
            if let Some(volume) = &obj.volume {
                if let Some(key) = bound_key(volume) {
                    keys.insert(key);
                }
            }
        }
        keys
    }

    /// Sound layers ready for `SceneSoundPlayer::play_plans`. Delegates file/mode handling to
    /// `truongpaper_audio::plan_scene_sounds`, but on the graph's terms: only objects whose
    /// layer is *effectively* visible (own `visible` and every ancestor's, script writes
    /// included) are planned — the crate's user-property resolution alone would play layers a
    /// script hid — and each plan's layer volume is replaced with the graph sound layer's
    /// resolved volume.
    pub fn sound_plans(
        &self,
        vfs: &WeVirtualFileSystem,
        master_volume: f32,
        rng: &mut SoundRng,
    ) -> Vec<SoundLayerPlan> {
        // Clone each planned object with the graph's *effective* visibility and sound
        // volume baked in as plain values, matched by object index (never by name — two
        // sound layers can share a name): `plan_scene_sounds` re-resolves the clone's
        // bound `visible`/`volume` against user properties, which would otherwise undo
        // script writes (a script-shown layer stayed silent; same-name layers took the
        // first layer's volume).
        let objects: Vec<truongpaper_we_formats::scene_schema::SceneObject> = self
            .graph
            .scene
            .objects
            .iter()
            .enumerate()
            .filter_map(|(index, obj)| {
                if obj.sound.is_none() {
                    return None;
                }
                let layer_index = self
                    .graph
                    .layers
                    .iter()
                    .position(|l| l.object_index == index);
                let visible = layer_index.map_or_else(
                    || {
                        truongpaper_we_formats::scene_schema::resolve_bound_bool(
                            &obj.visible,
                            &self.graph.user_props,
                        )
                    },
                    |li| self.graph.effective_visible(li),
                );
                if !visible {
                    return None;
                }
                let mut planned = obj.clone();
                planned.visible = truongpaper_we_formats::scene_schema::UserBoundValue::Plain(true);
                if let Some(li) = layer_index {
                    if let SceneLayerKind::Sound { volume, .. } = &self.graph.layers[li].kind {
                        planned.volume = Some(
                            truongpaper_we_formats::scene_schema::UserBoundValue::Plain(*volume),
                        );
                    }
                }
                Some(planned)
            })
            .collect();
        let plans = truongpaper_audio::plan_scene_sounds(
            vfs,
            &objects,
            &self.graph.user_props,
            master_volume,
            rng,
        );
        plans
    }

    fn scene_size(&self) -> [f32; 2] {
        self.graph.scene_size.to_array()
    }

    /// Registers every script layer (full state), the transform-only parents (groups, as
    /// non-enumerable pseudo layers) and the parent/child links for `getParent()/getChildren()`
    /// in a single script call.
    #[allow(clippy::map_entry)]
    fn register_scene_layers(&mut self) -> anyhow::Result<()> {
        let mut layers: Vec<LayerState> = self
            .script_layers
            .iter()
            .map(|(_, key)| self.graph_layer_state(key))
            .collect();
        for s in &layers {
            self.synced.insert(s.name.clone(), s.clone());
        }
        let mut keys: HashMap<usize, String> = HashMap::new();
        let mut used: HashSet<String> = HashSet::new();
        for l in &self.graph.layers {
            let k = l.key();
            used.insert(k.clone());
            keys.entry(l.object_index).or_insert(k);
        }
        // Precompute group keys in graph-pull (scene-object-index)
        // order: the graph resolves a bare-name pull to the FIRST
        // scene object carrying that name, so the bare name must go
        // to the scene-order-first group object — not whichever
        // group a layer-child walk happens to discover first (a
        // later-indexed group discovered early used to take the bare
        // name, and the graph-pull for it landed on the earlier
        // same-named group). Layer keys seeded above still win over
        // every group key (graph layer resolution runs first).
        let mut group_ancestors: std::collections::HashSet<usize> =
            std::collections::HashSet::new();
        for l in &self.graph.layers {
            let mut seen_in_chain: std::collections::HashSet<usize> =
                std::collections::HashSet::new();
            let mut parent = l.parent_object;
            let mut hops = 0;
            while let Some(p) = parent {
                hops += 1;
                if hops > 256 || !seen_in_chain.insert(p) {
                    break;
                }
                // Layered parents (objects that are themselves script
                // layers, already keyed in `keys`) are excluded from
                // the group-key precompute: their bare name / `#p`
                // fallback must not consume a group key a real
                // transform-only group needs. The walk still continues
                // THROUGH a layered parent to its own ancestors.
                if !keys.contains_key(&p) {
                    group_ancestors.insert(p);
                }
                parent = self.graph.object_parent(p);
            }
        }
        let mut group_keys: HashMap<usize, String> = HashMap::new();
        {
            // Reserve BEFORE any fallback assignment: every layer key
            // (`used`) plus every literal (non-empty) group name. A
            // fallback `#p`/`#p#`… handed out before a later group
            // claimed its literal name (a group literally named `#5`,
            // or an unnamed group's `#5` colliding with a later
            // literal) stole the bare name graph-pull must resolve to
            // that later group. Primary keys are still handed out in
            // scene-object order below (first same-named group wins
            // the bare name); only fallbacks consult the reservation.
            let mut reserved = used.clone();
            for &p in &group_ancestors {
                if let Some((name, _t)) = self.graph.object_node(p) {
                    if !name.is_empty() {
                        reserved.insert(name.to_string());
                    }
                }
            }
            // Reserve EVERY scene object's literal name (not just group
            // ancestors) plus every layer's id string: graph resolution
            // also matches by bare object name and by layer id
            // (`find_layer`'s name/id fallbacks, and the pseudo-layer
            // name scan in `apply_layer_state`), so a group fallback
            // `#p` must not alias a non-ancestor object named `#p`, an
            // object literally named like the fallback, or a layer
            // addressed by its decimal id string.
            for object in &self.graph.scene.objects {
                if !object.name.is_empty() {
                    reserved.insert(object.name.clone());
                }
            }
            for layer in &self.graph.layers {
                reserved.insert(layer.name.clone());
                if let Some(id) = layer.id {
                    reserved.insert(id.to_string());
                }
            }
            let mut assigned: HashSet<String> = HashSet::new();
            let mut ordered: Vec<usize> = group_ancestors.iter().copied().collect();
            ordered.sort_unstable();
            for p in ordered {
                let Some((name, _t)) = self.graph.object_node(p) else {
                    continue;
                };
                let mut key = if name.is_empty() {
                    format!("#{p}")
                } else {
                    name.to_string()
                };
                // A named group's primary is its literal name: only a
                // layer-key collision or an earlier same-named group
                // (already assigned) forces the fallback. An unnamed
                // group's `#p` primary must additionally dodge every
                // reserved literal/layer key.
                let primary_free = if name.is_empty() {
                    !reserved.contains(&key)
                } else {
                    !used.contains(&key)
                };
                if !primary_free || assigned.contains(&key) {
                    // Recheck the reservation + assigned set for the
                    // fallback too: a literal layer/group keyed `#p`
                    // (or `#p#`, …) must not alias this group.
                    key = format!("#{p}");
                    while reserved.contains(&key) || assigned.contains(&key) {
                        key.push('#');
                    }
                }
                assigned.insert(key.clone());
                group_keys.insert(p, key);
            }
        }
        let mut groups = Vec::new();
        let mut group_objects: Vec<(usize, String)> = Vec::new();
        let mut group_synced: HashMap<String, LayerState> = HashMap::new();
        // Per-object live visibility (script-written visibility when
        // present, else the authored/user-bound `visible`): a
        // pseudo-group registered always-visible misreports a group
        // the scene authored hidden (or a script hid) to `getLayer`.
        let object_states = self.graph.camera_node_states();
        let mut parents = Vec::new();
        // Child keys already emitted into `parents`, for the O(1) cycle check
        // below (the old linear scan over `parents` made registration
        // quadratic in the layer count).
        let mut parent_child_keys: HashSet<String> = HashSet::new();
        for l in &self.graph.layers {
            let mut child = l.object_index;
            let mut parent = l.parent_object;
            let mut hops = 0;
            while let Some(p) = parent {
                hops += 1;
                if hops > 256 {
                    break;
                }
                if !keys.contains_key(&p) {
                    let Some((name, t)) = self.graph.object_node(p) else {
                        break;
                    };
                    let _ = name;
                    // Key precomputed in scene-object order above;
                    // `#p` fallback only for a group the precompute
                    // could not resolve (unreachable in practice).
                    let key = group_keys
                        .get(&p)
                        .cloned()
                        .unwrap_or_else(|| format!("#{p}"));
                    let group_state = LayerState {
                        name: key.clone(),
                        origin: t.origin.to_array(),
                        scale: t.scale.to_array(),
                        angles: t.angles.to_array(),
                        size: [0.0; 2],
                        color: [1.0; 3],
                        alpha: 1.0,
                        visible: object_states
                            .get(p)
                            .and_then(|state| *state)
                            .map(|state| state.3)
                            .unwrap_or(true),
                        text: String::new(),
                    };
                    group_synced.insert(key.clone(), group_state.clone());
                    layers.push(group_state);
                    groups.push(key.clone());
                    group_objects.push((p, key.clone()));
                    keys.insert(p, key);
                }
                let child_key = keys[&child].clone();
                parents.push((child_key.clone(), keys[&p].clone()));
                parent_child_keys.insert(child_key);
                child = p;
                parent = self.graph.object_parent(p);
                if parent_child_keys.contains(&keys[&child]) {
                    break;
                }
            }
        }
        parents.sort();
        parents.dedup();
        self.group_layers = groups.clone();
        self.group_objects = group_objects;
        self.group_synced = group_synced;
        let ids: Vec<(String, i32)> = self
            .graph
            .layers
            .iter()
            .filter_map(|l| l.id.map(|id| (l.key(), id)))
            .collect();
        self.engine.register_scene_layers(&SceneLayers {
            layers: &layers,
            parents: &parents,
            group_keys: &groups,
            ids: &ids,
        })
    }

    fn graph_layer_state(&self, key: &str) -> LayerState {
        let layer = self.graph.find_layer(key).map(|i| &self.graph.layers[i]);
        match layer {
            Some(l) => LayerState {
                name: key.to_string(),
                origin: l.transform.origin.to_array(),
                scale: l.transform.scale.to_array(),
                angles: l.transform.angles.to_array(),
                size: l.transform.size.to_array(),
                color: l.color.to_array(),
                alpha: l.alpha,
                visible: l.visible,
                text: match &l.kind {
                    truongpaper_renderer::SceneLayerKind::Text { text, .. } => text.clone(),
                    _ => String::new(),
                },
            },
            None => LayerState {
                name: key.to_string(),
                origin: [0.0; 3],
                scale: [1.0; 3],
                angles: [0.0; 3],
                size: [0.0; 2],
                color: [1.0; 3],
                alpha: 1.0,
                visible: true,
                text: String::new(),
            },
        }
    }

    /// Current state of the pseudo-group `key` (scene object
    /// `object_index`): its live node transform — the same fields
    /// registration pushed — with the script-side `text` scratch carried
    /// over from the last synced state, exactly like script layers in
    /// `push_layers` (a group's text is never graph state).
    fn group_layer_state(
        &self,
        object_index: usize,
        key: &str,
        authored_visible: Option<bool>,
    ) -> LayerState {
        // Live authored/scripted visibility for this object when the
        // graph still has it (hoisted by `push_layers` from a single
        // `camera_node_states()` snapshot per push — recomputing it
        // per group rebuilt the whole node map per layer); `None`
        // (object gone) falls back to the last synced visibility
        // below. Carrying the synced value only as that fallback — not
        // over a live graph value — keeps host-side visibility changes
        // (user-bound `visible`, script writes pulled into the node)
        // detectable by the push change-check against `group_synced`.
        let mut state = match self.graph.object_node(object_index) {
            Some((_, t)) => LayerState {
                name: key.to_string(),
                origin: t.origin.to_array(),
                scale: t.scale.to_array(),
                angles: t.angles.to_array(),
                size: [0.0; 2],
                color: [1.0; 3],
                alpha: 1.0,
                visible: authored_visible.unwrap_or(true),
                text: String::new(),
            },
            None => LayerState {
                name: key.to_string(),
                origin: [0.0; 3],
                scale: [1.0; 3],
                angles: [0.0; 3],
                size: [0.0; 2],
                color: [1.0; 3],
                alpha: 1.0,
                visible: authored_visible.unwrap_or(true),
                text: String::new(),
            },
        };
        if let Some(prev) = self.group_synced.get(key).or_else(|| self.synced.get(key)) {
            state.text = prev.text.clone();
            if authored_visible.is_none() {
                state.visible = prev.visible;
            }
        }
        state
    }

    /// Records `state` as script-context-synced, in both tracking maps
    /// when it names a pseudo-group (groups are tracked in `group_synced`
    /// for change detection and also land in `synced` on a confirmed
    /// push, like script layers).
    fn record_synced(&mut self, state: &LayerState) {
        self.synced.insert(state.name.clone(), state.clone());
        if self.group_synced.contains_key(&state.name) {
            self.group_synced.insert(state.name.clone(), state.clone());
        }
    }

    /// Rebuilds the slot-owner candidate index when the candidate sets
    /// changed size since the last build (see `slot_candidates`): built
    /// once per push/pull round in which layers actually change, then
    /// served from the cache for every subsequent slot query.
    fn refresh_slot_candidates(&mut self) {
        let counts = (
            self.script_layers.len(),
            self.group_layers.len(),
            self.synced.len(),
        );
        if self.slot_candidate_counts == counts {
            return;
        }
        let mut candidates = HashSet::with_capacity(counts.0 + counts.1 + counts.2);
        for (_, key) in &self.script_layers {
            candidates.insert(key.clone());
        }
        for key in &self.group_layers {
            candidates.insert(key.clone());
        }
        for key in self.synced.keys() {
            candidates.insert(key.clone());
        }
        self.slot_candidates = candidates;
        self.slot_candidate_counts = counts;
    }

    /// The layer a slot key belongs to, resolved exactly as the engine
    /// resolves owners: the LONGEST candidate layer name that is an
    /// exact match for the slot key or a `name + '/'` prefix of it.
    /// Candidates are the host-registered layer names (script layers
    /// plus pseudo-groups, plus any names the engine has since pulled
    /// into `synced`) and the layer being queried. A plain
    /// `starts_with(name + '/')` test misattributes a slash-named
    /// layer's slot (`a/b/text`) to its prefix layer (`a`): with `a`'s
    /// owner disabled and `a/b`'s slot enabled, `a` would falsely
    /// count as owned, `push_layers` would fail its read-back every
    /// frame, and `step_scripts` would bail forever.
    ///
    /// Indexed lookup instead of rescanning every candidate per query
    /// (which made each query O(layers), i.e. O(changed×slots×layers)
    /// per frame): the only strings that can qualify are the slot's own
    /// slash-boundary prefixes, longest first — the whole slot, then
    /// each prefix cut at a `/` from the right. The first boundary
    /// prefix found in the candidate index (or equal to the queried
    /// `name`, itself a candidate) is the longest-prefix owner. Callers
    /// refresh the index first (`layer_has_enabled_owner` /
    /// `layer_owner_slot` do).
    fn longest_slot_owner<'s>(&self, slot: &'s str, name: &str) -> Option<&'s str> {
        let mut end = slot.len();
        loop {
            let cand = &slot[..end];
            if cand == name || self.slot_candidates.contains(cand) {
                return Some(cand);
            }
            match slot[..end].rfind('/') {
                Some(pos) => end = pos,
                None => return None,
            }
        }
    }

    /// Whether any *enabled* slot owns `name`, by the engine's
    /// longest-prefix resolution (see `longest_slot_owner`): a
    /// `name/prop` prefix slot or the identity slot itself, counted
    /// only when `name` is that slot's longest-prefix layer.
    /// Disabled/failed slots are removed from `registered_slots` at
    /// drop time, so membership is the enabled test. The engine's
    /// collect/sync follow the same convention (enabled prefix owner
    /// first, else identity owner; disabled owners skipped), so a
    /// layer with no enabled owner has no script-side owner state —
    /// but the engine's ownerless sync still lands its fields on the
    /// layer object, so `push_layers` verifies it by read-back like
    /// any owned layer before marking it synced.
    fn layer_has_enabled_owner(&mut self, name: &str) -> bool {
        self.refresh_slot_candidates();
        self.registered_slots
            .iter()
            .any(|slot| self.longest_slot_owner(slot, name) == Some(name))
    }

    /// The engine's owner slot for `name`: the first enabled prefix
    /// (`name/prop`) slot in registration order whose longest-prefix
    /// layer is `name`, else the identity slot. Captured before a
    /// re-strike loop drains anything, so the wedger attribution can
    /// exclude exactly this slot (see `wedger_disabled_for`).
    fn layer_owner_slot(&mut self, name: &str) -> Option<String> {
        self.refresh_slot_candidates();
        self.registered_slots
            .iter()
            .find(|slot| slot.as_str() != name && self.longest_slot_owner(slot, name) == Some(name))
            .cloned()
            .or_else(|| {
                self.registered_slots
                    .iter()
                    .find(|slot| {
                        slot.as_str() == name && self.longest_slot_owner(slot, name) == Some(name)
                    })
                    .cloned()
            })
    }

    /// True when the graph layer behind `script_layers[i]` still matches `st` (no allocation).
    fn layer_matches(&self, i: usize, st: &LayerState) -> bool {
        let Some(l) = self.layer_idx[i].map(|li| &self.graph.layers[li]) else {
            return self.graph_layer_state(&self.script_layers[i].1) == *st;
        };
        layer_equals(l, st)
    }

    /// Accepts read-back-trapped layers whose owner is gone (drained by
    /// the trap strikes, or skipped/ownerless from the start) exactly
    /// like the mismatch path accepts a drained-owner freeze: tombstone
    /// the layer into `wedged_layers` and mark the host snapshot synced,
    /// returning the layers still trapped with an enabled owner. Without
    /// this, a trapping read-back whose strike disabled its owner (or an
    /// ownerless layer whose trap strikes nobody) bails every frame
    /// forever behind a slot that can no longer change anything.
    fn accept_trapped_without_owner(
        &mut self,
        trapped: Vec<String>,
        changed: &[LayerState],
    ) -> Vec<String> {
        let mut still_trapped = Vec::new();
        for name in trapped {
            if self.layer_has_enabled_owner(&name) {
                still_trapped.push(name);
                continue;
            }
            match changed.iter().find(|s| s.name == name) {
                Some(s) => {
                    if !self.wedged_layers.contains(&name) {
                        self.wedged_layers.push(name.clone());
                    }
                    self.record_synced(s);
                }
                None => still_trapped.push(name),
            }
        }
        still_trapped
    }

    /// Sends host-side changes (script outputs, user properties) to the script context.
    fn push_layers(&mut self) -> anyhow::Result<()> {
        let mut changed: Vec<LayerState> = (0..self.script_layers.len())
            .filter(|&i| {
                self.synced
                    .get(&self.script_layers[i].1)
                    .is_none_or(|st| !self.layer_matches(i, st))
            })
            .map(|i| {
                let mut state = self.graph_layer_state(&self.script_layers[i].1);
                // A non-text layer's `text` is the script's own `thisLayer.text`
                // scratch field, not graph state: pushing the graph's empty
                // text would erase it (and, for a picture-first name shared
                // with a text layer behind it, clear that text layer on the
                // next pull). Carry the synced text over instead.
                let is_text = self.layer_idx[i].is_some_and(|li| {
                    matches!(self.graph.layers[li].kind, SceneLayerKind::Text { .. })
                });
                if !is_text {
                    if let Some(synced) = self.synced.get(&self.script_layers[i].1) {
                        state.text = synced.text.clone();
                    }
                }
                state
            })
            .collect();
        // Pseudo-group transforms changed host-side (user properties bound
        // to a group node, animations, script writes pulled into the node):
        // `script_layers` never includes groups, so without this scripts
        // read the registration-time group origin/scale/angles forever.
        // Compared against the last-pushed group state (`group_synced`);
        // confirmed pushes below update it via `record_synced`, and a
        // failed/trapped read-back leaves the group dirty for the next push.
        // One `camera_node_states()` snapshot for the whole push: the
        // per-group lookup previously rebuilt the all-nodes map once
        // per pseudo-group.
        let object_states = self.graph.camera_node_states();
        for (object_index, key) in &self.group_objects {
            let authored_visible = object_states
                .get(*object_index)
                .and_then(|state| *state)
                .map(|state| state.3);
            let state = self.group_layer_state(*object_index, key, authored_visible);
            if self.group_synced.get(key).is_none_or(|st| st != &state) {
                changed.push(state);
            }
        }
        if changed.is_empty() {
            return Ok(());
        }
        if let Err(err) = self.engine.sync_layer_states(&changed) {
            // Owner-resolution/descriptor traps inside `__sync` are attributed
            // by the engine's current-slot at throw time, but
            // `sync_layer_states` itself records no strike (unlike the read
            // paths): strike via the read trigger below so the throwing slot
            // is disabled at threshold and syncs stop aborting on it.
            self.strike_layer_exchange();
            return Err(err);
        }
        // Per-phase read-back token: bump the exchange sequence between the
        // sync phase and the read-back phase so a strike recorded by an earlier
        // phase of this top-level exchange (a pull before this push, a cursor
        // redelivery) cannot suppress this read-back — `readback_struck` below
        // then starts unset and is set only by a trap in this read-back itself,
        // for the layer that actually trapped.
        self.exchange_seq = self.exchange_seq.wrapping_add(1);
        // `__sync` catches per-layer setField failures (frozen/non-configurable
        // layer fields) and returns Ok overall: verify by read-back and mark
        // synced only the layers whose script-side state actually landed.
        // Failed layers stay dirty and are retried next push (and surfaced
        // as an error) instead of being silently marked written.
        //
        // Read-back strikes once per phase, per layer: a whole-set
        // `layer_states()` read re-strikes inside the engine even when
        // this read-back already struck its trap
        // (`exchange_struck_seq` set by the trapping read below, in this
        // phase's sequence). Per-layer reads attribute a trap to the
        // layer's explicit owner inside the engine — and an ownerless
        // layer's read is UNATTRIBUTED there (no slot is made current,
        // so its trap strikes nobody, never the last-running slot) —
        // so ownerless layers are read back and verified exactly like
        // owned ones before any synced mark: the engine's ownerless
        // sync does land its fields on the layer object, and accepting
        // the host state as synced without checking let a rejected
        // (frozen) ownerless `setField` pass silently as landed.
        let mut readback_struck = self.exchange_struck_seq == self.exchange_seq;
        // Read-back landed a different state than synced (the sync's
        // per-layer `setField` was rejected — frozen/non-writable field):
        // re-strike through the sync below.
        let mut failed: Vec<String> = Vec::new();
        // Read-back itself trapped (or was short-circuited by an earlier
        // trap in this phase): the read-path strike below handles these.
        let mut trapped: Vec<String> = Vec::new();
        // Layers with no enabled owner at read-back time: verified by
        // the same per-layer read (above), and a mismatch is NOT
        // accepted by the owner-disabled drain path below (that path
        // is for owners the re-strikes themselves drained, not for
        // layers that never had an enabled owner). It becomes
        // tombstone-acceptable only after the re-strike loop below is
        // exhausted with the layer still ownerless (see the accept
        // loop): an ownerless freeze has no slot left to strike, so
        // failing it forever would bail every frame behind it.
        let mut ownerless_at_readback: HashSet<String> = HashSet::new();
        for s in &changed {
            if !self.layer_has_enabled_owner(&s.name) {
                ownerless_at_readback.insert(s.name.clone());
            }
            if readback_struck {
                // This exchange already struck its trap: no re-read (a
                // second engine strike for the same trap would halve the
                // frames-to-disable). The layer stays dirty and surfaces
                // as failed below; `strike_layer_exchange` there is
                // token-guarded to a drop-disabled pass.
                trapped.push(s.name.clone());
            } else {
                match self.engine.layer_state(&s.name) {
                    Ok(Some(st)) if st == *s => {
                        self.record_synced(s);
                    }
                    Ok(_) => {
                        failed.push(s.name.clone());
                    }
                    Err(_) => {
                        // The trapping read struck its attributed owner
                        // inside the engine: mark the exchange struck so
                        // no later read in this exchange re-strikes it.
                        readback_struck = true;
                        self.exchange_struck_seq = self.exchange_seq;
                        trapped.push(s.name.clone());
                    }
                }
            }
        }
        if !trapped.is_empty() {
            // Trapping reads already struck their attributed owners inside
            // the engine; re-issue the read trigger once (token-guarded)
            // so any slot it disables drains here.
            self.strike_layer_exchange();
            // Trapped layers whose owner that strike drained (or that
            // never had an enabled owner) are accepted like a mismatch
            // freeze (see `accept_trapped_without_owner`) instead of
            // bailing behind the trap forever.
            trapped = self.accept_trapped_without_owner(trapped, &changed);
        }
        if !failed.is_empty() {
            // The sync above struck the wedger/owner for each rejected
            // `setField` (the engine's layer-wedger tracking names the
            // freezer), but the successful read-back just forgave that
            // strike (`handler_ok` on the read's owner) — and a script
            // that froze its *own* layer sync field would re-earn and
            // re-forgive one strike per push forever, bailing every frame
            // and freezing all scripts. Re-strike through the sync itself,
            // with no intervening read-back to forgive: repeated syncs of
            // the still-frozen field accumulate strikes on the tracked
            // wedger (the freezer, here the owner itself) until the engine
            // disables it; after which the layer takes the accept-as-synced
            // branch above on this and later pushes. Bounded by the
            // engine's disable threshold — a sync that starts landing
            // (clean) stops mattering once its owner drains or the bound
            // runs out, and the push still bails below.
            // Wedger attribution is tied to the victim layer: each failed
            // layer is re-struck with *single-layer* syncs, so a slot
            // disabled by one of those syncs is the slot the engine's
            // holder-wedge tracking struck for that layer (the tracked
            // wedger that froze it, or its owner for a self-freeze) —
            // never merely "some slot drained during the loop". The old
            // batch sync plus any-new-disable treated an unrelated slot
            // drained mid-loop (e.g. by a trapping sync's strike re-issue,
            // which broke the loop before the real freezer accumulated
            // its threshold) as the victim's wedger: the victim was
            // tombstoned into `wedged_layers`, excluded from every later
            // re-strike, and its pushes silently accepted while the
            // still-enabled freezer was never struck again. Disables from
            // a trapping sync are therefore recorded for no layer: that
            // layer's re-strikes stop here and its attribution stays empty
            // (it stays failed and is retried next push).
            let failed_states: Vec<LayerState> = changed
                .iter()
                // Already-wedged layers need no further strikes: their
                // freezer is disabled and the freeze is irreversible, so
                // re-striking only re-accuses the tombstoned wedger.
                .filter(|s| failed.contains(&s.name) && !self.wedged_layers.contains(&s.name))
                .cloned()
                .collect();
            let mut wedger_candidates: HashMap<String, Vec<String>> = HashMap::new();
            // Owner slots captured before any re-strike drains a slot: the
            // wedger check below excludes exactly these, not every slot of
            // the victim layer (a same-layer different-property freezer is
            // a legitimate wedger on a multi-slot layer).
            let owner_slots: HashMap<String, String> = failed_states
                .iter()
                .filter_map(|s| {
                    self.layer_owner_slot(&s.name)
                        .map(|owner| (s.name.clone(), owner))
                })
                .collect();
            // Layers whose re-strike sync itself trapped: lifted out of
            // the loop so the accept loop below can tell an exhausted
            // re-strike (full rounds, or the no-enabled-owner break)
            // from one cut short by a trap.
            let mut restrike_trapped: HashSet<String> = HashSet::new();
            if !failed_states.is_empty() {
                for _ in 0..HANDLER_ERROR_STRIKES {
                    let mut any_owner_enabled = false;
                    for state in &failed_states {
                        if restrike_trapped.contains(&state.name)
                            || !self.layer_has_enabled_owner(&state.name)
                        {
                            continue;
                        }
                        any_owner_enabled = true;
                        // Attribution is restricted to slots disabled BY this
                        // single-layer sync call: drain any unattributed
                        // pending disables first (from the batch sync / reads
                        // above, or an earlier re-strike round), snapshot the
                        // disabled set, then diff after this call's own drop.
                        // A slot drained merely during the loop (pending from
                        // before this sync) is never credited to this layer.
                        self.drop_disabled_slots(DisableContext::LayerExchange);
                        let disabled_before: HashSet<String> =
                            self.disabled_slots.iter().cloned().collect();
                        if self
                            .engine
                            .sync_layer_states(std::slice::from_ref(state))
                            .is_err()
                        {
                            self.strike_layer_exchange();
                            restrike_trapped.insert(state.name.clone());
                            continue;
                        }
                        self.drop_disabled_slots(DisableContext::LayerExchange);
                        let drained: Vec<String> = self
                            .disabled_slots
                            .iter()
                            .filter(|slot| !disabled_before.contains(*slot))
                            .cloned()
                            .collect();
                        if !drained.is_empty() {
                            wedger_candidates
                                .entry(state.name.clone())
                                .or_default()
                                .extend(drained);
                        }
                    }
                    if !any_owner_enabled {
                        break;
                    }
                }
            }
            self.drop_disabled_slots(DisableContext::LayerExchange);
            // Layers whose owner the strikes drained (a self-frozen layer's
            // owner *is* the wedger) are accepted as synced. So are layers whose wedger
            // the strikes drained while the victim's own owner stayed
            // enabled: the victim's `setField` failure is attributed to a
            // non-owner slot disabled by this layer's own re-strike syncs
            // (the tracked wedger), and the freeze is irreversible, so
            // marking the snapshot synced lets later pushes proceed (each
            // is accepted the same way via `wedged_layers`) instead of
            // bailing every frame behind the victim — only the rest still
            // failed.
            let mut still_failed: Vec<String> = Vec::new();
            for name in &failed {
                let owner_enabled = self.layer_has_enabled_owner(name);
                let wedger_disabled = wedger_disabled_for(
                    &wedger_candidates,
                    name,
                    owner_slots.get(name).map(|s| s.as_str()),
                );
                // An ownerless-at-readback mismatch stays failed only
                // while it is still ownerless-unresolved: it was
                // verified by read-back and did not land, and no owner
                // drain explains it (see `ownerless_at_readback`). But
                // once the re-strike loop above is exhausted (full
                // rounds, or the no-enabled-owner break) with the layer
                // STILL ownerless and untrapped by a re-strike sync,
                // there is no slot left whose disable could unfreeze
                // it — the freeze is irreversible and ownerless, so
                // tombstone it into `wedged_layers` and accept it as
                // synced (the wedged-accept below) instead of bailing
                // every frame behind it forever. An owner that appeared
                // since read-back, or a trapping re-strike, keeps it
                // failed for the next push's fresh verification.
                let ownerless_exhausted_accept = ownerless_at_readback.contains(name)
                    && !owner_enabled
                    && !restrike_trapped.contains(name);
                if (ownerless_at_readback.contains(name) && !ownerless_exhausted_accept)
                    || (owner_enabled && !wedger_disabled && !self.wedged_layers.contains(name))
                {
                    still_failed.push(name.clone());
                } else if let Some(s) = changed.iter().find(|s| &s.name == name) {
                    if ((owner_enabled && wedger_disabled) || ownerless_exhausted_accept)
                        && !self.wedged_layers.contains(name)
                    {
                        self.wedged_layers.push(name.clone());
                    }
                    self.record_synced(s);
                }
            }
            failed = still_failed;
        }
        // The mismatch re-strike loop above may itself have drained a
        // trapped layer's owner: accept those now too, before the bail.
        trapped = self.accept_trapped_without_owner(trapped, &changed);
        if failed.is_empty() && trapped.is_empty() {
            Ok(())
        } else {
            let mut all_failed = trapped;
            all_failed.extend(failed);
            anyhow::bail!(
                "scene {}: host sync of layer(s) {all_failed:?} failed (setField rejected)",
                self.graph.scene_path
            )
        }
    }

    /// Records a strike against the slot a layer-exchange trap attributes to.
    ///
    /// `changed_layers` (collect) and `sync_layer_states` (`__sync`) surface
    /// errors without striking, unlike `layer_state`/`layer_states`, whose
    /// error paths record a handler strike against the attributed slot
    /// (current-slot owner attribution from the collect/sync owner
    /// resolution, not the last-running slot) and disable it at
    /// `HANDLER_ERROR_STRIKES` / overrun threshold. Re-issuing the read here
    /// therefore strikes the same trap the collect/sync just hit; its result
    /// is discarded (the caller still propagates the original error), and any
    /// slot the strike disabled is drained host-side. Once disabled, the
    /// engine's collect/sync skip the tombstoned owner's layers, so the
    /// exchange stops aborting. Residual: when no current-slot attribution
    /// survives the trap, the engine falls back to its last-running slot —
    /// a scenescript-crate fix (striking inside `changed_layers` /
    /// `sync_layer_states` themselves) would be the exact equivalent.
    fn strike_layer_exchange(&mut self) {
        // One strike re-issue per exchange sequence: a second re-issue in
        // the same step/apply re-hangs on the same layer and would add a
        // second strike for one trap.
        if self.exchange_struck_seq == self.exchange_seq {
            self.drop_disabled_slots(DisableContext::LayerExchange);
            return;
        }
        self.exchange_struck_seq = self.exchange_seq;
        // Per-layer reads scan owner keys up to each layer's identity owner,
        // so across every script layer the union scans (nearly) every slot
        // key the way collect/sync's owner loop does — a single
        // `layer_states()` pass breaks at the first identity match per
        // layer and can miss a trapping `thisLayer` read on a later slot.
        // Stop at the first error: its wrapper already struck the blamed
        // slot. Residual: a trapping slot owning no script layer at all,
        // after every identity owner, is still only reached by the crate's
        // collect/sync loops (the exact fix lives in the engine's owner
        // resolution, outside this module).
        for i in 0..self.script_layers.len() {
            // Owned key: the owner check refreshes the candidate index
            // (`&mut self`), which cannot run under a `&self.script_layers`
            // iteration borrow. This is a trap-only path, so the clone is
            // off the frame hot path.
            let key = self.script_layers[i].1.clone();
            // Disabled-owner layers are skipped everywhere (collect
            // semantics): reading them only re-traps on a tombstoned
            // owner's `thisLayer`, wasting the recovery budget.
            if !self.layer_has_enabled_owner(&key) {
                continue;
            }
            if self.engine.layer_state(&key).is_err() {
                break;
            }
        }
        // No unattributed fallback read: once every enabled-owner layer
        // reads clean, a whole-set `layer_states()` trap can only be
        // attributed by the engine to its last-running slot — striking
        // that slot for an ownerless layer's trap disables an innocent
        // script. Unattributed strikes are ignored here until the engine
        // surfaces them as such (the crates-side ownerless-`__sync` fix).
        self.drop_disabled_slots(DisableContext::LayerExchange);
    }

    /// Partial pull salvage: a collect/step trap loses the writes the
    /// scripts made before the trapping layer in that throw. Re-read
    /// per layer in registration order (enabled-owner layers only —
    /// disabled owners are skipped everywhere, and reading one would
    /// stop the salvage at its trap) up to the first trap and apply
    /// those writes now, so script writes from this frame are not
    /// dropped just because a later layer traps. The trapping read
    /// strikes its attributed owner inside the engine, exactly once:
    /// marking the exchange struck here suppresses the callers'
    /// `strike_layer_exchange` re-read, which would otherwise strike
    /// the same trap a second time and halve the frames-to-disable.
    fn partial_pull_layers(&mut self) {
        let mut partial: Vec<LayerState> = Vec::new();
        for i in 0..self.script_layers.len() {
            // Owned key for the `&mut self` owner check (see
            // `strike_layer_exchange`); trap-salvage path only.
            let key = self.script_layers[i].1.clone();
            if !self.layer_has_enabled_owner(&key) {
                continue;
            }
            match self.engine.layer_state(&key) {
                Ok(Some(state)) => {
                    if self.synced.get(&state.name) != Some(&state) {
                        partial.push(state);
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    self.exchange_struck_seq = self.exchange_seq;
                    break;
                }
            }
        }
        if !partial.is_empty() {
            self.apply_pulled(partial);
        }
    }

    /// `thisLayer` write-back: applies layers whose script-side state changed since the last sync.
    fn pull_layers(&mut self) -> anyhow::Result<usize> {
        let changed = match self.engine.changed_layers() {
            Ok(changed) => changed,
            Err(err) => {
                self.partial_pull_layers();
                self.strike_layer_exchange();
                return Err(err);
            }
        };
        // A successful collect can still disable a collect-wedged owner
        // inside the engine (per-layer isolation: the other layers come
        // back Ok). Drain those slots now, with layer-exchange attribution
        // (their timers keep running engine-side, so they stay
        // timer-active): deferring the drain to the next frame-step drain
        // would stamp them `DisableContext::Frame`, and a sole such slot
        // would then stop stepping entirely (`wants_script_frames` false)
        // with its timers never firing again.
        self.drop_disabled_slots(DisableContext::LayerExchange);
        Ok(self.apply_pulled(changed))
    }

    /// Load-time pull that degrades per script instead of failing the whole
    /// scene: a pull error logs, drops whatever slots the engine disabled
    /// while failing, and load continues with the remaining scripts.
    fn pull_layers_best_effort(&mut self, context: &str) {
        if let Err(err) = self.pull_layers() {
            tracing::warn!(
                "scene {}: pulling script layers after {context} failed: {err}; \
                 disabling the failing script(s) and continuing the load",
                self.graph.scene_path
            );
            self.drop_disabled_slots(DisableContext::Frame);
        }
    }

    /// Applies script-side layer changes to the graph; layers equal to the synced copy are
    /// skipped (compared in place). Fields the script actually changed versus the last synced
    /// copy are marked script-owned (see `preserve_script_owned_layers`), and the bound slot
    /// of each changed field is re-synced from the graph: a script writing its own bound
    /// property through `thisLayer` does not change the engine's returned slot value, so
    /// without this the slot re-apply would overwrite the pulled write with the stale value.
    fn apply_pulled(&mut self, layers: Vec<LayerState>) -> usize {
        let mut applied = 0;
        // A `set_slot_typed` failure below can disable the bound slot
        // engine-side (its handler struck to threshold); the drain at
        // the end of this fn records that disable host-side.
        let mut slot_sync_failed = false;
        self.reapply_all |= !layers.is_empty();
        for s in layers {
            if self.synced.get(&s.name) == Some(&s) {
                continue;
            }
            let previous = self.synced.get(&s.name).cloned();
            // Only write text back (and only mark script-owned text) when
            // the layer this state resolved to (`find_layer`) is itself a
            // text layer. A picture layer's `thisLayer.text` is script
            // scratch state, not graph text: marking it script-owned (or
            // applying it via `find_text_layer` below) handed it to a
            // same-named text layer, overwriting e.g. a clock that shares
            // its name with a picture.
            let layer_is_text = self.graph.find_layer(&s.name).is_some_and(|li| {
                matches!(self.graph.layers[li].kind, SceneLayerKind::Text { .. })
            });
            let mut changed_props: Vec<ScriptProperty> = Vec::new();
            if let Some(prev) = &previous {
                let mut mark = |field: &'static str, prop: ScriptProperty, changed: bool| {
                    if changed {
                        self.script_owned_fields.insert((s.name.clone(), field));
                        changed_props.push(prop);
                    }
                };
                mark("origin", ScriptProperty::Origin, s.origin != prev.origin);
                mark("scale", ScriptProperty::Scale, s.scale != prev.scale);
                mark("angles", ScriptProperty::Angles, s.angles != prev.angles);
                mark("size", ScriptProperty::Size, s.size != prev.size);
                mark("color", ScriptProperty::Color, s.color != prev.color);
                mark("alpha", ScriptProperty::Alpha, s.alpha != prev.alpha);
                mark(
                    "visible",
                    ScriptProperty::Visible,
                    s.visible != prev.visible,
                );
                mark(
                    "text",
                    ScriptProperty::Text,
                    layer_is_text && s.text != prev.text,
                );
            }
            let mut pulled_applied = self.graph.apply_layer_state(
                &s.name,
                s.origin.into(),
                s.scale.into(),
                s.angles.into(),
                s.size.into(),
                s.color.into(),
                s.alpha,
                s.visible,
            );
            if !pulled_applied {
                // Collision-fallback group keys (`#p#`, `##p#`… — see
                // registration) are not resolvable by the graph's
                // name/id/`#index` resolution, so the write above
                // missed its node. Retry under the canonical `#index`
                // spelling when that spelling resolves to no real
                // layer (a literal `#index` layer would win the graph
                // lookup and must not be written through instead).
                if let Some((object_index, _)) =
                    self.group_objects.iter().find(|(_, key)| key == &s.name)
                {
                    let canonical = format!("#{object_index}");
                    // Name-resolution guard (mirroring `apply_layer_state`'s
                    // pseudo-layer resolution, which scans by bare object
                    // NAME before the `#index` form): a literal `#p`
                    // group/node — any OTHER scene object literally
                    // named `#p` — would win that scan and receive this
                    // group's write. `find_layer` alone only sees real
                    // layers. The one object the canonical spelling may
                    // land on by name is this group itself.
                    let literal_name_collision = self
                        .graph
                        .scene
                        .objects
                        .iter()
                        .enumerate()
                        .any(|(i, object)| i != *object_index && object.name == canonical);
                    if canonical != s.name
                        && !literal_name_collision
                        && self.graph.find_layer(&canonical).is_none()
                    {
                        pulled_applied = self.graph.apply_layer_state(
                            &canonical,
                            s.origin.into(),
                            s.scale.into(),
                            s.angles.into(),
                            s.size.into(),
                            s.color.into(),
                            s.alpha,
                            s.visible,
                        );
                    }
                }
            }
            if pulled_applied {
                applied += 1;
            }
            if layer_is_text {
                self.graph.apply_layer_text(&s.name, &s.text);
            }
            // Mark synced only when the pull actually landed — for a
            // pseudo-group whose (fallback) key still does not resolve,
            // marking `synced`/`group_synced` would silently absorb the
            // script's write as if it were on the node; leaving it
            // unmarked keeps the host state dirty for the next push.
            if pulled_applied || !self.group_synced.contains_key(&s.name) {
                match self.synced.get_mut(&s.name) {
                    Some(cur) => *cur = s.clone(),
                    None => {
                        self.synced.insert(s.name.clone(), s.clone());
                    }
                }
                // A pulled pseudo-group write landed on the node (and in
                // `synced` above): keep the last-pushed group state in step so
                // the next push does not re-push the pre-pull transform over
                // the script's own group state.
                if self.group_synced.contains_key(&s.name) {
                    self.group_synced.insert(s.name.clone(), s.clone());
                }
            }
            // Sync only the fields this pull changed, from the graph values just applied.
            for prop in changed_props {
                let slot_key = format!("{}/{}", s.name, prop.as_str());
                if !self.registered_slots.contains(&slot_key) {
                    continue;
                }
                let li = if prop == ScriptProperty::Text {
                    self.graph.find_text_layer(&s.name)
                } else {
                    self.graph.find_layer(&s.name)
                };
                if let Some(value) = li.and_then(|li| self.graph.property_value_string(li, prop)) {
                    self.slot_values.insert(slot_key.clone(), value.clone());
                    // Sync the engine's own `currentValue` too, typed per property kind:
                    // `slot_values` alone leaves the script reading its stale bound
                    // value on the next frame.
                    if let Err(err) = set_slot_typed(&self.engine, &slot_key, prop, &value) {
                        slot_sync_failed = true;
                        tracing::warn!("scene {}: {slot_key}: {err}", self.graph.scene_path);
                    }
                }
            }
        }
        if slot_sync_failed {
            // Drain engine disables from the failed typed syncs NOW,
            // post-apply, in the LayerExchange context: the slot that
            // trapped was struck inside the engine and may be disabled
            // there, and without this drain the host keeps it
            // registered (and stamps a later Frame-context drain with
            // the wrong reason, losing its timer-active record).
            // `drop_disabled_slots` records timer-active + failed
            // slots for the LayerExchange context and unregisters the
            // slot host-side to match.
            self.drop_disabled_slots(DisableContext::LayerExchange);
        }
        applied
    }
}

/// Field-by-field comparison of a graph layer with a script-side state.
fn layer_equals(l: &SceneLayer, st: &LayerState) -> bool {
    // Text equality is per-layer-class: only a text layer's graph text must
    // match the synced text. A non-text layer's synced `text` is the
    // script's own `thisLayer.text` value — requiring it empty there made
    // every push re-send the layer (and erase `thisLayer.text`) each frame.
    let text_eq = match &l.kind {
        SceneLayerKind::Text { text, .. } => *text == st.text,
        _ => true,
    };
    text_eq
        && l.transform.origin.to_array() == st.origin
        && l.transform.scale.to_array() == st.scale
        && l.transform.angles.to_array() == st.angles
        && l.transform.size.to_array() == st.size
        && l.color.to_array() == st.color
        && l.alpha == st.alpha
        && l.visible == st.visible
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    const Z64: [f32; 64] = [0.0; 64];
    const MONITOR: [f32; 2] = [2560.0, 1440.0];

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "truongpaper-scene-runtime-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, rel: &str, contents: &[u8]) {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, contents).unwrap();
        }

        fn vfs(&self) -> WeVirtualFileSystem {
            WeVirtualFileSystem::mount(self.0.clone(), self.0.join("core"))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const SCENE: &str = r#"{
        "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
        "objects": [
            { "name": "Hero", "image": "models/solid.json",
              "origin": { "script": "'use strict';\nexport function update(value) { value.x += 10; return value; }",
                          "value": "960 540 0" },
              "alpha": { "user": "heroalpha", "value": 1 } },
            { "name": "Mover", "image": "models/solid.json", "origin": "100 100 0",
              "visible": { "script": "export function update(v) { thisLayer.origin = thisLayer.origin.add(new Vec3(0, 5, 0)); thisScene.getLayer('Hero').color = new Vec3(1, 0, 0); return v; }",
                           "value": true } },
            { "name": "Broken", "image": "models/solid.json",
              "scale": { "script": "export function update( {", "value": "1 1 1" } }
        ]
    }"#;

    fn scene_dir(tag: &str) -> TempDir {
        let t = TempDir::new(tag);
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write("scene.json", SCENE.as_bytes());
        t
    }

    fn layer<'a>(rt: &'a SceneRuntime, name: &str) -> &'a truongpaper_renderer::SceneLayer {
        &rt.graph().layers[rt.graph().find_layer(name).unwrap()]
    }

    fn step(rt: &mut SceneRuntime) -> bool {
        rt.step(0.016, [0.5, 0.5], false, &Z64, &Z64)
    }

    #[test]
    fn cursor_world_conversion_flips_y() {
        assert_eq!(
            cursor_world_position([0.25, 0.25], [1920.0, 1080.0]),
            [480.0, 810.0, 0.0]
        );
        assert_eq!(
            cursor_world_position([0.0, 0.0], [1920.0, 1080.0]),
            [0.0, 1080.0, 0.0]
        );
        assert_eq!(
            cursor_world_position([1.0, 1.0], [1920.0, 1080.0]),
            [1920.0, 0.0, 0.0]
        );
        assert_eq!(
            cursor_screen_position([0.25, 0.75], MONITOR),
            [640.0, 1080.0]
        );
        assert_eq!(
            cursor_world_position([f32::NAN, 0.0], [100.0, 100.0]),
            [50.0, 100.0, 0.0]
        );
    }

    #[test]
    fn initial_value_expressions_are_js() {
        use ScriptProperty::*;
        assert_eq!(
            initial_value_expr(Some(Origin), "960 540 0"),
            r#"new Vec3("960 540 0")"#
        );
        assert_eq!(
            initial_value_expr(Some(Origin), r#"1"); evil("#),
            r#"new Vec3("1\"); evil(")"#
        );
        assert_eq!(
            initial_value_expr(Some(Size), "10 20"),
            r#"new Vec2("10 20")"#
        );
        // Comma-authored vectors are the same vectors: commas normalize
        // to the whitespace the Vec constructors split on (typed-vector
        // slots), and split as component separators (effect constants).
        assert_eq!(
            initial_value_expr(Some(Origin), "960,540,0"),
            r#"new Vec3("960 540 0")"#
        );
        assert_eq!(
            initial_value_expr(Some(Size), "10, 20"),
            r#"new Vec2("10  20")"#
        );
        assert_eq!(initial_value_expr(None, "0.5,0,1"), "new Vec3(0.5, 0, 1)");
        assert_eq!(initial_value_expr(Some(Alpha), "0.5"), "0.5");
        assert_eq!(initial_value_expr(Some(Alpha), "nope"), "0");
        assert_eq!(initial_value_expr(Some(Visible), "false"), "false");
        // NaN delegates to `slot_bool_value`: not a truthy number.
        assert_eq!(initial_value_expr(Some(Visible), "NaN"), "false");
        assert_eq!(initial_value_expr(Some(Visible), "0"), "false");
        assert_eq!(initial_value_expr(Some(Visible), "true"), "true");
        assert_eq!(initial_value_expr(None, "x"), r#""x""#);
        assert_eq!(initial_value_expr(None, "0.3"), "0.3");
        assert_eq!(initial_value_expr(None, "0.5 0 1"), "new Vec3(0.5, 0, 1)");
        // Effect-visibility slots are booleans: their authored initial
        // parses as a JS boolean, never a truthy "false" string.
        assert_eq!(
            initial_prop_for_slot("effectvisible.0", None),
            Some(Visible)
        );
        assert_eq!(
            initial_value_expr(initial_prop_for_slot("effectvisible.2", None), "false"),
            "false"
        );
        assert_eq!(
            initial_value_expr(initial_prop_for_slot("effectvisible.2", None), "true"),
            "true"
        );
        assert_eq!(initial_prop_for_slot("effectvisible.x", None), None);
        assert_eq!(initial_prop_for_slot("alpha", Some(Alpha)), Some(Alpha));
    }

    #[test]
    fn wedger_attribution_is_tied_to_the_victim_layer() {
        // A slot disabled by some *other* layer's re-strike syncs, or by a
        // trapping sync recorded for no layer, is not this victim's
        // wedger — crediting it tombstoned the victim while the real
        // freezer stayed enabled and unstruck.
        let mut candidates: HashMap<String, Vec<String>> = HashMap::new();
        assert!(!wedger_disabled_for(
            &candidates,
            "Victim",
            Some("Victim/scale")
        ));
        candidates.insert("Other".into(), vec!["Unrelated/scale".into()]);
        assert!(
            !wedger_disabled_for(&candidates, "Victim", Some("Victim/scale")),
            "another layer's drained slot must not wedge the victim"
        );
        candidates.insert("Victim".into(), vec!["Victim/scale".into()]);
        assert!(
            !wedger_disabled_for(&candidates, "Victim", Some("Victim/scale")),
            "the victim's own owner is a self-freeze, not a wedger"
        );
        // A same-layer slot on a different property can be the freezer of a
        // multi-slot layer: only the owner slot is excluded, so it counts.
        candidates
            .get_mut("Victim")
            .unwrap()
            .push("Victim/alpha".into());
        assert!(
            wedger_disabled_for(&candidates, "Victim", Some("Victim/scale")),
            "a same-layer non-owner slot drained by the syncs is its wedger"
        );
        candidates
            .get_mut("Victim")
            .unwrap()
            .push("Bad/alpha".into());
        assert!(
            wedger_disabled_for(&candidates, "Victim", Some("Victim/scale")),
            "a non-owner drained by the victim's own syncs is its wedger"
        );
    }

    #[test]
    fn init_assigning_this_layer_visible_survives_update_returning_value() {
        let t = scene_dir("initvisible");
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Viz", "image": "models/solid.json",
                "visible": { "script": "export function init() { thisLayer.visible = false; }\nexport function update(v) { return v; }", "value": true } },
              { "name": "Ret", "image": "models/solid.json",
                "visible": { "script": "export function init(v) { return false; }\nexport function update(v) { return v; }", "value": true } }
            ]
        }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        for _ in 0..3 {
            rt.step(0.016, [0.5, 0.5], false, &[0.0; 64], &[0.0; 64]);
        }
        assert!(!layer(&rt, "Viz").visible);
        assert!(!layer(&rt, "Ret").visible);
    }

    #[test]
    fn effect_visible_script_hides_album_art_without_media() {
        let t = scene_dir("mediaidle");
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Art", "image": "models/solid.json",
                "effects": [ { "file": "effects/tint/effect.json",
                  "visible": { "script": "export function mediaThumbnailChanged(e) { thisObject.visible = e.hasThumbnail; }", "value": false },
                  "passes": [] } ] },
              { "name": "Plain", "image": "models/solid.json" }
            ]
        }"#,
        );
        let rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        assert!(!layer(&rt, "Art").visible);
        assert!(layer(&rt, "Plain").visible);
    }

    #[test]
    fn diagnostics_overflow_note_replaces_dropped_script_notes() {
        let t = scene_dir("diagoverflow");
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Bg", "image": "models/solid.json" }
            ]
        }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        let total = truongpaper_renderer::MAX_DIAGNOSTICS + 10;
        rt.skipped_slots = (0..total).map(|i| format!("Bg/alpha{i}")).collect();
        let notes = rt.diagnostics();
        assert_eq!(notes.len(), truongpaper_renderer::MAX_DIAGNOSTICS);
        assert!(
            notes
                .last()
                .is_some_and(|n| n.contains("more SceneScript diagnostics omitted")),
            "overflow note present: {notes:?}"
        );
    }

    #[test]
    fn effect_constant_script_output_reaches_the_graph() {
        let t = scene_dir("effectconstlive");
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Bg", "image": "models/solid.json",
                "effects": [ { "file": "effects/tint/effect.json", "passes": [ { "constantshadervalues": {
                  "color": { "script": "export function update(v) { return new Vec3(0.5, 0.25, 1); }",
                             "value": "0.25 0.5 1" },
                  "alpha": { "script": "export function update(v) { return 0.75; }", "value": 1 } } } ] } ] }
            ]
        }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        step(&mut rt);
        let live = rt
            .graph()
            .effect_constant_overrides(0, 0, 0)
            .expect("scripted constants are live");
        let floats = |k: &str| truongpaper_renderer::scene_renderer::json_value_floats(&live[k]);
        assert_eq!(floats("color"), Some(vec![0.5, 0.25, 1.0]));
        assert_eq!(floats("alpha"), Some(vec![0.75]));
    }

    #[test]
    fn effect_constant_scripts_run_and_share_state() {
        let t = scene_dir("effectconst");
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Bg", "image": "models/solid.json",
                "effects": [ { "file": "effects/tint/effect.json", "passes": [ { "constantshadervalues": {
                  "color": { "script": "export function init(v) { shared.bg = v; }\nexport function update(v) { shared.bg = v; return v; }",
                             "value": "0.25 0.5 1" } } } ] } ] },
              { "name": "Reader", "image": "models/solid.json",
                "color": { "script": "export function update(v) { return new Vec3(1, 1, 1).mix(shared.bg, 1); }",
                           "value": "1 1 1" } }
            ]
        }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        assert!(rt
            .script_slots()
            .contains(&"Bg/effect.0.0.color".to_string()));
        step(&mut rt);
        assert_eq!(layer(&rt, "Reader").color.to_array(), [0.25, 0.5, 1.0]);
    }

    #[test]
    fn longest_slot_owner_uses_indexed_longest_boundary_prefix() {
        let t = scene_dir("slotowner");
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        // Slash-named candidates pulled into `synced` (the engine's
        // candidate set beyond the registered script/group layers).
        for name in ["a", "a/b"] {
            let mut st = rt.graph_layer_state("Hero");
            st.name = name.to_string();
            rt.synced.insert(name.to_string(), st);
        }
        rt.refresh_slot_candidates();
        // Longest boundary prefix wins over the shorter prefix layer.
        assert_eq!(rt.longest_slot_owner("a/b/text", "a"), Some("a/b"));
        assert_eq!(rt.longest_slot_owner("a/text", "a"), Some("a"));
        assert_eq!(rt.longest_slot_owner("a/b", "a"), Some("a/b"));
        assert_eq!(rt.longest_slot_owner("Hero/origin", "Hero"), Some("Hero"));
        // The queried layer is itself a candidate even when unregistered.
        assert_eq!(rt.longest_slot_owner("zz/prop", "zz"), Some("zz"));
        assert_eq!(rt.longest_slot_owner("zz/prop", "yy"), None);
        assert!(rt.layer_has_enabled_owner("Hero"));
        assert!(!rt.layer_has_enabled_owner("a"));
    }

    #[test]
    fn host_group_transform_changes_are_pushed_to_scripts() {
        let t = TempDir::new("grouppush");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
                { "id": 1, "name": "Group", "origin": "10 20 0", "scale": "1 1 1", "angles": "0 0 0" },
                { "id": 2, "name": "Child", "image": "models/solid.json", "parent": 1, "origin": "0 0 0" }
            ] }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        assert_eq!(
            rt.engine.layer_state("Group").unwrap().unwrap().origin,
            [10.0, 20.0, 0.0],
            "registration pushed the group transform"
        );
        // Host-side group transform change (where user-property
        // re-resolution of a bound group transform lands): the node moves.
        assert!(rt.graph.apply_layer_state(
            "Group",
            [110.0, 20.0, 0.0].into(),
            [2.0, 1.0, 1.0].into(),
            [0.0, 0.0, 0.5].into(),
            [0.0, 0.0].into(),
            [1.0, 1.0, 1.0].into(),
            1.0,
            true,
        ));
        assert!(rt.push_layers().is_ok());
        let st = rt.engine.layer_state("Group").unwrap().unwrap();
        assert_eq!(st.origin, [110.0, 20.0, 0.0]);
        assert_eq!(st.scale, [2.0, 1.0, 1.0]);
        assert_eq!(st.angles, [0.0, 0.0, 0.5]);
        assert_eq!(
            rt.group_synced["Group"].origin,
            [110.0, 20.0, 0.0],
            "last-pushed group state tracks the confirmed push"
        );
    }

    #[test]
    fn hidden_group_registers_and_pushes_invisible() {
        let t = TempDir::new("grouphidden");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
                { "id": 1, "name": "Group", "origin": "10 20 0", "visible": false },
                { "id": 2, "name": "Child", "image": "models/solid.json", "parent": 1, "origin": "0 0 0" }
            ] }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        // Registration carries the authored visibility, not always-true.
        let st = rt.engine.layer_state("Group").unwrap().unwrap();
        assert!(!st.visible, "hidden group registered invisible: {st:?}");
        assert!(!rt.group_synced["Group"].visible);
        // A host-side visibility flip is detected and pushed.
        assert!(rt.graph.apply_layer_state(
            "Group",
            [10.0, 20.0, 0.0].into(),
            [1.0, 1.0, 1.0].into(),
            [0.0, 0.0, 0.0].into(),
            [0.0, 0.0].into(),
            [1.0, 1.0, 1.0].into(),
            1.0,
            true,
        ));
        assert!(rt.push_layers().is_ok());
        let st = rt.engine.layer_state("Group").unwrap().unwrap();
        assert!(st.visible, "shown group pushed visible: {st:?}");
        assert!(rt.group_synced["Group"].visible);
    }

    #[test]
    fn same_named_groups_get_bare_name_in_scene_order() {
        // Two transform-only groups share the name "G". The later
        // group's child layer comes FIRST in layer order, so a
        // discovery-order key assignment would hand the bare name to
        // the later group; the scene-order (object-index) precompute
        // must give "G" to object 0 and "#1" to object 1.
        let t = TempDir::new("grouporder");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
                { "id": 1, "name": "G", "origin": "10 20 0" },
                { "id": 2, "name": "G", "origin": "30 40 0" },
                { "id": 3, "name": "LaterChild", "image": "models/solid.json", "parent": 2, "origin": "0 0 0" },
                { "id": 4, "name": "EarlierChild", "image": "models/solid.json", "parent": 1, "origin": "0 0 0" }
            ] }"#,
        );
        let rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        let mut by_object: std::collections::HashMap<usize, String> =
            rt.group_objects.iter().cloned().collect();
        assert_eq!(by_object.remove(&0).as_deref(), Some("G"));
        assert_eq!(by_object.remove(&1).as_deref(), Some("#1"));
        // The bare name resolves to the scene-order-first group.
        let st = rt.engine.layer_state("G").unwrap().unwrap();
        assert_eq!(st.origin, [10.0, 20.0, 0.0]);
        let st = rt.engine.layer_state("#1").unwrap().unwrap();
        assert_eq!(st.origin, [30.0, 40.0, 0.0]);
    }

    #[test]
    fn layered_parent_does_not_consume_a_group_key() {
        // Object 0 is itself a layer (unnamed, id-keyed "5") acting as
        // a parent; object 1 is a real group literally named "#0".
        // If the layered parent took part in the group-key precompute
        // its empty-name fallback "#0" would consume the real group's
        // bare name and push it to "#1".
        let t = TempDir::new("grouplayered");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br##"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
                { "id": 5, "image": "models/solid.json", "origin": "1 2 0" },
                { "id": 6, "name": "#0", "origin": "7 8 0" },
                { "id": 7, "name": "LayeredChild", "image": "models/solid.json", "parent": 5, "origin": "0 0 0" },
                { "id": 8, "name": "GroupChild", "image": "models/solid.json", "parent": 6, "origin": "0 0 0" }
            ] }"##,
        );
        let rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        assert!(
            rt.group_objects.contains(&(1usize, "#0".to_string())),
            "real group keeps its bare name: {:?}",
            rt.group_objects
        );
        assert!(
            !rt.group_objects.iter().any(|(object, _)| *object == 0),
            "layered parent is a layer, not a pseudo-group: {:?}",
            rt.group_objects
        );
        let st = rt.engine.layer_state("#0").unwrap().unwrap();
        assert_eq!(st.origin, [7.0, 8.0, 0.0]);
    }

    #[test]
    fn canonical_retry_never_lands_on_a_literal_hash_named_group() {
        // Slice-97 leg: object 0 is a group literally named `#1`;
        // object 1 is an unnamed group whose `#1` primary collides with
        // that literal name, so it registers under the fallback `#1#`.
        // A script pull for `#1#` misses graph resolution and retries
        // under the canonical `#1` — which the pseudo-layer NAME scan
        // would land on object 0 (the literal group), not on object 1.
        // The retry must be refused: neither node's transform moves.
        let t = TempDir::new("grouplitname");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br##"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
                { "id": 10, "name": "#1", "origin": "7 8 0" },
                { "id": 11, "origin": "1 2 0" },
                { "id": 12, "name": "InnerChild", "image": "models/solid.json", "parent": 11, "origin": "0 0 0" },
                { "id": 13, "name": "LiteralChild", "image": "models/solid.json", "parent": 10, "origin": "0 0 0" }
            ] }"##,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        assert!(
            rt.group_objects.contains(&(0usize, "#1".to_string())),
            "literal group keeps its bare name: {:?}",
            rt.group_objects
        );
        assert!(
            rt.group_objects.contains(&(1usize, "#1#".to_string())),
            "unnamed group falls back to #1#: {:?}",
            rt.group_objects
        );
        let literal_before = rt.graph.object_node(0).unwrap().1.origin.to_array();
        let unnamed_before = rt.graph.object_node(1).unwrap().1.origin.to_array();
        assert_eq!(literal_before, [7.0, 8.0, 0.0]);
        assert_eq!(unnamed_before, [1.0, 2.0, 0.0]);
        // A script write to the fallback-keyed group.
        let mut pulled = rt.engine.layer_state("#1#").unwrap().unwrap();
        pulled.origin = [55.0, 66.0, 0.0];
        let applied = rt.apply_pulled(vec![pulled]);
        assert_eq!(applied, 0, "the misdirectable retry must not land anywhere");
        assert_eq!(
            rt.graph.object_node(0).unwrap().1.origin.to_array(),
            literal_before,
            "the literal `#1` group's node must not receive the write"
        );
        assert_eq!(
            rt.graph.object_node(1).unwrap().1.origin.to_array(),
            unnamed_before,
            "the write is dropped rather than written through to the literal group"
        );
    }

    #[test]
    fn scripts_move_layers_and_broken_scripts_are_skipped() {
        let t = scene_dir("move");
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        assert_eq!(rt.script_slots(), ["Hero/origin", "Mover/visible"]);
        assert_eq!(rt.skipped_script_slots(), ["Broken/scale"]);
        assert_eq!(
            layer(&rt, "Hero").transform.origin.to_array(),
            [970.0, 540.0, 0.0]
        );

        assert!(step(&mut rt));
        assert_eq!(
            layer(&rt, "Hero").transform.origin.to_array(),
            [980.0, 540.0, 0.0]
        );
        // thisLayer / thisScene writes come back into the graph.
        assert_eq!(
            layer(&rt, "Mover").transform.origin.to_array(),
            [100.0, 110.0, 0.0]
        );
        assert_eq!(layer(&rt, "Hero").color.to_array(), [1.0, 0.0, 0.0]);
        let hero_world = layer(&rt, "Hero").world_matrix.w_axis;
        assert_eq!((hero_world.x, hero_world.y), (980.0, 540.0));

        assert!(step(&mut rt));
        assert_eq!(
            layer(&rt, "Hero").transform.origin.to_array(),
            [990.0, 540.0, 0.0]
        );
        assert_eq!(
            layer(&rt, "Mover").transform.origin.to_array(),
            [100.0, 115.0, 0.0]
        );
        assert!((rt.elapsed() - 0.032).abs() < 1e-6);
    }

    #[test]
    fn paused_step_is_a_noop() {
        let t = scene_dir("paused");
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        rt.set_paused(true);
        assert!(rt.is_paused());
        assert!(!step(&mut rt));
        assert_eq!(
            layer(&rt, "Hero").transform.origin.to_array(),
            [970.0, 540.0, 0.0]
        );
        assert_eq!(rt.elapsed(), 0.0);
        assert_eq!(rt.camera().time, 0.0);
        rt.set_paused(false);
        assert!(step(&mut rt));
        assert_eq!(
            layer(&rt, "Hero").transform.origin.to_array(),
            [980.0, 540.0, 0.0]
        );
    }

    #[test]
    fn user_properties_change_alpha_and_reach_scripts() {
        let t = scene_dir("props");
        let mut rt = SceneRuntime::load(
            &t.vfs(),
            "scene.json",
            Some(r#"{"heroalpha": 0.5}"#),
            MONITOR,
        )
        .unwrap();
        assert_eq!(layer(&rt, "Hero").alpha, 0.5);
        rt.apply_user_properties(r#"{"heroalpha": 0.25}"#).unwrap();
        assert_eq!(layer(&rt, "Hero").alpha, 0.25);
        assert!(rt.apply_user_properties("not json").is_err());

        // The script context sees the merged value too.
        let t2 = TempDir::new("props-js");
        t2.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 10, "height": 10 }"#,
        );
        t2.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 100, "height": 100 } }, "objects": [
                { "name": "A", "image": "models/solid.json",
                  "alpha": { "script": "export function update(v) { return engine.userProperties.fade ?? 1; }", "value": 1 } } ] }"#,
        );
        let mut rt = SceneRuntime::load(&t2.vfs(), "scene.json", None, [100.0, 100.0]).unwrap();
        step(&mut rt);
        assert_eq!(layer(&rt, "A").alpha, 1.0);
        rt.apply_user_properties(r#"{"fade": 0.3}"#).unwrap();
        step(&mut rt);
        assert!((layer(&rt, "A").alpha - 0.3).abs() < 1e-6);
    }

    fn text_of(rt: &SceneRuntime, name: &str) -> String {
        match &layer(rt, name).kind {
            truongpaper_renderer::SceneLayerKind::Text { text, .. } => text.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn text_scripts_drive_layer_text_each_frame() {
        let t = TempDir::new("text");
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 100, "height": 100 } }, "objects": [
                { "name": "Clock", "size": "100 20",
                  "text": { "script": "let n = 0;\nexport function update(v) { n += 1; return 'tick ' + n; }", "value": "init" } },
                { "name": "Other", "text": "x",
                  "visible": { "script": "export function update(v) { thisScene.getLayer('Other').text = 'set by script'; return v; }", "value": true } }
            ] }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, [100.0, 100.0]).unwrap();
        // The editor placeholder ("init") is never exposed: scripts settle before the first draw.
        assert_eq!(text_of(&rt, "Clock"), "tick 1");
        assert_eq!(text_of(&rt, "Other"), "set by script");
        step(&mut rt);
        assert_eq!(text_of(&rt, "Clock"), "tick 2");
        step(&mut rt);
        assert_eq!(text_of(&rt, "Clock"), "tick 3");
    }

    #[test]
    fn text_scripts_that_only_write_this_layer_keep_their_text() {
        // RetroLake's 12h clocks: `update` sets `thisLayer.text` and returns nothing. The
        // editor placeholder must not come back over the time.
        let t = TempDir::new("text-thislayer");
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 100, "height": 100 } }, "objects": [
                { "name": "Clock", "size": "100 20",
                  "text": { "script": "let n = 0;\nexport function update() { n += 1; if (n % 2) thisLayer.text = 'tick ' + n; }", "value": "clock" } }
            ] }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, [100.0, 100.0]).unwrap();
        assert_eq!(text_of(&rt, "Clock"), "tick 1");
        step(&mut rt);
        // This frame wrote nothing: the text stays.
        assert_eq!(text_of(&rt, "Clock"), "tick 1");
        step(&mut rt);
        assert_eq!(text_of(&rt, "Clock"), "tick 3");
        rt.apply_user_properties("{}").unwrap();
        step(&mut rt);
        assert_ne!(text_of(&rt, "Clock"), "clock");
    }

    #[test]
    fn text_script_reaches_text_layer_sharing_a_name_with_a_picture() {
        let t = TempDir::new("text-dup");
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 100, "height": 100 } }, "objects": [
                { "name": "Same", "image": "models/pic.json", "size": "100 100" },
                { "name": "Same", "size": "100 20",
                  "text": { "script": "export function update(v) { return '12:34'; }", "value": "<Clock>" } }
            ] }"#,
        );
        let rt = SceneRuntime::load(&t.vfs(), "scene.json", None, [100.0, 100.0]).unwrap();
        let texts: Vec<_> = rt
            .graph()
            .layers
            .iter()
            .filter_map(|l| match &l.kind {
                truongpaper_renderer::SceneLayerKind::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["12:34".to_string()]);
    }

    #[test]
    fn text_scripts_reach_text_layers_sharing_one_name() {
        let t = TempDir::new("text-dup2");
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 100, "height": 100 } }, "objects": [
                { "id": 1, "name": "Clock", "size": "100 20",
                  "text": { "script": "export function update(v) { return 'one'; }", "value": "<Clock>" } },
                { "id": 2, "name": "Clock", "size": "100 20",
                  "text": { "script": "export function update(v) { return 'two'; }", "value": "<Clock>" } }
            ] }"#,
        );
        let rt = SceneRuntime::load(&t.vfs(), "scene.json", None, [100.0, 100.0]).unwrap();
        let texts: Vec<_> = rt
            .graph()
            .layers
            .iter()
            .filter_map(|l| match &l.kind {
                truongpaper_renderer::SceneLayerKind::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["one".to_string(), "two".to_string()]);
    }

    #[test]
    fn diagnostics_report_skipped_content_and_merge_external_notes() {
        let t = scene_dir("diag");
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        let d = rt.diagnostics();
        assert!(
            d.iter()
                .any(|m| m.contains("Broken/scale") && m.contains("skipped")),
            "{d:?}"
        );
        rt.add_diagnostics(["Effect waterwaves.json skipped: shader failed to compile".into()]);
        rt.add_diagnostics(["Effect waterwaves.json skipped: shader failed to compile".into()]);
        let d = rt.diagnostics();
        assert_eq!(
            d.iter().filter(|m| m.contains("waterwaves")).count(),
            1,
            "deduplicated"
        );
        rt.add_diagnostics((0..80).map(|i| format!("note {i}")));
        assert_eq!(rt.diagnostics().len(), 50);
    }

    #[test]
    fn slice97_number_text_and_diagnostics_legs() {
        // NaN legs: a NaN script value is never truthy visibility, and
        // a NaN alpha/brightness initial reads as the finite 0.
        assert!(!slot_bool_value("NaN"));
        assert!(!slot_bool_value("  NaN  "));
        assert!(!slot_bool_value("0"));
        assert!(!slot_bool_value("false"));
        assert!(slot_bool_value("1"));
        assert!(slot_bool_value("-0.5"));
        assert_eq!(initial_value_expr(Some(ScriptProperty::Alpha), "NaN"), "0");
        assert_eq!(
            initial_value_expr(Some(ScriptProperty::Brightness), "inf"),
            "0"
        );
        // Padded-text leg: a Text property's authored whitespace is
        // content — the initial expression keeps the raw (untrimmed)
        // string, unlike the numeric/boolean spellings that trim.
        assert_eq!(
            initial_value_expr(Some(ScriptProperty::Text), "  padded  "),
            "\"  padded  \""
        );
        assert_eq!(
            initial_value_expr(Some(ScriptProperty::Text), " padded"),
            "\" padded\""
        );
        // Diag-cap leg: external notes dedupe and the merged log
        // stays capped at 50 even with duplicates flooding past the
        // cap; `replace_diagnostics` resets the external set.
        let t = scene_dir("diag-cap");
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        rt.add_diagnostics((0..80).map(|i| format!("cap-note {}", i % 40)));
        let d = rt.diagnostics();
        assert!(d.len() <= 50, "diagnostics never exceed the cap: {d:?}");
        assert_eq!(
            d.iter().filter(|m| m.contains("cap-note")).count(),
            40,
            "distinct external notes deduped under the cap"
        );
        // Flooding past the cap with further distinct notes saturates
        // at exactly 50 merged entries.
        rt.add_diagnostics((0..80).map(|i| format!("flood-note {i}")));
        assert_eq!(rt.diagnostics().len(), 50, "diagnostics capped at 50");
        rt.replace_diagnostics(["only-this".to_string()]);
        let d = rt.diagnostics();
        assert!(d.iter().any(|m| m == "only-this"), "{d:?}");
        assert!(
            !d.iter().any(|m| m.contains("cap-note")),
            "replace drops the previous external notes: {d:?}"
        );
        assert!(d.len() <= 50);
    }

    #[test]
    fn cursor_events_and_input_reach_scripts() {
        let t = TempDir::new("cursor");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 10, "height": 10 }"#,
        );
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 1000, "height": 500 } }, "objects": [
                { "name": "C", "image": "models/solid.json",
                  "origin": { "script": "export function cursorClick(e) { thisLayer.origin = new Vec3(e.x, e.y, 0); }\nexport function update(v) { return v; }", "value": "0 0 0" } },
                { "name": "F", "image": "models/solid.json",
                  "origin": { "script": "export function update(v) { return new Vec3(input.cursorWorldPosition.x, input.cursorWorldPosition.y, input.cursorLeftDown ? 1 : 0); }", "value": "0 0 0" } } ] }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, [2000.0, 1000.0]).unwrap();
        rt.dispatch_cursor(CursorEventKind::Click, [0.1, 0.2])
            .unwrap();
        assert_eq!(
            layer(&rt, "C").transform.origin.to_array(),
            [100.0, 400.0, 0.0]
        );

        rt.step(0.016, [0.5, 0.0], true, &Z64, &Z64);
        assert_eq!(
            layer(&rt, "F").transform.origin.to_array(),
            [500.0, 500.0, 1.0]
        );
    }

    #[test]
    fn cursor_handler_writes_before_throwing_are_pulled_before_the_error_surfaces() {
        let t = TempDir::new("cursor-throw");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 10, "height": 10 }"#,
        );
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 1000, "height": 500 } }, "objects": [
                { "name": "C", "image": "models/solid.json",
                  "origin": { "script": "export function cursorClick(e) { thisLayer.origin = new Vec3(e.x, e.y, 0); while (true) {} }", "value": "0 0 0" } } ] }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, [2000.0, 1000.0]).unwrap();
        // The handler writes its layer, then overruns its budget, so the
        // dispatch surfaces an Err: the write must still be pulled into the
        // graph before that error propagates (a per-handler throw alone is
        // caught inside the engine and returns Ok, never reaching this path).
        let result = rt.dispatch_cursor(CursorEventKind::Click, [0.1, 0.2]);
        assert!(result.is_err(), "the handler error still propagates");
        assert_eq!(
            layer(&rt, "C").transform.origin.to_array(),
            [100.0, 400.0, 0.0],
            "thisLayer writes made before the failure are salvaged, not lost"
        );
    }

    #[test]
    fn camera_and_particles_step() {
        let t = TempDir::new("camera");
        t.write(
            "particles/sparks.json",
            br#"{ "maxcount": 32, "emitter": [ { "name": "boxrandom", "rate": 100 } ], "renderer": [ { "name": "sprite" } ] }"#,
        );
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 },
                     "cameraparallax": true, "cameraparallaxamount": 1, "cameraparallaxdelay": 0,
                     "cameraparallaxmouseinfluence": 1 },
                 "objects": [ { "name": "Spark", "particle": "particles/sparks.json", "origin": "960 540 0" } ] }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        assert!(rt.script_slots().is_empty());
        let spark = rt.graph().find_layer("Spark").unwrap();
        assert_eq!(
            rt.graph().particle_system(spark).unwrap().particles.len(),
            0
        );
        rt.step(0.1, [1.0, 0.0], false, &Z64, &Z64);
        assert!(!rt
            .graph()
            .particle_system(spark)
            .unwrap()
            .particles
            .is_empty());
        assert!((rt.camera().time - 0.1).abs() < 1e-6);
        // Top-right cursor -> pointer (1, 1) in scene orientation.
        assert_eq!(rt.camera().pointer.to_array(), [1.0, 1.0]);
    }

    /// Minimal 16-bit mono PCM WAV.
    fn wav_bytes(frames: usize) -> Vec<u8> {
        let data_len = (frames * 2) as u32;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend((36 + data_len).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend(16u32.to_le_bytes());
        b.extend(1u16.to_le_bytes());
        b.extend(1u16.to_le_bytes());
        b.extend(8_000u32.to_le_bytes());
        b.extend(16_000u32.to_le_bytes());
        b.extend(2u16.to_le_bytes());
        b.extend(16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend(data_len.to_le_bytes());
        b.extend(vec![0u8; frames * 2]);
        b
    }

    #[test]
    fn sound_plans_follow_scene_and_user_properties() {
        let t = TempDir::new("sound");
        for name in ["a.wav", "r1.wav", "r2.wav"] {
            t.write(&format!("sounds/{name}"), &wav_bytes(16));
        }
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 100, "height": 100 } }, "objects": [
                { "name": "Ambience", "sound": ["sounds/a.wav"], "volume": { "user": "vol", "value": 0.5 } },
                { "name": "Rain", "sound": ["sounds/r1.wav", "sounds/r2.wav"], "playbackmode": "random" },
                { "name": "Missing", "sound": ["sounds/missing.wav"] },
                { "name": "Hidden", "sound": ["sounds/a.wav"], "visible": { "user": "show", "value": false } },
                { "name": "Escape", "sound": ["../secret.wav"] } ] }"#,
        );
        let vfs = t.vfs();
        let mut rt = SceneRuntime::load(&vfs, "scene.json", None, [100.0, 100.0]).unwrap();
        let plans = rt.sound_plans(&vfs, 0.8, &mut SoundRng::new(1));
        let names: Vec<&str> = plans.iter().map(|p| p.object_name.as_str()).collect();
        assert_eq!(names, ["Ambience", "Rain"]);
        assert!((plans[0].volume - 0.4).abs() < 1e-6);
        assert_eq!(plans[0].mode, truongpaper_audio::SoundPlaybackMode::Loop);
        assert_eq!(plans[1].mode, truongpaper_audio::SoundPlaybackMode::Random);
        assert!(plans[1].path.starts_with("sounds/r"));

        let pick = |seed| {
            let mut rng = SoundRng::new(seed);
            (0..16)
                .map(|_| rt.sound_plans(&vfs, 1.0, &mut rng)[1].path.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(pick(9), pick(9), "seeded selection is deterministic");
        let mut seen = pick(9);
        seen.sort();
        seen.dedup();
        assert_eq!(seen, ["sounds/r1.wav", "sounds/r2.wav"]);

        rt.apply_user_properties(r#"{"vol": 1.0, "show": true}"#)
            .unwrap();
        let plans = rt.sound_plans(&vfs, 1.0, &mut SoundRng::from_time());
        let names: Vec<&str> = plans.iter().map(|p| p.object_name.as_str()).collect();
        assert_eq!(names, ["Ambience", "Rain", "Hidden"]);
        assert_eq!(plans[0].volume, 1.0);
        assert_eq!(t.path().join("sounds").read_dir().unwrap().count(), 3);
    }

    #[test]
    fn missing_scene_is_an_error() {
        let t = TempDir::new("missing");
        assert!(SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).is_err());
    }

    fn bound_scene() -> TempDir {
        let t = TempDir::new("bound");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 10, "height": 10 }"#,
        );
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 1000, "height": 1000 } }, "objects": [
                { "name": "Gate", "image": "models/solid.json",
                  "visible": { "user": { "name": "mode", "condition": "2" }, "value": false } },
                { "name": "Pick", "image": "models/solid.json",
                  "visible": { "user": { "name": "flag", "condition": "1" }, "value": false } },
                { "name": "Fx", "image": "models/solid.json",
                  "effects": [ { "file": "effects/x/effect.json",
                    "visible": { "user": "fxon", "value": true },
                    "passes": [ { "constantshadervalues": { "amount": { "user": "amt", "value": 0.5 } } } ] } ] },
                { "name": "Scripted", "image": "models/solid.json",
                  "alpha": { "script": "export var scriptProperties = createScriptProperties().addCheckbox({ name: 'on', value: false }).finish();\nexport function update(v) { return scriptProperties.on ? 1 : 0.2; }",
                             "scriptproperties": { "on": { "user": "flag", "value": false } }, "value": 1 } },
                { "name": "Moved", "image": "models/solid.json",
                  "origin": { "script": "let x = 5;\nexport function update(v) { return new Vec3(x, 7, 0); }\nexport function applyUserProperties(p) { if (p.px !== undefined) x = p.px; }", "value": "0 0 0" } }
            ] }"#,
        );
        t
    }

    #[test]
    fn condition_bindings_and_saved_values_apply_at_load_and_live() {
        let t = bound_scene();
        // Saved values arrive both as plain values and as project.json property objects.
        let props = r#"{"mode": {"type":"combo","value":"2"}, "flag": true, "px": 40}"#;
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", Some(props), MONITOR).unwrap();
        step(&mut rt);
        assert!(
            layer(&rt, "Gate").visible,
            "combo condition matches at load"
        );
        assert!(layer(&rt, "Pick").visible, "bool matches condition \"1\"");
        assert_eq!(
            layer(&rt, "Scripted").alpha,
            1.0,
            "bound scriptproperties at load"
        );
        assert_eq!(
            layer(&rt, "Moved").transform.origin.x,
            40.0,
            "applyUserProperties at load"
        );

        rt.apply_user_properties(r#"{"mode": "3", "flag": false, "px": 80}"#)
            .unwrap();
        step(&mut rt);
        assert!(!layer(&rt, "Gate").visible);
        assert!(!layer(&rt, "Pick").visible);
        assert_eq!(
            layer(&rt, "Scripted").alpha,
            0.2,
            "scriptproperties re-bound live"
        );
        assert_eq!(layer(&rt, "Moved").transform.origin.x, 80.0);
    }

    #[test]
    fn render_epoch_changes_only_for_baked_bindings() {
        let t = bound_scene();
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        let e0 = rt.graph().render_epoch();
        rt.apply_user_properties(r#"{"mode": "3"}"#).unwrap();
        assert_eq!(rt.graph().render_epoch(), e0);
        rt.apply_user_properties(r#"{"amt": 2}"#).unwrap();
        let e1 = rt.graph().render_epoch();
        assert!(e1 > e0, "effect shader constant is baked into the GPU plan");
        rt.apply_user_properties(r#"{"fxon": false}"#).unwrap();
        assert!(rt.graph().render_epoch() > e1, "effect visibility too");
    }

    /// Persica's clock: origin = screenResolution / 100 * percent, in a 3840x2160 scene.
    #[test]
    fn percent_of_screen_origin_scripts_stay_on_canvas_on_retina() {
        let t = TempDir::new("percent-origin");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 3840, "height": 2160 } },
            "objects": [ { "name": "Clock", "image": "models/solid.json",
              "origin": { "script": "let ox = 960; let oy = 1035;\nexport function update(v) { return new Vec3(ox, oy, v.z); }\nexport function applyUserProperties(p) { if (p.cx != undefined) ox = (engine.screenResolution.x/100)*p.cx; if (p.cy != undefined) oy = (engine.screenResolution.y/100)*p.cy; }",
                          "value": "1920 1080 0" } } ]
            }"#,
        );
        let props = r#"{"cx":100,"cy":100}"#;
        let origin = |monitor: [f32; 2]| {
            let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", Some(props), monitor).unwrap();
            step(&mut rt);
            layer(&rt, "Clock").transform.origin.to_array()
        };
        // Physical pixels put the layer off the top of the 2160-high canvas...
        assert_eq!(origin([3456.0, 2234.0])[1], 2234.0);
        // ...the logical size the desktop host passes keeps it near the centre.
        let logical = crate::desktop_host::scene_monitor_size(3456, 2234, 2.0);
        assert_eq!(logical, [1728.0, 1117.0]);
        let o = origin(logical);
        assert_eq!((o[0], o[1]), (1728.0, 1117.0));
        assert!(o[1] < 2160.0);
    }

    #[test]
    fn hanging_script_is_disabled_and_others_keep_running() {
        let t = TempDir::new("breaker");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Hang", "image": "models/solid.json", "origin": "0 0 0",
                "alpha": { "script": "let n = 0; export function update(v) { if (n++ > 0) { while (true) {} } return v; }", "value": 1 } },
              { "name": "Move", "image": "models/solid.json", "origin": "0 0 0",
                "scale": { "script": "export function update(v) { return new Vec3(v.x + 1, 1, 1); }", "value": "1 1 1" } } ]
            }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        assert_eq!(rt.script_slots().len(), 2);
        for _ in 0..4 {
            step(&mut rt);
        }
        assert_eq!(rt.script_slots().len(), 1, "{:?}", rt.script_slots());
        assert!(rt.diagnostics().iter().any(|d| d.contains("disabled")));
        let before = layer(&rt, "Move").transform.scale.x;
        step(&mut rt);
        assert!(layer(&rt, "Move").transform.scale.x > before);
    }

    #[test]
    fn throwing_script_is_disabled_and_reported_and_unchanged_slots_stay_applied() {
        let t = TempDir::new("thrower");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Bad", "image": "models/solid.json", "origin": "0 0 0",
                "alpha": { "script": "let n = 0; export function update(v) { if (n++ > 0) throw new Error('boom'); return v; }", "value": 1 } },
              { "name": "Still", "image": "models/solid.json", "origin": "0 0 0",
                "scale": { "script": "export function update(v) { return new Vec3(2, 2, 2); }", "value": "1 1 1" } } ]
            }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        rt.engine
            .set_error_disable_after(std::time::Duration::from_millis(30));
        rt.engine.set_error_disable_min_frames(2);
        step(&mut rt);
        step(&mut rt);
        step(&mut rt);
        step(&mut rt);
        assert_eq!(rt.script_slots().len(), 1, "{:?}", rt.script_slots());
        assert!(rt
            .diagnostics()
            .iter()
            .any(|d| d.contains("threw on every frame")));
        // A property written by someone else is restored once user properties change, and a
        // value that did not change is not lost.
        assert_eq!(layer(&rt, "Still").transform.scale.x, 2.0);
        rt.apply_user_properties("{}").unwrap();
        step(&mut rt);
        assert_eq!(layer(&rt, "Still").transform.scale.x, 2.0);
        // The disabled slot is re-enabled by the property change.
        assert_eq!(rt.script_slots().len(), 2, "{:?}", rt.script_slots());
        assert!(!rt
            .diagnostics()
            .iter()
            .any(|d| d.contains("threw on every frame")));
    }

    #[test]
    fn collect_wedged_sole_slot_drains_timer_active_on_pull_success() {
        let t = TempDir::new("collectwedged");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Bad", "image": "models/solid.json", "origin": "0 0 0",
                "alpha": { "script": "export function update(v) { thisLayer.origin = new Proxy({}, { getOwnPropertyDescriptor() { throw new Error('wedge'); } }); return v; }", "value": 1 } } ]
        }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        assert_eq!(rt.script_slots().len(), 1, "{:?}", rt.script_slots());
        // Each successful pull collects past the wedged layer (per-layer
        // isolation) and strikes its owner; at the threshold the engine
        // disables it while still returning Ok.
        for _ in 0..16 {
            rt.pull_layers().expect("wedged collect isolates per layer");
            if rt.script_slots().is_empty() {
                break;
            }
        }
        assert!(
            rt.script_slots().is_empty(),
            "the wedged sole slot must be drained by the pull itself: {:?}",
            rt.script_slots()
        );
        assert!(
            rt.timer_active_slots.iter().any(|s| s == "Bad/alpha"),
            "pull-drained slot stays timer-active so its timers keep stepping: {:?}",
            rt.timer_active_slots
        );
        assert!(rt.wants_script_frames());
        assert!(rt
            .diagnostics()
            .iter()
            .any(|d| d.contains("layer read/sync trapped")));
    }

    #[test]
    fn self_frozen_layer_sync_field_disables_the_freezer_and_unwedges_step() {
        let t = TempDir::new("selffreeze");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Bad", "image": "models/solid.json", "origin": "0 0 0",
                "alpha": { "script": "let n = 1; export function update(v) { Object.freeze(thisLayer); return ++n; }", "value": 1 } },
              { "name": "Still", "image": "models/solid.json", "origin": "0 0 0",
                "scale": { "script": "export function update(v) { return new Vec3(2, 2, 2); }", "value": "1 1 1" } } ]
        }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        assert_eq!(rt.script_slots().len(), 2, "{:?}", rt.script_slots());
        // Bad freezes its own layer on the first update; every later push
        // then has its `setField` rejected. The read-back strikes must not
        // be forgiven by the successful reads: the freezer (owner here)
        // disables at threshold and pushes stop bailing, so Still keeps
        // stepping instead of every script freezing behind the bail.
        for _ in 0..8 {
            step(&mut rt);
        }
        assert!(
            !rt.script_slots().contains(&"Bad/alpha".to_string()),
            "the self-freezing slot must be disabled: {:?}",
            rt.script_slots()
        );
        assert!(
            rt.script_slots().contains(&"Still/scale".to_string()),
            "the innocent slot stays registered: {:?}",
            rt.script_slots()
        );
        assert_eq!(layer(&rt, "Still").transform.scale.x, 2.0);
        assert!(
            rt.push_layers().is_ok(),
            "pushes no longer bail every frame once the freezer is drained"
        );
    }

    #[test]
    fn frozen_by_another_script_layer_is_accepted_once_the_wedger_is_disabled() {
        let t = TempDir::new("wedgervictim");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Bad", "image": "models/solid.json", "origin": "0 0 0",
                "alpha": { "script": "let done = false; let n = 1; export function update(v) { if (!done) { done = true; Object.freeze(thisScene.getLayer('Victim')); } return ++n; }", "value": 1 } },
              { "name": "Victim", "image": "models/solid.json", "origin": "0 0 0",
                "scale": { "script": "let n = 1; export function update(v) { return new Vec3(++n, ++n, ++n); }", "value": "1 1 1" } } ]
        }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        assert_eq!(rt.script_slots().len(), 2, "{:?}", rt.script_slots());
        // Bad freezes Victim's layer; every host push to Victim is then
        // rejected. The re-strike syncs must disable the wedger (Bad), not
        // the victim's owner, and the victim layer must then be accepted as
        // synced so pushes stop bailing and Victim keeps stepping.
        for _ in 0..10 {
            step(&mut rt);
        }
        assert!(
            !rt.script_slots().contains(&"Bad/alpha".to_string()),
            "the freezing wedger slot must be disabled: {:?}",
            rt.script_slots()
        );
        assert!(
            rt.script_slots().contains(&"Victim/scale".to_string()),
            "the victim owner stays registered: {:?}",
            rt.script_slots()
        );
        assert!(
            rt.push_layers().is_ok(),
            "pushes no longer bail every frame once the wedger is drained"
        );
        let before = layer(&rt, "Victim").transform.scale.x;
        step(&mut rt);
        assert!(
            layer(&rt, "Victim").transform.scale.x > before,
            "the victim script keeps stepping after the wedger drained ({} -> {})",
            before,
            layer(&rt, "Victim").transform.scale.x
        );
        assert!(rt.push_layers().is_ok(), "later pushes stay accepted");
    }

    #[test]
    fn pulled_thislayer_write_to_own_bound_property_survives_reapply() {
        let t = TempDir::new("pulled-visible");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Gate", "image": "models/solid.json", "origin": "0 0 0",
                "visible": { "script": "export function update(v) { thisLayer.visible = false; return v; }", "value": true } }
            ]
        }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        step(&mut rt);
        assert!(!layer(&rt, "Gate").visible, "pulled write applies");
        step(&mut rt);
        assert!(
            !layer(&rt, "Gate").visible,
            "slot re-apply must not overwrite the pulled write with the stale return value"
        );
    }

    #[test]
    fn settle_skips_scripts_while_paused() {
        let t = TempDir::new("paused-settle");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Count", "image": "models/solid.json", "origin": "0 0 0",
                "alpha": { "script": "let n = 0; export function update(v) { n += 1; return n; }", "value": 1 } }
            ]
        }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        step(&mut rt);
        assert_eq!(layer(&rt, "Count").alpha, 2.0);
        rt.set_paused(true);
        rt.apply_user_properties("{}").unwrap();
        // The property change re-resolved the bound alpha to its scene value (1); a settle
        // frame would have run the script again and left 3 there.
        assert_eq!(
            layer(&rt, "Count").alpha,
            1.0,
            "paused settle must not fabricate a frame"
        );
        rt.set_paused(false);
        step(&mut rt);
        assert_eq!(
            layer(&rt, "Count").alpha,
            3.0,
            "exactly one more update ran"
        );
    }

    #[test]
    fn effectvisible_results_apply_to_graph_effect_visibility() {
        let t = TempDir::new("fxvisible");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 100, "height": 50 }"#,
        );
        t.write(
            "scene.json",
            br#"{
            "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
            "objects": [
              { "name": "Fx", "image": "models/solid.json", "origin": "0 0 0",
                "effects": [ { "file": "effects/fx.json",
                  "visible": { "script": "export function update(v) { return false; }", "value": true } } ] }
            ]
        }"#,
        );
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        step(&mut rt);
        let fx = layer(&rt, "Fx");
        assert_eq!(fx.effects.len(), 1);
        assert!(
            !fx.effects[0].visible.default_value(),
            "effectvisible result must reach the graph, not be discarded"
        );
        assert!(
            rt.effect_render_epoch() > 0,
            "the host must learn to reload the renderer"
        );
    }

    #[test]
    fn cursor_events_without_handlers_leave_layers_alone() {
        let t = scene_dir("nohandler");
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        step(&mut rt);
        let before = layer(&rt, "Hero").transform.origin;
        rt.dispatch_cursor(CursorEventKind::Move, [0.1, 0.9])
            .unwrap();
        assert_eq!(layer(&rt, "Hero").transform.origin, before);
    }

    #[test]
    fn push_skips_unchanged_layers() {
        let t = scene_dir("pushnoop");
        let rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        for i in 0..rt.script_layers.len() {
            let key = rt.script_layers[i].1.clone();
            let st = rt.synced.get(&key).cloned().unwrap();
            assert_eq!(rt.layer_matches(i, &st), rt.graph_layer_state(&key) == st);
        }
        let key = rt.script_layers[0].1.clone();
        let mut st = rt.synced.get(&key).cloned().unwrap();
        st.alpha += 0.5;
        assert!(!rt.layer_matches(0, &st));
    }
}
