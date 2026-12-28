//! In-process wallpaper host runtime state: the active wallpaper's 4-layer VFS (served over
//! `wpe://`), per-monitor source / compositor uniforms / pause flags / active runtime, and the
//! clean-shutdown hook.
//!
//! Commands record *what* each monitor shows here ([`ActiveRuntime`]); the desktop render thread
//! (`crate::desktop_host`, photos and scenes) and the wallpaper webview manager
//! (`crate::wallpaper_webview`, Web and Video wallpapers) read it and own the live objects
//! (`SceneRuntime` is not `Send`, so it only ever exists on the render thread).

use crate::models::{UniversalAdjustments, WallpaperSource};
use parking_lot::{Condvar, Mutex, RwLock};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use truongpaper_platform::MonitorPlaybackPolicy;
use truongpaper_renderer::{CompositorUniforms, RgbaImageData, WallpaperRuntimeKind};
use truongpaper_we_formats::WeVirtualFileSystem;

/// Runtime that plays a library wallpaper of `project_type` on this OS. Application wallpapers
/// are Windows-only; unknown types (e.g. `preset`) are rejected.
pub fn runtime_kind_for(project_type: &str) -> Result<WallpaperRuntimeKind, String> {
    match WallpaperRuntimeKind::from_project_type(project_type) {
        Some(WallpaperRuntimeKind::Application)
            if !truongpaper_platform::application_wallpapers_supported() =>
        {
            Err("Application wallpapers are Windows-only".into())
        }
        Some(kind) => Ok(kind),
        None => Err(format!(
            "Unsupported wallpaper type '{}'",
            project_type.trim()
        )),
    }
}

/// Webview-hosted wallpaper kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebviewKind {
    Web,
    Video,
}

/// What the render thread needs to load a scene wallpaper (it mounts its own VFS).
#[derive(Debug, Clone, PartialEq)]
pub struct SceneDescriptor {
    pub install_dir: PathBuf,
    pub core_assets_dir: PathBuf,
    /// `project.json` `file` (usually `scene.json`).
    pub scene_file: String,
    /// Metadata revision of scene assets, refreshed on apply (properties remain live).
    pub content_revision: u64,
    /// JSON object `{ key: value }` of every user property (project defaults + overrides).
    pub user_properties_json: String,
}

/// Detect changed/deleted/replaced assets without hashing large media files on the render
/// thread. Called on a blocking worker when applying a scene. Symlinks are not followed.
pub(crate) fn scene_content_revision(roots: &[PathBuf]) -> std::io::Result<u64> {
    use std::hash::{Hash, Hasher};
    let mut files = Vec::new();
    let mut pending = roots.to_vec();
    while let Some(path) = pending.pop() {
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if metadata.is_dir() {
            for entry in std::fs::read_dir(&path)? {
                let entry = entry?;
                // Embedded MP4 extraction creates this runtime cache during the first load.
                if entry.file_name() != ".cache" {
                    pending.push(entry.path());
                }
            }
        } else {
            files.push((path, metadata.len(), metadata.modified().ok()));
        }
    }
    files.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    files.hash(&mut hasher);
    Ok(hasher.finish())
}

/// The live runtime a monitor is showing.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ActiveRuntime {
    /// Nothing applied since launch (or an unsupported type).
    #[default]
    None,
    /// Photo API source; `path` is `None` until the first photo is assigned.
    Photo { path: Option<PathBuf> },
    /// Scene wallpaper rendered by the desktop render thread.
    Scene(SceneDescriptor),
    /// Web or Video wallpaper in the desktop webview window `label`.
    Webview {
        kind: WebviewKind,
        label: String,
        /// Still drawn below the macOS webview if its surface is unavailable.
        preview_path: Option<PathBuf>,
    },
    /// Windows Application wallpaper process.
    Application { exe_path: PathBuf },
}

impl ActiveRuntime {
    pub fn is_scene(&self) -> bool {
        matches!(self, ActiveRuntime::Scene(_))
    }

    /// Web pages and scenes consume the system-audio spectrum.
    pub fn consumes_audio(&self) -> bool {
        matches!(
            self,
            ActiveRuntime::Scene(_)
                | ActiveRuntime::Webview {
                    kind: WebviewKind::Web,
                    ..
                }
        )
    }
}

/// Changes that must reach objects owned by the render thread.
#[derive(Debug, Clone, PartialEq)]
pub enum RenderEvent {
    /// Changed user properties (`{ key: value }` JSON object) for scenes of `wallpaper_id`.
    SceneProperties {
        wallpaper_id: String,
        changed_json: String,
    },
}

#[derive(Debug, Clone)]
pub struct MonitorRuntime {
    pub source: WallpaperSource,
    /// Wallpaper whose adjustments feed `uniforms` (`None` for photo sources).
    pub wallpaper_id: Option<String>,
    pub uniforms: CompositorUniforms,
    pub user_paused: bool,
    pub policy: MonitorPlaybackPolicy,
    pub active: ActiveRuntime,
    /// Bumped every time `active` changes; the render thread reloads when it differs.
    pub generation: u64,
    /// The last generation presented by the desktop renderer.
    pub presented_generation: u64,
    /// The current load can fail before Studio is opened at login.
    pub load_error: Option<String>,
    /// Last photo discarded by Hide. A replacement can be queued before the next frame,
    /// so even a coalesced change must sever the fade from the discarded generation.
    pub last_hidden_photo: u64,
    /// Volume / mute / playback speed / audio sensitivity of the shown wallpaper.
    pub adjustments: UniversalAdjustments,
    /// `project.json` declares audio processing (drives the system-audio loopback worker).
    pub audio_reactive: bool,
    /// Per-display output volume `0..=1`; multiplies `adjustments.volume`.
    pub monitor_volume: f32,
    /// Transition length set by the playlist on this display; `None` uses the global setting.
    pub transition_secs: Option<f32>,
}

impl Default for MonitorRuntime {
    fn default() -> Self {
        Self {
            source: WallpaperSource::PhotoApi,
            wallpaper_id: None,
            uniforms: CompositorUniforms::default(),
            user_paused: false,
            policy: MonitorPlaybackPolicy::Playing,
            active: ActiveRuntime::None,
            generation: 0,
            presented_generation: 0,
            load_error: None,
            last_hidden_photo: 0,
            adjustments: UniversalAdjustments::default(),
            audio_reactive: false,
            monitor_volume: 1.0,
            transition_secs: None,
        }
    }
}

impl MonitorRuntime {
    pub fn photo_was_hidden(&self, generation: Option<u64>) -> bool {
        generation.is_some_and(|g| g > 0 && g <= self.last_hidden_photo)
    }

    /// An explicitly cleared display or one with its own OS window does not follow a span.
    /// An empty runtime created by Smart Pause before its first apply is still a follower.
    pub fn independent(&self) -> bool {
        matches!(
            self.active,
            ActiveRuntime::Webview { .. } | ActiveRuntime::Application { .. }
        ) || (self.generation != 0 && self.active == ActiveRuntime::None)
    }

    /// `adjustments` with the volume scaled by the display volume (what is actually played).
    pub fn effective_adjustments(&self) -> UniversalAdjustments {
        let mut adjustments = self.adjustments;
        adjustments.volume = (adjustments.volume * self.monitor_volume).clamp(0.0, 1.0);
        adjustments
    }

    /// Should the render loop advance frames for this monitor?
    pub fn should_render(&self) -> bool {
        !self.user_paused && !self.policy.is_paused()
    }
}

/// Per-display preferences outlive an attached display. The renderer and the bridge may
/// discover a returning display in either order, so seed the first runtime from these.
#[derive(Default)]
struct DisplayControls {
    global: bool,
    paused: HashMap<String, bool>,
    volumes: HashMap<String, f32>,
}

impl DisplayControls {
    fn paused(&self, id: &str) -> bool {
        self.paused.get(id).copied().unwrap_or(self.global)
    }

    fn volume(&self, id: &str) -> f32 {
        self.volumes.get(id).copied().unwrap_or(1.0)
    }

    fn runtime(&self, id: &str) -> MonitorRuntime {
        MonitorRuntime {
            user_paused: self.paused(id),
            monitor_volume: self.volume(id),
            ..MonitorRuntime::default()
        }
    }
}

#[derive(Default)]
struct BatteryPhoto {
    path: Option<PathBuf>,
    generation: u64,
    /// Real runtime generation covered by a successfully presented still on each display.
    covered: HashMap<String, u64>,
    failed: bool,
}

