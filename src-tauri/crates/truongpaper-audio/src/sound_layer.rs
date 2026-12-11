//! `scene.json` sound layer playback via `kira` 0.9 (spec section 7.3).
//!
//! Sound files are resolved through the Wallpaper Engine VFS (`WallpaperVfs`), decoded with
//! `StaticSoundData::from_cursor` and played on an `AudioManager`. Planning (mode parsing, file
//! selection, VFS reads, volume math) is pure and separate from playback so it can be tested
//! without an audio device; the player is generic over the kira backend for the same reason.

use kira::manager::backend::{Backend, DefaultBackend};
use kira::manager::{AudioManager, AudioManagerSettings};
use kira::sound::static_sound::{StaticSoundData, StaticSoundHandle};
use kira::tween::Tween;
use rand::seq::SliceRandom;
use rand::Rng;
use std::collections::HashMap;
use std::io::Cursor;
use truongpaper_we_formats::scene_schema::{
    resolve_bound_bool, resolve_bound_value, SceneObject, UserPropertyMap,
};
use truongpaper_we_formats::vfs::WallpaperVfs;

/// `scene.json` sound object `playbackmode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundPlaybackMode {
    /// Loop the first sound forever (Wallpaper Engine default).
    Loop,
    /// Play one randomly chosen sound from the list.
    Random,
    /// Play the first sound once.
    Single,
}

impl SoundPlaybackMode {
    /// Parses `playbackmode` case-insensitively. Missing or unknown values fall back to `Loop`.
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("random") => Self::Random,
            Some("single") => Self::Single,
            _ => Self::Loop,
        }
    }

    pub fn is_loop(self) -> bool {
        self == Self::Loop
    }
}

/// Final amplitude for a layer: `layer * master`, clamped to `[0, 1]` (NaN becomes silence).
pub fn effective_volume(layer_volume: f32, master_volume: f32) -> f64 {
    let v = layer_volume * master_volume;
    if v.is_nan() {
        0.0
    } else {
        v.clamp(0.0, 1.0) as f64
    }
}

/// Picks the sound file to play: a random entry for `Random`, otherwise the first entry.
pub fn select_sound_path<'a, R: Rng + ?Sized>(
    paths: &'a [String],
    mode: SoundPlaybackMode,
    rng: &mut R,
) -> Option<&'a str> {
    match mode {
        SoundPlaybackMode::Random => paths.choose(rng).map(String::as_str),
        SoundPlaybackMode::Loop | SoundPlaybackMode::Single => paths.first().map(String::as_str),
    }
}

/// A resolved, ready-to-decode sound layer. Candidate bytes are shared `Arc`s so
/// advancing a layer (or cloning a plan) never deep-copies the audio data on the
/// caller's thread.
#[derive(Debug, Clone)]
pub struct SoundLayerPlan {
    pub object_name: String,
    /// VFS path of the initially selected file (first readable candidate in play order).
    pub path: String,
    /// Encoded bytes of the initially selected file.
    pub bytes: std::sync::Arc<[u8]>,
    /// Every readable candidate file (`(path, bytes)`) in initial play order. `Loop`
    /// advances through them in order (wrapping), `Random` re-picks, `Single` plays the
    /// first once.
    pub candidates: Vec<(String, std::sync::Arc<[u8]>)>,
    pub mode: SoundPlaybackMode,
    /// Effective amplitude in `[0, 1]` at plan time (layer × master).
    pub volume: f64,
    /// Raw per-layer volume (before the master multiplier), for live master changes.
    pub layer_volume: f32,
    /// Master volume the plan was made with.
    pub master_volume: f32,
    /// Random delay range between sounds (`mintime`/`maxtime` seconds, sanitized).
    pub min_delay_s: f32,
    pub max_delay_s: f32,
}

impl SoundLayerPlan {
    /// Compatibility constructor from owned byte vectors (converts them to the shared
    /// candidate representation without copying).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        object_name: String,
        path: String,
        bytes: Vec<u8>,
        candidates: Vec<(String, Vec<u8>)>,
        mode: SoundPlaybackMode,
        volume: f64,
        layer_volume: f32,
        master_volume: f32,
        min_delay_s: f32,
        max_delay_s: f32,
    ) -> Self {
        Self {
            object_name,
            path,
            bytes: std::sync::Arc::from(bytes),
            candidates: candidates
                .into_iter()
                .map(|(p, b)| (p, std::sync::Arc::from(b)))
                .collect(),
            mode,
            volume,
            layer_volume,
            master_volume,
            min_delay_s,
            max_delay_s,
        }
    }
}

