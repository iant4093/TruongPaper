//! Desktop render surfaces and the `truongpaper-render` thread (thread model,
//! desktop windows, compositor, cursor, pause semantics).
//!
//! - macOS: one `TruongDesktopWindow` per `NSScreen` at `kCGDesktopWindowLevel`
//!   (`truongpaper_platform::mac_desktop`), created on the main thread together with a `wgpu`
//!   surface on its content view (wgpu-hal requires the main thread to create the
//!   `CAMetalLayer`). Recreated on `ScreenParametersChanged`.
//! - Windows: one child `HWND` per monitor attached behind the desktop icons with
//!   `win_desktop::attach_hwnd_to_desktop` (classic `WorkerW` and 24H2 `Progman` paths), owned
//!   and pumped by the render thread. Recreated on `DesktopLifecycleEvent`s (TaskbarCreated,
//!   display topology changes).
//!
//! The render thread owns the `wgpu` instance/adapter/device/queue. Every frame (FPS cap from
//! `AppSettings::fps_cap`) and for every monitor whose runtime should render, photos go through
//! `CompositorPipeline::render_frame` (fit modes, transitions, Kawase backdrop, color grading)
//! and scenes run `SceneRuntime::step` + `SceneRenderer::render` into an offscreen texture that
//! is composited the same way. Paused monitors draw nothing. Web / Video / Application
//! wallpapers are separate windows (see `crate::wallpaper_webview`).
//!
//! `NSWindow.occlusionState` is never read (pitfall #2); Smart Pause (`smart_pause.rs`) decides.

use crate::commands::monitor::live_monitors;
use crate::host::{ActiveRuntime, MonitorRuntime, RenderEvent, SceneDescriptor, WallpaperHost};
use crate::models::{UniversalAdjustments, WallpaperSource};
use crate::scene_runtime::{SceneRuntime, ScriptStorage, SoundCommand, SoundRng};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use truongpaper_core::AppSettings;
use truongpaper_platform::ScreenRect;
use truongpaper_renderer::{
    blur_backdrop_visible, clamp_transition_duration, downscale_for_display, next_view_id,
    transition_progress, upload_rgba_texture, CompositorPipeline, CompositorUniforms, FitMode,
    FrameUniformInputs, RgbaImageData, SceneRenderer, VideoFrameSource, VideoPlaybackSettings,
    WebCursorEventKind,
};
use truongpaper_scenescript::CursorEventKind;
use truongpaper_we_formats::WeVirtualFileSystem;

/// Frame interval used for invalid `fps_cap` values and for `"display_native"` until the
/// displays' refresh rate is known.
pub const DEFAULT_FPS: u32 = 60;
/// Highest frame rate `"display_native"` renders at.
const MAX_NATIVE_FPS: u32 = 240;
/// Highest refresh rate of the connected displays in Hz (0 = not known yet).
static NATIVE_REFRESH_HZ: AtomicU32 = AtomicU32::new(0);
/// Longest sleep while nothing animates. The render thread blocks on the host's change signal
/// ([`WallpaperHost::wait_for_change`]); this timeout only covers state that has no signal
/// (display sleep, platform window notifications).
pub const IDLE_WAIT: Duration = Duration::from_millis(250);
/// Retry delay after a frame could not be drawn (surface lost / timeout).
const RETRY_WAIT: Duration = Duration::from_millis(50);
/// Safety-net refresh of the shared monitor geometry; real changes arrive as display
/// notifications (`take_changed`) which invalidate the cache immediately.
const GEOMETRY_REFRESH: Duration = Duration::from_secs(15);
/// Age after which other threads re-query the shared monitor list.
const LIVE_MONITORS_TTL: Duration = Duration::from_secs(5);
/// Largest offscreen scene target edge.
const MAX_SCENE_TARGET_DIMENSION: f32 = 8192.0;
/// Most target pixels per authored scene unit: a 1080p scene on a 4K display renders at 2x.
const MAX_SCENE_RENDER_SCALE: f32 = 2.0;
/// Scene load failed on a monitor: `{ monitorId, wallpaperId, message }`.
pub const EVENT_WALLPAPER_ERROR: &str = "wallpaper://error";
/// Non-fatal scene problems (skipped scripts, fallback shaders, ...):
/// `{ monitorId, wallpaperId, messages }`.
pub const EVENT_WALLPAPER_DIAGNOSTICS: &str = "wallpaper://diagnostics";
/// A newly applied wallpaper reached the screen: `{ monitorId, wallpaperId }` (`wallpaperId` is
/// `null` for Photo API images). The UI clears the monitor's error card on it.
pub const EVENT_WALLPAPER_LOADED: &str = "wallpaper://loaded";
/// Span mode is on but this wallpaper cannot span (Web / Video / Application): it stays on its
/// own display. `{ monitorId, wallpaperId, message }`; Span applies to photos and scenes.
pub const EVENT_SPAN_UNSUPPORTED: &str = "wallpaper://span-unsupported";
/// Display geometry or the wallpaper shared by a span changed. Studio and the tray reload
/// both the display list and the photos shown on each display. No payload.
pub const EVENT_MONITORS_CHANGED: &str = "monitors://changed";
/// First delay before the render thread retries after a setup failure / panic.
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// Longest delay between render thread restarts.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Scene run time after which the second diagnostics snapshot is taken.
const DIAGNOSTICS_SETTLE_SECS: f64 = 2.0;

/// Payload of [`EVENT_WALLPAPER_ERROR`].
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WallpaperErrorPayload {
    pub monitor_id: String,
    pub wallpaper_id: Option<String>,
    pub message: String,
}

/// Payload of [`EVENT_WALLPAPER_DIAGNOSTICS`].
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WallpaperDiagnosticsPayload {
    pub monitor_id: String,
    pub wallpaper_id: Option<String>,
    pub messages: Vec<String>,
}

/// Payload of [`EVENT_WALLPAPER_LOADED`].
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WallpaperLoadedPayload {
    pub monitor_id: String,
    pub wallpaper_id: Option<String>,
}

/// Payload of [`EVENT_SPAN_UNSUPPORTED`].
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SpanUnsupportedPayload {
    pub monitor_id: String,
    pub wallpaper_id: Option<String>,
    pub message: String,
}

/// Web, Video and Application wallpapers run in their own per-display window and cannot span.
pub fn span_unsupported(active: &ActiveRuntime) -> bool {
    matches!(
        active,
        ActiveRuntime::Webview { .. } | ActiveRuntime::Application { .. }
    )
}

/// Emits [`EVENT_WALLPAPER_LOADED`] (also used by the webview manager once a page is up).
pub fn emit_loaded(app: &AppHandle, monitor_id: &str, wallpaper_id: Option<String>) {
    emit_json(
        app,
        EVENT_WALLPAPER_LOADED,
        WallpaperLoadedPayload {
            monitor_id: monitor_id.to_string(),
            wallpaper_id,
        },
    );
}

/// Monitors whose last persisted source must be applied again after a display change: every
/// monitor that appeared or came back (their runtime was dropped with the display, so they
/// would stay black) plus those that disappeared (so the scheduler restores their closed
/// window on replug). The scheduler skips ids it has no source for.
pub fn hotplug_restore_ids(old: &[String], new: &[String]) -> Vec<String> {
    let mut out: Vec<String> = new.iter().filter(|id| !old.contains(id)).cloned().collect();
    out.extend(old.iter().filter(|id| !new.contains(id)).cloned());
    out
}

/// Largest pixel size a photo may be displayed at: the biggest display, or the union canvas
/// in span mode. Photos are decoded no larger than this (plus headroom).
pub fn photo_display_cap(geoms: &[MonitorGeometry], span: bool) -> (u32, u32) {
    if geoms.is_empty() {
        return (1920, 1080);
    }
    if span && geoms.len() > 1 {
        let min_x = geoms
            .iter()
            .map(|g| i64::from(g.physical.0))
            .min()
            .unwrap_or(0);
        let min_y = geoms
            .iter()
            .map(|g| i64::from(g.physical.1))
            .min()
            .unwrap_or(0);
        let max_x = geoms
            .iter()
            .map(|g| i64::from(g.physical.0) + i64::from(g.physical.2))
            .max()
            .unwrap_or(0);
        let max_y = geoms
            .iter()
            .map(|g| i64::from(g.physical.1) + i64::from(g.physical.3))
            .max()
            .unwrap_or(0);
        return (
            u32::try_from(max_x - min_x).unwrap_or(u32::MAX).max(1),
            u32::try_from(max_y - min_y).unwrap_or(u32::MAX).max(1),
        );
    }
    geoms.iter().fold((1, 1), |acc, g| {
        (acc.0.max(g.physical.2), acc.1.max(g.physical.3))
    })
}

/// What the render loop has seen since its last full pass, to decide whether it can go back to
/// sleep without touching any state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleState {
    /// The previous pass ended with nothing animating and nothing waiting to be redrawn.
    pub was_idle: bool,
    pub host_changed: bool,
    pub suspended_changed: bool,
    pub span_changed: bool,
    /// A display / space / desktop notification arrived.
    pub platform_event: bool,
    pub photo_ready: bool,
    /// The minute turned while a photo caption shows the clock: it must be redrawn, paused or
    /// not.
    pub clock_ticked: bool,
}

/// `true` when the pass can be skipped entirely (no snapshot clone, no settings lookups).
pub fn can_skip_idle_pass(s: IdleState) -> bool {
    s.was_idle
        && !s.host_changed
        && !s.suspended_changed
        && !s.span_changed
        && !s.platform_event
        && !s.photo_ready
        && !s.clock_ticked
}

/// The current minute while some display's caption shows the clock (`None` otherwise); the
/// render loop redraws captions when it changes.
pub fn caption_clock_minute(
    clock_shown: bool,
    now: chrono::DateTime<chrono::Local>,
) -> Option<i64> {
    clock_shown.then(|| now.timestamp().div_euclid(60))
}

/// How long the render loop sleeps after a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopWait {
    /// Pace to the frame interval.
    Frame,
    /// A frame could not be presented: retry soon.
    Retry,
    /// Nothing to do: sleep on the host change signal.
    Idle,
}

pub fn loop_wait(animating: bool, stalled: bool) -> LoopWait {
    if animating {
        LoopWait::Frame
    } else if stalled {
        LoopWait::Retry
    } else {
        LoopWait::Idle
    }
}

/// Next frame deadline on a monotonic grid (`prev + interval`), re-anchored to `now` when the
/// loop fell more than one interval behind (no catch-up burst).
pub fn next_frame_deadline(prev: Instant, now: Instant, interval: Duration) -> Instant {
    let next = prev + interval;
    if next + interval < now {
        now + interval
    } else {
        next
    }
}

/// Present mode: vsync (`Fifo`) for a single display. With several displays one display's
/// vsync wait would stall the others' acquire in the shared loop, so prefer a non-blocking
/// mode and let the loop's frame timer pace them.
pub fn pick_present_mode(
    supported: &[wgpu::PresentMode],
    multi_display: bool,
) -> wgpu::PresentMode {
    if multi_display {
        for mode in [wgpu::PresentMode::Mailbox, wgpu::PresentMode::Immediate] {
            if supported.contains(&mode) {
                return mode;
            }
        }
    }
    wgpu::PresentMode::Fifo
}

/// `Some(current)` when there are diagnostics and they differ from what was last emitted.
pub fn diagnostics_to_emit(current: &[String], last_sent: &[String]) -> Option<Vec<String>> {
    (!current.is_empty() && current != last_sent).then(|| current.to_vec())
}

/// Next restart delay: 1s, 2s, 4s ... capped at [`MAX_BACKOFF`].
pub fn next_backoff(current: Duration) -> Duration {
    (current * 2).min(MAX_BACKOFF)
}

const SCENE_BLOCKED_MESSAGE: &str = "Scene disabled after repeated GPU errors or renderer crashes";
/// Uncaptured wgpu errors of one scene within [`FAULT_WINDOW`] that mark it `load_failed`.
const FAULT_ERROR_LIMIT: usize = 5;
/// Window in which [`FAULT_ERROR_LIMIT`] errors count as "repeated".
const FAULT_WINDOW: Duration = Duration::from_secs(10);
/// Render-thread panics while one scene was active that mark it `load_failed`.
const FAULT_PANIC_LIMIT: u32 = 2;
/// Lost GPU devices blamed on one scene within [`DEVICE_LOST_WINDOW`] that mark it `load_failed`.
const DEVICE_LOST_LIMIT: usize = 2;
/// Longer than [`FAULT_WINDOW`]: the renderer waits out its restart backoff and reloads the scene
/// before a hanging shader can lose the device again.
const DEVICE_LOST_WINDOW: Duration = Duration::from_secs(60);

/// Crash-loop guard: remembers which scene was being loaded or drawn, counts the GPU errors and
/// render-thread panics it caused, and blocks it once it keeps doing so. Without it a scene that
/// triggers a deterministic validation error is restored and reloaded after every restart of the
/// renderer, which shows a black desktop in a loop.
#[derive(Debug, Default)]
pub struct FaultLedger {
    /// Scene being loaded or drawn right now.
    current: Option<String>,
    /// Scene loaded or drawn last; a device loss noticed between two scenes is blamed on it.
    last: Option<String>,
    /// Scene active when wgpu reported the lost device.
    lost: Option<String>,
    errors: HashMap<String, Vec<Instant>>,
    panics: HashMap<String, u32>,
    device_losses: HashMap<String, Vec<Instant>>,
    /// Blocked scenes and when they were blocked. A block expires after [`FAULT_BLOCK_FOR`], so a
    /// one-off driver hiccup does not hide a wallpaper until the app restarts.
    blocked: HashMap<String, Instant>,
    /// Blocked since the last [`Self::take_newly_blocked`].
    fresh: Vec<String>,
}

/// How long a blocked scene stays blocked.
const FAULT_BLOCK_FOR: Duration = Duration::from_secs(10 * 60);

impl FaultLedger {
    pub fn set_current(&mut self, key: Option<&str>) {
        if self.current.as_deref() != key {
            self.current = key.map(str::to_owned);
        }
        if key.is_some() && self.last.as_deref() != key {
            self.last = key.map(str::to_owned);
        }
    }

    pub fn is_blocked(&self, key: &str) -> bool {
        self.blocked_at(key, Instant::now())
    }

    fn blocked_at(&self, key: &str, now: Instant) -> bool {
        self.blocked
            .get(key)
            .is_some_and(|t| now.saturating_duration_since(*t) < FAULT_BLOCK_FOR)
    }

    fn block(&mut self, key: &str) {
        let now = Instant::now();
        if !self.blocked_at(key, now) {
            self.blocked.insert(key.to_string(), now);
            self.fresh.push(key.to_string());
        }
        self.errors.remove(key);
        self.panics.remove(key);
        self.device_losses.remove(key);
    }

    /// An uncaptured GPU error happened. Returns the scene it was blamed on when this blocked it.
    pub fn note_error(&mut self, now: Instant) -> Option<String> {
        let key = self.current.clone()?;
        if self.blocked_at(&key, now) {
            return None;
        }
        let log = self.errors.entry(key.clone()).or_default();
        log.retain(|t| now.saturating_duration_since(*t) < FAULT_WINDOW);
        log.push(now);
        if log.len() >= FAULT_ERROR_LIMIT {
            self.block(&key);
            return Some(key);
        }
        None
    }

    /// The render thread panicked. Returns the scene blamed when this blocked it.
    pub fn note_panic(&mut self) -> Option<String> {
        let key = self.current.take()?;
        let n = self.panics.entry(key.clone()).or_insert(0);
        *n += 1;
        if *n >= FAULT_PANIC_LIMIT && !self.is_blocked(&key) {
            self.block(&key);
            return Some(key);
        }
        None
    }

    /// wgpu reported the device lost (its callback): remembers the scene active right then.
    pub fn note_device_lost_now(&mut self) {
        self.lost = self.current.clone().or_else(|| self.last.clone());
    }

    /// The renderer ended because the device was lost. Returns the scene blamed when this
    /// blocked it, so a shader that hangs the GPU is not restored into the same hang.
    pub fn note_device_lost(&mut self, now: Instant) -> Option<String> {
        let key = self.lost.take()?;
        if self.blocked_at(&key, now) {
            return None;
        }
        let log = self.device_losses.entry(key.clone()).or_default();
        log.retain(|t| now.saturating_duration_since(*t) < DEVICE_LOST_WINDOW);
        log.push(now);
        if log.len() >= DEVICE_LOST_LIMIT {
            self.block(&key);
            return Some(key);
        }
        None
    }

    pub fn take_newly_blocked(&mut self) -> Vec<String> {
        std::mem::take(&mut self.fresh)
    }
}

static SCENE_FAULTS: Mutex<Option<FaultLedger>> = Mutex::new(None);

fn with_faults<R>(f: impl FnOnce(&mut FaultLedger) -> R) -> R {
    f(SCENE_FAULTS.lock().get_or_insert_with(FaultLedger::default))
}

fn scene_blocked(desc: &SceneDescriptor) -> bool {
    with_faults(|l| l.is_blocked(&scene_key(desc)))
}

/// Pixel size of the host scene target: finite, within `1..=MAX_SCENE_TARGET_DIMENSION`.
/// (`f32::clamp` passes NaN through and `NaN as u32` is 0, which `create_texture` rejects.)
/// Pixels per authored scene unit for a scene of `scene_size` shown on `display_px` (the display,
/// or the whole canvas in span mode): the size `fit_mode` shows it at, so a 4K scene on a 1080p
/// display is not drawn at 4K and a 1080p scene on a 4K display is not upscaled from 1080p.
/// Capped at [`MAX_SCENE_RENDER_SCALE`].
pub fn scene_render_scale(scene_size: [f32; 2], display_px: (u32, u32), fit_mode: u32) -> f32 {
    let [w, h] = scene_size;
    if !(w.is_finite() && h.is_finite() && w >= 1.0 && h >= 1.0)
        || display_px.0 == 0
        || display_px.1 == 0
    {
        return 1.0;
    }
    let sx = display_px.0 as f32 / w;
    let sy = display_px.1 as f32 / h;
    // Cover and stretch fill the display along both axes; the fit modes fit it inside.
    let scale = if fit_mode == FitMode::Fill as u32 || fit_mode == FitMode::Stretch as u32 {
        sx.max(sy)
    } else {
        sx.min(sy)
    };
    scale.min(MAX_SCENE_RENDER_SCALE)
}

fn scene_target_dimension(v: f32) -> u32 {
    let v = if v.is_finite() { v } else { 1.0 };
    v.clamp(1.0, MAX_SCENE_TARGET_DIMENSION).round() as u32
}

/// Vary GPU work without changing the logical screen coordinates seen by scripts.
fn scene_quality_px(display: (u32, u32), preset: &str) -> (u32, u32) {
    let factor = match preset {
        "low" => 0.5,
        "medium" => 0.75,
        "ultra" => 1.25,
        _ => 1.0,
    };
    let pixels = |n: u32| (n as f32 * factor).round().max(1.0) as u32;
    (pixels(display.0), pixels(display.1))
}

fn bounded_scene_scale(scene: [f32; 2], target: (u32, u32), fit: u32, limit: u32) -> f32 {
    let max_dim = MAX_SCENE_TARGET_DIMENSION.min(limit as f32);
    let largest = scene[0].max(scene[1]);
    let scale = scene_render_scale(scene, target, fit);
    if largest.is_finite() && largest > 0.0 {
        scale.min(max_dim / largest)
    } else {
        scale
    }
}

struct RenderSize {
    max_display: (u32, u32),
    display_px: (u32, u32),
    render_px: (u32, u32),
}

/// How an old and a new monitor layout differ (by monitor id).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GeometryDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// Same id but different size / position / scale.
    pub changed: Vec<String>,
    /// Same id and identical geometry: their renderer state can be kept.
    pub unchanged: Vec<String>,
}

impl GeometryDiff {
    pub fn between(old: &[MonitorGeometry], new: &[MonitorGeometry]) -> Self {
        let mut diff = Self::default();
        for n in new {
            match old.iter().find(|o| o.id == n.id) {
                None => diff.added.push(n.id.clone()),
                Some(o) if o == n => diff.unchanged.push(n.id.clone()),
                Some(_) => diff.changed.push(n.id.clone()),
            }
        }
        diff.removed = old
            .iter()
            .filter(|o| !new.iter().any(|n| n.id == o.id))
            .map(|o| o.id.clone())
            .collect();
        diff
    }
}

/// Displays whose wallpaper window survives a geometry change: on Windows, those with unchanged
/// geometry when no display was added or removed and nothing forces a full rebuild. Tearing
/// them down showed the Windows wallpaper on them for a moment, e.g. on a second display
/// while a fullscreen game changed the main display's mode on Alt+Tab. A display added or
/// removed rebuilds everything (the present mode depends on the display count).
pub fn windows_to_keep(
    keeps_unchanged_windows: bool,
    rebuild_all: bool,
    diff: &GeometryDiff,
) -> Vec<String> {
    if keeps_unchanged_windows && !rebuild_all && diff.added.is_empty() && diff.removed.is_empty() {
        diff.unchanged.clone()
    } else {
        Vec::new()
    }
}

/// A monitor's sub-rectangle of the shared span canvas (the union of all display frames).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpanTransform {
    pub offset: [f32; 2],
    pub scale: [f32; 2],
    /// Width / height of the whole canvas.
    pub aspect: f32,
}

/// The rectangle a monitor takes in the span canvas. macOS lays displays out in logical points;
/// Windows lays them out in physical pixels with a different DPI per monitor, so dividing each
/// origin by its own scale left gaps or overlaps between mixed-scaling displays.
fn span_rect(g: &MonitorGeometry) -> ScreenRect {
    if cfg!(target_os = "windows") {
        let (x, y, w, h) = g.physical;
        ScreenRect::new(x as f64, y as f64, w as f64, h as f64)
    } else {
        g.logical
    }
}

/// Sub-rectangle of the union of `geoms` covered by `monitor_id`.
pub fn span_transform(geoms: &[MonitorGeometry], monitor_id: &str) -> Option<SpanTransform> {
    let me = span_rect(geoms.iter().find(|g| g.id == monitor_id)?);
    let rects: Vec<ScreenRect> = geoms.iter().map(span_rect).collect();
    let min_x = rects.iter().map(|r| r.x).fold(f64::MAX, f64::min);
    let min_y = rects.iter().map(|r| r.y).fold(f64::MAX, f64::min);
    let max_x = rects.iter().map(|r| r.x + r.width).fold(f64::MIN, f64::max);
    let max_y = rects
        .iter()
        .map(|r| r.y + r.height)
        .fold(f64::MIN, f64::max);
    let (w, h) = ((max_x - min_x), (max_y - min_y));
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    Some(SpanTransform {
        offset: [((me.x - min_x) / w) as f32, ((me.y - min_y) / h) as f32],
        scale: [(me.width / w) as f32, (me.height / h) as f32],
        aspect: (w / h) as f32,
    })
}

/// The monitor whose source feeds every display in span mode: the one at the origin, else the
/// first.
pub fn span_source_monitor(geoms: &[MonitorGeometry]) -> Option<&str> {
    geoms
        .iter()
        .find(|g| g.logical.x.abs() < 0.5 && g.logical.y.abs() < 0.5)
        .or_else(|| geoms.first())
        .map(|g| g.id.as_str())
}

/// A display with its own native wallpaper or an explicit system background never
/// borrows a span's metadata, preview, dimensions or playback policy.
fn span_displays(
    geoms: &[MonitorGeometry],
    snapshot: &[(String, MonitorRuntime)],
) -> Vec<MonitorGeometry> {
    geoms
        .iter()
        .filter(|g| {
            !snapshot
                .iter()
                .any(|(id, rt)| id == &g.id && rt.independent())
        })
        .cloned()
        .collect()
}

fn span_source_for<'a>(geoms: &'a [MonitorGeometry], previous: Option<&str>) -> Option<&'a str> {
    geoms
        .iter()
        .find(|g| Some(g.id.as_str()) == previous)
        .map(|g| g.id.as_str())
        .or_else(|| span_source_monitor(geoms))
}

/// A wallpaper change names its physical display. While spanning, the UI instead needs
/// the leader's wallpaper on every follower, even after a follower restores its own item.
#[derive(Default)]
struct SpanStatus {
    leader: Option<String>,
    members: HashMap<String, (u64, Option<WallpaperSource>)>,
}

impl SpanStatus {
    fn update(
        &mut self,
        displays: &[MonitorGeometry],
        leader: Option<&str>,
        snapshot: &[(String, MonitorRuntime)],
    ) -> bool {
        let Some(leader) = leader.filter(|_| displays.len() > 1) else {
            return self.leader.take().is_some();
        };
        // An existing photo can join a playlist without changing its generation.
        let item = |g: &MonitorGeometry| {
            let rt = snapshot
                .iter()
                .find(|(id, _)| id == &g.id)
                .map(|(_, rt)| rt);
            (rt.map_or(0, |r| r.generation), rt.map(|r| &r.source))
        };
        if self.leader.as_deref() == Some(leader)
            && self.members.len() == displays.len()
            && displays.iter().all(|g| {
                self.members
                    .get(&g.id)
                    .is_some_and(|(generation, source)| (*generation, source.as_ref()) == item(g))
            })
        {
            return false;
        }
        self.leader = Some(leader.to_owned());
        self.members = displays
            .iter()
            .map(|g| {
                let (generation, source) = item(g);
                (g.id.clone(), (generation, source.cloned()))
            })
            .collect();
        true
    }
}

/// Advancing a shared scene and presenting this display's crop are independent.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FramePlayback {
    advance: bool,
    present: bool,
    volume: f32,
}

fn frame_playback(playing: bool, volume: f32, shared_volume: Option<f32>) -> FramePlayback {
    FramePlayback {
        advance: playing || shared_volume.is_some(),
        present: playing,
        volume: if playing {
            volume
        } else {
            shared_volume.unwrap_or(0.0)
        },
    }
}