#[derive(Default)]
pub struct WallpaperHost {
    active_vfs: RwLock<Option<(String, Arc<WeVirtualFileSystem>)>>,
    /// `wpe://` VFS per wallpaper webview label (`wallpaper-<monitor>`), so each Web / Video page
    /// streams from its own wallpaper folder on mixed multi-monitor setups.
    webview_vfs: RwLock<HashMap<String, (String, Arc<WeVirtualFileSystem>)>>,
    monitors: Mutex<HashMap<String, MonitorRuntime>>,
    controls: Mutex<DisplayControls>,
    battery_photo: Mutex<BatteryPhoto>,
    /// Set by `desktop_host` once at least one desktop surface renders.
    live_renderer: AtomicBool,
    next_generation: AtomicU64,
    /// Photos decoded by `photo_rotate_next` for the render thread: `monitor -> (generation, image)`.
    pending_photos: Mutex<HashMap<String, (u64, Arc<RgbaImageData>)>>,
    render_events: Mutex<Vec<RenderEvent>>,
    shutting_down: AtomicBool,
    /// Set when the GPU setting changes: the render thread rebuilds on the new adapter.
    restart_renderer: AtomicBool,
    /// GPUs the renderer found, with the one in use (for Settings).
    gpu_adapters: Mutex<Vec<crate::gpu_select::GpuAdapterInfo>>,
    /// Bumped on every state change the render loop or the webview bridge must react to; they
    /// sleep on `wake_cv` instead of polling.
    epoch: AtomicU64,
    wake_lock: Mutex<()>,
    wake_cv: Condvar,
    /// Span mode source monitor while the renderer spans (`None` otherwise); see [`span_route`].
    span_source: Mutex<Option<String>>,
    /// Album name and camera settings of photos that were shown, by file.
    photo_captions: Mutex<HashMap<PathBuf, crate::photo_caption::PhotoCaption>>,
    /// Which parts of the photo caption each display draws.
    overlay_prefs: Mutex<crate::photo_caption::CaptionSettings>,
    /// Largest display size a photo is shown at (set by the renderer); photos are decoded
    /// straight to it instead of at full resolution.
    photo_decode_cap: Mutex<Option<(u32, u32)>>,
    #[cfg(target_os = "windows")]
    applications:
        Mutex<HashMap<String, truongpaper_platform::application::ApplicationWallpaperProcess>>,
}

/// Where a photo / scene apply for `target` must land while span mode is active: the span
/// source monitor (the only one whose runtime the renderer draws on every display). Web / Video /
/// Application wallpapers stay per display (`None` = apply to `target` as asked).
pub fn span_route(
    span_source: Option<&str>,
    target: &str,
    target_is_native: bool,
    incoming_is_gpu: bool,
) -> Option<String> {
    let source = span_source?;
    (source != target && incoming_is_gpu && !target_is_native).then(|| source.to_string())
}

/// Physical virtual-screen rect an Application wallpaper window covers on `monitor`.
#[cfg(target_os = "windows")]
pub fn application_rect(
    monitor: &crate::commands::monitor::LiveMonitor,
) -> truongpaper_platform::application::MonitorRect {
    truongpaper_platform::application::MonitorRect {
        x: monitor.x,
        y: monitor.y,
        width: monitor.width as i32,
        height: monitor.height as i32,
    }
}

impl WallpaperHost {
    /// Marks a state change: wakes the render loop and the webview bridge.
    fn bump(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        // Taking the lock orders the increment before a waiter's re-check (no lost wake-up).
        drop(self.wake_lock.lock());
        self.wake_cv.notify_all();
    }

    /// Current change counter; pass it to [`Self::wait_for_change`].
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Blocks until the change counter differs from `seen`, shutdown, or `timeout`. Returns the
    /// current counter.
    pub fn wait_for_change(&self, seen: u64, timeout: Duration) -> u64 {
        let mut guard = self.wake_lock.lock();
        if self.epoch() == seen && !self.is_shutting_down() {
            let _ = self.wake_cv.wait_for(&mut guard, timeout);
        }
        self.epoch()
    }

    /// Remembers the caption of a photo file (drawn while that photo is on screen).
    pub fn set_photo_caption(&self, path: PathBuf, caption: crate::photo_caption::PhotoCaption) {
        {
            let mut captions = self.photo_captions.lock();
            if captions.get(&path) == Some(&caption) {
                return;
            }
            // Only photos on screen matter; drop old entries instead of growing forever.
            if captions.len() >= 64 {
                captions.clear();
            }
            captions.insert(path, caption);
        }
        self.bump();
    }

    pub fn photo_caption(&self, path: &Path) -> Option<crate::photo_caption::PhotoCaption> {
        self.photo_captions.lock().get(path).cloned()
    }

    /// Replaces album names made from a slug once the real titles are known.
    pub fn refresh_album_titles(&self, title: impl Fn(&str) -> Option<String>) {
        let changed = {
            let mut captions = self.photo_captions.lock();
            let mut changed = false;
            for caption in captions.values_mut() {
                if let Some(t) = title(&caption.album_slug) {
                    if caption.album.as_deref() != Some(t.as_str()) {
                        caption.album = Some(t);
                        changed = true;
                    }
                }
            }
            changed
        };
        if changed {
            self.bump();
        }
    }

    pub fn set_photo_decode_cap(&self, cap: (u32, u32)) {
        *self.photo_decode_cap.lock() = Some(cap);
    }

    pub fn photo_decode_cap(&self) -> Option<(u32, u32)> {
        *self.photo_decode_cap.lock()
    }

    pub fn set_overlay_prefs(&self, prefs: crate::photo_caption::CaptionSettings) {
        *self.overlay_prefs.lock() = prefs;
        self.bump();
    }

    pub fn overlay_prefs(&self) -> crate::photo_caption::CaptionSettings {
        self.overlay_prefs.lock().clone()
    }

    /// Test setup and an explicit span selection.
    #[cfg(test)]
    pub fn set_span_source(&self, source: Option<String>) {
        *self.span_source.lock() = source;
    }

    pub fn span_source_id(&self) -> Option<String> {
        self.span_source.lock().clone()
    }

    /// Keep the last explicit source while it participates. A stale renderer snapshot
    /// must not undo an assignment that just moved the span to another display.
    pub fn sync_span_source(&self, previous: Option<&str>, source: Option<&str>) {
        if previous == source {
            return;
        }
        let mut current = self.span_source.lock();
        if current.as_deref() == previous {
            *current = source.map(str::to_owned);
            drop(current);
            self.bump();
        }
    }

    /// The monitor an apply for `target` should be recorded on (see [`span_route`]).
    pub fn route_apply(&self, target: &str, incoming_is_gpu: bool) -> String {
        let source = self.span_source_id();
        let monitors = self.monitors.lock();
        let native = monitors
            .get(target)
            .is_some_and(MonitorRuntime::independent)
            || source
                .as_ref()
                .and_then(|id| monitors.get(id))
                .is_some_and(MonitorRuntime::independent);
        span_route(source.as_deref(), target, native, incoming_is_gpu)
            .unwrap_or_else(|| target.to_string())
    }

    /// Keep the failure until this runtime is replaced. A late decoder result must never
    /// put an error card on a different wallpaper, or on a newer retry of the same one.
    pub fn note_load_error(
        &self,
        monitor_id: &str,
        generation: u64,
        wallpaper_id: Option<&str>,
        message: &str,
    ) -> bool {
        let mut monitors = self.monitors.lock();
        let Some(rt) = monitors.get_mut(monitor_id) else {
            return false;
        };
        if rt.generation != generation || rt.wallpaper_id.as_deref() != wallpaper_id {
            return false;
        }
        rt.load_error = Some(message.to_owned());
        true
    }

    /// A saved wallpaper can fail before its first frame (a missing video, for example).
    /// Keep the failed assignment for Retry only if there is no running wallpaper to protect.
    pub fn note_restore_error(&self, monitor_id: &str, wallpaper_id: &str, message: &str) -> bool {
        let mut monitors = self.monitors.lock();
        let rt = monitors
            .entry(monitor_id.to_owned())
            .or_insert_with(|| self.controls.lock().runtime(monitor_id));
        if rt.generation != 0 {
            return false;
        }
        let changed = rt.wallpaper_id.as_deref() != Some(wallpaper_id)
            || rt.load_error.as_deref() != Some(message);
        rt.source = WallpaperSource::Workshop {
            wallpaper_id: wallpaper_id.to_owned(),
        };
        rt.wallpaper_id = Some(wallpaper_id.to_owned());
        rt.load_error = Some(message.to_owned());
        changed
    }

