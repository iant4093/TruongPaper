//! `scene.json` sound layer playback via `kira` 0.9 (spec section 7.3).
//!
//! Sound files are resolved through the Wallpaper Engine VFS (`WallpaperVfs`) and played on an
//! `AudioManager`: short files are decoded once (`StaticSoundData`), long ones are streamed
//! (`StreamingSoundData`) so memory stays flat. Planning (mode parsing, file selection, volume
//! math) is pure and separate from playback so it can be tested without an audio device; the
//! player is generic over the kira backend for the same reason.

use kira::manager::backend::{Backend, DefaultBackend};
use kira::manager::{AudioManager, AudioManagerSettings};
use kira::sound::static_sound::{StaticSoundData, StaticSoundHandle};
use kira::sound::streaming::{StreamingSoundData, StreamingSoundHandle};
use kira::sound::{FromFileError, PlaybackState};
use kira::tween::Tween;
use rand::seq::SliceRandom;
use rand::Rng;
use std::collections::HashMap;
use std::io::{Cursor, Error, ErrorKind};
use std::sync::Arc;
use std::time::{Duration, Instant};
use truongpaper_we_formats::scene_schema::{
    resolve_bound_bool, resolve_bound_value, SceneObject, UserPropertyMap,
};
use truongpaper_we_formats::vfs::WallpaperVfs;

/// Sound files larger than this are not read.
pub const MAX_SOUND_FILE_BYTES: usize = 64 * 1024 * 1024;
/// Files longer than this are streamed instead of decoded into memory.
const STREAM_MIN_DURATION: Duration = Duration::from_secs(30);
/// Files of unknown length are decoded into memory only up to this size.
const UNKNOWN_LENGTH_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Decoded / encoded sound data kept for replays; the cache is emptied when it would grow past.
const SOUND_CACHE_MAX_BYTES: usize = 256 * 1024 * 1024;
/// Longest wait for streamed sounds to stop before the output closes (their decoder threads
/// only end once the sound reports stopped).
const STREAM_STOP_WAIT: Duration = Duration::from_millis(200);

/// Reads a sound file through the VFS, refusing files over [`MAX_SOUND_FILE_BYTES`].
pub fn read_sound_file(vfs: &WallpaperVfs, path: &str) -> std::io::Result<Vec<u8>> {
    let asset = vfs.open_asset(path)?;
    let size = asset.size();
    if size > MAX_SOUND_FILE_BYTES {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("sound file is too large ({size} bytes)"),
        ));
    }
    asset.read(0..size)
}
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

/// A resolved sound layer, ready to play.
#[derive(Debug, Clone)]
pub struct SoundLayerPlan {
    pub object_name: String,
    /// VFS path of the selected file (read and decoded by the player, once per path).
    pub path: String,
    pub mode: SoundPlaybackMode,
    /// Effective amplitude in `[0, 1]`.
    pub volume: f64,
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
        let Some(rel) = select_sound_path(sound_paths, mode, rng) else {
            continue;
        };
        if let Err(e) = vfs.open_asset(rel) {
            tracing::warn!("Sound layer '{}': cannot read {rel}: {e}", obj.name);
            continue;
        }
        let layer_vol = obj
            .volume
            .as_ref()
            .map(|v| resolve_bound_value(v, user_props))
            .unwrap_or(1.0);
        plans.push(SoundLayerPlan {
            object_name: obj.name.clone(),
            path: rel.to_string(),
            mode,
            volume: effective_volume(layer_vol, master_volume),
        });
    }
    plans
}

/// Playable data of one sound file, kept per path so replays do not read or decode again.
// Only a few per scene, so the size difference does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
enum SoundSource {
    /// Short file, decoded once (clones share the samples).
    Decoded(StaticSoundData),
    /// Long file, streamed from its encoded bytes.
    Streamed(Arc<[u8]>),
}