/// A fullscreen window can mask the battery policy on the display running a shared scene.
/// Supply the still to that scene whenever a visible member of the span needs it. Actual
/// presentation and audio remain governed by each display's own policy in the host.
fn prepare_display_snapshot(
    host: &WallpaperHost,
    snapshot: &mut [(String, MonitorRuntime)],
    span_source: Option<&str>,
    spanned: impl Fn(&str) -> bool,
) -> HashMap<String, u64> {
    use truongpaper_platform::MonitorPlaybackPolicy::PausedBattery;
    let shared_still = span_source.filter(|_| {
        snapshot
            .iter()
            .any(|(id, rt)| rt.policy == PausedBattery && spanned(id))
    });
    let mut originals = HashMap::new();
    for (id, rt) in snapshot {
        if rt.photo_was_hidden(Some(rt.generation))
            && matches!(rt.active, ActiveRuntime::Photo { .. })
        {
            rt.active = ActiveRuntime::Photo { path: None };
        }
        let original = rt.generation;
        let policy = rt.policy;
        if shared_still == Some(id.as_str()) {
            rt.policy = PausedBattery;
        }
        if host.substitute_battery_photo(rt) {
            originals.insert(id.clone(), original);
        }
        rt.policy = policy;
    }
    originals
}

/// A cached battery still can predate a later Hide. Once the prepared snapshot
/// supplies a path for that exact generation, keep the decode and its texture.
/// A different outgoing generation or a cleared photo must still be cut.
fn should_cut_photo(rt: &MonitorRuntime, previous: Option<u64>) -> bool {
    rt.photo_was_hidden(previous)
        && (previous != Some(rt.generation)
            || !matches!(rt.active, ActiveRuntime::Photo { path: Some(_) }))
}

/// `AppSettings::multi_monitor_mode == "span"`.
pub fn is_span_mode(mode: &str) -> bool {
    mode == "span"
}

// ---------------------------------------------------------------------------------------------
// Pure helpers (unit tested)
// ---------------------------------------------------------------------------------------------

/// Frames per second for `AppSettings::fps_cap` (`30 | 60 | 120 | "display_native"`).
pub fn fps_for_cap(fps_cap: &serde_json::Value) -> u32 {
    match fps_cap.as_u64() {
        Some(v @ (30 | 60 | 120)) => v as u32,
        _ if fps_cap.as_str() == Some("display_native") => {
            native_fps(NATIVE_REFRESH_HZ.load(Ordering::Relaxed))
        }
        _ => DEFAULT_FPS,
    }
}

/// Frame rate for "Match display" at `refresh_hz` (0 or 1 = unknown / hardware default).
pub fn native_fps(refresh_hz: u32) -> u32 {
    match refresh_hz {
        0 | 1 => DEFAULT_FPS,
        hz => hz.min(MAX_NATIVE_FPS),
    }
}

/// Reads the highest refresh rate of the connected displays into [`NATIVE_REFRESH_HZ`].
#[cfg(target_os = "macos")]
fn update_native_refresh_rate(app: &AppHandle) {
    // NSScreen is main-thread only; `maximumFramesPerSecond` needs macOS 12.
    let dispatched = app.run_on_main_thread(|| {
        let Some(mtm) = objc2::MainThreadMarker::new() else {
            return;
        };
        if !objc2::available!(macos = 12.0) {
            return;
        }
        let best = objc2_app_kit::NSScreen::screens(mtm)
            .iter()
            .map(|screen| screen.maximumFramesPerSecond())
            .max()
            .unwrap_or(0);
        NATIVE_REFRESH_HZ.store(u32::try_from(best).unwrap_or(0), Ordering::Relaxed);
    });
    if let Err(err) = dispatched {
        tracing::debug!("display refresh rate: {err}");
    }
}

#[cfg(target_os = "windows")]
fn update_native_refresh_rate(_app: &AppHandle) {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayDevicesW, EnumDisplaySettingsW, DEVMODEW, DISPLAY_DEVICEW,
        DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, ENUM_CURRENT_SETTINGS,
    };
    let mut best = 0;
    for index in 0..32 {
        let mut device = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `device` is a properly sized out parameter.
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &mut device, 0) }.as_bool() {
            break;
        }
        if !device
            .StateFlags
            .contains(DISPLAY_DEVICE_ATTACHED_TO_DESKTOP)
        {
            continue;
        }
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `DeviceName` is NUL-terminated by the call above; `mode` is sized.
        let read = unsafe {
            EnumDisplaySettingsW(
                PCWSTR(device.DeviceName.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
            )
        };
        if read.as_bool() {
            best = best.max(mode.dmDisplayFrequency);
        }
    }
    NATIVE_REFRESH_HZ.store(best, Ordering::Relaxed);
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn update_native_refresh_rate(_app: &AppHandle) {}

/// Frame interval for `AppSettings::fps_cap`.
pub fn frame_interval(fps_cap: &serde_json::Value) -> Duration {
    Duration::from_secs_f64(1.0 / f64::from(fps_for_cap(fps_cap)))
}

/// A connected monitor in the coordinate spaces the desktop host needs.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorGeometry {
    pub id: String,
    /// Logical points, top-left origin (Quartz global space on macOS).
    pub logical: ScreenRect,
    /// Physical pixels in the virtual screen: `(x, y, width, height)`.
    pub physical: (i32, i32, u32, u32),
}

/// Display notifications can be emitted without any drawable geometry change. Recreating
/// windows in response to those notifications exposes the blank AppKit backing between frames.
pub fn surface_geometry_changed(current: &[MonitorGeometry], next: &[MonitorGeometry]) -> bool {
    !next.is_empty()
        && (current.len() != next.len()
            || current.iter().any(|old| !next.iter().any(|new| old == new)))
}

static LIVE_CACHE: Mutex<Option<(Instant, Vec<crate::commands::monitor::LiveMonitor>)>> =
    parking_lot::const_mutex(None);

/// The monitor list, queried at most once per [`LIVE_MONITORS_TTL`] and shared by the render
/// loop, the webview manager and Smart Pause (each query hops to the main thread).
pub fn live_monitors_cached(app: &AppHandle) -> Vec<crate::commands::monitor::LiveMonitor> {
    if let Some((at, list)) = LIVE_CACHE.lock().as_ref() {
        if at.elapsed() < LIVE_MONITORS_TTL {
            return list.clone();
        }
    }
    let list = live_monitors(app);
    *LIVE_CACHE.lock() = Some((Instant::now(), list.clone()));
    update_native_refresh_rate(app);
    list
}

/// Forgets the shared monitor list (a display notification arrived).
pub fn invalidate_live_monitors() {
    *LIVE_CACHE.lock() = None;
}

/// Geometry of every connected monitor (ids as in `commands::monitor::live_monitors`).
pub fn monitor_geometries(app: &AppHandle) -> Vec<MonitorGeometry> {
    live_monitors_cached(app)
        .into_iter()
        .map(|m| {
            let (x, y, w, h) = m.logical_rect();
            MonitorGeometry {
                logical: ScreenRect::new(x, y, w, h),
                physical: (m.x, m.y, m.width, m.height),
                id: m.id,
            }
        })
        .collect()
}

/// Height of the primary display in logical points (the monitor at the Quartz origin), needed
/// to convert between Cocoa (bottom-left) and Quartz (top-left) coordinates.
pub fn primary_logical_height(geoms: &[MonitorGeometry]) -> f64 {
    geoms
        .iter()
        .find(|g| g.logical.x.abs() < 0.5 && g.logical.y.abs() < 0.5)
        .or_else(|| geoms.first())
        .map_or(0.0, |g| g.logical.height)
}

/// Maps desktop windows (screen rects in Quartz points) to monitor ids by the closest matching
/// logical rect (within 2 points per edge). Each monitor id is used at most once.
pub fn match_screens_to_monitors(
    screens: &[ScreenRect],
    monitors: &[(String, ScreenRect)],
) -> Vec<Option<String>> {
    const TOLERANCE: f64 = 2.0;
    let mut used = vec![false; monitors.len()];
    screens
        .iter()
        .map(|s| {
            let best = monitors
                .iter()
                .enumerate()
                .filter(|(i, _)| !used[*i])
                .map(|(i, (_, m))| {
                    let d = [
                        (s.x - m.x).abs(),
                        (s.y - m.y).abs(),
                        (s.width - m.width).abs(),
                        (s.height - m.height).abs(),
                    ];
                    (i, d)
                })
                .filter(|(_, d)| d.iter().all(|v| *v <= TOLERANCE))
                .min_by(|a, b| {
                    let sa: f64 = a.1.iter().sum();
                    let sb: f64 = b.1.iter().sum();
                    sa.total_cmp(&sb)
                })
                .map(|(i, _)| i);
            best.map(|i| {
                used[i] = true;
                monitors[i].0.clone()
            })
        })
        .collect()
}

/// Cursor state on one monitor: normalized `[0, 1]` top-left position and the primary button.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorSample {
    pub pos: [f32; 2],
    pub left_down: bool,
}

/// Desktop cursor events between two polls: `Move` when the position changed, `Down` on a press,
/// `Up` + `Click` on a release. Leaving the monitor releases a held button without a click.
pub fn cursor_transitions(
    prev: Option<CursorSample>,
    cur: Option<CursorSample>,
) -> Vec<(WebCursorEventKind, [f32; 2])> {
    let mut out = Vec::new();
    match (prev, cur) {
        (_, Some(c)) => {
            let was_down = prev.is_some_and(|p| p.left_down);
            if prev.is_none_or(|p| p.pos != c.pos) {
                out.push((WebCursorEventKind::Move, c.pos));
            }
            if c.left_down && !was_down {
                out.push((WebCursorEventKind::Down, c.pos));
            } else if !c.left_down && was_down {
                out.push((WebCursorEventKind::Up, c.pos));
                out.push((WebCursorEventKind::Click, c.pos));
            }
        }
        (Some(p), None) if p.left_down => out.push((WebCursorEventKind::Up, p.pos)),
        _ => {}
    }
    out
}

/// SceneScript event for a desktop cursor event.
pub fn scene_cursor_kind(kind: WebCursorEventKind) -> CursorEventKind {
    match kind {
        WebCursorEventKind::Move => CursorEventKind::Move,
        WebCursorEventKind::Down => CursorEventKind::Down,
        WebCursorEventKind::Up => CursorEventKind::Up,
        WebCursorEventKind::Click => CursorEventKind::Click,
    }
}

/// Settings handed to scene embedded-video decoders.
pub fn video_settings(adj: &UniversalAdjustments) -> VideoPlaybackSettings {
    VideoPlaybackSettings {
        speed: adj.playback_speed,
        volume: adj.volume,
        muted: adj.muted,
    }
    .clamped()
}

/// Master volume for scene sound layers (`0` when muted).
pub fn scene_master_volume(adj: &UniversalAdjustments) -> f32 {
    video_settings(adj).effective_volume()
}

/// Key identifying "the same scene" across monitors.
pub fn scene_key(desc: &SceneDescriptor) -> String {
    format!("{}|{}", desc.install_dir.display(), desc.scene_file)
}

/// Whether `a` and `b` load the same scene (user property values aside, which are applied to
/// a live scene without reloading it).
pub fn same_scene(a: &SceneDescriptor, b: &SceneDescriptor) -> bool {
    a.install_dir == b.install_dir
        && a.core_assets_dir == b.core_assets_dir
        && a.scene_file == b.scene_file
        && a.content_revision == b.content_revision
}

/// Which monitor plays the sounds of each scene: for every scene key (`None` = no scene), the
/// first playing monitor showing it, or the first one showing it when all are paused (so the
/// owner does not move while everything is paused).
pub fn sound_owners(scenes: &[Option<(String, bool)>]) -> Vec<bool> {
    let owner_of = |key: &str| {
        let showing = || {
            scenes
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.as_ref().filter(|(k, _)| k == key).map(|s| (i, s.1)))
        };
        showing()
            .find(|(_, playing)| *playing)
            .or_else(|| showing().next())
            .map(|(i, _)| i)
    };
    scenes
        .iter()
        .enumerate()
        .map(|(i, s)| s.as_ref().is_some_and(|(k, _)| owner_of(k) == Some(i)))
        .collect()
}

/// Compositor uniforms for one frame: the monitor's fit / grading uniforms with the transition
/// progress, aspect ratios and time filled in.
pub fn frame_uniforms(
    base: &CompositorUniforms,
    progress: f32,
    monitor_aspect: f32,
    from_aspect: f32,
    to_aspect: f32,
    time: f32,
) -> CompositorUniforms {
    CompositorUniforms {
        progress: progress.clamp(0.0, 1.0),
        monitor_aspect,
        from_image_aspect: from_aspect,
        to_image_aspect: to_aspect,
        time,
        ..*base
    }
}

/// Field-wise equality (`CompositorUniforms` has no `PartialEq`).
fn same_uniforms(a: &CompositorUniforms, b: &CompositorUniforms) -> bool {
    let fa = [
        a.progress,
        a.monitor_aspect,
        a.from_image_aspect,
        a.to_image_aspect,
        a.zoom,
        a.offset_x,
        a.offset_y,
        a.brightness,
        a.contrast,
        a.saturation,
        a.hue_shift,
        a.span_offset_x,
        a.span_offset_y,
        a.span_scale_x,
        a.span_scale_y,
    ];
    let fb = [
        b.progress,
        b.monitor_aspect,
        b.from_image_aspect,
        b.to_image_aspect,
        b.zoom,
        b.offset_x,
        b.offset_y,
        b.brightness,
        b.contrast,
        b.saturation,
        b.hue_shift,
        b.span_offset_x,
        b.span_offset_y,
        b.span_scale_x,
        b.span_scale_y,
    ];
    fa == fb
        && a.transition_mode == b.transition_mode
        && a.from_fit_mode == b.from_fit_mode
        && a.to_fit_mode == b.to_fit_mode
}

/// Maps desktop coordinates through the same fit transform as the compositor.
fn scene_cursor_sample(
    sample: CursorSample,
    uniforms: &CompositorUniforms,
) -> Option<CursorSample> {
    // Span mode: monitor-local position -> shared canvas position (identity otherwise).
    let x = uniforms.span_offset_x + sample.pos[0] * uniforms.span_scale_x;
    let y = uniforms.span_offset_y + sample.pos[1] * uniforms.span_scale_y;
    let zoom = uniforms.zoom.max(0.05);
    let x = (x - 0.5) / zoom - uniforms.offset_x * 0.5;
    let y = (y - 0.5) / zoom - uniforms.offset_y * 0.5;
    let ratio = uniforms.monitor_aspect / uniforms.to_image_aspect.max(0.001);
    let fit = uniforms.to_fit_mode;
    let (sx, sy) = if fit == FitMode::Stretch as u32 {
        (1.0, 1.0)
    } else if fit == FitMode::Fill as u32 {
        (ratio.min(1.0), ratio.recip().min(1.0))
    } else {
        (ratio.max(1.0), ratio.recip().max(1.0))
    };
    let pos = [x * sx + 0.5, y * sy + 0.5];
    if fit == FitMode::Fill as u32 || fit == FitMode::Stretch as u32 {
        return Some(CursorSample {
            pos: pos.map(|v| v.clamp(0.0, 1.0)),
            ..sample
        });
    }
    // The backdrop outside the fitted image is not part of the interactive scene.
    pos.iter()
        .all(|v| (0.0..=1.0).contains(v))
        .then_some(CursorSample { pos, ..sample })
}

// ---------------------------------------------------------------------------------------------
// Cursor polling
// ---------------------------------------------------------------------------------------------

/// Whether to look for Explorer's desktop window again: on each of the first few calls, then
/// every 10 s. Explorer can take longer than a few tries to start at sign-in or after a crash,
/// and giving up would leave Smart Pause and cursor input off for the whole session.
pub fn desktop_lookup_due(attempts: &mut u32, last_try: &mut Option<Instant>) -> bool {
    const QUICK_TRIES: u32 = 5;
    const RETRY_EVERY: Duration = Duration::from_secs(10);
    let now = Instant::now();
    let due = *attempts < QUICK_TRIES
        || last_try.is_none_or(|t| now.saturating_duration_since(t) >= RETRY_EVERY);
    if due {
        *attempts = attempts.saturating_add(1);
        *last_try = Some(now);
    }
    due
}

/// Polls the desktop cursor for one monitor. The desktop windows ignore mouse
/// events, so positions are read from the OS.
#[derive(Default)]
pub struct CursorPoller {
    #[cfg(target_os = "windows")]
    desktop: Option<truongpaper_platform::win_desktop::DesktopHandles>,
    #[cfg(target_os = "windows")]
    setup_attempts: u32,
    #[cfg(target_os = "windows")]
    last_setup: Option<Instant>,
}

impl CursorPoller {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(target_os = "macos")]
    pub fn poll(&mut self, geoms: &[MonitorGeometry], monitor_id: &str) -> Option<CursorSample> {
        use objc2_foundation::{NSPoint, NSRect, NSSize};
        let g = geoms.iter().find(|g| g.id == monitor_id)?;
        let primary_h = primary_logical_height(geoms);
        // The Quartz <-> Cocoa flip is its own inverse.
        let cocoa = truongpaper_platform::cursor::cocoa_rect_to_quartz(g.logical, primary_h);
        let frame = NSRect::new(
            NSPoint::new(cocoa.x, cocoa.y),
            NSSize::new(cocoa.width, cocoa.height),
        );
        let (x, y, left_down) =
            truongpaper_platform::cursor::poll_desktop_cursor_macos(frame, primary_h)?;
        Some(CursorSample {
            pos: [x, y],
            left_down,
        })
    }

    /// Windows: position and left button while the desktop is under the cursor.
    #[cfg(target_os = "windows")]
    pub fn poll(&mut self, geoms: &[MonitorGeometry], monitor_id: &str) -> Option<CursorSample> {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
        use windows::Win32::UI::WindowsAndMessaging::IsWindow;
        let g = geoms.iter().find(|g| g.id == monitor_id)?;
        // Explorer restarted: the cached handles are gone, look them up again.
        // SAFETY: IsWindow accepts any handle value.
        if self
            .desktop
            .is_some_and(|d| unsafe { !IsWindow(Some(d.progman)).as_bool() })
        {
            self.desktop = None;
            self.setup_attempts = 0;
        }
        if self.desktop.is_none()
            && desktop_lookup_due(&mut self.setup_attempts, &mut self.last_setup)
        {
            // SAFETY: plain Win32 window lookups.
            self.desktop = unsafe { truongpaper_platform::win_desktop::setup_desktop_layer() };
        }
        let desktop = self.desktop.as_ref()?;
        let (x, y, w, h) = g.physical;
        let rect = RECT {
            left: x,
            top: y,
            right: x + w as i32,
            bottom: y + h as i32,
        };
        // SAFETY: handles come from setup_desktop_layer above.
        let (nx, ny, desktop_visible) =
            unsafe { truongpaper_platform::cursor::poll_desktop_cursor_win32(rect, desktop)? };
        // SAFETY: reads the async key state; the high bit means "down now".
        let left_down = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } < 0;
        desktop_visible.then_some(CursorSample {
            pos: [nx, ny],
            left_down,
        })
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    pub fn poll(&mut self, _geoms: &[MonitorGeometry], _monitor_id: &str) -> Option<CursorSample> {
        None
    }
}

// ---------------------------------------------------------------------------------------------
// Platform desktop surfaces
// ---------------------------------------------------------------------------------------------

/// A desktop surface for one monitor, created by the platform layer.
pub struct SurfaceTarget {
    pub monitor_id: String,
    pub surface: wgpu::Surface<'static>,
    /// Physical pixels.
    pub width: u32,
    pub height: u32,
    /// Backing scale (physical pixels per logical point); 1.0 where pixels are the unit.
    pub scale_factor: f32,
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{match_screens_to_monitors, MonitorGeometry, SurfaceTarget};
    use objc2::rc::Retained;
    use objc2::{class, msg_send, MainThreadMarker};
    use objc2_app_kit::{NSScreen, NSWindow};
    use std::cell::RefCell;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;
    use tauri::AppHandle;
    use truongpaper_platform::mac_desktop::{self, MacScreenEvent};
    use truongpaper_platform::ScreenRect;

    thread_local! {
        /// Desktop windows; only touched on the main thread.
        static WINDOWS: RefCell<Vec<(String, Retained<NSWindow>)>> = const { RefCell::new(Vec::new()) };
    }
    static OBSERVER_STARTED: AtomicBool = AtomicBool::new(false);
    static SCREENS_CHANGED: AtomicBool = AtomicBool::new(false);
    static SPACE_CHANGED: AtomicBool = AtomicBool::new(false);

    pub fn take_space_changed() -> bool {
        SPACE_CHANGED.swap(false, Ordering::AcqRel)
    }

    pub struct DesktopSurfaces;