    /// A fallback or a shared frame retires the old player but doesn't fix a load error.
    pub fn note_presented(&self, monitor_id: &str, generation: u64) -> bool {
        self.record_presentation(monitor_id, generation, false)
    }

    /// A successful first frame can also be a recovery after a display or renderer rebuild.
    pub fn note_loaded(&self, monitor_id: &str, generation: u64) -> bool {
        self.record_presentation(monitor_id, generation, true)
    }

    fn record_presentation(&self, monitor_id: &str, generation: u64, loaded: bool) -> bool {
        let first = self
            .monitors
            .lock()
            .get_mut(monitor_id)
            .is_some_and(|runtime| {
                if runtime.generation != generation {
                    return false;
                }
                let recovered = loaded && runtime.load_error.take().is_some();
                let first = runtime.presented_generation != generation;
                runtime.presented_generation = generation;
                first || recovered
            });
        if first {
            // The webview bridge keeps the old Web/Video window over the desktop until the new
            // photo or scene is on screen. Without this wake it only re-checked on the next
            // unrelated change, so the old wallpaper could stay visible indefinitely.
            self.bump();
        }
        first
    }

    /// Wakes the render loop and the webview bridge (e.g. a background decode finished or a
    /// wallpaper page finished loading).
    pub fn wake(&self) {
        self.bump();
    }
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the desktop render thread created at least one surface (and a GPU device).
    pub fn live_renderer_attached(&self) -> bool {
        self.live_renderer.load(Ordering::Acquire)
    }

    pub fn set_live_renderer_attached(&self, attached: bool) {
        self.live_renderer.store(attached, Ordering::Release);
    }

    /// Asks the render thread to rebuild on the adapter the GPU setting now picks.
    pub fn request_renderer_restart(&self) {
        self.restart_renderer.store(true, Ordering::Release);
        self.bump();
    }

    /// `true` once after [`Self::request_renderer_restart`].
    pub fn take_renderer_restart(&self) -> bool {
        self.restart_renderer.swap(false, Ordering::AcqRel)
    }

    pub fn set_gpu_adapters(&self, adapters: Vec<crate::gpu_select::GpuAdapterInfo>) {
        *self.gpu_adapters.lock() = adapters;
    }

    pub fn gpu_adapters(&self) -> Vec<crate::gpu_select::GpuAdapterInfo> {
        self.gpu_adapters.lock().clone()
    }

    /// `true` after [`Self::shutdown`]: the render thread and webview manager exit.
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Records the runtime `monitor_id` now shows (bumping its generation) and returns the
    /// previous one. Any pending decoded photo and (Windows) application process of the
    /// monitor are dropped.
    pub fn set_runtime(
        &self,
        monitor_id: &str,
        active: ActiveRuntime,
        adjustments: UniversalAdjustments,
        audio_reactive: bool,
    ) -> ActiveRuntime {
        self.replace_runtime(monitor_id, active, adjustments, audio_reactive, None)
            .0
    }

    /// Shows the photo at `path` on `monitor_id`; `decoded` hands an already decoded image to
    /// the render thread (it decodes `path` itself otherwise). Returns the new generation.
    pub fn set_photo(
        &self,
        monitor_id: &str,
        path: PathBuf,
        decoded: Option<Arc<RgbaImageData>>,
    ) -> u64 {
        self.replace_runtime(
            monitor_id,
            ActiveRuntime::Photo { path: Some(path) },
            UniversalAdjustments::default(),
            false,
            decoded,
        )
        .1
    }

    fn replace_runtime(
        &self,
        monitor_id: &str,
        active: ActiveRuntime,
        adjustments: UniversalAdjustments,
        audio_reactive: bool,
        decoded: Option<Arc<RgbaImageData>>,
    ) -> (ActiveRuntime, u64) {
        let generation = self.next_generation.fetch_add(1, Ordering::AcqRel) + 1;
        {
            // The image is stored before the new generation becomes visible to the render thread.
            let mut pending = self.pending_photos.lock();
            pending.remove(monitor_id);
            if let Some(img) = decoded {
                pending.insert(monitor_id.to_string(), (generation, img));
            }
        }
        #[cfg(target_os = "windows")]
        {
            // Stopped outside the lock: `stop` waits (bounded) for the process to exit.
            let old = self.applications.lock().remove(monitor_id);
            if let Some(mut process) = old {
                process.stop();
            }
        }
        let mut monitors = self.monitors.lock();
        let rt = monitors
            .entry(monitor_id.to_string())
            .or_insert_with(|| self.controls.lock().runtime(monitor_id));
        // A web/video/program or a display explicitly showing the system background was
        // independent of the span. Its first GPU frame must be drawn on this display too.
        if rt.independent()
            && matches!(
                active,
                ActiveRuntime::Photo { .. } | ActiveRuntime::Scene(_)
            )
        {
            let mut source = self.span_source.lock();
            if source.is_some() {
                *source = Some(monitor_id.to_owned());
            }
        }
        rt.generation = generation;
        rt.load_error = None;
        rt.adjustments = adjustments;
        rt.audio_reactive = audio_reactive;
        let previous = std::mem::replace(&mut rt.active, active);
        if let ActiveRuntime::Webview { label, .. } = &previous {
            let same_window =
                matches!(&rt.active, ActiveRuntime::Webview { label: l, .. } if l == label);
            if !same_window {
                self.webview_vfs.write().remove(label);
            }
        }
        drop(monitors);
        self.bump();
        (previous, generation)
    }

    /// Marks `monitor_id` as a Photo API monitor without dropping the photo it already shows.
    pub fn ensure_photo_runtime(&self, monitor_id: &str) {
        let already = self
            .monitors
            .lock()
            .get(monitor_id)
            .is_some_and(|rt| matches!(rt.active, ActiveRuntime::Photo { .. }));
        if !already {
            self.set_runtime(
                monitor_id,
                ActiveRuntime::Photo { path: None },
                UniversalAdjustments::default(),
                false,
            );
        }
    }

    /// Takes the decoded photo stored for `generation` without consuming a newer pending photo.
    pub fn take_pending_photo(
        &self,
        monitor_id: &str,
        generation: u64,
    ) -> Option<Arc<RgbaImageData>> {
        let mut pending = self.pending_photos.lock();
        if pending
            .get(monitor_id)
            .is_some_and(|(g, _)| *g == generation)
        {
            return pending.remove(monitor_id).map(|(_, img)| img);
        }
        None
    }