impl SoundSource {
    fn load(bytes: Vec<u8>) -> Result<Self, FromFileError> {
        let bytes: Arc<[u8]> = bytes.into();
        match StreamingSoundData::from_cursor(Cursor::new(bytes.clone())) {
            Ok(data) if data.duration() > STREAM_MIN_DURATION => return Ok(Self::Streamed(bytes)),
            Ok(_) => {}
            // Unknown length: decoding it whole could take any amount of memory.
            Err(e) if bytes.len() > UNKNOWN_LENGTH_MAX_BYTES => return Err(e),
            Err(_) => {}
        }
        StaticSoundData::from_cursor(Cursor::new(bytes)).map(Self::Decoded)
    }

    /// Approximate memory held.
    fn size(&self) -> usize {
        match self {
            Self::Decoded(d) => d.frames.len() * std::mem::size_of::<kira::Frame>(),
            Self::Streamed(b) => b.len(),
        }
    }
}

enum VoiceHandle {
    Decoded(StaticSoundHandle),
    Streamed(StreamingSoundHandle<FromFileError>),
}

impl VoiceHandle {
    fn state(&self) -> PlaybackState {
        match self {
            Self::Decoded(h) => h.state(),
            Self::Streamed(h) => h.state(),
        }
    }

    fn position(&self) -> f64 {
        match self {
            Self::Decoded(h) => h.position(),
            Self::Streamed(h) => h.position(),
        }
    }

    fn set_volume(&mut self, volume: f64) {
        match self {
            Self::Decoded(h) => h.set_volume(volume, Tween::default()),
            Self::Streamed(h) => h.set_volume(volume, Tween::default()),
        }
    }

    fn pause(&mut self) {
        match self {
            Self::Decoded(h) => h.pause(Tween::default()),
            Self::Streamed(h) => h.pause(Tween::default()),
        }
    }

    fn resume(&mut self) {
        match self {
            Self::Decoded(h) => h.resume(Tween::default()),
            Self::Streamed(h) => h.resume(Tween::default()),
        }
    }

    fn stop(&mut self) {
        match self {
            Self::Decoded(h) => h.stop(Tween::default()),
            Self::Streamed(h) => h.stop(Tween::default()),
        }
    }

    fn is_stopped(&self) -> bool {
        self.state() == PlaybackState::Stopped
    }
}

/// One sound of a layer. Without a handle it is suspended (output closed) and continues from
/// `position` when started again.
struct Voice {
    layer: String,
    /// Own layer volume (before the master volume).
    layer_volume: f64,
    source: SoundSource,
    looping: bool,
    handle: Option<VoiceHandle>,
    position: f64,
    /// Paused by a script: stays paused until a script resumes it.
    paused: bool,
}

/// Plays a scene's sound layers. Defaults to the cpal output backend; any kira [`Backend`]
/// (e.g. `MockBackend`) can be supplied through [`SceneSoundPlayer::from_manager`].
///
/// The audio output is opened only while something plays. A master volume of `0` (muted or
/// paused scene) closes it but keeps each sound's position, so it continues where it was; the
/// output also closes once every sound has finished or is paused by a script.
pub struct SceneSoundPlayer<B: Backend = DefaultBackend> {
    manager: Option<AudioManager<B>>,
    /// Opening the output failed once; not retried for this player.
    unavailable: bool,
    voices: Vec<Voice>,
    /// Handles of removed voices that are still fading out.
    stopping: Vec<VoiceHandle>,
    cache: HashMap<String, SoundSource>,
    master_volume: f64,
    /// The scene's sounds were started once (see [`Self::has_started`]).
    started: bool,
}

impl<B: Backend> Default for SceneSoundPlayer<B>
where
    B::Settings: Default,
{
    fn default() -> Self {
        Self {
            manager: None,
            unavailable: false,
            voices: Vec::new(),
            stopping: Vec::new(),
            cache: HashMap::new(),
            master_volume: 1.0,
            started: false,
        }
    }
}

impl SceneSoundPlayer<DefaultBackend> {
    /// A player that opens the default audio output device on first playback.
    pub fn new() -> Self {
        Self::default()
    }
}