    fn surface_for_window(
        instance: &wgpu::Instance,
        window: &NSWindow,
    ) -> Result<wgpu::Surface<'static>, String> {
        let view = window
            .contentView()
            .ok_or("desktop window has no content view")?;
        // Own the Metal root layer rather than let AppKit paint a backing layer under a
        // wgpu-created sublayer. Layer-hosting views keep their last presented drawable even
        // while the wallpaper is static/paused and AppKit invalidates the window.
        // Apple requires setLayer before setWantsLayer for a layer-hosting view.
        // https://developer.apple.com/documentation/appkit/nsview/wantslayer
        unsafe {
            let layer: Retained<objc2::runtime::AnyObject> = msg_send![class!(CAMetalLayer), new];
            let _: () = msg_send![&*layer, setFrame: view.bounds()];
            let _: () = msg_send![&*layer, setContentsScale: window.backingScaleFactor()];
            let _: () = msg_send![&*layer, setOpaque: true];
            let _: () = msg_send![&*view, setLayer: &*layer];
            view.setWantsLayer(true);
        }
        let ptr = NonNull::new(Retained::as_ptr(&view) as *mut std::ffi::c_void)
            .ok_or("null content view")?;
        let target = wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: wgpu::rwh::RawDisplayHandle::AppKit(
                wgpu::rwh::AppKitDisplayHandle::new(),
            ),
            raw_window_handle: wgpu::rwh::RawWindowHandle::AppKit(
                wgpu::rwh::AppKitWindowHandle::new(ptr),
            ),
        };
        // SAFETY: the window (and its content view) is retained in `WINDOWS` until
        // `teardown`, which the render thread calls only after dropping the surfaces.
        unsafe { instance.create_surface_unsafe(target) }.map_err(|e| e.to_string())
    }

    fn close_all_windows() {
        WINDOWS.with(|w| {
            for (_, window) in w.borrow_mut().drain(..) {
                window.orderOut(None);
                window.close();
            }
        });
    }

    impl DesktopSurfaces {
        pub fn new() -> Self {
            Self
        }

        pub fn create(
            &mut self,
            app: &AppHandle,
            instance: &Arc<wgpu::Instance>,
            geoms: &[MonitorGeometry],
        ) -> Vec<SurfaceTarget> {
            let (tx, rx) = mpsc::channel();
            let instance = Arc::clone(instance);
            let monitors: Vec<(String, ScreenRect)> =
                geoms.iter().map(|g| (g.id.clone(), g.logical)).collect();
            let dispatched = app.run_on_main_thread(move || {
                let Some(mtm) = MainThreadMarker::new() else {
                    let _ = tx.send(Vec::new());
                    return;
                };
                if !OBSERVER_STARTED.swap(true, Ordering::SeqCst) {
                    mac_desktop::start_screen_and_space_observer(mtm, |event| match event {
                        MacScreenEvent::ScreenParametersChanged => {
                            SCREENS_CHANGED.store(true, Ordering::SeqCst)
                        }
                        MacScreenEvent::ActiveSpaceChanged => {
                            SPACE_CHANGED.store(true, Ordering::Release)
                        }
                    });
                }
                close_all_windows();
                let primary_h = NSScreen::screens(mtm)
                    .iter()
                    .next()
                    .map_or(0.0, |s| s.frame().size.height);
                let windows = mac_desktop::create_desktop_windows_for_all_screens(mtm);
                let quartz: Vec<ScreenRect> = windows
                    .iter()
                    .map(|(_, w)| {
                        let f = w.frame();
                        truongpaper_platform::cursor::cocoa_rect_to_quartz(
                            ScreenRect::new(f.origin.x, f.origin.y, f.size.width, f.size.height),
                            primary_h,
                        )
                    })
                    .collect();
                let ids = match_screens_to_monitors(&quartz, &monitors);
                let mut out = Vec::new();
                let mut keep = Vec::new();
                for ((display_id, window), id) in windows.into_iter().zip(ids) {
                    let Some(monitor_id) = id else {
                        tracing::warn!("display {display_id} has no matching monitor id; skipped");
                        window.orderOut(None);
                        window.close();
                        continue;
                    };
                    let scale = window.backingScaleFactor().max(1.0);
                    let f = window.frame();
                    let width = (f.size.width * scale).round().max(1.0) as u32;
                    let height = (f.size.height * scale).round().max(1.0) as u32;
                    let keep_id = monitor_id.clone();
                    match surface_for_window(&instance, &window) {
                        Ok(surface) => out.push(SurfaceTarget {
                            monitor_id,
                            surface,
                            width,
                            height,
                            scale_factor: scale as f32,
                        }),
                        Err(err) => tracing::warn!("desktop surface for {monitor_id}: {err}"),
                    }
                    keep.push((keep_id, window));
                }
                WINDOWS.with(|w| w.borrow_mut().extend(keep));
                let _ = tx.send(out);
            });
            if let Err(err) = dispatched {
                tracing::warn!("could not reach the main thread for desktop windows: {err}");
                return Vec::new();
            }
            rx.recv_timeout(Duration::from_secs(10)).unwrap_or_default()
        }

        /// `true` once after display hotplug / resolution / scale changes.
        pub fn take_changed(&mut self) -> bool {
            SCREENS_CHANGED.swap(false, Ordering::SeqCst)
        }

        /// macOS recreates every window on a geometry change.
        pub const KEEPS_UNCHANGED_WINDOWS: bool = false;

        /// Notifications alone never require new windows on macOS.
        pub fn take_rebuild_required(&mut self) -> bool {
            false
        }

        pub fn recreate_except(
            &mut self,
            app: &AppHandle,
            instance: &Arc<wgpu::Instance>,
            geoms: &[MonitorGeometry],
            _keep: &[String],
        ) -> Vec<SurfaceTarget> {
            self.teardown(app);
            self.create(app, instance, geoms)
        }

        pub fn pump(&mut self) {}

        /// Shows or hides the desktop window of one display (hidden: macOS's own wallpaper).
        pub fn set_visible(&mut self, app: &AppHandle, monitor_id: &str, visible: bool) {
            let monitor_id = monitor_id.to_string();
            let _ = app.run_on_main_thread(move || {
                WINDOWS.with(|w| {
                    for (id, window) in w.borrow().iter() {
                        if *id != monitor_id {
                            continue;
                        }
                        if visible {
                            window.orderFrontRegardless();
                        } else {
                            window.orderOut(None);
                        }
                    }
                });
            });
        }

        /// Hides and releases every desktop window (call after dropping the surfaces).
        pub fn teardown(&mut self, app: &AppHandle) {
            let _ = app.run_on_main_thread(close_all_windows);
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::{MonitorGeometry, SurfaceTarget};
    use std::num::NonZeroIsize;
    use std::sync::mpsc::{channel, Receiver};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tauri::AppHandle;
    use truongpaper_platform::win_desktop::{self, DesktopLifecycleEvent};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;

    /// How often the surface windows are checked against their display's rectangle.
    const POSITION_CHECK_EVERY: Duration = Duration::from_secs(1);

    pub struct DesktopSurfaces {
        /// Monitor id, window, and the display rectangle (virtual screen) it must cover.
        hwnds: Vec<(String, HWND, RECT)>,
        events: Receiver<DesktopLifecycleEvent>,
        /// `TaskbarCreated` arrived: every window must be attached to the new desktop.
        explorer_restarted: bool,
        last_position_check: Instant,
        /// A surface window was found destroyed or detached by the periodic check: report a
        /// change so the render loop rebuilds (see [`Self::take_rebuild_required`]).
        lost_found: bool,
    }

    unsafe extern "system" fn surface_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    impl DesktopSurfaces {
        pub fn new() -> Self {
            let (tx, rx) = channel();
            if let Err(error) = win_desktop::spawn_desktop_lifecycle_watcher(tx) {
                tracing::warn!("desktop lifecycle watcher not started: {error}");
            }
            Self {
                hwnds: Vec::new(),
                events: rx,
                explorer_restarted: false,
                last_position_check: Instant::now(),
                lost_found: false,
            }
        }

        /// Windows keeps the window of a display whose geometry did not change (see
        /// [`super::windows_to_keep`]).
        pub const KEEPS_UNCHANGED_WINDOWS: bool = true;

        pub fn create(
            &mut self,
            app: &AppHandle,
            instance: &Arc<wgpu::Instance>,
            geoms: &[MonitorGeometry],
        ) -> Vec<SurfaceTarget> {
            self.create_except(app, instance, geoms, &[])
        }

        /// Destroys the windows of every display not in `keep` and creates new ones for them;
        /// the windows in `keep` stay on screen (only moved if the desktop layer moved), so
        /// those displays never show the Windows wallpaper in between. Returns surfaces for
        /// the new windows only.
        pub fn recreate_except(
            &mut self,
            app: &AppHandle,
            instance: &Arc<wgpu::Instance>,
            geoms: &[MonitorGeometry],
            keep: &[String],
        ) -> Vec<SurfaceTarget> {
            self.hwnds.retain(|(id, hwnd, _)| {
                if keep.contains(id) {
                    return true;
                }
                // SAFETY: windows created by this thread in `create`.
                unsafe {
                    let _ = DestroyWindow(*hwnd);
                }
                false
            });
            self.create_except(app, instance, geoms, keep)
        }

        /// `true` once after Explorer restarted or a surface window was destroyed behind our
        /// back (its desktop layer went away): every window must be created again.
        pub fn take_rebuild_required(&mut self) -> bool {
            let restarted = std::mem::take(&mut self.explorer_restarted);
            // SAFETY: read-only checks of window handles.
            let lost = self.hwnds.iter().any(|(_, hwnd, _)| unsafe {
                !IsWindow(Some(*hwnd)).as_bool()
                    || GetParent(*hwnd).is_ok_and(|p| !IsWindow(Some(p)).as_bool())
            });
            restarted || lost
        }

        fn create_except(
            &mut self,
            _app: &AppHandle,
            instance: &Arc<wgpu::Instance>,
            _geoms: &[MonitorGeometry],
            keep: &[String],
        ) -> Vec<SurfaceTarget> {
            let mut out = Vec::new();
            // SAFETY: Win32 window creation on this (render) thread, which also pumps its
            // messages in `pump`; handles are destroyed in `teardown`.
            unsafe {
                let Some(desktop) = win_desktop::setup_desktop_layer() else {
                    tracing::warn!("Progman/WorkerW not found; desktop renderer not attached");
                    return out;
                };
                let hinstance = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
                let class_name = w!("TruongPaperWallpaperSurface");
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(surface_wndproc),
                    hInstance: hinstance.into(),
                    lpszClassName: class_name,
                    ..Default::default()
                };
                // Fails harmlessly when the class is already registered (re-creation).
                RegisterClassExW(&wc);
                for m in win_desktop::enumerate_monitors_win32() {
                    let r = m.monitor_rect;
                    if keep.contains(&m.monitor_id) {
                        // Still drawing: only follow the desktop layer if it moved.
                        if let Some((_, hwnd, rect)) =
                            self.hwnds.iter_mut().find(|(id, _, _)| *id == m.monitor_id)
                        {
                            win_desktop::attach_hwnd_to_desktop(*hwnd, &desktop, r);
                            *rect = r;
                        }
                        continue;
                    }
                    let (width, height) = ((r.right - r.left).max(1), (r.bottom - r.top).max(1));
                    let Ok(hwnd) = CreateWindowExW(
                        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        class_name,
                        w!("TruongPaper Wallpaper"),
                        WS_POPUP,
                        r.left,
                        r.top,
                        width,
                        height,
                        None,
                        None,
                        Some(hinstance.into()),
                        None,
                    ) else {
                        continue;
                    };
                    if !win_desktop::attach_hwnd_to_desktop(hwnd, &desktop, r) {
                        let _ = DestroyWindow(hwnd);
                        continue;
                    }
                    self.hwnds.push((m.monitor_id.clone(), hwnd, r));
                    let Some(raw) = NonZeroIsize::new(hwnd.0 as isize) else {
                        continue;
                    };
                    let mut handle = wgpu::rwh::Win32WindowHandle::new(raw);
                    handle.hinstance = NonZeroIsize::new(hinstance.0 as isize);
                    let target = wgpu::SurfaceTargetUnsafe::RawHandle {
                        raw_display_handle: wgpu::rwh::RawDisplayHandle::Windows(
                            wgpu::rwh::WindowsDisplayHandle::new(),
                        ),
                        raw_window_handle: wgpu::rwh::RawWindowHandle::Win32(handle),
                    };
                    // Scenes lay out in logical points (like Retina on macOS), so report the
                    // monitor's effective DPI scale instead of 1.0.
                    let scale_factor = {
                        use windows::Win32::Graphics::Gdi::{
                            MonitorFromRect, MONITOR_DEFAULTTONEAREST,
                        };
                        use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
                        let hmon = MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST);
                        let (mut dx, mut dy) = (96u32, 96u32);
                        if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok()
                            && dx > 0
                        {
                            dx as f32 / 96.0
                        } else {
                            1.0
                        }
                    };
                    match instance.create_surface_unsafe(target) {
                        Ok(surface) => out.push(SurfaceTarget {
                            monitor_id: m.monitor_id.clone(),
                            surface,
                            width: width as u32,
                            height: height as u32,
                            scale_factor,
                        }),
                        Err(err) => {
                            tracing::warn!("desktop surface for {}: {err}", m.device_name)
                        }
                    }
                }
            }
            out
        }

        /// `true` after explorer.exe restarted (TaskbarCreated) or the display topology changed.
        pub fn take_changed(&mut self) -> bool {
            let mut changed = std::mem::take(&mut self.lost_found);
            while let Ok(event) = self.events.try_recv() {
                changed = true;
                if matches!(event, DesktopLifecycleEvent::ExplorerRestarted) {
                    self.explorer_restarted = true;
                }
            }
            changed
        }

        /// Dispatches messages for the surface windows owned by this thread, and about once a
        /// second puts back a window that Explorer moved off its display (see
        /// [`win_desktop::keep_over_monitor`]).
        pub fn pump(&mut self) {
            // SAFETY: standard message loop on the thread that created the windows.
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    let _ = DispatchMessageW(&msg);
                }
            }
            if self.last_position_check.elapsed() < POSITION_CHECK_EVERY {
                return;
            }
            self.last_position_check = Instant::now();
            // Something else (a Windows wallpaper or slideshow change on 24H2) can destroy the
            // desktop layer under the windows without any display or Explorer event.
            // SAFETY: read-only checks of window handles.
            let lost = self.hwnds.iter().any(|(_, hwnd, _)| unsafe {
                !IsWindow(Some(*hwnd)).as_bool()
                    || GetParent(*hwnd).is_ok_and(|p| !IsWindow(Some(p)).as_bool())
            });
            if lost {
                // While Explorer is down (crash or restart) there is nothing to rebuild into:
                // its TaskbarCreated message triggers the rebuild when it is back.
                // SAFETY: a plain window lookup.
                let explorer_up = unsafe {
                    FindWindowW(w!("Progman"), PCWSTR::null()).is_ok_and(|h| !h.0.is_null())
                };
                if explorer_up {
                    tracing::info!("a wallpaper surface lost its desktop window; rebuilding");
                    self.lost_found = true;
                }
                return;
            }
            for (id, hwnd, rect) in &self.hwnds {
                // SAFETY: windows created by this thread in `create`.
                if unsafe { win_desktop::keep_over_monitor(*hwnd, *rect) } {
                    tracing::info!(
                        "wallpaper window of {id} had moved off its display; moved back"
                    );
                }
            }
        }

        /// Shows or hides the surface window of one display. Hidden, Explorer's desktop
        /// window behind it paints the Windows wallpaper.
        pub fn set_visible(&mut self, _app: &AppHandle, monitor_id: &str, visible: bool) {
            for (id, hwnd, _) in &self.hwnds {
                if id != monitor_id {
                    continue;
                }
                // SAFETY: a window created by this thread in `create`.
                unsafe {
                    let _ = ShowWindow(*hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
                    if !visible {
                        if let Ok(parent) = GetParent(*hwnd) {
                            use windows::Win32::Graphics::Gdi::{
                                RedrawWindow, RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE,
                            };
                            let _ = RedrawWindow(
                                Some(parent),
                                None,
                                None,
                                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
                            );
                        }
                    }
                }
            }
        }

        pub fn teardown(&mut self, _app: &AppHandle) {
            for (_, hwnd, _) in self.hwnds.drain(..) {
                // SAFETY: windows created by this thread in `create`.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    use super::{MonitorGeometry, SurfaceTarget};
    use std::sync::Arc;
    use tauri::AppHandle;

    pub struct DesktopSurfaces;

    impl DesktopSurfaces {
        pub fn new() -> Self {
            Self
        }

        pub fn create(
            &mut self,
            _app: &AppHandle,
            _instance: &Arc<wgpu::Instance>,
            _geoms: &[MonitorGeometry],
        ) -> Vec<SurfaceTarget> {
            tracing::warn!("no desktop wallpaper host on this OS");
            Vec::new()
        }

        pub fn take_changed(&mut self) -> bool {
            false
        }

        pub const KEEPS_UNCHANGED_WINDOWS: bool = false;

        pub fn take_rebuild_required(&mut self) -> bool {
            false
        }

        pub fn recreate_except(
            &mut self,
            app: &AppHandle,
            instance: &Arc<wgpu::Instance>,
            geoms: &[MonitorGeometry],
            _keep: &[String],
        ) -> Vec<SurfaceTarget> {
            self.teardown(app);
            self.create(app, instance, geoms)
        }

        pub fn pump(&mut self) {}

        pub fn set_visible(&mut self, _app: &AppHandle, _monitor_id: &str, _visible: bool) {}

        pub fn teardown(&mut self, _app: &AppHandle) {}
    }
}

// ---------------------------------------------------------------------------------------------
// Embedded `.tex` MP4 decoders
// ---------------------------------------------------------------------------------------------

/// `MacVideoDecoder` as a [`VideoFrameSource`] (BGRA frames, row stride may be padded).
#[cfg(target_os = "macos")]
struct MacVideoSource {
    decoder: truongpaper_platform::mac_video::MacVideoDecoder,
    /// Pixel buffer handed back by the renderer after an upload, reused for the next frame.
    pool: Vec<u8>,
}

#[cfg(target_os = "macos")]
impl VideoFrameSource for MacVideoSource {
    fn latest_frame(&mut self) -> Option<truongpaper_renderer::VideoFrame> {
        let mut data = std::mem::take(&mut self.pool);
        let Some((width, height, stride)) = self.decoder.copy_latest_bgra_frame_into(&mut data)
        else {
            self.pool = data;
            return None;
        };
        Some(truongpaper_renderer::VideoFrame {
            width,
            height,
            stride,
            format: truongpaper_renderer::VideoPixelFormat::Bgra8,
            data,
        })
    }

    fn apply_settings(&mut self, settings: VideoPlaybackSettings) {
        let s = settings.clamped();
        self.decoder.set_rate(s.speed);
        self.decoder.set_volume(s.effective_volume());
        self.decoder.set_muted(s.is_effectively_muted());
    }

    fn set_paused(&mut self, paused: bool) {
        if paused {
            self.decoder.pause();
        } else {
            self.decoder.play();
        }
    }

    fn recycle_frame(&mut self, frame: truongpaper_renderer::VideoFrame) {
        self.pool = frame.data;
    }
}

/// `WinVideoDecoder` (Media Foundation `IMFMediaEngine`) as a [`VideoFrameSource`] (tightly
/// packed BGRA frames; the decoder swaps buffers with the pool, so playback does not allocate).
#[cfg(target_os = "windows")]
struct WinVideoSource {
    decoder: truongpaper_platform::win_video::WinVideoDecoder,
    /// Pixel buffer handed back by the renderer after an upload, reused for a later frame.
    pool: Vec<u8>,
}

#[cfg(target_os = "windows")]
impl VideoFrameSource for WinVideoSource {
    fn latest_frame(&mut self) -> Option<truongpaper_renderer::VideoFrame> {
        let mut data = std::mem::take(&mut self.pool);
        let Some((width, height, stride)) = self.decoder.copy_latest_bgra_frame_into(&mut data)
        else {
            self.pool = data;
            return None;
        };
        Some(truongpaper_renderer::VideoFrame {
            width,
            height,
            stride,
            format: truongpaper_renderer::VideoPixelFormat::Bgra8,
            data,
        })
    }

    fn apply_settings(&mut self, settings: VideoPlaybackSettings) {
        let s = settings.clamped();
        self.decoder.set_rate(s.speed);
        self.decoder.set_volume(s.effective_volume());
        self.decoder.set_muted(s.is_effectively_muted());
    }

    fn set_paused(&mut self, paused: bool) {
        if paused {
            self.decoder.pause();
        } else {
            self.decoder.play();
        }
    }

    fn recycle_frame(&mut self, frame: truongpaper_renderer::VideoFrame) {
        self.pool = frame.data;
    }
}

struct EmbeddedVideo {
    path: String,
    source: Box<dyn VideoFrameSource>,
    has_frame: bool,
    first_poll: Option<Instant>,
    paused: bool,
    settings: VideoPlaybackSettings,
}

/// A paused activation still needs one decoded frame. An unsupported codec must not
/// keep the renderer or its decoder polling indefinitely.
const VIDEO_STILL_TIMEOUT: Duration = Duration::from_secs(5);

impl EmbeddedVideo {
    fn new(
        path: String,
        mut source: Box<dyn VideoFrameSource>,
        adj: &UniversalAdjustments,
    ) -> Self {
        let settings = VideoPlaybackSettings {
            muted: true,
            ..video_settings(adj)
        };
        source.apply_settings(settings);
        source.set_paused(true);
        Self {
            path,
            source,
            has_frame: false,
            first_poll: None,
            paused: true,
            settings,
        }
    }

    fn configure(&mut self, paused: bool, mut settings: VideoPlaybackSettings) {
        settings.muted |= paused;
        if self.settings != settings {
            self.settings = settings;
            self.source.apply_settings(settings);
        }
        if self.paused != paused {
            self.paused = paused;
            self.source.set_paused(paused);
        }
    }

    /// Returns true only while a still needs another decoder poll.
    fn update(
        &mut self,
        visible: bool,
        paused: bool,
        mut settings: VideoPlaybackSettings,
        now: Instant,
        upload: impl FnOnce(&str, &truongpaper_renderer::VideoFrame) -> bool,
    ) -> bool {
        if !visible || !paused {
            self.first_poll = None;
        }
        let waiting = visible
            && paused
            && !self.has_frame
            && now.saturating_duration_since(*self.first_poll.get_or_insert(now))
                < VIDEO_STILL_TIMEOUT;
        settings.muted |= paused;
        self.configure(!visible || (paused && !waiting), settings);
        if self.paused {
            return false;
        }
        if let Some(frame) = self.source.latest_frame() {
            self.has_frame |= upload(&self.path, &frame);
            self.source.recycle_frame(frame);
            if paused && self.has_frame {
                self.configure(true, settings);
            }
        }
        waiting && !self.has_frame
    }
}

/// Opens a platform decoder for every embedded MP4 `.tex` of the loaded scene.
fn open_embedded_videos(
    renderer: &SceneRenderer,
    files: &HashMap<String, PathBuf>,
    adj: &UniversalAdjustments,
) -> Vec<EmbeddedVideo> {
    let paths = renderer.embedded_video_paths();
    if paths.is_empty() {
        return Vec::new();
    }
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows")),
        allow(unused_mut)
    )]
    let mut out = Vec::new();
    for path in paths {
        let Some(mp4) = files.get(&path) else {
            continue;
        };
        #[cfg(target_os = "macos")]
        match truongpaper_platform::mac_video::MacVideoDecoder::open(mp4) {
            Ok(decoder) => {
                let source = MacVideoSource {
                    decoder,
                    pool: Vec::new(),
                };
                out.push(EmbeddedVideo::new(path, Box::new(source), adj));
            }
            Err(err) => tracing::warn!("embedded video {}: {err}", mp4.display()),
        }
        // A file the installed codecs cannot decode (e.g. HEVC without the Store extension) is
        // reported and logged by the decoder thread; the texture keeps its placeholder.
        #[cfg(target_os = "windows")]
        match truongpaper_platform::win_video::WinVideoDecoder::open(mp4) {
            Ok(decoder) => {
                let source = WinVideoSource {
                    decoder,
                    pool: Vec::new(),
                };
                out.push(EmbeddedVideo::new(path, Box::new(source), adj));
            }
            Err(err) => tracing::warn!(
                "embedded video {} stays on its placeholder: {err:#}",
                mp4.display()
            ),
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = adj;
            tracing::warn!(
                "embedded video {} stays on its placeholder: no video decoder on this OS",
                mp4.display()
            );
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Per-monitor renderer
// ---------------------------------------------------------------------------------------------

struct LayerTexture {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    aspect: f32,
    /// Unique id for the compositor's bind-group / blur caches.
    id: u64,
}

// ---------------------------------------------------------------------------------------------
// Photo decode worker (keeps decoding and resizing off the render thread)
// ---------------------------------------------------------------------------------------------

enum PhotoInput {
    Path(PathBuf),
    /// Already decoded by a command; may still be larger than the display needs.
    Image(Arc<RgbaImageData>),
}

struct PhotoJob {
    monitor_id: String,
    generation: u64,
    input: PhotoInput,
    max_display: (u32, u32),
    /// Webview preview still instead of a regular photo.
    preview: bool,
}

struct PhotoDone {
    monitor_id: String,
    generation: u64,
    preview: bool,
    result: Result<Arc<RgbaImageData>, String>,
}

fn run_photo_job(job: PhotoJob) -> PhotoDone {
    let PhotoJob {
        monitor_id,
        generation,
        input,
        max_display,
        preview,
    } = job;
    let result = match input {
        PhotoInput::Image(img) => Ok(img),
        PhotoInput::Path(path) => {
            crate::commands::photo::decode_photo_for_display(true, &path, Some(max_display))
                .and_then(|img| {
                    img.ok_or_else(|| format!("photo {} was not decoded", path.display()))
                })
        }
    }
    .map(|img| downscale_for_display(img, max_display));
    PhotoDone {
        monitor_id,
        generation,
        preview,
        result,
    }
}

/// Newest job per `(monitor, preview)`: a burst of applies decodes only the last photo.
fn coalesce_jobs(jobs: Vec<PhotoJob>) -> Vec<PhotoJob> {
    let mut out: Vec<PhotoJob> = Vec::new();
    for job in jobs {
        match out
            .iter_mut()
            .find(|j| j.monitor_id == job.monitor_id && j.preview == job.preview)
        {
            Some(slot) => *slot = job,
            None => out.push(job),
        }
    }
    out
}

/// Hands freed heap pages back to macOS. After a large scene or photo is dropped, the system
/// allocator keeps its empty pages (over 200 MB was measured), and Activity Monitor counts
/// them against TruongPaper until something else needs the memory.
fn release_free_memory() {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: a null zone means "all zones", and a goal of 0 means "as much as possible".
        unsafe {
            malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
}

/// Waits for the GPU so wgpu destroys the dropped textures and buffers, then returns the freed
/// heap pages. Without the poll the relief runs before the device side is released.
fn release_gpu_and_heap(device: &wgpu::Device) {
    device.poll(wgpu::Maintain::Wait);
    release_free_memory();
}

struct PhotoWorker {
    jobs: mpsc::Sender<PhotoJob>,
    done: mpsc::Receiver<PhotoDone>,
}

impl PhotoWorker {
    fn spawn(host: Arc<WallpaperHost>) -> Option<Self> {
        let (jobs, job_rx) = mpsc::channel::<PhotoJob>();
        let (done_tx, done) = mpsc::channel::<PhotoDone>();
        std::thread::Builder::new()
            .name("truongpaper-photo-decode".into())
            .spawn(move || {
                while let Ok(first) = job_rx.recv() {
                    let mut batch = vec![first];
                    batch.extend(job_rx.try_iter());
                    for job in coalesce_jobs(batch) {
                        if done_tx.send(run_photo_job(job)).is_err() {
                            return;
                        }
                        host.wake();
                    }
                }
            })
            .ok()?;
        Some(Self { jobs, done })
    }

    fn submit(&self, job: PhotoJob) {
        if self.jobs.send(job).is_err() {
            tracing::warn!("photo decode worker is gone");
        }
    }

    fn drain(&self) -> Vec<PhotoDone> {
        self.done.try_iter().collect()
    }
}

// ---------------------------------------------------------------------------------------------
// Scene load worker (CPU stage of a scene load, off the shared render thread)
// ---------------------------------------------------------------------------------------------

struct SceneJob {
    monitor_id: String,
    generation: u64,
    desc: SceneDescriptor,
    monitor_size: [f32; 2],
    /// The device samples BC textures, so DXT blocks are uploaded without decoding.
    bc_textures: bool,
    /// Keys the scene's saved `localStorage`.
    wallpaper_id: Option<String>,
}

/// CPU half of a scene: the mounted VFS and the runtime (graph + script context). The GPU half
/// is built from it on the render thread by [`finish_scene_gpu`].
struct SceneCpu {
    vfs: WeVirtualFileSystem,
    runtime: SceneRuntime,
    /// Textures decoded on the worker; the render thread only uploads them.
    textures: truongpaper_renderer::PredecodedTextures,
    video_files: HashMap<String, PathBuf>,
}

/// Newest scene generation per monitor, shared with the load worker so a superseded job can
/// stop between stages.
#[derive(Clone, Default)]
struct LatestGenerations(Arc<parking_lot::Mutex<HashMap<String, u64>>>);

impl LatestGenerations {
    fn note(&self, monitor: &str, generation: u64) {
        self.0.lock().insert(monitor.to_string(), generation);
    }

    /// Unknown monitors count as current (jobs built outside the host, such as in tests).
    fn is_current(&self, monitor: &str, generation: u64) -> bool {
        self.0.lock().get(monitor).is_none_or(|g| *g == generation)
    }

    /// Forgets monitors that are gone. A job still queued for one counts as current again
    /// (unknown monitor); the host discards its result because the monitor no longer exists.
    fn retain_monitors(&self, live: &[String]) {
        self.0.lock().retain(|id, _| live.contains(id));
    }
}

/// Frees big discarded values (stale scene loads) on a background thread so dropping them
/// never stalls the render thread.
fn discard<T: Send + 'static>(value: T) {
    type Garbage = Box<dyn std::any::Any + Send>;
    static REAPER: std::sync::OnceLock<Option<std::sync::Mutex<mpsc::Sender<Garbage>>>> =
        std::sync::OnceLock::new();
    let reaper = REAPER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Garbage>();
        std::thread::Builder::new()
            .name("truongpaper-reaper".into())
            .spawn(move || {
                while let Ok(item) = rx.recv() {
                    drop(item);
                }
            })
            .ok()
            .map(|_| std::sync::Mutex::new(tx))
    });
    match reaper {
        Some(tx) => {
            if let Ok(tx) = tx.lock() {
                // A failed send hands the value back inside the error and drops it here.
                let _ = tx.send(Box::new(value));
            }
        }
        None => drop(value),
    }
}

struct SceneDone {
    monitor_id: String,
    generation: u64,
    desc: SceneDescriptor,
    result: Result<SceneCpu, String>,
}

/// VFS mount, `SceneGraph::load`, script init and texture decode: everything that needs no GPU.
/// Returns `None` when `is_current` reports the job superseded between stages.
fn run_scene_job(job: SceneJob, is_current: &(dyn Fn() -> bool + Sync)) -> Option<SceneDone> {
    let SceneJob {
        monitor_id,
        generation,
        desc,
        monitor_size,
        bc_textures,
        wallpaper_id,
    } = job;
    let started = std::time::Instant::now();
    if !is_current() {
        return None;
    }
    let vfs = WeVirtualFileSystem::mount(desc.install_dir.clone(), desc.core_assets_dir.clone());
    if !is_current() {
        return None;
    }
    let storage = wallpaper_id
        .as_deref()
        .and_then(|id| ScriptStorage::for_wallpaper(id, &monitor_id));
    let runtime = SceneRuntime::load_with_storage(
        &vfs,
        &desc.scene_file,
        Some(&desc.user_properties_json),
        monitor_size,
        storage,
    );
    let result = match runtime {
        Ok(runtime) => {
            if !is_current() {
                discard(runtime);
                return None;
            }
            let decode_started = std::time::Instant::now();
            let (textures, video_files) = truongpaper_renderer::PredecodedTextures::for_wallpaper(
                &vfs,
                runtime.graph(),
                is_current,
                bc_textures,
                &desc.install_dir,
            );
            tracing::debug!(
                "scene {}: worker stage {:?} (texture decode {:?}, {} textures)",
                desc.scene_file,
                started.elapsed(),
                decode_started.elapsed(),
                textures.len()
            );
            if !is_current() {
                discard((runtime, textures));
                return None;
            }
            Ok(SceneCpu {
                vfs,
                runtime,
                textures,
                video_files,
            })
        }
        Err(err) => Err(err.to_string()),
    };
    Some(SceneDone {
        monitor_id,
        generation,
        desc,
        result,
    })
}

/// Newest job per monitor: a burst of clicks loads only the last scene.
fn coalesce_scene_jobs(jobs: Vec<SceneJob>) -> Vec<SceneJob> {
    let mut out: Vec<SceneJob> = Vec::new();
    for job in jobs {
        match out.iter_mut().find(|j| j.monitor_id == job.monitor_id) {
            Some(slot) => *slot = job,
            None => out.push(job),
        }
    }
    out
}

struct SceneLoadWorker {
    jobs: mpsc::Sender<SceneJob>,
    done: mpsc::Receiver<SceneDone>,
    latest: LatestGenerations,
}

impl SceneLoadWorker {
    fn spawn(host: Arc<WallpaperHost>) -> Option<Self> {
        let (jobs, job_rx) = mpsc::channel::<SceneJob>();
        let (done_tx, done) = mpsc::channel::<SceneDone>();
        let latest = LatestGenerations::default();
        let worker_latest = latest.clone();
        std::thread::Builder::new()
            .name("truongpaper-scene-load".into())
            .spawn(move || {
                let mut pending: Vec<SceneJob> = Vec::new();
                loop {
                    if pending.is_empty() {
                        match job_rx.recv() {
                            Ok(job) => pending.push(job),
                            Err(_) => return,
                        }
                    }
                    // Jobs that arrived while the last one ran: only the newest per monitor
                    // survives, and jobs the host has already replaced are skipped.
                    pending.extend(job_rx.try_iter());
                    let mut pending_now = coalesce_scene_jobs(std::mem::take(&mut pending));
                    pending_now.retain(|j| worker_latest.is_current(&j.monitor_id, j.generation));
                    if pending_now.is_empty() {
                        continue;
                    }
                    let job = pending_now.remove(0);
                    pending = pending_now;
                    let (monitor_id, generation, desc) =
                        (job.monitor_id.clone(), job.generation, job.desc.clone());
                    let is_current = || worker_latest.is_current(&monitor_id, generation);
                    let done = catch_unwind(AssertUnwindSafe(|| run_scene_job(job, &is_current)))
                        .unwrap_or_else(|_| {
                            Some(SceneDone {
                                monitor_id: monitor_id.clone(),
                                generation,
                                desc,
                                result: Err("scene loader panicked".into()),
                            })
                        });
                    let Some(done) = done else {
                        tracing::debug!("scene load for {monitor_id} superseded; stopped early");
                        continue;
                    };
                    if done_tx.send(done).is_err() {
                        return;
                    }
                    host.wake();
                }
            })
            .ok()?;
        Some(Self { jobs, done, latest })
    }

    /// Tells the worker which generation each monitor now wants.
    fn note_generation(&self, monitor: &str, generation: u64) {
        self.latest.note(monitor, generation);
    }

    /// Prunes the generation table to the monitors that still exist.
    fn retain_monitors(&self, live: &[String]) {
        self.latest.retain_monitors(live);
    }

    fn submit(&self, job: SceneJob) {
        self.latest.note(&job.monitor_id, job.generation);
        if self.jobs.send(job).is_err() {
            tracing::warn!("scene load worker is gone");
        }
    }

    fn drain(&self) -> Vec<SceneDone> {
        self.done.try_iter().collect()
    }
}

struct SceneState {
    wallpaper_id: Option<String>,
    desc: SceneDescriptor,
    runtime: SceneRuntime,
    renderer: SceneRenderer,
    vfs: WeVirtualFileSystem,
    _target: wgpu::Texture,
    render_view: wgpu::TextureView,
    /// Shared with the other displays of a span (see [`SpanSource`]).
    sample_view: Arc<wgpu::TextureView>,
    /// Display (or span canvas) pixel size the target was sized for.
    render_px: (u32, u32),
    /// Cache id of `sample_view` (compositor bind group).
    view_id: u64,
    /// Changes whenever the scene texture got new pixels (fit-blur is recomputed only then).
    content_serial: u64,
    aspect: f32,
    /// Only the sound owner (see [`sound_owners`]) opens an audio output and plays the scene's
    /// sound layers / embedded-video audio, so a scene on several monitors is heard once.
    sounds: Option<truongpaper_audio::SceneSoundPlayer>,
    sound_owner: bool,
    /// Master volume the sound layers were last set to (`0` = stopped: muted or paused).
    sound_volume: Option<f32>,
    videos: Vec<EmbeddedVideo>,
    video_settings: VideoPlaybackSettings,
    /// Details panel playback speed: scales scene time (animations, particles, scripts).
    speed: f32,
    rng: SoundRng,
    last_cursor: Option<CursorSample>,
    last_frame: Instant,
    has_frame: bool,
    paused: bool,
    diag: DiagState,
    /// `SceneGraph::render_epoch` at the last `SceneRenderer::load`.
    loaded_epoch: u64,
    /// When the last property-triggered reload ran (for the debounce).
    last_reload: Option<Instant>,
    /// An epoch change is waiting for the debounce to elapse.
    reload_pending: bool,
}

/// Minimum gap between property-triggered scene reloads.
const PROPERTY_RELOAD_DEBOUNCE: Duration = Duration::from_millis(150);

/// True when a property reload may run now.
fn reload_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= PROPERTY_RELOAD_DEBOUNCE)
}