/// Resolves every visible sound object in `objects` to a [`SoundLayerPlan`].
///
/// `visible` and `volume` are resolved against `user_props`. Objects without sounds, hidden
/// objects and files missing from every VFS layer are skipped.
pub fn plan_scene_sounds<R: Rng + ?Sized>(
    vfs: &WallpaperVfs,
    objects: &[SceneObject],
    user_props: &UserPropertyMap,
    master_volume: f32,
    rng: &mut R,
) -> Vec<SoundLayerPlan> {
    let mut plans = Vec::new();
    for obj in objects {
        let Some(sound_paths) = &obj.sound else {
            continue;
        };
        if !resolve_bound_bool(&obj.visible, user_props) {
            continue;
        }
        let mode = SoundPlaybackMode::parse(obj.playbackmode.as_deref());
        // Read every readable candidate (skipping missing/undecodable-by-read files with a
        // warning): one bad file must not silence the whole layer when alternatives exist.
        let mut ordered: Vec<&String> = sound_paths.iter().collect();
        if mode == SoundPlaybackMode::Random {
            ordered.shuffle(rng);
        }
        let mut candidates: Vec<(String, std::sync::Arc<[u8]>)> = Vec::new();
        for rel in ordered {
            match vfs.read_bytes(rel) {
                Ok(b) => candidates.push((rel.clone(), std::sync::Arc::from(b))),
                Err(e) => {
                    tracing::warn!("Sound layer '{}': cannot read {rel}: {e}", obj.name);
                }
            }
        }
        let Some((path, bytes)) = candidates.first().cloned() else {
            continue;
        };
        let layer_vol = obj
            .volume
            .as_ref()
            .map(|v| resolve_bound_value(v, user_props))
            .unwrap_or(1.0);
        let sanitize_delay =
            |v: Option<f32>| v.filter(|d| d.is_finite() && *d >= 0.0).unwrap_or(0.0);
        let min_delay_s = sanitize_delay(obj.mintime);
        let max_delay_s = sanitize_delay(obj.maxtime).max(min_delay_s);
        plans.push(SoundLayerPlan {
            object_name: obj.name.clone(),
            path,
            bytes,
            candidates,
            mode,
            volume: effective_volume(layer_vol, master_volume),
            layer_volume: layer_vol,
            master_volume,
            min_delay_s,
            max_delay_s,
        });
    }
    plans
}

/// A `Single` layer that finished playing naturally (its tick/pause prune
/// removed it): its plan identity (name + same-name occurrence index +
/// candidate list). A later replan with the same identity must not replay
/// it (see `play_plans`); a changed identity (or a fresh start of that
/// same occurrence) supersedes only that occurrence's record.
struct FinishedSingle {
    object_name: String,
    occurrence: usize,
    candidates: Vec<(String, std::sync::Arc<[u8]>)>,
}

/// One playing layer: its handle plus everything needed to advance to the next file.
struct ActiveLayer {
    handle: StaticSoundHandle,
    plan: SoundLayerPlan,
    /// Index into `plan.candidates` of the file currently playing.
    index: usize,
    /// Same-name occurrence index this layer occupies (its slot among the
    /// same-name plans of the last `play_plans` call); a natural finish
    /// records the finished-Single under this occurrence.
    occurrence: usize,
    /// When the next file should start (set once the current handle stops).
    next_at: Option<std::time::Instant>,
}

/// Plays a scene's sound layers. Defaults to the cpal output backend; any kira [`Backend`]
/// (e.g. `MockBackend`) can be supplied through [`SceneSoundPlayer::from_manager`].
pub struct SceneSoundPlayer<B: Backend = DefaultBackend> {
    manager: AudioManager<B>,
    layers: Vec<ActiveLayer>,
    /// Naturally finished `Single` layers (see [`FinishedSingle`]).
    finished_singles: Vec<FinishedSingle>,
    master_volume: f32,
    paused: bool,
    /// When the current pause began (inter-delay `next_at` deadlines shift by the
    /// paused duration on resume, so delays freeze instead of elapsing while paused).
    paused_since: Option<std::time::Instant>,
}

impl SceneSoundPlayer<DefaultBackend> {
    /// Opens the default audio output device.
    pub fn new() -> anyhow::Result<Self> {
        let manager = AudioManager::<DefaultBackend>::new(AudioManagerSettings::default())?;
        Ok(Self::from_manager(manager))
    }
}

impl<B: Backend> SceneSoundPlayer<B> {
    pub fn from_manager(manager: AudioManager<B>) -> Self {
        Self {
            manager,
            layers: Vec::new(),
            finished_singles: Vec::new(),
            master_volume: 1.0,
            paused: false,
            paused_since: None,
        }
    }

    /// Starts all sound layers using their scene default values (no user-property overrides).
    pub fn start_scene_sounds(
        &mut self,
        vfs: &WallpaperVfs,
        objects: &[SceneObject],
        master_volume: f32,
    ) -> usize {
        self.start_scene_sounds_with(
            vfs,
            objects,
            &UserPropertyMap::new(),
            master_volume,
            &mut rand::thread_rng(),
        )
    }

    /// Starts all sound layers with user-property overrides and an explicit RNG.
    /// Returns the number of sounds that started.
    pub fn start_scene_sounds_with<R: Rng + ?Sized>(
        &mut self,
        vfs: &WallpaperVfs,
        objects: &[SceneObject],
        user_props: &UserPropertyMap,
        master_volume: f32,
        rng: &mut R,
    ) -> usize {
        let plans = plan_scene_sounds(vfs, objects, user_props, master_volume, rng);
        self.play_plans(plans)
    }