    /// Clones every monitor's runtime state (render loop / webview manager tick).
    pub fn monitors_snapshot(&self) -> Vec<(String, MonitorRuntime)> {
        let mut out: Vec<(String, MonitorRuntime)> = self
            .monitors
            .lock()
            .iter()
            .map(|(id, rt)| (id.clone(), rt.clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Preserve the path in the host for the replacement command's race check. The renderer
    /// hides that generation immediately, including an image still decoding in the worker.
    pub fn invalidate_photo(&self, path: &Path) {
        for rt in self.monitors.lock().values_mut() {
            if matches!(&rt.active, ActiveRuntime::Photo { path: Some(p) } if p == path) {
                rt.last_hidden_photo = rt.generation;
            }
        }
        let mut photo = self.battery_photo.lock();
        if photo.path.as_deref() == Some(path) {
            *photo = BatteryPhoto::default();
        }
        drop(photo);
        self.bump();
    }

    /// A temporary still never changes a user's source, assignment, settings or open webview.
    /// Distinct generations keep a late decode from covering a newer wallpaper.
    pub fn set_battery_photo(&self, path: Option<PathBuf>) {
        let mut photo = self.battery_photo.lock();
        if photo.path == path {
            return;
        }
        *photo = BatteryPhoto {
            path,
            generation: self.next_generation.fetch_add(1, Ordering::AcqRel) + 1,
            ..BatteryPhoto::default()
        };
        drop(photo);
        self.bump();
    }

    /// Overlay only the renderer's copy. The webview bridge still sees the original player.
    pub fn substitute_battery_photo(&self, runtime: &mut MonitorRuntime) -> bool {
        if runtime.policy != MonitorPlaybackPolicy::PausedBattery
            || !matches!(
                runtime.active,
                ActiveRuntime::Webview { .. } | ActiveRuntime::Scene(_)
            )
        {
            return false;
        }
        let photo = self.battery_photo.lock();
        let Some(path) = photo.path.as_ref().filter(|_| !photo.failed) else {
            return false;
        };
        runtime.active = ActiveRuntime::Photo {
            path: Some(path.clone()),
        };
        runtime.wallpaper_id = None;
        runtime.generation = photo.generation;
        runtime.presented_generation = 0;
        runtime.uniforms = CompositorUniforms::default();
        runtime.adjustments = UniversalAdjustments::default();
        true
    }

    pub fn battery_photo_presented(&self, id: &str, generation: u64, original: u64) {
        let mut photo = self.battery_photo.lock();
        if photo.generation == generation
            && photo.covered.insert(id.to_owned(), original) != Some(original)
        {
            drop(photo);
            self.bump();
        }
    }

    pub fn battery_photo_failed(&self, generation: u64) {
        let mut photo = self.battery_photo.lock();
        if photo.generation == generation && !photo.failed {
            photo.failed = true;
            photo.covered.clear();
            drop(photo);
            self.bump();
        }
    }

    pub fn battery_photo_visible(&self, id: &str, rt: &MonitorRuntime) -> bool {
        rt.policy == MonitorPlaybackPolicy::PausedBattery
            && self.battery_photo.lock().covered.get(id) == Some(&rt.generation)
    }

    /// Drops runtime state (and pending photos) of monitors not in `connected`, so an unplugged
    /// display no longer counts towards `audio_demand` or other aggregate queries.
    pub fn retain_monitors(&self, connected: &[String]) {
        self.monitors.lock().retain(|id, _| connected.contains(id));
        self.battery_photo
            .lock()
            .covered
            .retain(|id, _| connected.contains(id));
        #[cfg(target_os = "windows")]
        {
            // An unplugged display's Application wallpaper would keep running unseen (or sit
            // over another display): stop it, off this thread (`stop` waits for the exit).
            let gone: Vec<_> = {
                let mut apps = self.applications.lock();
                let ids: Vec<String> = apps
                    .keys()
                    .filter(|id| !connected.contains(id))
                    .cloned()
                    .collect();
                ids.into_iter().filter_map(|id| apps.remove(&id)).collect()
            };
            if !gone.is_empty() {
                let _ = std::thread::Builder::new()
                    .name("truongpaper-app-stop".into())
                    .spawn(move || {
                        for mut process in gone {
                            process.stop();
                        }
                    });
            }
        }
        self.pending_photos
            .lock()
            .retain(|id, _| connected.contains(id));
        self.bump();
    }

    /// Monitors currently showing `wallpaper_id`.
    pub fn monitors_showing(&self, wallpaper_id: &str) -> Vec<(String, MonitorRuntime)> {
        self.monitors_snapshot()
            .into_iter()
            .filter(|(_, rt)| rt.wallpaper_id.as_deref() == Some(wallpaper_id))
            .collect()
    }

    /// A Creator project can gain or lose its last reactive layer while it is playing.
    pub fn update_audio_demand(&self, wallpaper_id: &str, reactive: bool) {
        let mut changed = false;
        for rt in self.monitors.lock().values_mut() {
            if rt.wallpaper_id.as_deref() == Some(wallpaper_id) && rt.audio_reactive != reactive {
                rt.audio_reactive = reactive;
                changed = true;
            }
        }
        if changed {
            self.bump();
        }
    }

    /// Updates adjustments and compositor uniforms on every monitor showing `wallpaper_id`.
    pub fn update_adjustments_for_wallpaper(
        &self,
        wallpaper_id: &str,
        adjustments: UniversalAdjustments,
        uniforms: CompositorUniforms,
    ) {
        for rt in self.monitors.lock().values_mut() {
            if rt.wallpaper_id.as_deref() == Some(wallpaper_id) {
                rt.adjustments = adjustments;
                rt.uniforms = uniforms;
            }
        }
        self.bump();
    }

    /// Whether any playing monitor shows an audio-reactive scene or Web wallpaper, and the
    /// audio sensitivity of the first such monitor.
    pub fn audio_demand(&self) -> Option<f32> {
        let monitors = self.monitors_snapshot();
        let source = self.span_source_id();
        let span_playing = monitors
            .iter()
            .any(|(_, rt)| !rt.independent() && rt.should_render());
        monitors
            .iter()
            .find(|(id, rt)| {
                let playing = if source.is_some() && !rt.independent() {
                    source.as_ref() == Some(id) && span_playing
                } else {
                    rt.should_render()
                };
                playing && rt.audio_reactive && rt.active.consumes_audio()
            })
            .map(|(_, rt)| rt.adjustments.audio_sensitivity)
    }

    /// Queues an event for the render thread (dropped when no renderer is attached).
    pub fn push_render_event(&self, event: RenderEvent) {
        if self.live_renderer_attached() {
            let mut events = self.render_events.lock();
            // Bounded: a stalled render thread must not grow memory without limit.
            if events.len() >= 256 {
                events.remove(0);
            }
            events.push(event);
            drop(events);
            self.bump();
        }
    }

    pub fn drain_render_events(&self) -> Vec<RenderEvent> {
        std::mem::take(&mut *self.render_events.lock())
    }

    /// Merges changed user properties into the scene descriptors of monitors showing
    /// `wallpaper_id`, so a reload (e.g. after a display change) keeps them. The generation is
    /// not bumped: the live scene gets the change through [`RenderEvent::SceneProperties`].
    pub fn merge_scene_properties(
        &self,
        wallpaper_id: &str,
        changed: &serde_json::Map<String, serde_json::Value>,
    ) {
        for rt in self.monitors.lock().values_mut() {
            if rt.wallpaper_id.as_deref() != Some(wallpaper_id) {
                continue;
            }
            if let ActiveRuntime::Scene(desc) = &mut rt.active {
                let mut props: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_str(&desc.user_properties_json).unwrap_or_default();
                for (k, v) in changed {
                    if v.is_null() || v.get("value").is_some_and(serde_json::Value::is_null) {
                        props.remove(k);
                    } else {
                        props.insert(k.clone(), v.clone());
                    }
                }
                desc.user_properties_json = serde_json::Value::Object(props).to_string();
            }
        }
    }

    /// Keeps the running Application wallpaper process of `monitor_id` (killed when the monitor
    /// switches runtime or on shutdown).
    #[cfg(target_os = "windows")]
    pub fn set_application_process(
        &self,
        monitor_id: &str,
        process: truongpaper_platform::application::ApplicationWallpaperProcess,
    ) {
        let old = self
            .applications
            .lock()
            .insert(monitor_id.to_string(), process);
        if let Some(mut old) = old {
            old.stop();
        }
        // The webview bridge applies the current pause state to the new process.
        self.bump();
    }

    /// Re-attaches every Application wallpaper window behind the desktop icons (Explorer
    /// restart, display change), following its monitor's current rect. Windows of monitors not
    /// in `live` keep their last rect.
    #[cfg(target_os = "windows")]
    pub fn reattach_applications(&self, live: &[crate::commands::monitor::LiveMonitor]) {
        for (id, process) in self.applications.lock().iter() {
            let rect = live.iter().find(|m| &m.id == id).map(application_rect);
            process.reattach(rect);
        }
    }

    /// Puts Application wallpaper windows that Explorer moved or dropped back on their display.
    #[cfg(target_os = "windows")]
    pub fn keep_applications_in_place(&self) {
        for process in self.applications.lock().values() {
            process.keep_in_place();
        }
    }

    /// Suspends the processes of Application wallpapers whose monitor is not `playing`
    /// (user pause, Smart Pause, display asleep) and resumes the others.
    #[cfg(target_os = "windows")]
    pub fn sync_application_suspension(&self, playing: impl Fn(&str) -> bool) {
        // `playing` reads the monitor map: evaluate it before taking the applications lock.
        let ids: Vec<String> = self.applications.lock().keys().cloned().collect();
        let wanted: Vec<(String, bool)> = ids
            .into_iter()
            .map(|id| {
                let suspend = !playing(&id);
                (id, suspend)
            })
            .collect();
        let applications = self.applications.lock();
        for (id, suspend) in wanted {
            if let Some(process) = applications.get(&id) {
                process.set_suspended(suspend);
            }
        }
    }

    pub fn set_active_vfs(&self, wallpaper_id: &str, vfs: Arc<WeVirtualFileSystem>) {
        *self.active_vfs.write() = Some((wallpaper_id.to_string(), vfs));
    }

    /// Mounts `vfs` (of `wallpaper_id`) for the wallpaper webview `label`. Dropped when the
    /// monitor of that window switches to another runtime, on unmount and on shutdown.
    pub fn set_webview_vfs(&self, label: &str, wallpaper_id: &str, vfs: Arc<WeVirtualFileSystem>) {
        self.webview_vfs
            .write()
            .insert(label.to_string(), (wallpaper_id.to_string(), vfs));
    }

    pub fn remove_webview_vfs(&self, label: &str) {
        self.webview_vfs.write().remove(label);
    }

    /// Keep the id and directory from the same mount when choosing an entry page.
    pub(crate) fn webview_mount(&self, label: &str) -> Option<(String, Arc<WeVirtualFileSystem>)> {
        self.webview_vfs.read().get(label).cloned()
    }

    /// Wallpaper windows only read their own mount. Studio windows can use the active mount.
    pub fn vfs_for_webview(&self, label: &str) -> Option<Arc<WeVirtualFileSystem>> {
        self.webview_vfs
            .read()
            .get(label)
            .map(|(_, v)| Arc::clone(v))
            // A stale/deleted wallpaper window must never inherit another wallpaper's files.
            .or_else(|| {
                (!label.starts_with("wallpaper-"))
                    .then(|| self.active_vfs())
                    .flatten()
            })
    }

    pub fn active_vfs(&self) -> Option<Arc<WeVirtualFileSystem>> {
        self.active_vfs.read().as_ref().map(|(_, v)| Arc::clone(v))
    }

    pub fn active_wallpaper_id(&self) -> Option<String> {
        self.active_vfs.read().as_ref().map(|(id, _)| id.clone())
    }

    /// Unmounts every VFS (active and per-webview) that belongs to `wallpaper_id`.
    pub fn unmount_if(&self, wallpaper_id: &str) {
        self.webview_vfs
            .write()
            .retain(|_, (id, _)| id != wallpaper_id);
        let mut guard = self.active_vfs.write();
        if guard.as_ref().is_some_and(|(id, _)| id == wallpaper_id) {
            *guard = None;
        }
    }

    pub fn set_source(
        &self,
        monitor_id: &str,
        source: WallpaperSource,
        wallpaper_id: Option<String>,
        uniforms: CompositorUniforms,
    ) {
        {
            let mut monitors = self.monitors.lock();
            let rt = monitors
                .entry(monitor_id.to_string())
                .or_insert_with(|| self.controls.lock().runtime(monitor_id));
            rt.source = source;
            if rt.wallpaper_id != wallpaper_id {
                rt.load_error = None;
            }
            rt.wallpaper_id = wallpaper_id;
            rt.uniforms = uniforms;
        }
        self.bump();
    }

    /// Settings changes affect already-visible photos as well as the next source apply.
    pub fn update_photo_defaults(
        &self,
        fit: crate::models::IpcFitMode,
        transition: crate::models::IpcTransitionType,
    ) {
        for rt in self.monitors.lock().values_mut() {
            if matches!(rt.active, ActiveRuntime::Photo { .. }) {
                rt.adjustments.fit_mode = fit;
                rt.uniforms = rt.adjustments.compositor_uniforms(transition);
            }
        }
        self.bump();
    }

    /// Updates compositor uniforms on every monitor currently showing `wallpaper_id`.
    pub fn update_uniforms_for_wallpaper(&self, wallpaper_id: &str, uniforms: CompositorUniforms) {
        for rt in self.monitors.lock().values_mut() {
            if rt.wallpaper_id.as_deref() == Some(wallpaper_id) {
                rt.uniforms = uniforms;
            }
        }
        self.bump();
    }

    /// `monitor_id = None` pauses/resumes every monitor (and future ones).
    pub fn set_user_paused(&self, monitor_id: Option<&str>, paused: bool) {
        {
            let mut monitors = self.monitors.lock();
            let mut controls = self.controls.lock();
            match monitor_id {
                Some(id) => {
                    controls.paused.insert(id.to_string(), paused);
                    monitors
                        .entry(id.to_string())
                        .or_insert_with(|| controls.runtime(id))
                        .user_paused = paused;
                }
                None => {
                    controls.global = paused;
                    controls.paused.clear();
                    for rt in monitors.values_mut() {
                        rt.user_paused = paused;
                    }
                }
            }
        }
        self.bump();
    }

    /// Sets the per-display volume (`0..=1`, callers validate).
    pub fn set_monitor_volume(&self, monitor_id: &str, volume: f32) {
        {
            let mut monitors = self.monitors.lock();
            let mut controls = self.controls.lock();
            controls.volumes.insert(monitor_id.to_string(), volume);
            monitors
                .entry(monitor_id.to_string())
                .or_insert_with(|| controls.runtime(monitor_id))
                .monitor_volume = volume;
        }
        self.bump();
    }

    /// The playlist on `monitor_id` sets its own transition length (`None`: global setting).
    pub fn set_transition_secs(&self, monitor_id: &str, secs: Option<f32>) {
        if let Some(rt) = self.monitors.lock().get_mut(monitor_id) {
            rt.transition_secs = secs;
        }
        self.bump();
    }

    pub fn monitor_volume(&self, monitor_id: &str) -> f32 {
        self.controls.lock().volume(monitor_id)
    }

    /// Adjustments to play on every monitor showing a Web / Video wallpaper: the same wallpaper
    /// on several displays is heard once (see [`crate::desktop_host::sound_owners`]); the other
    /// copies are muted. The owner's volume is scaled by its display volume.
    pub fn webview_audio_adjustments(
        &self,
        playing: impl Fn(&str) -> bool,
    ) -> HashMap<String, UniversalAdjustments> {
        let snapshot: Vec<(String, MonitorRuntime)> = self
            .monitors_snapshot()
            .into_iter()
            .filter(|(_, rt)| matches!(rt.active, ActiveRuntime::Webview { .. }))
            .collect();
        let keys: Vec<Option<(String, bool)>> = snapshot
            .iter()
            .map(|(id, rt)| {
                let ActiveRuntime::Webview { kind, .. } = &rt.active else {
                    return None;
                };
                let key = match &rt.wallpaper_id {
                    Some(wallpaper) => format!("{kind:?}|{wallpaper}"),
                    None => format!("{kind:?}#{id}"),
                };
                Some((key, playing(id)))
            })
            .collect();
        let owners = crate::desktop_host::sound_owners(&keys);
        snapshot
            .into_iter()
            .zip(owners)
            .map(|((id, rt), owner)| {
                let mut adjustments = rt.effective_adjustments();
                adjustments.muted |= !owner;
                (id, adjustments)
            })
            .collect()
    }

    pub fn set_policy(&self, monitor_id: &str, policy: MonitorPlaybackPolicy) {
        // A display seen for the first time here must still honor "pause all".
        self.monitors
            .lock()
            .entry(monitor_id.to_string())
            .or_insert_with(|| self.controls.lock().runtime(monitor_id))
            .policy = policy;
        if policy != MonitorPlaybackPolicy::PausedBattery {
            self.battery_photo.lock().covered.remove(monitor_id);
        }
        self.bump();
    }

    pub fn monitor(&self, monitor_id: &str) -> Option<MonitorRuntime> {
        self.monitors.lock().get(monitor_id).cloned()
    }

    pub fn monitor_policy(&self, monitor_id: &str) -> MonitorPlaybackPolicy {
        self.monitors
            .lock()
            .get(monitor_id)
            .map_or(MonitorPlaybackPolicy::Playing, |rt| rt.policy)
    }

    pub fn user_paused(&self, monitor_id: &str) -> bool {
        self.controls.lock().paused(monitor_id)
    }

    /// [`MonitorRuntime::should_render`] for `monitor_id`; a monitor without runtime state yet
    /// (nothing applied since launch) follows the global pause flag.
    pub fn monitor_should_render(&self, monitor_id: &str) -> bool {
        match self.monitors.lock().get(monitor_id) {
            Some(rt) => rt.should_render(),
            None => !self.controls.lock().paused(monitor_id),
        }
    }

    /// Drops every mounted VFS and per-monitor runtime, kills Application wallpaper processes
    /// and tells the render thread / webview manager to stop (update relaunch / app exit).
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.bump();
        *self.active_vfs.write() = None;
        self.webview_vfs.write().clear();
        self.monitors.lock().clear();
        self.pending_photos.lock().clear();
        self.render_events.lock().clear();
        #[cfg(target_os = "windows")]
        {
            let processes: Vec<_> = self.applications.lock().drain().collect();
            for (_, mut process) in processes {
                process.stop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photo_fit_and_transition_settings_update_live_without_replacing_the_image() {
        use crate::models::{IpcFitMode, IpcTransitionType};
        let host = WallpaperHost::new();
        host.set_photo("A", PathBuf::from("/photo.jpg"), None);
        host.set_runtime("B", scene(), UniversalAdjustments::default(), false);
        let scene_before = host.monitor("B").unwrap();
        let photo_before = host.monitor("A").unwrap();
        host.update_photo_defaults(IpcFitMode::Fill, IpcTransitionType::Crossfade);
        let photo = host.monitor("A").unwrap();
        assert_eq!(photo.generation, photo_before.generation);
        assert_eq!(photo.active, photo_before.active);
        assert_eq!(
            photo.uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32
        );
        assert_eq!(
            host.monitor("B").unwrap().uniforms.to_fit_mode,
            scene_before.uniforms.to_fit_mode
        );
        host.update_photo_defaults(IpcFitMode::Stretch, IpcTransitionType::BlurDissolve);
        assert_eq!(
            host.monitor("A").unwrap().uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Stretch as u32
        );
    }

    #[test]
    fn scene_revision_detects_asset_updates_and_ignores_extraction_cache() {
        let dir = std::env::temp_dir().join(format!("truongpaper-revision-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("scene.json"), b"{}").unwrap();
        let revision = || scene_content_revision(std::slice::from_ref(&dir)).unwrap();
        let initial = revision();
        assert_eq!(initial, revision());
        std::fs::create_dir_all(dir.join(".cache")).unwrap();
        std::fs::write(dir.join(".cache/clip.mp4"), b"extracted video").unwrap();
        assert_eq!(initial, revision());
        std::fs::write(dir.join("scene.json"), b"{\"changed\":true}").unwrap();
        assert_ne!(initial, revision());
        let updated = revision();
        std::fs::write(dir.join("texture.tex"), b"image").unwrap();
        assert_ne!(updated, revision());
        std::fs::remove_file(dir.join("texture.tex")).unwrap();
        assert_eq!(updated, revision());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn background_restore_failure_is_retryable_without_displacing_a_working_runtime() {
        let host = WallpaperHost::new();
        assert!(host.note_restore_error("A", "clip", "Missing file"));
        assert!(!host.note_restore_error("A", "clip", "Missing file"));
        let rt = host.monitor("A").unwrap();
        assert_eq!(rt.wallpaper_id.as_deref(), Some("clip"));
        assert_eq!(rt.load_error.as_deref(), Some("Missing file"));
        assert_eq!(rt.generation, 0);
        host.set_runtime("A", scene(), Default::default(), false);
        assert!(!host.note_restore_error("A", "older", "Old failure"));
        assert!(host.monitor("A").unwrap().load_error.is_none());
    }

    #[test]
    fn opening_studio_reads_the_live_policy_and_only_the_current_load_failure() {
        let host = WallpaperHost::new();
        host.set_policy("A", MonitorPlaybackPolicy::PausedBattery);
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        let failed = host.monitor("A").unwrap().generation;
        assert!(host.note_load_error("A", failed, None, "Scene failed"));
        assert_eq!(
            host.monitor("A").unwrap().load_error.as_deref(),
            Some("Scene failed")
        );
        assert_eq!(
            host.monitor_policy("A"),
            MonitorPlaybackPolicy::PausedBattery
        );
        assert_eq!(host.monitor_policy("B"), MonitorPlaybackPolicy::Playing);

        // A failed surface retires the old player. A later real frame of the same
        // assignment (e.g. on leaving Span) must still clear the warning exactly once.
        assert!(host.note_presented("A", failed));
        assert!(host.monitor("A").unwrap().load_error.is_some());
        assert!(host.note_loaded("A", failed));
        assert!(!host.note_loaded("A", failed));
        assert!(host.monitor("A").unwrap().load_error.is_none());
        assert!(host.note_load_error("A", failed, None, "Another failure"));
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        let retry = host.monitor("A").unwrap().generation;
        assert_ne!(retry, failed);
        assert!(!host.note_load_error("A", failed, None, "Late error"));
        assert!(!host.note_load_error("A", retry, Some("other"), "Wrong wallpaper"));
        assert!(host.monitor("A").unwrap().load_error.is_none());
    }

    #[test]
    fn pause_flags_and_policy_combine() {
        let host = WallpaperHost::new();
        host.set_source(
            "A",
            WallpaperSource::PhotoApi,
            None,
            CompositorUniforms::default(),
        );
        assert!(host.monitor("A").unwrap().should_render());
        host.set_user_paused(None, true);
        assert!(!host.monitor("A").unwrap().should_render());
        // Monitors that appear after a global pause start paused too.
        host.set_source(
            "B",
            WallpaperSource::PhotoApi,
            None,
            CompositorUniforms::default(),
        );
        assert!(host.monitor("B").unwrap().user_paused);
        // So do displays first reported by Smart Pause.
        host.set_policy("C", MonitorPlaybackPolicy::Playing);
        assert!(!host.monitor("C").unwrap().should_render());
        host.set_user_paused(Some("A"), false);
        assert!(host.monitor("A").unwrap().should_render());
        host.set_policy("A", MonitorPlaybackPolicy::PausedFullscreen);
        assert!(!host.monitor("A").unwrap().should_render());
        assert!(!host.monitor_should_render("A"));
        assert!(
            !host.monitor_should_render("unknown"),
            "global pause applies"
        );
        host.set_user_paused(None, false);
        assert!(host.monitor_should_render("unknown"));
        assert!(host.monitor_should_render("B"));
    }

    #[test]
    fn uniforms_follow_wallpaper_and_shutdown_clears() {
        let host = WallpaperHost::new();
        let ws = WallpaperSource::Workshop {
            wallpaper_id: "workshop:1".into(),
        };
        host.set_source(
            "A",
            ws,
            Some("workshop:1".into()),
            CompositorUniforms::default(),
        );
        let u = CompositorUniforms {
            zoom: 1.7,
            ..Default::default()
        };
        host.update_uniforms_for_wallpaper("workshop:1", u);
        assert_eq!(host.monitor("A").unwrap().uniforms.zoom, 1.7);
        host.update_uniforms_for_wallpaper("workshop:2", CompositorUniforms::default());
        assert_eq!(host.monitor("A").unwrap().uniforms.zoom, 1.7);

        let dir = std::env::temp_dir();
        host.set_active_vfs(
            "workshop:1",
            Arc::new(WeVirtualFileSystem::mount(dir.clone(), dir)),
        );
        assert_eq!(host.active_wallpaper_id().as_deref(), Some("workshop:1"));
        host.unmount_if("workshop:2");
        assert!(host.active_vfs().is_some());
        host.shutdown();
        assert!(host.active_vfs().is_none());
        assert!(host.monitor("A").is_none());
    }

    fn scene() -> ActiveRuntime {
        ActiveRuntime::Scene(SceneDescriptor {
            install_dir: PathBuf::from("/w/1"),
            core_assets_dir: PathBuf::from("/core"),
            scene_file: "scene.json".into(),
            content_revision: 0,
            user_properties_json: "{}".into(),
        })
    }

    #[test]
    fn span_routes_photo_and_scene_applies_to_the_source_monitor() {
        assert_eq!(span_route(None, "B", false, true), None);
        assert_eq!(span_route(Some("A"), "B", false, true), Some("A".into()));
        assert_eq!(span_route(Some("A"), "A", false, true), None);
        // Web / Video / Application stay on their display.
        assert_eq!(span_route(Some("A"), "B", false, false), None);
        assert_eq!(span_route(Some("A"), "B", true, true), None);
    }

    #[test]
    fn resolve_once_before_assigning_both_metadata_and_runtime() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        let target = host.route_apply("B", true);
        assert_eq!(target, "A");
        let generation = host.set_photo(&target, PathBuf::from("/tmp/p.jpg"), None);
        assert!(host.monitor("B").is_none());
        assert_eq!(host.monitor("A").unwrap().generation, generation);
        let target = host.route_apply("B", false);
        host.set_source(
            &target,
            WallpaperSource::Workshop {
                wallpaper_id: "v".into(),
            },
            Some("v".into()),
            Default::default(),
        );
        host.set_runtime(
            &target,
            ActiveRuntime::Webview {
                kind: WebviewKind::Video,
                label: "v".into(),
                preview_path: None,
            },
            Default::default(),
            false,
        );
        assert_eq!(
            host.monitor("B").unwrap().wallpaper_id.as_deref(),
            Some("v")
        );
        assert_eq!(host.monitor("A").unwrap().wallpaper_id, None);
        let target = host.route_apply("B", true);
        assert_eq!(target, "B");
        host.set_runtime(&target, scene(), Default::default(), false);
        assert_eq!(host.span_source_id().as_deref(), Some("B"));
        assert_eq!(host.route_apply("A", true), "B");
        host.set_runtime("A", ActiveRuntime::None, Default::default(), false);
        assert_eq!(host.route_apply("A", true), "A");
    }

    #[test]
    fn span_audio_follows_visible_displays_and_ignores_inactive_scenes() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        host.set_runtime(
            "A",
            scene(),
            UniversalAdjustments {
                audio_sensitivity: 0.7,
                ..Default::default()
            },
            true,
        );
        host.set_runtime(
            "B",
            scene(),
            UniversalAdjustments {
                audio_sensitivity: 2.5,
                ..Default::default()
            },
            true,
        );
        host.set_user_paused(Some("A"), true);
        assert_eq!(host.audio_demand(), Some(0.7));
        host.set_user_paused(Some("B"), true);
        assert_eq!(host.audio_demand(), None);
        host.set_user_paused(Some("B"), false);
        host.set_photo("A", "still.jpg".into(), None);
        assert_eq!(host.audio_demand(), None);
        host.sync_span_source(Some("A"), None);
        assert_eq!(host.audio_demand(), Some(2.5));
    }

    #[test]
    fn reconnect_preserves_display_controls_before_policy_or_apply() {
        let host = WallpaperHost::new();
        host.set_user_paused(Some("B"), true);
        host.set_monitor_volume("B", 0.0);
        host.retain_monitors(&["A".into()]);
        assert!(host.monitor("B").is_none());
        assert!(!host.monitor_should_render("B"));
        host.set_policy("B", MonitorPlaybackPolicy::Playing);
        let rt = host.monitor("B").unwrap();
        assert!(rt.user_paused);
        assert_eq!(rt.monitor_volume, 0.0);
        host.set_user_paused(None, true);
        host.set_user_paused(Some("B"), false);
        host.retain_monitors(&["A".into()]);
        host.set_runtime("B", scene(), Default::default(), false);
        assert!(host.monitor_should_render("B"));
        assert!(!host.monitor_should_render("A"));
        assert_eq!(host.monitor("B").unwrap().monitor_volume, 0.0);
        host.retain_monitors(&[]);
        host.set_user_paused(None, true);
        assert!(!host.monitor_should_render("B"));
    }

    #[test]
    fn hidden_photo_cuts_both_a_coalesced_replacement_and_a_temporary_still() {
        let host = WallpaperHost::new();
        let path = PathBuf::from("hidden.jpg");
        let generation = host.set_photo("A", path.clone(), None);
        host.set_photo("B", "other.jpg".into(), None);
        host.set_runtime("C", scene(), Default::default(), false);
        host.set_policy("C", MonitorPlaybackPolicy::PausedBattery);
        host.set_battery_photo(Some(path.clone()));
        host.invalidate_photo(&path);
        assert!(host
            .monitor("A")
            .unwrap()
            .photo_was_hidden(Some(generation)));
        assert!(!host
            .monitor("B")
            .unwrap()
            .photo_was_hidden(Some(generation)));
        assert!(!host.substitute_battery_photo(&mut host.monitor("C").unwrap()));
        let replacement = host.set_photo("A", "new.jpg".into(), None);
        let rt = host.monitor("A").unwrap();
        assert!(rt.photo_was_hidden(Some(generation)));
        assert!(!rt.photo_was_hidden(Some(replacement)));
    }

    #[test]
    fn temporary_battery_still_preserves_real_source_and_rejects_stale_decodes() {
        let host = WallpaperHost::new();
        host.set_runtime("A", scene(), Default::default(), false);
        host.set_policy("A", MonitorPlaybackPolicy::PausedBattery);
        let mut copy = host.monitor("A").unwrap();
        let original = copy.generation;
        assert!(!host.substitute_battery_photo(&mut copy));
        host.set_battery_photo(Some("still.jpg".into()));
        assert!(host.substitute_battery_photo(&mut copy));
        let actual = host.monitor("A").unwrap();
        assert!(matches!(actual.active, ActiveRuntime::Scene(_)));
        assert!(!host.battery_photo_visible("A", &actual));
        host.battery_photo_presented("A", copy.generation, original);
        assert!(host.battery_photo_visible("A", &actual));
        host.set_runtime("A", scene(), Default::default(), false);
        assert!(!host.battery_photo_visible("A", &host.monitor("A").unwrap()));
        host.set_battery_photo(None);
        host.battery_photo_presented("A", copy.generation, original);
        assert!(!host.battery_photo_visible("A", &actual));
        assert!(!host.substitute_battery_photo(&mut host.monitor("A").unwrap()));
    }

    #[test]
    fn state_changes_wake_waiters_and_presented_is_reported_once() {
        let host = Arc::new(WallpaperHost::new());
        let seen = host.epoch();
        let waiter = {
            let host = Arc::clone(&host);
            std::thread::spawn(move || host.wait_for_change(seen, Duration::from_secs(5)))
        };
        std::thread::sleep(Duration::from_millis(50));
        let generation = host.set_photo("A", PathBuf::from("/tmp/p.jpg"), None);
        assert_ne!(waiter.join().unwrap(), seen);
        // Unchanged: times out with the same epoch.
        let now = host.epoch();
        assert_eq!(host.wait_for_change(now, Duration::from_millis(20)), now);
        let before = host.epoch();
        assert!(host.note_presented("A", generation));
        assert!(host.epoch() > before, "presenting wakes the webview bridge");
        let after = host.epoch();
        assert!(!host.note_presented("A", generation));
        assert_eq!(host.epoch(), after, "a repeat present is not a change");
    }

    #[test]
    fn runtime_kind_follows_project_type_and_os() {
        assert_eq!(runtime_kind_for("scene"), Ok(WallpaperRuntimeKind::Scene));
        assert_eq!(runtime_kind_for(" Video "), Ok(WallpaperRuntimeKind::Video));
        assert_eq!(runtime_kind_for("web"), Ok(WallpaperRuntimeKind::Web));
        assert_eq!(
            runtime_kind_for("application").is_ok(),
            cfg!(target_os = "windows")
        );
        assert!(runtime_kind_for("preset").is_err());
        assert!(runtime_kind_for("").is_err());
    }

    #[test]
    fn live_renderer_flag_round_trips() {
        let host = WallpaperHost::new();
        assert!(!host.live_renderer_attached());
        host.set_live_renderer_attached(true);
        assert!(host.live_renderer_attached());
        host.set_live_renderer_attached(false);
        assert!(!host.live_renderer_attached());
    }

    #[test]
    fn switching_scene_to_photo_drops_the_scene_runtime() {
        let host = WallpaperHost::new();
        let prev = host.set_runtime("A", scene(), UniversalAdjustments::default(), true);
        assert_eq!(prev, ActiveRuntime::None);
        let scene_gen = host.monitor("A").unwrap().generation;
        assert!(host.monitor("A").unwrap().active.is_scene());

        // A Photo API source replaces the scene; the generation moves on.
        host.ensure_photo_runtime("A");
        let rt = host.monitor("A").unwrap();
        assert_eq!(rt.active, ActiveRuntime::Photo { path: None });
        assert!(rt.generation > scene_gen);
        assert!(!rt.audio_reactive);

        // Assigning a photo keeps the decoded image only for that generation.
        let img = Arc::new(RgbaImageData {
            width: 1,
            height: 1,
            pixels: vec![0, 0, 0, 255],
        });
        let g = host.set_photo("A", PathBuf::from("/p/1.jpg"), Some(img.clone()));
        assert_eq!(
            host.monitor("A").unwrap().active,
            ActiveRuntime::Photo {
                path: Some(PathBuf::from("/p/1.jpg"))
            }
        );
        assert!(
            host.take_pending_photo("A", g - 1).is_none(),
            "stale generation"
        );
        assert!(host.take_pending_photo("A", g).is_some());
        let g = host.set_photo("A", PathBuf::from("/p/2.jpg"), Some(img));
        assert!(host.take_pending_photo("A", g).is_some());
        assert!(host.take_pending_photo("A", g).is_none(), "taken once");

        // ensure_photo_runtime keeps the photo already on screen.
        host.ensure_photo_runtime("A");
        assert_eq!(host.monitor("A").unwrap().generation, g);
    }

    #[test]
    fn audio_demand_needs_a_playing_audio_reactive_consumer() {
        let host = WallpaperHost::new();
        assert_eq!(host.audio_demand(), None);
        let adj = UniversalAdjustments {
            audio_sensitivity: 2.5,
            ..UniversalAdjustments::default()
        };
        host.set_runtime(
            "V",
            ActiveRuntime::Webview {
                kind: WebviewKind::Video,
                label: "wallpaper-V".into(),
                preview_path: None,
            },
            adj,
            true,
        );
        assert_eq!(
            host.audio_demand(),
            None,
            "video pages do not consume audio"
        );
        host.set_runtime("A", scene(), adj, false);
        assert_eq!(host.audio_demand(), None, "not audio reactive");
        host.set_runtime("A", scene(), adj, true);
        assert_eq!(host.audio_demand(), Some(2.5));
        host.set_policy("A", MonitorPlaybackPolicy::PausedMaximized);
        assert_eq!(host.audio_demand(), None, "all consumers paused");
        host.set_policy("A", MonitorPlaybackPolicy::Playing);
        host.set_user_paused(None, true);
        assert_eq!(host.audio_demand(), None);
    }

    #[test]
    fn render_events_need_an_attached_renderer_and_shutdown_clears_everything() {
        let host = WallpaperHost::new();
        let ev = RenderEvent::SceneProperties {
            wallpaper_id: "w".into(),
            changed_json: "{}".into(),
        };
        host.push_render_event(ev.clone());
        assert!(host.drain_render_events().is_empty());
        host.set_live_renderer_attached(true);
        host.push_render_event(ev.clone());
        assert_eq!(host.drain_render_events(), vec![ev.clone()]);
        assert!(host.drain_render_events().is_empty());

        host.set_runtime("A", scene(), UniversalAdjustments::default(), true);
        host.set_photo("B", PathBuf::from("/p.jpg"), None);
        host.push_render_event(ev);
        assert_eq!(host.monitors_snapshot().len(), 2);
        assert!(!host.is_shutting_down());
        host.shutdown();
        assert!(host.is_shutting_down());
        assert!(host.monitors_snapshot().is_empty());
        assert!(host.drain_render_events().is_empty());
    }

    #[test]
    fn webview_vfs_is_per_window_and_follows_the_runtime() {
        let host = WallpaperHost::new();
        let dir = std::env::temp_dir();
        let mount = || Arc::new(WeVirtualFileSystem::mount(dir.clone(), dir.clone()));
        let (va, vb, vs) = (mount(), mount(), mount());
        let web = |label: &str| ActiveRuntime::Webview {
            kind: WebviewKind::Web,
            label: label.into(),
            preview_path: None,
        };
        assert!(host.vfs_for_webview("wallpaper-A").is_none());

        host.set_runtime(
            "A",
            web("wallpaper-A"),
            UniversalAdjustments::default(),
            false,
        );
        host.set_webview_vfs("wallpaper-A", "wa", va.clone());
        host.set_runtime(
            "B",
            web("wallpaper-B"),
            UniversalAdjustments::default(),
            false,
        );
        host.set_webview_vfs("wallpaper-B", "wb", vb.clone());
        host.set_active_vfs("scene", vs.clone());
        // Each page keeps its own wallpaper folder whatever was mounted last.
        assert!(Arc::ptr_eq(
            &host.vfs_for_webview("wallpaper-A").unwrap(),
            &va
        ));
        assert!(Arc::ptr_eq(
            &host.vfs_for_webview("wallpaper-B").unwrap(),
            &vb
        ));
        assert!(Arc::ptr_eq(&host.vfs_for_webview("main").unwrap(), &vs));

        // Same window, next Web wallpaper: the entry survives until it is replaced.
        host.set_runtime(
            "A",
            web("wallpaper-A"),
            UniversalAdjustments::default(),
            false,
        );
        assert!(Arc::ptr_eq(
            &host.vfs_for_webview("wallpaper-A").unwrap(),
            &va
        ));
        // Switching the monitor to a scene drops the window's VFS.
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        assert!(host.vfs_for_webview("wallpaper-A").is_none());

        host.unmount_if("wb");
        assert!(host.vfs_for_webview("wallpaper-B").is_none());
        host.set_webview_vfs("wallpaper-B", "wb", vb);
        host.shutdown();
        assert!(host.vfs_for_webview("wallpaper-B").is_none());
    }

    #[test]
    fn adjustments_follow_wallpaper() {
        let host = WallpaperHost::new();
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "w".into(),
            },
            Some("w".into()),
            CompositorUniforms::default(),
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        let adj = UniversalAdjustments {
            volume: 0.25,
            ..UniversalAdjustments::default()
        };
        let u = CompositorUniforms {
            zoom: 1.5,
            ..Default::default()
        };
        host.update_adjustments_for_wallpaper("w", adj, u);
        let rt = host.monitor("A").unwrap();
        assert_eq!(rt.adjustments.volume, 0.25);
        assert_eq!(rt.uniforms.zoom, 1.5);
        assert_eq!(host.monitors_showing("w").len(), 1);
        assert!(host.monitors_showing("x").is_empty());
    }

    #[test]
    fn retain_monitors_prunes_unplugged_displays_from_audio_demand() {
        let host = WallpaperHost::new();
        let adj = UniversalAdjustments::default();
        host.set_runtime("A", scene(), adj, true);
        host.set_runtime("B", scene(), adj, true);
        host.set_policy("A", MonitorPlaybackPolicy::PausedMaximized);
        assert!(host.audio_demand().is_some(), "B keeps capture running");
        host.retain_monitors(&["A".to_string()]);
        assert!(host.monitor("B").is_none());
        assert!(host.monitor("A").is_some());
        assert_eq!(
            host.audio_demand(),
            None,
            "unplugged B no longer demands audio"
        );
    }

    fn webview(kind: WebviewKind, monitor: &str) -> ActiveRuntime {
        ActiveRuntime::Webview {
            kind,
            label: format!("wallpaper-{monitor}"),
            preview_path: None,
        }
    }

    #[test]
    fn monitor_volume_scales_the_wallpaper_volume() {
        let host = WallpaperHost::new();
        let adj = UniversalAdjustments {
            volume: 0.8,
            ..UniversalAdjustments::default()
        };
        host.set_runtime("A", scene(), adj, false);
        assert_eq!(host.monitor_volume("A"), 1.0);
        host.set_monitor_volume("A", 0.5);
        let rt = host.monitor("A").unwrap();
        assert!((rt.effective_adjustments().volume - 0.4).abs() < 1e-6);
        assert_eq!(rt.adjustments.volume, 0.8, "stored volume is untouched");
        // A new wallpaper on the display keeps the display volume.
        host.set_runtime("A", scene(), adj, false);
        assert_eq!(host.monitor_volume("A"), 0.5);
        // A display volume set before its first wallpaper honors "pause all".
        host.set_user_paused(None, true);
        host.set_monitor_volume("B", 0.2);
        assert!(host.monitor("B").unwrap().user_paused);
    }

    #[test]
    fn same_webview_wallpaper_on_two_displays_is_heard_once() {
        let host = WallpaperHost::new();
        let adj = UniversalAdjustments {
            volume: 0.6,
            ..UniversalAdjustments::default()
        };
        for id in ["A", "B"] {
            host.set_source(
                id,
                crate::models::WallpaperSource::Workshop {
                    wallpaper_id: "w1".into(),
                },
                Some("w1".into()),
                Default::default(),
            );
            host.set_runtime(id, webview(WebviewKind::Web, id), adj, false);
        }
        host.set_source(
            "C",
            crate::models::WallpaperSource::Workshop {
                wallpaper_id: "w2".into(),
            },
            Some("w2".into()),
            Default::default(),
        );
        host.set_runtime("C", webview(WebviewKind::Video, "C"), adj, false);
        host.set_monitor_volume("A", 0.5);
        let all = |_: &str| true;
        let levels = host.webview_audio_adjustments(all);
        assert!(!levels["A"].muted);
        assert!((levels["A"].volume - 0.3).abs() < 1e-6);
        assert!(levels["B"].muted, "second copy is silent");
        assert!(!levels["C"].muted, "a different wallpaper keeps its sound");
        // The owner moves to a playing display when the first one is paused.
        let levels = host.webview_audio_adjustments(|id| id != "A");
        assert!(levels["A"].muted);
        assert!(!levels["B"].muted);
        // When every copy is paused the first display keeps ownership.
        let levels = host.webview_audio_adjustments(|_| false);
        assert!(!levels["A"].muted);
        assert!(levels["B"].muted);
    }
}