/// Diagnostics bookkeeping of one loaded scene.
#[derive(Default)]
struct DiagState {
    /// Warnings collected while loading GPU resources.
    load_warnings: Vec<String>,
    /// Last list emitted as `wallpaper://diagnostics`.
    last_sent: Vec<String>,
    /// 0 = nothing emitted yet, 1 = waiting for the settle time, 2 = done.
    stage: u8,
}

impl SceneState {
    /// Applies changed user properties: bound values and scripts update live; when a changed
    /// property feeds an effect / bloom binding (baked into GPU plans) the renderer reloads in
    /// place. Decoded textures stay on the GPU ([`SceneRenderer::reload`]) and reloads are
    /// debounced, so dragging a slider does not rebuild the scene on every event.
    fn apply_properties(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, json: &str) {
        if let Err(err) = self.runtime.apply_user_properties(json) {
            tracing::warn!("scene {}: property update: {err}", self.desc.scene_file);
            return;
        }
        self.has_frame = false;
        self.flush_pending_reload(device, queue);
    }

    /// Runs the property reload when the graph changed and the debounce has elapsed. Returns
    /// `true` while a reload is still waiting (the host keeps ticking until it ran).
    fn flush_pending_reload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) -> bool {
        let epoch = self.runtime.graph().render_epoch();
        if epoch == self.loaded_epoch {
            self.reload_pending = false;
            return false;
        }
        let now = Instant::now();
        if !reload_due(self.last_reload, now) {
            self.reload_pending = true;
            return true;
        }
        self.reload_pending = false;
        self.loaded_epoch = epoch;
        self.last_reload = Some(now);
        self.has_frame = false;
        let warnings = self
            .renderer
            .reload(device, queue, &self.vfs, self.runtime.graph());
        if std::env::var_os("TRUONGPAPER_PROBE_RELOAD").is_some() {
            tracing::info!(
                "scene {}: property reload took {:?}",
                self.desc.scene_file,
                now.elapsed()
            );
        }
        self.runtime.add_diagnostics(self.renderer.diagnostics());
        self.diag.load_warnings = warnings;
        false
    }

    /// Load warnings plus whatever the scene runtime reports.
    fn diagnostics(&self) -> Vec<String> {
        let mut out = self.diag.load_warnings.clone();
        for msg in self.runtime.diagnostics() {
            if !out.contains(&msg) {
                out.push(msg);
            }
        }
        out
    }

    fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        self.runtime.set_paused(paused);
        // Pausing closes the audio output but keeps each sound's position; the next
        // `apply_adjustments` after resuming continues them where they were.
        if paused {
            if let Some(sounds) = &mut self.sounds {
                sounds.set_master_volume(0.0);
            }
        }
        self.sound_volume = None;
        if paused {
            for v in &mut self.videos {
                v.configure(true, self.video_settings);
                if !v.has_frame && self.renderer.video_in_use(self.runtime.graph(), &v.path) {
                    self.has_frame = false;
                }
            }
        }
        // No catch-up step after a pause.
        self.last_frame = Instant::now();
    }

    /// Creates (owner) or releases (non-owner) the scene's sound player; the audio output only
    /// opens once there is something to hear. The next [`Self::apply_adjustments`] (re)starts
    /// the sound layers and re-applies the embedded-video mute state.
    fn set_sound_owner(&mut self, owner: bool) {
        if self.sound_owner == owner {
            return;
        }
        self.sound_owner = owner;
        if owner {
            if self.sounds.is_none() {
                self.sounds = Some(truongpaper_audio::SceneSoundPlayer::new());
            }
        } else if let Some(mut sounds) = self.sounds.take() {
            sounds.stop_all();
        }
        self.sound_volume = None;
    }

    /// Applies volume / mute / speed changes to the sound layers and embedded videos.
    fn apply_adjustments(&mut self, adj: &UniversalAdjustments) {
        let volume = if self.sound_owner && !self.paused {
            scene_master_volume(adj)
        } else {
            0.0
        };
        if self.sound_volume != Some(volume) {
            self.sound_volume = Some(volume);
            if let Some(sounds) = &mut self.sounds {
                if sounds.has_started() {
                    // `0` closes the output; a later volume continues the sounds where they were.
                    sounds.set_master_volume(volume);
                } else if volume > 0.0 {
                    // Plans carry each layer's own volume; the master is applied on the handles.
                    let plans = self.runtime.sound_plans(&self.vfs, 1.0, &mut self.rng);
                    sounds.play_plans_with_master(&self.vfs, plans, volume);
                }
            }
        }
        self.speed = truongpaper_renderer::clamp_playback_speed(adj.playback_speed);
        let mut settings = video_settings(adj);
        settings.muted |= !self.sound_owner || self.paused;
        if settings != self.video_settings && settings.is_effectively_muted() {
            for v in &mut self.videos {
                v.configure(v.paused, settings);
            }
        }
        self.video_settings = settings;
    }
}

impl SceneState {
    /// Runs the sound-layer actions scripts asked for and hands the real playing state back to
    /// their `isPlaying()`. Only the sound owner plays; elsewhere the actions are only
    /// remembered by the runtime for the start of the scene's sounds. While muted or paused the
    /// actions apply to the suspended sounds.
    fn sync_script_sounds(&mut self) {
        let cmds = self.runtime.take_sound_commands();
        let Some(volume) = self.sound_volume else {
            return;
        };
        let Some(sounds) = self.sounds.as_mut().filter(|s| s.has_started()) else {
            return;
        };
        for cmd in cmds {
            match cmd {
                SoundCommand::Play(key) => {
                    // Already playing: keep it (no restart each call).
                    if sounds.is_layer_playing(&key) || sounds.resume_layer(&key) {
                        continue;
                    }
                    sounds.stop_layer(&key);
                    if let Some(plan) = self.runtime.sound_plan(&self.vfs, &key, 1.0, &mut self.rng)
                    {
                        sounds.play_plans_with_master(&self.vfs, vec![plan], volume);
                    }
                }
                SoundCommand::Stop(key) => {
                    sounds.stop_layer(&key);
                }
                SoundCommand::Pause(key) => sounds.pause_layer(&key),
                SoundCommand::Volume(key, v) => sounds.set_layer_volume(&key, v),
            }
        }
        // Finished one-shots release the audio output.
        sounds.prune();
        if volume > 0.0 {
            self.runtime
                .update_sound_states(|key| sounds.is_layer_playing(key));
        }
    }
}

enum Content {
    /// Nothing loaded (no source yet, webview / application wallpaper, or load failure).
    None,
    Photo,
    WebviewPreview,
    Scene(Box<SceneState>),
    /// Span mode: this display shows its crop of the span leader's scene texture.
    SpanScene(SpanScene),
}

/// The span leader's scene texture as a follower display sees it.
struct SpanScene {
    view: Arc<wgpu::TextureView>,
    view_id: u64,
    /// The leader's `content_serial`: changes whenever the scene drew new pixels.
    serial: u64,
    /// `serial` at this display's last present.
    drawn: Option<u64>,
    aspect: f32,
}

/// What the span leader shows this pass. The other spanned displays draw their crop of it
/// instead of loading and running their own copy of the scene or photo.
enum SpanSource {
    Scene {
        view: Arc<wgpu::TextureView>,
        view_id: u64,
        serial: u64,
        aspect: f32,
    },
    Photo {
        preview: bool,
        from: Option<Arc<LayerTexture>>,
        to: Option<Arc<LayerTexture>>,
        transition_started: Option<Instant>,
        awaiting: Option<u64>,
    },
    Empty {
        failed: bool,
    },
}

struct MonitorRenderer {
    monitor_id: String,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    scale_factor: f32,
    compositor: CompositorPipeline,
    generation: Option<u64>,
    content: Content,
    from: Option<Arc<LayerTexture>>,
    to: Option<Arc<LayerTexture>>,
    transition_started: Option<Instant>,
    last_uniforms: Option<CompositorUniforms>,
    dirty: bool,
    /// Span mode on a display other than the leader: content comes from [`SpanSource`].
    following: bool,
    was_rendering: bool,
    started: Instant,
    /// The last scene load failed and nothing could be kept: show black.
    load_failed: bool,
    /// Scene load error waiting to be emitted as `wallpaper://error`.
    pending_error: Option<WallpaperErrorPayload>,
    /// A photo for this generation is being decoded on the worker; the previous frame stays.
    awaiting_photo: Option<u64>,
    /// The CPU half of the scene for this generation is loading on the worker; the previous
    /// content stays on screen (shares `awaiting_photo` as the "load pending" marker).
    ready_scene: Option<SceneDone>,
    /// The last acquire failed: the loop retries soon instead of idling.
    stalled: bool,
    /// A scene was replaced by something else: tell the UI to drop its diagnostics.
    diag_clear: Option<Option<String>>,
    /// The display is set to "No wallpaper": its surface window is hidden.
    hidden: bool,
    /// Clock / album / EXIF caption over photos (built on first use).
    overlay: Option<truongpaper_renderer::PhotoOverlay>,
    /// Caption text wanted for the next photo frame.
    overlay_text: Option<truongpaper_renderer::OverlayText>,
}

/// Renderer state that survives a surface rebuild of an unchanged display.
struct Carry {
    generation: Option<u64>,
    content: Content,
    from: Option<Arc<LayerTexture>>,
    to: Option<Arc<LayerTexture>>,
    transition_started: Option<Instant>,
    last_uniforms: Option<CompositorUniforms>,
    started: Instant,
    awaiting_photo: Option<u64>,
}

/// Prefers an sRGB swapchain format (photos are uploaded as `Rgba8UnormSrgb`).
fn pick_surface_format(caps: &wgpu::SurfaceCapabilities) -> Option<wgpu::TextureFormat> {
    caps.formats
        .iter()
        .copied()
        .find(|f| f.is_srgb())
        .or_else(|| caps.formats.first().copied())
}

