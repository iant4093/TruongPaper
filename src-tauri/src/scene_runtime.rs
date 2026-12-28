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
//! [`SceneScriptEngine`] wraps a QuickJS runtime and is not `Send`: keep a `SceneRuntime` on the
//! thread that created it (the monitor's render thread).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use truongpaper_audio::{effective_volume, SoundLayerPlan, SoundPlaybackMode};
use truongpaper_renderer::timeline::TimelineState;
use truongpaper_renderer::{
    CameraState, DiagnosticsLog, SceneGraph, SceneLayer, SceneLayerKind, ScriptProperty,
    TextureAnimState,
};
use truongpaper_scenescript::{
    AnimationControl, CursorEventKind, EffectControls, FrameInput, InputState, LayerState,
    SceneControls, SceneLayers, SceneScriptEngine, ScriptCommand, SoundControl, LOAD_BUDGET,
};
use truongpaper_we_formats::scene_schema::{resolve_bound_bool, resolve_bound_value};
use truongpaper_we_formats::WeVirtualFileSystem;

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

fn finite_cursor(c: [f32; 2]) -> [f32; 2] {
    let f = |v: f32| if v.is_finite() { v } else { 0.5 };
    [f(c[0]), f(c[1])]
}

/// JS expression for a slot's initial value: `register_property_script` evaluates it as code.
fn initial_value_expr(prop: Option<ScriptProperty>, raw: &str) -> String {
    let raw = raw.trim();
    let js_string = || serde_json::to_string(raw).unwrap_or_else(|_| "\"\"".into());
    match prop {
        Some(
            ScriptProperty::Origin
            | ScriptProperty::Scale
            | ScriptProperty::Angles
            | ScriptProperty::Color,
        ) => format!("new Vec3({})", js_string()),
        Some(ScriptProperty::Size) => format!("new Vec2({})", js_string()),
        Some(ScriptProperty::Alpha | ScriptProperty::Brightness) => raw
            .trim_matches('"')
            .parse::<f32>()
            .ok()
            .filter(|n| n.is_finite())
            .map_or_else(|| "0".to_string(), |n| format!("{n}")),
        Some(ScriptProperty::Text) => js_string(),
        Some(ScriptProperty::Visible) => {
            let visible = match raw.trim_matches('"') {
                "false" => false,
                "true" => true,
                // Unparsable values default to visible; any non-zero number is visible.
                other => other.parse::<f32>() != Ok(0.0),
            };
            visible.to_string()
        }
        // Effect constants: `0.3` is a number, `"1 0 0"` a `Vec2`/`Vec3`/`Vec4`.
        None => {
            let nums: Option<Vec<f32>> = raw
                .trim_matches('"')
                .split_whitespace()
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

/// A sound-layer action from a script (`play()`, `stop()`, `pause()`, `volume = v`), keyed by
/// the layer key, which is also the `SoundLayerPlan::object_name` of [`SceneRuntime::sound_plans`].
#[derive(Debug, Clone, PartialEq)]
pub enum SoundCommand {
    Play(String),
    Stop(String),
    Pause(String),
    Volume(String, f32),
}

/// Script choices about one sound layer, kept so a restart of the scene's sounds (pause,
/// unmute) honours them.
#[derive(Debug, Clone, Copy, Default)]
struct SoundCtl {
    playing: Option<bool>,
    volume: Option<f32>,
}

/// Most sound commands kept between two [`SceneRuntime::take_sound_commands`] calls (a display
/// that plays no sound never takes them).
const MAX_SOUND_COMMANDS: usize = 64;
/// Minimum gap between two `localStorage` writes of one scene.
const STORAGE_WRITE_GAP: Duration = Duration::from_secs(2);
/// Saved `localStorage` files larger than this are ignored (scripts are limited to 100 KB).
const STORAGE_MAX_FILE: u64 = 512 * 1024;

static STORAGE_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Folder under which scene `localStorage` is saved (set once at startup).
pub fn set_script_storage_root(root: PathBuf) {
    let _ = STORAGE_ROOT.set(root);
}

/// Files that keep a scene's `localStorage` across restarts, like Wallpaper Engine: one for
/// `LOCATION_GLOBAL` per wallpaper and one for `LOCATION_SCREEN` per wallpaper and display.
#[derive(Debug, Clone)]
pub struct ScriptStorage {
    global: PathBuf,
    screen: PathBuf,
}

/// File-name-safe form of an id: plain ids stay readable, anything else gets a stable hash.
fn storage_file_key(id: &str) -> String {
    let plain: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    if !plain.is_empty() && plain == id {
        return plain;
    }
    // FNV-1a: stable across builds (unlike the std hasher).
    let hash = id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{plain}-{hash:016x}")
}

impl ScriptStorage {
    pub fn new(root: &Path, wallpaper_id: &str, screen_id: &str) -> Self {
        let dir = root.join(storage_file_key(wallpaper_id));
        Self {
            global: dir.join("global.json"),
            screen: dir.join(format!("screen-{}.json", storage_file_key(screen_id))),
        }
    }

    /// Storage under the root set by [`set_script_storage_root`]; `None` before it is set.
    pub fn for_wallpaper(wallpaper_id: &str, screen_id: &str) -> Option<Self> {
        STORAGE_ROOT
            .get()
            .map(|root| Self::new(root, wallpaper_id, screen_id))
    }

    fn path(&self, location: &str) -> &Path {
        if location == "global" {
            &self.global
        } else {
            &self.screen
        }
    }

    fn read(&self, location: &str) -> Option<String> {
        let path = self.path(location);
        let len = std::fs::metadata(path).ok()?.len();
        if len > STORAGE_MAX_FILE {
            tracing::warn!("ignoring oversized scene storage {}", path.display());
            return None;
        }
        std::fs::read_to_string(path).ok()
    }

    fn write(&self, location: &str, json: &str) {
        let path = self.path(location);
        let res = (|| {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, json)?;
            std::fs::rename(&tmp, path)
        })();
        if let Err(err) = res {
            tracing::warn!("scene storage {}: {err}", path.display());
        }
    }
}

/// Parses `"a b c d"` (four finite numbers) from a script command.
fn parse_state4(arg: &str) -> Option<[f64; 4]> {
    let mut it = arg.split_whitespace().map(|v| v.parse::<f64>().ok());
    let v = [it.next()??, it.next()??, it.next()??, it.next()??];
    v.iter().all(|x| x.is_finite()).then_some(v)
}

/// Small deterministic RNG (SplitMix64) for `playbackmode: "random"` sound selection. The root
/// package has no `rand` dependency and `truongpaper-audio` does not re-export it, so
/// [`SceneRuntime::sound_plans`] mirrors `truongpaper_audio::plan_scene_sounds` with this RNG.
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

pub struct SceneRuntime {
    graph: SceneGraph,
    engine: SceneScriptEngine,
    camera: CameraState,
    /// `(layer index, SceneScript layer name = SceneLayer::key())`, unique names only.
    script_layers: Vec<(usize, String)>,
    /// Graph layer index each `script_layers` entry resolves to (`find_layer`, fixed at load).
    layer_idx: Vec<Option<usize>>,
    /// Layer state the script context currently holds (last push or pull).
    synced: HashMap<String, LayerState>,
    /// Last value each slot produced (the script step only reports changes).
    slot_values: HashMap<String, String>,
    registered_slots: Vec<String>,
    skipped_slots: Vec<String>,
    /// Slots dropped at run time for overrunning the frame budget repeatedly.
    disabled_slots: Vec<String>,
    /// Slots dropped for throwing on every frame (subset reported separately in diagnostics).
    failed_slots: Vec<String>,
    /// Something other than a slot result may have written graph properties since the slots
    /// were last applied (user properties, script layer writes, animations, load).
    reapply_all: bool,
    /// `render_epoch` seen at the last apply.
    applied_epoch: u64,
    /// f64 so the clock keeps advancing on displays left running for days.
    elapsed: f64,
    paused: bool,
    time_of_day: Option<f32>,
    /// Notes merged in by the host (e.g. [`truongpaper_renderer::SceneRenderer::diagnostics`]).
    extra_diagnostics: DiagnosticsLog,
    script_stats: ScriptStats,
    /// Script choices per sound layer key, and actions not yet taken by the sound player.
    sound_ctl: HashMap<String, SoundCtl>,
    sound_cmds: Vec<SoundCommand>,
    /// `isPlaying()` state last handed to scripts, per sound layer key.
    sound_states: HashMap<String, bool>,
    /// Layer under the cursor (`cursorEnter`/`cursorLeave`), the layer a press started on (it
    /// keeps the events until release) and the layer a click lands on.
    hovered: Option<String>,
    pressed: Option<String>,
    click_target: Option<String>,
    storage: Option<ScriptStorage>,
    storage_saved: Instant,
    /// An oversized `localStorage` save was refused (logged once).
    storage_oversize_logged: bool,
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
        self.save_storage(true);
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
        Self::load_with_storage(vfs, scene_path, user_props_json, monitor_size, None)
    }

    /// [`Self::load`] with `localStorage` kept in `storage` (read before any script starts).
    pub fn load_with_storage(
        vfs: &WeVirtualFileSystem,
        scene_path: &str,
        user_props_json: Option<&str>,
        monitor_size: [f32; 2],
        storage: Option<ScriptStorage>,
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
            layer_idx: Vec::new(),
            synced: HashMap::new(),
            slot_values: HashMap::new(),
            failed_slots: Vec::new(),
            reapply_all: true,
            applied_epoch: 0,
            registered_slots: Vec::new(),
            skipped_slots: Vec::new(),
            disabled_slots: Vec::new(),
            elapsed: 0.0,
            paused: false,
            time_of_day: None,
            extra_diagnostics: DiagnosticsLog::default(),
            script_stats: ScriptStats::default(),
            sound_ctl: HashMap::new(),
            sound_cmds: Vec::new(),
            sound_states: HashMap::new(),
            hovered: None,
            pressed: None,
            click_target: None,
            storage,
            storage_saved: Instant::now(),
            storage_oversize_logged: false,
        };

        rt.layer_idx = rt
            .script_layers
            .iter()
            .map(|(_, key)| rt.graph.find_layer(key))
            .collect();
        // Layers (full state), groups and hierarchy go to the script context in one call.
        rt.register_scene_layers()?;
        if let Err(err) = rt.engine.register_controls(&rt.scene_controls(vfs)) {
            tracing::warn!("scene {scene_path}: script controls not registered: {err}");
        }
        if let Some(storage) = &rt.storage {
            for location in ["global", "screen"] {
                if let Some(json) = storage.read(location) {
                    if let Err(err) = rt.engine.load_storage(location, &json) {
                        tracing::warn!("scene {scene_path}: localStorage not loaded: {err}");
                    }
                }
            }
        }
        rt.engine.begin_load(LOAD_BUDGET);

        let initial_props = user_props_json.map(plain_properties_json);
        if let Some(json) = &initial_props {
            if let Err(err) = rt.engine.apply_user_properties(json) {
                tracing::warn!("scene {scene_path}: user properties not passed to scripts: {err}");
            }
        }

        let mut init_outputs = Vec::new();
        let mut pre_visible: HashMap<String, bool> = HashMap::new();
        for slot in rt.graph.property_scripts() {
            let layer_key = slot
                .slot_key
                .rsplit_once('/')
                .map_or(slot.layer_name.as_str(), |(k, _)| k)
                .to_string();
            let prop = ScriptProperty::parse(&slot.property);
            let raw = if slot.initial_value.trim().is_empty() {
                rt.graph
                    .find_layer(&layer_key)
                    .zip(prop)
                    .and_then(|(li, p)| rt.graph.property_value_string(li, p))
                    .unwrap_or_default()
            } else {
                slot.initial_value.clone()
            };
            if prop == Some(ScriptProperty::Visible) {
                if let Ok(Some(st)) = rt.engine.layer_state(&layer_key) {
                    pre_visible.insert(slot.slot_key.clone(), st.visible);
                }
            }
            match rt.engine.register_property_script_with_props(
                &slot.slot_key,
                &layer_key,
                &slot.script,
                &initial_value_expr(prop, &raw),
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
        // `init` may also write `thisLayer`.
        if !rt.registered_slots.is_empty() {
            rt.pull_layers()?;
        }
        for (slot, mut value) in init_outputs {
            // `init` assigning `thisLayer.visible` writes the bound property itself; `update`
            // then receives that value, so it must not be overwritten by the stale initial one.
            if slot.ends_with("/visible") {
                if let Some(layer_key) = slot.rsplit_once('/').map(|(k, _)| k) {
                    if let Ok(Some(st)) = rt.engine.layer_state(layer_key) {
                        if pre_visible.get(&slot).is_some_and(|b| *b != st.visible) {
                            value = st.visible.to_string();
                            if let Err(err) = rt.engine.set_slot_bool(&slot, st.visible) {
                                tracing::warn!("scene {scene_path}: {slot}: {err}");
                            }
                        }
                    }
                }
            }
            rt.graph.apply_script_output(&slot, &value);
        }
        // Scripts only exist now: give each its `applyUserProperties(all values)` call, as
        // Wallpaper Engine does at load, so saved origin/scale/... settings take effect.
        if let Some(json) = &initial_props {
            if !rt.registered_slots.is_empty() && json != "{}" {
                if let Err(err) = rt.engine.apply_user_properties(json) {
                    tracing::warn!("scene {scene_path}: applyUserProperties at load: {err}");
                }
                rt.pull_layers()?;
            }
        }
        // Nothing plays in a wallpaper host without media integration: tell scripts so.
        if !rt.registered_slots.is_empty() {
            if let Err(err) = rt.engine.dispatch_media_idle() {
                tracing::warn!("scene {scene_path}: media idle events: {err}");
            }
            rt.pull_layers()?;
        }
        rt.engine.end_load();
        rt.settle_scripts();
        rt.run_commands();
        Ok(rt)
    }

    /// Runs one zero-length script frame so `update` outputs (text, origin, visibility) are in
    /// the graph before anything is drawn: a text layer must never show its editor placeholder.
    fn settle_scripts(&mut self) {
        if !self.registered_slots.is_empty() {
            let cursor = [0.5, 0.5];
            let world = cursor_world_position(cursor, self.scene_size());
            if let Err(err) = self.step_scripts(0.0, cursor, world, false, &[0.0; 64], &[0.0; 64]) {
                tracing::warn!(
                    "scene {}: SceneScript settle failed: {err}",
                    self.graph.scene_path
                );
            }
        }
        self.graph.update_world();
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
    pub fn elapsed(&self) -> f64 {
        self.elapsed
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
        let mut log = self.graph.diagnostics.clone();
        for slot in &self.skipped_slots {
            log.push(format!(
                "SceneScript {slot} skipped: failed to compile or start"
            ));
        }
        for slot in &self.disabled_slots {
            if self.failed_slots.contains(slot) {
                log.push(format!(
                    "SceneScript {slot} disabled: its update threw on every frame"
                ));
            } else {
                log.push(format!(
                    "SceneScript {slot} disabled: repeatedly exceeded its time budget"
                ));
            }
        }
        log.extend(self.extra_diagnostics.to_vec());
        log.to_vec()
    }

    /// Merges externally produced notes (e.g. `SceneRenderer::diagnostics()`) into
    /// [`Self::diagnostics`].
    pub fn add_diagnostics<I: IntoIterator<Item = String>>(&mut self, notes: I) {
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
        let world = cursor_world_position(cursor_norm, self.scene_size());
        self.graph.step_animations(self.elapsed);
        if !self.registered_slots.is_empty() {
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
            self.save_storage(false);
        }
        // Animation and script writes only mark world matrices stale; compute them once here.
        self.graph.update_world();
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
        self.push_layers()?;
        let screen = cursor_screen_position(cursor_norm, self.graph.monitor_size.to_array());
        let stepped = self.engine.step_frame_diff(&FrameInput {
            dt,
            runtime: self.elapsed,
            cursor_world: world,
            input: Some(InputState {
                cursor_screen: screen,
                left_down,
                time_of_day: self.time_of_day,
            }),
            left_64,
            right_64,
        });
        self.drop_disabled_slots();
        let out = stepped?;
        self.apply_pulled(out.layers);
        // Before the slot results, which keep winning over animations.
        self.apply_commands(out.commands);
        let mut changed: std::collections::HashSet<String> =
            std::collections::HashSet::with_capacity(out.slots.len());
        for (slot, value) in out.slots {
            changed.insert(slot.clone());
            self.slot_values.insert(slot, value);
        }
        // Registration order keeps multiple slots on one layer deterministic. Slot results
        // must keep winning over other writers (animations, script layer state, user
        // properties), so every slot is re-applied whenever one of those may have written the
        // graph; otherwise only the slots whose value changed are applied.
        let epoch = self.graph.render_epoch();
        let all = std::mem::take(&mut self.reapply_all)
            || self.graph.has_animations()
            || epoch != self.applied_epoch;
        self.applied_epoch = epoch;
        for slot in &self.registered_slots {
            if !all && !changed.contains(slot) {
                continue;
            }
            if let Some(value) = self.slot_values.get(slot) {
                self.graph.apply_script_output(slot, value);
            }
        }
        Ok(())
    }

    /// Forgets slots the engine disabled (frame-budget circuit breaker).
    fn drop_disabled_slots(&mut self) {
        self.failed_slots.extend(self.engine.take_failed_slots());
        for slot in self.engine.take_disabled_slots() {
            tracing::warn!(
                "scene {}: SceneScript '{slot}' disabled after repeated frame-budget overruns",
                self.graph.scene_path
            );
            self.registered_slots.retain(|s| *s != slot);
            self.slot_values.remove(&slot);
            self.disabled_slots.push(slot);
        }
    }

    /// Brings back slots the breaker disabled: a property change may be what they were waiting
    /// for, and a disabled slot otherwise stays off for the rest of the scene.
    fn reenable_disabled_slots(&mut self) {
        for (slot, value) in self.engine.reenable_disabled_slots() {
            self.disabled_slots.retain(|s| *s != slot);
            self.failed_slots.retain(|s| *s != slot);
            if !self.registered_slots.contains(&slot) {
                self.registered_slots.push(slot.clone());
            }
            self.slot_values.insert(slot, value);
        }
    }

    /// Forwards a desktop cursor event (`cursorMove/Down/Up/Click`) to the scripts of the
    /// layer under the cursor, as Wallpaper Engine does: the top-most visible image, text or
    /// model layer with click events on, hit-tested against its quad as drawn. Moving onto or
    /// off a layer fires `cursorEnter`/`cursorLeave`; a layer pressed keeps getting the events
    /// until the button is released, and `cursorClick` needs press and release on one layer.
    pub fn dispatch_cursor(
        &mut self,
        kind: CursorEventKind,
        cursor_norm: [f32; 2],
    ) -> anyhow::Result<()> {
        if self.registered_slots.is_empty() {
            return Ok(());
        }
        let world = cursor_world_position(cursor_norm, self.scene_size());
        if !self.engine.has_any_cursor_handler() {
            // No script listens: only the cursor input changes, no layer traffic.
            return self
                .engine
                .dispatch_cursor_to(kind, world[0], world[1], &[]);
        }
        let hit = self.layer_under_cursor(cursor_norm);
        let mut events: Vec<(CursorEventKind, Vec<String>)> = Vec::new();
        match kind {
            CursorEventKind::Move => {
                if let Some(p) = &self.pressed {
                    events.push((kind, vec![p.clone()]));
                } else {
                    if hit != self.hovered {
                        if let Some(h) = self.hovered.take() {
                            events.push((CursorEventKind::Leave, vec![h]));
                        }
                        if let Some(h) = &hit {
                            events.push((CursorEventKind::Enter, vec![h.clone()]));
                        }
                        self.hovered = hit.clone();
                    }
                    events.push((kind, hit.into_iter().collect()));
                }
            }
            CursorEventKind::Down => {
                self.pressed = hit.clone();
                self.click_target = None;
                events.push((kind, hit.into_iter().collect()));
            }
            CursorEventKind::Up => {
                let pressed = self.pressed.take();
                let mut targets: Vec<String> = hit.iter().cloned().collect();
                if let Some(p) = &pressed {
                    if !targets.contains(p) {
                        targets.push(p.clone());
                    }
                }
                self.click_target = pressed.filter(|p| hit.as_ref() == Some(p));
                events.push((kind, targets));
            }
            CursorEventKind::Click => {
                events.push((kind, self.click_target.take().into_iter().collect()));
            }
            CursorEventKind::Enter | CursorEventKind::Leave => {}
        }
        let calls = events
            .iter()
            .any(|(k, t)| !t.is_empty() && self.engine.has_cursor_handler(*k));
        if calls {
            self.push_layers()?;
        }
        for (k, targets) in &events {
            self.engine
                .dispatch_cursor_to(*k, world[0], world[1], targets)?;
        }
        if calls {
            self.pull_layers()?;
            self.run_commands();
        }
        Ok(())
    }

    /// Key of the top-most layer that takes cursor events at `cursor_norm`.
    fn layer_under_cursor(&self, cursor_norm: [f32; 2]) -> Option<String> {
        let [x, y] = finite_cursor(cursor_norm);
        self.graph.draw_order().iter().rev().find_map(|&li| {
            let l = &self.graph.layers[li];
            // Image (also solid-colour), text and model layers; composition layers cover
            // the whole scene and would swallow every click.
            let kind_ok = matches!(
                l.kind,
                SceneLayerKind::Image { .. }
                    | SceneLayerKind::Solid { .. }
                    | SceneLayerKind::Text { .. }
                    | SceneLayerKind::Model { .. }
            );
            (kind_ok
                && l.solid
                && self.graph.effective_visible(li)
                && self.graph.layer_hit(li, &self.camera, [x, y].into()))
            .then(|| l.key())
        })
    }

    /// Animations, effects and sound layers scripts can control.
    fn scene_controls(&self, vfs: &WeVirtualFileSystem) -> SceneControls {
        let animations = self
            .graph
            .animation_infos()
            .into_iter()
            .map(|a| AnimationControl {
                layer: a.layer,
                property: a.property,
                name: a.name,
                fps: a.fps,
                length: a.length,
                mode: a.mode,
                playing: a.playing,
            })
            .collect();
        let props = &self.graph.user_props;
        // Unnamed effect instances (the usual case) go by their effect's own name, as in the
        // editor; read once per effect file.
        let mut file_names: HashMap<String, String> = HashMap::new();
        let mut effect_name = |file: &str, name: &str| -> String {
            if !name.is_empty() {
                return name.to_string();
            }
            file_names
                .entry(file.to_string())
                .or_insert_with(|| {
                    vfs.read_string(file)
                        .ok()
                        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                        .and_then(|v| v.get("name")?.as_str().map(str::to_string))
                        .unwrap_or_default()
                })
                .clone()
        };
        let mut effects = Vec::new();
        let mut sounds = Vec::new();
        for (_, key) in &self.script_layers {
            let Some(l) = self.graph.find_layer(key).map(|li| &self.graph.layers[li]) else {
                continue;
            };
            if !l.effects.is_empty() {
                effects.push(EffectControls {
                    layer: key.clone(),
                    materials: l
                        .effects
                        .iter()
                        .map(|effect| {
                            effect
                                .passes
                                .iter()
                                .map(|pass| {
                                    pass.constantshadervalues
                                        .iter()
                                        .map(|(k, v)| (k.clone(), resolve_bound_value(v, props)))
                                        .collect()
                                })
                                .collect()
                        })
                        .collect(),
                    effects: (0..l.effects.len())
                        .map(|i| {
                            let e = &l.effects[i];
                            (effect_name(&e.file, &e.name), l.effect_on(i, props))
                        })
                        .collect(),
                });
            }
            if let SceneLayerKind::Sound { volume, .. } = &l.kind {
                let obj = &self.graph.scene.objects[l.object_index];
                sounds.push(SoundControl {
                    layer: key.clone(),
                    volume: *volume,
                    playing: !obj.startsilent.unwrap_or(false),
                });
            }
        }
        SceneControls {
            animations,
            effects,
            sounds,
        }
    }

    /// Applies the host actions scripts queued outside a frame step (load, cursor events,
    /// property changes).
    fn run_commands(&mut self) {
        match self.engine.take_commands() {
            Ok(cmds) => self.apply_commands(cmds),
            Err(err) => tracing::warn!("scene {}: script commands: {err}", self.graph.scene_path),
        }
    }

    fn apply_commands(&mut self, cmds: Vec<ScriptCommand>) {
        let mut animated = false;
        for c in cmds {
            match c.kind.as_str() {
                "anim" => {
                    if let Some([frame0, t0, playing, rate]) = parse_state4(&c.arg) {
                        animated |= self.graph.set_animation_state(
                            &c.layer,
                            &c.name,
                            TimelineState {
                                frame0,
                                t0,
                                playing: playing != 0.0,
                                rate,
                            },
                        );
                    }
                }
                "tex" => {
                    let state =
                        parse_state4(&c.arg).map(|[s0, t0, playing, rate]| TextureAnimState {
                            s0,
                            t0,
                            playing: playing != 0.0,
                            rate,
                        });
                    self.graph.set_texture_animation(&c.layer, state);
                }
                "effect" => {
                    if let Ok(i) = c.name.parse::<usize>() {
                        self.graph.set_effect_visible(&c.layer, i, c.arg == "1");
                    }
                }
                "material" if c.name.starts_with("effect.") => {
                    self.graph
                        .apply_script_output(&format!("{}/{}", c.layer, c.name), &c.arg);
                }
                "sort" => self.graph.sort_layer(&c.layer, &c.name, c.arg == "after"),
                "sound" => self.sound_command(c.layer, &c.name, &c.arg),
                "destroy" => self.destroy_layer(&c.layer),
                _ => {}
            }
        }
        if animated {
            self.graph.step_animations(self.elapsed);
            self.reapply_all = true;
        }
    }

    fn sound_command(&mut self, layer: String, action: &str, arg: &str) {
        let ctl = self.sound_ctl.entry(layer.clone()).or_default();
        let cmd = match action {
            "play" => {
                ctl.playing = Some(true);
                SoundCommand::Play(layer)
            }
            "stop" => {
                ctl.playing = Some(false);
                SoundCommand::Stop(layer)
            }
            "pause" => {
                ctl.playing = Some(false);
                SoundCommand::Pause(layer)
            }
            "volume" => match arg.parse::<f32>() {
                Ok(v) if v.is_finite() => {
                    ctl.volume = Some(v.clamp(0.0, 1.0));
                    SoundCommand::Volume(layer, v.clamp(0.0, 1.0))
                }
                _ => return,
            },
            _ => return,
        };
        self.queue_sound_command(cmd);
    }

    fn queue_sound_command(&mut self, cmd: SoundCommand) {
        if self.sound_cmds.len() >= MAX_SOUND_COMMANDS {
            self.sound_cmds.remove(0);
        }
        self.sound_cmds.push(cmd);
    }

    /// Finishes `thisScene.destroyLayer()`: hidden for good, its scripts and sound stopped.
    fn destroy_layer(&mut self, key: &str) {
        let Some(li) = self.graph.find_layer(key) else {
            return;
        };
        if !self.graph.remove_layer(key) {
            return;
        }
        match self.engine.remove_layer(key) {
            Ok(slots) => {
                self.registered_slots.retain(|s| !slots.contains(s));
                for s in &slots {
                    self.slot_values.remove(s);
                }
            }
            Err(err) => tracing::warn!("scene {}: destroyLayer: {err}", self.graph.scene_path),
        }
        if matches!(self.graph.layers[li].kind, SceneLayerKind::Sound { .. }) {
            self.sound_command(key.to_string(), "stop", "");
        }
        for k in [&mut self.hovered, &mut self.pressed, &mut self.click_target] {
            if k.as_deref() == Some(key) {
                *k = None;
            }
        }
    }

    /// Sound actions scripts asked for since the last call (for `SceneSoundPlayer`).
    pub fn take_sound_commands(&mut self) -> Vec<SoundCommand> {
        std::mem::take(&mut self.sound_cmds)
    }

    /// Hands the sound player's real state (`playing(layer key)`) to scripts' `isPlaying()`;
    /// only changes cross into the script runtime.
    pub fn update_sound_states(&mut self, playing: impl Fn(&str) -> bool) {
        if self.registered_slots.is_empty() {
            return;
        }
        let mut changed = Vec::new();
        for l in &self.graph.layers {
            if !matches!(l.kind, SceneLayerKind::Sound { .. }) {
                continue;
            }
            let key = l.key();
            let now = playing(&key);
            if self.sound_states.get(&key) != Some(&now) {
                self.sound_states.insert(key.clone(), now);
                changed.push((key, now));
            }
        }
        if let Err(err) = self.engine.set_sound_states(&changed) {
            tracing::debug!("scene {}: sound states: {err}", self.graph.scene_path);
        }
    }

    /// Sprite-sheet frame durations per layer index (from the renderer), for scripts'
    /// `getTextureAnimation()`.
    pub fn set_texture_frames(&mut self, frames: Vec<(usize, Vec<f32>)>) {
        if self.registered_slots.is_empty() {
            return;
        }
        let keyed: Vec<(String, Vec<f32>)> = frames
            .into_iter()
            .filter_map(|(li, d)| self.graph.layers.get(li).map(|l| (l.key(), d)))
            .collect();
        if let Err(err) = self.engine.set_texture_frames(&keyed) {
            tracing::warn!("scene {}: texture animations: {err}", self.graph.scene_path);
        }
        self.run_commands();
    }

    /// Writes changed `localStorage` locations, at most every [`STORAGE_WRITE_GAP`] unless
    /// `now` (scene unload).
    fn save_storage(&mut self, now: bool) {
        let Some(storage) = &self.storage else {
            return;
        };
        if !now && self.storage_saved.elapsed() < STORAGE_WRITE_GAP {
            return;
        }
        self.storage_saved = Instant::now();
        match self.engine.take_storage() {
            Ok(changed) => {
                for (location, json) in changed {
                    // Never write what `read` would ignore anyway.
                    if json.len() as u64 > STORAGE_MAX_FILE {
                        if !self.storage_oversize_logged {
                            self.storage_oversize_logged = true;
                            tracing::warn!(
                                "scene {}: localStorage too large to save ({} bytes)",
                                self.graph.scene_path,
                                json.len()
                            );
                        }
                        continue;
                    }
                    storage.write(&location, &json);
                }
            }
            Err(err) => tracing::warn!("scene {}: localStorage: {err}", self.graph.scene_path),
        }
    }

    /// Applies changed user properties (JSON object of `key: value`) to the scene graph (bound
    /// values re-resolve) and calls `applyUserProperties(changedProps)` on every script.
    pub fn apply_user_properties(&mut self, changed_json: &str) -> anyhow::Result<()> {
        let changed_json = plain_properties_json(changed_json);
        let before: Vec<_> = (0..self.graph.layers.len())
            .filter_map(|i| self.sound_binding(i).map(|binding| (i, binding)))
            .collect();
        self.reapply_all = true;
        self.reenable_disabled_slots();
        self.graph.apply_user_properties(&changed_json)?;
        // Instance-level `scriptproperties` bound to the changed properties.
        for slot in self.graph.property_scripts() {
            if slot.script_properties_json != "{}" && self.registered_slots.contains(&slot.slot_key)
            {
                self.engine
                    .update_script_properties(&slot.slot_key, &slot.script_properties_json)?;
            }
        }
        self.push_layers()?;
        self.engine.apply_user_properties(&changed_json)?;
        self.pull_layers()?;
        self.settle_scripts();
        self.run_commands();
        // Update only the affected voices. Rebuilding every plan on a slider movement
        // would restart unrelated loops and replay completed one-shots.
        for (i, (visible, volume)) in before {
            let Some((now_visible, now_volume)) = self.sound_binding(i) else {
                continue;
            };
            let layer = &self.graph.layers[i];
            let key = layer.key();
            if visible && !now_visible {
                self.queue_sound_command(SoundCommand::Stop(key));
            } else if !visible && now_visible {
                let wanted = self.sound_ctl.get(&key).and_then(|ctl| ctl.playing);
                if wanted.unwrap_or(
                    self.graph.scene.objects[layer.object_index].startsilent != Some(true),
                ) {
                    self.queue_sound_command(SoundCommand::Play(key));
                }
            } else if now_visible && volume != now_volume {
                self.queue_sound_command(SoundCommand::Volume(key, now_volume));
            }
        }
        Ok(())
    }

    fn sound_binding(&self, i: usize) -> Option<(bool, f32)> {
        let layer = &self.graph.layers[i];
        if layer.removed || !matches!(layer.kind, SceneLayerKind::Sound { .. }) {
            return None;
        }
        let obj = &self.graph.scene.objects[layer.object_index];
        let visible = resolve_bound_bool(&obj.visible, &self.graph.user_props);
        let volume = self
            .sound_ctl
            .get(&layer.key())
            .and_then(|ctl| ctl.volume)
            .or_else(|| {
                obj.volume
                    .as_ref()
                    .map(|v| resolve_bound_value(v, &self.graph.user_props))
            })
            .unwrap_or(1.0);
        Some((visible, effective_volume(volume, 1.0) as f32))
    }

    /// Sound layers ready for `SceneSoundPlayer::play_plans` (same rules as
    /// `truongpaper_audio::plan_scene_sounds`: hidden objects, empty lists and unreadable files
    /// are skipped; `volume` and `visible` resolve against the current user properties).
    pub fn sound_plans(
        &self,
        vfs: &WeVirtualFileSystem,
        master_volume: f32,
        rng: &mut SoundRng,
    ) -> Vec<SoundLayerPlan> {
        let mut plans = Vec::new();
        for li in 0..self.graph.layers.len() {
            let l = &self.graph.layers[li];
            if !matches!(l.kind, SceneLayerKind::Sound { .. }) || l.removed {
                continue;
            }
            let obj = &self.graph.scene.objects[l.object_index];
            if !resolve_bound_bool(&obj.visible, &self.graph.user_props) {
                continue;
            }
            // "Start silent" layers wait for a script's play(); a script's stop() holds.
            let wanted = self.sound_ctl.get(&l.key()).and_then(|c| c.playing);
            if wanted == Some(false) || (obj.startsilent == Some(true) && wanted != Some(true)) {
                continue;
            }
            plans.extend(self.sound_plan_at(li, vfs, master_volume, rng));
        }
        plans
    }

    /// Plan for the sound layer `key`, for a script's `play()` (whatever its start state).
    pub fn sound_plan(
        &self,
        vfs: &WeVirtualFileSystem,
        key: &str,
        master_volume: f32,
        rng: &mut SoundRng,
    ) -> Option<SoundLayerPlan> {
        let li = self.graph.find_layer(key)?;
        if !self.sound_binding(li)?.0 {
            return None;
        }
        self.sound_plan_at(li, vfs, master_volume, rng)
    }

    fn sound_plan_at(
        &self,
        li: usize,
        vfs: &WeVirtualFileSystem,
        master_volume: f32,
        rng: &mut SoundRng,
    ) -> Option<SoundLayerPlan> {
        let l = &self.graph.layers[li];
        let obj = &self.graph.scene.objects[l.object_index];
        let paths = obj.sound.as_ref().filter(|p| !p.is_empty())?;
        let mode = SoundPlaybackMode::parse(obj.playbackmode.as_deref());
        let rel = match mode {
            SoundPlaybackMode::Random => &paths[rng.index(paths.len())],
            SoundPlaybackMode::Loop | SoundPlaybackMode::Single => &paths[0],
        };
        // The player reads (and caches) the file; only check that it exists here.
        if let Err(err) = vfs.open_asset(rel) {
            tracing::warn!("Sound layer '{}': cannot read {rel}: {err}", obj.name);
            return None;
        }
        let key = l.key();
        let layer_volume = self.sound_binding(li)?.1;
        Some(SoundLayerPlan {
            object_name: key,
            path: rel.clone(),
            mode,
            volume: effective_volume(layer_volume, master_volume),
        })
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
        let mut groups = Vec::new();
        let mut parents = Vec::new();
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
                    let mut key = if name.is_empty() {
                        format!("#{p}")
                    } else {
                        name.to_string()
                    };
                    if !used.insert(key.clone()) {
                        key = format!("#{p}");
                        used.insert(key.clone());
                    }
                    layers.push(LayerState {
                        name: key.clone(),
                        origin: t.origin.to_array(),
                        scale: t.scale.to_array(),
                        angles: t.angles.to_array().map(f32::to_degrees),
                        size: [0.0; 2],
                        color: [1.0; 3],
                        alpha: 1.0,
                        visible: true,
                        text: String::new(),
                    });
                    groups.push(key.clone());
                    keys.insert(p, key);
                }
                parents.push((keys[&child].clone(), keys[&p].clone()));
                child = p;
                parent = self.graph.object_parent(p);
                if parents.iter().any(|(c, _)| *c == keys[&child]) {
                    break;
                }
            }
        }
        parents.sort();
        parents.dedup();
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
                angles: l.transform.angles.to_array().map(f32::to_degrees),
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

    /// True when the graph layer behind `script_layers[i]` still matches `st` (no allocation).
    fn layer_matches(&self, i: usize, st: &LayerState) -> bool {
        let Some(l) = self.layer_idx[i].map(|li| &self.graph.layers[li]) else {
            return self.graph_layer_state(&self.script_layers[i].1) == *st;
        };
        layer_equals(l, st)
    }

    /// Sends host-side changes (script outputs, user properties) to the script context.
    fn push_layers(&mut self) -> anyhow::Result<()> {
        let changed: Vec<LayerState> = (0..self.script_layers.len())
            .filter(|&i| {
                self.synced
                    .get(&self.script_layers[i].1)
                    .is_none_or(|st| !self.layer_matches(i, st))
            })
            .map(|i| self.graph_layer_state(&self.script_layers[i].1))
            .collect();
        if changed.is_empty() {
            return Ok(());
        }
        self.engine.sync_layer_states(&changed)?;
        for s in changed {
            self.synced.insert(s.name.clone(), s);
        }
        Ok(())
    }

    /// `thisLayer` write-back: applies layers whose script-side state changed since the last sync.
    fn pull_layers(&mut self) -> anyhow::Result<usize> {
        let changed = self.engine.changed_layers()?;
        let applied = self.apply_pulled(changed);
        self.graph.update_world();
        Ok(applied)
    }

    /// Applies script-side layer changes to the graph; layers equal to the synced copy are
    /// skipped (compared in place).
    fn apply_pulled(&mut self, layers: Vec<LayerState>) -> usize {
        let mut applied = 0;
        self.reapply_all |= !layers.is_empty();
        for s in layers {
            if self.synced.get(&s.name) == Some(&s) {
                continue;
            }
            if self.graph.apply_layer_state(
                &s.name,
                s.origin.into(),
                s.scale.into(),
                s.angles.map(f32::to_radians).into(),
                s.size.into(),
                s.color.into(),
                s.alpha,
                s.visible,
            ) {
                applied += 1;
            }
            self.graph.apply_layer_text(&s.name, &s.text);
            match self.synced.get_mut(&s.name) {
                Some(cur) => *cur = s,
                None => {
                    self.synced.insert(s.name.clone(), s);
                }
            }
        }
        applied
    }
}

/// Field-by-field comparison of a graph layer with a script-side state.
fn layer_equals(l: &SceneLayer, st: &LayerState) -> bool {
    let text_eq = match &l.kind {
        SceneLayerKind::Text { text, .. } => *text == st.text,
        _ => st.text.is_empty(),
    };
    text_eq
        && l.transform.origin.to_array() == st.origin
        && l.transform.scale.to_array() == st.scale
        && l.transform.angles.to_array().map(f32::to_degrees) == st.angles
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
        assert_eq!(initial_value_expr(Some(Alpha), "0.5"), "0.5");
        assert_eq!(initial_value_expr(Some(Alpha), "nope"), "0");
        assert_eq!(initial_value_expr(Some(Visible), "false"), "false");
        assert_eq!(initial_value_expr(Some(Visible), "0"), "false");
        assert_eq!(initial_value_expr(Some(Visible), "true"), "true");
        assert_eq!(initial_value_expr(None, "x"), r#""x""#);
        assert_eq!(initial_value_expr(None, "0.3"), "0.3");
        assert_eq!(initial_value_expr(None, "0.5 0 1"), "new Vec3(0.5, 0, 1)");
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
    fn effect_visibility_return_values_toggle_the_effect_without_hiding_the_layer() {
        let t = scene_dir("script-effect-visibility");
        let scene = r#"{
            "general":{"orthogonalprojection":{"width":1920,"height":1080}},
            "objects":[{"name":"Picture","image":"models/solid.json",
              "effects":[{"file":"effects/tint/effect.json","passes":[],
                "visible":{"value":true,"script":"export function update(){ return false; }"}
              }]}]
        }"#;
        t.write("scene.json", format!("\u{feff}{scene}").as_bytes());
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        rt.step(0.016, [0.5, 0.5], false, &[0.0; 64], &[0.0; 64]);
        assert!(layer(&rt, "Picture").visible);
        assert!(!layer(&rt, "Picture").effect_on(0, &rt.graph().user_props));
        let epoch = rt.graph.render_epoch();
        let slot = format!("{}/effectvisible.0", layer(&rt, "Picture").key());
        assert!(rt.graph.apply_script_output(&slot, "true"));
        assert!(layer(&rt, "Picture").effect_on(0, &rt.graph().user_props));
        assert_eq!(rt.graph.render_epoch(), epoch + 1);
        assert!(!rt.graph.apply_script_output(&slot, "invalid"));
        assert!(rt.graph.apply_script_output(&slot, "0"));
        assert_eq!(rt.graph.render_epoch(), epoch + 2);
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
    fn scene_scripts_change_layer_order_and_use_world_space_and_degrees() {
        let t = scene_dir("layer-geometry");
        t.write("scene.json",br#"{
          "general":{"orthogonalprojection":{"width":1920,"height":1080}},
          "objects":[
            {"id":7,"name":"Parent","image":"models/solid.json","origin":"100 200 0","scale":"2 2 1","angles":"0 0 1.5707963"},
            {"name":"Child","parent":7,"image":"models/solid.json","origin":"5 0 0",
             "alpha":{"value":1,"script":"export function init(v) { const p=thisLayer.localToWorld(new Vec3(4,2,0)); const local=thisLayer.worldToLocal(p); thisScene.sortLayer('Child',0); return thisScene.getLayerCount()===2 && thisScene.getLayer(0)===thisLayer && thisScene.getLayerIndex('Parent')===1 && thisScene.getLayer('7').name==='Parent' && Math.round(local.x)===4 && Math.round(p.x)===96 && Math.round(p.y)===218 ? 0.75 : 0.1; }"},
             "visible":{"value":true,"script":"export function init(v) { const original=thisScene.getInitialLayerConfig(thisLayer); original.origin.x=900; return thisScene.getInitialLayerConfig(thisLayer).origin.x===5 && thisLayer.origin.x===5; }"},
             "angles":{"value":"0 0 0","script":"export function init(v){v.z = thisLayer.getParent().angles.z / 2;return v;}"}
            }
          ]
        }"#);
        let rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        assert_eq!(rt.graph().draw_order(), &[1, 0]);
        assert!(layer(&rt, "Child").visible);
        assert!((layer(&rt, "Child").alpha - 0.75).abs() < 0.001);
        assert!(
            (layer(&rt, "Child").transform.angles.z - std::f32::consts::FRAC_PI_4).abs() < 0.001
        );
    }

    #[test]
    fn direct_material_changes_from_scripts_drive_the_correct_pass() {
        let t = scene_dir("material-control");
        t.write("scene.json",br#"{
          "general":{"orthogonalprojection":{"width":1920,"height":1080}},
          "objects":[{"name":"Backdrop","image":"models/solid.json",
            "visible":{"value":true,"script":"export function update(v){const fx=thisLayer.getEffect('Tint');const m=fx.getMaterial(0);fx.setMaterialProperty('alpha',0.6); const color=m.color; color.x=0.2; color.y=0.7; color.z=0.1; m.color=color; return fx.getMaterialCount()===2 && m.alpha===0.6; }"},
            "effects":[{"name":"Tint","file":"effects/tint/effect.json","passes":[
              {"constantshadervalues":{"color":"1 0 0","alpha":0.1}},
              {"constantshadervalues":{"alpha":0.9,"intensity":{"value":1,"script":"export function update(v){ return thisObject.alpha * 2; }"}}}
            ]}]
          }]
        }"#);
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, MONITOR).unwrap();
        step(&mut rt);
        assert!(layer(&rt, "Backdrop").visible);
        for index in 0..2 {
            let pass = rt
                .graph()
                .effect_constant_overrides(0, 0, index)
                .expect("live pass");
            let floats =
                |k: &str| truongpaper_renderer::scene_renderer::json_value_floats(&pass[k]);
            assert_eq!(floats("alpha"), Some(vec![0.6]));
            if index == 0 {
                assert_eq!(floats("color"), Some(vec![0.2, 0.7, 0.1]));
            } else {
                assert_eq!(floats("intensity"), Some(vec![1.2]));
            }
        }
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
    fn cursor_events_and_input_reach_scripts() {
        let t = TempDir::new("cursor");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 10, "height": 10 }"#,
        );
        t.write(
            "models/big.json",
            br#"{ "solidlayer": true, "width": 400, "height": 400 }"#,
        );
        // Origin z counts the events: +10 enter, +100 leave, +1 click.
        let counter = "export function cursorEnter() { thisLayer.origin = thisLayer.origin.add(new Vec3(0, 0, 10)); }\nexport function cursorLeave() { thisLayer.origin = thisLayer.origin.add(new Vec3(0, 0, 100)); }\nexport function cursorClick() { thisLayer.origin = thisLayer.origin.add(new Vec3(0, 0, 1)); }\nexport function update(v) { return v; }";
        let scene = format!(
            r#"{{ "general": {{ "orthogonalprojection": {{ "width": 1000, "height": 500 }} }}, "objects": [
                {{ "name": "C", "image": "models/big.json",
                  "origin": {{ "script": {c}, "value": "100 400 0" }} }},
                {{ "name": "T", "image": "models/solid.json",
                  "origin": {{ "script": {c}, "value": "900 100 0" }} }},
                {{ "name": "N", "image": "models/solid.json", "solid": false,
                  "origin": {{ "script": {c}, "value": "900 100 0" }} }},
                {{ "name": "F", "image": "models/solid.json",
                  "origin": {{ "script": "export function update(v) {{ return new Vec3(input.cursorWorldPosition.x, input.cursorWorldPosition.y, input.cursorLeftDown ? 1 : 0); }}", "value": "0 0 0" }} }} ] }}"#,
            c = serde_json::to_string(counter).unwrap()
        );
        t.write("scene.json", scene.as_bytes());
        let mut rt = SceneRuntime::load(&t.vfs(), "scene.json", None, [2000.0, 1000.0]).unwrap();
        let z = |rt: &SceneRuntime, name: &str| layer(rt, name).transform.origin.z;
        let click = |rt: &mut SceneRuntime, pos: [f32; 2]| {
            for kind in [
                CursorEventKind::Move,
                CursorEventKind::Down,
                CursorEventKind::Up,
                CursorEventKind::Click,
            ] {
                rt.dispatch_cursor(kind, pos).unwrap();
            }
        };
        // (0.1, 0.2) is world (100, 400): on C only.
        click(&mut rt, [0.1, 0.2]);
        assert_eq!((z(&rt, "C"), z(&rt, "T")), (11.0, 0.0));
        // (0.9, 0.8) is world (900, 100): T, not C below it; N there does not take clicks.
        click(&mut rt, [0.9, 0.8]);
        assert_eq!((z(&rt, "C"), z(&rt, "T"), z(&rt, "N")), (111.0, 11.0, 0.0));
        // Pressed on C, released on T: no click.
        rt.dispatch_cursor(CursorEventKind::Down, [0.1, 0.2])
            .unwrap();
        rt.dispatch_cursor(CursorEventKind::Move, [0.9, 0.8])
            .unwrap();
        rt.dispatch_cursor(CursorEventKind::Up, [0.9, 0.8]).unwrap();
        rt.dispatch_cursor(CursorEventKind::Click, [0.9, 0.8])
            .unwrap();
        assert_eq!((z(&rt, "C"), z(&rt, "T")), (111.0, 11.0));

        rt.step(0.016, [0.5, 0.0], true, &Z64, &Z64);
        assert_eq!(
            layer(&rt, "F").transform.origin.to_array(),
            [500.0, 500.0, 1.0]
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
        assert_eq!(plans[0].mode, SoundPlaybackMode::Loop);
        assert_eq!(plans[1].mode, SoundPlaybackMode::Random);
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
        assert_eq!(
            rt.take_sound_commands(),
            vec![
                SoundCommand::Volume("Ambience".into(), 1.0),
                SoundCommand::Play("Hidden".into()),
            ]
        );
        let plans = rt.sound_plans(&vfs, 1.0, &mut SoundRng::from_time());
        let names: Vec<&str> = plans.iter().map(|p| p.object_name.as_str()).collect();
        assert_eq!(names, ["Ambience", "Rain", "Hidden"]);
        assert_eq!(plans[0].volume, 1.0);
        rt.apply_user_properties(r#"{"vol": 0.0, "show": false}"#)
            .unwrap();
        assert_eq!(
            rt.take_sound_commands(),
            vec![
                SoundCommand::Volume("Ambience".into(), 0.0),
                SoundCommand::Stop("Hidden".into()),
            ]
        );
        assert!(rt
            .sound_plan(&vfs, "Hidden", 1.0, &mut SoundRng::new(1))
            .is_none());
        rt.apply_user_properties(r#"{"unrelated": true}"#).unwrap();
        assert!(rt.take_sound_commands().is_empty());
        rt.apply_user_properties(r#"{"vol": {"value": null}}"#)
            .unwrap();
        assert_eq!(
            rt.take_sound_commands(),
            vec![SoundCommand::Volume("Ambience".into(), 0.5)]
        );
        assert_eq!(t.path().join("sounds").read_dir().unwrap().count(), 3);
    }

    #[test]
    fn script_controls_reach_animations_effects_layers_sounds_and_storage() {
        let t = TempDir::new("controls");
        t.write(
            "models/solid.json",
            br#"{ "solidlayer": true, "width": 10, "height": 10 }"#,
        );
        t.write("sounds/a.wav", &wav_bytes(16));
        t.write("effects/s/effect.json", br#"{ "name": "Shake" }"#);
        t.write(
            "scene.json",
            br#"{ "general": { "orthogonalprojection": { "width": 100, "height": 100 } }, "objects": [
                { "name": "A", "image": "models/solid.json",
                  "effects": [ { "file": "effects/none/effect.json", "name": "blur", "visible": true },
                               { "file": "effects/s/effect.json", "name": "" } ],
                  "alpha": { "value": 1.0, "animation": {
                      "c0": [ { "frame": 0, "value": 0 }, { "frame": 10, "value": 1 } ],
                      "options": { "fps": 10, "length": 10, "mode": "single", "name": "fade", "startpaused": true } } },
                  "origin": { "value": "50 50 0", "script": "let done = false;\nexport function update(v) {\n if (engine.runtime > 0.5 && !done) { done = true; thisLayer.getAnimation('fade').play(); thisLayer.getEffect('blur').visible = false; thisLayer.getEffect('Shake').visible = false; thisScene.getLayer('S').play(); thisScene.destroyLayer('D'); localStorage.set('runs', (localStorage.get('runs') || 0) + 1); }\n return v;\n}" } },
                { "name": "D", "image": "models/solid.json" },
                { "name": "S", "sound": ["sounds/a.wav"], "startsilent": true } ] }"#,
        );
        let vfs = t.vfs();
        let storage = ScriptStorage::new(&t.path().join("storage"), "wall/1", "m");
        let saved = t
            .path()
            .join("storage")
            .join(format!("{}/screen-m.json", storage_file_key("wall/1")));
        let mut rt = SceneRuntime::load_with_storage(
            &vfs,
            "scene.json",
            None,
            [100.0, 100.0],
            Some(storage.clone()),
        )
        .unwrap();
        let alpha = |rt: &SceneRuntime| layer(rt, "A").alpha;
        let plans = |rt: &SceneRuntime| -> Vec<String> {
            rt.sound_plans(&vfs, 1.0, &mut SoundRng::new(1))
                .into_iter()
                .map(|p| p.object_name)
                .collect()
        };
        assert_eq!(alpha(&rt), 0.0, "start paused holds frame 0");
        assert!(plans(&rt).is_empty(), "start silent");
        let epoch = rt.graph().render_epoch();

        rt.step(0.6, [0.5, 0.5], false, &Z64, &Z64);
        rt.step(0.5, [0.5, 0.5], false, &Z64, &Z64);
        let a = alpha(&rt);
        assert!(a > 0.0 && a < 1.0, "playing: {a}");
        rt.step(2.0, [0.5, 0.5], false, &Z64, &Z64);
        assert_eq!(alpha(&rt), 1.0, "single mode holds the last key");

        let a_idx = rt.graph().find_layer("A").unwrap();
        assert!(!rt.graph().layers[a_idx].effect_on(0, &rt.graph().user_props));
        assert!(!rt.graph().layers[a_idx].effect_on(1, &rt.graph().user_props));
        assert_ne!(
            rt.graph().render_epoch(),
            epoch,
            "effect change rebuilds the plans"
        );
        let d_idx = rt.graph().find_layer("D").unwrap();
        assert!(!rt.graph().effective_visible(d_idx));
        assert_eq!(
            rt.take_sound_commands(),
            vec![SoundCommand::Play("S".into())]
        );
        assert_eq!(plans(&rt), ["S"]);

        drop(rt);
        assert_eq!(fs::read_to_string(&saved).unwrap(), r#"{"runs":1}"#);
        let mut rt = SceneRuntime::load_with_storage(
            &vfs,
            "scene.json",
            None,
            [100.0, 100.0],
            Some(storage),
        )
        .unwrap();
        rt.step(0.6, [0.5, 0.5], false, &Z64, &Z64);
        drop(rt);
        assert_eq!(fs::read_to_string(&saved).unwrap(), r#"{"runs":2}"#);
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