    /// Plays `plans` diff-only against whatever is already playing, matched by
    /// object name: among same-name layers the match is by occurrence index
    /// (stable ordering), preferring a layer already on the plan's first
    /// candidate, and a layer keeps playing whenever its current candidate
    /// appears anywhere in the new candidate list (same path and bytes) — a
    /// volume-only change just updates the gain (and the stored plan, which
    /// `set_paused(false)`/advance read) without restarting it. A layer with a
    /// changed sound is retuned (the new candidate starts, then the old handle
    /// stops), layers absent from `plans` are stopped, and new layers start —
    /// except a naturally finished `Single` layer, which is not replayed on a
    /// later replan with the same identity (name + same-name occurrence +
    /// candidates): suppression is by occurrence index regardless of any
    /// same-name live match, it is tracked in `finished_singles` when
    /// tick/pause prunes it, and only a changed identity (or a fresh start
    /// of that same occurrence) clears that occurrence's record.
    /// Returns the number of active layers afterwards.
    pub fn play_plans(&mut self, plans: Vec<SoundLayerPlan>) -> usize {
        if let Some(first) = plans.first() {
            self.master_volume = first.master_volume;
        }
        let mut old_layers: Vec<Option<ActiveLayer>> = std::mem::take(&mut self.layers)
            .into_iter()
            .map(Some)
            .collect();
        let plan_names: Vec<String> = plans.iter().map(|p| p.object_name.clone()).collect();
        // Same-name occurrence lists on both sides: old index lists (in
        // `old_layers` order) let a plan claim the old layer at its own
        // same-name occurrence index instead of the first unconsumed name.
        let mut old_occurrences: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, slot) in old_layers.iter().enumerate() {
            if let Some(layer) = slot {
                old_occurrences
                    .entry(layer.plan.object_name.clone())
                    .or_default()
                    .push(idx);
            }
        }
        let mut plan_occurrences: HashMap<String, usize> = HashMap::new();
        let mut result: Vec<ActiveLayer> = Vec::new();
        for plan in plans {
            let occurrence = {
                let n = plan_occurrences
                    .entry(plan.object_name.clone())
                    .or_insert(0);
                let v = *n;
                *n += 1;
                v
            };
            // Finished-Single suppression by occurrence index: a finished
            // record for THIS same-name occurrence (name + occurrence +
            // candidates) suppresses this plan regardless of any same-name
            // match below — a live layer belonging to another occurrence
            // must not be consumed to replay this finished occurrence.
            if plan.mode == SoundPlaybackMode::Single
                && self.finished_singles.iter().any(|f| {
                    f.object_name == plan.object_name
                        && f.occurrence == occurrence
                        && f.candidates == plan.candidates
                })
            {
                continue;
            }
            // Candidate-aware match first (an old layer already on this
            // plan's first candidate keeps its position even when same-name
            // layers swapped order), then the same-occurrence old layer,
            // then the first unconsumed same-name layer.
            let mut match_idx = old_layers.iter().position(|l| {
                l.as_ref().is_some_and(|layer| {
                    layer.plan.object_name == plan.object_name
                        && plan.candidates.first().is_some_and(|(fp, fb)| {
                            layer
                                .plan
                                .candidates
                                .get(layer.index)
                                .is_some_and(|(cp, cb)| cp == fp && cb == fb)
                        })
                })
            });
            if match_idx.is_none() {
                let occ_candidate = old_occurrences
                    .get(&plan.object_name)
                    .and_then(|idxs| idxs.get(occurrence).copied())
                    .filter(|&idx| old_layers[idx].is_some());
                if let Some(idx) = occ_candidate {
                    match_idx = Some(idx);
                }
            }
            if match_idx.is_none() {
                match_idx = old_layers.iter().position(|l| {
                    l.as_ref()
                        .is_some_and(|layer| layer.plan.object_name == plan.object_name)
                });
            }
            match match_idx {
                Some(idx) => {
                    let mut old = old_layers[idx].take().expect("matched layer present");
                    // Keep playing iff the candidate this layer is currently
                    // on appears ANYWHERE in the new plan's candidate list
                    // (path + bytes; re-planning re-reads files into fresh
                    // Arcs, so pointer equality alone would restart every
                    // layer every time) — not only when it is the plan's
                    // first candidate: a Loop/Random layer advanced through
                    // its list must survive an identical replan instead of
                    // restarting from candidate 0. A layer in its inter-delay
                    // gap (Stopped with a pending `next_at`) has no live
                    // candidate either way; tick then advances from the new
                    // index. Indices follow the new list's first match.
                    let keep_index = old.plan.candidates.get(old.index).and_then(|(cp, cb)| {
                        plan.candidates.iter().position(|(p, b)| p == cp && b == cb)
                    });
                    match keep_index {
                        Some(new_index) => {
                            old.index = new_index;
                            old.occurrence = occurrence;
                            old.plan = plan;
                            if !self.paused
                                && old.handle.state() != kira::sound::PlaybackState::Stopped
                            {
                                let volume =
                                    effective_volume(old.plan.layer_volume, old.plan.master_volume);
                                old.handle.set_volume(volume, Tween::default());
                            }
                            result.push(old);
                        }
                        None => {
                            // Retune: start the new sound first, then stop the
                            // old handle only once its replacement is playing
                            // (a decode failure keeps no stale sound either way:
                            // the old handle is stopped below).
                            let mut played = None;
                            for index in 0..plan.candidates.len() {
                                if let Some(handle) = self.play_candidate(&plan, index) {
                                    played = Some((handle, index));
                                    break;
                                }
                            }
                            old.handle.stop(Tween::default());
                            match played {
                                Some((handle, index)) => {
                                    // A fresh Single start supersedes only
                                    // this occurrence's finished record.
                                    if plan.mode == SoundPlaybackMode::Single {
                                        let name = plan.object_name.clone();
                                        self.finished_singles.retain(|f| {
                                            !(f.object_name == name && f.occurrence == occurrence)
                                        });
                                    }
                                    old.handle = handle;
                                    old.index = index;
                                    old.occurrence = occurrence;
                                    old.plan = plan;
                                    old.next_at = None;
                                    result.push(old);
                                }
                                None => tracing::warn!(
                                    "Sound layer '{}': no candidate could be played",
                                    plan.object_name
                                ),
                            }
                        }
                    }
                }
                None => {
                    let mut played = None;
                    for index in 0..plan.candidates.len() {
                        if let Some(handle) = self.play_candidate(&plan, index) {
                            played = Some((handle, index));
                            break;
                        }
                    }
                    match played {
                        Some((handle, index)) => {
                            if plan.mode == SoundPlaybackMode::Single {
                                let name = plan.object_name.clone();
                                self.finished_singles.retain(|f| {
                                    !(f.object_name == name && f.occurrence == occurrence)
                                });
                            }
                            result.push(ActiveLayer {
                                handle,
                                plan,
                                index,
                                occurrence,
                                next_at: None,
                            })
                        }
                        None => tracing::warn!(
                            "Sound layer '{}': no candidate could be played",
                            plan.object_name
                        ),
                    }
                }
            }
        }
        // Finished records for names absent from this plan set lapse, as do
        // records whose same-name occurrence is beyond this plan set: a name
        // (or occurrence) that disappears and later reappears is a fresh
        // request.
        let mut plan_counts: HashMap<String, usize> = HashMap::new();
        for n in &plan_names {
            *plan_counts.entry(n.clone()).or_insert(0) += 1;
        }
        self.finished_singles.retain(|f| {
            plan_counts
                .get(&f.object_name)
                .is_some_and(|count| f.occurrence < *count)
        });
        for mut slot in old_layers.into_iter().flatten() {
            slot.handle.stop(Tween::default());
        }
        let count = result.len();
        self.layers = result;
        count
    }

    /// Records a naturally finished `Single` layer so later replans with
    /// the same identity do not replay it (see [`Self::play_plans`]).
    #[cfg(test)]
    fn record_finished_single(&mut self, plan: &SoundLayerPlan) {
        self.record_finished_single_at(plan, 0);
    }

    fn record_finished_single_at(&mut self, plan: &SoundLayerPlan, occurrence: usize) {
        debug_assert_eq!(plan.mode, SoundPlaybackMode::Single);
        self.finished_singles.push(FinishedSingle {
            object_name: plan.object_name.clone(),
            occurrence,
            candidates: plan.candidates.clone(),
        });
    }

    fn play_candidate(&mut self, plan: &SoundLayerPlan, index: usize) -> Option<StaticSoundHandle> {
        let (path, bytes) = plan.candidates.get(index)?;
        // Per-plan master volume (the volume the plan was made with), not the first
        // plan's: a batch of plans made at different master levels must each play at
        // their own level until a live `set_master_volume` overrides every layer.
        self.play_candidate_bytes(
            &plan.object_name,
            path,
            bytes,
            plan.layer_volume,
            plan.master_volume,
        )
    }

    fn play_candidate_bytes(
        &mut self,
        object_name: &str,
        path: &str,
        bytes: &std::sync::Arc<[u8]>,
        layer_volume: f32,
        master_volume: f32,
    ) -> Option<StaticSoundHandle> {
        let sound_data = match StaticSoundData::from_cursor(Cursor::new(bytes.clone())) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("Sound layer '{object_name}': cannot decode {path}: {e}");
                return None;
            }
        };
        // No loop_region: advancement (Loop/Random) is driven by `tick` so every file in
        // the list actually plays, with the mintime/maxtime delay in between.
        let target_volume = effective_volume(layer_volume, master_volume);
        // Paused start: begin at zero gain so no samples escape before the pause lands
        // (the previous play-then-pause ordering produced an audible blip).
        let initial_volume = if self.paused { 0.0 } else { target_volume };
        let sound_data = sound_data.volume(initial_volume);
        match self.manager.play(sound_data) {
            Ok(mut handle) => {
                if self.paused {
                    // Hold FULLY silent while paused: the sound started at zero gain
                    // above; pausing at zero and NOT fading the gain up to target
                    // (the previous cook did pause-fade + rising volume tween, either
                    // of which can let samples through) guarantees nothing escapes.
                    // `set_paused(false)` applies the target gain on resume.
                    handle.pause(Tween::default());
                }
                Some(handle)
            }
            Err(e) => {
                tracing::warn!("Sound layer '{object_name}': play failed: {e}");
                None
            }
        }
    }

    fn sample_delay(plan: &SoundLayerPlan) -> std::time::Duration {
        use rand::Rng;
        // Clamp to a sane range first: scene-supplied mintime/maxtime can be huge
        // finite f32s (1e30) on which `Duration::from_secs_f32` panics, and NaN would
        // poison the range. Inter-sound delays beyond a day are never meaningful.
        const MAX_DELAY_S: f32 = 86_400.0;
        let sanitize = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, MAX_DELAY_S)
            } else {
                0.0
            }
        };
        let (min, max) = (
            sanitize(plan.min_delay_s),
            sanitize(plan.max_delay_s).max(sanitize(plan.min_delay_s)),
        );
        let secs = if max > min {
            rand::thread_rng().gen_range(min..=max)
        } else {
            min
        };
        std::time::Duration::from_secs_f32(secs.clamp(0.0, MAX_DELAY_S))
    }

    /// Advances finished layers: `Loop` walks the candidate list in order (wrapping),
    /// `Random` re-picks, `Single` ends. Callers invoke this once per frame/tick; the
    /// sampled `mintime`/`maxtime` delay applies between sounds.
    pub fn tick(&mut self) {
        // Frozen while paused: inter-delay deadlines must not elapse (and finished
        // sounds must not advance) behind the pause. `set_paused(false)` shifts
        // `next_at` by the paused duration.
        if self.paused {
            return;
        }
        let now = std::time::Instant::now();
        let mut i = 0;
        while i < self.layers.len() {
            let finished = self.layers[i].handle.state() == kira::sound::PlaybackState::Stopped;
            if !finished {
                i += 1;
                continue;
            }
            let mode = self.layers[i].plan.mode;
            if mode == SoundPlaybackMode::Single {
                // Natural finish: remember the identity so a replan with
                // the same candidates does not replay this Single.
                let finished_plan = self.layers[i].plan.clone();
                let occurrence = self.layers[i].occurrence;
                self.record_finished_single_at(&finished_plan, occurrence);
                self.layers.remove(i);
                continue;
            }
            if self.layers[i].next_at.is_none() {
                let delay = Self::sample_delay(&self.layers[i].plan);
                self.layers[i].next_at = Some(now + delay);
            }
            if self.layers[i].next_at.is_some_and(|due| now < due) {
                i += 1;
                continue;
            }
            // Advance: Loop -> next in order; Random -> a fresh pick. Only the small
            // per-candidate fields are cloned (path string + Arc bytes), never the
            // whole plan with its audio data.
            let (mode, current) = {
                let layer = &self.layers[i];
                (layer.plan.mode, layer.index)
            };
            let count = self.layers[i].plan.candidates.len();
            if count == 0 {
                self.layers.remove(i);
                continue;
            }
            let start = match mode {
                SoundPlaybackMode::Loop => (current + 1) % count,
                SoundPlaybackMode::Random => {
                    use rand::seq::SliceRandom;
                    let mut indices: Vec<usize> = (0..count).collect();
                    indices.shuffle(&mut rand::thread_rng());
                    indices.first().copied().unwrap_or(0)
                }
                SoundPlaybackMode::Single => unreachable!("handled above"),
            };
            let mut advanced = None;
            for step in 0..count {
                let index = (start + step) % count;
                let (object_name, path, bytes, layer_volume, master_volume) = {
                    let plan = &self.layers[i].plan;
                    let cand = &plan.candidates[index];
                    (
                        plan.object_name.clone(),
                        cand.0.clone(),
                        cand.1.clone(),
                        plan.layer_volume,
                        plan.master_volume,
                    )
                };
                if let Some(handle) = self.play_candidate_bytes(
                    &object_name,
                    &path,
                    &bytes,
                    layer_volume,
                    master_volume,
                ) {
                    advanced = Some((handle, index));
                    break;
                }
            }
            match advanced {
                Some((handle, index)) => {
                    self.layers[i].handle = handle;
                    self.layers[i].index = index;
                    self.layers[i].next_at = None;
                    i += 1;
                }
                None => {
                    self.layers.remove(i);
                }
            }
        }
    }

    /// Live master volume changes without restarting any sound (positions keep playing).
    pub fn set_master_volume(&mut self, master_volume: f32) {
        self.master_volume = master_volume;
        for layer in &mut self.layers {
            // Update the stored plan too: `tick` advances finished Loop/Random
            // layers using the plan's master volume, so a live change that only
            // touched the playing handle would silently revert at the next advance.
            // The plan's derived `volume` snapshot is refreshed with it, so the
            // stored plan never keeps reporting the pre-change effective volume.
            layer.plan.master_volume = master_volume;
            layer.plan.volume = effective_volume(layer.plan.layer_volume, master_volume);
            if !self.paused {
                let volume = effective_volume(layer.plan.layer_volume, master_volume);
                layer.handle.set_volume(volume, Tween::default());
            }
            // While paused the gain stays at zero (see play_candidate_bytes);
            // resume applies the plan's now-current volume.
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        // Prune naturally finished Single layers first so pause/resume never touches
        // dead sounds. Loop/Random layers in their inter-delay gap are also Stopped,
        // but they are NOT finished: dropping them here would silently end a loop
        // that should resume, so they are kept (tick advances them when due).
        // The prune is a natural finish too: record each pruned Single so a
        // later replan does not replay it (tick would have recorded it).
        let finished_singles: Vec<(SoundLayerPlan, usize)> = self
            .layers
            .iter()
            .filter(|l| {
                l.plan.mode == SoundPlaybackMode::Single
                    && l.handle.state() == kira::sound::PlaybackState::Stopped
            })
            .map(|l| (l.plan.clone(), l.occurrence))
            .collect();
        for (plan, occurrence) in &finished_singles {
            self.record_finished_single_at(plan, *occurrence);
        }
        self.layers.retain(|l| {
            l.plan.mode != SoundPlaybackMode::Single
                || l.handle.state() != kira::sound::PlaybackState::Stopped
        });
        if paused && !self.paused {
            self.paused_since = Some(std::time::Instant::now());
        }
        if !paused {
            if let Some(since) = self.paused_since.take() {
                // Freeze inter-delay accounting across the pause: shift every pending
                // `next_at` by how long we were paused, so a delay cannot elapse
                // (and fire immediately on resume) while paused.
                let shift = since.elapsed();
                for layer in &mut self.layers {
                    if let Some(due) = layer.next_at {
                        layer.next_at = Some(due + shift);
                    }
                }
            }
        }
        self.paused = paused;
        for layer in &mut self.layers {
            if paused {
                layer.handle.pause(Tween::default());
            } else {
                layer.handle.resume(Tween::default());
                // Apply the target gain only now that the sound is unpaused (sounds
                // that started while paused were held at zero gain).
                let volume = effective_volume(layer.plan.layer_volume, layer.plan.master_volume);
                layer.handle.set_volume(volume, Tween::default());
            }
        }
    }

    /// Silences every active sound WITHOUT discarding playback state: the
    /// layers (with their candidate indices) and the finished-Single
    /// records are all kept, unlike [`Self::stop_all`]. Used when the
    /// owning host/window is lost but the same player may resume later:
    /// every handle is paused (and the player marked paused, starting the
    /// pause clock `set_paused(false)` uses to shift inter-delay
    /// deadlines), so nothing sounds while suspended and a later resume
    /// continues in place. No finished Single is pruned or recorded here.
    pub fn suspend_all_preserving(&mut self) {
        if !self.paused {
            self.paused_since = Some(std::time::Instant::now());
            self.paused = true;
        }
        for layer in &mut self.layers {
            layer.handle.pause(Tween::default());
        }
    }

    /// Stops and releases every active sound.
    pub fn stop_all(&mut self) {
        for layer in &mut self.layers {
            layer.handle.stop(Tween::default());
        }
        self.layers.clear();
        // An explicit stop-all is a fresh start boundary: finished-Single
        // records lapse so the next plans play from the top again.
        self.finished_singles.clear();
    }

    pub fn active_sound_count(&self) -> usize {
        self.layers
            .iter()
            .filter(|l| l.handle.state() != kira::sound::PlaybackState::Stopped)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kira::manager::backend::mock::MockBackend;
    use kira::sound::PlaybackState;
    use rand::rngs::StdRng;
    use rand::SeedableRng;
    use std::fs;
    use std::path::PathBuf;
    use truongpaper_we_formats::scene_schema::{parse_scene_json, parse_user_properties};
    use truongpaper_we_formats::vfs::WeVirtualFileSystem;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "truongpaper-sound-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Minimal 16-bit mono PCM WAV.
    fn wav_bytes(frames: usize) -> Vec<u8> {
        let sample_rate = 8_000u32;
        let data_len = (frames * 2) as u32;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend((36 + data_len).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend(16u32.to_le_bytes());
        b.extend(1u16.to_le_bytes()); // PCM
        b.extend(1u16.to_le_bytes()); // mono
        b.extend(sample_rate.to_le_bytes());
        b.extend((sample_rate * 2).to_le_bytes());
        b.extend(2u16.to_le_bytes());
        b.extend(16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend(data_len.to_le_bytes());
        for i in 0..frames {
            b.extend(((i as i16 % 64) * 256).to_le_bytes());
        }
        b
    }

    const SCENE: &str = r#"{
        "general": {},
        "objects": [
            { "name": "Ambience", "sound": ["sounds/a.wav"], "volume": { "user": "vol", "value": 0.5 } },
            { "name": "Rain", "sound": ["sounds/r1.wav", "sounds/r2.wav", "sounds/r3.wav"], "playbackmode": "random" },
            { "name": "Bell", "sound": ["sounds/missing.wav"], "playbackmode": "single" },
            { "name": "Hidden", "sound": ["sounds/a.wav"], "visible": { "user": "show_hidden", "value": false } },
            { "name": "Image", "image": "models/bg.json" },
            { "name": "Empty", "sound": [] }
        ]
    }"#;

    fn mount_sounds(tmp: &TempDir) -> WallpaperVfs {
        let sounds = tmp.0.join("wall").join("sounds");
        fs::create_dir_all(&sounds).unwrap();
        for name in ["a.wav", "r1.wav", "r2.wav", "r3.wav"] {
            fs::write(sounds.join(name), wav_bytes(64)).unwrap();
        }
        WeVirtualFileSystem::mount(tmp.0.join("wall"), tmp.0.join("core"))
    }

    #[test]
    fn playback_mode_parsing() {
        assert_eq!(SoundPlaybackMode::parse(None), SoundPlaybackMode::Loop);
        assert_eq!(
            SoundPlaybackMode::parse(Some("loop")),
            SoundPlaybackMode::Loop
        );
        assert_eq!(
            SoundPlaybackMode::parse(Some("random")),
            SoundPlaybackMode::Random
        );
        assert_eq!(
            SoundPlaybackMode::parse(Some(" Single ")),
            SoundPlaybackMode::Single
        );
        assert_eq!(
            SoundPlaybackMode::parse(Some("bogus")),
            SoundPlaybackMode::Loop
        );
        assert!(SoundPlaybackMode::Loop.is_loop());
        assert!(!SoundPlaybackMode::Random.is_loop());
        assert!(!SoundPlaybackMode::Single.is_loop());
    }

    #[test]
    fn volume_is_clamped() {
        assert_eq!(effective_volume(0.5, 0.5), 0.25);
        assert_eq!(effective_volume(2.0, 1.0), 1.0);
        assert_eq!(effective_volume(-1.0, 1.0), 0.0);
        assert_eq!(effective_volume(f32::NAN, 1.0), 0.0);
        assert_eq!(effective_volume(1.0, 0.0), 0.0);
    }

    #[test]
    fn random_selection_is_seeded_and_covers_all_entries() {
        let paths: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let pick = |seed| {
            let mut rng = StdRng::seed_from_u64(seed);
            (0..20)
                .map(|_| select_sound_path(&paths, SoundPlaybackMode::Random, &mut rng).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(pick(7), pick(7), "same seed must give the same sequence");
        let mut seen: Vec<&str> = pick(7);
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen, vec!["a", "b", "c"]);

        let mut rng = StdRng::seed_from_u64(1);
        for mode in [SoundPlaybackMode::Loop, SoundPlaybackMode::Single] {
            assert_eq!(select_sound_path(&paths, mode, &mut rng), Some("a"));
        }
        assert_eq!(
            select_sound_path(&[], SoundPlaybackMode::Random, &mut rng),
            None
        );
    }

    #[test]
    fn plans_resolve_files_through_vfs() {
        let tmp = TempDir::new("plan");
        let vfs = mount_sounds(&tmp);
        let scene = parse_scene_json(SCENE).unwrap();
        let mut rng = StdRng::seed_from_u64(42);

        let plans = plan_scene_sounds(&vfs, &scene.objects, &UserPropertyMap::new(), 0.8, &mut rng);
        let names: Vec<&str> = plans.iter().map(|p| p.object_name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Ambience", "Rain"],
            "missing/hidden/empty layers are skipped"
        );

        let ambience = &plans[0];
        assert_eq!(ambience.path, "sounds/a.wav");
        assert_eq!(ambience.mode, SoundPlaybackMode::Loop);
        assert!(&*ambience.bytes == wav_bytes(64).as_slice());
        assert!((ambience.volume - 0.4).abs() < 1e-6);

        let rain = &plans[1];
        assert_eq!(rain.mode, SoundPlaybackMode::Random);
        assert!(["sounds/r1.wav", "sounds/r2.wav", "sounds/r3.wav"].contains(&rain.path.as_str()));
        assert_eq!(rain.volume, 0.8f32 as f64);

        let props = parse_user_properties(r#"{ "vol": 2.0, "show_hidden": true }"#).unwrap();
        let plans = plan_scene_sounds(&vfs, &scene.objects, &props, 1.0, &mut rng);
        let names: Vec<&str> = plans.iter().map(|p| p.object_name.as_str()).collect();
        assert_eq!(names, vec!["Ambience", "Rain", "Hidden"]);
        assert_eq!(plans[0].volume, 1.0, "user override is clamped");
    }

    #[test]
    fn plans_reject_path_traversal() {
        let tmp = TempDir::new("traversal");
        let vfs = mount_sounds(&tmp);
        fs::write(tmp.0.join("secret.wav"), wav_bytes(8)).unwrap();
        let scene = parse_scene_json(
            r#"{ "general": {}, "objects": [ { "name": "x", "sound": ["../secret.wav"] } ] }"#,
        )
        .unwrap();
        let mut rng = StdRng::seed_from_u64(0);
        assert!(
            plan_scene_sounds(&vfs, &scene.objects, &UserPropertyMap::new(), 1.0, &mut rng)
                .is_empty()
        );
    }

    #[test]
    fn mock_backend_plays_pauses_and_stops() {
        let tmp = TempDir::new("mock");
        let vfs = mount_sounds(&tmp);
        let scene = parse_scene_json(SCENE).unwrap();
        let manager = AudioManager::<MockBackend>::new(AudioManagerSettings::default()).unwrap();
        let mut player = SceneSoundPlayer::from_manager(manager);
        let mut rng = StdRng::seed_from_u64(3);

        let started = player.start_scene_sounds_with(
            &vfs,
            &scene.objects,
            &UserPropertyMap::new(),
            1.0,
            &mut rng,
        );
        assert_eq!(started, 2);
        assert_eq!(player.active_sound_count(), 2);
        assert!(player
            .layers
            .iter()
            .all(|l| l.handle.state() == PlaybackState::Playing));
        // Live volume changes apply without restarting the sounds.
        player.set_master_volume(0.5);
        assert_eq!(player.active_sound_count(), 2);
        // …and update the stored plans (derived volume included), so neither
        // readback nor the next Loop/Random advance reverts to the old level.
        assert!(player.layers.iter().all(|l| {
            l.plan.master_volume == 0.5
                && (l.plan.volume - effective_volume(l.plan.layer_volume, 0.5)).abs() < 1e-9
        }));

        player.set_paused(true);
        player.set_paused(false);

        let bad = SoundLayerPlan::new(
            "bad".into(),
            "x.wav".into(),
            b"not audio".to_vec(),
            vec![("x.wav".into(), b"not audio".to_vec())],
            SoundPlaybackMode::Single,
            1.0,
            1.0,
            1.0,
            0.0,
            0.0,
        );
        assert_eq!(player.play_plans(vec![bad]), 0);

        player.stop_all();
        assert_eq!(player.active_sound_count(), 0);
    }

    #[test]
    fn play_plans_diff_keeps_unchanged_and_retunes_changed_layers() {
        let tmp = TempDir::new("diff");
        let vfs = mount_sounds(&tmp);
        let scene = parse_scene_json(SCENE).unwrap();
        let manager = AudioManager::<MockBackend>::new(AudioManagerSettings::default()).unwrap();
        let mut player = SceneSoundPlayer::from_manager(manager);
        let mut rng = StdRng::seed_from_u64(5);
        let plans = plan_scene_sounds(&vfs, &scene.objects, &UserPropertyMap::new(), 1.0, &mut rng);
        assert_eq!(player.play_plans(plans.clone()), 2);
        // Identical re-plan (fresh byte Arcs from a new VFS pass, same content):
        // both layers keep playing without a restart; a volume-only change
        // lands on the stored plan of the kept layer.
        let mut replans =
            plan_scene_sounds(&vfs, &scene.objects, &UserPropertyMap::new(), 1.0, &mut rng);
        replans[0].layer_volume = 0.25;
        replans[0].volume = effective_volume(0.25, 1.0);
        assert_eq!(player.play_plans(replans), 2);
        assert_eq!(player.active_sound_count(), 2);
        assert_eq!(player.layers[0].plan.layer_volume, 0.25);
        // Dropping a layer stops it; the remaining (unchanged) layer keeps going.
        let kept = plans.into_iter().take(1).collect::<Vec<_>>();
        assert_eq!(player.play_plans(kept), 1);
        assert_eq!(player.layers.len(), 1);
        assert_eq!(player.active_sound_count(), 1);
        player.stop_all();
    }

    #[test]
    fn play_plans_keep_anywhere_occurrence_and_finished_single() {
        let make_plan =
            |name: &str, cands: &[(&str, usize)], mode: SoundPlaybackMode| -> SoundLayerPlan {
                let candidates: Vec<(String, Vec<u8>)> = cands
                    .iter()
                    .map(|(p, f)| (p.to_string(), wav_bytes(*f)))
                    .collect();
                let (path, bytes) = candidates.first().cloned().unwrap();
                SoundLayerPlan::new(
                    name.into(),
                    path,
                    bytes,
                    candidates,
                    mode,
                    1.0,
                    1.0,
                    1.0,
                    0.0,
                    0.0,
                )
            };
        let manager = AudioManager::<MockBackend>::new(AudioManagerSettings::default()).unwrap();
        let mut player = SceneSoundPlayer::from_manager(manager);

        // Keep-anywhere: a Loop layer advanced to candidate 2 survives an
        // identical replan (position/index kept), instead of restarting
        // from candidate 0.
        let loop_cands = [("a.wav", 32usize), ("b.wav", 48), ("c.wav", 64)];
        assert_eq!(
            player.play_plans(vec![make_plan(
                "Loop",
                &loop_cands,
                SoundPlaybackMode::Loop
            )]),
            1
        );
        player.layers[0].index = 2;
        assert_eq!(
            player.play_plans(vec![make_plan(
                "Loop",
                &loop_cands,
                SoundPlaybackMode::Loop
            )]),
            1
        );
        assert_eq!(
            player.layers[0].index, 2,
            "advanced layer must be kept anywhere"
        );

        // Occurrence/candidate-aware match: same-name layers whose plans
        // swapped order keep their sounds (the a-layer's index stays 1).
        player.stop_all();
        let a_cands = [("a1.wav", 32usize), ("a2.wav", 48)];
        let b_cands = [("b1.wav", 64usize), ("b2.wav", 80)];
        assert_eq!(
            player.play_plans(vec![
                make_plan("Dup", &a_cands, SoundPlaybackMode::Loop),
                make_plan("Dup", &b_cands, SoundPlaybackMode::Loop),
            ]),
            2
        );
        player.layers[0].index = 1; // A-layer sits on a2; B-layer on b1.
        assert_eq!(
            player.play_plans(vec![
                make_plan("Dup", &b_cands, SoundPlaybackMode::Loop),
                make_plan("Dup", &a_cands, SoundPlaybackMode::Loop),
            ]),
            2
        );
        assert_eq!(player.layers[0].plan.candidates[0].0, "b1.wav");
        assert_eq!(player.layers[1].index, 1, "swapped A-layer must keep a2");

        // Finished Single: recorded on natural finish (tick/set_paused
        // prune) and not replayed by an identical replan; a changed
        // identity plays, and stop_all clears the record.
        player.stop_all();
        let single = [("s.wav", 64usize)];
        assert_eq!(
            player.play_plans(vec![make_plan("Bell", &single, SoundPlaybackMode::Single)]),
            1
        );
        // Simulate the natural-finish prune tick/set_paused perform (the
        // mock backend does not transition a stopped handle to `Stopped`
        // without an external process pump): record + remove.
        let finished_plan = player.layers[0].plan.clone();
        player.record_finished_single(&finished_plan);
        player.layers.remove(0);
        assert!(player.layers.is_empty());
        assert_eq!(
            player.play_plans(vec![make_plan("Bell", &single, SoundPlaybackMode::Single)]),
            0,
            "finished Single must not replay on an identical replan"
        );
        let changed = [("s2.wav", 48usize)];
        assert_eq!(
            player.play_plans(vec![make_plan("Bell", &changed, SoundPlaybackMode::Single)]),
            1,
            "changed plan identity plays again"
        );
        // A second recorded finish (the tick path records the same way)
        // also suppresses the next identical replan.
        let finished_plan = player.layers[0].plan.clone();
        player.record_finished_single(&finished_plan);
        player.layers.remove(0);
        assert!(player.layers.is_empty());
        assert_eq!(
            player.play_plans(vec![make_plan("Bell", &changed, SoundPlaybackMode::Single)]),
            0
        );
        player.stop_all();
        assert_eq!(
            player.play_plans(vec![make_plan("Bell", &changed, SoundPlaybackMode::Single)]),
            1,
            "stop_all clears finished records"
        );
        // suspend_all_preserving silences without discarding layers,
        // candidate indices, or finished records (owner-loss path).
        player.suspend_all_preserving();
        assert_eq!(player.layers.len(), 1, "suspend keeps the layer");
        assert!(player.paused, "suspend marks the player paused");
        player.set_paused(false);
        let finished_plan = player.layers[0].plan.clone();
        player.record_finished_single_at(&finished_plan, player.layers[0].occurrence);
        player.layers.remove(0);
        player.suspend_all_preserving();
        assert_eq!(
            player.finished_singles.len(),
            1,
            "suspend keeps finished records"
        );
        assert_eq!(
            player.play_plans(vec![make_plan("Bell", &changed, SoundPlaybackMode::Single)]),
            0,
            "finished record survives suspend and still suppresses its occurrence"
        );
        player.stop_all();
    }
}