impl MonitorRenderer {
    fn new(
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        target: SurfaceTarget,
        multi_display: bool,
    ) -> Option<Self> {
        let caps = target.surface.get_capabilities(adapter);
        let Some(format) = pick_surface_format(&caps) else {
            tracing::warn!(
                "surface for {} is not supported by the adapter",
                target.monitor_id
            );
            return None;
        };
        let alpha_mode = if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
            wgpu::CompositeAlphaMode::Opaque
        } else {
            caps.alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto)
        };
        let max = device.limits().max_texture_dimension_2d;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: target.width.clamp(1, max),
            height: target.height.clamp(1, max),
            present_mode: pick_present_mode(&caps.present_modes, multi_display),
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: vec![],
        };
        target.surface.configure(device, &config);
        let compositor = CompositorPipeline::new(device, format, config.width, config.height);
        Some(Self {
            scale_factor: target.scale_factor.max(1.0),
            monitor_id: target.monitor_id,
            surface: target.surface,
            config,
            compositor,
            generation: None,
            content: Content::None,
            from: None,
            to: None,
            transition_started: None,
            last_uniforms: None,
            dirty: true,
            following: false,
            was_rendering: false,
            started: Instant::now(),
            load_failed: false,
            pending_error: None,
            awaiting_photo: None,
            ready_scene: None,
            stalled: false,
            diag_clear: None,
            hidden: false,
            overlay: None,
            overlay_text: None,
        })
    }

    /// Detaches the GPU content (scene / photo textures are device-level, not surface-bound) and
    /// drops the surface, so the platform windows can be rebuilt without reloading the scene.
    fn into_carry(self) -> Carry {
        let Self {
            generation,
            content,
            from,
            to,
            transition_started,
            last_uniforms,
            started,
            awaiting_photo,
            ..
        } = self;
        Carry {
            generation,
            content,
            from,
            to,
            transition_started,
            last_uniforms,
            started,
            awaiting_photo,
        }
    }

    fn restore(&mut self, carry: Carry) {
        self.generation = carry.generation;
        self.content = carry.content;
        self.from = carry.from;
        self.to = carry.to;
        self.transition_started = carry.transition_started;
        self.last_uniforms = carry.last_uniforms;
        self.started = carry.started;
        self.awaiting_photo = carry.awaiting_photo;
        self.dirty = true;
    }

    /// Scene diagnostics to emit now: once after load and once after the first seconds of frames,
    /// each only when non-empty and changed.
    fn take_diagnostics(&mut self) -> Option<WallpaperDiagnosticsPayload> {
        if let Some(wallpaper_id) = self.diag_clear.take() {
            return Some(WallpaperDiagnosticsPayload {
                monitor_id: self.monitor_id.clone(),
                wallpaper_id,
                messages: Vec::new(),
            });
        }
        let Content::Scene(scene) = &mut self.content else {
            return None;
        };
        let first = match scene.diag.stage {
            0 => {
                scene.diag.stage = 1;
                true
            }
            1 if scene.runtime.elapsed() >= DIAGNOSTICS_SETTLE_SECS => {
                scene.diag.stage = 2;
                false
            }
            _ => return None,
        };
        let current = scene.diagnostics();
        // Every new load replaces the UI's list (an empty list clears the previous scene's
        // messages); the settle snapshot only adds when something new showed up.
        let messages = if first {
            current
        } else {
            diagnostics_to_emit(&current, &scene.diag.last_sent)?
        };
        scene.diag.last_sent = messages.clone();
        Some(WallpaperDiagnosticsPayload {
            monitor_id: self.monitor_id.clone(),
            wallpaper_id: scene.wallpaper_id.clone(),
            messages,
        })
    }

    fn monitor_aspect(&self) -> f32 {
        self.config.width.max(1) as f32 / self.config.height.max(1) as f32
    }

    /// Tells the crash-loop guard which scene this monitor is about to load or draw.
    fn mark_current(&self) {
        with_faults(|l| match &self.content {
            Content::Scene(scene) => l.set_current(Some(&scene_key(&scene.desc))),
            _ => l.set_current(None),
        });
    }

    /// What this display shows, for the other displays of a span to draw their crop of.
    fn span_source(&self) -> SpanSource {
        match &self.content {
            Content::Scene(scene) if !scene.has_frame => SpanSource::Empty { failed: false },
            Content::Scene(scene) => SpanSource::Scene {
                view: Arc::clone(&scene.sample_view),
                view_id: scene.view_id,
                serial: scene.content_serial,
                aspect: scene.aspect,
            },
            Content::Photo | Content::WebviewPreview => SpanSource::Photo {
                preview: matches!(self.content, Content::WebviewPreview),
                from: self.from.clone(),
                to: self.to.clone(),
                transition_started: self.transition_started,
                awaiting: self.awaiting_photo,
            },
            Content::None | Content::SpanScene(_) => SpanSource::Empty {
                failed: self.load_failed,
            },
        }
    }

    /// Span mode on a display other than the leader: drops its own scene / photo and any load
    /// in flight; [`Self::follow_span`] then shows the leader's content.
    fn start_following(&mut self, device: &wgpu::Device, scene_worker: &SceneLoadWorker) {
        if self.following {
            return;
        }
        self.following = true;
        let had_scene = matches!(self.content, Content::Scene(_));
        if let Content::Scene(old) = &self.content {
            self.diag_clear = Some(old.wallpaper_id.clone());
        }
        self.content = Content::None;
        self.from = None;
        self.to = None;
        self.transition_started = None;
        self.compositor.invalidate_caches();
        // `None` makes the display load its own source again once span mode ends.
        self.generation = None;
        self.awaiting_photo = None;
        self.load_failed = false;
        self.dirty = true;
        if let Some(stale) = self.ready_scene.take() {
            discard(stale);
        }
        // No generation matches: a scene load still running for this display stops early.
        scene_worker.note_generation(&self.monitor_id, u64::MAX);
        if had_scene {
            release_gpu_and_heap(device);
        }
    }

    /// Takes over what the span leader shows this pass (its scene texture or photo layers,
    /// shared, not copied).
    fn follow_span(&mut self, source: &SpanSource) {
        match source {
            SpanSource::Scene {
                view,
                view_id,
                serial,
                aspect,
            } => {
                match &mut self.content {
                    Content::SpanScene(s) if s.view_id == *view_id => s.serial = *serial,
                    _ => {
                        self.content = Content::SpanScene(SpanScene {
                            view: Arc::clone(view),
                            view_id: *view_id,
                            serial: *serial,
                            drawn: None,
                            aspect: *aspect,
                        });
                        self.from = None;
                        self.to = None;
                        self.transition_started = None;
                        self.compositor.invalidate_caches();
                        self.dirty = true;
                    }
                }
                self.load_failed = false;
            }
            SpanSource::Photo {
                preview,
                from,
                to,
                transition_started,
                awaiting,
            } => {
                let same_kind = matches!(
                    (&self.content, preview),
                    (Content::Photo, false) | (Content::WebviewPreview, true)
                );
                let id = |layer: &Option<Arc<LayerTexture>>| layer.as_ref().map(|l| l.id);
                if !same_kind || id(&self.to) != id(to) || id(&self.from) != id(from) {
                    self.compositor.invalidate_caches();
                    self.dirty = true;
                }
                self.content = if *preview {
                    Content::WebviewPreview
                } else {
                    Content::Photo
                };
                self.from = from.clone();
                self.to = to.clone();
                self.transition_started = *transition_started;
                self.awaiting_photo = *awaiting;
                self.load_failed = false;
            }
            SpanSource::Empty { failed } => {
                if !matches!(self.content, Content::None) {
                    self.content = Content::None;
                    self.from = None;
                    self.to = None;
                    self.transition_started = None;
                    self.compositor.invalidate_caches();
                    self.dirty = true;
                }
                if self.load_failed != *failed {
                    self.load_failed = *failed;
                    self.dirty = true;
                }
            }
        }
    }

    /// Drops the scene and shows the failure state (black surface plus the error card), as for
    /// a scene that failed to load. The scene is not restored again.
    fn fail_scene(&mut self, device: &wgpu::Device, rt: Option<&MonitorRuntime>, message: String) {
        let had_scene = matches!(self.content, Content::Scene(_));
        self.content = Content::None;
        self.load_failed = true;
        self.dirty = true;
        self.pending_error = Some(WallpaperErrorPayload {
            monitor_id: self.monitor_id.clone(),
            wallpaper_id: rt.and_then(|r| r.wallpaper_id.clone()),
            message,
        });
        if had_scene {
            release_gpu_and_heap(device);
        }
    }

    /// (Re)loads the monitor content when the host generation changed.
    fn sync_content(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        host: &WallpaperHost,
        workers: (&PhotoWorker, &SceneLoadWorker),
        RenderSize {
            max_display,
            display_px,
            render_px,
        }: RenderSize,
        rt: Option<&MonitorRuntime>,
    ) {
        let (worker, scene_worker) = workers;
        let generation = rt.map_or(0, |r| r.generation);
        let cut_photo = matches!(self.content, Content::Photo)
            && rt.is_some_and(|r| should_cut_photo(r, self.generation))
            && (self.awaiting_photo.is_some() || self.to.is_some() || self.from.is_some());
        // A scene sized for another display size (span turned on or off) loads again, once:
        // the old one keeps running while the new one loads.
        let resized = matches!(&self.content, Content::Scene(s) if s.render_px != render_px)
            && self.awaiting_photo != Some(generation);
        if self.generation == Some(generation) && !resized && !cut_photo {
            return;
        }
        if let Some(ActiveRuntime::Webview {
            label,
            preview_path: Some(_),
            ..
        }) = rt.map(|runtime| &runtime.active)
        {
            if !crate::wallpaper_webview::can_show_preview(label) {
                return;
            }
        }
        self.generation = Some(generation);
        self.dirty = true;
        self.load_failed = false;
        self.pending_error = None;
        let active = rt.map(|r| r.active.clone()).unwrap_or_default();
        self.awaiting_photo = None;
        if let Some(stale) = self.ready_scene.take() {
            discard(stale);
        }
        scene_worker.note_generation(&self.monitor_id, generation);
        if matches!(self.content, Content::Scene(_)) && !matches!(active, ActiveRuntime::Scene(_)) {
            if let Content::Scene(old) = &self.content {
                self.diag_clear = Some(old.wallpaper_id.clone());
            }
        }
        match active {
            ActiveRuntime::Photo { path } => {
                let was_photo = matches!(self.content, Content::Photo);
                // A Web/Video still is a real picture: fade from it instead of from black.
                let was_preview = matches!(self.content, Content::WebviewPreview);
                self.content = Content::Photo;
                if !was_photo || path.is_none() || cut_photo {
                    self.from = None;
                    self.transition_started = None;
                    if !was_preview || path.is_none() {
                        self.to = None;
                    }
                    self.compositor.invalidate_caches();
                    release_gpu_and_heap(device);
                }
                let pending = host.take_pending_photo(&self.monitor_id, generation);
                let input = match (pending, path) {
                    (Some(img), Some(_)) => Some(PhotoInput::Image(img)),
                    (None, Some(path)) => Some(PhotoInput::Path(path)),
                    (_, None) => None,
                };
                let Some(input) = input else {
                    return;
                };
                // The previous frame stays on screen until the worker delivers this one.
                self.awaiting_photo = Some(generation);
                worker.submit(PhotoJob {
                    monitor_id: self.monitor_id.clone(),
                    generation,
                    input,
                    max_display,
                    preview: false,
                });
            }
            ActiveRuntime::Scene(desc) => {
                self.from = None;
                self.to = None;
                self.transition_started = None;
                // Re-applying / restoring the scene already on screen keeps it running; only
                // changed user properties are pushed to it.
                if let Content::Scene(scene) = &mut self.content {
                    if same_scene(&scene.desc, &desc) && scene.render_px == render_px {
                        if scene.desc.user_properties_json != desc.user_properties_json {
                            scene.apply_properties(device, queue, &desc.user_properties_json);
                        }
                        scene.wallpaper_id = rt.and_then(|r| r.wallpaper_id.clone());
                        scene.desc = desc;
                        return;
                    }
                }
                if scene_blocked(&desc) {
                    self.fail_scene(device, rt, SCENE_BLOCKED_MESSAGE.into());
                    return;
                }
                // The CPU stage runs on the worker; the old scene keeps rendering until the
                // new one is ready (`finish_scene` swaps them).
                self.awaiting_photo = Some(generation);
                scene_worker.submit(SceneJob {
                    monitor_id: self.monitor_id.clone(),
                    generation,
                    monitor_size: scene_monitor_size(display_px.0, display_px.1, self.scale_factor),
                    desc,
                    bc_textures: device
                        .features()
                        .contains(wgpu::Features::TEXTURE_COMPRESSION_BC),
                    wallpaper_id: rt.and_then(|r| r.wallpaper_id.clone()),
                });
            }
            ActiveRuntime::Webview {
                preview_path: Some(path),
                ..
            } => {
                self.content = Content::None;
                self.from = None;
                self.to = None;
                self.transition_started = None;
                self.compositor.invalidate_caches();
                self.awaiting_photo = Some(generation);
                worker.submit(PhotoJob {
                    monitor_id: self.monitor_id.clone(),
                    generation,
                    input: PhotoInput::Path(path),
                    max_display,
                    preview: true,
                });
            }
            ActiveRuntime::None
            | ActiveRuntime::Webview {
                preview_path: None, ..
            }
            | ActiveRuntime::Application { .. } => {
                self.content = Content::None;
                self.from = None;
                self.to = None;
                self.transition_started = None;
                self.compositor.invalidate_caches();
                release_gpu_and_heap(device);
            }
        }
    }

    /// Swaps in a scene whose CPU stage the worker finished. A result for a generation that has
    /// been replaced since is dropped.
    fn finish_scene(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        rt: Option<&MonitorRuntime>,
        render_px: (u32, u32),
    ) {
        let Some(done) = self.ready_scene.take() else {
            return;
        };
        let stage_started = std::time::Instant::now();
        if self.generation != Some(done.generation) || self.awaiting_photo != Some(done.generation)
        {
            discard(done);
            return;
        }
        self.awaiting_photo = None;
        self.dirty = true;
        if scene_blocked(&done.desc) {
            discard(done);
            self.fail_scene(device, rt, SCENE_BLOCKED_MESSAGE.into());
            return;
        }
        // Free the old scene before the GPU stage: keeping both held well over 1 GB for large
        // 4K scenes. The poll lets wgpu actually destroy its textures before the heap is trimmed.
        if matches!(self.content, Content::Scene(_)) {
            self.content = Content::None;
            release_gpu_and_heap(device);
        }
        let desc = done.desc;
        with_faults(|l| l.set_current(Some(&scene_key(&desc))));
        let loaded = done.result.and_then(|cpu| {
            finish_scene_gpu(device, queue, cpu, &desc, rt, render_px)
                .map_err(|err| err.to_string())
        });
        match loaded {
            Ok(state) => {
                self.content = Content::Scene(Box::new(state));
                release_free_memory();
                tracing::debug!(
                    "scene {}: render thread busy {:?} for this switch",
                    desc.scene_file,
                    stage_started.elapsed()
                );
            }
            Err(err) => {
                tracing::warn!("scene {} failed to load: {err}", desc.scene_file);
                // A black surface instead of a stale frame.
                self.content = Content::None;
                self.load_failed = true;
                self.pending_error = Some(WallpaperErrorPayload {
                    monitor_id: self.monitor_id.clone(),
                    wallpaper_id: rt.and_then(|r| r.wallpaper_id.clone()),
                    message: format!("Scene failed to load: {err}"),
                });
            }
        }
    }

    /// Uploads a decoded photo delivered by the worker. A result for a generation that has been
    /// replaced since is dropped.
    fn finish_photo(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, done: PhotoDone) {
        if self.generation != Some(done.generation) || self.awaiting_photo != Some(done.generation)
        {
            return;
        }
        self.awaiting_photo = None;
        let image = match done.result {
            Ok(image) => image,
            Err(err) => {
                tracing::warn!("{err}");
                // Lets the outgoing Web/Video window go instead of covering the desktop.
                self.load_failed = true;
                return;
            }
        };
        let label = if done.preview {
            "webview_preview"
        } else {
            "photo"
        };
        let texture = upload_rgba_texture(device, queue, &image, label);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let layer = Arc::new(LayerTexture {
            _texture: texture,
            view,
            aspect: image.aspect(),
            id: next_view_id(),
        });
        if done.preview {
            self.to = Some(layer);
            self.content = Content::WebviewPreview;
        } else {
            // Photo -> photo changes run the configured transition.
            self.from = self.to.take();
            self.transition_started = self.from.as_ref().map(|_| Instant::now());
            self.to = Some(layer);
        }
        self.compositor.invalidate_caches();
        self.dirty = true;
        // The decoded pixels now live on the GPU; return the CPU copy's pages.
        drop(image);
        release_free_memory();
    }

    /// Acquires the next surface texture, reconfiguring on `Lost` / `Outdated`.
    fn acquire(&mut self, device: &wgpu::Device) -> Option<wgpu::SurfaceTexture> {
        let result = self.surface.get_current_texture();
        self.stalled = result.is_err();
        match result {
            Ok(frame) => Some(frame),
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(device, &self.config);
                self.dirty = true;
                None
            }
            Err(wgpu::SurfaceError::Timeout) => None,
            Err(err) => {
                tracing::error!("desktop surface {}: {err}", self.monitor_id);
                None
            }
        }
    }

    /// Draws one frame. Returns `true` when the monitor animates (needs the next frame soon).
    #[allow(clippy::too_many_arguments)]
    fn frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        rt: Option<&MonitorRuntime>,
        playback: FramePlayback,
        sound_owner: bool,
        transition_secs: f32,
        geoms: &[MonitorGeometry],
        span: Option<SpanTransform>,
        cursor: &mut CursorPoller,
        overlay: Option<&truongpaper_renderer::OverlayText>,
    ) -> bool {
        // Only an acquire in this pass may ask for a retry (a suspended monitor skips it).
        self.stalled = false;
        let should_render = playback.present;
        // WindowServer can discard a drawable while hidden/asleep. Static photos must
        // repaint once on resume even though their compositor settings did not change.
        if should_render && !self.was_rendering {
            self.dirty = true;
        }
        self.was_rendering = should_render;
        let mut base = rt.map(|r| r.uniforms).unwrap_or_default();
        if let Some(span) = span {
            base.span_offset_x = span.offset[0];
            base.span_offset_y = span.offset[1];
            base.span_scale_x = span.scale[0];
            base.span_scale_y = span.scale[1];
        }
        if let Content::Scene(scene) = &mut self.content {
            let mut adjustments = rt.map(|r| r.adjustments).unwrap_or_default();
            adjustments.volume = (adjustments.volume * playback.volume).clamp(0.0, 1.0);
            scene.set_paused(!playback.advance);
            scene.set_sound_owner(sound_owner);
            scene.apply_adjustments(&adjustments);
            self.dirty |= !scene.has_frame;
            self.dirty |= self
                .last_uniforms
                .as_ref()
                .is_none_or(|u| !same_uniforms(u, &base));
        }
        // The caption (its clock above all) keeps up while paused: a change redraws the still.
        if matches!(self.content, Content::Photo) && self.overlay_text.as_ref() != overlay {
            self.overlay_text = overlay.cloned();
            self.dirty = true;
        }
        let needs_still = self.dirty
            && !matches!(self.content, Content::None)
            && !crate::power::rendering_suspended();
        let advancing_scene = playback.advance && matches!(self.content, Content::Scene(_));
        if !(should_render || needs_still || advancing_scene) {
            if let Content::Scene(scene) = &mut self.content {
                for v in &mut scene.videos {
                    v.configure(true, scene.video_settings);
                }
            }
            // A new source or a revealed desktop still needs a frame while paused.
            return false;
        }
        let time = self.started.elapsed().as_secs_f32();
        let monitor_aspect = span.map_or_else(|| self.monitor_aspect(), |s| s.aspect);
        if matches!(self.content, Content::Scene(_)) {
            self.render_scene(
                device,
                queue,
                &base,
                monitor_aspect,
                geoms,
                span.is_some(),
                should_render || needs_still,
                cursor,
            );
            return playback.advance;
        }
        if let Content::SpanScene(shared) = &self.content {
            // Span just ended: keep this crop on screen until the display's own source is ready.
            if span.is_none() {
                return false;
            }
            let fresh = should_render && shared.drawn != Some(shared.serial);
            let moved = self
                .last_uniforms
                .as_ref()
                .is_none_or(|u| !same_uniforms(u, &base));
            if self.dirty || fresh || moved {
                self.render_span_scene(device, queue, &base, monitor_aspect, time);
            }
            return false;
        }
        if matches!(self.content, Content::None) {
            if self.dirty
                && (self.load_failed || rt.is_none_or(|r| r.active == ActiveRuntime::None))
            {
                self.present_clear(device, queue);
            }
            return false;
        }
        // Photo.
        let progress = match (should_render, self.transition_started) {
            (true, Some(t)) => transition_progress(
                t.elapsed().as_secs_f32(),
                clamp_transition_duration(transition_secs),
            ),
            _ => 1.0,
        };
        let Some(to) = &self.to else {
            // While the new photo decodes, leave the last frame on screen. Clearing here
            // showed a black flash between the old wallpaper and the photo.
            if self.dirty && self.awaiting_photo.is_none() {
                self.present_clear(device, queue);
            }
            return false;
        };
        let to_aspect = to.aspect;
        let from_aspect = self.from.as_ref().map_or(to_aspect, |f| f.aspect);
        let uniforms = frame_uniforms(
            &base,
            progress,
            monitor_aspect,
            from_aspect,
            to_aspect,
            time,
        );
        let changed = self
            .last_uniforms
            .as_ref()
            .is_none_or(|u| !same_uniforms(u, &uniforms));
        let animating = self.transition_started.is_some();
        if !(self.dirty || changed || animating) {
            return false;
        }
        if self.render_photo(device, queue, &uniforms) {
            self.last_uniforms = Some(uniforms);
            if progress >= 1.0 && animating {
                self.transition_started = None;
                self.from = None;
                // Do not keep the old photo alive through the cached bind group while idle.
                self.compositor.release_bind_group();
            }
        }
        self.transition_started.is_some()
    }

    fn present_clear(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let Some(frame) = self.acquire(device) else {
            return;
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("desktop_clear"),
        });
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("desktop_clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
        }
        queue.submit(Some(encoder.finish()));
        frame.present();
        self.dirty = false;
    }

    fn render_photo(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        uniforms: &CompositorUniforms,
    ) -> bool {
        let Some(frame) = self.acquire(device) else {
            return false;
        };
        let Some(to) = &self.to else {
            return false;
        };
        let from_view = self.from.as_ref().map_or(&to.view, |f| &f.view);
        let from_id = self.from.as_ref().map_or(to.id, |f| f.id);
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("desktop_photo"),
        });
        // The backdrop is blurred once per source texture, and only while its bars can show;
        // without a transition source (`from` is `to`) one blur serves both slots.
        let shared_blur = self.from.is_none();
        let (blur_to, blur_from) = (
            blur_backdrop_visible(uniforms, true),
            blur_backdrop_visible(uniforms, false),
        );
        if blur_to || (shared_blur && blur_from) {
            self.compositor.precompute_kawase_blur_keyed(
                device,
                &mut encoder,
                (&to.view, to.id),
                true,
                to.id,
            );
        }
        if !shared_blur && blur_from {
            self.compositor.precompute_kawase_blur_keyed(
                device,
                &mut encoder,
                (from_view, from_id),
                false,
                from_id,
            );
        }
        self.compositor.render_frame_keyed(
            device,
            queue,
            &mut encoder,
            (from_view, from_id),
            (&to.view, to.id),
            shared_blur,
            &view,
            uniforms,
        );
        let (width, height) = (self.config.width, self.config.height);
        if self.overlay.is_some() || self.overlay_text.is_some() {
            let overlay = self.overlay.get_or_insert_with(|| {
                truongpaper_renderer::PhotoOverlay::new(device, self.config.format)
            });
            overlay.update(device, queue, self.overlay_text.as_ref(), width, height);
            overlay.draw(&mut encoder, &view, width, height);
        }
        queue.submit(Some(encoder.finish()));
        frame.present();
        self.dirty = false;
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn render_scene(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        base: &CompositorUniforms,
        monitor_aspect: f32,
        geoms: &[MonitorGeometry],
        spanning: bool,
        present: bool,
        cursor: &mut CursorPoller,
    ) {
        let time = self.started.elapsed().as_secs_f32();
        let frame = if present {
            let Some(frame) = self.acquire(device) else {
                return;
            };
            Some(frame)
        } else {
            None
        };
        let Content::Scene(scene) = &mut self.content else {
            return;
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("desktop_scene"),
        });
        let now = Instant::now();
        let dt = scene_step_dt(now.duration_since(scene.last_frame), scene.speed);
        scene.last_frame = now;
        let uniforms = frame_uniforms(base, 1.0, monitor_aspect, scene.aspect, scene.aspect, time);

        // Re-present the last scene texture when a paused desktop is revealed.
        if !scene.paused || !scene.has_frame {
            let (left, right) = crate::audio_bridge::latest_frame()
                .map(|f| (f.left_64, f.right_64))
                .unwrap_or(([0.0; 64], [0.0; 64]));
            // A spanned scene follows the cursor on every display of the span.
            let sample = if spanning {
                geoms.iter().find_map(|g| {
                    let span = span_transform(geoms, &g.id)?;
                    let sample = cursor.poll(geoms, &g.id)?;
                    let mut u = uniforms;
                    u.span_offset_x = span.offset[0];
                    u.span_offset_y = span.offset[1];
                    u.span_scale_x = span.scale[0];
                    u.span_scale_y = span.scale[1];
                    scene_cursor_sample(sample, &u)
                })
            } else {
                cursor
                    .poll(geoms, &self.monitor_id)
                    .and_then(|sample| scene_cursor_sample(sample, &uniforms))
            };
            for (kind, pos) in cursor_transitions(scene.last_cursor, sample) {
                if let Err(err) = scene.runtime.dispatch_cursor(scene_cursor_kind(kind), pos) {
                    tracing::debug!("scene cursor event: {err}");
                }
            }
            scene.last_cursor = sample.or_else(|| {
                scene.last_cursor.map(|last| CursorSample {
                    left_down: false,
                    ..last
                })
            });
            let c = scene.last_cursor.unwrap_or(CursorSample {
                pos: [0.5, 0.5],
                left_down: false,
            });
            scene.runtime.step(dt, c.pos, c.left_down, &left, &right);
            scene.sync_script_sounds();
            let mut awaiting_still = false;
            for v in &mut scene.videos {
                let visible = scene.renderer.video_in_use(scene.runtime.graph(), &v.path);
                awaiting_still |= v.update(
                    visible,
                    scene.paused,
                    scene.video_settings,
                    now,
                    |path, frame| scene.renderer.upload_video_frame(queue, path, frame),
                );
            }
            if awaiting_still {
                // The worker hasn't delivered its first decoded frame. Preserve the previous
                // desktop and retry on the bounded stalled-surface cadence.
                self.stalled = true;
                self.dirty = true;
                return;
            }

            scene.renderer.render(
                device,
                queue,
                &mut encoder,
                &scene.render_view,
                scene.runtime.graph(),
                scene.runtime.camera(),
                &FrameUniformInputs {
                    time: scene.runtime.elapsed(),
                    pointer: c.pos.into(),
                    audio_64: [left, right],
                },
            );
            scene.has_frame = true;
            scene.content_serial = next_view_id();
        }
        let Some(frame) = frame else {
            // Only followers need the newly rendered texture. Leave this desktop crop frozen.
            queue.submit(Some(encoder.finish()));
            return;
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        // `from` and `to` are the same scene texture: blur it once, and only when the scene
        // actually drew new pixels this frame and the blurred bars can show.
        if blur_backdrop_visible(&uniforms, true) {
            self.compositor.precompute_kawase_blur_keyed(
                device,
                &mut encoder,
                (&scene.sample_view, scene.view_id),
                true,
                scene.content_serial,
            );
        }
        self.compositor.render_frame_keyed(
            device,
            queue,
            &mut encoder,
            (&*scene.sample_view, scene.view_id),
            (&*scene.sample_view, scene.view_id),
            true,
            &view,
            &uniforms,
        );
        queue.submit(Some(encoder.finish()));
        frame.present();
        self.last_uniforms = Some(*base);
        self.dirty = false;
    }

    /// Presents this display's crop of the span leader's scene texture.
    fn render_span_scene(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        base: &CompositorUniforms,
        monitor_aspect: f32,
        time: f32,
    ) {
        let Some(frame) = self.acquire(device) else {
            return;
        };
        let Content::SpanScene(shared) = &mut self.content else {
            return;
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("desktop_span_scene"),
        });
        let uniforms = frame_uniforms(
            base,
            1.0,
            monitor_aspect,
            shared.aspect,
            shared.aspect,
            time,
        );
        if uniforms.to_fit_mode == FitMode::FitBlur as u32 {
            self.compositor.precompute_kawase_blur_keyed(
                device,
                &mut encoder,
                (&*shared.view, shared.view_id),
                true,
                shared.serial,
            );
        }
        self.compositor.render_frame_keyed(
            device,
            queue,
            &mut encoder,
            (&*shared.view, shared.view_id),
            (&*shared.view, shared.view_id),
            true,
            &view,
            &uniforms,
        );
        queue.submit(Some(encoder.finish()));
        frame.present();
        shared.drawn = Some(shared.serial);
        self.last_uniforms = Some(*base);
        self.dirty = false;
    }
}

/// "No wallpaper" on this display: hide the surface so the system wallpaper shows.
pub fn shows_system_wallpaper(rt: Option<&MonitorRuntime>) -> bool {
    rt.is_some_and(|rt| {
        (rt.source == WallpaperSource::None && rt.active == ActiveRuntime::None)
            // Photos with no photo ready yet: the system wallpaper instead of a black screen.
            || rt.active == ActiveRuntime::Photo { path: None }
    })
}

/// Caption over the photo `rt` shows, when the settings turn one on.
fn photo_overlay_text(
    host: &WallpaperHost,
    rt: Option<&MonitorRuntime>,
    prefs: crate::photo_caption::OverlayPrefs,
    now: chrono::DateTime<chrono::Local>,
) -> Option<truongpaper_renderer::OverlayText> {
    if !prefs.any() {
        return None;
    }
    let ActiveRuntime::Photo { path: Some(path) } = &rt?.active else {
        return None;
    };
    let clock_24h = prefs.time && truongpaper_platform::clock::uses_24_hour_clock();
    let caption = host.photo_caption(path);
    let text = crate::photo_caption::overlay_text(prefs, caption.as_ref(), now, clock_24h);
    (!text.is_empty()).then_some(text)
}

/// Scene time for one frame: the wall-clock gap (capped at 100 ms so a stall does not jump the
/// scene) times the playback speed.
pub fn scene_step_dt(elapsed: Duration, speed: f32) -> f32 {
    elapsed.as_secs_f32().min(0.1) * truongpaper_renderer::clamp_playback_speed(speed)
}

/// The screen size scenes see as `engine.screenResolution`: logical points, not backing pixels.
/// Scripts position text/layers as a percentage of it (e.g. Persica's clock sits at
/// `screenResolution / 100 * 100` in a 3840x2160 scene), which assumes a 1080p-class value; the
/// 3456x2234 physical pixels of a Retina panel push those layers off the canvas.
pub fn scene_monitor_size(width: u32, height: u32, scale_factor: f32) -> [f32; 2] {
    let s = if scale_factor.is_finite() && scale_factor >= 1.0 {
        scale_factor
    } else {
        1.0
    };
    [(width as f32 / s).round(), (height as f32 / s).round()]
}

/// A slider movement or preset can arrive after the worker took its snapshot and before
/// the scene becomes live. Reconcile before creating GPU resources and playback plans.
fn latest_scene_properties<'a>(
    runtime: &mut SceneRuntime,
    loaded: &'a SceneDescriptor,
    rt: Option<&'a MonitorRuntime>,
) -> anyhow::Result<&'a SceneDescriptor> {
    let Some(ActiveRuntime::Scene(current)) = rt.map(|rt| &rt.active) else {
        return Ok(loaded);
    };
    if !same_scene(loaded, current) || loaded.user_properties_json == current.user_properties_json {
        return Ok(loaded);
    }
    let old: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&loaded.user_properties_json)?;
    let mut latest: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&current.user_properties_json)?;
    for key in old.keys() {
        latest.entry(key.clone()).or_insert(serde_json::Value::Null);
    }
    runtime.apply_user_properties(&serde_json::to_string(&latest)?)?;
    Ok(current)
}

/// GPU stage of a scene load on the render thread: SceneRenderer resources, an offscreen
/// target, scene sounds and embedded videos. The CPU stage ran on the scene load worker.
fn finish_scene_gpu(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    cpu: SceneCpu,
    desc: &SceneDescriptor,
    rt: Option<&MonitorRuntime>,
    render_px: (u32, u32),
) -> anyhow::Result<SceneState> {
    let stage_started = std::time::Instant::now();
    let SceneCpu {
        vfs,
        mut runtime,
        textures,
        video_files,
    } = cpu;
    let desc = latest_scene_properties(&mut runtime, desc, rt)?;
    let scene_size = runtime.graph().scene_size;
    let fit_mode = rt.map_or(FitMode::Fill as u32, |r| r.uniforms.to_fit_mode);
    let scale = bounded_scene_scale(
        scene_size.to_array(),
        render_px,
        fit_mode,
        device.limits().max_texture_dimension_2d,
    );
    let (w, h) = (
        scene_target_dimension(scene_size.x * scale),
        scene_target_dimension(scene_size.y * scale),
    );
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("desktop_scene_target"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        // The scene renders gamma-space values (as Wallpaper Engine does); the compositor samples
        // them through an sRGB view so the sRGB swapchain reproduces them unchanged.
        view_formats: &[wgpu::TextureFormat::Rgba8UnormSrgb],
    });
    let render_view = target.create_view(&wgpu::TextureViewDescriptor::default());
    let sample_view = target.create_view(&wgpu::TextureViewDescriptor {
        format: Some(wgpu::TextureFormat::Rgba8UnormSrgb),
        ..Default::default()
    });
    let mut renderer = SceneRenderer::new_scaled(
        device,
        queue,
        wgpu::TextureFormat::Rgba8Unorm,
        scene_size,
        scale,
    );
    let load_started = std::time::Instant::now();
    let load_warnings = renderer.load_with_decoded(device, queue, &vfs, runtime.graph(), textures);
    let load_time = load_started.elapsed();
    // Skipped effect passes and shader fallbacks join the scene report.
    runtime.add_diagnostics(renderer.diagnostics());
    runtime.set_texture_frames(renderer.sprite_frame_durations());
    for warning in &load_warnings {
        tracing::debug!("scene {}: {warning}", desc.scene_file);
    }
    let adjustments = rt
        .map(MonitorRuntime::effective_adjustments)
        .unwrap_or_default();
    let videos_started = std::time::Instant::now();
    let videos = open_embedded_videos(&renderer, &video_files, &adjustments);
    tracing::debug!(
        "scene {}: render-thread stage {:?} (renderer load {:?}, videos {:?})",
        desc.scene_file,
        stage_started.elapsed(),
        load_time,
        videos_started.elapsed()
    );
    let loaded_epoch = runtime.graph().render_epoch();
    let mut state = SceneState {
        loaded_epoch,
        last_reload: None,
        reload_pending: false,
        wallpaper_id: rt.and_then(|r| r.wallpaper_id.clone()),
        desc: desc.clone(),
        runtime,
        renderer,
        vfs,
        _target: target,
        render_view,
        sample_view: Arc::new(sample_view),
        render_px,
        view_id: next_view_id(),
        content_serial: next_view_id(),
        aspect: w as f32 / h as f32,
        sounds: None,
        sound_owner: false,
        sound_volume: None,
        videos,
        video_settings: VideoPlaybackSettings::default(),
        speed: 1.0,
        rng: SoundRng::from_time(),
        last_cursor: None,
        last_frame: Instant::now(),
        has_frame: false,
        paused: false,
        diag: DiagState {
            load_warnings,
            ..DiagState::default()
        },
    };
    // Embedded videos start muted; the sound owner is chosen by the render loop each frame.
    state.apply_adjustments(&adjustments);
    Ok(state)
}