impl<B: Backend> Drop for SceneSoundPlayer<B> {
    fn drop(&mut self) {
        self.close_output();
    }
}

impl<B: Backend> SceneSoundPlayer<B> {
    /// Stops every handle (remembering positions) and closes the audio output. Voices stay,
    /// except those that had finished.
    fn close_output(&mut self) {
        self.voices.retain_mut(|v| {
            let Some(mut handle) = v.handle.take() else {
                return true;
            };
            if handle.is_stopped() {
                return false;
            }
            v.position = handle.position();
            handle.stop();
            self.stopping.push(handle);
            true
        });
        let deadline = Instant::now() + STREAM_STOP_WAIT;
        while self
            .stopping
            .iter()
            .any(|h| matches!(h, VoiceHandle::Streamed(_)) && !h.is_stopped())
            && self.manager.is_some()
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.stopping.clear();
        self.manager = None;
    }
}

impl<B: Backend> SceneSoundPlayer<B>
where
    B::Settings: Default,
    B::Error: std::fmt::Debug,
{
    pub fn from_manager(manager: AudioManager<B>) -> Self {
        let mut player = Self::default();
        player.manager = Some(manager);
        player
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
        self.play_plans(vfs, plans)
    }

    /// Plays each plan at its own volume. Returns the number of sounds that started.
    pub fn play_plans(&mut self, vfs: &WallpaperVfs, plans: Vec<SoundLayerPlan>) -> usize {
        self.play_plans_with_master(vfs, plans, 1.0)
    }

    /// Plays each plan at `plan.volume * master_volume`; the master volume can be changed later
    /// with [`Self::set_master_volume`]. With a master volume of `0` the sounds wait, suspended,
    /// for a later non-zero master volume. Returns the number of sounds that started.
    pub fn play_plans_with_master(
        &mut self,
        vfs: &WallpaperVfs,
        plans: Vec<SoundLayerPlan>,
        master_volume: f32,
    ) -> usize {
        self.started = true;
        self.set_master_volume(master_volume);
        if plans.is_empty() || self.unavailable {
            return 0;
        }
        let mut started = 0;
        for plan in plans {
            let Some(source) = self.source(vfs, &plan) else {
                continue;
            };
            let mut voice = Voice {
                layer: plan.object_name,
                layer_volume: plan.volume,
                source,
                looping: plan.mode.is_loop(),
                handle: None,
                position: 0.0,
                paused: false,
            };
            if self.master_volume > 0.0 && self.start_voice(&mut voice) {
                started += 1;
            }
            self.voices.push(voice);
        }
        self.prune();
        started
    }

    /// Whether the scene's sounds were started once, so a volume change must not start them
    /// again (one-shot sounds that finished stay finished).
    pub fn has_started(&self) -> bool {
        self.started
    }

    /// Changes the master volume in place (no restart, no re-decode). `0` closes the audio
    /// output and keeps each sound's position; a non-zero volume afterwards continues them.
    pub fn set_master_volume(&mut self, master_volume: f32) {
        self.master_volume = effective_volume(master_volume, 1.0);
        if self.master_volume <= 0.0 {
            if self.manager.is_some() {
                self.close_output();
            }
            return;
        }
        let master = self.master_volume;
        let mut voices = std::mem::take(&mut self.voices);
        for v in &mut voices {
            match &mut v.handle {
                Some(h) => h.set_volume(v.layer_volume * master),
                None if !v.paused => {
                    self.start_voice(v);
                }
                None => {}
            }
        }
        self.voices = voices;
    }

    /// Stops and releases every sound and closes the audio output.
    pub fn stop_all(&mut self) {
        self.close_output();
        self.voices.clear();
    }

    /// Drops finished sounds; closes the audio output once nothing is left playing (only paused
    /// or finished sounds). Cheap enough to call every frame.
    pub fn prune(&mut self) {
        self.voices
            .retain(|v| !v.handle.as_ref().is_some_and(VoiceHandle::is_stopped));
        self.stopping.retain(|h| !h.is_stopped());
        let audible = self.voices.iter().any(|v| {
            v.handle
                .as_ref()
                .is_some_and(|h| h.state() != PlaybackState::Paused)
        });
        if self.manager.is_some() && !audible && self.stopping.is_empty() {
            self.close_output();
        }
    }

    /// Stops and forgets the sounds of one layer. Returns `true` when it had any.
    pub fn stop_layer(&mut self, layer: &str) -> bool {
        let before = self.voices.len();
        let mut stopping = Vec::new();
        self.voices.retain_mut(|v| {
            if v.layer != layer {
                return true;
            }
            if let Some(mut h) = v.handle.take() {
                h.stop();
                stopping.push(h);
            }
            false
        });
        self.stopping.extend(stopping);
        before != self.voices.len()
    }

    /// Pauses one layer's sounds where they are.
    pub fn pause_layer(&mut self, layer: &str) {
        for v in self.voices.iter_mut().filter(|v| v.layer == layer) {
            v.paused = true;
            if let Some(h) = &mut v.handle {
                h.pause();
            }
        }
    }

    /// Resumes one layer's paused sounds. Returns `true` when the layer has a sound that now
    /// plays or continues once the output reopens (unmute / unpause).
    pub fn resume_layer(&mut self, layer: &str) -> bool {
        let mut resumed = false;
        let mut voices = std::mem::take(&mut self.voices);
        for v in voices.iter_mut().filter(|v| v.layer == layer) {
            match &mut v.handle {
                Some(h) if matches!(h.state(), PlaybackState::Paused | PlaybackState::Pausing) => {
                    h.resume();
                    resumed = true;
                }
                Some(_) => {}
                None => {
                    if self.master_volume > 0.0 {
                        self.start_voice(v);
                    }
                    resumed = true;
                }
            }
            v.paused = false;
        }
        self.voices = voices;
        resumed
    }

    /// Changes one layer's own volume (the master volume still applies).
    pub fn set_layer_volume(&mut self, layer: &str, volume: f32) {
        let volume = effective_volume(volume, 1.0);
        let master = self.master_volume;
        for v in self.voices.iter_mut().filter(|v| v.layer == layer) {
            v.layer_volume = volume;
            if let Some(h) = &mut v.handle {
                h.set_volume(volume * master);
            }
        }
    }

    /// Whether any sound of the layer is playing (not paused, stopped or finished).
    pub fn is_layer_playing(&self, layer: &str) -> bool {
        self.voices.iter().any(|v| {
            v.layer == layer
                && v.handle
                    .as_ref()
                    .is_some_and(|h| h.state() == PlaybackState::Playing)
        })
    }

    pub fn active_sound_count(&self) -> usize {
        self.voices.len()
    }

    /// The cached source for the plan's file, read and decoded on first use.
    fn source(&mut self, vfs: &WallpaperVfs, plan: &SoundLayerPlan) -> Option<SoundSource> {
        if let Some(source) = self.cache.get(&plan.path) {
            return Some(source.clone());
        }
        let bytes = match read_sound_file(vfs, &plan.path) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(
                    "Sound layer '{}': cannot read {}: {e}",
                    plan.object_name,
                    plan.path
                );
                return None;
            }
        };
        let source = match SoundSource::load(bytes) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    "Sound layer '{}': cannot decode {}: {e}",
                    plan.object_name,
                    plan.path
                );
                return None;
            }
        };
        let held: usize = self.cache.values().map(SoundSource::size).sum();
        if held + source.size() > SOUND_CACHE_MAX_BYTES {
            self.cache.clear();
        }
        self.cache.insert(plan.path.clone(), source.clone());
        Some(source)
    }

    /// Plays `voice` from its position on the output (opened if needed).
    fn start_voice(&mut self, voice: &mut Voice) -> bool {
        let volume = voice.layer_volume * self.master_volume;
        let (looping, position) = (voice.looping, voice.position);
        let Some(manager) = self.manager() else {
            return false;
        };
        let handle = match &voice.source {
            SoundSource::Decoded(data) => {
                let mut data = data.start_position(position).volume(volume);
                if looping {
                    data = data.loop_region(..);
                }
                manager
                    .play(data)
                    .map(VoiceHandle::Decoded)
                    .map_err(|e| e.to_string())
            }
            SoundSource::Streamed(bytes) => {
                match StreamingSoundData::from_cursor(Cursor::new(bytes.clone())) {
                    Ok(data) => {
                        let mut data = data.start_position(position).volume(volume);
                        if looping {
                            data = data.loop_region(..);
                        }
                        manager
                            .play(data)
                            .map(VoiceHandle::Streamed)
                            .map_err(|e| e.to_string())
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
        };
        match handle {
            Ok(h) => {
                voice.handle = Some(h);
                true
            }
            Err(e) => {
                tracing::warn!("Sound layer '{}': play failed: {e}", voice.layer);
                false
            }
        }
    }

    /// The audio output, opened on first use.
    fn manager(&mut self) -> Option<&mut AudioManager<B>> {
        if self.manager.is_none() && !self.unavailable {
            match AudioManager::<B>::new(AudioManagerSettings::default()) {
                Ok(manager) => self.manager = Some(manager),
                Err(e) => {
                    tracing::warn!("scene sounds disabled (audio output unavailable): {e:?}");
                    self.unavailable = true;
                }
            }
        }
        self.manager.as_mut()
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
        assert!(player.voices.iter().all(|v| v
            .handle
            .as_ref()
            .is_some_and(|h| h.state() == PlaybackState::Playing)));

        // Script controls act on one layer only.
        assert!(player.is_layer_playing("Ambience"));
        player.set_layer_volume("Ambience", 0.25);
        assert_eq!(player.voices[0].layer_volume, 0.25);
        assert!(!player.resume_layer("Ambience"), "nothing paused yet");
        assert!(player.stop_layer("Ambience"));
        assert!(!player.is_layer_playing("Ambience"));
        assert_eq!(player.active_sound_count(), 1);
        assert!(!player.stop_layer("Ambience"));

        fs::write(tmp.0.join("wall/sounds/bad.wav"), b"not audio").unwrap();
        let bad = SoundLayerPlan {
            object_name: "bad".into(),
            path: "sounds/bad.wav".into(),
            mode: SoundPlaybackMode::Single,
            volume: 1.0,
        };
        assert_eq!(player.play_plans(&vfs, vec![bad]), 0);

        player.stop_all();
        assert_eq!(player.active_sound_count(), 0);
    }

    fn loop_plan(path: &str) -> SoundLayerPlan {
        SoundLayerPlan {
            object_name: "Music".into(),
            path: path.into(),
            mode: SoundPlaybackMode::Loop,
            volume: 1.0,
        }
    }

    /// Runs one mock audio callback (1 s of audio at the mock's 1 Hz sample rate).
    fn tick(player: &mut SceneSoundPlayer<MockBackend>) {
        let backend = player.manager.as_mut().unwrap().backend_mut();
        backend.on_start_processing();
        let _ = backend.process();
        backend.on_start_processing();
    }

    #[test]
    fn muting_or_pausing_closes_the_output_and_continues_where_it_was() {
        let tmp = TempDir::new("suspend");
        let vfs = mount_sounds(&tmp);
        fs::write(tmp.0.join("wall/sounds/long.wav"), wav_bytes(80_000)).unwrap();
        let mut player = SceneSoundPlayer::<MockBackend>::default();

        assert_eq!(
            player.play_plans_with_master(&vfs, vec![loop_plan("sounds/long.wav")], 1.0),
            1
        );
        tick(&mut player);
        let pos = player.voices[0].handle.as_ref().unwrap().position();
        assert!(pos > 0.5, "played a while: {pos}");

        player.set_master_volume(0.0);
        assert!(player.manager.is_none(), "muted: output closed");
        assert_eq!(player.active_sound_count(), 1, "the sound is kept");
        assert!(player.voices[0].handle.is_none());
        assert!((player.voices[0].position - pos).abs() < 1e-9);
        assert!(player.has_started());

        player.set_master_volume(0.5);
        assert!(player.manager.is_some(), "unmuted: output reopened");
        assert!(player.is_layer_playing("Music"));
        tick(&mut player);
        let resumed = player.voices[0].handle.as_ref().unwrap().position();
        assert!(resumed > pos, "continued from {pos}, now {resumed}");
    }

    #[test]
    fn finished_one_shots_close_the_output_and_replays_use_the_cache() {
        let tmp = TempDir::new("prune");
        let vfs = mount_sounds(&tmp);
        let mut player = SceneSoundPlayer::<MockBackend>::default();
        let once = SoundLayerPlan {
            mode: SoundPlaybackMode::Single,
            ..loop_plan("sounds/a.wav")
        };

        assert_eq!(player.play_plans(&vfs, vec![once.clone()]), 1);
        tick(&mut player);
        tick(&mut player);
        player.prune();
        assert_eq!(player.active_sound_count(), 0, "finished sound dropped");
        assert!(
            player.manager.is_none(),
            "nothing left playing: output closed"
        );

        // A replay (script play()) needs neither the file nor a new decode.
        fs::remove_file(tmp.0.join("wall/sounds/a.wav")).unwrap();
        assert_eq!(player.play_plans(&vfs, vec![once]), 1);
        assert!(player.manager.is_some());
    }

    #[test]
    fn script_paused_sounds_stay_paused_across_mute() {
        let tmp = TempDir::new("paused");
        let vfs = mount_sounds(&tmp);
        let mut player = SceneSoundPlayer::<MockBackend>::default();
        player.play_plans(&vfs, vec![loop_plan("sounds/a.wav")]);
        player.pause_layer("Music");
        player.set_master_volume(0.0);
        player.set_master_volume(1.0);
        assert!(player.voices[0].handle.is_none(), "not restarted");
        assert!(
            player.manager.is_none(),
            "nothing to hear: output stays closed"
        );
        assert!(player.resume_layer("Music"));
        assert!(player.is_layer_playing("Music"));
    }

    #[test]
    fn long_files_are_streamed_and_short_ones_decoded() {
        // 8 kHz mono: 31 s streams, 1 s decodes.
        assert!(matches!(
            SoundSource::load(wav_bytes(8_000 * 31)),
            Ok(SoundSource::Streamed(_))
        ));
        assert!(matches!(
            SoundSource::load(wav_bytes(8_000)),
            Ok(SoundSource::Decoded(_))
        ));
        assert!(SoundSource::load(b"not audio".to_vec()).is_err());
    }

    #[test]
    fn output_opens_only_for_audible_sounds_and_closes_on_stop() {
        let tmp = TempDir::new("lazy");
        let vfs = mount_sounds(&tmp);
        let scene = parse_scene_json(SCENE).unwrap();
        let plans = |seed| {
            let mut rng = StdRng::seed_from_u64(seed);
            plan_scene_sounds(&vfs, &scene.objects, &UserPropertyMap::new(), 1.0, &mut rng)
        };
        let mut player = SceneSoundPlayer::<MockBackend>::default();

        assert_eq!(player.play_plans_with_master(&vfs, Vec::new(), 1.0), 0);
        assert!(
            player.manager.is_none(),
            "no sound layers: no output opened"
        );
        assert_eq!(player.play_plans_with_master(&vfs, plans(1), 0.0), 0);
        assert!(player.manager.is_none(), "muted: no output opened");
        assert_eq!(player.active_sound_count(), 2, "they wait for unmute");

        player.set_master_volume(0.5);
        assert!(player.manager.is_some());
        player.set_master_volume(1.0);
        assert_eq!(
            player.active_sound_count(),
            2,
            "volume changes keep the sounds"
        );

        player.stop_all();
        assert!(player.manager.is_none(), "stop closes the output");
        assert_eq!(player.active_sound_count(), 0);
    }
}