// ---------------------------------------------------------------------------------------------
// Render thread
// ---------------------------------------------------------------------------------------------

/// Spawns the `truongpaper-render` thread for the lifetime of the app. A missing GPU adapter or
/// desktop layer logs a warning and leaves `live_renderer_attached()` false.
pub fn start(app: AppHandle, host: Arc<WallpaperHost>, settings: Arc<Mutex<AppSettings>>) {
    let spawned = std::thread::Builder::new()
        .name("truongpaper-render".into())
        .spawn(move || render_main(app, host, settings));
    if let Err(err) = spawned {
        tracing::error!("failed to start the desktop render thread: {err}");
    }
}

struct Gpu {
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
}

/// Creates the device on the GPU `render_gpu` picks (see [`crate::gpu_select`]), trying the
/// next best adapter when one fails, and records the GPU list on `host` for Settings.
fn create_gpu(
    instance: &wgpu::Instance,
    surface: &wgpu::Surface<'static>,
    render_gpu: &str,
    host: &WallpaperHost,
) -> Option<Gpu> {
    use crate::gpu_select::{rank_adapters, unique_adapters, GpuKind, GpuPreference};
    let mut adapters: Vec<wgpu::Adapter> = instance
        .enumerate_adapters(wgpu::Backends::all())
        .into_iter()
        .filter(|a| {
            let info = a.get_info();
            info.device_type != wgpu::DeviceType::Cpu
                && info.backend != wgpu::Backend::Gl
                && a.is_surface_supported(surface)
        })
        .collect();
    // DX12 before Vulkan on Windows: the NVIDIA Vulkan driver crashed destroying swapchains on
    // desktop child windows (GPU switch, display change, quit). Vulkan stays as the fallback.
    adapters.sort_by_key(|a| match a.get_info().backend {
        wgpu::Backend::Dx12 | wgpu::Backend::Metal => 0,
        wgpu::Backend::Vulkan => 1,
        _ => 2,
    });
    let described: Vec<(String, GpuKind)> = adapters
        .iter()
        .map(|a| {
            let info = a.get_info();
            (info.name, GpuKind::from_device_type(info.device_type))
        })
        .collect();
    let pref = GpuPreference::from_setting(render_gpu);
    #[cfg(target_os = "windows")]
    let display_gpus = truongpaper_platform::win_desktop::display_gpu_names();
    #[cfg(not(target_os = "windows"))]
    let display_gpus: Vec<String> = Vec::new();
    // Each GPU appears once per backend; a GPU that fails on one backend is tried on the next.
    let mut adapters: Vec<Option<wgpu::Adapter>> = adapters.into_iter().map(Some).collect();
    for i in rank_adapters(&described, &pref, &display_gpus) {
        let Some(adapter) = adapters[i].take() else {
            continue;
        };
        if let Some(gpu) = open_device(adapter) {
            host.set_gpu_adapters(unique_adapters(
                &described,
                Some(&described[i].0),
                &display_gpus,
            ));
            return Some(gpu);
        }
    }
    // Nothing enumerated (or every device failed): let wgpu choose, as before.
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: match pref {
            GpuPreference::Dedicated => wgpu::PowerPreference::HighPerformance,
            _ => wgpu::PowerPreference::LowPower,
        },
        force_fallback_adapter: false,
        compatible_surface: Some(surface),
    }))?;
    let name = adapter.get_info().name;
    let gpu = open_device(adapter)?;
    host.set_gpu_adapters(unique_adapters(&described, Some(&name), &display_gpus));
    Some(gpu)
}

fn open_device(adapter: wgpu::Adapter) -> Option<Gpu> {
    let limits = wgpu::Limits::default().using_resolution(adapter.limits());
    // DXT wallpaper textures upload as BC blocks where the GPU samples them (Apple Silicon,
    // DX12); elsewhere they are decoded to RGBA.
    let features = adapter.features() & wgpu::Features::TEXTURE_COMPRESSION_BC;
    match pollster::block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            label: Some("truongpaper-desktop"),
            required_features: features,
            required_limits: limits,
            memory_hints: wgpu::MemoryHints::default(),
        },
        None,
    )) {
        Ok((device, queue)) => {
            // wgpu panics on an uncaptured error by default; log it and count it against the
            // scene instead, so one bad pipeline cannot crash-loop the renderer.
            device.on_uncaptured_error(Box::new(|err| {
                tracing::error!("wgpu uncaptured error: {err}");
                if let Some(key) = with_faults(|l| l.note_error(Instant::now())) {
                    tracing::error!("scene {key} caused repeated GPU errors; disabling it");
                }
            }));
            Some(Gpu {
                adapter,
                device,
                queue,
            })
        }
        Err(err) => {
            tracing::warn!(
                "wgpu device request on {:?} failed: {err}",
                adapter.get_info().name
            );
            None
        }
    }
}

/// Why [`run_renderer`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunEnd {
    /// The app is quitting.
    Shutdown,
    /// No desktop surface or GPU could be created.
    SetupFailed,
    /// No usable GPU adapter on the instance's backends.
    NoAdapter,
    /// The wgpu device was lost; everything must be recreated.
    DeviceLost,
    /// The GPU setting changed; rebuild at once on the newly chosen adapter.
    GpuChanged,
}

/// Sleeps `total` in short slices, returning early on shutdown.
fn sleep_unless_shutdown(host: &WallpaperHost, total: Duration) {
    let end = Instant::now() + total;
    while !host.is_shutting_down() {
        let Some(left) = end.checked_duration_since(Instant::now()) else {
            return;
        };
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// Supervises the renderer: setup failures, device loss and panics restart it with a 1s, 2s,
/// 4s ... 30s backoff instead of leaving the desktop without a renderer.
fn render_main(app: AppHandle, host: Arc<WallpaperHost>, settings: Arc<Mutex<AppSettings>>) {
    if !cfg!(any(target_os = "macos", target_os = "windows")) {
        tracing::warn!("no desktop wallpaper host on this OS; desktop renderer not attached");
        return;
    }
    let mut desktop = platform::DesktopSurfaces::new();
    let mut backoff = INITIAL_BACKOFF;
    // `WGPU_BACKEND=dx12|vulkan|metal` forces a backend for testing.
    let env_backends = wgpu::util::backend_bits_from_env();
    // DX12 / Metal only, so Windows does not also start GL and Vulkan just to drop them;
    // every backend once no adapter was found that way.
    let mut all_backends = false;
    while !host.is_shutting_down() {
        let started = Instant::now();
        // A fresh instance per run: reusing a Vulkan instance after its device on another GPU
        // was destroyed crashed in the NVIDIA driver when switching GPUs.
        let backends = env_backends.unwrap_or(if all_backends {
            wgpu::Backends::all()
        } else {
            wgpu::Backends::DX12 | wgpu::Backends::METAL
        });
        let instance = Arc::new(wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..Default::default()
        }));
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            run_renderer(&app, &host, &settings, &instance, &mut desktop)
        }));
        // Surfaces were dropped by `run_renderer` (or by unwinding) before the windows go.
        host.set_live_renderer_attached(false);
        desktop.teardown(&app);
        match outcome {
            Ok(RunEnd::Shutdown) => break,
            Ok(RunEnd::NoAdapter) if env_backends.is_none() && !all_backends => {
                tracing::info!("no DX12/Metal adapter; retrying with every wgpu backend");
                all_backends = true;
                continue;
            }
            Ok(RunEnd::SetupFailed | RunEnd::NoAdapter) => {
                tracing::warn!("desktop renderer setup failed")
            }
            Ok(RunEnd::DeviceLost) => {
                tracing::warn!("wgpu device lost; recreating the renderer");
                if let Some(key) = with_faults(|l| l.note_device_lost(Instant::now())) {
                    tracing::error!("scene {key} lost the GPU device twice; disabling it");
                }
            }
            Ok(RunEnd::GpuChanged) => {
                tracing::info!("GPU setting changed; recreating the renderer");
                backoff = INITIAL_BACKOFF;
                continue;
            }
            Err(_) => {
                tracing::error!("desktop render thread panicked; restarting it");
                if let Some(key) = with_faults(FaultLedger::note_panic) {
                    tracing::error!("scene {key} panicked the render thread twice; disabling it");
                }
            }
        }
        if started.elapsed() >= MAX_BACKOFF {
            backoff = INITIAL_BACKOFF;
        }
        tracing::info!("retrying the desktop renderer in {backoff:?}");
        sleep_unless_shutdown(&host, backoff);
        backoff = next_backoff(backoff);
    }
    tracing::info!("desktop render thread stopped");
}

fn emit_json<S: Serialize + Clone>(app: &AppHandle, event: &str, payload: S) {
    if let Err(err) = app.emit(event, payload) {
        tracing::debug!("emit {event}: {err}");
    }
}

fn run_renderer(
    app: &AppHandle,
    host: &Arc<WallpaperHost>,
    settings: &Arc<Mutex<AppSettings>>,
    instance: &Arc<wgpu::Instance>,
    desktop: &mut platform::DesktopSurfaces,
) -> RunEnd {
    let mut geoms = monitor_geometries(app);
    let mut geoms_at = Instant::now();
    let mut surface_geoms = geoms.clone();
    let mut targets = desktop.create(app, instance, &geoms);
    let Some(first) = targets.first() else {
        tracing::warn!("no desktop surfaces were created; desktop renderer not attached");
        return RunEnd::SetupFailed;
    };
    // A request that arrives before this point is already honored by this setup.
    let _ = host.take_renderer_restart();
    let render_gpu = settings.lock().render_gpu.clone();
    let Some(gpu) = create_gpu(instance, &first.surface, &render_gpu, host) else {
        tracing::warn!("no compatible wgpu adapter; desktop renderer not attached");
        drop(targets);
        return RunEnd::NoAdapter;
    };
    let device_lost = Arc::new(AtomicBool::new(false));
    {
        let flag = Arc::clone(&device_lost);
        gpu.device.set_device_lost_callback(move |reason, message| {
            if matches!(
                reason,
                wgpu::DeviceLostReason::Unknown | wgpu::DeviceLostReason::Destroyed
            ) {
                tracing::error!("wgpu device lost ({reason:?}): {message}");
                with_faults(FaultLedger::note_device_lost_now);
                flag.store(true, Ordering::Release);
            }
        });
    }
    let multi_display = targets.len() > 1;
    let mut monitors: Vec<MonitorRenderer> = targets
        .drain(..)
        .filter_map(|t| MonitorRenderer::new(&gpu.adapter, &gpu.device, t, multi_display))
        .collect();
    if monitors.is_empty() {
        drop(monitors);
        return RunEnd::SetupFailed;
    }
    host.set_live_renderer_attached(true);
    // A restarted renderer (GPU change, lost device, recovery) attaches its surfaces on top:
    // put Web / Video / Application wallpapers that are still running back above them.
    crate::wallpaper_webview::reattach_all();
    #[cfg(target_os = "windows")]
    host.reattach_applications(&live_monitors_cached(app));
    tracing::info!(
        "desktop renderer attached to {} monitor(s) ({:?})",
        monitors.len(),
        gpu.adapter.get_info().name
    );
    let mut cursor = CursorPoller::new();
    let Some(worker) = PhotoWorker::spawn(Arc::clone(host)) else {
        tracing::error!("could not start the photo decode worker");
        monitors.clear();
        return RunEnd::SetupFailed;
    };
    let Some(scene_worker) = SceneLoadWorker::spawn(Arc::clone(host)) else {
        tracing::error!("could not start the scene load worker");
        monitors.clear();
        return RunEnd::SetupFailed;
    };
    let mut last_epoch = u64::MAX;
    let mut was_idle = false;
    let mut last_suspended = false;
    let mut last_span = false;
    let mut span_status = SpanStatus::default();
    let mut last_clock_minute: Option<i64> = None;
    let mut next_frame_at = Instant::now();
    let mut span_notified: HashSet<(String, u64)> = HashSet::new();

    let end = loop {
        with_faults(|l| l.set_current(None));
        if host.is_shutting_down() {
            break RunEnd::Shutdown;
        }
        if device_lost.load(Ordering::Acquire) {
            break RunEnd::DeviceLost;
        }
        if host.take_renderer_restart() {
            break RunEnd::GpuChanged;
        }
        let loop_start = Instant::now();
        desktop.pump();
        let mut platform_event = false;
        let mut geometry_changed = false;
        if desktop.take_changed() {
            platform_event = true;
            invalidate_live_monitors();
            let next = monitor_geometries(app);
            // Windows must rebuild on Explorer restart (or lost windows) even when geometry is
            // unchanged. Other notifications (a fullscreen game changing display mode on
            // Alt+Tab, work area updates) must not tear down live windows: that showed the
            // system wallpaper for a moment.
            let rebuild_all = desktop.take_rebuild_required();
            if rebuild_all || surface_geometry_changed(&surface_geoms, &next) {
                let diff = GeometryDiff::between(&surface_geoms, &next);
                let keep = windows_to_keep(
                    platform::DesktopSurfaces::KEEPS_UNCHANGED_WINDOWS,
                    rebuild_all,
                    &diff,
                );
                tracing::info!(
                    "display geometry changed (added {:?}, removed {:?}, changed {:?}, kept {:?}, full rebuild {rebuild_all}); recreating desktop surfaces",
                    diff.added,
                    diff.removed,
                    diff.changed,
                    keep
                );
                // Unchanged displays keep their loaded scene / photo; only their surface is new.
                let restore_ids = hotplug_restore_ids(
                    &surface_geoms
                        .iter()
                        .map(|g| g.id.clone())
                        .collect::<Vec<_>>(),
                    &next.iter().map(|g| g.id.clone()).collect::<Vec<_>>(),
                );
                let mut carried: HashMap<String, Carry> = HashMap::new();
                let mut kept: Vec<MonitorRenderer> = Vec::new();
                for m in monitors.drain(..) {
                    if keep.contains(&m.monitor_id) {
                        kept.push(m);
                    } else if diff.unchanged.contains(&m.monitor_id) {
                        carried.insert(m.monitor_id.clone(), m.into_carry());
                    }
                }
                // Only displays that still had a renderer keep their window.
                let keep: Vec<String> = kept.iter().map(|m| m.monitor_id.clone()).collect();
                geoms = next;
                surface_geoms = geoms.clone();
                geoms_at = Instant::now();
                let targets = if keep.is_empty() {
                    desktop.teardown(app);
                    desktop.create(app, instance, &geoms)
                } else {
                    desktop.recreate_except(app, instance, &geoms, &keep)
                };
                let multi_display = targets.len() + kept.len() > 1;
                monitors = kept;
                monitors.extend(
                    targets
                        .into_iter()
                        .filter_map(|t| {
                            MonitorRenderer::new(&gpu.adapter, &gpu.device, t, multi_display)
                        })
                        .map(|mut m| {
                            if let Some(carry) = carried.remove(&m.monitor_id) {
                                m.restore(carry);
                            }
                            m
                        }),
                );
                // The order the system lists displays in (kept windows would come first).
                monitors.sort_by_key(|m| {
                    geoms
                        .iter()
                        .position(|g| g.id == m.monitor_id)
                        .unwrap_or(usize::MAX)
                });
                if !geoms.is_empty() {
                    let ids: Vec<String> = geoms.iter().map(|g| g.id.clone()).collect();
                    host.retain_monitors(&ids);
                    scene_worker.retain_monitors(&ids);
                }
                // Displays that came back (or are new) lost their runtime: have the scheduler
                // re-apply their persisted source so they are not left black.
                for id in &restore_ids {
                    crate::scheduler::note_monitor_disconnected(id);
                }
                geometry_changed = true;
                host.set_live_renderer_attached(!monitors.is_empty());
                crate::wallpaper_webview::reattach_all();
                #[cfg(target_os = "windows")]
                host.reattach_applications(&live_monitors_cached(app));
                // Explorer can still be starting after `TaskbarCreated`, so no desktop layer was
                // found. Let the supervisor retry with backoff instead of staying blank.
                if monitors.is_empty() && !geoms.is_empty() {
                    tracing::warn!("no desktop surfaces after a display change; retrying");
                    let _ = app.emit(EVENT_MONITORS_CHANGED, ());
                    break RunEnd::SetupFailed;
                }
            } else {
                tracing::debug!("ignored display notification with unchanged geometry");
            }
        }
        #[cfg(target_os = "macos")]
        if platform::take_space_changed() {
            platform_event = true;
            for monitor in &mut monitors {
                monitor.dirty = true;
            }
        }
        if geoms_at.elapsed() >= GEOMETRY_REFRESH {
            invalidate_live_monitors();
            geoms = monitor_geometries(app);
            geoms_at = Instant::now();
        }

        // Decoded photos delivered by the worker.
        let finished = worker.drain();
        let photo_ready = !finished.is_empty();
        for done in finished {
            if let Some(m) = monitors
                .iter_mut()
                .find(|m| m.monitor_id == done.monitor_id)
            {
                m.finish_photo(&gpu.device, &gpu.queue, done);
            }
        }

        let scenes = scene_worker.drain();
        let photo_ready = photo_ready || !scenes.is_empty();
        for done in scenes {
            if let Some(m) = monitors
                .iter_mut()
                .find(|m| m.monitor_id == done.monitor_id)
            {
                if let Some(old) = m.ready_scene.replace(done) {
                    discard(old);
                }
            }
        }

        let epoch = host.epoch();
        let (interval, transition_secs, span_mode, quality) = {
            let s = settings.lock();
            (
                frame_interval(&s.fps_cap),
                s.transition_duration_seconds,
                is_span_mode(&s.multi_monitor_mode),
                s.quality_preset.clone(),
            )
        };
        let suspended = crate::power::rendering_suspended();
        let clock_minute =
            caption_clock_minute(host.overlay_prefs().time_anywhere(), chrono::Local::now());
        if can_skip_idle_pass(IdleState {
            was_idle,
            host_changed: epoch != last_epoch,
            suspended_changed: suspended != last_suspended,
            span_changed: span_mode != last_span,
            platform_event,
            photo_ready,
            clock_ticked: clock_minute != last_clock_minute,
        }) {
            host.wait_for_change(epoch, IDLE_WAIT);
            continue;
        }
        last_clock_minute = clock_minute;
        last_epoch = epoch;
        last_suspended = suspended;
        last_span = span_mode;
        crate::audio_bridge::set_tick_hz(crate::audio_bridge::analyzer_hz(
            (1.0 / interval.as_secs_f32().max(0.001)).round() as u32,
        ));
        let previous_source = host.span_source_id();
        let mut snapshot = host.monitors_snapshot();
        let events = host.drain_render_events();

        let mut animating = false;
        let span_enabled = span_mode && geoms.len() > 1;
        let participating = if span_enabled {
            span_displays(&geoms, &snapshot)
        } else {
            Vec::new()
        };
        let span_source_id = span_source_for(&participating, previous_source.as_deref());
        host.sync_span_source(previous_source.as_deref(), span_source_id);
        // Notify after routing is live so Hide and Next always see the displayed photo.
        if span_status.update(&participating, span_source_id, &snapshot) || geometry_changed {
            let _ = app.emit(EVENT_MONITORS_CHANGED, ());
        }
        let spanned =
            |id: &str| participating.len() > 1 && participating.iter().any(|g| g.id == id);
        if span_enabled {
            for (id, rt) in &snapshot {
                if span_unsupported(&rt.active) && span_notified.insert((id.clone(), rt.generation))
                {
                    emit_json(
                        app,
                        EVENT_SPAN_UNSUPPORTED,
                        SpanUnsupportedPayload {
                            monitor_id: id.clone(),
                            wallpaper_id: rt.wallpaper_id.clone(),
                            message: "Span applies to photos and scenes; this wallpaper stays on its own display.".into(),
                        },
                    );
                }
            }
        }
        if span_notified.len() > 64 {
            span_notified.clear();
        }
        // Decide span membership before a battery still temporarily covers a native window.
        let battery_originals =
            prepare_display_snapshot(host, &mut snapshot, span_source_id, spanned);
        let span_on = participating.len() > 1;
        let max_display = if span_on {
            photo_display_cap(&participating, true)
        } else {
            photo_display_cap(&geoms, false)
        };
        host.set_photo_decode_cap(max_display);
        let span_rt =
            span_source_id.and_then(|id| snapshot.iter().find(|(m, _)| m == id).map(|(_, rt)| rt));
        let rt_of = |id: &str| {
            if spanned(id) {
                span_rt
            } else {
                snapshot.iter().find(|(m, _)| m == id).map(|(_, rt)| rt)
            }
        };
        // Span mode: one display (the span source when it has a surface) loads and runs the
        // scene or photo; the others draw their crop of its texture.
        let span_leader: Option<String> = span_on
            .then(|| {
                monitors
                    .iter()
                    .find(|m| Some(m.monitor_id.as_str()) == span_source_id)
                    .or_else(|| monitors.iter().find(|m| spanned(&m.monitor_id)))
                    .map(|m| m.monitor_id.clone())
            })
            .flatten();
        let follows =
            |id: &str| spanned(id) && span_leader.as_deref().is_some_and(|leader| leader != id);
        let playing = |id: &str| !suspended && host.monitor_should_render(id);
        let span_volume = monitors
            .iter()
            .find(|m| spanned(&m.monitor_id) && playing(&m.monitor_id))
            .map(|m| host.monitor_volume(&m.monitor_id));
        let playback = |id: &str| {
            let shared = if span_leader.as_deref() == Some(id) {
                span_volume
            } else {
                None
            };
            frame_playback(playing(id), host.monitor_volume(id), shared)
        };
        let newly_blocked = with_faults(FaultLedger::take_newly_blocked);
        for m in &mut monitors {
            let rt = rt_of(&m.monitor_id);
            if follows(&m.monitor_id) {
                m.start_following(&gpu.device, &scene_worker);
                continue;
            }
            m.following = false;
            if let Content::Scene(scene) = &m.content {
                if newly_blocked.contains(&scene_key(&scene.desc)) {
                    m.fail_scene(&gpu.device, rt, SCENE_BLOCKED_MESSAGE.into());
                }
            }
            // Scenes render at the size they are shown at: the display, or the span canvas.
            let display_px = if spanned(&m.monitor_id) {
                max_display
            } else {
                (m.config.width, m.config.height)
            };
            let render_px = scene_quality_px(display_px, &quality);
            m.mark_current();
            m.sync_content(
                &gpu.device,
                &gpu.queue,
                host,
                (&worker, &scene_worker),
                RenderSize {
                    max_display,
                    display_px,
                    render_px,
                },
                rt,
            );
            m.finish_scene(&gpu.device, &gpu.queue, rt, render_px);
            if let Content::Scene(scene) = &mut m.content {
                for RenderEvent::SceneProperties {
                    wallpaper_id,
                    changed_json,
                } in &events
                {
                    if scene.wallpaper_id.as_deref() == Some(wallpaper_id.as_str()) {
                        scene.apply_properties(&gpu.device, &gpu.queue, changed_json);
                        m.dirty = true;
                    }
                }
                // A debounced property reload still waiting: keep ticking until it ran.
                animating |= scene.flush_pending_reload(&gpu.device, &gpu.queue);
                m.dirty |= !scene.has_frame;
            }
        }
        let overlay_prefs = host.overlay_prefs();
        let overlay_now = chrono::Local::now();
        // One monitor per scene plays its sounds.
        let owners = sound_owners(
            &monitors
                .iter()
                .map(|m| match &m.content {
                    Content::Scene(scene) => {
                        Some((scene_key(&scene.desc), playback(&m.monitor_id).advance))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>(),
        );
        // The span leader draws first, so the others crop this pass's frame.
        let mut order: Vec<usize> = (0..monitors.len()).collect();
        if let Some(leader) = &span_leader {
            order.sort_by_key(|&i| monitors[i].monitor_id != *leader);
        }
        let mut span_frame: Option<SpanSource> = None;
        for i in order {
            let m = &mut monitors[i];
            let sound_owner = owners[i];
            let rt = rt_of(&m.monitor_id);
            if m.following {
                match &span_frame {
                    Some(source) => m.follow_span(source),
                    None => m.follow_span(&SpanSource::Empty { failed: false }),
                }
            }
            let hide = shows_system_wallpaper(rt);
            if hide != m.hidden {
                desktop.set_visible(app, &m.monitor_id, !hide);
                m.hidden = hide;
                m.dirty = true;
            }
            if hide {
                if m.following {
                    // A cleared span also retires an outgoing player on the follower.
                    if let Some((_, local)) = snapshot.iter().find(|(id, _)| id == &m.monitor_id) {
                        host.note_presented(&m.monitor_id, local.generation);
                    }
                }
                m.stalled = false;
                continue;
            }
            let in_span = spanned(&m.monitor_id);
            let span = in_span
                .then(|| span_transform(&participating, &m.monitor_id))
                .flatten();
            m.mark_current();
            // A spanned photo gets one caption, on the display the span is drawn from.
            let caption_here = !in_span || span_source_id == Some(m.monitor_id.as_str());
            let overlay = caption_here
                .then(|| {
                    photo_overlay_text(
                        host,
                        rt,
                        overlay_prefs.for_monitor(&m.monitor_id),
                        overlay_now,
                    )
                })
                .flatten();
            animating |= m.frame(
                &gpu.device,
                &gpu.queue,
                rt,
                playback(&m.monitor_id),
                sound_owner,
                rt.and_then(|r| r.transition_secs)
                    .unwrap_or(transition_secs),
                if in_span { &participating } else { &geoms },
                span,
                &mut cursor,
                overlay.as_ref(),
            );
            if span_leader.as_deref() == Some(m.monitor_id.as_str()) {
                span_frame = Some(m.span_source());
            }
            // Two native displays can switch to a GPU source before a single frame.
            // Only one becomes the leader. Retire the other outgoing window as soon as
            // that display actually presents the shared crop.
            if m.following
                && (m.load_failed
                    || (!m.dirty
                        && m.awaiting_photo.is_none()
                        && (matches!(m.content, Content::SpanScene(_)) || m.to.is_some())))
            {
                if let Some((_, local)) = snapshot.iter().find(|(id, _)| id == &m.monitor_id) {
                    if local.generation != local.presented_generation {
                        host.note_presented(&m.monitor_id, local.generation);
                    }
                }
            }
            if let Some(rt) = rt {
                if let Some(&original) = battery_originals.get(&m.monitor_id) {
                    if m.generation == Some(rt.generation) && m.load_failed {
                        host.battery_photo_failed(rt.generation);
                    } else if m.generation == Some(rt.generation)
                        && !m.dirty
                        && m.awaiting_photo.is_none()
                        && m.to.is_some()
                    {
                        host.battery_photo_presented(&m.monitor_id, rt.generation, original);
                    }
                } else if m.generation == Some(rt.generation)
                    && (rt.presented_generation != rt.generation
                        || (rt.load_error.is_some()
                            && matches!(rt.active, ActiveRuntime::Scene(_))))
                    && !m.dirty
                    && m.awaiting_photo.is_none()
                    && (matches!(m.content, Content::Scene(_))
                        || matches!(m.content, Content::Photo) && m.to.is_some())
                    && host.note_loaded(&m.monitor_id, rt.generation)
                {
                    emit_loaded(app, &m.monitor_id, rt.wallpaper_id.clone());
                } else if m.load_failed && m.generation == Some(rt.generation) {
                    // Nothing will be presented; release the outgoing Web/Video window so the
                    // error card is not hidden behind the old wallpaper.
                    host.note_presented(&m.monitor_id, rt.generation);
                }
            }
            if let Some(err) = m.pending_error.take() {
                if m.generation.is_some_and(|generation| {
                    host.note_load_error(
                        &err.monitor_id,
                        generation,
                        err.wallpaper_id.as_deref(),
                        &err.message,
                    )
                }) {
                    emit_json(app, EVENT_WALLPAPER_ERROR, err);
                }
            }
            if let Some(diagnostics) = m.take_diagnostics() {
                emit_json(app, EVENT_WALLPAPER_DIAGNOSTICS, diagnostics);
            }
        }

        let stalled = monitors.iter().any(|m| m.stalled);
        was_idle = !animating && !stalled;
        match loop_wait(animating, stalled) {
            LoopWait::Frame => {
                // Monotonic frame grid: no drift, and no display's vsync paces the others.
                next_frame_at = next_frame_deadline(next_frame_at, loop_start, interval);
                if let Some(rest) = next_frame_at.checked_duration_since(Instant::now()) {
                    std::thread::sleep(rest);
                }
            }
            LoopWait::Retry => {
                host.wait_for_change(epoch, RETRY_WAIT);
            }
            LoopWait::Idle => {
                next_frame_at = Instant::now();
                host.wait_for_change(epoch, IDLE_WAIT);
            }
        }
    };

    // Surfaces must be gone before the platform windows are torn down.
    tracing::debug!("renderer stopping ({end:?}): dropping surfaces");
    // Let queued work and presents finish first: destroying a swapchain with a present still in
    // flight crashed the NVIDIA Vulkan driver when switching GPUs.
    if end != RunEnd::DeviceLost {
        let _ = gpu.device.poll(wgpu::Maintain::Wait);
    }
    monitors.clear();
    let _ = gpu.device.poll(wgpu::Maintain::Wait);
    tracing::debug!("renderer stopping: dropping the device");
    drop(gpu);
    tracing::debug!("renderer stopped");
    end
}

#[cfg(test)]
mod tests {
    #[test]
    fn desktop_lookup_keeps_retrying_slowly_after_the_quick_tries() {
        let (mut attempts, mut last) = (0, None);
        for _ in 0..5 {
            assert!(desktop_lookup_due(&mut attempts, &mut last));
        }
        assert!(!desktop_lookup_due(&mut attempts, &mut last));
        last = Some(Instant::now() - Duration::from_secs(11));
        assert!(desktop_lookup_due(&mut attempts, &mut last));
        assert!(!desktop_lookup_due(&mut attempts, &mut last));
    }

    #[test]
    fn property_reload_is_debounced() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        assert!(super::reload_due(None, now));
        assert!(!super::reload_due(Some(now), now));
        assert!(!super::reload_due(
            Some(now),
            now + Duration::from_millis(149)
        ));
        assert!(super::reload_due(
            Some(now),
            now + Duration::from_millis(150)
        ));
        // A clock that went backwards must not wedge the reload.
        assert!(!super::reload_due(Some(now + Duration::from_secs(1)), now));
    }

    #[test]
    fn a_newer_hide_cuts_the_rejected_photo_but_keeps_the_battery_still() {
        let host = WallpaperHost::new();
        host.set_battery_photo(Some("still.jpg".into()));
        let path = PathBuf::from("hidden.jpg");
        let hidden = host.set_photo("A", path.clone(), None);
        host.set_policy(
            "A",
            truongpaper_platform::MonitorPlaybackPolicy::PausedBattery,
        );
        host.invalidate_photo(&path);
        let prepared = || {
            let mut snapshot = host.monitors_snapshot();
            prepare_display_snapshot(&host, &mut snapshot, None, |_| false);
            snapshot.remove(0).1
        };
        let cleared = prepared();
        assert_eq!(cleared.active, ActiveRuntime::Photo { path: None });
        assert!(should_cut_photo(&cleared, Some(hidden)));

        host.set_runtime(
            "A",
            ActiveRuntime::Scene(scene_job("A", 1).desc),
            Default::default(),
            false,
        );
        let cover = prepared();
        assert!(cover.generation < hidden);
        assert!(should_cut_photo(&cover, Some(hidden)));
        assert!(!should_cut_photo(&prepared(), Some(cover.generation)));
    }

    #[test]
    fn visible_span_member_gets_the_battery_still_even_with_a_fullscreen_leader() {
        use truongpaper_platform::MonitorPlaybackPolicy::{
            PausedBattery, PausedFullscreen, Playing,
        };
        let host = WallpaperHost::new();
        let scene = ActiveRuntime::Scene(scene_job("A", 1).desc);
        host.set_runtime("A", scene.clone(), Default::default(), false);
        host.set_photo("B", "other.jpg".into(), None);
        let generation = host.monitor("A").unwrap().generation;
        let spanned = |id: &str| matches!(id, "A" | "B");
        host.set_battery_photo(Some("still.jpg".into()));
        for (leader, follower) in [
            (PausedFullscreen, PausedBattery),
            (PausedBattery, PausedFullscreen),
        ] {
            host.set_policy("A", leader);
            host.set_policy("B", follower);
            let mut snapshot = host.monitors_snapshot();
            let covers = prepare_display_snapshot(&host, &mut snapshot, Some("A"), spanned);
            assert_eq!(covers.get("A"), Some(&generation));
            assert_eq!(
                snapshot[0].1.active,
                ActiveRuntime::Photo {
                    path: Some("still.jpg".into())
                }
            );
            assert_eq!(snapshot[0].1.policy, leader);
            assert_eq!(snapshot[1].1.policy, follower);
            assert_eq!(host.monitor("A").unwrap().active, scene);
        }
        host.set_policy("A", PausedFullscreen);
        host.set_policy("B", Playing);
        host.set_policy("C", PausedBattery);
        let mut snapshot = host.monitors_snapshot();
        assert!(prepare_display_snapshot(&host, &mut snapshot, Some("A"), spanned).is_empty());
        assert_eq!(snapshot[0].1.active, scene);
        assert_eq!(snapshot[0].1.generation, generation);
        // The cached still can disappear before the next policy probe.
        host.set_policy("B", PausedBattery);
        host.set_battery_photo(None);
        let mut snapshot = host.monitors_snapshot();
        assert!(prepare_display_snapshot(&host, &mut snapshot, Some("A"), spanned).is_empty());
        assert_eq!(snapshot[0].1.active, scene);
        assert_eq!(snapshot[0].1.generation, generation);
    }

    #[test]
    fn spanned_scene_advances_for_only_the_displays_that_are_playing() {
        for spanned in [false, true] {
            for leader in [false, true] {
                for follower in [false, true] {
                    let shared = (spanned && follower).then_some(0.25);
                    let a = frame_playback(leader, 0.75, shared);
                    let b = frame_playback(follower, 0.25, None);
                    assert_eq!(a.present, leader);
                    assert_eq!(a.advance, leader || (spanned && follower));
                    assert_eq!(a.volume, if leader { 0.75 } else { shared.unwrap_or(0.0) });
                    assert_eq!(b.present, follower);
                    assert_eq!(b.advance, follower);
                }
            }
        }
    }

    #[test]
    fn span_changes_refresh_follower_controls_once_without_refocusing_studio() {
        let host = WallpaperHost::new();
        let displays = [
            geom("A", 0.0, 0.0, 1280.0, 720.0, 1.0),
            geom("B", 1280.0, 0.0, 1280.0, 720.0, 1.0),
        ];
        host.set_photo("A", "x.jpg".into(), None);
        host.set_photo("B", "y.jpg".into(), None);
        let mut status = SpanStatus::default();
        let mut refresh = |enabled: bool| {
            let snapshot = host.monitors_snapshot();
            let members = if enabled {
                span_displays(&displays, &snapshot)
            } else {
                Vec::new()
            };
            let previous = host.span_source_id();
            let leader = span_source_for(&members, previous.as_deref());
            host.sync_span_source(previous.as_deref(), leader);
            status.update(&members, leader, &snapshot)
        };
        assert!(!refresh(false));
        assert!(refresh(true));
        assert_eq!(host.route_apply("B", true), "A");
        host.set_user_paused(Some("B"), true);
        assert!(!refresh(true));

        // A playlist can start on the already-visible photo, then draw a new one.
        host.set_source(
            "A",
            WallpaperSource::Playlist {
                playlist_id: "walk".into(),
            },
            None,
            Default::default(),
        );
        assert!(refresh(true));
        host.set_photo("A", "next.jpg".into(), None);
        assert!(refresh(true));
        assert!(!refresh(true));
        host.set_span_source(Some("B".into()));
        assert!(refresh(true));
        assert_eq!(host.route_apply("A", true), "B");
        assert!(refresh(false));
        assert_eq!(host.route_apply("B", true), "B");
        assert!(!refresh(false));
    }

    #[test]
    fn span_refresh_ignores_display_order_and_changes_outside_the_span() {
        let mut status = SpanStatus::default();
        let mut displays = [
            geom("A", 0.0, 0.0, 1280.0, 720.0, 1.0),
            geom("B", 1280.0, 0.0, 1280.0, 720.0, 1.0),
            geom("C", 2560.0, 0.0, 1280.0, 720.0, 1.0),
        ];
        let host = WallpaperHost::new();
        let mut refresh = |members: &[MonitorGeometry]| {
            status.update(members, Some("A"), &host.monitors_snapshot())
        };
        assert!(refresh(&displays[..2]));
        host.set_photo("C", "independent.jpg".into(), None);
        assert!(!refresh(&displays[..2]));
        displays.swap(1, 2);
        assert!(refresh(&displays[..2]));
        assert!(refresh(&displays));
        displays.swap(1, 2);
        assert!(!refresh(&displays));
        host.set_photo("B", "restored.jpg".into(), None);
        assert!(refresh(&displays));
        assert!(refresh(&displays[..1]));
        assert!(!refresh(&displays[..1]));
    }

    #[test]
    fn native_displays_leave_a_span_and_can_replace_its_source() {
        let host = WallpaperHost::new();
        let geoms = [
            geom("A", 0.0, 0.0, 1280.0, 720.0, 1.0),
            geom("B", 1280.0, 0.0, 1280.0, 720.0, 1.0),
        ];
        host.set_photo("A", "photo.jpg".into(), None);
        host.set_span_source(Some("A".into()));
        for kind in [
            crate::host::WebviewKind::Web,
            crate::host::WebviewKind::Video,
        ] {
            host.set_runtime(
                "B",
                ActiveRuntime::Webview {
                    kind,
                    label: "native".into(),
                    preview_path: None,
                },
                Default::default(),
                false,
            );
            let participants = span_displays(&geoms, &host.monitors_snapshot());
            assert_eq!(participants, geoms[..1]);
            assert_eq!(host.route_apply("B", true), "B");
        }
        let generation = host.set_photo("B", "replacement.jpg".into(), None);
        let participants = span_displays(&geoms, &host.monitors_snapshot());
        assert_eq!(participants, geoms);
        assert_eq!(
            span_source_for(&participants, host.span_source_id().as_deref()),
            Some("B")
        );
        // A stale rendering pass must not take the assignment back.
        host.sync_span_source(Some("A"), None);
        assert_eq!(host.span_source_id().as_deref(), Some("B"));
        assert!(host.note_presented("B", generation));
        host.set_runtime("B", ActiveRuntime::None, Default::default(), false);
        let participants = span_displays(&geoms, &host.monitors_snapshot());
        assert_eq!(span_source_for(&participants, Some("B")), Some("A"));
    }

    #[test]
    fn quality_presets_change_render_resolution_with_uniform_device_limits() {
        let display = (1920, 1080);
        for (preset, expected) in [
            ("low", (960, 540)),
            ("medium", (1440, 810)),
            ("high", display),
            ("ultra", (2400, 1350)),
            ("unknown", display),
        ] {
            let target = scene_quality_px(display, preset);
            let scale = bounded_scene_scale([1920.0, 1080.0], target, FitMode::Fill as u32, 8192);
            assert_eq!(
                (
                    scene_target_dimension(1920.0 * scale),
                    scene_target_dimension(1080.0 * scale)
                ),
                expected
            );
        }
        let target = scene_quality_px((7680, 4320), "ultra");
        let scale = bounded_scene_scale([7680.0, 4320.0], target, FitMode::Fill as u32, 4096);
        assert_eq!(
            (
                scene_target_dimension(7680.0 * scale),
                scene_target_dimension(4320.0 * scale)
            ),
            (4096, 2304)
        );
    }

    #[test]
    fn scene_monitor_size_is_logical() {
        assert_eq!(super::scene_monitor_size(3456, 2234, 2.0), [1728.0, 1117.0]);
        assert_eq!(super::scene_monitor_size(1920, 1080, 1.0), [1920.0, 1080.0]);
        assert_eq!(super::scene_monitor_size(1920, 1080, 0.0), [1920.0, 1080.0]);
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn scene_cursor_tracks_crop_and_excludes_fit_backdrop() {
        let mut uniforms = CompositorUniforms {
            monitor_aspect: 3456.0 / 2234.0,
            to_image_aspect: 16.0 / 9.0,
            to_fit_mode: FitMode::Fill as u32,
            ..Default::default()
        };
        let sample = CursorSample {
            pos: [0.0, 0.0],
            left_down: true,
        };
        let cropped = scene_cursor_sample(sample, &uniforms).unwrap();
        assert!((cropped.pos[0] - 0.0649).abs() < 0.0001);
        assert_eq!(cropped.pos[1], 0.0);
        assert!(cropped.left_down);

        for mode in [FitMode::FitBlack, FitMode::FitBlur] {
            uniforms.to_fit_mode = mode as u32;
            assert!(scene_cursor_sample(sample, &uniforms).is_none());
            let image_edge = CursorSample {
                pos: [0.5, 0.06491],
                ..sample
            };
            let fitted = scene_cursor_sample(image_edge, &uniforms).unwrap();
            assert!(fitted.pos[1].abs() < 0.0001);
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn span_on_mixed_scaling_windows_displays_has_no_gap() {
        // A 3840 px panel at 150% beside a 1920 px panel at 100% that starts at x = 3840.
        let a = MonitorGeometry {
            id: "A".into(),
            logical: ScreenRect::new(0.0, 0.0, 2560.0, 1440.0),
            physical: (0, 0, 3840, 2160),
        };
        let b = MonitorGeometry {
            id: "B".into(),
            logical: ScreenRect::new(3840.0, 0.0, 1920.0, 1080.0),
            physical: (3840, 0, 1920, 1080),
        };
        let geoms = [a, b];
        let ta = span_transform(&geoms, "A").unwrap();
        let tb = span_transform(&geoms, "B").unwrap();
        // B starts exactly where A ends: no gap, no overlap.
        assert!((ta.offset[0] + ta.scale[0] - tb.offset[0]).abs() < 1e-6);
        assert!((tb.offset[0] + tb.scale[0] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn display_notifications_only_rebuild_changed_surface_geometry() {
        let display = MonitorGeometry {
            id: "A".into(),
            logical: ScreenRect::new(0.0, 0.0, 1728.0, 1117.0),
            physical: (0, 0, 3456, 2234),
        };
        let displays = [display.clone()];
        assert!(!surface_geometry_changed(&displays, &displays));
        assert!(
            !surface_geometry_changed(&displays, &[]),
            "sleep must not discard the last frame"
        );
        let mut resized = display.clone();
        resized.physical.2 = 3024;
        assert!(surface_geometry_changed(&displays, &[resized]));
        let mut moved = display.clone();
        moved.logical.x = 1728.0;
        assert!(surface_geometry_changed(&displays, &[moved]));
        let mut external = display;
        external.id = "B".into();
        let pair = [displays[0].clone(), external.clone()];
        assert!(surface_geometry_changed(&displays, &pair));
        assert!(!surface_geometry_changed(
            &pair,
            &[external, displays[0].clone()]
        ));
    }

    #[test]
    fn one_monitor_plays_the_sounds_of_each_scene() {
        let s = |k: &str, playing: bool| Some((k.to_string(), playing));
        // A on monitors 0 and 2, B on 3, photo on 1.
        assert_eq!(
            sound_owners(&[s("A", true), None, s("A", true), s("B", false)]),
            vec![true, false, false, true]
        );
        // The first monitor is paused: the next playing one takes over.
        assert_eq!(
            sound_owners(&[s("A", false), s("A", true)]),
            vec![false, true]
        );
        // All paused: the first keeps its (paused) player.
        assert_eq!(
            sound_owners(&[s("A", false), s("A", false)]),
            vec![true, false]
        );
        assert!(sound_owners(&[]).is_empty());
    }

    #[test]
    fn same_scene_ignores_user_property_values() {
        let desc = |dir: &str, props: &str| SceneDescriptor {
            install_dir: std::path::PathBuf::from(dir),
            core_assets_dir: std::path::PathBuf::from("/core"),
            scene_file: "scene.json".into(),
            content_revision: 0,
            user_properties_json: props.into(),
        };
        assert!(same_scene(&desc("/w/1", "{}"), &desc("/w/1", "{\"a\":1}")));
        let mut updated = desc("/w/1", "{}");
        updated.content_revision = 1;
        assert!(!same_scene(&desc("/w/1", "{}"), &updated));
        assert!(!same_scene(&desc("/w/1", "{}"), &desc("/w/2", "{}")));
        assert_eq!(
            scene_key(&desc("/w/1", "{}")),
            scene_key(&desc("/w/1", "{\"a\":1}"))
        );
        assert_ne!(
            scene_key(&desc("/w/1", "{}")),
            scene_key(&desc("/w/2", "{}"))
        );
    }

    #[test]
    fn fps_cap_maps_to_frame_interval() {
        assert_eq!(fps_for_cap(&json!(30)), 30);
        assert_eq!(fps_for_cap(&json!(120)), 120);
        assert_eq!(fps_for_cap(&json!("display_native")), DEFAULT_FPS);
        assert_eq!(fps_for_cap(&json!(75)), DEFAULT_FPS);
        assert_eq!(fps_for_cap(&json!(null)), DEFAULT_FPS);
        assert_eq!(native_fps(0), DEFAULT_FPS);
        assert_eq!(native_fps(1), DEFAULT_FPS);
        assert_eq!(native_fps(144), 144);
        assert_eq!(native_fps(360), MAX_NATIVE_FPS);
        let i60 = frame_interval(&json!(60));
        assert!((i60.as_secs_f64() - 1.0 / 60.0).abs() < 1e-9);
        assert!(frame_interval(&json!(120)) < frame_interval(&json!(30)));
        assert!(IDLE_WAIT >= RETRY_WAIT);
    }

    #[test]
    fn screens_match_monitors_by_rect() {
        let monitors = vec![
            (
                "Built-in".to_string(),
                ScreenRect::new(0.0, 0.0, 1512.0, 982.0),
            ),
            (
                "LG".to_string(),
                ScreenRect::new(1512.0, -200.0, 2560.0, 1440.0),
            ),
        ];
        let screens = [
            ScreenRect::new(1512.0, -200.5, 2560.0, 1440.0),
            ScreenRect::new(0.0, 0.0, 1512.0, 982.0),
            ScreenRect::new(9000.0, 0.0, 800.0, 600.0),
        ];
        assert_eq!(
            match_screens_to_monitors(&screens, &monitors),
            vec![Some("LG".to_string()), Some("Built-in".to_string()), None]
        );
        // Identical rects are not assigned twice.
        let twin = [monitors[0].1, monitors[0].1];
        assert_eq!(
            match_screens_to_monitors(&twin, &monitors),
            vec![Some("Built-in".to_string()), None]
        );
    }

    #[test]
    fn primary_height_uses_the_origin_monitor() {
        let g = |id: &str, r: ScreenRect| MonitorGeometry {
            id: id.into(),
            logical: r,
            physical: (0, 0, 1, 1),
        };
        let geoms = [
            g("ext", ScreenRect::new(-1920.0, 0.0, 1920.0, 1080.0)),
            g("main", ScreenRect::new(0.0, 0.0, 1512.0, 982.0)),
        ];
        assert_eq!(primary_logical_height(&geoms), 982.0);
        assert_eq!(primary_logical_height(&geoms[..1]), 1080.0);
        assert_eq!(primary_logical_height(&[]), 0.0);
    }

    #[test]
    fn cursor_transitions_emit_move_down_up_click() {
        let s = |x: f32, down: bool| CursorSample {
            pos: [x, 0.5],
            left_down: down,
        };
        use WebCursorEventKind::*;
        assert_eq!(
            cursor_transitions(None, Some(s(0.1, false))),
            vec![(Move, [0.1, 0.5])]
        );
        assert!(cursor_transitions(Some(s(0.1, false)), Some(s(0.1, false))).is_empty());
        assert_eq!(
            cursor_transitions(Some(s(0.1, false)), Some(s(0.1, true))),
            vec![(Down, [0.1, 0.5])]
        );
        assert_eq!(
            cursor_transitions(Some(s(0.1, true)), Some(s(0.2, false))),
            vec![(Move, [0.2, 0.5]), (Up, [0.2, 0.5]), (Click, [0.2, 0.5])]
        );
        // Leaving the monitor with the button held releases it without a click.
        assert_eq!(
            cursor_transitions(Some(s(0.3, true)), None),
            vec![(Up, [0.3, 0.5])]
        );
        assert!(cursor_transitions(Some(s(0.3, false)), None).is_empty());
        assert_eq!(scene_cursor_kind(Click), CursorEventKind::Click);
    }

    #[test]
    fn only_no_wallpaper_hides_the_surface() {
        use crate::host::MonitorRuntime;
        let none = MonitorRuntime {
            source: WallpaperSource::None,
            ..MonitorRuntime::default()
        };
        assert!(shows_system_wallpaper(Some(&none)));
        // A failed load also has no runtime, but keeps its (black) surface.
        assert!(!shows_system_wallpaper(Some(&MonitorRuntime::default())));
        assert!(!shows_system_wallpaper(None));
        // Photos with no photo ready yet show the system wallpaper, not black.
        let waiting = MonitorRuntime {
            source: WallpaperSource::PhotoApi,
            active: ActiveRuntime::Photo { path: None },
            ..MonitorRuntime::default()
        };
        assert!(shows_system_wallpaper(Some(&waiting)));
        let photo = MonitorRuntime {
            active: ActiveRuntime::Photo {
                path: Some("/p.jpg".into()),
            },
            ..MonitorRuntime::default()
        };
        assert!(!shows_system_wallpaper(Some(&photo)));
    }

    #[test]
    fn scene_time_follows_playback_speed() {
        let frame = Duration::from_millis(20);
        assert!((scene_step_dt(frame, 1.0) - 0.02).abs() < 1e-6);
        assert!((scene_step_dt(frame, 2.0) - 0.04).abs() < 1e-6);
        assert!((scene_step_dt(frame, 0.5) - 0.01).abs() < 1e-6);
        // A stall is capped before scaling; nonsense speeds fall back to the clamp.
        assert!((scene_step_dt(Duration::from_secs(3), 2.0) - 0.2).abs() < 1e-6);
        assert!((scene_step_dt(frame, f32::NAN) - 0.02).abs() < 1e-6);
    }

    #[test]
    fn paused_video_primes_muted_once_and_hidden_video_never_polls() {
        use std::cell::Cell;
        use std::rc::Rc;
        #[derive(Default)]
        struct Decoder {
            polls: Cell<u32>,
            paused: Cell<bool>,
            muted: Cell<bool>,
        }
        struct Source(Rc<Decoder>);
        impl VideoFrameSource for Source {
            fn latest_frame(&mut self) -> Option<truongpaper_renderer::VideoFrame> {
                let count = self.0.polls.get() + 1;
                self.0.polls.set(count);
                (count > 1).then(|| truongpaper_renderer::VideoFrame {
                    width: 1,
                    height: 1,
                    stride: 4,
                    format: truongpaper_renderer::VideoPixelFormat::Bgra8,
                    data: vec![0; 4],
                })
            }
            fn set_paused(&mut self, paused: bool) {
                self.0.paused.set(paused);
            }
            fn apply_settings(&mut self, settings: VideoPlaybackSettings) {
                self.0.muted.set(settings.is_effectively_muted());
            }
        }
        let decoder = Rc::new(Decoder::default());
        let mut v = EmbeddedVideo::new(
            "clip".into(),
            Box::new(Source(decoder.clone())),
            &Default::default(),
        );
        let now = Instant::now();
        let settings = VideoPlaybackSettings::default();
        assert!(!v.update(false, false, settings, now, |_, _| panic!()));
        assert_eq!(decoder.polls.get(), 0);
        assert!(decoder.paused.get() && decoder.muted.get());
        assert!(v.update(true, true, settings, now, |_, _| panic!()));
        assert!(!decoder.paused.get() && decoder.muted.get());
        assert!(!v.update(true, true, settings, now, |_, _| true));
        assert!(decoder.paused.get() && decoder.muted.get());
        assert!(!v.update(true, true, settings, now, |_, _| panic!()));
        assert_eq!(decoder.polls.get(), 2);
        assert!(!v.update(true, false, settings, now, |_, _| true));
        assert!(!decoder.paused.get() && !decoder.muted.get());
        assert!(!v.update(false, false, settings, now, |_, _| panic!()));
        assert!(decoder.paused.get() && decoder.muted.get());
        assert_eq!(decoder.polls.get(), 3);
        // Failed uploads and an unavailable decoder also have a bounded pause path.
        v.has_frame = false;
        assert!(v.update(true, true, settings, now, |_, _| false));
        assert!(!v.update(
            true,
            true,
            settings,
            now + VIDEO_STILL_TIMEOUT,
            |_, _| panic!()
        ));
        assert!(decoder.paused.get() && decoder.muted.get());
    }

    #[test]
    fn adjustments_map_to_media_settings() {
        let adj = UniversalAdjustments {
            volume: 0.4,
            muted: false,
            playback_speed: 9.0,
            ..UniversalAdjustments::default()
        };
        let v = video_settings(&adj);
        assert_eq!(v.speed, truongpaper_renderer::MAX_PLAYBACK_SPEED);
        assert!((scene_master_volume(&adj) - 0.4).abs() < 1e-6);
        let muted = UniversalAdjustments { muted: true, ..adj };
        assert_eq!(scene_master_volume(&muted), 0.0);
    }

    #[test]
    fn frame_uniforms_keep_grading_and_fill_frame_values() {
        let base = CompositorUniforms {
            zoom: 1.3,
            saturation: 0.5,
            to_fit_mode: FitMode::Fill as u32,
            ..Default::default()
        };
        let u = frame_uniforms(&base, 2.0, 1.6, 1.0, 1.5, 3.0);
        assert_eq!(u.progress, 1.0);
        assert_eq!(
            (u.monitor_aspect, u.from_image_aspect, u.to_image_aspect),
            (1.6, 1.0, 1.5)
        );
        assert_eq!((u.zoom, u.saturation, u.time), (1.3, 0.5, 3.0));
        assert!(same_uniforms(
            &u,
            &frame_uniforms(&base, 1.0, 1.6, 1.0, 1.5, 9.0)
        ));
        assert!(!same_uniforms(
            &u,
            &frame_uniforms(&base, 0.5, 1.6, 1.0, 1.5, 3.0)
        ));
    }

    fn geom(id: &str, x: f64, y: f64, w: f64, h: f64, scale: f64) -> MonitorGeometry {
        MonitorGeometry {
            id: id.into(),
            logical: ScreenRect::new(x, y, w, h),
            physical: (
                (x * scale) as i32,
                (y * scale) as i32,
                (w * scale) as u32,
                (h * scale) as u32,
            ),
        }
    }

    #[test]
    fn geometry_diff_classifies_added_removed_changed_and_unchanged() {
        let old = [
            geom("A", 0.0, 0.0, 1920.0, 1080.0, 1.0),
            geom("B", 1920.0, 0.0, 1920.0, 1080.0, 1.0),
            geom("C", 3840.0, 0.0, 1280.0, 720.0, 1.0),
        ];
        let new = [
            geom("A", 0.0, 0.0, 1920.0, 1080.0, 1.0),
            // B moved.
            geom("B", 1920.0, 100.0, 1920.0, 1080.0, 1.0),
            // D appeared, C disappeared.
            geom("D", 3840.0, 0.0, 800.0, 600.0, 2.0),
        ];
        let diff = GeometryDiff::between(&old, &new);
        assert_eq!(diff.unchanged, vec!["A"]);
        assert_eq!(diff.changed, vec!["B"]);
        assert_eq!(diff.added, vec!["D"]);
        assert_eq!(diff.removed, vec!["C"]);
        // A pure scale change (same logical size, different physical size) counts as changed.
        let rescaled = [geom("A", 0.0, 0.0, 1920.0, 1080.0, 2.0)];
        assert_eq!(
            GeometryDiff::between(&old[..1], &rescaled).changed,
            vec!["A"]
        );
        assert_eq!(GeometryDiff::between(&old, &old).unchanged.len(), old.len());
    }

    #[test]
    fn latest_generations_forget_removed_monitors() {
        let latest = LatestGenerations::default();
        latest.note("A", 3);
        latest.note("B", 4);
        latest.retain_monitors(&["A".to_string()]);
        assert!(latest.is_current("A", 3));
        assert!(!latest.is_current("A", 2));
        assert_eq!(latest.0.lock().len(), 1);
    }

    #[test]
    fn scene_target_dimension_is_nan_safe() {
        assert_eq!(scene_target_dimension(f32::NAN), 1);
        assert_eq!(scene_target_dimension(f32::INFINITY), 1);
        assert_eq!(scene_target_dimension(f32::NEG_INFINITY), 1);
        assert_eq!(scene_target_dimension(-5.0), 1);
        assert_eq!(scene_target_dimension(1919.6), 1920);
        assert_eq!(
            scene_target_dimension(1.0e9),
            MAX_SCENE_TARGET_DIMENSION as u32
        );
    }

    #[test]
    fn scenes_render_at_the_size_they_are_shown() {
        let fill = FitMode::Fill as u32;
        let fit = FitMode::FitBlack as u32;
        // 4K scene on a 1080p display: half size.
        assert_eq!(
            scene_render_scale([3840.0, 2160.0], (1920, 1080), fill),
            0.5
        );
        // 1080p scene on a 4K display: twice the size (the cap).
        assert_eq!(
            scene_render_scale([1920.0, 1080.0], (3840, 2160), fill),
            2.0
        );
        assert_eq!(
            scene_render_scale([1920.0, 1080.0], (7680, 4320), fill),
            2.0
        );
        // 16:9 scene on a 32:9 display: cover scales to the width, fit to the height.
        assert_eq!(
            scene_render_scale([1920.0, 1080.0], (3840, 1080), fill),
            2.0
        );
        assert_eq!(scene_render_scale([1920.0, 1080.0], (3840, 1080), fit), 1.0);
        // Nonsense sizes keep the authored size.
        assert_eq!(
            scene_render_scale([f32::NAN, 1080.0], (1920, 1080), fill),
            1.0
        );
        assert_eq!(scene_render_scale([1920.0, 1080.0], (0, 1080), fill), 1.0);
    }

    #[test]
    fn repeated_gpu_errors_block_only_the_scene_that_caused_them() {
        let mut l = FaultLedger::default();
        let t0 = Instant::now();
        // No scene active: errors are only logged.
        assert_eq!(l.note_error(t0), None);
        l.set_current(Some("bad"));
        for i in 0..FAULT_ERROR_LIMIT - 1 {
            assert_eq!(l.note_error(t0 + Duration::from_millis(i as u64)), None);
        }
        assert!(!l.is_blocked("bad"));
        assert_eq!(
            l.note_error(t0 + Duration::from_secs(1)).as_deref(),
            Some("bad")
        );
        assert!(l.is_blocked("bad"));
        assert!(!l.is_blocked("good"));
        assert_eq!(l.take_newly_blocked(), ["bad"]);
        assert!(l.take_newly_blocked().is_empty());
        // Further errors of a blocked scene do not report it again.
        assert_eq!(l.note_error(t0 + Duration::from_secs(2)), None);
    }

    #[test]
    fn spread_out_gpu_errors_do_not_block() {
        let mut l = FaultLedger::default();
        l.set_current(Some("s"));
        let t0 = Instant::now();
        for i in 0..20u64 {
            let at = t0 + FAULT_WINDOW * (i as u32) + Duration::from_secs(1);
            assert_eq!(l.note_error(at), None);
        }
        assert!(!l.is_blocked("s"));
    }

    #[test]
    fn a_scene_that_panics_the_render_thread_twice_is_blocked() {
        let mut l = FaultLedger::default();
        // A panic with no scene active blames nobody.
        assert_eq!(l.note_panic(), None);
        l.set_current(Some("crashy"));
        assert_eq!(l.note_panic(), None);
        assert!(!l.is_blocked("crashy"));
        // The restart reloads the same scene, which panics again.
        l.set_current(Some("crashy"));
        assert_eq!(l.note_panic().as_deref(), Some("crashy"));
        assert!(l.is_blocked("crashy"));
        assert_eq!(l.take_newly_blocked(), ["crashy"]);
        // Other scenes keep their own count.
        l.set_current(Some("other"));
        assert_eq!(l.note_panic(), None);
        assert!(!l.is_blocked("other"));
    }

    #[test]
    fn a_scene_that_loses_the_device_twice_is_blocked() {
        let mut l = FaultLedger::default();
        let t0 = Instant::now();
        // A loss with no scene drawn yet blames nobody.
        l.note_device_lost_now();
        assert_eq!(l.note_device_lost(t0), None);
        // The loss is noticed after the frame, once the scene is no longer current.
        l.set_current(Some("hang"));
        l.set_current(None);
        l.note_device_lost_now();
        assert_eq!(l.note_device_lost(t0), None);
        assert!(!l.is_blocked("hang"));
        // Losses far apart do not add up.
        l.note_device_lost_now();
        assert_eq!(l.note_device_lost(t0 + DEVICE_LOST_WINDOW * 2), None);
        l.set_current(Some("hang"));
        l.note_device_lost_now();
        assert_eq!(
            l.note_device_lost(t0 + DEVICE_LOST_WINDOW * 2 + Duration::from_secs(8))
                .as_deref(),
            Some("hang")
        );
        assert_eq!(l.take_newly_blocked(), ["hang"]);
    }

    #[test]
    fn backoff_doubles_up_to_thirty_seconds() {
        let mut d = INITIAL_BACKOFF;
        let mut seen = vec![d.as_secs()];
        for _ in 0..6 {
            d = next_backoff(d);
            seen.push(d.as_secs());
        }
        assert_eq!(seen, vec![1, 2, 4, 8, 16, 30, 30]);
    }

    #[test]
    fn diagnostics_emit_only_when_non_empty_and_changed() {
        let a = vec!["x".to_string()];
        assert_eq!(diagnostics_to_emit(&[], &[]), None);
        assert_eq!(diagnostics_to_emit(&a, &[]), Some(a.clone()));
        assert_eq!(diagnostics_to_emit(&a, &a), None);
        let b = vec!["x".to_string(), "y".to_string()];
        assert_eq!(diagnostics_to_emit(&b, &a), Some(b.clone()));
    }

    #[test]
    fn event_payloads_serialize_camel_case() {
        let v = serde_json::to_value(WallpaperErrorPayload {
            monitor_id: "m".into(),
            wallpaper_id: None,
            message: "boom".into(),
        })
        .unwrap();
        assert_eq!(
            v,
            json!({ "monitorId": "m", "wallpaperId": null, "message": "boom" })
        );
        let v = serde_json::to_value(WallpaperDiagnosticsPayload {
            monitor_id: "m".into(),
            wallpaper_id: Some("w".into()),
            messages: vec!["a".into()],
        })
        .unwrap();
        assert_eq!(
            v,
            json!({ "monitorId": "m", "wallpaperId": "w", "messages": ["a"] })
        );
    }

    #[test]
    fn span_transform_maps_each_monitor_to_its_slice_of_the_union() {
        // 1920x1080 left of a 1280x1024 monitor whose top is lower.
        let geoms = [
            geom("L", 0.0, 0.0, 1920.0, 1080.0, 1.0),
            geom("R", 1920.0, 56.0, 1280.0, 1024.0, 1.0),
        ];
        let l = span_transform(&geoms, "L").unwrap();
        let r = span_transform(&geoms, "R").unwrap();
        assert!((l.aspect - 3200.0 / 1080.0).abs() < 1e-5);
        assert_eq!(l.offset, [0.0, 0.0]);
        assert!((l.scale[0] - 0.6).abs() < 1e-6 && (l.scale[1] - 1.0).abs() < 1e-6);
        assert!((r.offset[0] - 0.6).abs() < 1e-6);
        assert!((r.offset[1] - 56.0 / 1080.0).abs() < 1e-6);
        assert!((r.scale[0] - 0.4).abs() < 1e-6);
        assert!(span_transform(&geoms, "none").is_none());
        // Negative origins (monitor left of primary).
        let neg = [
            geom("P", 0.0, 0.0, 100.0, 100.0, 1.0),
            geom("N", -100.0, 0.0, 100.0, 100.0, 1.0),
        ];
        assert_eq!(span_transform(&neg, "N").unwrap().offset, [0.0, 0.0]);
        assert_eq!(span_transform(&neg, "P").unwrap().offset, [0.5, 0.0]);
        assert_eq!(span_source_monitor(&neg), Some("P"));
    }

    fn job(monitor: &str, generation: u64, preview: bool) -> PhotoJob {
        PhotoJob {
            monitor_id: monitor.into(),
            generation,
            input: PhotoInput::Path(PathBuf::from("x.jpg")),
            max_display: (100, 100),
            preview,
        }
    }

    fn scene_job(monitor: &str, generation: u64) -> SceneJob {
        SceneJob {
            monitor_id: monitor.into(),
            generation,
            desc: SceneDescriptor {
                install_dir: std::env::temp_dir().join("truongpaper-no-such-scene"),
                core_assets_dir: std::env::temp_dir().join("truongpaper-no-such-assets"),
                scene_file: "scene.json".into(),
                content_revision: 0,
                user_properties_json: "{}".into(),
            },
            monitor_size: [1920.0, 1080.0],
            bc_textures: false,
            wallpaper_id: None,
        }
    }

    #[test]
    fn loading_worker_extracts_embedded_video_and_latest_properties_reach_the_scene() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("materials")).unwrap();
        let mp4 = b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2";
        let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
        for value in [0i32, 32, 16, 16, 16, 16, 0] {
            tex.extend(value.to_le_bytes());
        }
        tex.extend(b"TEXB0003\0");
        for value in [1, -1, 1, 16, 16, 0, 0, mp4.len() as i32] {
            tex.extend(value.to_le_bytes());
        }
        tex.extend(mp4);
        std::fs::write(root.join("materials/clip.tex"), tex).unwrap();
        std::fs::write(
            root.join("model.json"),
            r#"{"material":"materials/clip.json","width":16,"height":16}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("materials/clip.json"),
            r#"{"passes":[{"shader":"genericimage2","textures":["clip"]}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("scene.json"),
            r#"{
          "general":{"orthogonalprojection":{"width":16,"height":16}},
          "objects":[{"name":"Movie","image":"model.json","alpha":{"user":"alpha","value":1}}]
        }"#,
        )
        .unwrap();
        let mut job = scene_job("A", 7);
        job.desc.install_dir = root.into();
        job.desc.user_properties_json = r#"{"alpha":0.25,"obsolete":3}"#.into();
        let done = run_scene_job(job, &|| true).unwrap();
        let mut cpu = done.result.unwrap();
        let file = &cpu.video_files["materials/clip.tex"];
        assert_eq!(std::fs::read(file).unwrap(), mp4);
        assert_eq!(cpu.runtime.graph().layers[0].alpha, 0.25);
        let mut current = done.desc.clone();
        current.user_properties_json = r#"{"alpha":{"value":0.75}}"#.into();
        let rt = MonitorRuntime {
            active: ActiveRuntime::Scene(current.clone()),
            ..Default::default()
        };
        let latest = latest_scene_properties(&mut cpu.runtime, &done.desc, Some(&rt)).unwrap();
        assert_eq!(latest, &current);
        assert_eq!(cpu.runtime.graph().layers[0].alpha, 0.75);
        assert!(!cpu.runtime.graph().user_props.contains_key("obsolete"));
    }

    #[test]
    fn scene_jobs_keep_only_the_newest_per_monitor() {
        let jobs = vec![
            scene_job("a", 1),
            scene_job("b", 2),
            scene_job("a", 3),
            scene_job("a", 4),
        ];
        let kept: Vec<_> = coalesce_scene_jobs(jobs)
            .iter()
            .map(|j| (j.monitor_id.clone(), j.generation))
            .collect();
        assert_eq!(kept, vec![("a".into(), 4), ("b".into(), 2)]);
    }

    #[test]
    fn scene_load_off_thread_reports_failure_with_its_generation() {
        // The loaded CPU stage must be movable to the render thread.
        fn assert_send<T: Send>() {}
        assert_send::<SceneDone>();
        let done = std::thread::spawn(|| run_scene_job(scene_job("m", 9), &|| true))
            .join()
            .unwrap()
            .expect("current job finishes");
        assert_eq!((done.monitor_id.as_str(), done.generation), ("m", 9));
        assert!(done.result.is_err());
    }

    #[test]
    fn stale_scene_job_stops_before_any_work() {
        assert!(run_scene_job(scene_job("m", 1), &|| false).is_none());
    }

    #[test]
    fn latest_generations_track_each_monitor() {
        let latest = LatestGenerations::default();
        assert!(latest.is_current("a", 1), "unknown monitors are current");
        latest.note("a", 2);
        assert!(!latest.is_current("a", 1));
        assert!(latest.is_current("a", 2));
        assert!(latest.is_current("b", 7));
    }

    #[test]
    fn discard_drops_values_off_the_calling_thread() {
        struct Probe(std::sync::mpsc::Sender<std::thread::ThreadId>);
        impl Drop for Probe {
            fn drop(&mut self) {
                let _ = self.0.send(std::thread::current().id());
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        discard(Probe(tx));
        let dropped_on = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("value dropped");
        assert_ne!(dropped_on, std::thread::current().id());
    }

    #[test]
    fn decode_jobs_keep_only_the_newest_per_monitor() {
        let jobs = coalesce_jobs(vec![
            job("A", 1, false),
            job("B", 2, false),
            job("A", 3, false),
            job("A", 4, true),
        ]);
        let ids: Vec<(String, u64, bool)> = jobs
            .iter()
            .map(|j| (j.monitor_id.clone(), j.generation, j.preview))
            .collect();
        assert_eq!(
            ids,
            vec![
                ("A".to_string(), 3, false),
                ("B".to_string(), 2, false),
                ("A".to_string(), 4, true)
            ]
        );
    }

    #[test]
    fn decode_job_downscales_pending_images_off_thread() {
        let big = Arc::new(RgbaImageData {
            width: 400,
            height: 200,
            pixels: vec![9; 400 * 200 * 4],
        });
        let done = run_photo_job(PhotoJob {
            monitor_id: "A".into(),
            generation: 7,
            input: PhotoInput::Image(big),
            max_display: (100, 50),
            preview: false,
        });
        let img = done.result.unwrap();
        assert_eq!((done.generation, img.width, img.height), (7, 126, 63));
        let missing = run_photo_job(job("A", 1, false));
        assert!(missing.result.is_err());
    }

    #[test]
    fn photo_cap_is_the_biggest_display_or_the_span_canvas() {
        let mut a = geom("A", 0.0, 0.0, 1920.0, 1080.0, 1.0);
        a.physical = (0, 0, 1920, 1080);
        let mut b = geom("B", 1920.0, 0.0, 1920.0, 1080.0, 2.0);
        b.physical = (1920, 0, 3840, 2160);
        let geoms = [a, b];
        assert_eq!(photo_display_cap(&geoms, false), (3840, 2160));
        assert_eq!(photo_display_cap(&geoms, true), (5760, 2160));
        assert_eq!(photo_display_cap(&[], false), (1920, 1080));
    }

    #[test]
    fn idle_pass_is_skipped_only_when_nothing_changed() {
        let idle = IdleState {
            was_idle: true,
            host_changed: false,
            suspended_changed: false,
            span_changed: false,
            platform_event: false,
            photo_ready: false,
            clock_ticked: false,
        };
        assert!(can_skip_idle_pass(idle));
        for changed in [
            IdleState {
                was_idle: false,
                ..idle
            },
            IdleState {
                host_changed: true,
                ..idle
            },
            IdleState {
                suspended_changed: true,
                ..idle
            },
            IdleState {
                span_changed: true,
                ..idle
            },
            IdleState {
                platform_event: true,
                ..idle
            },
            IdleState {
                photo_ready: true,
                ..idle
            },
            IdleState {
                clock_ticked: true,
                ..idle
            },
        ] {
            assert!(!can_skip_idle_pass(changed));
        }
        assert_eq!(loop_wait(true, true), LoopWait::Frame);
        assert_eq!(loop_wait(false, true), LoopWait::Retry);
        assert_eq!(loop_wait(false, false), LoopWait::Idle);
    }

    #[test]
    fn unchanged_displays_keep_their_window_only_when_safe() {
        let diff = |added: &[&str], removed: &[&str], changed: &[&str], unchanged: &[&str]| {
            let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
            GeometryDiff {
                added: v(added),
                removed: v(removed),
                changed: v(changed),
                unchanged: v(unchanged),
            }
        };
        // A game changed the main display's mode: the second display keeps its window.
        let mode_change = diff(&[], &[], &["MAIN"], &["SECOND"]);
        assert_eq!(windows_to_keep(true, false, &mode_change), vec!["SECOND"]);
        // Explorer restarted or a window was lost: everything is rebuilt.
        assert!(windows_to_keep(true, true, &mode_change).is_empty());
        // Hotplug changes the display count: everything is rebuilt.
        assert!(windows_to_keep(true, false, &diff(&["NEW"], &[], &[], &["SECOND"])).is_empty());
        assert!(windows_to_keep(true, false, &diff(&[], &["OLD"], &[], &["SECOND"])).is_empty());
        // macOS always rebuilds.
        assert!(windows_to_keep(false, false, &mode_change).is_empty());
    }

    #[test]
    fn caption_clock_ticks_once_a_minute_only_while_shown() {
        use chrono::TimeZone;
        let at = |h, m, sec| {
            chrono::Local
                .with_ymd_and_hms(2026, 11, 25, h, m, sec)
                .unwrap()
        };
        assert_eq!(caption_clock_minute(false, at(9, 0, 0)), None);
        assert_eq!(
            caption_clock_minute(true, at(9, 0, 1)),
            caption_clock_minute(true, at(9, 0, 59))
        );
        assert_ne!(
            caption_clock_minute(true, at(9, 0, 59)),
            caption_clock_minute(true, at(9, 1, 0))
        );
    }

    #[test]
    fn frame_deadlines_stay_on_a_grid_and_never_burst() {
        let t0 = Instant::now();
        let step = Duration::from_millis(16);
        assert_eq!(
            next_frame_deadline(t0, t0 + Duration::from_millis(5), step),
            t0 + step
        );
        // Far behind: re-anchor instead of catching up with a burst of frames.
        let late = t0 + Duration::from_secs(1);
        assert_eq!(next_frame_deadline(t0, late, step), late + step);
    }

    #[test]
    fn multi_display_avoids_blocking_present_modes() {
        use wgpu::PresentMode::*;
        assert_eq!(pick_present_mode(&[Fifo, Immediate], false), Fifo);
        assert_eq!(pick_present_mode(&[Fifo, Immediate], true), Immediate);
        assert_eq!(
            pick_present_mode(&[Fifo, Mailbox, Immediate], true),
            Mailbox
        );
        assert_eq!(pick_present_mode(&[Fifo], true), Fifo);
    }

    #[test]
    fn hotplug_restores_added_and_removed_displays() {
        let old = vec!["A".to_string(), "B".to_string()];
        let new = vec!["A".to_string(), "C".to_string()];
        assert_eq!(hotplug_restore_ids(&old, &new), vec!["C", "B"]);
        assert!(hotplug_restore_ids(&old, &old).is_empty());
    }

    #[test]
    fn only_web_video_and_application_wallpapers_cannot_span() {
        assert!(!span_unsupported(&ActiveRuntime::Photo { path: None }));
        assert!(!span_unsupported(&ActiveRuntime::None));
        assert!(span_unsupported(&ActiveRuntime::Application {
            exe_path: PathBuf::from("a.exe")
        }));
    }

    #[test]
    fn new_event_payloads_serialize_camel_case() {
        let loaded = serde_json::to_value(WallpaperLoadedPayload {
            monitor_id: "A".into(),
            wallpaper_id: None,
        })
        .unwrap();
        assert_eq!(loaded, json!({ "monitorId": "A", "wallpaperId": null }));
    }

    #[test]
    fn span_mode_setting_and_cursor_mapping() {
        assert!(is_span_mode("span"));
        assert!(!is_span_mode("independent"));
        assert!(!is_span_mode("bogus"));
        // Right half of a two-monitor canvas: local x = 0 is canvas x = 0.5.
        let uniforms = CompositorUniforms {
            span_offset_x: 0.5,
            span_scale_x: 0.5,
            to_fit_mode: FitMode::Stretch as u32,
            ..Default::default()
        };
        let sample = CursorSample {
            pos: [0.0, 0.5],
            left_down: false,
        };
        let mapped = scene_cursor_sample(sample, &uniforms).unwrap();
        assert!((mapped.pos[0] - 0.5).abs() < 1e-6);
        assert!(!same_uniforms(&uniforms, &CompositorUniforms::default()));
    }
}
